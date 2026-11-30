//! NVIDIA's encoder driven directly through the driver's NVENC API on our D3D11 device.
//!
//! Media Foundation's NVIDIA encoder wrapper costs about 130 MB of system memory per session;
//! talking to NVENC directly keeps its buffers in video memory. NV12 frames are copied
//! GPU-to-GPU into a registered texture and encoded synchronously on the recorder's encoder
//! thread. H.264 and HEVC come out as Annex B with the parameter sets repeated on every IDR, AV1
//! as OBUs with the sequence header on every keyframe.
//!
//! The structs below are the parts of the NVENC SDK 12.1 header (nvEncodeAPI.h) that Clipper
//! fills in: the named fields keep the header's order, the rest is reserved space so every
//! struct has the header's size. C enums are plain integers, so whatever the driver writes
//! back is a valid value. The asserts at the bottom pin each size and offset to the header.

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, Interface, s, w};

use crate::capture::{Gpu, nv12_texture};
use crate::config::Codec;
use crate::encoder::Packet;

type Result<T> = std::result::Result<T, String>;

const API_VERSION: u32 = 12 | 1 << 24;
/// NVENCAPI_STRUCT_VERSION(v), plus bit 31 where the header sets it.
const fn ver(v: u32, high: bool) -> u32 {
    API_VERSION | v << 16 | 0x7 << 28 | if high { 1 << 31 } else { 0 }
}

type Status = i32;
const SUCCESS: Status = 0;
const NO_ENCODE_DEVICE: Status = 1;
const UNSUPPORTED_DEVICE: Status = 2;

/// Outcome of probing a GPU's direct-API codec support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Definite support list (including all-false when no NVENC driver or hardware exists).
    Known([bool; 3]),
    /// Inconclusive right now (for example, another app holds all NVENC sessions); retry later.
    Retry,
}

fn is_permanent_open_error(status: Status) -> bool {
    matches!(status, NO_ENCODE_DEVICE | UNSUPPORTED_DEVICE)
}

const DEVICE_TYPE_DIRECTX: u32 = 0;
const INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
const INPUT_IMAGE: u32 = 0;
const BUFFER_FORMAT_NV12: u32 = 1;
const PIC_STRUCT_FRAME: u32 = 1;
const PIC_TYPE_IDR: u32 = 3;
const RC_VBR: u32 = 1;
const TUNING_LOW_LATENCY: u32 = 2;
const VUI_VIDEO_FORMAT_UNSPECIFIED: u32 = 5;
const VUI_BT709: u32 = 1;
/// The first bitfield word of the codec configs: repeatSPSPPS (H.264 bit 12, HEVC bit 7) and
/// repeatSeqHdr (AV1 bit 5) put the parameter sets before every IDR.
const REPEAT_SPS_PPS_H264: u32 = 1 << 12;
const REPEAT_SPS_PPS_HEVC: u32 = 1 << 7;
const REPEAT_SEQ_HDR_AV1: u32 = 1 << 5;
const OUTPUT_ANNEX_B_AV1: u32 = 1;

const CODEC_H264: GUID = GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
const CODEC_HEVC: GUID = GUID::from_u128(0x790cdc88_4522_4d7b_9425_bda9975f7603);
const CODEC_AV1: GUID = GUID::from_u128(0x0a352289_0aa7_4759_862d_5d15cd16d254);
const PRESET_P4: GUID = GUID::from_u128(0x90a7b826_df06_4862_b9d2_cd6d73a08681);
const PROFILE_H264_HIGH: GUID = GUID::from_u128(0xe7cbc309_4f7a_4b89_af2a_d537c92be310);
const PROFILE_HEVC_MAIN: GUID = GUID::from_u128(0xb514c39a_b55b_40fa_878f_f1253b4dfdec);
const PROFILE_AV1_MAIN: GUID = GUID::from_u128(0x5f2a39f5_f14e_4f95_9a9e_b76d568fcf97);

