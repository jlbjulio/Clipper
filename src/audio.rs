use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample};

use crate::config::{AudioSource, Config};
use crate::log;

pub const RATE: u32 = 48_000;
/// QPC units (100 ns) per second: the clock sound packets and video frames are stamped with.
const TICKS: i64 = 10_000_000;
/// How long after its capture sound is mixed, so every source has delivered it by then.
pub const LATENCY: i64 = TICKS / 10;

/// Track numbers in the replay buffer: everything mixed, then (with separate tracks) the system
/// or game sound and the microphone on their own.
pub const MIX: u8 = 1;
pub const GAME: u8 = 2;
pub const MIC: u8 = 3;

/// The 48 kHz frame playing at QPC time `ticks`: the timeline every source is placed on.
pub fn frame_at(ticks: i64) -> i64 {
    (ticks as i128 * RATE as i128 / TICKS as i128) as i64
}

/// An open source: whether it is a microphone, and its sound.
type Input = (bool, Arc<Mutex<Feed>>);

/// Every capture stream (system loopbacks + microphone), placed on the QPC clock at 48 kHz
/// stereo.
#[derive(Clone, Default)]
pub struct Mixer {
    sources: Arc<Mutex<Vec<Input>>>,
    pub system: Arc<AtomicBool>,
    pub mic: Arc<AtomicBool>,
    /// The system sound and the microphone also on tracks of their own.
    separate: Arc<AtomicBool>,
    /// "System audio" is only the recorded game's process tree, where Windows can do that.
    game_only: Arc<AtomicBool>,
    /// The recorded game's process; 0 while recording the desktop or nothing.
    game: Arc<AtomicU32>,
    /// Chosen devices by name; empty means automatic.
    pub output: Arc<Mutex<String>>,
    pub input: Arc<Mutex<String>>,
    /// Off while paused or with nothing to record: every device is closed, so Windows shows no
    /// microphone in use and the audio engine can idle.
    recording: Arc<AtomicBool>,
    /// The audio thread, woken to open or close devices at once.
    thread: Arc<OnceLock<Thread>>,
    /// The limiter's gain reduction on each track.
    cuts: Arc<Mutex<[f32; 3]>>,
}

impl Mixer {
    /// Takes the sound settings; sources change at once.
    pub fn apply(&self, cfg: &Config) {
        self.system.store(cfg.system_audio, Ordering::Release);
        self.mic.store(cfg.mic, Ordering::Release);
        self.separate.store(cfg.separate_tracks, Ordering::Release);
        self.game_only
            .store(cfg.audio_source == AudioSource::Game, Ordering::Release);
        *self.output.lock().unwrap() = cfg.system_device.clone();
        *self.input.lock().unwrap() = cfg.mic_device.clone();
        self.wake();
    }

    /// The process of the game being recorded, 0 for none.
    pub fn set_game(&self, pid: u32) {
        if self.game.swap(pid, Ordering::AcqRel) != pid {
            self.wake();
        }
    }

    /// Opens the devices when recording starts and closes them when it stops.
    pub fn set_recording(&self, on: bool) {
        if self.recording.swap(on, Ordering::AcqRel) != on {
            self.wake();
        }
    }

    fn wake(&self) {
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    /// The sound of `frames` frames from frame `at` (see `frame_at`) as 16-bit stereo PCM per
    /// track: the mix, and with separate tracks the system sound and the microphone on their
    /// own. Times no source captured anything for are silent (WASAPI loopback delivers nothing
    /// while the system is quiet).
    pub fn take(&self, at: i64, frames: usize) -> Vec<(u8, Vec<u8>)> {
        let mut system = vec![[0f32; 2]; frames];
        let mut mic = system.clone();
        for (is_mic, feed) in self.sources.lock().unwrap().iter() {
            let to = if *is_mic { &mut mic } else { &mut system };
            feed.lock().unwrap().read(at, to);
        }
        let mix = system
            .iter()
            .zip(&mic)
            .map(|(s, m)| [s[0] + m[0], s[1] + m[1]])
            .collect();
        let mut tracks = vec![(MIX, mix)];
        if self.separate.load(Ordering::Acquire) {
            if self.system.load(Ordering::Acquire) {
                tracks.push((GAME, system));
            }
            if self.mic.load(Ordering::Acquire) {
                tracks.push((MIC, mic));
            }
        }
        let mut cuts = self.cuts.lock().unwrap();
        tracks
            .into_iter()
            .map(|(track, mut sound)| {
                limit(&mut cuts[track as usize - 1], &mut sound);
                let pcm = sound
                    .iter()
                    .flatten()
                    .flat_map(|s| ((s * 32767.0) as i16).to_le_bytes())
                    .collect();
                (track, pcm)
            })
            .collect()
    }
}

/// The loudest the limiter lets through, just under full scale.
const CEILING: f32 = 0.98;

/// Brings peaks over `CEILING` down at once and lets the gain recover over about 0.2 s, so a
/// loud moment is turned down instead of clipped; quieter sound passes untouched. `cut` is how
/// far the gain is below 1.
fn limit(cut: &mut f32, frames: &mut [[f32; 2]]) {
    const RELEASE: f32 = 1.0 / (RATE as f32 * 0.2);
    for f in frames {
        let peak = f[0].abs().max(f[1].abs());
        let mut gain = 1.0 - *cut;
        if peak * gain > CEILING {
            gain = CEILING / peak;
            *cut = 1.0 - gain;
        }
        f[0] *= gain;
        f[1] *= gain;
        *cut -= *cut * RELEASE;
    }
}

const C: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// How much of each channel goes left and right, by channel count, in Windows' channel order
/// (front left, front right, center, LFE, back left, back right, side left, side right). Center
/// and surrounds come in at -3 dB as in ITU-R BS.775; the LFE is left out, as stereo
/// downmixes do. A layout not listed keeps its front pair.
fn weights(channels: usize) -> &'static [[f32; 2]] {
    match channels {
        1 => &[[1.0, 1.0]],
        3 => &[[1.0, 0.0], [0.0, 1.0], [C, C]],
        4 => &[[1.0, 0.0], [0.0, 1.0], [C, 0.0], [0.0, C]],
        5 => &[[1.0, 0.0], [0.0, 1.0], [C, C], [C, 0.0], [0.0, C]],
        6 => &[
            [1.0, 0.0],
            [0.0, 1.0],
            [C, C],
            [0.0, 0.0],
            [C, 0.0],
            [0.0, C],
        ],
        8 => &[
            [1.0, 0.0],
            [0.0, 1.0],
            [C, C],
            [0.0, 0.0],
            [C, 0.0],
            [0.0, C],
            [C, 0.0],
            [0.0, C],
        ],
        _ => &[[1.0, 0.0], [0.0, 1.0]],
    }
}

