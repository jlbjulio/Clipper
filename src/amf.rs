//! AMD's encoder driven directly through the driver's AMF runtime on our D3D11 device.
//!
//! Media Foundation's wrapper around the same encoder costs about twice the CPU (measured 22.7%
//! of one core against 10.4% for direct NVENC while recording a game at 1080p60): every frame
//! crosses its topology, a format converter and several work queues. AMF takes the converter's
//! NV12 texture and hands back Annex B H.264 or HEVC (parameter sets repeated on every IDR) or
//! AV1 OBUs (sequence header on every key frame), as NVENC does.
//!
//! The interfaces are C vtables from the AMF SDK 1.5.3 headers (amf/public/include); only the
//! entries Clipper calls are named, the rest are padding, and every index below matches the
//! header's declaration order.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{Interface, s, w};

use crate::capture::{Gpu, nv12_texture};
use crate::config::Codec;
use crate::encoder::Packet;

type Result<T> = std::result::Result<T, String>;

// AMF_RESULT values (core/Result.h).
const AMF_OK: i32 = 0;
const AMF_EOF: i32 = 23;
const AMF_REPEAT: i32 = 24;
const AMF_INPUT_FULL: i32 = 25;
const AMF_NEED_MORE_INPUT: i32 = 44;

/// The SDK version these bindings were written and checked against (core/Version.h).
const SDK_VERSION: u64 = 1 << 48 | 5 << 32 | 3 << 16;
/// Input textures in rotation, so the encoder can work on a few frames while capture goes on.
/// A texture is reused only once the encoder has let go of its surface.
const INPUTS: usize = 4;
/// How long the encoder may go without producing a packet before it counts as stuck (a frame
/// takes a few ms).
const STUCK: Duration = Duration::from_secs(1);

const AMF_DX11_0: i32 = 110;
const AMF_SURFACE_NV12: i32 = 1;

const VARIANT_BOOL: i32 = 1;
const VARIANT_INT64: i32 = 2;
const VARIANT_SIZE: i32 = 5;
const VARIANT_RATE: i32 = 7;

// Encoder enums (components/VideoEncoderVCE.h, VideoEncoderHEVC.h, VideoEncoderAV1.h). An IDR /
// key frame comes out as output type 0.
const OUTPUT_TYPE_KEY: i64 = 0;
const COLOR_PROFILE_709: i64 = 1;
/// AMF_COLOR_PRIMARIES_BT709 and AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709 (ColorSpace.h).
const BT709: i64 = 1;
/// Header insertion IDR_ALIGNED (HEVC) and KEY_FRAME_ALIGNED (AV1).
const HEADERS_ON_KEYFRAMES: i64 = 2;