fn codec_guid(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => CODEC_H264,
        Codec::Hevc => CODEC_HEVC,
        Codec::Av1 => CODEC_AV1,
    }
}

type Session = *mut c_void;
type Fn1<T> = Option<unsafe extern "system" fn(Session, *mut T) -> Status>;
type FnPtr = Option<unsafe extern "system" fn(Session, *mut c_void) -> Status>;

/// NV_ENCODE_API_FUNCTION_LIST: the entries Clipper calls by name, the others as padding.
#[repr(C)]
struct Functions {
    version: u32,
    _reserved: u32,
    _a0: usize,
    get_encode_guid_count: Fn1<u32>,
    _a1: [usize; 2],
    get_encode_guids:
        Option<unsafe extern "system" fn(Session, *mut GUID, u32, *mut u32) -> Status>,
    _a2: [usize; 6],
    initialize_encoder: Fn1<InitializeParams>,
    _b: [usize; 2],
    create_bitstream_buffer: Fn1<CreateBitstream>,
    destroy_bitstream_buffer: FnPtr,
    encode_picture: Fn1<PicParams>,
    lock_bitstream: Fn1<LockBitstream>,
    unlock_bitstream: FnPtr,
    _c: [usize; 3],
    get_sequence_params: Fn1<SequenceParams>,
    _d: [usize; 2],
    map_input_resource: Fn1<MapInput>,
    unmap_input_resource: FnPtr,
    destroy_encoder: Option<unsafe extern "system" fn(Session) -> Status>,
    _e: usize,
    open_encode_session_ex:
        Option<unsafe extern "system" fn(*mut OpenSessionParams, *mut Session) -> Status>,
    register_resource: Fn1<RegisterResource>,
    unregister_resource: FnPtr,
    _f: [usize; 7],
    get_encode_preset_config_ex:
        Option<unsafe extern "system" fn(Session, GUID, GUID, u32, *mut PresetConfig) -> Status>,
    _g: [usize; 3],
    _reserved2: [usize; 275],
}

#[repr(C)]
struct OpenSessionParams {
    version: u32,
    device_type: u32,
    device: *mut c_void,
    _reserved: *mut c_void,
    api_version: u32,
    _rest: [u32; 253],
    _reserved2: [usize; 64],
}

/// NV_ENC_RC_PARAMS, 128 bytes.
#[repr(C)]
struct RcParams {
    version: u32,
    rate_control_mode: u32,
    const_qp: [u32; 3],
    average_bit_rate: u32,
    max_bit_rate: u32,
    vbv_buffer_size: u32,
    _rest: [u32; 24],
}

/// NV_ENC_CONFIG_H264_VUI_PARAMETERS.
#[repr(C)]
struct Vui {
    overscan_info_present_flag: u32,
    overscan_info: u32,
    video_signal_type_present_flag: u32,
    video_format: u32,
    video_full_range_flag: u32,
    colour_description_present_flag: u32,
    colour_primaries: u32,
    transfer_characteristics: u32,
    colour_matrix: u32,
    _rest: [u32; 19],
}

/// NV_ENC_CONFIG_H264, as the first member of the NV_ENC_CODEC_CONFIG union (1792 bytes).
#[repr(C)]
struct H264Config {
    flags: u32,
    level: u32,
    idr_period: u32,
    _a: [u32; 15],
    vui: Vui,
    _rest: [u32; 402],
}

/// NV_ENC_CONFIG_HEVC over the same union.
#[repr(C)]
struct HevcConfig {
    _level_tier_cu: [u32; 4],
    flags: u32,
    idr_period: u32,
    _a: [u32; 10],
    vui: Vui,
    _rest: [u32; 404],
}

/// NV_ENC_CONFIG_AV1 over the same union.
#[repr(C)]
struct Av1Config {
    _level_tier_part: [u32; 4],
    flags: u32,
    idr_period: u32,
    _a: [u32; 11],
    color_primaries: u32,
    transfer_characteristics: u32,
    matrix_coefficients: u32,
    color_range: u32,
    chroma_sample_position: u32,
    _rest: [u32; 426],
}