fn downmix(frame: impl Iterator<Item = f32>, weights: &[[f32; 2]]) -> [f32; 2] {
    frame.zip(weights).fold([0.0; 2], |out, (s, w)| {
        [out[0] + s * w[0], out[1] + s * w[1]]
    })
}

/// One source's sound on the 48 kHz timeline, from its capture thread to the mixer.
#[derive(Default)]
pub struct Feed {
    /// The frame number of `frames[0]`.
    start: i64,
    frames: VecDeque<[f32; 2]>,
}

impl Feed {
    /// Puts `new` at frame `at`. A short gap since the last write is silence; a long one (the
    /// source sent nothing for a second) starts over. What overlaps sound already there is
    /// dropped. At most a second is held, for a recorder that is not taking any.
    fn write(&mut self, at: i64, new: &[[f32; 2]]) {
        let end = self.start + self.frames.len() as i64;
        if self.frames.is_empty() || at - end > RATE as i64 {
            self.frames.clear();
            self.start = at;
        } else if at > end {
            self.frames
                .extend(std::iter::repeat_n([0.0; 2], (at - end) as usize));
        }
        let end = self.start + self.frames.len() as i64;
        let overlap = (end - at).clamp(0, new.len() as i64) as usize;
        self.frames.extend(&new[overlap..]);
        let excess = self.frames.len().saturating_sub(RATE as usize);
        self.frames.drain(..excess);
        self.start += excess as i64;
    }

    /// Adds the sound of frames `at..at + out.len()` to `out` and forgets it, with anything
    /// older.
    fn read(&mut self, at: i64, out: &mut [[f32; 2]]) {
        let stale = (at - self.start).clamp(0, self.frames.len() as i64) as usize;
        self.frames.drain(..stale);
        self.start += stale as i64;
        let offset = (self.start - at) as usize;
        if self.frames.is_empty() || offset >= out.len() {
            return;
        }
        let n = (out.len() - offset).min(self.frames.len());
        for (o, s) in out[offset..].iter_mut().zip(self.frames.drain(..n)) {
            o[0] += s[0];
            o[1] += s[1];
        }
        self.start += n as i64;
    }
}

/// Places a source's packets on the 48 kHz timeline by their capture time. The device's clock
/// runs a little fast or slow against the QPC clock; instead of dropping or padding sound,
/// the resampling ratio is nudged by a fraction of a percent until the packets land where
/// their timestamps say. A jump in the timestamps (a gap, a glitch) starts over at the new time.
pub struct Timeline {
    rs: Resampler,
    /// The frame number of the next output frame.
    next: i64,
    started: bool,
    /// Where packets arrive against where the output says they should, in frames, smoothed.
    error: f64,
    out: Vec<[f32; 2]>,
}

/// A timing error beyond this many frames (10 ms) is a jump, not drift.
const MAX_SKEW: f64 = RATE as f64 / 100.0;
/// Ratio change per frame of timing error: 0.1% of drift settles about 20 frames (0.4 ms) off.
const GAIN: f64 = 5e-5;

impl Timeline {
    pub fn new(rate: u32) -> Self {
        Self {
            rs: Resampler::new(rate as f64 / RATE as f64),
            next: 0,
            started: false,
            error: 0.0,
            out: Vec::new(),
        }
    }

    fn ratio(&self) -> f64 {
        (1.0 - self.error * GAIN).clamp(0.995, 1.005)
    }

    /// Adds a packet of stereo frames captured from QPC time `time` on; `glitch` when the
    /// device lost sound just before it.
    pub fn push(&mut self, time: i64, frames: &[[f32; 2]], glitch: bool, feed: &Mutex<Feed>) {
        let t = time as f64 * RATE as f64 / TICKS as f64;
        let step = self.rs.step * self.ratio();
        let expected = self.next as f64 + (self.rs.hist.len() as f64 - self.rs.pos) / step;
        let error = t - expected;
        if !self.started || glitch || error.abs() > MAX_SKEW {
            self.started = true;
            self.next = t.ceil() as i64;
            self.rs.restart((self.next as f64 - t) * self.rs.step);
            self.error = 0.0;
        } else {
            // Smoothed over about 0.1 s whatever the packet size.
            let weight = (frames.len() as f64 / (self.rs.step * RATE as f64 * 0.1)).min(1.0);
            self.error += (error - self.error) * weight;
        }
        self.out.clear();
        let ratio = self.ratio();
        self.rs.process(frames, ratio, &mut self.out);
        feed.lock().unwrap().write(self.next, &self.out);
        self.next += self.out.len() as i64;
    }
}

/// Phases of the resampling filter table; the weights between two are interpolated.
const PHASES: usize = 256;

/// Windowed-sinc resampler to 48 kHz (Blackman window, 8 zero crossings each side), with a
/// ratio that can change between calls.
struct Resampler {
    /// Input frames per output frame.
    step: f64,
    /// Filter taps on each side of an output frame.
    half: usize,
    /// `PHASES + 1` rows of `2 * half` weights.
    table: Vec<f32>,
    /// Input not yet behind the filter.
    hist: Vec<[f32; 2]>,
    /// Where the next output frame falls in `hist`.
    pos: f64,
}