/// What differs between AMF's H.264, HEVC and AV1 encoders: the component, the prefix of most
/// property names, the names that differ beyond it, and the values of the usage, profile,
/// speed preset and rate control enums.
struct Props {
    component: &'static str,
    prefix: &'static str,
    output_type: &'static str,
    colour: [&'static str; 6],
    low_latency: i64,
    profile: i64,
    speed: i64,
    /// Latency-constrained VBR. Peak-constrained VBR started a busy screen after a still one
    /// at a low QP and took 5-15 s to come down: clips ran at 50 Mbps against a 15 Mbps target.
    latency_vbr: i64,
}

fn props(codec: Codec) -> Props {
    const SHORT: [&str; 6] = [
        "InColorProfile",
        "OutColorProfile",
        "InColorPrimaries",
        "OutColorPrimaries",
        "InColorTransferChar",
        "OutColorTransferChar",
    ];
    match codec {
        Codec::H264 => Props {
            component: "AMFVideoEncoderVCE_AVC",
            prefix: "",
            output_type: "OutputDataType",
            colour: SHORT,
            low_latency: 2,
            profile: 100, // High
            speed: 1,
            latency_vbr: 3,
        },
        Codec::Hevc => Props {
            component: "AMFVideoEncoderHW_HEVC",
            prefix: "Hevc",
            output_type: "HevcOutputDataType",
            colour: SHORT,
            low_latency: 2,
            profile: 1, // Main
            speed: 10,
            latency_vbr: 1,
        },
        Codec::Av1 => Props {
            component: "AMFVideoEncoderHW_AV1",
            prefix: "Av1",
            output_type: "Av1OutputFrameType",
            colour: [
                "InputColorProfile",
                "OutputColorProfile",
                "InputColorPrimaries",
                "OutputColorPrimaries",
                "InputColorTransferChar",
                "OutputColorTransferChar",
            ],
            low_latency: 1,
            profile: 1, // Main
            speed: 100,
            latency_vbr: 1,
        },
    }
}

/// AMFGuid: the same layout as a Windows GUID.
#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const IID_AMF_BUFFER: Guid = Guid(
    0xb04b7248,
    0xb6f0,
    0x4321,
    [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
);

/// AMFVariantStruct: a type tag and a 16-byte union, passed to SetProperty by value.
#[repr(C)]
#[derive(Clone, Copy)]
struct Variant {
    kind: i32,
    value: Value,
}

#[repr(C)]
#[derive(Clone, Copy)]
union Value {
    boolean: bool,
    int: i64,
    pair: [u32; 2],
    interface: *mut Object,
    raw: [u64; 2],
}

impl Variant {
    fn int(v: i64) -> Self {
        Self {
            kind: VARIANT_INT64,
            value: Value { int: v },
        }
    }
    fn boolean(v: bool) -> Self {
        let mut value = Value { raw: [0; 2] };
        value.boolean = v;
        Self {
            kind: VARIANT_BOOL,
            value,
        }
    }
    /// AMFSize and AMFRate are both two 32-bit fields.
    fn pair(kind: i32, a: u32, b: u32) -> Self {
        let mut value = Value { raw: [0; 2] };
        value.pair = [a, b];
        Self { kind, value }
    }
}

/// Every AMF interface starts with a vtable pointer.
#[repr(C)]
struct Object {
    vtbl: *const c_void,
}

type Fn0 = usize; // an entry Clipper never calls

/// AMFFactoryVtbl (core/Factory.h). The factory is not reference counted.
#[repr(C)]
struct FactoryVtbl {
    create_context: unsafe extern "system" fn(*mut Object, *mut *mut Object) -> i32, // 0
    create_component:
        unsafe extern "system" fn(*mut Object, *mut Object, *const u16, *mut *mut Object) -> i32, // 1
}

/// AMFContextVtbl (core/Context.h).
#[repr(C)]
struct ContextVtbl {
    _acquire: Fn0,                                                              // 0
    release: unsafe extern "system" fn(*mut Object) -> i32,                     // 1
    _property_storage: [Fn0; 11],                                               // 2..=12
    terminate: unsafe extern "system" fn(*mut Object) -> i32,                   // 13
    _dx9: [Fn0; 4],                                                             // 14..=17
    init_dx11: unsafe extern "system" fn(*mut Object, *mut c_void, i32) -> i32, // 18
    _rest: [Fn0; 30],                                                           // 19..=48
    create_surface_from_dx11_native:
        unsafe extern "system" fn(*mut Object, *mut c_void, *mut *mut Object, *mut c_void) -> i32, // 49
}

/// AMFComponentVtbl (components/Component.h), Windows order of the property-info entries.
#[repr(C)]
struct ComponentVtbl {
    _acquire: Fn0,                                                                    // 0
    release: unsafe extern "system" fn(*mut Object) -> i32,                           // 1
    _query_interface: Fn0,                                                            // 2
    set_property: unsafe extern "system" fn(*mut Object, *const u16, Variant) -> i32, // 3
    get_property: unsafe extern "system" fn(*mut Object, *const u16, *mut Variant) -> i32, // 4
    _more_storage: [Fn0; 12],                                                         // 5..=16
    init: unsafe extern "system" fn(*mut Object, i32, i32, i32) -> i32,               // 17
    _reinit: Fn0,                                                                     // 18
    terminate: unsafe extern "system" fn(*mut Object) -> i32,                         // 19
    drain: unsafe extern "system" fn(*mut Object) -> i32,                             // 20
    _flush: Fn0,                                                                      // 21
    submit_input: unsafe extern "system" fn(*mut Object, *mut Object) -> i32,         // 22
    query_output: unsafe extern "system" fn(*mut Object, *mut *mut Object) -> i32,    // 23
}

/// AMFDataVtbl / AMFBufferVtbl / AMFSurfaceVtbl prefix (core/Data.h, core/Buffer.h).
#[repr(C)]
struct DataVtbl {
    acquire: unsafe extern "system" fn(*mut Object) -> i32, // 0
    release: unsafe extern "system" fn(*mut Object) -> i32, // 1
    query_interface: unsafe extern "system" fn(*mut Object, *const Guid, *mut *mut Object) -> i32, // 2
    _set_property: Fn0, // 3
    get_property: unsafe extern "system" fn(*mut Object, *const u16, *mut Variant) -> i32, // 4
    _storage: [Fn0; 14], // 5..=18
    set_pts: unsafe extern "system" fn(*mut Object, i64), // 19
    get_pts: unsafe extern "system" fn(*mut Object) -> i64, // 20
    _set_duration: Fn0, // 21
    _get_duration: Fn0, // 22
    // AMFBuffer only from here on.
    _set_size: Fn0,                                                    // 23
    get_size: unsafe extern "system" fn(*mut Object) -> usize,         // 24
    get_native: unsafe extern "system" fn(*mut Object) -> *mut c_void, // 25
}

unsafe fn vt<T>(o: *mut Object) -> &'static T {
    unsafe { &*((*o).vtbl as *const T) }
}

