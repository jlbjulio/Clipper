//! The encoders. Video: H.264, HEVC or AV1 from the converter's NV12 textures, through NVENC
//! on NVIDIA, AMF on AMD, or a Media Foundation encoder (the GPU's, or Windows' software one)
//! driven directly. Audio: AAC from the mixer's PCM through Media Foundation's AAC encoder. All
//! of them hand back packets; the recorder stores them in the replay buffer.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::{GUID, HRESULT, Interface};

use crate::amf::AmfEnc;
use crate::audio::RATE;
use crate::capture::Gpu;
use crate::config::Codec;
use crate::log;
use crate::nvenc::NvEnc;

type Result<T> = std::result::Result<T, String>;

const TICKS: i64 = 10_000_000;
const AUDIO_BYTES_PER_SEC: u32 = 20_000; // 160 kbps AAC
/// AudioSpecificConfig for AAC-LC, 48 kHz, stereo.
pub const AAC_CONFIG: [u8; 2] = [0x11, 0x90];
const NVIDIA: u32 = 0x10DE;
const AMD: u32 = 0x1002;

/// One encoded frame (Annex B for video, raw AAC for audio) with its time in QPC ticks.
pub struct Packet {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub time: i64,
}

/// What the recorder needs from a video encoder. `slot` picks one of the converter's textures.
pub trait VideoEncoder: Send {
    /// Starts encoding a frame and returns whatever packets are ready.
    fn encode(&mut self, slot: usize, time: i64) -> Result<Vec<Packet>>;
    /// Packets that finished since the last call, without waiting.
    fn collect(&mut self) -> Result<Vec<Packet>>;
    /// Every packet still in the encoder, waiting (bounded) for them.
    fn drain(&mut self) -> Result<Vec<Packet>>;
    /// SPS and PPS in Annex B, for an encoder that does not repeat them before keyframes.
    fn header(&self) -> Option<Vec<u8>>;
}

pub trait AudioEncoder: Send {
    /// Encodes 16-bit stereo PCM that starts at `time`; returns the AAC frames ready.
    fn encode(&mut self, pcm: &[u8], time: i64) -> Result<Vec<Packet>>;
    fn drain(&mut self) -> Result<Vec<Packet>>;
}

/// Who turns frames into video.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    Nvenc,
    Amf,
    /// The GPU's own encoder through Media Foundation (Intel, or a vendor API that failed).
    MfHardware,
    /// Windows' software encoder (H.264 only), for PCs without a working hardware one.
    MfSoftware,
}

/// An encoder to try: who, and in which format.
pub type Choice = (Backend, Codec);

/// Which encoders a GPU has for each format, in `Codec::ALL` order: its vendor's own API
/// (NVENC, AMF) and a hardware Media Foundation encoder on the same adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub direct: [bool; 3],
    pub mf: [bool; 3],
}

/// Per-device encoder capability cache: definite results stay cached for the device's lifetime,
/// while an inconclusive NVENC probe (e.g. sessions busy) is retried on the next encoder start.
#[derive(Default)]
pub(crate) struct CapsCache {
    direct: Option<[bool; 3]>,
    mf: Option<[bool; 3]>,
    logged: Option<Caps>,
}

impl CapsCache {
    fn resolve(
        &mut self,
        probe_direct: impl FnOnce() -> crate::nvenc::Probe,
        probe_mf: impl FnOnce() -> [bool; 3],
    ) -> (Caps, bool) {
        let mf = *self.mf.get_or_insert_with(probe_mf);
        let direct = match self.direct {
            Some(bits) => bits,
            None => match probe_direct() {
                crate::nvenc::Probe::Known(bits) => {
                    self.direct = Some(bits);
                    bits
                }
                crate::nvenc::Probe::Retry => [false; 3],
            },
        };
        let caps = Caps { direct, mf };
        let changed = self.logged != Some(caps);
        self.logged = Some(caps);
        (caps, changed)
    }

    fn complete(&self) -> bool {
        self.direct.is_some()
    }
}

fn index(codec: Codec) -> usize {
    Codec::ALL.iter().position(|&c| c == codec).unwrap()
}

/// What `gpu` can encode. Definite results are cached per device; an inconclusive NVENC probe
/// is retried on the next call.
pub fn caps(gpu: &Gpu) -> Caps {
    if gpu.software {
        return Caps::default();
    }
    let mut cache = gpu.caps.lock().unwrap();
    let (caps, changed) = cache.resolve(
        || match gpu.vendor {
            NVIDIA => crate::nvenc::codecs(gpu),
            AMD => crate::nvenc::Probe::Known(crate::amf::codecs(gpu).unwrap_or_default()),
            _ => crate::nvenc::Probe::Known([false; 3]),
        },
        || Codec::ALL.map(|c| find_encoder(gpu, c, true).is_ok()),
    );
    if changed {
        log(&format!("{} encodes {caps:?} (H.264, HEVC, AV1)", gpu.name));
    }
    caps
}