impl Resampler {
    fn new(step: f64) -> Self {
        // Below both Nyquist frequencies, with a little room for the filter's slope.
        let cutoff = 0.95 * (1.0 / step).min(1.0);
        let half = (8.0 / cutoff).ceil() as usize;
        let taps = 2 * half;
        let mut table = Vec::with_capacity((PHASES + 1) * taps);
        for phase in 0..=PHASES {
            let frac = phase as f64 / PHASES as f64;
            let row: Vec<f64> = (0..taps)
                .map(|k| {
                    let x = k as f64 + 1.0 - half as f64 - frac;
                    let u = x / half as f64;
                    let window = if u.abs() >= 1.0 {
                        0.0
                    } else {
                        0.42 + 0.5 * (std::f64::consts::PI * u).cos()
                            + 0.08 * (2.0 * std::f64::consts::PI * u).cos()
                    };
                    let y = std::f64::consts::PI * cutoff * x;
                    let sinc = if y.abs() < 1e-9 { 1.0 } else { y.sin() / y };
                    sinc * window
                })
                .collect();
            // Unity gain at DC in every phase.
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|w| (w / sum) as f32));
        }
        let mut rs = Self {
            step,
            half,
            table,
            hist: Vec::new(),
            pos: 0.0,
        };
        rs.restart(0.0);
        rs
    }

    /// Forgets the input; the next input frame is at `offset` input frames before the first
    /// output frame.
    fn restart(&mut self, offset: f64) {
        self.hist.clear();
        self.hist.resize(self.half - 1, [0.0; 2]);
        self.pos = (self.half - 1) as f64 + offset;
    }

    fn process(&mut self, input: &[[f32; 2]], ratio: f64, out: &mut Vec<[f32; 2]>) {
        self.hist.extend_from_slice(input);
        let taps = 2 * self.half;
        while (self.pos as usize) + self.half < self.hist.len() {
            let i = self.pos as usize;
            let phase = (self.pos - i as f64) * PHASES as f64;
            let p = phase as usize;
            let f = (phase - p as f64) as f32;
            let (a, b) = (
                &self.table[p * taps..][..taps],
                &self.table[(p + 1) * taps..][..taps],
            );
            let src = &self.hist[i + 1 - self.half..][..taps];
            let mut acc = [0f32; 2];
            for k in 0..taps {
                let w = a[k] + (b[k] - a[k]) * f;
                acc[0] += w * src[k][0];
                acc[1] += w * src[k][1];
            }
            out.push(acc);
            self.pos += self.step * ratio;
        }
        let used = (self.pos as usize + 1 - self.half).min(self.hist.len());
        self.hist.drain(..used);
        self.pos -= used as f64;
    }
}

/// When a packet of `frames` frames at `rate` was captured: the device's QPC timestamp when
/// it is plausible, otherwise its arrival less its length.
fn captured_at(stamp: i64, frames: usize, rate: u32) -> i64 {
    let now = crate::now_ticks();
    if stamp > now - TICKS && stamp <= now {
        stamp
    } else {
        now - frames as i64 * TICKS / rate as i64
    }
}

/// Puts the calling capture thread in Windows' multimedia scheduling class, so a busy game
/// cannot starve it into dropouts. It lasts until the thread ends.
fn mmcss() {
    use windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
    let task = crate::tray::wide("Audio");
    let mut index = 0;
    unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut index) };
}

pub fn device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|d| d.name().to_string())
        .unwrap_or_default()
}

/// Names of the playback and recording devices, for the settings window.
pub fn device_names() -> (Vec<String>, Vec<String>) {
    let host = cpal::default_host();
    let names =
        |it: Option<Vec<cpal::Device>>| it.unwrap_or_default().iter().map(device_name).collect();
    (
        names(host.output_devices().ok().map(|i| i.collect())),
        names(host.input_devices().ok().map(|i| i.collect())),
    )
}

/// What to loop back for "system audio". A chosen device wins while it is connected.
/// Otherwise: when the Windows default output is one of SteelSeries Sonar's virtual devices,
/// all of Sonar's outputs (Gaming, Chat, Media...), since apps are spread across them and Sonar
/// holds the real speakers in exclusive mode where loopback hears nothing. In every other case
/// the default output, which is where apps play.
fn system_outputs(host: &cpal::Host, chosen: &str) -> Vec<cpal::Device> {
    let outputs: Vec<cpal::Device> = host
        .output_devices()
        .map(|i| i.collect())
        .unwrap_or_default();
    if let Some(d) = outputs
        .iter()
        .find(|d| !chosen.is_empty() && device_name(d) == chosen)
    {
        return vec![d.clone()];
    }
    let default = host.default_output_device();
    if default
        .as_ref()
        .is_some_and(|d| device_name(d).contains("Sonar"))
    {
        // Sonar's "Microphone" output carries the processed mic, already captured as input.
        let sonar = |d: &&cpal::Device| {
            device_name(d).contains("Sonar") && !device_name(d).contains("Microphone")
        };
        return outputs.iter().filter(sonar).cloned().collect();
    }
    default.into_iter().collect()
}

/// The microphone: the chosen one while connected, otherwise the Windows default.
fn microphone(host: &cpal::Host, chosen: &str) -> Option<cpal::Device> {
    let chosen_device = (!chosen.is_empty())
        .then(|| {
            host.input_devices()
                .ok()?
                .find(|d| device_name(d) == chosen)
        })
        .flatten();
    chosen_device.or_else(|| host.default_input_device())
}

/// How often a source that failed to open is tried again.
const RETRY: Duration = Duration::from_secs(10);

/// What the audio thread records.
enum Source {
    /// A playback device through WASAPI loopback (`true`), or a microphone (`false`).
    Device(cpal::Device, bool),
    /// Programs' audio straight from Windows (per-process loopback): only the process tree of
    /// `target` when `include`, otherwise every program but that tree. Not tied to any playback
    /// device, so headphones coming and going never interrupt it.
    Apps { target: u32, include: bool },
}

impl Source {
    /// Stable while the source is the same device, so unchanged sources stay open.
    fn id(&self) -> String {
        match self {
            Source::Device(d, loopback) => format!("{}:{:?}", kind(*loopback), d.id().ok()),
            Source::Apps { target, include } => format!("apps:{target}:{include}"),
        }
    }

    fn describe(&self) -> String {
        match self {
            Source::Device(d, loopback) => format!("{} {}", kind(*loopback), device_name(d)),
            Source::Apps { include: true, .. } => "system: the game only".to_string(),
            Source::Apps { .. } => "system: every program".to_string(),
        }
    }

    fn is_mic(&self) -> bool {
        matches!(self, Source::Device(_, false))
    }

    fn open(&self, feed: Arc<Mutex<Feed>>, lost: Arc<AtomicBool>) -> Result<Handle, String> {
        match self {
            Source::Device(d, loopback) => open(d, *loopback, feed, lost)
                .map(Handle::Device)
                .map_err(|e| e.to_string()),
            Source::Apps { target, include } => {
                apps::start(*target, *include, feed, lost).map(Handle::Apps)
            }
        }
    }
}