/// NV_ENC_CONFIG.
#[repr(C)]
struct Config {
    version: u32,
    profile_guid: GUID,
    gop_length: u32,
    frame_interval_p: i32,
    _mono_chrome_encoding: u32,
    _frame_field_mode: u32,
    _mv_precision: u32,
    rc: RcParams,
    h264: H264Config,
    _reserved: [u32; 278],
    _reserved2: [usize; 64],
}

#[repr(C)]
struct PresetConfig {
    version: u32,
    config: Config,
    _reserved: [u32; 255],
    _reserved2: [usize; 64],
}

#[repr(C)]
struct InitializeParams {
    version: u32,
    encode_guid: GUID,
    preset_guid: GUID,
    encode_width: u32,
    encode_height: u32,
    dar_width: u32,
    dar_height: u32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    _enable_encode_async: u32,
    enable_ptd: u32,
    _flags: u32,
    _priv_data_size: u32,
    _priv_data: *mut c_void,
    encode_config: *mut Config,
    max_encode_width: u32,
    max_encode_height: u32,
    _me_hints: [usize; 4],
    tuning_info: u32,
    _rest: [u32; 417],
}

#[repr(C)]
struct RegisterResource {
    version: u32,
    resource_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    sub_resource_index: u32,
    resource_to_register: *mut c_void,
    registered_resource: *mut c_void,
    buffer_format: u32,
    buffer_usage: u32,
    _rest: [u32; 372],
}

#[repr(C)]
struct CreateBitstream {
    version: u32,
    _size: u32,
    _memory_heap: u32,
    _reserved: u32,
    bitstream_buffer: *mut c_void,
    _rest: [usize; 94],
}

#[repr(C)]
struct SequenceParams {
    version: u32,
    in_buffer_size: u32,
    _sps_id: u32,
    _pps_id: u32,
    sps_pps_buffer: *mut c_void,
    out_sps_pps_payload_size: *mut u32,
    _rest: [u32; 378],
}

#[repr(C)]
struct MapInput {
    version: u32,
    _sub_resource_index: u32,
    _input_resource: *mut c_void,
    registered_resource: *mut c_void,
    mapped_resource: *mut c_void,
    _mapped_buffer_fmt: u32,
    _rest: [u32; 377],
}

#[repr(C)]
struct PicParams {
    version: u32,
    input_width: u32,
    input_height: u32,
    _input_pitch: u32,
    _encode_pic_flags: u32,
    frame_idx: u32,
    input_time_stamp: u64,
    _input_duration: u64,
    input_buffer: *mut c_void,
    output_bitstream: *mut c_void,
    _completion_event: *mut c_void,
    buffer_fmt: u32,
    picture_struct: u32,
    _picture_type: u32,
    _rest: [u32; 821],
}

#[repr(C)]
struct LockBitstream {
    version: u32,
    _flags: u32,
    output_bitstream: *mut c_void,
    _slice_offsets: *mut u32,
    _frame_idx: u32,
    _hw_encode_status: u32,
    _num_slices: u32,
    bitstream_size_in_bytes: u32,
    _output_time_stamp: u64,
    _output_duration: u64,
    bitstream_buffer_ptr: *mut c_void,
    picture_type: u32,
    _rest: [u32; 371],
}

/// A zero-filled NVENC struct: every field above is an integer or a pointer, so zero is valid,
/// and the API wants zero in everything it is not told about. Boxed: some are kilobytes.
fn zeroed<T>() -> Box<T> {
    unsafe { Box::new(std::mem::zeroed()) }
}

