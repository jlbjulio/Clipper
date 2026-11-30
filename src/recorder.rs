//! Records the screen and sound into the replay buffer and cuts clips out of it.
//!
//! Threads: the capture callback converts each frame on the GPU into one of a few owned
//! textures and hands it to the encoder thread, dropping the frame when all are busy, so
//! capture never waits for an encoder. The encoder thread writes video packets into the ring.
//! The audio pump (every 20 ms) pulls PCM from the mixer on the same clock, encodes it and
//! writes the AAC packets. A saver thread waits for the packets up to the keypress, then muxes
//! that window from the ring into an MP4.
//!
//! One video encoder and one AAC encoder run for as long as recording does; a new one starts
//! only for another GPU, a failure, or new encoding settings.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::audio::{self, Mixer, RATE};
use crate::capture::Gpu;
use crate::config::{self, Quality};
use crate::convert::{self, Converter, SLOTS};
use crate::encoder::{self, AAC_CONFIG, AudioEncoder, Backend, Packet, VideoEncoder};
use crate::log;
use crate::mp4::{self, Codec};
use crate::ring::{self, Ring, VIDEO};

/// How long to wait before building an encoder again after one failed, so a broken driver
/// costs one attempt a second instead of one per frame.
const RETRY: Duration = Duration::from_secs(1);
/// How long frames may go into the video encoder with no packet coming out before it counts
/// as stuck rather than recording.
const STALL: i64 = 2 * TICKS;
/// `TimeSpan` units (100 ns) per second.
pub const TICKS: i64 = 10_000_000;
/// How long after the keypress a save waits for the frames and sound captured before it to
/// come out of the encoders.
const SETTLE: i64 = TICKS * 3 / 10;
/// The longest a save waits for that, in real time, before it muxes what is there.
const SETTLE_LIMIT: Duration = Duration::from_secs(2);
const AAC_FRAME: i64 = 1024 * TICKS / RATE as i64;

/// The error a clip request gets when there is no recorded history to cut it from.
pub const NOTHING_RECORDED: &str = "nothing recorded yet";

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Params {
    pub clip_secs: u32,
    pub fps: u32,
    pub quality: Quality,
    /// Overrides `quality` when non-zero.
    pub bitrate_kbps: u32,
    /// The video format asked for; the GPU may record H.264 instead.
    pub codec: config::Codec,
}

impl Params {
    fn bitrate(&self, (w, h): (u32, u32)) -> u32 {
        if self.bitrate_kbps > 0 {
            self.bitrate_kbps * 1000
        } else {
            self.quality.bitrate(w, h, self.fps)
        }
    }

    /// Whether moving from `self` to `new` needs a new encoder: the clip length does not.
    fn encoding_differs(&self, new: &Params) -> bool {
        (self.fps, self.quality, self.bitrate_kbps, self.codec)
            != (new.fps, new.quality, new.bitrate_kbps, new.codec)
    }
}

/// What happened to a requested clip, reported back to the tray: its path, size in bytes and
/// length in `TICKS`.
pub type Outcome = Result<(PathBuf, u64, i64), String>;

/// Turns a captured frame into slot `slot` of the recording's owned textures.
pub trait Convert: Send {
    fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        picture: (u32, u32),
        slot: usize,
    ) -> Result<(), String>;
}

impl Convert for Converter {
    fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        picture: (u32, u32),
        slot: usize,
    ) -> Result<(), String> {
        Converter::convert(self, src, picture, slot)
    }
}

/// Starts the video encoder for a pipeline, on the encoder thread: `(params, bitrate)`.
pub type StartVideo = Box<dyn FnOnce(&Params, u32) -> Result<Box<dyn VideoEncoder>, String> + Send>;

/// A video pipeline about to start: the converter, how to start its encoder, and what it
/// records: the settings (a software encoder records less), size and format.
pub struct Pipeline {
    pub conv: Box<dyn Convert>,
    pub start: StartVideo,
    pub params: Params,
    pub canvas: (u32, u32),
    pub codec: config::Codec,
}

/// What builds converters and encoders: the GPU in the app, fakes in tests.
pub trait Factory: Send + Sync {
    /// A pipeline recording `p` from a source of `size`. Runs on the capture thread, so it
    /// must be quick.
    fn pipeline(&self, p: Params, size: (u32, u32)) -> Result<Pipeline, String>;
    fn audio(&self) -> Result<Box<dyn AudioEncoder>, String>;
    fn device_removed(&self) -> bool {
        false
    }
    /// Moves encoding to `gpu`; true when that is a change.
    fn set_gpu(&self, _gpu: Arc<Gpu>) -> bool {
        false
    }
}

/// The live video pipeline: the converter used in the capture callback and the channel to
/// its encoder thread.
struct Video {
    conv: Box<dyn Convert>,
    frames: Sender<(usize, i64)>,
    /// Slots handed to the encoder thread and not yet read by it.
    busy: Arc<AtomicUsize>,
    next: usize,
    /// Set by the encoder thread when its encoder failed.
    dead: Arc<AtomicBool>,
    frame: i64,
    next_due: i64,
    first: Option<i64>,
    /// The newest frame that reached the pipeline, kept or not.
    newest: i64,
}

struct Audio {
    /// One AAC encoder per track (`audio::MIX`...) with its replay buffer session.
    tracks: Vec<(u8, Box<dyn AudioEncoder>, u32)>,
    /// Where this run of sound starts, and how many frames went in since.
    first: i64,
    sent: u64,
}

/// What the recorder's threads share.
struct Shared {
    factory: Arc<dyn Factory>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    dir: PathBuf,
    ring: Mutex<Option<Ring>>,
    /// The clip length setting, in seconds.
    clip_secs: AtomicU32,
    /// The current video encoder's bitrate, for sizing the ring.
    bitrate: AtomicU32,
    /// The first frame of the running video pipeline; 0 while none runs. Audio follows it.
    video_start: AtomicI64,
    /// Where the newest AAC packet in the ring ends; `i64::MIN` while no sound is recorded.
    audio_mark: AtomicI64,
    /// The time of the newest video packet in the ring; `i64::MIN` while none.
    video_mark: AtomicI64,
    /// Encoder threads still running (a stopped one drains its last packets).
    threads: AtomicUsize,
    /// `from` timestamps of queued or in-flight clip saves; shrinking waits until empty and
    /// trimming never drops history needed by the oldest one.
    pending_saves: Mutex<Vec<i64>>,
    /// A smaller ring size or shorter history was requested while a save was pending.
    needs_resize: AtomicBool,
}

impl Shared {
    fn keep(&self) -> i64 {
        (self.clip_secs.load(Ordering::Acquire) as i64 + 2) * TICKS
    }

    fn current_run(&self) -> u64 {
        self.ring
            .lock()
            .unwrap()
            .as_ref()
            .map_or(1, Ring::current_run)
    }

    fn queue_save(&self, from: i64) {
        let mut pending = self.pending_saves.lock().unwrap();
        pending.push(from);
        let pin = pending.iter().copied().min();
        if let Some(r) = self.ring.lock().unwrap().as_mut() {
            r.set_pin(pin);
        }
    }

    /// Removes one pending save and updates the ring's trim pin; returns true when none remain.
    fn finish_save(&self, from: i64) -> bool {
        let mut pending = self.pending_saves.lock().unwrap();
        if let Some(i) = pending.iter().position(|&f| f == from) {
            pending.swap_remove(i);
        }
        let pin = pending.iter().copied().min();
        if let Some(r) = self.ring.lock().unwrap().as_mut() {
            r.set_pin(pin);
        }
        pending.is_empty()
    }

    /// Opens the ring, or resizes it for the current clip length and bitrate. Shrinking is
    /// deferred while any save is still pending so queued clips keep their history and bytes.
    fn prepare_ring(&self) -> std::io::Result<()> {
        self.prepare_ring_with(|r, size| r.reserve(size))
    }