/// Keeps a source recording until dropped.
enum Handle {
    Device(#[allow(dead_code)] cpal::Stream),
    Apps(#[allow(dead_code)] apps::Capture),
}

/// Programs that play other programs' audio again (to the speakers or a stream). Recording
/// every program would also hear their copy, so with one of these running Clipper records the
/// playback devices instead. SteelSeries Sonar is handled apart: its engine is excluded.
// ponytail: a fixed list; an unlisted router still doubles the audio, add its exe here.
const ROUTERS: &[&str] = &[
    "nvidia broadcast.exe",
    "voicemeeter.exe",
    "voicemeeter8.exe",
    "voicemeeter8x64.exe",
    "voicemeeter_x64.exe",
    "voicemeeterpro.exe",
    "voicemeeterpro_x64.exe",
    "wave link.exe",
    "wavelink.exe",
];

/// Running programs that matter for recording every program.
#[derive(Clone, Copy, Default)]
struct Routers {
    /// SteelSeries Sonar's engine, which plays the processed microphone into Sonar's virtual
    /// "Microphone" output; recording it too would put the voice in clips twice.
    sonar: Option<u32>,
    /// Another program from `ROUTERS`.
    other: bool,
}

fn routers() -> Routers {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut found = Routers::default();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            if name == "steelseriessonar.exe" {
                found.sonar = Some(entry.th32ProcessID);
            } else if ROUTERS.contains(&name.as_str()) {
                found.other = true;
            }
            more = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    found
}

/// Per-process loopback exists from Windows 10 build 20348 (Windows 11).
fn apps_supported() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = crate::tray::wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let value = crate::tray::wide("CurrentBuildNumber");
    let mut buf = [0u16; 16];
    let mut size = size_of_val(&buf) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    } == 0;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    ok && String::from_utf16_lossy(&buf[..len])
        .parse::<u32>()
        .is_ok_and(|build| build >= 20348)
}

/// An open source: its id, what keeps it recording, whether it is a microphone, its sound, and
/// whether it lost its device.
struct Opened {
    id: String,
    _handle: Handle,
    mic: bool,
    feed: Arc<Mutex<Feed>>,
    lost: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SystemChoice {
    GameApps(u32),
    AllApps,
    Devices,
    Silent,
}

/// Decides which system-audio source to open. In game-only mode, a game whose per-process
/// capture is unavailable or keeps failing records no system sound instead of falling back to
/// playback devices, so other programs (Discord, music) never enter the clip.
struct SystemPolicy {
    apps_ok: bool,
    all_apps_failures: u32,
    game_failures: u32,
    last_game: u32,
    logged: &'static str,
}

impl SystemPolicy {
    fn new(apps_ok: bool) -> Self {
        Self {
            apps_ok,
            all_apps_failures: 0,
            game_failures: 0,
            last_game: 0,
            logged: "",
        }
    }

    fn wants_routers(&self, game_only: bool, game: u32, chosen_empty: bool) -> bool {
        chosen_empty && self.apps_ok && self.all_apps_failures < 3 && !(game_only && game != 0)
    }

    fn pick(
        &mut self,
        game_only: bool,
        game: u32,
        chosen_empty: bool,
        other_router: bool,
    ) -> (SystemChoice, Option<&'static str>) {
        if game != self.last_game {
            self.last_game = game;
            self.game_failures = 0;
            self.logged = "";
        }
        if !game_only {
            self.game_failures = 0;
            self.logged = "";
            let choice =
                if chosen_empty && self.apps_ok && self.all_apps_failures < 3 && !other_router {
                    SystemChoice::AllApps
                } else {
                    SystemChoice::Devices
                };
            return (choice, None);
        }
        if game != 0 {
            if !self.apps_ok {
                let msg = "game sound only: it needs Windows 11; recording no system sound";
                let once = (self.logged != msg).then_some(msg);
                self.logged = msg;
                return (SystemChoice::Silent, once);
            }
            if self.game_failures >= 3 {
                let msg = "game sound only: per-program capture keeps failing; recording no system sound for this game";
                let once = (self.logged != msg).then_some(msg);
                self.logged = msg;
                return (SystemChoice::Silent, once);
            }
            self.logged = "";
            return (SystemChoice::GameApps(game), None);
        }
        let msg = "game sound only: no game is being recorded; recording all sound";
        let once = (self.logged != msg).then_some(msg);
        self.logged = msg;
        let choice = if chosen_empty && self.apps_ok && self.all_apps_failures < 3 && !other_router
        {
            SystemChoice::AllApps
        } else {
            SystemChoice::Devices
        };
        (choice, once)
    }

    fn opened_apps(&mut self, include: bool) {
        if include {
            self.game_failures = 0;
        } else {
            self.all_apps_failures = 0;
        }
    }

    fn failed_apps(&mut self, include: bool) -> Option<&'static str> {
        if include {
            self.game_failures = self.game_failures.saturating_add(1);
            None
        } else {
            self.all_apps_failures = self.all_apps_failures.saturating_add(1);
            (self.all_apps_failures == 3)
                .then_some("per-program audio capture keeps failing; recording playback devices")
        }
    }
}

/// Keeps the capture streams open. Each source is opened, lost and closed on its own, so a
/// microphone change never interrupts the system audio. A source that fails to open (Windows
/// can refuse one for a moment while the default device changes) is retried every 10 s.
pub fn spawn(mixer: Mixer) {
    let waker = mixer.thread.clone();
    let handle = thread::spawn(move || {
        let host = cpal::default_host();
        let apps_ok = apps_supported();
        if !apps_ok {
            log("per-program audio capture needs Windows 11; recording playback devices");
        }
        let mut open: Vec<Opened> = Vec::new();
        let mut retry: HashMap<String, Instant> = HashMap::new();
        let mut running = Routers::default();
        let mut checked: Option<Instant> = None;
        let mut policy = SystemPolicy::new(apps_ok);
        loop {
            let mut wanted: Vec<Source> = Vec::new();
            let recording = mixer.recording.load(Ordering::Acquire);
            if recording && mixer.system.load(Ordering::Acquire) {
                let chosen = mixer.output.lock().unwrap().clone();
                let game = mixer.game.load(Ordering::Acquire);
                let game_only = mixer.game_only.load(Ordering::Acquire);
                // Programs start and quit rarely; a process snapshot every 10 s is plenty.
                if policy.wants_routers(game_only, game, chosen.is_empty())
                    && checked.is_none_or(|at| at.elapsed() >= RETRY)
                {
                    running = routers();
                    checked = Some(Instant::now());
                }
                let (choice, note) = policy.pick(game_only, game, chosen.is_empty(), running.other);
                if let Some(msg) = note {
                    log(msg);
                }
                match choice {
                    SystemChoice::GameApps(pid) => wanted.push(Source::Apps {
                        target: pid,
                        include: true,
                    }),
                    SystemChoice::AllApps => {
                        // Clipper itself plays nothing, so with Sonar its engine is the one to
                        // leave out.
                        let target = running.sonar.unwrap_or_else(std::process::id);
                        wanted.push(Source::Apps {
                            target,
                            include: false,
                        });
                    }
                    SystemChoice::Devices => wanted.extend(
                        system_outputs(&host, &chosen)
                            .into_iter()
                            .map(|d| Source::Device(d, true)),
                    ),
                    SystemChoice::Silent => {}
                }
            }
            if recording && mixer.mic.load(Ordering::Acquire) {
                let chosen = mixer.input.lock().unwrap().clone();
                wanted.extend(microphone(&host, &chosen).map(|d| Source::Device(d, false)));
            }
            let ids: Vec<String> = wanted.iter().map(Source::id).collect();
            // Close what is no longer wanted and what lost its device; the rest keeps recording.
            open.retain(|o| ids.contains(&o.id) && !o.lost.load(Ordering::Acquire));
            retry.retain(|id, _| ids.contains(id));
            for (source, id) in wanted.iter().zip(ids) {
                if open.iter().any(|o| o.id == id)
                    || retry.get(&id).is_some_and(|at| Instant::now() < *at)
                {
                    continue;
                }
                let (feed, lost) = (Arc::default(), Arc::new(AtomicBool::new(false)));
                match source.open(Arc::clone(&feed), lost.clone()) {
                    Ok(handle) => {
                        log(&format!("audio {}", source.describe()));
                        if let Source::Apps { include, .. } = source {
                            policy.opened_apps(*include);
                        }
                        retry.remove(&id);
                        open.push(Opened {
                            id,
                            _handle: handle,
                            mic: source.is_mic(),
                            feed,
                            lost,
                        });
                    }
                    Err(e) => {
                        // Logged once per source; retries stay quiet until one works.
                        if !retry.contains_key(&id) {
                            log(&format!("audio open failed ({}): {e}", source.describe()));
                        }
                        if let Source::Apps { include, .. } = source
                            && let Some(msg) = policy.failed_apps(*include)
                        {
                            log(msg);
                        }
                        retry.insert(id, Instant::now() + RETRY);
                    }
                }
            }
            *mixer.sources.lock().unwrap() = open.iter().map(|o| (o.mic, o.feed.clone())).collect();
            thread::park_timeout(Duration::from_secs(2));
        }
    });
    let _ = waker.set(handle.thread().clone());
}