struct Api(Functions);
// The function table is immutable after loading.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// The driver's function table, loaded once. `None` when no NVIDIA driver with NVENC is present.
fn api() -> Option<&'static Functions> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = LoadLibraryW(w!("nvEncodeAPI64.dll")).ok()?;
        let max: unsafe extern "system" fn(*mut u32) -> Status = std::mem::transmute(
            GetProcAddress(lib, s!("NvEncodeAPIGetMaxSupportedVersion"))?,
        );
        let create: unsafe extern "system" fn(*mut Functions) -> Status =
            std::mem::transmute(GetProcAddress(lib, s!("NvEncodeAPICreateInstance"))?);
        let mut version = 0;
        if max(&mut version) != SUCCESS || version < (12 << 4 | 1) {
            return None;
        }
        let mut list = zeroed::<Functions>();
        list.version = ver(2, false);
        (create(&mut *list) == SUCCESS).then_some(Api(*list))
    })
    .as_ref()
    .map(|a| &a.0)
}

fn check(what: &str, status: Status) -> Result<()> {
    if status == SUCCESS {
        Ok(())
    } else {
        Err(format!("NVENC {what} failed: status {status}"))
    }
}

macro_rules! call {
    ($api:expr, $f:ident) => {
        $api.$f
            .ok_or(concat!("NVENC driver lacks ", stringify!($f)))?
    };
}

pub struct NvEnc {
    api: &'static Functions,
    session: Session,
    input: ID3D11Texture2D,
    registered: *mut c_void,
    bitstream: *mut c_void,
    width: u32,
    height: u32,
    frame: u32,
}

// An NVENC session may be used from any thread as long as calls are not concurrent; only the
// recorder's encoder thread uses it.
unsafe impl Send for NvEnc {}

enum OpenError {
    Missing(&'static str),
    Status(Status),
}

fn open_status(api: &Functions, gpu: &Gpu) -> std::result::Result<Session, OpenError> {
    let mut session = null_mut();
    unsafe {
        let mut open = zeroed::<OpenSessionParams>();
        open.version = ver(1, false);
        open.device_type = DEVICE_TYPE_DIRECTX;
        open.device = gpu.device.as_raw();
        open.api_version = API_VERSION;
        let open_fn = api.open_encode_session_ex.ok_or(OpenError::Missing(
            "NVENC driver lacks open_encode_session_ex",
        ))?;
        let status = open_fn(&mut *open, &mut session);
        if status != SUCCESS {
            // The API requires destroying even a session that failed to open (for
            // example when another app holds all of GeForce's encoder sessions).
            if !session.is_null()
                && let Some(destroy) = api.destroy_encoder
            {
                destroy(session);
            }
            return Err(OpenError::Status(status));
        }
    }
    Ok(session)
}

/// Opens an encode session on `gpu`'s device.
fn open(api: &Functions, gpu: &Gpu) -> Result<Session> {
    open_status(api, gpu).map_err(|e| match e {
        OpenError::Missing(msg) => msg.to_string(),
        OpenError::Status(s) => format!("NVENC open session failed: status {s}"),
    })
}

/// Which of H.264, HEVC and AV1 (in `Codec::ALL` order) `gpu`'s NVENC encodes, or `Probe::Retry`
/// when opening a probe session failed transiently (for example, all sessions busy).
pub fn codecs(gpu: &Gpu) -> Probe {
    let Some(api) = api() else {
        return Probe::Known([false; 3]);
    };
    let session = match open_status(api, gpu) {
        Ok(s) => s,
        Err(OpenError::Missing(msg)) => {
            crate::log(&format!("NVENC unavailable: {msg}"));
            return Probe::Known([false; 3]);
        }
        Err(OpenError::Status(status)) => {
            crate::log(&format!(
                "NVENC unavailable: NVENC open session failed: status {status}"
            ));
            return if is_permanent_open_error(status) {
                Probe::Known([false; 3])
            } else {
                Probe::Retry
            };
        }
    };
    // The driver fills the list only when asked for exactly as many as it counts: a larger
    // array comes back as zeros.
    let found = unsafe {
        let (mut total, mut count) = (0u32, 0u32);
        let mut guids = Vec::new();
        let listed = match (api.get_encode_guid_count, api.get_encode_guids) {
            (Some(count_them), Some(list)) => {
                count_them(session, &mut total) == SUCCESS && {
                    guids.resize(total as usize, GUID::zeroed());
                    list(session, guids.as_mut_ptr(), total, &mut count) == SUCCESS
                }
            }
            _ => false,
        };
        if let Some(destroy) = api.destroy_encoder {
            destroy(session);
        }
        guids.truncate(count as usize);
        listed.then_some(guids)
    };
    match found {
        Some(found) => Probe::Known(Codec::ALL.map(|c| found.contains(&codec_guid(c)))),
        None => {
            crate::log("NVENC lists no formats");
            Probe::Retry
        }
    }
}

impl NvEnc {
    pub fn new(
        gpu: &Gpu,
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        let api = api().ok_or("no NVIDIA encoder driver")?;
        let input = nv12_texture(gpu, width, height)?;
        let session = open(api, gpu)?;
        // From here on, Drop closes the session whatever fails next.
        let mut enc = NvEnc {
            api,
            session,
            input,
            registered: null_mut(),
            bitstream: null_mut(),
            width,
            height,
            frame: 0,
        };
        enc.configure(codec, fps, bitrate)?;
        enc.buffers()?;
        Ok(enc)
    }