/// The encoders to try on a GPU, best first: the wanted format on the vendor's API, then on
/// Media Foundation, then the same for H.264, and Windows' software H.264 encoder last.
fn candidates(software: bool, vendor: u32, caps: &Caps, wanted: Codec) -> Vec<Choice> {
    let direct = match vendor {
        NVIDIA => Some(Backend::Nvenc),
        AMD => Some(Backend::Amf),
        _ => None,
    };
    let mut list = Vec::new();
    if !software {
        let codecs = if wanted == Codec::H264 {
            &[Codec::H264][..]
        } else {
            &[wanted, Codec::H264]
        };
        for &codec in codecs {
            let i = index(codec);
            if let Some(d) = direct.filter(|_| caps.direct[i]) {
                list.push((d, codec));
            }
            if caps.mf[i] {
                list.push((Backend::MfHardware, codec));
            }
        }
    }
    list.push((Backend::MfSoftware, Codec::H264));
    list
}

/// Encoders that failed, to start or while recording: (who, when last, how many times).
/// Most failures pass (a display mode change, a driver reset), so each is tried again after a
/// while, longer each time; on this PC NVIDIA's Media Foundation encoder never starts
/// (E_UNEXPECTED), and retrying it every second would never record.
#[derive(Default)]
pub(crate) struct Failures(Vec<(Choice, Instant, u32)>);

/// How long an encoder that failed `strikes` times in a row is left alone: 1 to 16 minutes.
fn backoff(strikes: u32) -> Duration {
    Duration::from_secs(60 << strikes.saturating_sub(1).min(4))
}

impl Failures {
    fn failed(&mut self, choice: Choice, now: Instant) {
        match self.0.iter_mut().find(|(c, ..)| *c == choice) {
            // An hour without failing starts the count over.
            Some((_, at, strikes)) => {
                *strikes = if now - *at < Duration::from_secs(3600) {
                    *strikes + 1
                } else {
                    1
                };
                *at = now;
            }
            None => self.0.push((choice, now, 1)),
        }
    }

    /// The first of `list` not waiting out a failure; the last one (software) always qualifies.
    fn pick(&self, list: &[Choice], now: Instant) -> Choice {
        let ready = |c: &&Choice| {
            self.0
                .iter()
                .find(|(f, ..)| f == *c)
                .is_none_or(|&(_, at, strikes)| now - at >= backoff(strikes))
        };
        *list.iter().find(ready).unwrap_or(list.last().unwrap())
    }
}

/// Counts a failure of `choice` against it.
fn failed(gpu: &Gpu, choice: Choice) {
    if !gpu.check_removed(None) {
        gpu.encoder_failures
            .lock()
            .unwrap()
            .failed(choice, Instant::now());
    }
}

/// The encoder a new recording on `gpu` uses for the `wanted` format.
pub fn choose(gpu: &Gpu, wanted: Codec) -> Choice {
    static NOTED: Mutex<Vec<(String, Codec)>> = Mutex::new(Vec::new());
    let list = candidates(gpu.software, gpu.vendor, &caps(gpu), wanted);
    let known = gpu.software || gpu.caps.lock().unwrap().complete();
    if known && !list.iter().any(|&(_, c)| c == wanted) {
        let mut noted = NOTED.lock().unwrap();
        if !noted
            .iter()
            .any(|(name, codec)| name == &gpu.name && *codec == wanted)
        {
            log(&format!(
                "{} has no {wanted:?} encoder; recording H.264",
                gpu.name
            ));
            noted.push((gpu.name.clone(), wanted));
        }
    }
    gpu.encoder_failures
        .lock()
        .unwrap()
        .pick(&list, Instant::now())
}

/// Starts a `width` x `height` encoder for `choice`, reading the converter's `slots`. A
/// failure, now or while it records, counts against `choice` (see `Failures`).
pub fn video(
    gpu: &Arc<Gpu>,
    slots: Vec<ID3D11Texture2D>,
    choice: Choice,
    (width, height): (u32, u32),
    fps: u32,
    bitrate: u32,
) -> Result<Box<dyn VideoEncoder>> {
    let (backend, codec) = choice;
    let started: Result<Box<dyn VideoEncoder>> = match backend {
        Backend::Nvenc => NvEnc::new(gpu, codec, width, height, fps, bitrate).map(|enc| {
            Box::new(Nvenc {
                gpu: gpu.clone(),
                slots,
                enc,
            }) as Box<dyn VideoEncoder>
        }),
        Backend::Amf => AmfEnc::new(gpu, codec, width, height, fps, bitrate).map(|enc| {
            Box::new(Amf {
                gpu: gpu.clone(),
                slots,
                enc,
            }) as Box<dyn VideoEncoder>
        }),
        Backend::MfHardware | Backend::MfSoftware => {
            Mft::new(gpu, slots, choice, width, height, fps, bitrate)
                .map(|m| Box::new(m) as Box<dyn VideoEncoder>)
        }
    };
    match started {
        Ok(inner) => Ok(Box::new(Tracked {
            inner,
            choice,
            gpu: gpu.clone(),
        })),
        Err(e) => {
            failed(gpu, choice);
            Err(e)
        }
    }
}