fn kind(loopback: bool) -> &'static str {
    if loopback { "system" } else { "mic" }
}

fn open(
    dev: &cpal::Device,
    loopback: bool,
    feed: Arc<Mutex<Feed>>,
    lost: Arc<AtomicBool>,
) -> Result<cpal::Stream, Box<dyn std::error::Error>> {
    // Opening an input stream on an output device puts WASAPI in loopback mode.
    let cfg = if loopback {
        dev.default_output_config()?
    } else {
        dev.default_input_config()?
    };
    let (ch, rate, fmt) = (
        cfg.channels() as usize,
        cfg.sample_rate(),
        cfg.sample_format(),
    );
    let config = cfg.config();
    let glitch = Arc::new(AtomicBool::new(false));
    let lost_sound = glitch.clone();
    let on_err = move |e: cpal::Error| match e.kind() {
        // A dropout: the next packet starts over at its own time.
        ErrorKind::Xrun => lost_sound.store(true, Ordering::Release),
        // Only a vanished device needs the stream rebuilt.
        ErrorKind::DeviceNotAvailable | ErrorKind::DeviceChanged | ErrorKind::StreamInvalidated => {
            log(&format!("audio device lost: {e}"));
            lost.store(true, Ordering::Release);
        }
        _ => {}
    };
    let stream = match fmt {
        SampleFormat::F32 => build::<f32>(dev, config, ch, rate, feed, glitch, on_err)?,
        SampleFormat::I16 => build::<i16>(dev, config, ch, rate, feed, glitch, on_err)?,
        SampleFormat::I32 => build::<i32>(dev, config, ch, rate, feed, glitch, on_err)?,
        f => return Err(format!("unsupported sample format {f:?}").into()),
    };
    stream.play()?;
    Ok(stream)
}

fn build<T>(
    dev: &cpal::Device,
    config: cpal::StreamConfig,
    ch: usize,
    rate: u32,
    feed: Arc<Mutex<Feed>>,
    glitch: Arc<AtomicBool>,
    on_err: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let weights = weights(ch);
    let mut line = Timeline::new(rate);
    let mut stereo = Vec::new();
    let mut scheduled = false;
    dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], info: &cpal::InputCallbackInfo| {
            if !scheduled {
                scheduled = true;
                mmcss();
            }
            stereo.clear();
            stereo.extend(
                data.chunks_exact(ch)
                    .map(|f| downmix(f.iter().map(|&s| f32::from_sample_(s)), weights)),
            );
            // cpal's capture instant is WASAPI's QPC position, in nanoseconds.
            let stamp = (info.timestamp().capture.as_nanos() / 100) as i64;
            let time = captured_at(stamp, stereo.len(), rate);
            line.push(time, &stereo, glitch.swap(false, Ordering::AcqRel), &feed);
        },
        on_err,
        None,
    )
}

/// Windows' per-process loopback: the audio programs play, mixed by Windows itself.
mod apps {
    use std::mem::ManuallyDrop;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{
        BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl,
    };
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{IUnknown, Interface, implement};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::{Feed, RATE, Timeline};

    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: standard GUID for 32-bit float in WAVEFORMATEXTENSIBLE.
    const SUBTYPE_IEEE_FLOAT: windows::core::GUID =
        windows::core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    // FL | FR | FC | LFE | BL | BR | SL | SR — matches `super::weights(8)`.
    const SPEAKER_7POINT1_SURROUND: u32 = 0x63F;