    fn configure(&mut self, codec: Codec, fps: u32, bitrate: u32) -> Result<()> {
        let api = self.api;
        let guid = codec_guid(codec);
        unsafe {
            let mut preset = zeroed::<PresetConfig>();
            preset.version = ver(4, true);
            preset.config.version = ver(8, true);
            check(
                "preset",
                call!(api, get_encode_preset_config_ex)(
                    self.session,
                    guid,
                    PRESET_P4,
                    TUNING_LOW_LATENCY,
                    &mut *preset,
                ),
            )?;
            let cfg = &mut preset.config;
            // A keyframe every second and no B-frames: precise clip cuts, no reordering delay.
            cfg.gop_length = fps;
            cfg.frame_interval_p = 1;
            cfg.rc.rate_control_mode = RC_VBR;
            cfg.rc.average_bit_rate = bitrate;
            cfg.rc.max_bit_rate = bitrate / 3 * 4;
            cfg.rc.vbv_buffer_size = bitrate;
            // Every clip starts on a keyframe that carries the parameter sets it needs. The
            // input is already BT.709 limited-range NV12; say so in the stream, as every other
            // encoder does, so players never guess BT.601.
            let vui = |vui: &mut Vui| {
                vui.video_signal_type_present_flag = 1;
                vui.video_format = VUI_VIDEO_FORMAT_UNSPECIFIED;
                vui.video_full_range_flag = 0;
                vui.colour_description_present_flag = 1;
                vui.colour_primaries = VUI_BT709;
                vui.transfer_characteristics = VUI_BT709;
                vui.colour_matrix = VUI_BT709;
            };
            match codec {
                Codec::H264 => {
                    cfg.profile_guid = PROFILE_H264_HIGH;
                    let h264 = &mut cfg.h264;
                    h264.idr_period = fps;
                    h264.flags |= REPEAT_SPS_PPS_H264;
                    vui(&mut h264.vui);
                }
                Codec::Hevc => {
                    cfg.profile_guid = PROFILE_HEVC_MAIN;
                    let hevc = &mut *(&mut cfg.h264 as *mut H264Config as *mut HevcConfig);
                    hevc.idr_period = fps;
                    hevc.flags |= REPEAT_SPS_PPS_HEVC;
                    vui(&mut hevc.vui);
                }
                Codec::Av1 => {
                    cfg.profile_guid = PROFILE_AV1_MAIN;
                    let av1 = &mut *(&mut cfg.h264 as *mut H264Config as *mut Av1Config);
                    av1.idr_period = fps;
                    av1.flags = (av1.flags | REPEAT_SEQ_HDR_AV1) & !OUTPUT_ANNEX_B_AV1;
                    av1.color_primaries = VUI_BT709;
                    av1.transfer_characteristics = VUI_BT709;
                    av1.matrix_coefficients = VUI_BT709;
                    av1.color_range = 0;
                    av1.chroma_sample_position = 0;
                }
            }

            let mut init = zeroed::<InitializeParams>();
            init.version = ver(6, true);
            init.encode_guid = guid;
            init.preset_guid = PRESET_P4;
            init.encode_width = self.width;
            init.encode_height = self.height;
            init.dar_width = self.width;
            init.dar_height = self.height;
            init.max_encode_width = self.width;
            init.max_encode_height = self.height;
            init.frame_rate_num = fps;
            init.frame_rate_den = 1;
            init.enable_ptd = 1;
            init.tuning_info = TUNING_LOW_LATENCY;
            init.encode_config = cfg;
            check(
                "initialize",
                call!(api, initialize_encoder)(self.session, &mut *init),
            )
        }
    }