    fn prepare_ring_with(
        &self,
        mut reserve: impl FnMut(&mut Ring, u64) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let mut size = capacity(
            self.bitrate.load(Ordering::Acquire),
            self.clip_secs.load(Ordering::Acquire),
        );
        let keep = self.keep();
        let pending = self.pending_saves.lock().unwrap();
        let pin = pending.iter().copied().min();
        let saving = pin.is_some();
        let mut ring = self.ring.lock().unwrap();
        if let Some(r) = ring.as_mut() {
            let current = r.capacity();
            if saving && (size < current || keep < r.keep()) {
                self.needs_resize.store(true, Ordering::Release);
                size = size.max(current);
            }
            if size > current {
                // On a nearly full disk, retry smaller growth targets down to `current`, never
                // shrinking below the existing ring.
                while size > current {
                    match reserve(r, size) {
                        Ok(()) => break,
                        Err(e) => {
                            log(&format!("replay buffer of {} MB failed: {e}", size >> 20));
                            size = (size / 2).max(current);
                        }
                    }
                }
            } else if size < current
                && let Err(e) = reserve(r, size)
            {
                log(&format!("replay buffer resize failed: {e}"));
            }
        } else {
            loop {
                // Disk Cleanup can empty %TEMP% while Clipper runs.
                let _ = fs::create_dir_all(&self.dir);
                match Ring::create(&self.dir.join("replay.ring"), size, keep) {
                    Ok(r) => {
                        *ring = Some(r);
                        break;
                    }
                    // A nearly full disk still records, just less of it.
                    Err(e) if size > MIN_RING => {
                        log(&format!("replay buffer of {} MB failed: {e}", size >> 20));
                        size = (size / 2).max(MIN_RING);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let r = ring.as_mut().unwrap();
        let effective_keep = if saving { keep.max(r.keep()) } else { keep };
        r.set_keep(effective_keep);
        r.set_pin(pin);
        if !saving {
            self.needs_resize.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn append(
        &self,
        track: u8,
        session: u32,
        pts: i64,
        duration: i64,
        key: bool,
        data: &[u8],
    ) -> bool {
        let mut ring = self.ring.lock().unwrap();
        let Some(ring) = ring.as_mut() else {
            return false;
        };
        match ring.append(track, session, pts, duration, key, data) {
            Ok(()) => true,
            Err(e) => {
                log(&format!("replay buffer write failed: {e}"));
                false
            }
        }
    }

    fn session(&self, codec: Codec) -> Option<u32> {
        self.ring.lock().unwrap().as_mut().map(|r| r.session(codec))
    }

    fn session_in_run(&self, codec: Codec, run: u64) -> Option<u32> {
        self.ring
            .lock()
            .unwrap()
            .as_mut()
            .map(|r| r.session_in_run(codec, run))
    }

    /// Muxes `[from, end)` from the ring into `out`.
    fn save(&self, from: i64, end: i64, out: &PathBuf) -> Outcome {
        let (window, file) = {
            let ring = self.ring.lock().unwrap();
            let ring = ring.as_ref().ok_or(NOTHING_RECORDED)?;
            let window = ring.window(from, end).ok_or(NOTHING_RECORDED)?;
            (window, ring.reader().map_err(|e| e.to_string())?)
        };
        let _ = out.parent().map(fs::create_dir_all);
        let length = mp4::write_clip(
            &window,
            |e, buf| {
                ring::read(&file, e, buf)?;
                // Checked after reading: recording only moves forward, so bytes still
                // intact now were intact while they were read.
                let ring = self.ring.lock().unwrap();
                if ring.as_ref().is_some_and(|r| r.intact(e)) {
                    Ok(())
                } else {
                    Err(std::io::Error::other(
                        "recording overwrote part of this clip while it was being saved",
                    ))
                }
            },
            out,
        )
        .map_err(|e| e.to_string())?;
        let bytes = fs::metadata(out).map_err(|e| e.to_string())?.len();
        Ok((out.clone(), bytes, length))
    }
}

/// The smallest replay buffer worth recording into.
const MIN_RING: u64 = 64 << 20;

/// Bytes the ring needs for `clip_secs` at `bitrate`: the peak rate plus sound, the keyframe
/// interval before the clip, and a quarter more for scenes busier than the average.
pub fn capacity(bitrate: u32, clip_secs: u32) -> u64 {
    let per_sec = (bitrate as u64 / 3 * 4 + 160_000) / 8;
    (per_sec * (clip_secs as u64 + 4) * 5 / 4 + (16 << 20)).max(MIN_RING)
}

enum Job {
    Save {
        from: i64,
        end: i64,
        out: PathBuf,
    },
    /// Answers once the jobs before it are done.
    Flush(Sender<()>),
}

pub struct Recorder {
    shared: Arc<Shared>,
    params: Mutex<Params>,
    /// The size recordings are made at: the monitor's, while nothing else is known.
    canvas: Mutex<Option<(u32, u32)>>,
    video: Mutex<Option<Video>>,
    audio: Mutex<Option<Audio>>,
    /// When building a pipeline last failed.
    failed: Mutex<Option<Instant>>,
    /// Off between `stop` and `run`: a frame still in flight from a closed capture session must
    /// not start a new pipeline.
    running: AtomicBool,
    jobs: Sender<Job>,
}

impl Recorder {
    pub fn new(
        factory: Arc<dyn Factory>,
        dir: PathBuf,
        params: Params,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
        on_saved: impl Fn(Outcome) + Send + 'static,
    ) -> Arc<Self> {
        let (jobs, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            factory,
            clock,
            dir,
            ring: Mutex::new(None),
            clip_secs: AtomicU32::new(params.clip_secs),
            bitrate: AtomicU32::new(0),
            video_start: AtomicI64::new(0),
            audio_mark: AtomicI64::new(i64::MIN),
            video_mark: AtomicI64::new(i64::MIN),
            threads: AtomicUsize::new(0),
            pending_saves: Mutex::new(Vec::new()),
            needs_resize: AtomicBool::new(false),
        });
        let saver = shared.clone();
        thread::spawn(move || save_jobs(rx, &saver, on_saved));
        Arc::new(Self {
            shared,
            params: Mutex::new(params),
            canvas: Mutex::new(None),
            video: Mutex::new(None),
            audio: Mutex::new(None),
            failed: Mutex::new(None),
            running: AtomicBool::new(false),
            jobs,
        })
    }

    /// Accepts frames again; the next one starts the encoders if none run. `canvas` is the size
    /// to record at when a new encoder starts (the monitor's resolution).
    pub fn run(&self, canvas: Option<(u32, u32)>) {
        if canvas.is_some() {
            *self.canvas.lock().unwrap() = canvas;
        }
        if !self.running.swap(true, Ordering::AcqRel)
            && let Some(r) = self.shared.ring.lock().unwrap().as_mut()
        {
            r.resume();
        }
    }

    /// Stops recording (pause, sleep, or nothing to record); the recorded history stays
    /// available for a clip. The encoders finish their last packets in the background.
    pub fn stop(&self) {
        let was_running = self.running.swap(false, Ordering::AcqRel);
        self.end_video();
        if let Some(a) = self.audio.lock().unwrap().take() {
            self.end_audio(a);
        }
        if was_running && let Some(r) = self.shared.ring.lock().unwrap().as_mut() {
            r.stop((self.shared.clock)());
        }
    }

    /// Stores the last packets of every track.
    fn end_audio(&self, a: Audio) {
        for (track, mut enc, session) in a.tracks {
            self.write_audio(track, session, enc.drain());
        }
    }

    fn end_video(&self) {
        self.shared.video_start.store(0, Ordering::Release);
        // Dropping the channel tells the encoder thread to drain and end.
        drop(self.video.lock().unwrap().take());
    }

    /// Starts new encoders with the next frame.
    pub fn restart(&self) {
        self.end_video();
    }

    /// Moves encoding to another GPU; call it before starting a capture session on that GPU.
    pub fn set_gpu(&self, gpu: Arc<Gpu>) {
        if self.shared.factory.set_gpu(gpu) {
            self.restart();
            *self.failed.lock().unwrap() = None;
        }
    }

    /// Applies new settings. New encoding settings restart the encoder; a new clip length
    /// only resizes the replay buffer.
    pub fn set_params(&self, p: Params) {
        let old = std::mem::replace(&mut *self.params.lock().unwrap(), p);
        self.shared.clip_secs.store(p.clip_secs, Ordering::Release);
        if old.encoding_differs(&p) {
            self.restart();
        } else if old.clip_secs != p.clip_secs
            && self.shared.ring.lock().unwrap().is_some()
            && let Err(e) = self.shared.prepare_ring()
        {
            log(&format!("replay buffer resize failed: {e}"));
        }
    }

    /// Saves the `clip_secs` seconds (the setting at this moment) ending at `end` to `out`.
    pub fn save(&self, end: i64, out: PathBuf) {
        let secs = self.params.lock().unwrap().clip_secs as i64;
        let from = end - secs * TICKS;
        self.shared.queue_save(from);
        if self.jobs.send(Job::Save { from, end, out }).is_err() {
            self.shared.finish_save(from);
        }
    }

    /// Takes a captured frame: the `size` picture in the top-left corner of `tex`.
    pub fn on_frame(&self, tex: &ID3D11Texture2D, ts: i64, size: (u32, u32)) {
        self.frame(ts, size, |c, slot| c.convert(tex, size, slot));
    }

    fn frame(
        &self,
        ts: i64,
        picture: (u32, u32),
        convert: impl FnOnce(&mut dyn Convert, usize) -> Result<(), String>,
    ) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.video.lock().unwrap();
        if guard
            .as_ref()
            .is_some_and(|v| v.dead.load(Ordering::Acquire))
        {
            *guard = None;
            self.shared.video_start.store(0, Ordering::Release);
            *self.failed.lock().unwrap() = Some(Instant::now());
        }
        if guard.is_none() {
            if self
                .failed
                .lock()
                .unwrap()
                .is_some_and(|at| at.elapsed() < RETRY)
                || self.shared.factory.device_removed()
            {
                return;
            }
            match self.start_video(picture) {
                Ok(v) => {
                    *guard = Some(v);
                    *self.failed.lock().unwrap() = None;
                }
                Err(e) => {
                    self.shared.factory.device_removed();
                    log(&format!("encoder setup failed: {e}"));
                    *self.failed.lock().unwrap() = Some(Instant::now());
                    return;
                }
            }
        }
        let v = guard.as_mut().unwrap();
        v.newest = v.newest.max(ts);
        // Cap the frame rate on high-refresh monitors. Half a frame of slack keeps content that a
        // 144 Hz display presents at uneven 14/21 ms intervals; the average stays on target.
        if v.first.is_some() && ts < v.next_due - v.frame / 2 {
            return;
        }
        // Every slot still waits for the encoder: drop this frame rather than wait.
        if v.busy.load(Ordering::Acquire) >= SLOTS {
            return;
        }
        let slot = v.next;
        if let Err(e) = convert(v.conv.as_mut(), slot) {
            // A reset GPU fails every frame from here on: rebuild instead of logging each one.
            self.shared.factory.device_removed();
            log(&format!("frame conversion failed: {e}"));
            v.dead.store(true, Ordering::Release);
            return;
        }
        v.next = (slot + 1) % SLOTS;
        v.busy.fetch_add(1, Ordering::AcqRel);
        if v.frames.send((slot, ts)).is_err() {
            v.dead.store(true, Ordering::Release);
            return;
        }
        v.next_due = if ts > v.next_due + v.frame {
            ts + v.frame
        } else {
            v.next_due + v.frame
        };
        if v.first.is_none() {
            v.first = Some(ts);
            self.shared.video_start.store(ts, Ordering::Release);
        }
    }

    fn start_video(&self, picture: (u32, u32)) -> Result<Video, String> {
        let size = self.canvas.lock().unwrap().unwrap_or(picture);
        let Pipeline {
            conv,
            start,
            params: p,
            canvas,
            codec,
        } = self
            .shared
            .factory
            .pipeline(*self.params.lock().unwrap(), size)?;
        let bitrate = p.bitrate(canvas);
        let run = self.shared.current_run();
        let (tx, rx) = mpsc::channel();
        let busy = Arc::new(AtomicUsize::new(0));
        let dead = Arc::new(AtomicBool::new(false));
        let (shared, b, d) = (self.shared.clone(), busy.clone(), dead.clone());
        shared.threads.fetch_add(1, Ordering::AcqRel);
        thread::spawn(move || {
            let com = unsafe {
                windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                )
            }
            .is_ok();
            let out = VideoOut {
                canvas,
                codec,
                frame: TICKS / p.fps.max(1) as i64,
                run,
                description: None,
                session: 0,
                need_key: true,
            };
            encode_video(&shared, start, &p, bitrate, out, rx, &b, &d);
            shared.threads.fetch_sub(1, Ordering::AcqRel);
            if com {
                unsafe { windows::Win32::System::Com::CoUninitialize() };
            }
        });
        Ok(Video {
            conv,
            frames: tx,
            busy,
            next: 0,
            dead,
            frame: TICKS / p.fps.max(1) as i64,
            next_due: 0,
            first: None,
            newest: i64::MIN,
        })
    }

    /// True while the video encoder turns frames into packets: one came out since it started,
    /// and frames are not piling up without packets. A still screen sends no frames and still
    /// counts; a failed or stuck encoder, or none yet, does not.
    pub fn recording(&self) -> bool {
        let mark = self.shared.video_mark.load(Ordering::Acquire);
        self.video.lock().unwrap().as_ref().is_some_and(|v| {
            !v.dead.load(Ordering::Acquire)
                && v.first.is_some_and(|first| mark >= first)
                && v.newest - mark < STALL
        })
    }

    /// Encodes the sound due up to `now`, on the same clock as the video frames. Returns true
    /// when capture should restart (the video encoder failed, or an audio-stall gap closed it):
    /// a still screen sends no frame that would start a new one.
    pub fn pump_audio(&self, now: i64, mixer: &Mixer) -> bool {
        let gap = self.pump(now - audio::LATENCY, |at, n| mixer.take(at, n));
        gap || self.wants_frame()
    }

    /// True once, a while after the video pipeline failed, while recording.
    fn wants_frame(&self) -> bool {
        let mut video = self.video.lock().unwrap();
        let mut failed = self.failed.lock().unwrap();
        if video
            .as_ref()
            .is_some_and(|v| v.dead.load(Ordering::Acquire))
        {
            *video = None;
            self.shared.video_start.store(0, Ordering::Release);
            *failed = Some(Instant::now());
        }
        let due = video.is_none()
            && self.running.load(Ordering::Acquire)
            && failed.is_some_and(|at| at.elapsed() >= RETRY)
            && !self.shared.factory.device_removed();
        if due {
            *failed = None;
        }
        due
    }

    /// Encodes the sound up to `now`. `take(at, frames)` gives the PCM of each track from 48 kHz
    /// frame `at` (see `audio::frame_at`). Returns true when a gap closed the video encoder.
    fn pump(&self, now: i64, take: impl FnOnce(i64, usize) -> Vec<(u8, Vec<u8>)>) -> bool {
        let start = self.shared.video_start.load(Ordering::Acquire);
        let mut guard = self.audio.lock().unwrap();
        // Sound starts with the first frame and goes on while a new video encoder starts.
        if !self.running.load(Ordering::Acquire)
            || (guard.is_none() && start == 0)
            || self.shared.ring.lock().unwrap().is_none()
        {
            return false;
        }
        let a = guard.get_or_insert_with(|| Audio {
            tracks: Vec::new(),
            first: start,
            sent: 0,
        });
        let Some(frames) = audio_due(a.first, now, a.sent) else {
            // Sleep or a stalled PC: the missing time is no part of any clip. The sound starts
            // over at `now` instead of filling the gap with silence.
            let gap_at = a.first + (a.sent as i128 * TICKS as i128 / RATE as i128) as i64;
            log("recording resumed after a gap");
            let ended = std::mem::replace(
                a,
                Audio {
                    tracks: Vec::new(),
                    first: now,
                    sent: 0,
                },
            );
            self.end_audio(ended);
            if let Some(r) = self.shared.ring.lock().unwrap().as_mut() {
                r.gap(gap_at);
            }
            self.restart();
            return true;
        };
        if frames == 0 {
            return false;
        }
        let time = a.first + (a.sent as i128 * TICKS as i128 / RATE as i128) as i64;
        let pcm = take(audio::frame_at(a.first) + a.sent as i64, frames as usize);
        a.sent += frames;
        // A track that is no longer mixed (separate tracks turned off) stores its last packets.
        let (kept, ended) = std::mem::take(&mut a.tracks)
            .into_iter()
            .partition(|t| pcm.iter().any(|(id, _)| *id == t.0));
        a.tracks = kept;
        self.end_audio(Audio {
            tracks: ended,
            ..*a
        });
        for (id, data) in pcm {
            if !a.tracks.iter().any(|t| t.0 == id) {
                match self.audio_track() {
                    Ok((enc, session)) => a.tracks.push((id, enc, session)),
                    Err(e) => {
                        log(&format!("audio encoder setup failed: {e}"));
                        continue;
                    }
                }
            }
            let (_, enc, session) = a.tracks.iter_mut().find(|t| t.0 == id).unwrap();
            let packets = enc.encode(&data, time);
            self.write_audio(id, *session, packets);
        }
        false
    }

    /// A new AAC encoder and its replay buffer session.
    fn audio_track(&self) -> Result<(Box<dyn AudioEncoder>, u32), String> {
        let enc = self.shared.factory.audio()?;
        let codec = Codec::Aac {
            config: AAC_CONFIG.to_vec(),
            channels: 2,
            rate: RATE,
        };
        let session = self.shared.session(codec).ok_or("no replay buffer yet")?;
        Ok((enc, session))
    }

    fn write_audio(&self, track: u8, session: u32, packets: Result<Vec<Packet>, String>) {
        match packets {
            Ok(packets) => {
                for p in packets {
                    if self
                        .shared
                        .append(track, session, p.time, AAC_FRAME, true, &p.data)
                        && track == audio::MIX
                    {
                        self.shared
                            .audio_mark
                            .store(p.time + AAC_FRAME, Ordering::Release);
                    }
                }
            }
            Err(e) => log(&format!("audio encode failed: {e}")),
        }
    }

    /// Returns once every requested clip is written and the encoders have stored their last
    /// packets, or after `timeout`.
    #[cfg(test)]
    pub fn flush(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let (tx, rx) = mpsc::channel();
        if self.jobs.send(Job::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(timeout);
        }
        while self.shared.threads.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// For Quit: stops recording, waits for every requested clip to finish writing, gives
    /// encoder threads up to `timeout` to drain, then closes the replay buffer so its folder
    /// can be deleted.
    pub fn close(&self, timeout: Duration) {
        self.stop();
        let (tx, rx) = mpsc::channel();
        if self.jobs.send(Job::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
        let deadline = Instant::now() + timeout;
        while self.shared.threads.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        *self.shared.ring.lock().unwrap() = None;
    }
}

/// Audio frames due at `now` for a run of sound that started at `first` and has `sent` frames,
/// or None when more than a second is missing: the PC slept or the pump stalled, and filling
/// that gap with silence would allocate it all at once (gigabytes after a night) and pad the
/// clip.
fn audio_due(first: i64, now: i64, sent: u64) -> Option<u64> {
    let due = ((now - first).max(0) as i128 * RATE as i128 / TICKS as i128) as u64;
    Some(due.saturating_sub(sent)).filter(|&n| n <= RATE as u64)
}

/// The encoder thread: frames in, packets into the ring, until the pipeline is dropped.
#[allow(clippy::too_many_arguments)]
fn encode_video(
    shared: &Shared,
    start: StartVideo,
    p: &Params,
    bitrate: u32,
    mut out: VideoOut,
    frames: Receiver<(usize, i64)>,
    busy: &AtomicUsize,
    dead: &AtomicBool,
) {
    shared.bitrate.store(bitrate, Ordering::Release);
    if let Err(e) = shared.prepare_ring() {
        log(&format!("cannot create the replay buffer: {e}"));
        dead.store(true, Ordering::Release);
        return;
    }
    let mut enc = match start(p, bitrate) {
        Ok(enc) => enc,
        Err(e) => {
            log(&format!("encoder setup failed: {e}"));
            dead.store(true, Ordering::Release);
            return;
        }
    };
    loop {
        let result = match frames.recv_timeout(Duration::from_millis(20)) {
            Ok((slot, ts)) => {
                let r = enc.encode(slot, ts);
                busy.fetch_sub(1, Ordering::AcqRel);
                r
            }
            // Asynchronous encoders finish frames between inputs; store them even while the
            // screen is still.
            Err(RecvTimeoutError::Timeout) => enc.collect(),
            Err(RecvTimeoutError::Disconnected) => {
                match enc.drain() {
                    Ok(packets) => out.write(shared, enc.as_ref(), packets),
                    // A stuck encoder only loses its last frames.
                    Err(e) => log(&format!("encoder drain failed: {e}")),
                }
                return;
            }
        };
        match result {
            Ok(packets) => out.write(shared, enc.as_ref(), packets),
            Err(e) => {
                log(&format!("video encode failed: {e}"));
                dead.store(true, Ordering::Release);
                return;
            }
        }
    }
}

/// Turns an encoder session's packets into ring entries.
struct VideoOut {
    canvas: (u32, u32),
    codec: config::Codec,
    frame: i64,
    run: u64,
    /// The sample description of the packets stored last.
    description: Option<Codec>,
    session: u32,
    /// Until a keyframe is stored, later frames cannot be decoded: skip them.
    need_key: bool,
}

impl VideoOut {
    /// The packet as an MP4 sample, and the sample description its parameter sets give; a
    /// keyframe without them uses the encoder's.
    fn sample(&self, p: &Packet, enc: &dyn VideoEncoder) -> (Vec<u8>, Option<Codec>) {
        let (width, height) = (self.canvas.0 as u16, self.canvas.1 as u16);
        let header = || p.keyframe.then(|| enc.header()).flatten();
        match self.codec {
            config::Codec::H264 => {
                let (sample, sets) = mp4::h264_sample(&p.data);
                let sets = sets.or_else(|| mp4::h264_sample(&header()?).1);
                let description =
                    sets.filter(|(sps, _)| sps.len() >= 4)
                        .map(|(sps, pps)| Codec::H264 {
                            width,
                            height,
                            sps,
                            pps,
                        });
                (sample, description)
            }
            config::Codec::Hevc => {
                let (sample, sets) = mp4::hevc_sample(&p.data);
                let sets = sets.or_else(|| mp4::hevc_sample(&header()?).1);
                let description = sets.map(|sets| Codec::Hevc {
                    width,
                    height,
                    sets,
                });
                (sample, description)
            }
            config::Codec::Av1 => {
                let (sample, sequence) = mp4::av1_sample(&p.data);
                let sequence = sequence.or_else(|| mp4::av1_sample(&header()?).1);
                let description = sequence.map(|sequence| Codec::Av1 {
                    width,
                    height,
                    sequence,
                });
                (sample, description)
            }
        }
    }

    fn write(&mut self, shared: &Shared, enc: &dyn VideoEncoder, packets: Vec<Packet>) {
        for p in packets {
            let (sample, description) = self.sample(&p, enc);
            if let Some(description) = description
                && self.description.as_ref() != Some(&description)
            {
                let Some(session) = shared.session_in_run(description.clone(), self.run) else {
                    continue;
                };
                self.session = session;
                self.description = Some(description);
                self.need_key = true;
            }
            if self.description.is_none() || (self.need_key && !p.keyframe) || sample.is_empty() {
                continue;
            }
            let stored =
                shared.append(VIDEO, self.session, p.time, self.frame, p.keyframe, &sample);
            self.need_key = !stored;
            if stored {
                shared.video_mark.fetch_max(p.time, Ordering::AcqRel);
            }
        }
    }
}

fn save_jobs(rx: Receiver<Job>, shared: &Shared, on_saved: impl Fn(Outcome)) {
    for job in rx {
        match job {
            Job::Save { from, end, out } => {
                // Frames and sound captured before the keypress are still on their way through
                // the encoders; give them a moment, never more than a couple of seconds.
                let waited = Instant::now();
                while waited.elapsed() < SETTLE_LIMIT {
                    let mark = shared.audio_mark.load(Ordering::Acquire);
                    let audio_done = mark == i64::MIN
                        || shared.video_start.load(Ordering::Acquire) == 0
                        || mark >= end - AAC_FRAME;
                    if (shared.clock)() >= end + SETTLE && audio_done {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                let result = shared.save(from, end, &out);
                if shared.finish_save(from)
                    && shared.needs_resize.swap(false, Ordering::AcqRel)
                    && let Err(e) = shared.prepare_ring()
                {
                    log(&format!("replay buffer resize failed: {e}"));
                }
                match &result {
                    Ok((p, ..)) => log(&format!("clip saved: {}", p.display())),
                    Err(e) => log(&format!("clip failed: {e}")),
                }
                on_saved(result);
            }
            Job::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// The real thing: converters and encoders on a GPU.
pub struct Hardware {
    gpu: Mutex<Arc<Gpu>>,
}

impl Hardware {
    pub fn new(gpu: Arc<Gpu>) -> Self {
        // Probed here, on the tray thread, rather than by the first frame's capture callback.
        encoder::caps(&gpu);
        Self {
            gpu: Mutex::new(gpu),
        }
    }
}

/// The settings `choice` records: CPU encoding is kept light enough to leave the game its
/// processor.
fn limit(mut p: Params, (backend, _): encoder::Choice) -> Params {
    if backend == Backend::MfSoftware {
        p.fps = p.fps.min(30);
        p.quality = Quality::Low;
        p.bitrate_kbps = 0;
    }
    p
}

impl Factory for Hardware {
    fn device_removed(&self) -> bool {
        self.gpu.lock().unwrap().removed()
    }

    fn pipeline(&self, p: Params, size: (u32, u32)) -> Result<Pipeline, String> {
        let gpu = self.gpu.lock().unwrap().clone();
        let choice = encoder::choose(&gpu, p.codec);
        let (params, codec) = (limit(p, choice), choice.1);
        let canvas = convert::canvas(size, codec);
        let conv = Converter::new(gpu.clone(), canvas)?;
        let slots = conv.slots();
        let start: StartVideo = Box::new(move |p, bitrate| {
            let enc = encoder::video(&gpu, slots, choice, canvas, p.fps, bitrate)
                .map_err(|e| format!("{e} ({choice:?})"))?;
            log(&format!(
                "encoding {}x{} at {} fps, {} kbps: {codec:?} with {:?}",
                canvas.0,
                canvas.1,
                p.fps,
                bitrate / 1000,
                choice.0
            ));
            Ok(enc)
        });
        Ok(Pipeline {
            conv: Box::new(conv),
            start,
            params,
            canvas,
            codec,
        })
    }

    fn audio(&self) -> Result<Box<dyn AudioEncoder>, String> {
        Ok(Box::new(encoder::Aac::new()?))
    }

    fn set_gpu(&self, gpu: Arc<Gpu>) -> bool {
        encoder::caps(&gpu);
        let mut current = self.gpu.lock().unwrap();
        !Arc::ptr_eq(&current, &gpu) && {
            *current = gpu;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::tests::{find, tracks};

    #[test]
    fn audio_is_pumped_in_small_steps_and_a_long_gap_is_skipped() {
        let start = 1_000 * TICKS;
        // The usual 20 ms pump.
        assert_eq!(
            audio_due(start, start + TICKS / 50, 0),
            Some(RATE as u64 / 50)
        );
        // Nothing new yet.
        assert_eq!(audio_due(start, start, 0), Some(0));
        // A night of sleep: never hours of silence in one allocation.
        let sent = 10 * RATE as u64;
        assert_eq!(audio_due(start, start + 8 * 3600 * TICKS, sent), None);
        // Just over a second missing is a gap; a second is not.
        assert_eq!(
            audio_due(start, start + 11 * TICKS, sent),
            Some(RATE as u64)
        );
        assert_eq!(
            audio_due(start, start + 11 * TICKS + TICKS / 50, sent),
            None
        );
    }

    #[test]
    fn the_ring_is_sized_for_the_clip_and_bitrate() {
        // 30 s at 15 Mbps: about 100 MB; 10 minutes at 100 Mbps: about 13 GB.
        let small = capacity(15_000_000, 30);
        assert!((90 << 20..130 << 20).contains(&small), "{}", small >> 20);
        let large = capacity(100_000_000, 600);
        assert!(
            (12_000 << 20..14_000 << 20).contains(&large),
            "{}",
            large >> 20
        );
        assert_eq!(capacity(1_000_000, 5), MIN_RING);
    }

    /// A fake H.264 encoder: a keyframe (with SPS/PPS that carry the bitrate, so two settings
    /// give two codec descriptions) every `gop` frames. It can fail at a frame, as on a GPU
    /// that was reset, or stop putting out packets from one on, as a hung driver.
    struct FakeVideo {
        n: u64,
        gop: u64,
        tag: u8,
        fail_at: Option<u64>,
        stall_at: Option<u64>,
    }

    impl VideoEncoder for FakeVideo {
        fn encode(&mut self, _slot: usize, time: i64) -> Result<Vec<Packet>, String> {
            if self.fail_at == Some(self.n) {
                return Err("DXGI_ERROR_DEVICE_REMOVED".into());
            }
            if self.stall_at.is_some_and(|at| self.n >= at) {
                return Ok(Vec::new());
            }
            let key = self.n.is_multiple_of(self.gop);
            self.n += 1;
            let mut data = Vec::new();
            if key {
                data.extend_from_slice(&[0, 0, 0, 1, 0x67, 100, 0, 40, self.tag]);
                data.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE]);
            }
            data.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }, 7, 7, 7]);
            Ok(vec![Packet {
                data,
                keyframe: key,
                time,
            }])
        }
        fn collect(&mut self) -> Result<Vec<Packet>, String> {
            Ok(Vec::new())
        }
        fn drain(&mut self) -> Result<Vec<Packet>, String> {
            Ok(Vec::new())
        }
        fn header(&self) -> Option<Vec<u8>> {
            None
        }
    }

    /// A fake AAC encoder: one packet per 1024 frames, stamped on the input clock.
    struct FakeAudio {
        held: usize,
        time: i64,
    }

    impl AudioEncoder for FakeAudio {
        fn encode(&mut self, pcm: &[u8], time: i64) -> Result<Vec<Packet>, String> {
            if self.held == 0 {
                self.time = time;
            }
            self.held += pcm.len() / 4;
            let mut out = Vec::new();
            while self.held >= 1024 {
                out.push(Packet {
                    data: vec![0x21; 30],
                    keyframe: true,
                    time: self.time,
                });
                self.held -= 1024;
                self.time += AAC_FRAME;
            }
            Ok(out)
        }
        fn drain(&mut self) -> Result<Vec<Packet>, String> {
            self.held = 0;
            Ok(Vec::new())
        }
    }

    struct NoConvert;
    impl Convert for NoConvert {
        fn convert(&mut self, _: &ID3D11Texture2D, _: (u32, u32), _: usize) -> Result<(), String> {
            Ok(())
        }
    }

    struct Fakes {
        audio_built: AtomicUsize,
        removed: AtomicBool,
        /// How the next video encoder fails: (at frame, stalls from frame).
        trouble: Mutex<(Option<u64>, Option<u64>)>,
    }

    impl Factory for Fakes {
        fn device_removed(&self) -> bool {
            self.removed.load(Ordering::Acquire)
        }

        fn pipeline(&self, p: Params, size: (u32, u32)) -> Result<Pipeline, String> {
            let (fail_at, stall_at) = std::mem::take(&mut *self.trouble.lock().unwrap());
            let start: StartVideo = Box::new(move |p, bitrate| {
                Ok(Box::new(FakeVideo {
                    n: 0,
                    gop: p.fps as u64,
                    tag: (bitrate / 1_000_000) as u8,
                    fail_at,
                    stall_at,
                }) as Box<dyn VideoEncoder>)
            });
            Ok(Pipeline {
                conv: Box::new(NoConvert),
                start,
                params: p,
                canvas: convert::canvas(size, p.codec),
                codec: p.codec,
            })
        }
        fn audio(&self) -> Result<Box<dyn AudioEncoder>, String> {
            self.audio_built.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(FakeAudio { held: 0, time: 0 }))
        }
    }

    /// A recorder on fakes, with a clock the test moves.
    struct Rig {
        rec: Arc<Recorder>,
        clock: Arc<AtomicI64>,
        saved: Receiver<Outcome>,
        dir: PathBuf,
        factory: Arc<Fakes>,
        taken: Arc<Mutex<Vec<usize>>>,
        /// The tracks the fake mixer hands out.
        tracks: Mutex<Vec<u8>>,
    }

    const T0: i64 = 1_000_000 * TICKS;
    const FRAME: i64 = TICKS / 30;

    fn params(clip_secs: u32, bitrate_kbps: u32) -> Params {
        Params {
            clip_secs,
            fps: 30,
            quality: Quality::Medium,
            bitrate_kbps,
            codec: config::Codec::H264,
        }
    }

    impl Rig {
        fn new(name: &str, clip_secs: u32) -> Self {
            let dir =
                std::env::temp_dir().join(format!("clipper-rec-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let clock = Arc::new(AtomicI64::new(T0));
            let c = clock.clone();
            let (tx, saved) = mpsc::channel();
            let factory = Arc::new(Fakes {
                audio_built: AtomicUsize::new(0),
                removed: AtomicBool::new(false),
                trouble: Mutex::default(),
            });
            let rec = Recorder::new(
                factory.clone(),
                dir.join("buffer"),
                params(clip_secs, 8_000),
                Arc::new(move || c.load(Ordering::Acquire)),
                move |o| {
                    let _ = tx.send(o);
                },
            );
            rec.run(Some((1280, 720)));
            Rig {
                rec,
                clock,
                saved,
                dir,
                factory,
                taken: Arc::default(),
                tracks: Mutex::new(vec![audio::MIX]),
            }
        }

        fn now(&self) -> i64 {
            self.clock.load(Ordering::Acquire)
        }

        /// Moves the clock to `to`, with a frame every 1/30 s when `moving`, and the audio pump
        /// every 20 ms. Waits for the encoder thread to keep up, as a real one would.
        fn play(&self, to: i64, moving: bool) {
            let mut t = self.now();
            while t < to {
                if moving {
                    self.rec.frame(t, (1280, 720), |_, _| Ok(()));
                    self.settle();
                }
                // Frames on the exact 30 fps grid, as a capture clock gives them.
                let mut k = (t - T0) * 30 / TICKS;
                while T0 + k * TICKS / 30 <= t {
                    k += 1;
                }
                let next = (T0 + k * TICKS / 30).min(to);
                let mut a = t;
                while a + TICKS / 50 <= next {
                    a += TICKS / 50;
                    self.clock.store(a, Ordering::Release);
                    let taken = self.taken.clone();
                    let tracks = self.tracks.lock().unwrap().clone();
                    self.rec.pump(a, |_, n| {
                        taken.lock().unwrap().push(n);
                        tracks.into_iter().map(|t| (t, vec![0; n * 4])).collect()
                    });
                }
                t = next;
                self.clock.store(t, Ordering::Release);
            }
        }

        fn settle(&self) {
            let started = Instant::now();
            while let Some(busy) = self
                .rec
                .video
                .lock()
                .unwrap()
                .as_ref()
                .map(|v| v.busy.clone())
                && busy.load(Ordering::Acquire) > 0
                && started.elapsed() < Duration::from_secs(2)
            {
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn save(&self, name: &str) -> (Vec<u8>, i64) {
            self.rec.save(self.now(), self.dir.join(name));
            self.saved_clip()
        }

        fn saved_clip(&self) -> (Vec<u8>, i64) {
            let (path, _, length) = self.saved_clip_result().unwrap();
            (fs::read(path).unwrap(), length)
        }

        fn saved_clip_result(&self) -> Outcome {
            // The saver waits for the clock to pass the keypress by SETTLE.
            let end = self.now();
            self.clock.store(end + SETTLE + 1, Ordering::Release);
            let r = self.saved.recv_timeout(Duration::from_secs(10)).unwrap();
            self.clock.store(end, Ordering::Release);
            r
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.rec.close(Duration::from_secs(5));
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn video_seconds(file: &[u8]) -> f64 {
        let v = &tracks(file)[0];
        let (shown, _) = v.edits[v.edits.len() - 1];
        shown as f64 / 1000.0
    }

    #[test]
    fn a_save_uses_the_clip_length_and_end_of_the_keypress() {
        let rig = Rig::new("bounds", 10);
        rig.play(T0 + 20 * TICKS, true);
        let end = rig.now();
        rig.rec.save(end, rig.dir.join("a.mp4"));
        // A longer clip setting and more frames right after the keypress change nothing.
        rig.rec.set_params(params(60, 8_000));
        rig.play(end + 2 * TICKS, true);
        let (file, length) = rig.saved_clip();
        assert_eq!(length, 10 * TICKS);
        assert!((video_seconds(&file) - 10.0).abs() < 0.01);
        let v = &tracks(&file)[0];
        // From the keyframe at 10 s to the last frame before the keypress: 300 frames.
        assert_eq!(v.durations.len(), 300);
        let a = &tracks(&file)[1];
        assert!(a.durations.iter().all(|&d| d == 1024));
        let audio_secs = a.durations.len() as f64 * 1024.0 / 48_000.0;
        assert!((audio_secs - 10.0).abs() < 0.05, "{audio_secs}");
    }

    #[test]
    fn a_still_screen_still_gives_a_full_clip() {
        let rig = Rig::new("still", 30);
        // One frame, then nothing moves for 100 s while the sound goes on.
        rig.play(T0 + FRAME, true);
        rig.play(T0 + 100 * TICKS, false);
        let (file, length) = rig.save("still.mp4");
        assert_eq!(length, 30 * TICKS);
        assert!((video_seconds(&file) - 30.0).abs() < 0.01);
        let t = tracks(&file);
        assert_eq!(t[0].durations.len(), 1, "the one frame is held");
        let audio_secs = t[1].durations.len() as f64 * 1024.0 / 48_000.0;
        assert!((audio_secs - 30.0).abs() < 0.05, "{audio_secs}");
    }

    #[test]
    fn new_encoding_settings_keep_the_newer_encoder_and_report_its_length() {
        let rig = Rig::new("session", 30);
        rig.play(T0 + 20 * TICKS, true);
        rig.rec.set_params(params(30, 20_000));
        rig.play(T0 + 25 * TICKS, true);
        let (file, length) = rig.save("session.mp4");
        // The new encoder's stream has another SPS: the clip is its 5 s, not a mix.
        assert!((length - 5 * TICKS).abs() <= FRAME, "{length}");
        let t = tracks(&file);
        assert_eq!(find(&t[0].stsd[8..], &[b"avc1"]).len(), 1);
        assert!(t[0].stsd.windows(5).any(|w| w == [0x67, 100, 0, 40, 20]));
        // The same settings again join with what came before.
        rig.rec.set_params(params(30, 20_000));
        rig.rec.restart();
        rig.play(T0 + 30 * TICKS, true);
        let (_, length) = rig.save("joined.mp4");
        assert!((length - 10 * TICKS).abs() <= FRAME, "{length}");
    }

    #[test]
    fn a_long_gap_restarts_the_sound_without_filling_it() {
        let rig = Rig::new("gap", 10);
        rig.play(T0 + 5 * TICKS, true);
        // The PC stalls for 8 hours without a sleep notice.
        rig.clock.store(T0 + 8 * 3600 * TICKS, Ordering::Release);
        rig.play(T0 + 8 * 3600 * TICKS + 10 * TICKS, true);
        assert!(
            rig.taken
                .lock()
                .unwrap()
                .iter()
                .all(|&n| n <= RATE as usize),
            "never more than a second of sound at once"
        );
        assert_eq!(rig.factory.audio_built.load(Ordering::Acquire), 2);
        let (file, length) = rig.save("gap.mp4");
        assert_eq!(length, 10 * TICKS);
        let a = &tracks(&file)[1];
        let audio_secs = a.durations.len() as f64 * 1024.0 / 48_000.0;
        assert!((audio_secs - 10.0).abs() < 0.05, "{audio_secs}");
    }

    #[test]
    fn separate_tracks_get_an_encoder_each_and_end_when_turned_off() {
        let rig = Rig::new("tracks", 10);
        *rig.tracks.lock().unwrap() = vec![audio::MIX, audio::GAME, audio::MIC];
        rig.play(T0 + 12 * TICKS, true);
        let (file, _) = rig.save("three.mp4");
        let t = tracks(&file);
        assert_eq!(t.len(), 4, "video, mix, game, microphone");
        for a in &t[1..] {
            let secs = a.durations.len() as f64 * 1024.0 / 48_000.0;
            assert!((secs - 10.0).abs() < 0.05, "{secs}");
        }
        assert_eq!(rig.factory.audio_built.load(Ordering::Acquire), 3);
        // Back to one track: the others stop where it was turned off.
        *rig.tracks.lock().unwrap() = vec![audio::MIX];
        rig.play(T0 + 17 * TICKS, true);
        let (file, _) = rig.save("one.mp4");
        let t = tracks(&file);
        assert_eq!(t.len(), 4);
        let secs = |i: usize| t[i].durations.len() as f64 * 1024.0 / 48_000.0;
        assert!((secs(1) - 10.0).abs() < 0.05, "{}", secs(1));
        assert!((secs(2) - 5.0).abs() < 0.05, "{}", secs(2));
    }

    #[test]
    fn stopping_keeps_the_history_and_nothing_is_recorded_before_the_first_frame() {
        let rig = Rig::new("stop", 10);
        rig.rec.save(rig.now(), rig.dir.join("none.mp4"));
        let first = rig.saved_clip_result();
        assert_eq!(first.unwrap_err(), NOTHING_RECORDED);
        rig.play(T0 + 5 * TICKS, true);
        rig.rec.stop();
        rig.rec.flush(Duration::from_secs(5));
        // Frames after a stop are ignored.
        rig.rec.frame(rig.now(), (1280, 720), |_, _| Ok(()));
        assert!(rig.rec.video.lock().unwrap().is_none());
        let (_, length) = rig.save("after.mp4");
        assert_eq!(length, 5 * TICKS);
    }

    #[test]
    fn recording_is_reported_only_while_the_encoder_produces() {
        let rig = Rig::new("state", 30);
        assert!(!rig.rec.recording(), "nothing encoded yet");
        // The GPU resets at the 71st frame: the encoder fails as every call on a removed device
        // does.
        *rig.factory.trouble.lock().unwrap() = (Some(70), None);
        rig.play(T0 + 2 * TICKS, true);
        assert!(rig.rec.recording());
        rig.play(T0 + 4 * TICKS, false);
        assert!(rig.rec.recording(), "a still screen is still recording");
        rig.play(T0 + 4 * TICKS + 30 * FRAME, true);
        assert!(!rig.rec.recording(), "the failed encoder is not");
        // With the screen still, nothing would start a new encoder: a second later the
        // recorder asks for a fresh capture, once, which is when the app reopens the GPU.
        assert!(!rig.rec.wants_frame());
        thread::sleep(RETRY + Duration::from_millis(100));
        assert!(rig.rec.wants_frame());
        assert!(!rig.rec.wants_frame());
        rig.play(T0 + 6 * TICKS, true);
        assert!(rig.rec.recording(), "the new encoder records");
        let (_, length) = rig.save("recovered.mp4");
        assert!(length > TICKS, "{length}");
    }

    #[test]
    fn a_stuck_encoder_is_not_recording() {
        let rig = Rig::new("stuck", 30);
        // From 2 s on, frames go in and nothing comes out.
        *rig.factory.trouble.lock().unwrap() = (None, Some(60));
        rig.play(T0 + TICKS, true);
        assert!(rig.rec.recording());
        rig.play(T0 + 3 * TICKS, true);
        assert!(
            rig.rec.recording(),
            "a moment without packets is not stuck yet"
        );
        rig.play(T0 + 5 * TICKS, true);
        assert!(!rig.rec.recording());
    }

    #[test]
    fn pause_and_resume_does_not_fabricate_video_across_the_gap() {
        let rig = Rig::new("b5-pause-gap", 30);
        rig.play(T0 + 10 * TICKS, true);
        rig.rec.stop();
        rig.rec.flush(Duration::from_secs(5));
        // Paused for 25 s, then resumed.
        let resume_at = T0 + 35 * TICKS;
        rig.clock.store(resume_at, Ordering::Release);
        rig.rec.run(None);
        // Saving right after resume before any new keyframe must not bridge the pause.
        let out = rig.dir.join("before-key.mp4");
        rig.rec.save(resume_at + TICKS / 2, out);
        rig.clock.store(resume_at + TICKS, Ordering::Release);
        let res = rig.saved.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(res.unwrap_err(), NOTHING_RECORDED);

        // Recording 3 s after resume gives a 3 s clip, not 30 s stretched across the pause.
        rig.play(resume_at + 4 * TICKS, true);
        let (_, length) = rig.save("after-resume.mp4");
        assert_eq!(length, 3 * TICKS);
    }

    #[test]
    fn shrinking_clip_length_does_not_invalidate_a_pending_save() {
        let rig = Rig::new("b6-shrink", 60);
        // 60 s at 40 Mbps reserves well over MIN_RING.
        rig.rec.set_params(params(60, 40_000));
        rig.play(T0 + 60 * TICKS, true);
        let big_cap = rig
            .rec
            .shared
            .ring
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .capacity();
        assert!(big_cap > MIN_RING);

        // Queue a 60 s save while the clock is still at end (so the saver waits in SETTLE),
        // then immediately shrink clip_secs to 15 s and keep writing keyframes.
        let end = rig.now();
        let out = rig.dir.join("pending-60s.mp4");
        rig.rec.save(end, out);
        rig.rec.set_params(params(15, 40_000));
        assert_eq!(
            rig.rec
                .shared
                .ring
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .capacity(),
            big_cap,
            "ring must not shrink while a save is pending"
        );
        // Advance clock and feed keyframes past SETTLE; pending save must keep its full 60 s.
        rig.play(end + 2 * TICKS, true);
        let (_, _, length) = rig
            .saved
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(length, 60 * TICKS);
        rig.rec.flush(Duration::from_secs(5));
        let shrunk = rig
            .rec
            .shared
            .ring
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .capacity();
        assert!(
            shrunk < big_cap,
            "ring should shrink once pending saves finish"
        );
    }

    #[test]
    fn close_waits_for_a_pending_save_even_with_a_short_timeout() {
        let rig = Rig::new("b7-close", 10);
        rig.play(T0 + 5 * TICKS, true);
        let end = rig.now();
        let out = rig.dir.join("quit-save.mp4");
        rig.rec.save(end, out.clone());
        // Advance the clock from another thread after 150 ms so the save takes > timeout (20 ms).
        let clock = rig.clock.clone();
        let ticker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            clock.store(end + TICKS, Ordering::Release);
        });
        rig.rec.close(Duration::from_millis(20));
        ticker.join().unwrap();
        let (path, bytes, length) = rig
            .saved
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(path, out);
        assert!(bytes > 0);
        assert_eq!(length, 5 * TICKS);
    }

    #[test]
    fn a_removed_device_only_records_again_after_replacement() {
        let rig = Rig::new("removed", 30);
        rig.play(T0 + TICKS, true);
        assert!(rig.rec.recording());
        rig.factory.removed.store(true, Ordering::Release);
        rig.rec.frame(T0 + TICKS, (1280, 720), |_, _| {
            Err("DXGI_ERROR_DEVICE_RESET".into())
        });
        assert!(!rig.rec.recording());
        assert!(!rig.rec.wants_frame());
        *rig.rec.failed.lock().unwrap() = Some(Instant::now() - RETRY);
        assert!(!rig.rec.wants_frame(), "the GPU is still gone");
        rig.play(T0 + 2 * TICKS, true);
        assert!(!rig.rec.recording());

        rig.rec.stop();
        rig.factory.removed.store(false, Ordering::Release);
        rig.rec.run(Some((1280, 720)));
        rig.play(T0 + 3 * TICKS, true);
        assert!(rig.rec.recording());
    }

    #[test]
    fn queued_save_keeps_full_length_while_recording_continues() {
        let rig = Rig::new("c2-queued", 5);
        rig.play(T0 + 10 * TICKS, true);
        // Job 1 waits in SETTLE for T0 + 14 s; Job 2 is queued behind it for [5 s, 10 s).
        rig.rec.save(T0 + 14 * TICKS, rig.dir.join("first.mp4"));
        rig.rec.save(T0 + 10 * TICKS, rig.dir.join("second.mp4"));
        // Recording advances to 15 s (past 5 s + keep = 12 s) while Job 2 is still queued.
        rig.play(T0 + 15 * TICKS, true);
        let first = rig
            .saved
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let second = rig
            .saved
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(first.2, 5 * TICKS);
        assert_eq!(
            second.2,
            5 * TICKS,
            "trimming must not drop the keyframe before a queued save"
        );
    }

    #[test]
    fn audio_gap_requests_a_fresh_frame_for_still_screen() {
        let rig = Rig::new("x3-gap-still", 10);
        let mixer = audio::Mixer::default();
        rig.play(T0 + 2 * TICKS, true);
        assert!(rig.rec.recording());
        // Unannounced 5 s stall while the screen stays still: pump_audio must ask for a restart
        // right after closing the video encoder so capture delivers a fresh frame.
        let after = T0 + 7 * TICKS;
        rig.clock.store(after, Ordering::Release);
        assert!(
            rig.rec.pump_audio(after, &mixer),
            "pump_audio must request a capture restart after an audio-stall gap"
        );
        // Capture restarts and delivers one frame of the still screen; 3 s later, saving works.
        rig.rec.frame(after, (1280, 720), |_, _| Ok(()));
        rig.settle();
        rig.play(after + 3 * TICKS, false);
        let (_, length) = rig.save("after-still-gap.mp4");
        assert_eq!(length, 3 * TICKS);
    }

    #[test]
    fn prepare_ring_never_shrinks_existing_ring_on_reserve_error() {
        let rig = Rig::new("c3-reserve-err", 60);
        rig.rec.set_params(params(60, 40_000));
        rig.play(T0 + 3 * TICKS, true);
        let initial_cap = rig
            .rec
            .shared
            .ring
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .capacity();
        assert!(initial_cap > MIN_RING);

        // Request a larger ring (120 s) when every reserve fails: must never retry below
        // `initial_cap`, and must keep the existing ring and its recorded packets intact.
        rig.rec.shared.clip_secs.store(120, Ordering::Release);
        let mut tried = Vec::new();
        rig.rec
            .shared
            .prepare_ring_with(|_, size| {
                tried.push(size);
                Err(std::io::Error::other("disk full"))
            })
            .unwrap();
        assert!(!tried.is_empty());
        assert!(
            tried.iter().all(|&s| s > initial_cap),
            "must never retry at or below existing capacity {initial_cap}: {tried:?}"
        );
        assert_eq!(
            rig.rec
                .shared
                .ring
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .capacity(),
            initial_cap
        );

        // Request a smaller ring (15 s) when reserve fails: must try once (not halve) and keep
        // the existing ring intact.
        rig.rec.shared.clip_secs.store(15, Ordering::Release);
        tried.clear();
        rig.rec
            .shared
            .prepare_ring_with(|_, size| {
                tried.push(size);
                Err(std::io::Error::other("i/o error"))
            })
            .unwrap();
        assert_eq!(tried.len(), 1);
        assert_eq!(
            rig.rec
                .shared
                .ring
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .capacity(),
            initial_cap
        );
        let (_, length) = rig.save("still-intact.mp4");
        assert_eq!(length, 3 * TICKS);
    }
}

/// The real pipeline on this PC's GPUs, headless: a moving test picture through the converter
/// and each encoder into the replay buffer, with a tone as sound, saved as a 5 s clip. Check
/// the clips with ffprobe; they go to `CLIPPER_SMOKE_DIR` (default: %TEMP%\clipper-smoke).
/// `cargo test --release smoke -- --ignored --nocapture`
#[cfg(test)]
mod smoke {
    use super::*;
    use crate::capture::bgra_texture;
    use crate::config::Codec as Format;
    use windows::Win32::Graphics::Direct3D11::D3D11_BOX;
    use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    /// Hardware with one encoder and format forced, failing instead of falling back.
    struct Forced {
        gpu: Arc<Gpu>,
        choice: encoder::Choice,
        start_error: Sender<String>,
    }

    impl Factory for Forced {
        fn pipeline(&self, p: Params, size: (u32, u32)) -> Result<Pipeline, String> {
            let (gpu, choice) = (self.gpu.clone(), self.choice);
            let canvas = convert::canvas(size, choice.1);
            let conv = Converter::new(gpu.clone(), canvas)?;
            let slots = conv.slots();
            let start_error = self.start_error.clone();
            Ok(Pipeline {
                conv: Box::new(conv),
                start: Box::new(move |p, bitrate| {
                    encoder::video(&gpu, slots, choice, canvas, p.fps, bitrate).inspect_err(|e| {
                        let _ = start_error.send(e.clone());
                    })
                }),
                params: limit(p, choice),
                canvas,
                codec: choice.1,
            })
        }
        fn audio(&self) -> Result<Box<dyn AudioEncoder>, String> {
            Ok(Box::new(encoder::Aac::new()?))
        }
    }

    fn run(gpu: Arc<Gpu>, choice: encoder::Choice, out: PathBuf) -> Outcome {
        let fps = if choice.0 == Backend::MfSoftware {
            30
        } else {
            60
        };
        let (tx, saved) = mpsc::channel();
        let (start_error, errors) = mpsc::channel();
        let rec = Recorder::new(
            Arc::new(Forced {
                gpu: gpu.clone(),
                choice,
                start_error,
            }),
            std::env::temp_dir().join(format!("clipper-smoke-ring-{}", std::process::id())),
            Params {
                clip_secs: 5,
                fps,
                quality: Quality::Medium,
                bitrate_kbps: 0,
                codec: choice.1,
            },
            Arc::new(crate::now_ticks),
            move |o| {
                let _ = tx.send(o);
            },
        );
        let (w, h) = (1920, 1080);
        rec.run(Some((w, h)));
        let src = bgra_texture(&gpu, w, h).unwrap();
        let blank = bgra_texture(&gpu, w, h).unwrap();
        let flash = bgra_texture(&gpu, w, h).unwrap();
        let black = vec![0u8; (w * h * 4) as usize];
        let white = vec![0xFFu8; (w * h * 4) as usize];
        unsafe {
            gpu.ctx
                .UpdateSubresource(&blank, 0, None, black.as_ptr() as _, w * 4, 0);
            gpu.ctx
                .UpdateSubresource(&flash, 0, None, white.as_ptr() as _, w * 4, 0);
        };

        // Sound through the real mixer on separate tracks, from two simulated devices whose
        // clocks drift 0.1% either way: the game plays a 1 kHz burst at every white frame, the
        // microphone a faint hum. Check sync by comparing the two in the clip.
        let mixer = Mixer::default();
        mixer.system.store(true, Ordering::Release);
        mixer.mic.store(true, Ordering::Release);
        mixer.set_separate(true);
        let flashes: Arc<Mutex<Vec<i64>>> = Arc::default();
        let done = Arc::new(AtomicBool::new(false));
        let devices = [(false, 44_100, 1.001), (true, 48_000, 0.999)].map(|(mic, rate, speed)| {
            let (feed, flashes, done) = (mixer.add_test_source(mic), flashes.clone(), done.clone());
            thread::spawn(move || {
                let mut line = audio::Timeline::new(rate);
                let true_rate = rate as f64 * speed;
                let t0 = crate::now_ticks();
                let mut n = 0u64;
                while !done.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                    // Sound captured until 30 ms ago, when every white frame of it is known.
                    let until = crate::now_ticks() - TICKS * 3 / 100 - t0;
                    let target = (until as f64 / TICKS as f64 * true_rate) as u64;
                    let at = |i: u64| t0 + (i as f64 / true_rate * TICKS as f64) as i64;
                    let shown = flashes.lock().unwrap().clone();
                    let frames: Vec<[f32; 2]> = (n..target.max(n))
                        .map(|i| {
                            let phase = i as f64 / true_rate * std::f64::consts::TAU;
                            let t = at(i);
                            let v = if mic {
                                0.003 * (phase * 300.0).sin()
                            } else if shown.iter().any(|&f| t >= f && t < f + TICKS / 10) {
                                0.5 * (phase * 1000.0).sin()
                            } else {
                                0.0
                            };
                            [v as f32; 2]
                        })
                        .collect();
                    if !frames.is_empty() {
                        line.push(at(n), &frames, false, &feed);
                    }
                    n = target.max(n);
                }
            })
        });
        let pump = {
            let (rec, done) = (rec.clone(), done.clone());
            thread::spawn(move || {
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                while !done.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(20));
                    rec.pump_audio(crate::now_ticks(), &mixer);
                }
            })
        };
        let started = Instant::now();
        let mut frame = 0u32;
        let mut second = 0;
        let outcome = loop {
            if let Ok(e) = errors.try_recv() {
                break Err(e);
            }
            if started.elapsed() >= Duration::from_secs(7) {
                rec.save(crate::now_ticks(), out);
                break saved.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            // The picture shrinks halfway, as a game changing its window size would: the video
            // keeps its size and encoder.
            let picture = if started.elapsed() < Duration::from_millis(3500) {
                (w, h)
            } else {
                (1600, 900)
            };
            let x = (frame * 8) % (picture.0 - 200);
            let y = (frame * 3) % (picture.1 - 200);
            let square = D3D11_BOX {
                left: x,
                top: y,
                front: 0,
                right: x + 200,
                bottom: y + 200,
                back: 1,
            };
            // The first frame of every second of the QPC clock is white.
            let now = crate::now_ticks();
            let white_frame = now / TICKS != second;
            second = now / TICKS;
            unsafe {
                if white_frame {
                    gpu.ctx.CopyResource(&src, &flash);
                } else {
                    gpu.ctx.CopyResource(&src, &blank);
                    gpu.ctx
                        .UpdateSubresource(&src, 0, Some(&square), white.as_ptr() as _, 800, 0);
                }
            }
            if white_frame {
                flashes.lock().unwrap().push(now);
            }
            rec.on_frame(&src, now, picture);
            frame += 1;
            thread::sleep(Duration::from_millis(1000 / fps as u64));
        };
        done.store(true, Ordering::Release);
        pump.join().unwrap();
        devices.into_iter().for_each(|d| d.join().unwrap());
        rec.close(Duration::from_secs(10));
        outcome
    }

    #[test]
    #[ignore]
    fn smoke() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let dir = std::env::var_os("CLIPPER_SMOKE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("clipper-smoke"));
        fs::create_dir_all(&dir).unwrap();
        let mut failed = Vec::new();
        for name in crate::capture::adapters() {
            let gpu = Arc::new(Gpu::new(&name).unwrap());
            let caps = encoder::caps(&gpu);
            let (vendor, direct) = match gpu.vendor {
                0x10DE => ("nvidia", Some(Backend::Nvenc)),
                0x1002 => ("amd", Some(Backend::Amf)),
                _ => ("other", None),
            };
            println!("{name}: {caps:?}");
            let mut choices = Vec::new();
            // NVIDIA's broken MFT activation can also disrupt later NVENC sessions in-process.
            for (backend, supported) in direct
                .into_iter()
                .map(|backend| (backend, caps.direct))
                .chain([(Backend::MfHardware, caps.mf)])
            {
                choices.extend(
                    Format::ALL
                        .into_iter()
                        .zip(supported)
                        .filter(|&(_, supported)| supported)
                        .map(|(format, _)| (backend, format)),
                );
            }
            choices.push((Backend::MfSoftware, Format::H264));
            for choice in choices {
                let tag = format!("{vendor}-{:?}-{:?}", choice.0, choice.1);
                if std::env::var("CLIPPER_SMOKE_ONLY").is_ok_and(|only| !tag.contains(&only)) {
                    continue;
                }
                let out = dir.join(format!("{tag}.mp4"));
                let result = run(gpu.clone(), choice, out);
                if vendor == "nvidia"
                    && choice.0 == Backend::MfHardware
                    && result.as_ref().is_err_and(|e| {
                        e.starts_with("starting the Media Foundation encoder:")
                            && e.contains("0x8000FFFF")
                    })
                {
                    println!(
                        "{tag}: unavailable (MFT activation returned E_UNEXPECTED, 0x8000FFFF)"
                    );
                    continue;
                }
                println!("{tag}: {result:?}");
                if result.is_err() {
                    failed.push(tag);
                }
            }
        }
        assert!(failed.is_empty(), "failed: {failed:?}");
    }
}