/// An encoder whose failures count against its choice.
struct Tracked {
    inner: Box<dyn VideoEncoder>,
    choice: Choice,
    gpu: Arc<Gpu>,
}

impl Tracked {
    fn track<T>(&self, r: Result<T>) -> Result<T> {
        r.inspect_err(|_| failed(&self.gpu, self.choice))
    }
}

impl VideoEncoder for Tracked {
    fn encode(&mut self, slot: usize, time: i64) -> Result<Vec<Packet>> {
        let r = self.inner.encode(slot, time);
        self.track(r)
    }
    fn collect(&mut self) -> Result<Vec<Packet>> {
        let r = self.inner.collect();
        self.track(r)
    }
    fn drain(&mut self) -> Result<Vec<Packet>> {
        let r = self.inner.drain();
        r.inspect_err(|_| {
            self.gpu.check_removed(None);
        })
    }
    fn header(&self) -> Option<Vec<u8>> {
        self.inner.header()
    }
}

struct Nvenc {
    gpu: Arc<Gpu>,
    slots: Vec<ID3D11Texture2D>,
    enc: NvEnc,
}

// Textures and the NVENC session are used only by the encoder thread that owns this.
unsafe impl Send for Nvenc {}

impl VideoEncoder for Nvenc {
    fn encode(&mut self, slot: usize, time: i64) -> Result<Vec<Packet>> {
        self.enc
            .encode(&self.gpu, &self.slots[slot], time)
            .map(|p| vec![p])
    }
    fn collect(&mut self) -> Result<Vec<Packet>> {
        Ok(Vec::new())
    }
    fn drain(&mut self) -> Result<Vec<Packet>> {
        Ok(Vec::new())
    }
    fn header(&self) -> Option<Vec<u8>> {
        self.enc.sequence_header().ok()
    }
}

struct Amf {
    gpu: Arc<Gpu>,
    slots: Vec<ID3D11Texture2D>,
    enc: AmfEnc,
}

unsafe impl Send for Amf {}

impl VideoEncoder for Amf {
    fn encode(&mut self, slot: usize, time: i64) -> Result<Vec<Packet>> {
        self.enc.encode(&self.gpu, &self.slots[slot], time)
    }
    fn collect(&mut self) -> Result<Vec<Packet>> {
        self.enc.collect()
    }
    fn drain(&mut self) -> Result<Vec<Packet>> {
        self.enc.drain()
    }
    fn header(&self) -> Option<Vec<u8>> {
        self.enc.sequence_header().ok()
    }
}

fn hr(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

fn attrs(n: u32) -> windows::core::Result<IMFAttributes> {
    let mut a = None;
    unsafe { MFCreateAttributes(&mut a, n)? };
    Ok(a.unwrap())
}

fn video_type(
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, (width as u64) << 32 | height as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (fps as u64) << 32 | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        // The converter's BT.709 limited range, on both sides, so encoders that write colour
        // information into the stream write this. AMD's ignores it; the MP4's colr box says it.
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

fn audio_type(subtype: &GUID, bytes_per_sec: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)?;
        Ok(t)
    }
}

/// A sample backed by a copy of `bytes` in system memory.
fn memory_sample(bytes: &[u8], time: i64, duration: i64) -> windows::core::Result<IMFSample> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}

fn variant(vt: VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: value,
            }),
        },
    }
}

/// Encoder settings. Variable bitrate keeps static scenes tiny; a keyframe every second keeps
/// clip cuts precise; no B-frames, so packets come out in display order. The speed preset and
/// low-latency mode keep the GPU's video engine light while it records nonstop: about 15%
/// instead of 40% at 1080p60 on an AMD Radeon 680M, mostly from low latency. Settings an
/// encoder does not know are skipped.
fn configure(api: &ICodecAPI, fps: u32, bitrate: u32) {
    let u4 = |key: &GUID, v: u32| unsafe {
        let _ = api.SetValue(key, &variant(VT_UI4, VARIANT_0_0_0 { ulVal: v }));
    };
    u4(
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
    );
    u4(&CODECAPI_AVEncCommonMeanBitRate, bitrate);
    u4(&CODECAPI_AVEncCommonMaxBitRate, bitrate / 3 * 4);
    u4(&CODECAPI_AVEncMPVGOPSize, fps);
    u4(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    u4(&CODECAPI_AVEncCommonQualityVsSpeed, 0);
    unsafe {
        let on = VARIANT_0_0_0 {
            boolVal: VARIANT_BOOL(-1),
        };
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &variant(VT_BOOL, on));
    }
}