    fn buffers(&mut self) -> Result<()> {
        let api = self.api;
        unsafe {
            let mut reg = zeroed::<RegisterResource>();
            reg.version = ver(4, false);
            reg.resource_type = INPUT_RESOURCE_TYPE_DIRECTX;
            reg.width = self.width;
            reg.height = self.height;
            reg.resource_to_register = self.input.as_raw();
            reg.buffer_format = BUFFER_FORMAT_NV12;
            reg.buffer_usage = INPUT_IMAGE;
            check(
                "register texture",
                call!(api, register_resource)(self.session, &mut *reg),
            )?;
            self.registered = reg.registered_resource;

            let mut out = zeroed::<CreateBitstream>();
            out.version = ver(1, false);
            check(
                "bitstream buffer",
                call!(api, create_bitstream_buffer)(self.session, &mut *out),
            )?;
            self.bitstream = out.bitstream_buffer;
            Ok(())
        }
    }

    /// The parameter sets with start codes (H.264, HEVC) or the sequence header OBU (AV1).
    pub fn sequence_header(&self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; 512];
        let mut size = 0u32;
        unsafe {
            let mut payload = zeroed::<SequenceParams>();
            payload.version = ver(1, false);
            payload.in_buffer_size = buf.len() as u32;
            payload.sps_pps_buffer = buf.as_mut_ptr().cast();
            payload.out_sps_pps_payload_size = &mut size;
            check(
                "sequence header",
                call!(self.api, get_sequence_params)(self.session, &mut *payload),
            )?;
        }
        buf.truncate(size as usize);
        Ok(buf)
    }

    /// Encodes the NV12 picture in `src` and returns the frame, waiting for the GPU (a few
    /// milliseconds at 1080p).
    pub fn encode(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, time: i64) -> Result<Packet> {
        let api = self.api;
        unsafe {
            gpu.ctx.CopyResource(&self.input, src);
            // Submit the copy now; otherwise NVENC waits for the queue to flush on its own.
            gpu.ctx.Flush();

            let mut map = zeroed::<MapInput>();
            map.version = ver(4, false);
            map.registered_resource = self.registered;
            check(
                "map input",
                call!(api, map_input_resource)(self.session, &mut *map),
            )?;
            let mapped = map.mapped_resource;

            let mut pic = zeroed::<PicParams>();
            pic.version = ver(6, true);
            pic.input_width = self.width;
            pic.input_height = self.height;
            pic.frame_idx = self.frame;
            pic.input_time_stamp = time as u64;
            pic.input_buffer = mapped;
            pic.output_bitstream = self.bitstream;
            pic.buffer_fmt = BUFFER_FORMAT_NV12;
            pic.picture_struct = PIC_STRUCT_FRAME;
            self.frame = self.frame.wrapping_add(1);
            let result = check(
                "encode",
                call!(api, encode_picture)(self.session, &mut *pic),
            )
            .and_then(|()| self.read_packet(time));
            call!(api, unmap_input_resource)(self.session, mapped);
            result
        }
    }