    // Agile: Windows calls it back on one of its own threads.
    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct Activated(mpsc::Sender<windows::core::Result<IUnknown>>);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
        fn ActivateCompleted(
            &self,
            op: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let result = (|| unsafe {
                let (mut hr, mut itf) = (windows::core::HRESULT::default(), None);
                op.ok()?.GetActivateResult(&mut hr, &mut itf)?;
                hr.ok()?;
                itf.ok_or_else(|| windows::core::Error::from_hresult(AUDCLNT_E_DEVICE_INVALIDATED))
            })();
            let _ = self.0.send(result);
            Ok(())
        }
    }

    impl IAgileObject_Impl for Activated_Impl {}

    /// 48 kHz 7.1 32-bit float. Asking process loopback for stereo on an 8-channel device (such
    /// as SteelSeries Sonar) makes Windows' own downmixer drop front stereo by ~13.5 dB; capturing
    /// 7.1 and downmixing with `super::weights(8)` keeps full level on both 7.1 and stereo devices.
    pub(super) fn format_7_1() -> WAVEFORMATEXTENSIBLE {
        let block = 8 * 4;
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: 8,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * block as u32,
                nBlockAlign: block,
                wBitsPerSample: 32,
                cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: SPEAKER_7POINT1_SURROUND,
            SubFormat: SUBTYPE_IEEE_FLOAT,
        }
    }

    /// Fallback format if a system refuses 7.1 process loopback.
    fn format_stereo() -> WAVEFORMATEX {
        WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        }
    }

    /// Downmixes an interleaved `channels`-channel float packet into stereo frames.
    pub(super) fn downmix_f32(samples: &[f32], channels: usize, out: &mut Vec<[f32; 2]>) {
        let w = super::weights(channels);
        out.extend(
            samples
                .chunks_exact(channels)
                .map(|f| super::downmix(f.iter().copied(), w)),
        );
    }

    fn activate(
        target: u32,
        include: bool,
        event: HANDLE,
    ) -> windows::core::Result<(IAudioClient, IAudioCaptureClient, usize)> {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: target,
                    ProcessLoopbackMode: if include {
                        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                    } else {
                        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                    },
                },
            },
        };
        // Never dropped: PropVariantClear would free `params`, which lives on this stack.
        let blob = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: (&raw mut params).cast(),
                        },
                    },
                }),
            },
        });
        let (tx, rx) = mpsc::channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        unsafe {
            // Held until the result arrives: releasing the operation early is not allowed.
            let _op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*blob),
                &handler,
            )?;
            let client: IAudioClient = rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| windows::core::Error::from_hresult(AUDCLNT_E_DEVICE_INVALIDATED))??
                .cast()?;
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            let surround = format_7_1();
            let channels = if client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    2_000_000,
                    0,
                    (&raw const surround).cast(),
                    None,
                )
                .is_ok()
            {
                8
            } else {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    2_000_000,
                    0,
                    &format_stereo(),
                    None,
                )?;
                2
            };
            client.SetEventHandle(event)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok((client, capture, channels))
        }
    }

    /// The recording thread; stops and joins when dropped.
    pub struct Capture {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Starts recording `target`'s process tree (`include`) or every program but it into
    /// `feed`. The thread sleeps until Windows signals new audio, waking at most every 100 ms
    /// to check `stop`.
    pub fn start(
        target: u32,
        include: bool,
        feed: Arc<Mutex<Feed>>,
        lost: Arc<AtomicBool>,
    ) -> Result<Capture, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let quit = stop.clone();
        let thread = thread::spawn(move || {
            super::mmcss();
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            if event.is_null() {
                let _ = ready_tx.send(Err("no event for audio capture".to_string()));
                if com {
                    unsafe { CoUninitialize() };
                }
                return;
            }
            match activate(target, include, HANDLE(event)) {
                Ok((client, capture, channels)) => {
                    let _ = ready_tx.send(Ok(()));
                    let (mut line, mut stereo) = (Timeline::new(RATE), Vec::new());
                    while !quit.load(Ordering::Acquire) {
                        unsafe { WaitForSingleObject(event, 100) };
                        if let Err(e) = drain(&capture, channels, &mut line, &mut stereo, &feed) {
                            crate::log(&format!("audio device lost: {e}"));
                            lost.store(true, Ordering::Release);
                            break;
                        }
                    }
                    let _ = unsafe { client.Stop() };
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            }
            unsafe { CloseHandle(event) };
            // Every COM object above is released by now.
            if com {
                unsafe { CoUninitialize() };
            }
        });
        ready_rx
            .recv()
            .map_err(|_| "capture thread ended".to_string())??;
        Ok(Capture {
            stop,
            thread: Some(thread),
        })
    }

    /// Moves every captured packet onto the timeline, at the time Windows says it was captured.
    fn drain(
        capture: &IAudioCaptureClient,
        channels: usize,
        line: &mut Timeline,
        stereo: &mut Vec<[f32; 2]>,
        feed: &Mutex<Feed>,
    ) -> windows::core::Result<()> {
        unsafe {
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                let (mut position, mut qpc) = (0u64, 0u64);
                capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut position),
                    Some(&mut qpc),
                )?;
                stereo.clear();
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    stereo.resize(frames as usize, [0.0; 2]);
                } else {
                    let samples =
                        std::slice::from_raw_parts(data as *const f32, frames as usize * channels);
                    downmix_f32(samples, channels, stereo);
                }
                capture.ReleaseBuffer(frames)?;
                let stamp = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                    0
                } else {
                    qpc as i64
                };
                // The discontinuity flag means nothing on the first packet after Start.
                let glitch =
                    position != 0 && flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                let time = super::captured_at(stamp, stereo.len(), RATE);
                line.push(time, stereo, glitch, feed);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl Mixer {
    /// A source a test feeds instead of a device.
    pub fn add_test_source(&self, mic: bool) -> Arc<Mutex<Feed>> {
        let feed = Arc::<Mutex<Feed>>::default();
        self.sources.lock().unwrap().push((mic, feed.clone()));
        feed
    }

    pub fn set_separate(&self, on: bool) {
        self.separate.store(on, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 3_600 * TICKS;

    /// The 16-bit PCM of one track as floats.
    fn floats(pcm: &[u8]) -> Vec<f32> {
        pcm.as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b) as f32 / 32767.0)
            .collect()
    }

    #[test]
    fn surround_folds_into_stereo_with_itu_weights() {
        let five_one = weights(6);
        // Center only: both sides at -3 dB.
        let c = downmix([0.0, 0.0, 1.0, 0.0, 0.0, 0.0].into_iter(), five_one);
        assert!((c[0] - C).abs() < 1e-6 && (c[1] - C).abs() < 1e-6);
        // The LFE stays out; a back left goes left only.
        assert_eq!(
            downmix([0.0, 0.0, 0.0, 1.0, 0.0, 0.0].into_iter(), five_one),
            [0.0, 0.0]
        );
        let back = downmix([0.0, 0.0, 0.0, 0.0, 1.0, 0.0].into_iter(), five_one);
        assert_eq!(back, [C, 0.0]);
        // 7.1: the side right goes right only; front channels pass at full level.
        let side = downmix(
            [0.5, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0].into_iter(),
            weights(8),
        );
        assert_eq!(side, [0.5, 0.25 + C]);
        // Mono reaches both sides; an unknown layout keeps its front pair.
        assert_eq!(downmix([0.3].into_iter(), weights(1)), [0.3, 0.3]);
        assert_eq!(
            downmix([0.1, 0.2, 0.9, 0.9, 0.9, 0.9, 0.9].into_iter(), weights(7)),
            [0.1, 0.2]
        );
    }

    #[test]
    fn the_limiter_never_exceeds_full_scale_and_leaves_quiet_sound_alone() {
        let mut cut = 0.0;
        let quiet: Vec<[f32; 2]> = (0..4800)
            .map(|i| [(i as f32 * 0.1).sin() * 0.5; 2])
            .collect();
        let mut out = quiet.clone();
        limit(&mut cut, &mut out);
        assert_eq!(out, quiet, "unity gain below the ceiling");
        // Four times full scale for a second.
        let mut loud: Vec<[f32; 2]> = (0..48_000)
            .map(|i| [(i as f32 * 0.13).sin() * 4.0, (i as f32 * 0.07).cos() * 4.0])
            .collect();
        limit(&mut cut, &mut loud);
        assert!(loud.iter().flatten().all(|s| s.abs() <= CEILING + 1e-6));
        // The gain comes back once it is quiet again.
        let mut after = vec![[0.1f32; 2]; 48_000];
        limit(&mut cut, &mut after);
        assert!(
            (after.last().unwrap()[0] - 0.1).abs() < 0.001,
            "{:?}",
            after.last()
        );
    }

    #[test]
    fn the_resampler_is_far_cleaner_than_linear_interpolation() {
        // A 1 kHz tone at 44.1 kHz: linear interpolation is off by about 3% of full scale.
        let mut rs = Resampler::new(44_100.0 / 48_000.0);
        let input: Vec<[f32; 2]> = (0..44_100)
            .map(|n| [(std::f64::consts::TAU * 1000.0 * n as f64 / 44_100.0).sin() as f32; 2])
            .collect();
        let mut out = Vec::new();
        rs.process(&input, 1.0, &mut out);
        let worst = out[100..out.len() - 100]
            .iter()
            .enumerate()
            .map(|(k, s)| {
                let ideal = (std::f64::consts::TAU * 1000.0 * (k + 100) as f64 / 48_000.0).sin();
                (s[0] as f64 - ideal).abs()
            })
            .fold(0.0, f64::max);
        assert!(worst < 0.002, "{worst}");
    }

    /// A device whose clock runs `speed` times as fast as QPC, sending 10 ms packets with a
    /// click at every whole second of real time, for a minute.
    fn drifting(rate: u32, speed: f64) -> Vec<f32> {
        let feed = Mutex::new(Feed::default());
        let mut line = Timeline::new(rate);
        let true_rate = rate as f64 * speed;
        let packet = rate as usize / 100;
        let mut heard = Vec::new();
        let mut n = 0usize;
        let start = frame_at(T0);
        while heard.len() < 60 * RATE as usize {
            let frames: Vec<[f32; 2]> = (n..n + packet)
                .map(|i| {
                    // The first sample of each second.
                    let second = |i: usize| (i as f64 / true_rate).floor();
                    let click = i == 0 || second(i) != second(i - 1);
                    [if click { 1.0 } else { 0.0 }; 2]
                })
                .collect();
            let time = T0 + (n as f64 / true_rate * TICKS as f64).round() as i64;
            line.push(time, &frames, false, &feed);
            n += packet;
            // The pump: everything up to 100 ms before this packet's end.
            let until = frame_at(time) - RATE as i64 / 10;
            let at = start + heard.len() as i64;
            if until > at {
                let mut out = vec![[0f32; 2]; (until - at) as usize];
                feed.lock().unwrap().read(at, &mut out);
                heard.extend(out.iter().map(|s| s[0]));
            }
        }
        heard
    }

    #[test]
    fn a_drifting_device_clock_stays_on_time() {
        for (rate, speed) in [
            (48_000, 1.001),
            (48_000, 0.999),
            (44_100, 1.001),
            (44_100, 0.999),
        ] {
            let heard = drifting(rate, speed);
            // Every click lands within a millisecond of its second, minute after minute.
            for second in 1..59 {
                let around = second * RATE as usize - 480..second * RATE as usize + 480;
                let (at, peak) = heard[around.clone()]
                    .iter()
                    .enumerate()
                    .fold((0, 0f32), |m, (i, &v)| if v > m.1 { (i, v) } else { m });
                let off = at as i64 - 480;
                assert!(peak > 0.5, "{rate} {speed}: click {second} missing");
                assert!(
                    off.abs() <= 48,
                    "{rate} {speed}: click {second} {off} frames off"
                );
            }
        }
    }

    #[test]
    fn sound_after_a_gap_lands_at_its_capture_time() {
        let mixer = Mixer::default();
        let feed = mixer.add_test_source(false);
        let mut line = Timeline::new(RATE);
        let tone = |n: usize| vec![[0.5f32; 2]; n];
        // 100 ms of sound, nothing for half a second (loopback of a quiet system), then more.
        for p in 0..10 {
            line.push(T0 + p * TICKS / 100, &tone(480), false, &feed);
        }
        line.push(T0 + 6 * TICKS / 10, &tone(4800), false, &feed);
        let start = frame_at(T0);
        let tracks = mixer.take(start, 48_000 * 7 / 10);
        assert_eq!(tracks.len(), 1);
        let s = floats(&tracks[0].1);
        let level =
            |r: std::ops::Range<usize>| s[r].iter().step_by(2).all(|v| (v - 0.5).abs() < 0.01);
        let silent = |r: std::ops::Range<usize>| s[r].iter().all(|v| *v == 0.0);
        // Stereo samples: frame f is s[2f].
        assert!(level(100..2 * 4700));
        assert!(silent(2 * 4900..2 * 28_700));
        assert!(level(2 * 28_900..2 * 33_500));
    }

    #[test]
    fn separate_tracks_carry_the_system_sound_and_the_microphone_beside_the_mix() {
        let mixer = Mixer::default();
        mixer.system.store(true, Ordering::Release);
        mixer.mic.store(true, Ordering::Release);
        let (system, mic) = (mixer.add_test_source(false), mixer.add_test_source(true));
        let start = frame_at(T0);
        system
            .lock()
            .unwrap()
            .write(start, &vec![[0.25, 0.25]; 960]);
        mic.lock().unwrap().write(start, &vec![[0.5, 0.5]; 960]);
        let one = mixer.take(start, 480);
        assert_eq!(one.iter().map(|t| t.0).collect::<Vec<_>>(), [MIX]);
        assert!(floats(&one[0].1).iter().all(|v| (v - 0.75).abs() < 0.001));
        mixer.set_separate(true);
        let three = mixer.take(start + 480, 480);
        assert_eq!(
            three.iter().map(|t| t.0).collect::<Vec<_>>(),
            [MIX, GAME, MIC]
        );
        for ((_, pcm), level) in three.iter().zip([0.75, 0.25, 0.5]) {
            assert!(floats(pcm).iter().all(|v| (v - level).abs() < 0.001));
        }
        mixer.mic.store(false, Ordering::Release);
        assert_eq!(
            mixer.take(start + 960, 480).len(),
            2,
            "no microphone track without one"
        );
    }

    #[test]
    fn process_loopback_uses_7_1_float_and_keeps_unity_front_level() {
        let fmt = apps::format_7_1();
        let channels = fmt.Format.nChannels;
        let rate = fmt.Format.nSamplesPerSec;
        let bits = fmt.Format.wBitsPerSample;
        let mask = fmt.dwChannelMask;
        assert_eq!(channels, 8);
        assert_eq!(rate, RATE);
        assert_eq!(bits, 32);
        assert_eq!(mask, 0x63F);

        // Stereo source placed on front left/right of a 7.1 capture must keep unity gain
        // (no -13.5 dB Windows downmix attenuation), and center comes in at -3 dB.
        let mut out = Vec::new();
        let pkt = [
            0.5f32, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, // front stereo at -6 dBFS
            0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, // center only
        ];
        apps::downmix_f32(&pkt, 8, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0][0] - 0.5).abs() < 1e-6 && (out[0][1] - 0.5).abs() < 1e-6);
        assert!((out[1][0] - 0.5 * C).abs() < 1e-6 && (out[1][1] - 0.5 * C).abs() < 1e-6);
    }

    /// Windows 11's per-program capture, both ways, places its sound at the current time.
    /// `cargo test --release per_program -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn per_program_capture_follows_the_clock() {
        for include in [false, true] {
            let (feed, lost) = (Arc::<Mutex<Feed>>::default(), Arc::default());
            let capture = apps::start(std::process::id(), include, feed.clone(), lost).unwrap();
            thread::sleep(Duration::from_secs(1));
            let f = feed.lock().unwrap();
            let lag = frame_at(crate::now_ticks()) - (f.start + f.frames.len() as i64);
            println!(
                "include {include}: {} frames held, newest {lag} frames ago",
                f.frames.len()
            );
            assert!(f.frames.is_empty() || (0..RATE as i64 / 10).contains(&lag));
            drop(f);
            drop(capture);
        }
        // Play a 0.5 amplitude (-6.02 dBFS) 1 kHz sine with SoundPlayer and check the captured level.
        let wav = std::env::temp_dir().join(format!("clipper-tone-{}.wav", std::process::id()));
        let frames = RATE * 2;
        let data_bytes = frames * 4;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&RATE.to_le_bytes());
        buf.extend_from_slice(&(RATE * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = (0.5
                * (std::f64::consts::TAU * 1000.0 * i as f64 / RATE as f64).sin()
                * 32767.0) as i16;
            buf.extend_from_slice(&s.to_le_bytes());
            buf.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&wav, &buf).unwrap();
        let target = routers().sonar.unwrap_or(0);
        let (feed, lost) = (Arc::<Mutex<Feed>>::default(), Arc::default());
        let capture = apps::start(target, false, feed.clone(), lost).unwrap();
        let status = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(New-Object System.Media.SoundPlayer '{}').PlaySync()",
                    wav.display()
                ),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        thread::sleep(Duration::from_millis(100));
        let peak = feed
            .lock()
            .unwrap()
            .frames
            .iter()
            .flatten()
            .map(|v| v.abs())
            .fold(0f32, f32::max);
        drop(capture);
        let _ = std::fs::remove_file(&wav);
        let db = 20.0 * peak.log10();
        println!("process loopback 0.5 sine peak: {peak:.4} ({db:.2} dBFS)");
        assert!(db > -9.0, "expected near -6 dBFS, got {db:.2} dBFS");

        // The default playback device through cpal: silent while nothing plays.
        let dev = cpal::default_host().default_output_device().unwrap();
        let (feed, lost) = (Arc::<Mutex<Feed>>::default(), Arc::default());
        let stream = open(&dev, true, feed.clone(), lost).unwrap();
        thread::sleep(Duration::from_secs(1));
        let (len, lag) = {
            let f = feed.lock().unwrap();
            (
                f.frames.len(),
                frame_at(crate::now_ticks()) - (f.start + f.frames.len() as i64),
            )
        };
        drop(stream);
        println!(
            "{}: {} frames held, newest {lag} frames ago",
            device_name(&dev),
            len
        );
        assert!(len == 0 || (-(RATE as i64) / 50..RATE as i64 / 10).contains(&lag));
    }

    #[test]
    fn game_only_never_falls_back_to_devices_and_retries_on_new_game() {
        let mut p = SystemPolicy::new(true);
        // Three per-process open failures for game 100 silence system audio instead of falling
        // back to playback devices or all-program capture.
        for _ in 0..3 {
            assert_eq!(
                p.pick(true, 100, true, false),
                (SystemChoice::GameApps(100), None)
            );
            assert_eq!(p.failed_apps(true), None);
        }
        let (choice, msg) = p.pick(true, 100, true, false);
        assert_eq!(choice, SystemChoice::Silent);
        assert!(msg.is_some(), "should log once when silencing a game");
        assert_eq!(
            p.pick(true, 100, true, false),
            (SystemChoice::Silent, None),
            "subsequent ticks stay silent without repeating the log"
        );

        // Switching to another game resets the failure counter and retries per-process capture.
        assert_eq!(
            p.pick(true, 200, true, false),
            (SystemChoice::GameApps(200), None)
        );
        p.opened_apps(true);
        assert_eq!(
            p.pick(true, 200, true, false),
            (SystemChoice::GameApps(200), None)
        );

        // On Windows 10 (no per-process capture), game-only also records no system sound rather
        // than leaking other apps into a game clip.
        let mut win10 = SystemPolicy::new(false);
        let (choice, msg) = win10.pick(true, 100, true, false);
        assert_eq!(choice, SystemChoice::Silent);
        assert!(msg.is_some());
        assert_eq!(
            win10.pick(true, 100, true, false),
            (SystemChoice::Silent, None)
        );

        // All-apps failures fall back to devices in normal mode without poisoning game-only.
        let mut normal = SystemPolicy::new(true);
        for i in 0..3 {
            assert_eq!(
                normal.pick(false, 100, true, false),
                (SystemChoice::AllApps, None)
            );
            assert_eq!(normal.failed_apps(false).is_some(), i == 2);
        }
        assert_eq!(
            normal.pick(false, 100, true, false),
            (SystemChoice::Devices, None)
        );
        assert_eq!(
            normal.pick(true, 100, true, false),
            (SystemChoice::GameApps(100), None)
        );
    }
}