/// The adapter's id, to pick the hardware encoder that sits on the same GPU.
fn adapter_luid(gpu: &Gpu) -> windows::core::Result<[u8; 8]> {
    unsafe {
        let luid = gpu
            .device
            .cast::<IDXGIDevice>()?
            .GetAdapter()?
            .GetDesc()?
            .AdapterLuid;
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
        b[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
        Ok(b)
    }
}

fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

/// The first `codec` encoder Media Foundation lists: a hardware one on `gpu`'s adapter, or the
/// software one.
fn find_encoder(gpu: &Gpu, codec: Codec, hardware: bool) -> Result<IMFActivate> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        let filter = attrs(1).map_err(hr("encoder search"))?;
        let flags = if hardware {
            filter
                .SetBlob(
                    &MFT_ENUM_ADAPTER_LUID,
                    &adapter_luid(gpu).map_err(hr("adapter"))?,
                )
                .map_err(hr("encoder search"))?;
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
        } else {
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
        };
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output),
            &filter,
            &mut list,
            &mut count,
        )
        .map_err(hr("encoder search"))?;
        let found: Vec<Option<IMFActivate>> = (0..count as usize)
            .map(|i| std::ptr::read(list.add(i)))
            .collect();
        if !list.is_null() {
            CoTaskMemFree(Some(list as _));
        }
        found
            .into_iter()
            .flatten()
            .next()
            .ok_or_else(|| format!("no {codec:?} encoder in Media Foundation"))
    }
}

/// How frames reach a Media Foundation encoder.
enum Input {
    /// GPU textures from a pool the encoder may hold on to (hardware encoders).
    Pool(IMFVideoSampleAllocatorEx),
    /// Read back to system memory (the software encoder). `bgra` when the slots hold BGRA
    /// (Windows' software renderer has no video processor) and the CPU converts.
    Memory {
        staging: ID3D11Texture2D,
        bgra: bool,
        nv12: Vec<u8>,
    },
}

/// A Media Foundation H.264 encoder driven directly. Hardware encoders are asynchronous: they
/// announce with events when they take input and have output; the software one answers calls.
struct Mft {
    gpu: Arc<Gpu>,
    slots: Vec<ID3D11Texture2D>,
    activate: IMFActivate,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    /// Inputs an asynchronous encoder asked for and has not been given yet.
    wanted: u32,
    input: Input,
    width: u32,
    height: u32,
    frame: i64,
    provides_samples: bool,
    output_size: u32,
    header: Option<Vec<u8>>,
    ready: VecDeque<Packet>,
}

// Media Foundation transforms are free-threaded; only the encoder thread uses this one.
unsafe impl Send for Mft {}