    fn read_packet(&mut self, time: i64) -> Result<Packet> {
        let api = self.api;
        unsafe {
            let mut lock = zeroed::<LockBitstream>();
            lock.version = ver(1, true);
            lock.output_bitstream = self.bitstream;
            check(
                "lock bitstream",
                call!(api, lock_bitstream)(self.session, &mut *lock),
            )?;
            let (ptr, len) = (
                lock.bitstream_buffer_ptr as *const u8,
                lock.bitstream_size_in_bytes as usize,
            );
            let data = if ptr.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(ptr, len).to_vec()
            };
            let keyframe = lock.picture_type == PIC_TYPE_IDR;
            call!(api, unlock_bitstream)(self.session, self.bitstream);
            Ok(Packet {
                data,
                keyframe,
                time,
            })
        }
    }
}

impl Drop for NvEnc {
    fn drop(&mut self) {
        let api = self.api;
        unsafe {
            if !self.bitstream.is_null()
                && let Some(f) = api.destroy_bitstream_buffer
            {
                f(self.session, self.bitstream);
            }
            if !self.registered.is_null()
                && let Some(f) = api.unregister_resource
            {
                f(self.session, self.registered);
            }
            if let Some(f) = api.destroy_encoder {
                f(self.session);
            }
        }
    }
}