fn check(what: &str, result: i32) -> Result<()> {
    if result == AMF_OK {
        Ok(())
    } else {
        Err(format!("AMF {what} failed: {result}"))
    }
}

/// One lock for every call into the AMF runtime: after a settings change, one encoder thread
/// drains and drops the old encoder while another builds and feeds the new one, all on the
/// same D3D11 device. Building an encoder takes about 10 ms and dropping one 1-3 ms (measured
/// on a Radeon 680M). Reentrant per thread: `encode` collects inside its own lock, and an
/// encoder that fails halfway through `new` is dropped while its builder still holds it.
static AMF: Mutex<()> = Mutex::new(());
thread_local!(static HOLDING: Cell<bool> = const { Cell::new(false) });

struct AmfGuard(Option<MutexGuard<'static, ()>>);

fn amf_lock() -> AmfGuard {
    if HOLDING.get() {
        return AmfGuard(None);
    }
    let guard = AMF.lock().unwrap_or_else(PoisonError::into_inner);
    HOLDING.set(true);
    AmfGuard(Some(guard))
}

impl Drop for AmfGuard {
    fn drop(&mut self) {
        if self.0.is_some() {
            HOLDING.set(false);
        }
    }
}

struct Factory(*mut Object);
// The factory is a process-wide singleton the runtime keeps alive; it is safe to share.
unsafe impl Send for Factory {}
unsafe impl Sync for Factory {}

/// The runtime's factory, loaded once. `None` when no AMD driver with AMF is present.
fn factory() -> Option<*mut Object> {
    static FACTORY: OnceLock<Option<Factory>> = OnceLock::new();
    FACTORY
        .get_or_init(|| unsafe {
            let lib = LoadLibraryW(w!("amfrt64.dll")).ok()?;
            let query: unsafe extern "C" fn(*mut u64) -> i32 =
                std::mem::transmute(GetProcAddress(lib, s!("AMFQueryVersion"))?);
            let init: unsafe extern "C" fn(u64, *mut *mut Object) -> i32 =
                std::mem::transmute(GetProcAddress(lib, s!("AMFInit"))?);
            let mut runtime = 0u64;
            // 1.4 introduced every entry used here. Ask for the SDK version the bindings match,
            // or the runtime's own when it is older.
            if query(&mut runtime) != AMF_OK || runtime < (1 << 48 | 4 << 32) {
                return None;
            }
            let mut f = null_mut();
            (init(runtime.min(SDK_VERSION), &mut f) == AMF_OK && !f.is_null()).then_some(Factory(f))
        })
        .as_ref()
        .map(|f| f.0)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// An input texture and the AMF surface that wraps it, both made once per encoder.
struct Input {
    texture: ID3D11Texture2D,
    surface: *mut Object,
}

pub struct AmfEnc {
    context: *mut Object,
    encoder: *mut Object,
    inputs: Vec<Input>,
    next: usize,
    /// Frames submitted whose packet has not come out yet.
    in_flight: usize,
    /// When the encoder last made progress: a packet came out, or it got work while idle.
    progress: Instant,
    /// Since when every frame has found all inputs still held; `None` once one went in. A
    /// second of that means the encoder holds its surfaces for good.
    blocked: Option<Instant>,
    /// The encoder said it has nothing more after a drain.
    eof: bool,
    width: u32,
    height: u32,
    codec: Codec,
    props: Props,
}

// AMF objects may be used from any thread; every call goes through `amf_lock`.
unsafe impl Send for AmfEnc {}

/// A context on `gpu`'s device, released by `release_context`.
unsafe fn context(gpu: &Gpu) -> Result<(*mut Object, *mut Object)> {
    let factory = factory().ok_or("no AMD encoder runtime")?;
    unsafe {
        let mut context = null_mut();
        check(
            "context",
            (vt::<FactoryVtbl>(factory).create_context)(factory, &mut context),
        )?;
        let c = vt::<ContextVtbl>(context);
        if let Err(e) = check(
            "DirectX 11 setup",
            (c.init_dx11)(context, gpu.device.as_raw(), AMF_DX11_0),
        ) {
            release_context(context);
            return Err(e);
        }
        Ok((factory, context))
    }
}

unsafe fn release_context(context: *mut Object) {
    unsafe {
        let c = vt::<ContextVtbl>(context);
        (c.terminate)(context);
        (c.release)(context);
    }
}

/// Which of H.264, HEVC and AV1 (in `Codec::ALL` order) `gpu`'s AMF runtime has an encoder for,
/// or `None` without AMF.
pub fn codecs(gpu: &Gpu) -> Option<[bool; 3]> {
    let _amf = amf_lock();
    unsafe {
        let (factory, context) = context(gpu).ok()?;
        let f = vt::<FactoryVtbl>(factory);
        let found = Codec::ALL.map(|codec| {
            let id = wide(props(codec).component);
            let mut component = null_mut();
            let ok = (f.create_component)(factory, context, id.as_ptr(), &mut component) == AMF_OK
                && !component.is_null();
            if !component.is_null() {
                (vt::<ComponentVtbl>(component).release)(component);
            }
            ok
        });
        release_context(context);
        Some(found)
    }
}

impl AmfEnc {
    pub fn new(
        gpu: &Gpu,
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        let _amf = amf_lock();
        unsafe {
            let (factory, context) = context(gpu)?;
            let f = vt::<FactoryVtbl>(factory);
            // From here on, Drop releases whatever was created.
            let mut enc = AmfEnc {
                context,
                encoder: null_mut(),
                inputs: Vec::new(),
                next: 0,
                in_flight: 0,
                progress: Instant::now(),
                blocked: None,
                eof: false,
                width,
                height,
                codec,
                props: props(codec),
            };
            let c = vt::<ContextVtbl>(context);
            for _ in 0..INPUTS {
                let texture = nv12_texture(gpu, width, height)?;
                let mut surface = null_mut();
                check(
                    "wrap texture",
                    (c.create_surface_from_dx11_native)(
                        context,
                        texture.as_raw(),
                        &mut surface,
                        null_mut(),
                    ),
                )?;
                enc.inputs.push(Input { texture, surface });
            }
            let id = wide(enc.props.component);
            check(
                enc.props.component,
                (f.create_component)(factory, context, id.as_ptr(), &mut enc.encoder),
            )?;
            enc.configure(codec, fps, bitrate)?;
            let e = vt::<ComponentVtbl>(enc.encoder);
            check(
                "encoder start",
                (e.init)(enc.encoder, AMF_SURFACE_NV12, width as i32, height as i32),
            )?;
            Ok(enc)
        }
    }

    fn set(&self, name: &str, value: Variant) -> Result<()> {
        let name16 = wide(name);
        let e = unsafe { vt::<ComponentVtbl>(self.encoder) };
        check(name, unsafe {
            (e.set_property)(self.encoder, name16.as_ptr(), value)
        })
    }

    /// A property of this codec's encoder, by its name without the codec prefix.
    fn named(&self, name: &str) -> String {
        format!("{}{name}", self.props.prefix)
    }

    fn configure(&self, codec: Codec, fps: u32, bitrate: u32) -> Result<()> {
        let set = |name: &str, value| self.set(&self.named(name), value);
        let p = &self.props;
        // Usage first: it resets every other property to that usage's defaults.
        set("Usage", Variant::int(p.low_latency))?;
        set("Profile", Variant::int(p.profile))?;
        set(
            "FrameSize",
            Variant::pair(VARIANT_SIZE, self.width, self.height),
        )?;
        set("FrameRate", Variant::pair(VARIANT_RATE, fps, 1))?;
        set("RateControlMethod", Variant::int(p.latency_vbr))?;
        set("TargetBitrate", Variant::int(bitrate as i64))?;
        set("PeakBitrate", Variant::int(bitrate as i64 / 3 * 4))?;
        // A keyframe every second, no B-frames, and parameter sets on every keyframe: precise
        // clip cuts, no reordering delay, and every clip decodes on its own. HEVC and AV1 on
        // AMF have no B-frames in low-latency use.
        let second = Variant::int(fps as i64);
        match codec {
            Codec::H264 => {
                set("IDRPeriod", second)?;
                set("BPicturesPattern", Variant::int(0))?;
                set("HeaderInsertionSpacing", second)?;
            }
            Codec::Hevc => {
                set("GOPSize", second)?;
                set("GOPSPerIDR", Variant::int(1))?;
                set("HeaderInsertionMode", Variant::int(HEADERS_ON_KEYFRAMES))?;
            }
            Codec::Av1 => {
                set("GOPSize", second)?;
                set("HeaderInsertionMode", Variant::int(HEADERS_ON_KEYFRAMES))?;
                // Any size, instead of padding to 64x16 (1080 would come out as 1088).
                let _ = set("AlignmentMode", Variant::int(3));
            }
        }
        // Tuning that older drivers may not know; the defaults are fine there.
        let _ = set("VBVBufferSize", Variant::int(bitrate as i64));
        let _ = set("QualityPreset", Variant::int(p.speed));
        // The input is already BT.709 limited-range NV12; the same goes into the stream so
        // every player shows the same colours. The input primaries and transfer too: with
        // only the output ones, the H.264 encoder wrote colour primaries 0 (unspecified).
        let [
            in_profile,
            out_profile,
            in_primaries,
            out_primaries,
            in_transfer,
            out_transfer,
        ] = p.colour;
        for (name, value) in [
            (in_profile, COLOR_PROFILE_709),
            (out_profile, COLOR_PROFILE_709),
            (in_primaries, BT709),
            (out_primaries, BT709),
            (in_transfer, BT709),
            (out_transfer, BT709),
        ] {
            let _ = set(name, Variant::int(value));
        }
        let _ = match codec {
            Codec::H264 => set("FullRangeColor", Variant::boolean(false)),
            Codec::Hevc => set("NominalRange", Variant::int(0)),
            Codec::Av1 => Ok(()),
        };
        // QueryOutput answers at once (QueryTimeout 0, the default): letting the driver wait
        // instead held the capture thread past the next frame and lost up to a third of them
        // (measured 41-60 fps against 56-60 with encode()'s 1 ms sleeps), for the same CPU.
        let _ = set("QueryTimeout", Variant::int(0));
        Ok(())
    }

    /// The parameter sets with start codes (H.264, HEVC) or the sequence header OBU (AV1), for
    /// the MP4 sample description.
    pub fn sequence_header(&self) -> Result<Vec<u8>> {
        let _amf = amf_lock();
        unsafe {
            let e = vt::<ComponentVtbl>(self.encoder);
            let mut v = Variant::int(0);
            let name = wide(&self.named("ExtraData"));
            check(
                "sequence header",
                (e.get_property)(self.encoder, name.as_ptr(), &mut v),
            )?;
            let object = v.value.interface;
            if object.is_null() {
                return Err("AMF sequence header is empty".into());
            }
            // The variant holds a reference to the interface; read it, then let it go.
            let bytes = buffer_bytes(object);
            (vt::<DataVtbl>(object).release)(object);
            bytes
        }
    }

    /// Starts encoding the NV12 picture in `src` and returns the packets of earlier frames that
    /// are ready, without waiting for the GPU. When the encoder still holds
    /// every input texture, the frame is dropped, so a GPU busy with the game records fewer
    /// frames instead of stalling. An encoder that makes no progress for a second is broken:
    /// the error makes the recorder stop using it.
    pub fn encode(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, time: i64) -> Result<Vec<Packet>> {
        let _amf = amf_lock();
        let mut packets = self.collect()?;
        if self.in_flight > 0 && self.progress.elapsed() >= STUCK {
            return Err("AMF encoder produced no frame within 1 s".into());
        }
        // The next input whose surface the encoder no longer holds. A packet coming out does not
        // mean the encoder released the surface; submitting one it still holds breaks the
        // driver. With none free, this frame is dropped.
        let Some(slot) = (0..INPUTS)
            .map(|i| (self.next + i) % INPUTS)
            .find(|&i| self.in_flight < INPUTS && only_ours(self.inputs[i].surface))
        else {
            if self.blocked.get_or_insert_with(Instant::now).elapsed() >= STUCK {
                return Err("AMF encoder kept every input for 1 s".into());
            }
            return Ok(packets);
        };
        let input = &self.inputs[slot];
        unsafe {
            gpu.ctx.CopyResource(&input.texture, src);
            // Submit the copy now, so the encoder does not wait for the queue to flush.
            gpu.ctx.Flush();
            (vt::<DataVtbl>(input.surface).set_pts)(input.surface, time);
            let e = vt::<ComponentVtbl>(self.encoder);
            match (e.submit_input)(self.encoder, input.surface) {
                AMF_INPUT_FULL => return Ok(packets),
                r => check("submit", r)?,
            }
        }
        if self.in_flight == 0 {
            self.progress = Instant::now();
        }
        self.in_flight += 1;
        self.blocked = None;
        self.next = (slot + 1) % INPUTS;
        packets.extend(self.collect()?);
        Ok(packets)
    }

    /// The packets that are ready now.
    pub fn collect(&mut self) -> Result<Vec<Packet>> {
        let _amf = amf_lock();
        let mut packets = Vec::new();
        while let Some(packet) = self.poll()? {
            self.in_flight = self.in_flight.saturating_sub(1);
            self.progress = Instant::now();
            packets.push(packet);
        }
        Ok(packets)
    }

    /// Waits for the packets of every frame still in the encoder, when it stops: Drain, then
    /// outputs until the encoder reports the end. The lock is not held while waiting, so a
    /// new encoder on another thread goes on.
    pub fn drain(&mut self) -> Result<Vec<Packet>> {
        let mut packets = Vec::new();
        if self.in_flight == 0 {
            return Ok(packets);
        }
        {
            let _amf = amf_lock();
            let e = unsafe { vt::<ComponentVtbl>(self.encoder) };
            check("drain", unsafe { (e.drain)(self.encoder) })?;
            self.progress = Instant::now();
        }
        loop {
            packets.extend(self.collect()?);
            if self.in_flight == 0 || self.eof {
                return Ok(packets);
            }
            if self.progress.elapsed() >= STUCK {
                return Err("AMF encoder produced no frame within 1 s".into());
            }
            // A frame takes a few milliseconds; Rust's sleep uses a high-resolution timer.
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// One output if the encoder has one ready. A returned object is always used and released,
    /// whatever status came with it.
    fn poll(&mut self) -> Result<Option<Packet>> {
        unsafe {
            let e = vt::<ComponentVtbl>(self.encoder);
            let mut data = null_mut();
            let result = (e.query_output)(self.encoder, &mut data);
            self.eof |= result == AMF_EOF;
            if data.is_null() {
                return match result {
                    AMF_OK | AMF_REPEAT | AMF_NEED_MORE_INPUT | AMF_EOF => Ok(None),
                    r => check("output", r).map(|()| None),
                };
            }
            let d = vt::<DataVtbl>(data);
            let mut kind = Variant::int(-1);
            let output_type = wide(self.props.output_type);
            let keyframe = (d.get_property)(data, output_type.as_ptr(), &mut kind) == AMF_OK
                && kind.kind == VARIANT_INT64
                && kind.value.int == OUTPUT_TYPE_KEY;
            let time = (d.get_pts)(data);
            let bytes = buffer_bytes(data);
            (d.release)(data);
            bytes.map(|mut data| {
                if keyframe && self.codec == Codec::H264 {
                    crate::mp4::fix_h264_primaries(&mut data);
                }
                Some(Packet {
                    data,
                    keyframe,
                    time,
                })
            })
        }
    }
}

/// True when Clipper holds the only reference to `surface`: the encoder is done with it.
fn only_ours(surface: *mut Object) -> bool {
    unsafe {
        let d = vt::<DataVtbl>(surface);
        // Acquire returns the new count: ours plus this temporary one.
        let count = (d.acquire)(surface);
        (d.release)(surface);
        count == 2
    }
}

/// Copies the bytes of an AMFData that is an AMFBuffer.
unsafe fn buffer_bytes(data: *mut Object) -> Result<Vec<u8>> {
    unsafe {
        let mut buffer = null_mut();
        check(
            "buffer",
            (vt::<DataVtbl>(data).query_interface)(data, &IID_AMF_BUFFER, &mut buffer),
        )?;
        let b = vt::<DataVtbl>(buffer);
        let (ptr, size) = ((b.get_native)(buffer), (b.get_size)(buffer));
        let bytes = if ptr.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr as *const u8, size).to_vec()
        };
        (b.release)(buffer);
        Ok(bytes)
    }
}

impl Drop for AmfEnc {
    fn drop(&mut self) {
        let _amf = amf_lock();
        unsafe {
            for input in &self.inputs {
                (vt::<DataVtbl>(input.surface).release)(input.surface);
            }
            if !self.encoder.is_null() {
                let e = vt::<ComponentVtbl>(self.encoder);
                (e.terminate)(self.encoder);
                (e.release)(self.encoder);
            }
            if !self.context.is_null() {
                release_context(self.context);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// The vtable entries sit at the indices the AMF 1.5.3 headers declare.
    #[test]
    fn vtable_layouts_match_the_headers() {
        let at = |offset: usize| offset / size_of::<usize>();
        assert_eq!(at(offset_of!(ContextVtbl, terminate)), 13);
        assert_eq!(at(offset_of!(ContextVtbl, init_dx11)), 18);
        assert_eq!(
            at(offset_of!(ContextVtbl, create_surface_from_dx11_native)),
            49
        );
        assert_eq!(at(offset_of!(ComponentVtbl, set_property)), 3);
        assert_eq!(at(offset_of!(ComponentVtbl, init)), 17);
        assert_eq!(at(offset_of!(ComponentVtbl, terminate)), 19);
        assert_eq!(at(offset_of!(ComponentVtbl, drain)), 20);
        assert_eq!(at(offset_of!(ComponentVtbl, submit_input)), 22);
        assert_eq!(at(offset_of!(ComponentVtbl, query_output)), 23);
        assert_eq!(at(offset_of!(DataVtbl, acquire)), 0);
        assert_eq!(at(offset_of!(DataVtbl, release)), 1);
        assert_eq!(at(offset_of!(DataVtbl, set_pts)), 19);
        assert_eq!(at(offset_of!(DataVtbl, get_size)), 24);
        assert_eq!(at(offset_of!(DataVtbl, get_native)), 25);
        // AMFVariantStruct: a 4-byte type tag, then a 16-byte union aligned to 8.
        assert_eq!(size_of::<Variant>(), 24);
        assert_eq!(offset_of!(Variant, value), 8);
        assert_eq!(size_of::<Guid>(), 16);
    }

    /// A thread that holds the AMF lock can take it again (an encoder dropped inside `new`),
    /// and releasing the outer guard frees it for other threads.
    #[test]
    fn amf_lock_is_reentrant_per_thread() {
        let outer = amf_lock();
        let inner = amf_lock();
        drop(inner);
        assert!(
            HOLDING.get(),
            "the inner guard must not release the outer one"
        );
        drop(outer);
        assert!(!HOLDING.get());
        let other = std::thread::spawn(|| drop(amf_lock()));
        other.join().unwrap();
    }

    /// Encoders restart on settings changes, fallbacks and GPU switches; 60 of them must keep
    /// every frame and not leave memory behind. Needs an AMD GPU:
    /// `cargo test --release churn -- --ignored --nocapture`, watching the process's memory.
    #[test]
    #[ignore]
    fn churn() {
        let gpu = Gpu::new("AMD Radeon(TM) Graphics").unwrap();
        let src = nv12_texture(&gpu, 1920, 1080).unwrap();
        for i in 0..60 {
            let built = Instant::now();
            let mut enc = AmfEnc::new(&gpu, Codec::H264, 1920, 1080, 60, 16_000_000).unwrap();
            enc.sequence_header().unwrap();
            let built = built.elapsed();
            let mut packets = Vec::new();
            for f in 0..60 {
                packets.extend(enc.encode(&gpu, &src, f * 166_666).unwrap());
                // Frames arrive at 60 fps, as from capture.
                std::thread::sleep(Duration::from_micros(16_666));
            }
            packets.extend(enc.drain().unwrap());
            // At 60 fps no frame is dropped; each comes out once, in order, a keyframe first.
            assert_eq!(packets.len(), 60);
            assert!(packets[0].keyframe);
            assert!(packets.windows(2).all(|p| p[0].time < p[1].time));
            let dropped = Instant::now();
            drop(enc);
            eprintln!(
                "encoder {i}: {} packets, built in {:.1} ms, dropped in {:.1} ms",
                packets.len(),
                built.as_secs_f64() * 1000.0,
                dropped.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    /// Encoder restarts sped up: one thread encodes at 60 fps while another builds the next
    /// encoder and a third drains and drops the previous one, every 0.2 s.
    /// 0.2.3 crashed inside the driver after this overlap. Needs an AMD GPU:
    /// `cargo test --release overlap -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn overlapping_encoders_do_not_crash() {
        use std::sync::{Arc, mpsc};
        let gpu = Arc::new(Gpu::new("AMD Radeon(TM) Graphics").unwrap());
        let (spare_tx, spare_rx) = mpsc::sync_channel::<AmfEnc>(1);
        let (done_tx, done_rx) = mpsc::channel::<AmfEnc>();
        let builder = {
            let gpu = gpu.clone();
            std::thread::spawn(move || {
                for _ in 0..300 {
                    let enc = AmfEnc::new(&gpu, Codec::H264, 1920, 1080, 60, 16_000_000).unwrap();
                    enc.sequence_header().unwrap();
                    if spare_tx.send(enc).is_err() {
                        return;
                    }
                }
            })
        };
        let finisher = std::thread::spawn(move || {
            let mut n = 0;
            for mut enc in done_rx {
                enc.drain().unwrap();
                n += 1;
            }
            n
        });
        let src = nv12_texture(&gpu, 1920, 1080).unwrap();
        let mut enc = spare_rx.recv().unwrap();
        let mut frame = 0i64;
        for next in spare_rx.iter() {
            for _ in 0..12 {
                enc.encode(&gpu, &src, frame * 166_666).unwrap();
                frame += 1;
                std::thread::sleep(Duration::from_micros(16_666));
            }
            done_tx.send(std::mem::replace(&mut enc, next)).unwrap();
        }
        drop(done_tx);
        builder.join().unwrap();
        eprintln!(
            "{} encoders finished, {frame} frames",
            finisher.join().unwrap()
        );
    }

    /// A busy screen right after 40 s of a still one stays near the target bitrate from its
    /// first second. Needs an AMD GPU (about 2 minutes):
    /// `cargo test --release bitrate_after_still -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bitrate_after_still_screen_stays_near_target() {
        let gpu = Gpu::new("AMD Radeon(TM) Graphics").unwrap();
        let supported = codecs(&gpu).unwrap();
        for codec in Codec::ALL
            .into_iter()
            .zip(supported)
            .filter_map(|(c, ok)| ok.then_some(c))
        {
            bitrate_after_still(&gpu, codec);
        }
    }

    fn bitrate_after_still(gpu: &Gpu, codec: Codec) {
        let (w, h) = (1920usize, 1080usize);
        let src = nv12_texture(gpu, w as u32, h as u32).unwrap();
        let mut enc = AmfEnc::new(gpu, codec, w as u32, h as u32, 60, 15_000_000).unwrap();
        let mut pixels = vec![128u8; w * h * 3 / 2];
        let upload = |pixels: &[u8]| unsafe {
            gpu.ctx
                .UpdateSubresource(&src, 0, None, pixels.as_ptr().cast(), w as u32, 0);
        };
        let mut packets = Vec::new();
        let mut time = 0;
        // A still screen: one frame a second, in real time.
        upload(&pixels);
        for _ in 0..40 {
            packets.extend(enc.encode(gpu, &src, time).unwrap());
            time += 10_000_000;
            std::thread::sleep(Duration::from_secs(1));
        }
        // Then 10 s of flat 16x16 blocks of random brightness, new every frame.
        let start = time;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut blocks = vec![0u8; (w / 16) * (h / 16 + 1)];
        for _ in 0..10 * 60 {
            for b in blocks.iter_mut() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *b = seed as u8;
            }
            for (i, p) in pixels[..w * h].iter_mut().enumerate() {
                *p = blocks[(i / w / 16) * (w / 16) + (i % w) / 16];
            }
            upload(&pixels);
            packets.extend(enc.encode(gpu, &src, time).unwrap());
            time += 166_666;
            std::thread::sleep(Duration::from_micros(16_666));
        }
        packets.extend(enc.drain().unwrap());
        let mut per_second = [0usize; 10];
        for p in packets.iter().filter(|p| p.time >= start) {
            per_second[((p.time - start) / 10_000_000).min(9) as usize] += p.data.len();
        }
        let mbps: Vec<f64> = per_second.iter().map(|&b| b as f64 * 8.0 / 1e6).collect();
        eprintln!("{codec:?} Mbps per second: {mbps:.1?}");
        // The peak is a third over the 15 Mbps target.
        assert!(mbps.iter().all(|&m| m < 20.0), "{codec:?}: {mbps:.1?}");
    }
}