impl Mft {
    fn new(
        gpu: &Arc<Gpu>,
        slots: Vec<ID3D11Texture2D>,
        (backend, codec): Choice,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        let hardware = backend == Backend::MfHardware;
        let activate = find_encoder(gpu, codec, hardware)?;
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .map_err(hr("starting the Media Foundation encoder"))?;
            let a = transform
                .GetAttributes()
                .map_err(hr("encoder attributes"))?;
            let events = if a.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(hr("encoder unlock"))?;
                Some(transform.cast().map_err(hr("encoder events"))?)
            } else {
                None
            };
            if hardware {
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)
                    .map_err(hr("encoder GPU"))?;
            }
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                configure(&api, fps, bitrate);
            }
            let out = video_type(&subtype(codec), width, height, fps).map_err(hr("type"))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
                .map_err(hr("type"))?;
            let profile = match codec {
                Codec::H264 => Some(eAVEncH264VProfile_High.0 as u32),
                Codec::Hevc => Some(eAVEncH265VProfile_Main_420_8.0 as u32),
                // AV1 encoders default to Main, the only 8-bit 4:2:0 profile.
                Codec::Av1 => None,
            };
            if let Some(profile) = profile {
                out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                    .map_err(hr("type"))?;
            }
            transform
                .SetOutputType(0, &out, 0)
                .map_err(hr("encoder output type"))?;
            let nv12 = video_type(&MFVideoFormat_NV12, width, height, fps).map_err(hr("type"))?;
            if !hardware {
                nv12.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)
                    .map_err(hr("type"))?;
            }
            transform
                .SetInputType(0, &nv12, 0)
                .map_err(hr("encoder input type"))?;
            let input = if hardware {
                let mut pool: Option<IMFVideoSampleAllocatorEx> = None;
                MFCreateVideoSampleAllocatorEx(
                    &IMFVideoSampleAllocatorEx::IID,
                    &mut pool as *mut _ as _,
                )
                .map_err(hr("sample pool"))?;
                let pool = pool.unwrap();
                pool.SetDirectXManager(&gpu.manager)
                    .map_err(hr("sample pool"))?;
                let pa = attrs(1).map_err(hr("sample pool"))?;
                pa.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)
                    .map_err(hr("sample pool"))?;
                pool.InitializeSampleAllocatorEx(2, 6, &pa, &nv12)
                    .map_err(hr("sample pool"))?;
                Input::Pool(pool)
            } else {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                slots[0].GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut staging = None;
                gpu.device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .map_err(hr("readback texture"))?;
                Input::Memory {
                    staging: staging.unwrap(),
                    bgra: gpu.software,
                    nv12: Vec::new(),
                }
            };
            let header = transform
                .GetOutputCurrentType(0)
                .and_then(|t| sequence_header(&t))
                .ok();
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(hr("encoder start"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(hr("encoder start"))?;
            let mut m = Self {
                gpu: gpu.clone(),
                slots,
                activate,
                transform,
                events,
                wanted: 0,
                input,
                width,
                height,
                frame: TICKS / fps as i64,
                provides_samples: false,
                output_size: 0,
                header,
                ready: VecDeque::new(),
            };
            m.output_info().map_err(hr("encoder output"))?;
            Ok(m)
        }
    }

    fn output_info(&mut self) -> windows::core::Result<()> {
        let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
        let provides =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        self.provides_samples = info.dwFlags & provides != 0;
        self.output_size = info.cbSize.max(self.width * self.height * 3 / 2);
        Ok(())
    }

    /// The frame in slot `slot` as a sample the encoder can take, or `None` when the pool is
    /// empty (the encoder holds every texture): the frame is dropped.
    fn sample(&mut self, slot: usize, time: i64) -> windows::core::Result<Option<IMFSample>> {
        let src = &self.slots[slot];
        let ctx = &self.gpu.ctx;
        unsafe {
            let sample = match &mut self.input {
                Input::Pool(pool) => {
                    let sample = match pool.AllocateSample() {
                        Ok(s) => s,
                        Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(None),
                        Err(e) => return Err(e),
                    };
                    let buffer = sample.GetBufferByIndex(0)?;
                    let dxgi: IMFDXGIBuffer = buffer.cast()?;
                    let mut dst: Option<ID3D11Texture2D> = None;
                    dxgi.GetResource(&ID3D11Texture2D::IID, &mut dst as *mut _ as _)?;
                    let index = dxgi.GetSubresourceIndex()?;
                    ctx.CopySubresourceRegion(dst.as_ref().unwrap(), index, 0, 0, 0, src, 0, None);
                    buffer.SetCurrentLength(buffer.GetMaxLength()?)?;
                    sample
                }
                Input::Memory {
                    staging,
                    bgra,
                    nv12,
                } => {
                    ctx.CopyResource(&*staging, src);
                    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                    ctx.Map(&*staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                    let (w, h, pitch) = (
                        self.width as usize,
                        self.height as usize,
                        map.RowPitch as usize,
                    );
                    let base = map.pData as *const u8;
                    if *bgra {
                        let rows = std::slice::from_raw_parts(base, pitch * h);
                        crate::convert::bgra_to_nv12(rows, pitch, w, h, nv12);
                    } else {
                        // NV12 maps as the luma rows followed by the interleaved chroma rows,
                        // each `pitch` apart.
                        nv12.resize(w * h * 3 / 2, 0);
                        for y in 0..h * 3 / 2 {
                            let row = std::slice::from_raw_parts(base.add(y * pitch), w);
                            nv12[y * w..][..w].copy_from_slice(row);
                        }
                    }
                    ctx.Unmap(&*staging, 0);
                    memory_sample(nv12, 0, 0)?
                }
            };
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(self.frame)?;
            Ok(Some(sample))
        }
    }

    /// Handles the events an asynchronous encoder queued: counts input requests and takes
    /// output. Returns true once a drain completed.
    fn pump(&mut self) -> windows::core::Result<bool> {
        let Some(events) = self.events.clone() else {
            while let Some(p) = self.output()? {
                self.ready.push_back(p);
            }
            return Ok(false);
        };
        let mut drained = false;
        loop {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(drained),
                Err(e) => return Err(e),
            };
            let kind = MF_EVENT_TYPE(unsafe { event.GetType()? } as i32);
            let status = unsafe { event.GetStatus()? };
            match classify_event(kind, status)? {
                MfEvent::NeedInput => self.wanted += 1,
                MfEvent::HaveOutput => {
                    if let Some(p) = self.output()? {
                        self.ready.push_back(p);
                    }
                }
                MfEvent::DrainComplete => drained = true,
                MfEvent::Other => {}
            }
        }
    }

    /// One packet from the encoder, or `None` when it needs more input.
    fn output(&mut self) -> windows::core::Result<Option<Packet>> {
        loop {
            let given = if self.provides_samples {
                None
            } else {
                let buffer = unsafe { MFCreateMemoryBuffer(self.output_size)? };
                let sample = unsafe { MFCreateSample()? };
                unsafe { sample.AddBuffer(&buffer)? };
                Some(sample)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(given),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = unsafe { self.transform.ProcessOutput(0, &mut out, &mut status) };
            let [out] = out;
            let sample = ManuallyDrop::into_inner(out.pSample);
            drop(ManuallyDrop::into_inner(out.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe {
                        let t = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &t, 0)?;
                        if let Ok(h) = sequence_header(&t) {
                            self.header = Some(h);
                        }
                    }
                    self.output_info()?;
                    continue;
                }
                Err(e) => return Err(e),
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            unsafe {
                return Ok(Some(Packet {
                    data: sample_bytes(&sample)?,
                    keyframe: sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
                    time: sample.GetSampleTime()?,
                }));
            }
        }
    }

    fn take(&mut self) -> Vec<Packet> {
        self.ready.drain(..).collect()
    }
}