// Sizes and offsets from the NVENC SDK 12.1 header (64-bit Windows).
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<Functions>() == 2552);
    // Entry n of the function list sits at 8 + 8 * n.
    assert!(offset_of!(Functions, get_encode_guid_count) == 8 + 8);
    assert!(offset_of!(Functions, get_encode_guids) == 8 + 8 * 4);
    assert!(offset_of!(Functions, initialize_encoder) == 8 + 8 * 11);
    assert!(offset_of!(Functions, create_bitstream_buffer) == 8 + 8 * 14);
    assert!(offset_of!(Functions, encode_picture) == 8 + 8 * 16);
    assert!(offset_of!(Functions, lock_bitstream) == 8 + 8 * 17);
    assert!(offset_of!(Functions, get_sequence_params) == 8 + 8 * 22);
    assert!(offset_of!(Functions, map_input_resource) == 8 + 8 * 25);
    assert!(offset_of!(Functions, destroy_encoder) == 8 + 8 * 27);
    assert!(offset_of!(Functions, open_encode_session_ex) == 8 + 8 * 29);
    assert!(offset_of!(Functions, register_resource) == 8 + 8 * 30);
    assert!(offset_of!(Functions, get_encode_preset_config_ex) == 8 + 8 * 39);
    assert!(size_of::<OpenSessionParams>() == 1552);
    assert!(offset_of!(OpenSessionParams, device) == 8);
    assert!(offset_of!(OpenSessionParams, api_version) == 24);
    assert!(size_of::<PresetConfig>() == 5128);
    assert!(offset_of!(PresetConfig, config) == 8);
    assert!(size_of::<Config>() == 3584);
    assert!(offset_of!(Config, profile_guid) == 4);
    assert!(offset_of!(Config, gop_length) == 20);
    assert!(offset_of!(Config, frame_interval_p) == 24);
    assert!(offset_of!(Config, rc) == 40);
    assert!(offset_of!(Config, rc.rate_control_mode) == 44);
    assert!(offset_of!(Config, rc.average_bit_rate) == 60);
    assert!(offset_of!(Config, rc.max_bit_rate) == 64);
    assert!(offset_of!(Config, rc.vbv_buffer_size) == 68);
    assert!(offset_of!(Config, h264) == 168);
    assert!(size_of::<H264Config>() == 1792);
    assert!(size_of::<HevcConfig>() == 1792);
    assert!(offset_of!(HevcConfig, flags) == 16);
    assert!(offset_of!(HevcConfig, idr_period) == 20);
    assert!(offset_of!(HevcConfig, vui) == 64);
    assert!(size_of::<Av1Config>() == 1792);
    assert!(offset_of!(Av1Config, flags) == 16);
    assert!(offset_of!(Av1Config, idr_period) == 20);
    assert!(offset_of!(Av1Config, color_primaries) == 68);
    assert!(offset_of!(Av1Config, color_range) == 80);
    assert!(offset_of!(Av1Config, chroma_sample_position) == 84);
    assert!(offset_of!(H264Config, idr_period) == 8);
    assert!(offset_of!(H264Config, vui) == 72);
    assert!(offset_of!(H264Config, vui.video_signal_type_present_flag) == 80);
    assert!(offset_of!(H264Config, vui.colour_matrix) == 104);
    assert!(size_of::<InitializeParams>() == 1808);
    assert!(offset_of!(InitializeParams, encode_width) == 36);
    assert!(offset_of!(InitializeParams, frame_rate_num) == 52);
    assert!(offset_of!(InitializeParams, enable_ptd) == 64);
    assert!(offset_of!(InitializeParams, encode_config) == 88);
    assert!(offset_of!(InitializeParams, max_encode_width) == 96);
    assert!(offset_of!(InitializeParams, tuning_info) == 136);
    assert!(size_of::<RegisterResource>() == 1536);
    assert!(offset_of!(RegisterResource, resource_to_register) == 24);
    assert!(offset_of!(RegisterResource, registered_resource) == 32);
    assert!(offset_of!(RegisterResource, buffer_format) == 40);
    assert!(offset_of!(RegisterResource, buffer_usage) == 44);
    assert!(size_of::<CreateBitstream>() == 776);
    assert!(offset_of!(CreateBitstream, bitstream_buffer) == 16);
    assert!(size_of::<SequenceParams>() == 1544);
    assert!(offset_of!(SequenceParams, sps_pps_buffer) == 16);
    assert!(offset_of!(SequenceParams, out_sps_pps_payload_size) == 24);
    assert!(size_of::<MapInput>() == 1544);
    assert!(offset_of!(MapInput, registered_resource) == 16);
    assert!(offset_of!(MapInput, mapped_resource) == 24);
    assert!(size_of::<PicParams>() == 3360);
    assert!(offset_of!(PicParams, input_time_stamp) == 24);
    assert!(offset_of!(PicParams, input_buffer) == 40);
    assert!(offset_of!(PicParams, output_bitstream) == 48);
    assert!(offset_of!(PicParams, buffer_fmt) == 64);
    assert!(offset_of!(PicParams, picture_struct) == 68);
    assert!(size_of::<LockBitstream>() == 1552);
    assert!(offset_of!(LockBitstream, output_bitstream) == 8);
    assert!(offset_of!(LockBitstream, bitstream_size_in_bytes) == 36);
    assert!(offset_of!(LockBitstream, bitstream_buffer_ptr) == 56);
    assert!(offset_of!(LockBitstream, picture_type) == 64);
};

#[cfg(test)]
mod tests {
    #[test]
    fn struct_versions_match_the_header() {
        use super::ver;
        // NV_ENC_*_VER values from the SDK 12.1 header.
        assert_eq!(ver(1, false), 0x7101_000c);
        assert_eq!(ver(4, true), 0xf104_000c);
        assert_eq!(ver(8, true), 0xf108_000c);
        assert_eq!(ver(6, true), 0xf106_000c);
        assert_eq!(ver(2, false), 0x7102_000c);
    }

    #[test]
    fn session_busy_open_errors_are_retryable() {
        use super::{NO_ENCODE_DEVICE, UNSUPPORTED_DEVICE, is_permanent_open_error};
        assert!(is_permanent_open_error(NO_ENCODE_DEVICE));
        assert!(is_permanent_open_error(UNSUPPORTED_DEVICE));
        // Out of memory (10), generic (20), incompatible client key / session limit (21).
        assert!(!is_permanent_open_error(10));
        assert!(!is_permanent_open_error(20));
        assert!(!is_permanent_open_error(21));
    }
}