fn sequence_header(t: &IMFMediaType) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)?;
        let mut blob = vec![0u8; size as usize];
        t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)?;
        Ok(blob)
    }
}

impl VideoEncoder for Mft {
    fn encode(&mut self, slot: usize, time: i64) -> Result<Vec<Packet>> {
        let r = (|| -> windows::core::Result<()> {
            self.pump()?;
            if self.events.is_some() {
                if self.wanted == 0 {
                    // Still busy with earlier frames: this one is dropped.
                    return Ok(());
                }
                let Some(sample) = self.sample(slot, time)? else {
                    return Ok(());
                };
                self.wanted -= 1;
                unsafe { self.transform.ProcessInput(0, &sample, 0)? };
            } else if let Some(sample) = self.sample(slot, time)? {
                match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        self.pump()?;
                        unsafe { self.transform.ProcessInput(0, &sample, 0)? };
                    }
                    r => r?,
                }
            }
            self.pump()?;
            Ok(())
        })();
        r.map_err(hr("Media Foundation encode"))?;
        Ok(self.take())
    }

    fn collect(&mut self) -> Result<Vec<Packet>> {
        self.pump().map_err(hr("Media Foundation encode"))?;
        Ok(self.take())
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(hr("encoder drain"))?;
        let started = Instant::now();
        while !self.pump().map_err(hr("encoder drain"))? && self.events.is_some() {
            if started.elapsed() >= Duration::from_secs(1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(self.take())
    }

    fn header(&self) -> Option<Vec<u8>> {
        self.header.clone()
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// Media Foundation's AAC encoder, fed straight from the mixer.
pub struct Aac {
    transform: IMFTransform,
    output_size: u32,
}

// Free-threaded; used by the audio pump only.
unsafe impl Send for Aac {}

impl Aac {
    pub fn new() -> Result<Self> {
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                    .map_err(hr("AAC encoder"))?;
            let pcm = audio_type(&MFAudioFormat_PCM, RATE * 4).map_err(hr("AAC type"))?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)
                .map_err(hr("AAC type"))?;
            let aac =
                audio_type(&MFAudioFormat_AAC, AUDIO_BYTES_PER_SEC).map_err(hr("AAC type"))?;
            aac.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .map_err(hr("AAC type"))?;
            transform
                .SetInputType(0, &pcm, 0)
                .map_err(hr("AAC input type"))?;
            transform
                .SetOutputType(0, &aac, 0)
                .map_err(hr("AAC output type"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(hr("AAC start"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(hr("AAC start"))?;
            let info = transform.GetOutputStreamInfo(0).map_err(hr("AAC output"))?;
            Ok(Self {
                transform,
                output_size: info.cbSize.max(1 << 13),
            })
        }
    }

    fn outputs(&mut self) -> windows::core::Result<Vec<Packet>> {
        let mut packets = Vec::new();
        loop {
            let buffer = unsafe { MFCreateMemoryBuffer(self.output_size)? };
            let sample = unsafe { MFCreateSample()? };
            unsafe { sample.AddBuffer(&buffer)? };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(sample)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = unsafe { self.transform.ProcessOutput(0, &mut out, &mut status) };
            let [out] = out;
            let sample = ManuallyDrop::into_inner(out.pSample);
            drop(ManuallyDrop::into_inner(out.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(packets),
                Err(e) => return Err(e),
            }
            if let Some(sample) = sample {
                let data = sample_bytes(&sample)?;
                if !data.is_empty() {
                    packets.push(Packet {
                        data,
                        keyframe: true,
                        time: unsafe { sample.GetSampleTime()? },
                    });
                }
            }
        }
    }
}

impl AudioEncoder for Aac {
    fn encode(&mut self, pcm: &[u8], time: i64) -> Result<Vec<Packet>> {
        let duration = pcm.len() as i64 / 4 * TICKS / RATE as i64;
        let sample = memory_sample(pcm, time, duration).map_err(hr("AAC"))?;
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(hr("AAC input"))?;
        self.outputs().map_err(hr("AAC output"))
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .map_err(hr("AAC drain"))?;
        self.outputs().map_err(hr("AAC drain"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MfEvent {
    NeedInput,
    HaveOutput,
    DrainComplete,
    Other,
}

fn classify_event(kind: MF_EVENT_TYPE, status: HRESULT) -> windows::core::Result<MfEvent> {
    if status.is_err() {
        return Err(windows::core::Error::from_hresult(status));
    }
    if kind == MEError {
        return Err(windows::core::Error::from_hresult(E_FAIL));
    }
    if kind == METransformNeedInput {
        Ok(MfEvent::NeedInput)
    } else if kind == METransformHaveOutput {
        Ok(MfEvent::HaveOutput)
    } else if kind == METransformDrainComplete {
        Ok(MfEvent::DrainComplete)
    } else {
        Ok(MfEvent::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoders_are_tried_best_first_and_hevc_falls_back_to_h264() {
        use Backend::*;
        let nvidia = Caps {
            direct: [true, true, false],
            mf: [true, false, false],
        };
        assert_eq!(
            candidates(false, NVIDIA, &nvidia, Codec::H264),
            [
                (Nvenc, Codec::H264),
                (MfHardware, Codec::H264),
                (MfSoftware, Codec::H264)
            ]
        );
        assert_eq!(
            candidates(false, NVIDIA, &nvidia, Codec::Hevc),
            [
                (Nvenc, Codec::Hevc),
                (Nvenc, Codec::H264),
                (MfHardware, Codec::H264),
                (MfSoftware, Codec::H264)
            ]
        );
        // No AV1 anywhere: H.264, as if it had been asked for.
        assert_eq!(
            candidates(false, NVIDIA, &nvidia, Codec::Av1),
            candidates(false, NVIDIA, &nvidia, Codec::H264)
        );
        // Intel: Media Foundation only. No GPU: software only.
        let intel = Caps {
            direct: [false; 3],
            mf: [true, true, true],
        };
        assert_eq!(
            candidates(false, 0x8086, &intel, Codec::Av1),
            [
                (MfHardware, Codec::Av1),
                (MfHardware, Codec::H264),
                (MfSoftware, Codec::H264)
            ]
        );
        assert_eq!(
            candidates(true, NVIDIA, &nvidia, Codec::Hevc),
            [(MfSoftware, Codec::H264)]
        );
    }

    #[test]
    fn a_failing_encoder_is_skipped_for_longer_each_time() {
        use Backend::*;
        let list = [
            (Nvenc, Codec::H264),
            (MfHardware, Codec::H264),
            (MfSoftware, Codec::H264),
        ];
        let mut f = Failures(Vec::new());
        let t0 = Instant::now();
        let min = Duration::from_secs(60);
        assert_eq!(f.pick(&list, t0), list[0]);
        // NVENC fails: Media Foundation's hardware encoder next, which fails to start too (as
        // NVIDIA's does on this PC): software, not a retry every second.
        f.failed(list[0], t0);
        assert_eq!(f.pick(&list, t0), list[1]);
        f.failed(list[1], t0);
        assert_eq!(f.pick(&list, t0 + Duration::from_secs(1)), list[2]);
        // A minute later NVENC gets another chance; failing again doubles its wait.
        assert_eq!(f.pick(&list, t0 + min), list[0]);
        f.failed(list[0], t0 + min);
        assert_eq!(f.pick(&list, t0 + min * 2), list[1]);
        assert_eq!(f.pick(&list, t0 + min * 3), list[0]);
        // The wait stops growing at 16 minutes, and the software encoder is always there.
        let mut at = t0 + min * 3;
        for _ in 0..10 {
            f.failed(list[0], at);
            f.failed(list[1], at);
            f.failed(list[2], at);
            at += min * 16;
        }
        assert_eq!(f.pick(&list, at - min), list[2]);
        assert_eq!(f.pick(&list, at), list[0]);
        // An hour without failures starts the count over.
        f.failed(list[0], at + min * 61);
        assert_eq!(f.pick(&list, at + min * 62), list[0]);
    }

    /// The AAC encoder takes 20 ms pumps of PCM and hands back 1024-frame packets stamped on
    /// the input's clock, one AAC frame apart. Media Foundation is part of Windows; no GPU.
    #[test]
    fn aac_packets_follow_the_input_clock() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            );
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let mut aac = Aac::new().unwrap();
        let start = 1_000 * TICKS;
        let pump = RATE as usize / 50;
        let mut packets = Vec::new();
        for i in 0..100 {
            let pcm: Vec<u8> = (0..pump)
                .flat_map(|n| {
                    let s = ((((i * pump + n) as f32) * 0.05).sin() * 8000.0) as i16;
                    [s.to_le_bytes(), s.to_le_bytes()].concat()
                })
                .collect();
            let time = start + (i * pump) as i64 * TICKS / RATE as i64;
            packets.extend(aac.encode(&pcm, time).unwrap());
        }
        packets.extend(aac.drain().unwrap());
        // Two seconds of input: 93 or 94 frames.
        assert!((92..=95).contains(&packets.len()), "{}", packets.len());
        let step = 1024 * TICKS / RATE as i64;
        assert!(
            (packets[0].time - start).abs() <= step,
            "{}",
            packets[0].time - start
        );
        for w in packets.windows(2) {
            assert!(
                (w[1].time - w[0].time - step).abs() <= 1,
                "{}",
                w[1].time - w[0].time
            );
        }
    }

    #[test]
    fn async_me_error_and_failed_status_are_encoder_failures() {
        use windows::Win32::Foundation::{E_UNEXPECTED, S_OK};
        assert_eq!(
            classify_event(METransformNeedInput, S_OK).unwrap(),
            MfEvent::NeedInput
        );
        assert_eq!(
            classify_event(METransformHaveOutput, S_OK).unwrap(),
            MfEvent::HaveOutput
        );
        assert_eq!(
            classify_event(METransformDrainComplete, S_OK).unwrap(),
            MfEvent::DrainComplete
        );
        // MEError with a failing status surfaces that HRESULT; even with S_OK it still fails.
        let err = classify_event(MEError, E_UNEXPECTED).unwrap_err();
        assert_eq!(err.code(), E_UNEXPECTED);
        let err = classify_event(MEError, S_OK).unwrap_err();
        assert_eq!(err.code(), E_FAIL);
        // Any event carrying a failing status also fails the encoder.
        let err = classify_event(METransformHaveOutput, E_UNEXPECTED).unwrap_err();
        assert_eq!(err.code(), E_UNEXPECTED);
    }

    #[test]
    fn caps_cache_retries_inconclusive_nvenc_probe_and_caches_definite_results() {
        use crate::nvenc::Probe;
        let mut cache = CapsCache::default();
        let (mut direct_calls, mut mf_calls) = (0, 0);

        // First probe: sessions busy -> Retry; MF probed once and cached.
        let (caps, changed) = cache.resolve(
            || {
                direct_calls += 1;
                Probe::Retry
            },
            || {
                mf_calls += 1;
                [true, false, false]
            },
        );
        assert!(changed);
        assert!(!cache.complete());
        assert_eq!(caps.direct, [false; 3]);
        assert_eq!(caps.mf, [true, false, false]);
        assert_eq!((direct_calls, mf_calls), (1, 1));

        // Next restart: NVENC is free -> Known, cached from now on; MF not re-probed.
        let (caps, changed) = cache.resolve(
            || {
                direct_calls += 1;
                Probe::Known([true, true, false])
            },
            || {
                mf_calls += 1;
                [false; 3]
            },
        );
        assert!(changed);
        assert!(cache.complete());
        assert_eq!(caps.direct, [true, true, false]);
        assert_eq!(caps.mf, [true, false, false]);
        assert_eq!((direct_calls, mf_calls), (2, 1));

        // Subsequent calls reuse the cached definite result without re-probing.
        let (caps, changed) = cache.resolve(
            || {
                direct_calls += 1;
                Probe::Retry
            },
            || {
                mf_calls += 1;
                [false; 3]
            },
        );
        assert!(!changed);
        assert_eq!(caps.direct, [true, true, false]);
        assert_eq!((direct_calls, mf_calls), (2, 1));

        // Definite "no support" is cached on the first call and not re-probed.
        let mut none = CapsCache::default();
        let mut calls = 0;
        let _ = none.resolve(
            || {
                calls += 1;
                Probe::Known([false; 3])
            },
            || [false; 3],
        );
        assert!(none.complete());
        let _ = none.resolve(
            || {
                calls += 1;
                Probe::Known([true; 3])
            },
            || [false; 3],
        );
        assert_eq!(calls, 1);
    }
}
