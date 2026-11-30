//! The tray process: records in the background and reacts to shortcuts, the tray menu and the
//! settings window.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx,
    CoUninitialize,
};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow,
};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GUI_INMOVESIZE, GUITHREADINFO, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetMessageW, GetWindowThreadProcessId, IsWindow,
    KillTimer, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW,
    SW_SHOWNORMAL, SetTimer, TranslateMessage, WM_CONTEXTMENU, WM_HOTKEY, WM_TIMER, WM_USER,
};

use crate::capture::Source;
use crate::config::{Config, Hotkey};
use crate::games::{self, Games};
use crate::overlay::Overlay;
use crate::recorder::{Hardware, Outcome, Params, Recorder, TICKS};
use crate::text::t;
use crate::tray::{self, Tray, wide};
use crate::update::{self, Found, Updates};
use crate::{audio, capture, encoder, hotkeys, log, now_ticks, stamp, unique_path};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::Shell::NIN_BALLOONUSERCLICK;

const HK_CLIP: i32 = 1;
const HK_SHOT: i32 = 2;
const HK_PAUSE: i32 = 3;

const NIN_SELECT: usize = WM_USER as usize;
const NIN_KEYSELECT: usize = WM_USER as usize + 1;

/// Timer id that re-enables shortcuts if the settings window disappears mid-capture.
const KEYS_TIMEOUT: usize = 2;
/// Timer id that animates the saved notification.
const OVERLAY_TIMER: usize = 3;

const MENU_CLIP: u32 = 1;
const MENU_SHOT: u32 = 2;
const MENU_PAUSE: u32 = 3;
const MENU_CLIPS: u32 = 4;
const MENU_SHOTS: u32 = 5;
const MENU_SETTINGS: u32 = 6;
const MENU_QUIT: u32 = 7;
const MENU_UPDATE: u32 = 8;

/// Timer id of the poll that decides what to record.
const POLL_TIMER: usize = 1;
/// The poll while nothing is changing: window events report most changes at once, this catches
/// the rest (a game starting behind another window, a capture that ended).
const POLL_IDLE_MS: u32 = 2_000;
/// The poll while a new target waits to be confirmed or a failed capture to be retried.
const POLL_BUSY_MS: u32 = 500;

enum Saved {
    Clip(Outcome),
    Shot(Result<PathBuf, String>),
}

/// Hands a result to the tray thread. The message only wakes it: results travel in-process, so
/// a WM_SAVED from another program carries nothing.
fn post_saved(tx: &Sender<Saved>, hwnd: usize, saved: Saved) {
    if tx.send(saved).is_ok() {
        unsafe { PostMessageW(hwnd as _, tray::WM_SAVED, 0, 0) };
    }
}

fn open_folder(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    shell_open(&dir.display().to_string());
}

/// Opens a folder or web page the way Explorer would.
pub fn shell_open(target: &str) {
    let target = wide(target);
    // ShellExecute wants a single-threaded apartment; the tray thread is multithreaded.
    thread::spawn(move || unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
        ShellExecuteW(
            null_mut(),
            wide("open").as_ptr(),
            target.as_ptr(),
            null_mut(),
            null_mut(),
            SW_SHOWNORMAL,
        );
        if com {
            CoUninitialize();
        }
    });
}

pub fn open_settings() {
    if let Ok(exe) = env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--settings").spawn();
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn set_autostart(on: bool) {
    unsafe {
        if on {
            let Ok(exe) = env::current_exe() else { return };
            let value = wide(&format!("\"{}\"", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide("Clipper").as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            );
        } else {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide("Clipper").as_ptr(),
            );
        }
    }
}

fn params(c: &Config) -> Params {
    Params {
        clip_secs: c.clip_secs,
        fps: c.fps,
        quality: c.quality,
        bitrate_kbps: c.bitrate_kbps,
        codec: c.codec,
    }
}

/// The monitor to record: the one holding the focused window, or the configured one.
fn target_monitor(cfg: &Config, fallback: usize) -> usize {
    if !cfg.follow_focus {
        return fallback;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return fallback;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        // The desktop and taskbar span every monitor; the pointer tells which one is in use.
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            return MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY) as usize;
        }
        MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) as usize
    }
}

/// True while the focused window should not be followed: the Alt+Tab switcher, a window being
/// dragged (switching mid-drag would wake the other GPU and stall the desktop under the user's
/// hand), and Clipper's own settings window, which is nothing to record.
fn hold_focus() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        // Alt+Tab, Task View and the brief staging window between them hold the focus while the
        // user is still choosing; the window picked next decides.
        let mut class = [0u16; 64];
        let n = GetClassNameW(fg, class.as_mut_ptr(), class.len() as i32) as usize;
        if matches!(
            String::from_utf16_lossy(&class[..n]).as_str(),
            "XamlExplorerHostIslandWindow" | "MultitaskingViewFrame" | "ForegroundStaging"
        ) {
            return true;
        }
        let thread = GetWindowThreadProcessId(fg, null_mut());
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..std::mem::zeroed()
        };
        if GetGUIThreadInfo(thread, &mut gui) != 0 && gui.flags & GUI_INMOVESIZE != 0 {
            return true;
        }
        tray::window_exe(fg).is_some_and(|exe| env::current_exe().is_ok_and(|me| exe == me))
    }
}

fn fallback_monitor(cfg: &Config) -> usize {
    let list = capture::monitors();
    list.iter()
        .find(|m| m.device == cfg.monitor)
        .or_else(|| list.iter().find(|m| m.primary))
        .map_or_else(
            || unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) as usize },
            |m| m.handle,
        )
}

/// What the clips record. Handles are kept as addresses so the value is plain data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    /// No game is open and desktop recording is off: nothing is captured or encoded.
    Idle,
    Monitor(usize),
    Window(usize),
}

struct App {
    cfg: Config,
    tray: Tray,
    gpu: Arc<capture::Gpu>,
    rec: Arc<Recorder>,
    mixer: audio::Mixer,
    session: Option<capture::Session>,
    /// What is being recorded, and the game's name when it is a game.
    target: Target,
    game: String,
    /// What clips and screenshots are named after: the game, or "Desktop", made file-safe.
    named: String,
    /// The monitor of the last desktop recording; screenshots follow the focus on their own.
    monitor: usize,
    fallback: usize,
    candidate: (Target, u8),
    games: Games,
    /// Ticks to wait before retrying a capture that failed to start.
    retry: u8,
    paused: bool,
    keys_on: bool,
    overlay: Overlay,
    /// The monitor's resolution when the current session started.
    mode: Option<(u32, u32)>,
    /// A GPU that could not be opened; not retried until the user picks another in settings.
    failed_gpu: Option<String>,
    /// Since when the GPU in use is gone (driver reset or update, eGPU unplugged).
    gpu_lost: Option<Instant>,
    /// The PC is asleep: nothing records until it wakes.
    asleep: bool,
    /// Finished clips and screenshots, announced by WM_SAVED.
    saved_tx: Sender<Saved>,
    saved_rx: Receiver<Saved>,
    /// Screenshots still being written.
    pending_shots: usize,
    /// File names handed out this run, so saves in the same second get distinct ones.
    issued: HashSet<PathBuf>,
    /// The replay buffer's folder.
    segs: PathBuf,
    /// Quit was chosen and pending saves are done: the message loop ends.
    quit: bool,
    /// The poll's current interval.
    poll_ms: u32,
    updates: Updates,
    /// The page of the newer version the last notification announced.
    release_page: Option<String>,
}

impl App {
    /// Uses the most power-efficient GPU for every monitor (or the one chosen in settings).
    fn pick_gpu(&mut self) {
        // A reset or removed device stays dead: everything is rebuilt on a new one, even when
        // the card keeps its name.
        let lost = self.gpu.removed();
        if lost && self.gpu_lost.is_none() {
            log(&format!(
                "{} was reset or removed; reopening it",
                self.gpu.name
            ));
            self.gpu_lost = Some(Instant::now());
        }
        let wanted = match &self.cfg.gpu {
            g if g.is_empty() => capture::power_saving_adapter().unwrap_or_default(),
            g => g.clone(),
        };
        let wanted = if wanted.is_empty() && lost {
            self.gpu.name.clone()
        } else {
            wanted
        };
        // An unknown GPU, the one in use, or one that already failed: keep what works. Retrying
        // a failed card on every monitor switch would only churn devices and encoders.
        if !lost
            && (wanted.is_empty()
                || wanted == self.gpu.name
                || self.failed_gpu.as_ref() == Some(&wanted))
        {
            return;
        }
        match capture::Gpu::new(&wanted) {
            // Gpu::new falls back to the software renderer; never trade working hardware for it.
            // A card being reset is back within seconds, so the CPU takes over only after a while.
            Ok(g)
                if g.software
                    && !self.gpu.software
                    && self
                        .gpu_lost
                        .is_none_or(|at| at.elapsed() < Duration::from_secs(30)) =>
            {
                if !lost {
                    log(&format!(
                        "cannot use {wanted}; staying on {}",
                        self.gpu.name
                    ));
                    self.failed_gpu = Some(wanted);
                }
            }
            Ok(g) => {
                log(&format!("using {}", g.name));
                self.gpu = Arc::new(g);
                self.gpu_lost = None;
                self.rec.set_gpu(self.gpu.clone());
            }
            Err(e) => {
                log(&format!("cannot use {wanted}: {e}"));
                if !lost {
                    self.failed_gpu = Some(wanted);
                }
            }
        }
    }

    /// The frame rate actually recorded: CPU encoding is capped at 30 fps (see the recorder).
    fn effective_fps(&self) -> u32 {
        if encoder::choose(&self.gpu, self.cfg.codec).0 == encoder::Backend::MfSoftware {
            self.cfg.fps.min(30)
        } else {
            self.cfg.fps
        }
    }

    /// What to record now: a visible game first; else the desktop, when that is on; else
    /// nothing. Also returns the game's name.
    fn want(&mut self) -> (Target, String) {
        let current = match self.target {
            Target::Window(h) => Some(h),
            _ => None,
        };
        if let Some(g) = self.games.find(current) {
            return (Target::Window(g.hwnd), g.name);
        }
        if !self.cfg.record_desktop {
            return (Target::Idle, String::new());
        }
        // The process lookup in hold_focus only runs when the focus is on another monitor.
        let m = match target_monitor(&self.cfg, self.fallback) {
            m if Target::Monitor(m) != self.target && hold_focus() => match self.target {
                Target::Monitor(current) => current,
                _ => m,
            },
            m => m,
        };
        (Target::Monitor(m), String::new())
    }

    fn switch(&mut self, target: Target, game: String) {
        if target != self.target {
            match target {
                Target::Idle => log("no game open; waiting"),
                Target::Monitor(_) => log("recording the desktop"),
                Target::Window(_) => log(&format!("recording the game: {game}")),
            }
        }
        let pid = match target {
            Target::Window(h) => {
                let mut pid = 0;
                unsafe { GetWindowThreadProcessId(h as _, &mut pid) };
                pid
            }
            _ => 0,
        };
        self.mixer.set_game(pid);
        self.target = target;
        self.game = game;
        self.games.follow(match target {
            Target::Window(h) => Some(h),
            _ => None,
        });
        if let Target::Monitor(m) = target {
            self.monitor = m;
        }
        self.begin();
    }

    /// (Re)starts capture of the current target. With nothing to record, encoding stops too:
    /// the recorded history stays for a clip, and silence is not recorded over it.
    fn begin(&mut self) {
        drop(self.session.take());
        let (source, hmon) = match self.target {
            Target::Idle => {
                self.rec.stop();
                self.publish();
                return;
            }
            Target::Monitor(m) => (Source::Monitor(HMONITOR(m as _)), HMONITOR(m as _)),
            Target::Window(h) => (
                Source::Window(HWND(h as _)),
                HMONITOR(unsafe { MonitorFromWindow(h as _, MONITOR_DEFAULTTONEAREST) } as _),
            ),
        };
        // A game's window can change size; the video keeps its monitor's.
        let canvas = capture::monitor_pixels(hmon);
        if matches!(self.target, Target::Monitor(_)) {
            self.mode = canvas;
        }
        if self.gpu.removed() {
            self.rec.stop();
        }
        self.pick_gpu();
        if self.gpu.removed() {
            // Still resetting: try again in a couple of seconds.
            self.retry = 4;
            self.publish();
            return;
        }
        self.rec.run(canvas);
        let sink = self.rec.clone();
        let hdr_white = if self.cfg.hdr_tonemap {
            crate::hdr::sdr_white(hmon)
        } else {
            None
        };
        if let Some(white) = hdr_white {
            log(&format!(
                "HDR monitor: converting to SDR, white at {:.0} nits",
                white * 80.0
            ));
        }
        let started = capture::start(
            &self.gpu,
            source,
            self.cfg.cursor,
            Some(self.effective_fps()),
            hdr_white,
            move |tex, ts, size| sink.on_frame(tex, ts, size),
        );
        match started {
            Ok(s) => {
                self.session = Some(s);
                // Only update the clip name once the new capture actually opened, so a failed
                // capture never renames clips from what was recorded before.
                update_clip_name(&mut self.named, self.target, &self.game, true);
                self.retry = 0;
            }
            Err(e) => {
                self.gpu.check_removed(Some(e.code()));
                log(&format!("capture failed to start: {e}"));
                self.retry = 10;
            }
        }
        self.publish();
    }

    /// Registers the shortcuts with Windows; any combination another app already reserved
    /// goes to the keyboard hook instead. Ids follow the HK_* constants.
    fn register_keys(&mut self) {
        let keys = [self.cfg.clip_key, self.cfg.shot_key, self.cfg.pause_key];
        let hooked = register_hotkeys(
            keys,
            self.keys_on,
            |id| unsafe {
                UnregisterHotKey(self.tray.hwnd, id);
            },
            |id, key| unsafe {
                RegisterHotKey(self.tray.hwnd, id, key.mods | MOD_NOREPEAT, key.vk) != 0
            },
        );
        hotkeys::set(hooked, self.keys_on);
    }

    /// Updates the tray icon and the status line the settings window shows.
    fn publish(&mut self) {
        let capturing = !self.halted() && self.session.is_some();
        self.mixer.set_recording(capturing);
        // Recording only while video is actually stored: a capture whose encoder is starting,
        // failing over or waiting for a reset GPU is not.
        let recording = capturing && self.rec.recording();
        let device = match self.target {
            Target::Monitor(m) => capture::monitors()
                .into_iter()
                .find(|i| i.handle == m)
                .map(|i| i.device)
                .unwrap_or_default(),
            _ => String::new(),
        };
        let game = match self.target {
            // The status line is `key=value;` pairs.
            Target::Window(_) => self.game.replace([';', '='], " "),
            _ => String::new(),
        };
        let (state, tip) = if self.paused {
            ("paused", format!("Clipper · {}", t().paused))
        } else if recording {
            (
                "recording",
                format!("Clipper · {} · {} s", t().recording, self.cfg.clip_secs),
            )
        } else if !self.halted() && self.target != Target::Idle {
            ("starting", format!("Clipper · {}", t().status_starting))
        } else {
            ("waiting", format!("Clipper · {}", t().status_waiting))
        };
        self.tray.set_state(recording, &tip);
        self.tray.set_status(&format!(
            "state={state};monitor={device};game={game};gpu={}",
            self.gpu.name,
        ));
    }

    fn apply(&mut self, new: Config) {
        let old = std::mem::replace(&mut self.cfg, new);
        if old.gpu != self.cfg.gpu {
            self.failed_gpu = None;
        }

        set_autostart(self.cfg.autostart);
        self.mixer.apply(&self.cfg);
        let params_changed = params(&old) != params(&self.cfg);
        self.rec.set_params(params(&self.cfg));
        let keys_changed = (old.clip_key, old.shot_key, old.pause_key)
            != (self.cfg.clip_key, self.cfg.shot_key, self.cfg.pause_key);
        if keys_changed {
            self.register_keys();
        }
        self.fallback = fallback_monitor(&self.cfg);
        self.games
            .set_lists(&self.cfg.extra_games, &self.cfg.ignored_games);
        let (target, game) = self.want();
        // New parameters start a new encoder, which needs a fresh session to get its first frame.
        if !self.halted()
            && (params_changed
                || old.cursor != self.cfg.cursor
                || old.hdr_tonemap != self.cfg.hdr_tonemap
                || old.gpu != self.cfg.gpu
                || target != self.target
                || (self.session.is_none() && target != Target::Idle))
        {
            self.switch(target, game);
        }
        self.publish();
    }

    /// Paused by the user, or the PC is asleep.
    fn halted(&self) -> bool {
        self.paused || self.asleep
    }

    /// A new file name in `dir`, after the game (or "Desktop") and in its own folder when the
    /// settings say so.
    fn save_path(&mut self, dir: &Path, kind: &str, ext: &str) -> PathBuf {
        let dir = if self.cfg.folder_per_game {
            dir.join(&self.named)
        } else {
            dir.to_path_buf()
        };
        let prefix = if self.cfg.name_by_game {
            self.named.as_str()
        } else {
            kind
        };
        unique_path(&dir, prefix, &stamp(), ext, &mut self.issued)
    }

    fn save_clip(&mut self, at: i64) {
        let path = self.save_path(&self.cfg.clips_dir.clone(), "Clip", "mp4");
        self.rec.save(at, path);
    }

    fn hotkey(&mut self, id: i32, at: i64) {
        match id {
            HK_CLIP => self.save_clip(at),
            HK_SHOT => self.screenshot(),
            HK_PAUSE => self.toggle_pause(),
            _ => {}
        }
    }

    fn screenshot(&mut self) {
        let (gpu, monitor, hwnd, tx, tonemap) = (
            self.gpu.clone(),
            target_monitor(&self.cfg, self.fallback),
            self.tray.hwnd as usize,
            self.saved_tx.clone(),
            self.cfg.hdr_tonemap,
        );
        let path = self.save_path(&self.cfg.shots_dir.clone(), "Screenshot", "png");
        self.pending_shots += 1;
        thread::spawn(move || {
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            let _ = fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
            let result = capture::screenshot(&gpu, HMONITOR(monitor as _), tonemap, &path)
                .map(|()| path)
                .map_err(|e| e.to_string());
            if com {
                unsafe { CoUninitialize() };
            }
            post_saved(&tx, hwnd, Saved::Shot(result));
        });
    }

    /// Stops recording before the PC sleeps and starts again when it wakes. Windows ends every
    /// capture session over sleep, and the hours in between are no part of any clip.
    fn power(&mut self, event: u32) {
        match event {
            PBT_APMSUSPEND if !self.asleep => {
                self.asleep = true;
                drop(self.session.take());
                self.rec.stop();
                log("going to sleep; recording stopped");
            }
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND if self.asleep => {
                self.asleep = false;
                log("woke up");
                if !self.paused {
                    self.fallback = fallback_monitor(&self.cfg);
                    let (target, game) = self.want();
                    self.switch(target, game);
                }
            }
            _ => return,
        }
        self.publish();
    }

    /// Ends recording for Quit: clips already asked for are still written and screenshots
    /// finish (without showing new notifications), then the replay buffer is deleted and the
    /// message loop ends.
    fn quit(&mut self) {
        log("quitting");
        drop(self.session.take());
        self.mixer.set_recording(false);
        // Pending clip saves always finish; the timeout only bounds stuck GPU encoder threads.
        self.rec.close(Duration::from_secs(30));
        while self.pending_shots > 0 {
            match self.saved_rx.recv() {
                Ok(Saved::Shot(_)) => self.pending_shots -= 1,
                Ok(Saved::Clip(_)) => {}
                Err(_) => break,
            }
        }
        let _ = fs::remove_dir_all(&self.segs);
        self.quit = true;
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        if self.paused {
            drop(self.session.take());
            self.rec.stop();
            log("recording paused");
        } else {
            let (target, game) = self.want();
            self.switch(target, game);
            log("recording resumed");
        }
        self.publish();
    }

    fn saved(&mut self, saved: Saved) {
        let (ok_title, fail_title, result) = match saved {
            Saved::Clip(r) => (
                t().clip_saved,
                t().clip_failed,
                r.map(|(p, bytes, length)| (p, Some((bytes, length)))),
            ),
            Saved::Shot(r) => {
                self.pending_shots = self.pending_shots.saturating_sub(1);
                (t().shot_saved, t().shot_failed, r.map(|p| (p, None)))
            }
        };
        // Shown on the monitor in use, where the player is looking.
        let monitor = target_monitor(&self.cfg, self.fallback);
        match result {
            Ok((path, bytes)) => {
                if self.cfg.notify {
                    let folder = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned());
                    // The clip's real length: shorter than the setting right after a start.
                    let detail = match bytes {
                        Some((b, length)) => format!(
                            "{} s · {:.0} MB",
                            (length + TICKS / 2) / TICKS,
                            b as f64 / 1e6
                        ),
                        None => folder.unwrap_or_default(),
                    };
                    self.overlay.show(monitor, ok_title, &detail);
                    unsafe { SetTimer(self.tray.hwnd, OVERLAY_TIMER, 30, None) };
                }
            }
            Err(e) => {
                // Failures always show, even with notifications off. An empty history while
                // games-only recording waits means no game was open.
                let e = if e == crate::recorder::NOTHING_RECORDED
                    && self.target == Target::Idle
                    && !self.cfg.record_desktop
                {
                    t().no_game.to_string()
                } else {
                    e
                };
                self.overlay.show(monitor, fail_title, &e);
                unsafe { SetTimer(self.tray.hwnd, OVERLAY_TIMER, 30, None) };
            }
        }
    }

    fn menu(&mut self, anchor: isize) {
        let tx = t();
        let label = |s: &str, k: Hotkey| {
            if k.is_set() {
                format!("{s}\t{}", k.label())
            } else {
                s.to_string()
            }
        };
        let items = vec![
            (MENU_CLIP, label(tx.save_clip, self.cfg.clip_key), true),
            (MENU_SHOT, label(tx.screenshot, self.cfg.shot_key), true),
            (
                MENU_PAUSE,
                label(
                    if self.paused { tx.resume } else { tx.pause },
                    self.cfg.pause_key,
                ),
                true,
            ),
            (0, String::new(), true),
            (MENU_CLIPS, tx.open_clips.to_string(), true),
            (MENU_SHOTS, tx.open_shots.to_string(), true),
            (0, String::new(), true),
            (MENU_SETTINGS, tx.settings.to_string(), true),
            (MENU_UPDATE, tx.check_updates.to_string(), true),
            (MENU_QUIT, tx.quit.to_string(), true),
        ];
        match tray::popup_menu(self.tray.hwnd, anchor, &items, |ev| self.power(ev)) {
            MENU_CLIP => self.save_clip(now_ticks()),
            MENU_SHOT => self.screenshot(),
            MENU_PAUSE => self.toggle_pause(),
            MENU_CLIPS => open_folder(&self.cfg.clips_dir),
            MENU_SHOTS => open_folder(&self.cfg.shots_dir),
            MENU_SETTINGS => open_settings(),
            MENU_UPDATE => self.updates.start(true, self.tray.hwnd),
            MENU_QUIT => self.quit(),
            _ => {}
        }
    }

    /// Shows the result of an update check, when there is one worth showing.
    fn update_checked(&mut self) {
        let Some(found) = self.updates.finished() else {
            return;
        };
        let tx = t();
        let (title, text) = match &found {
            Found::Newer { version, .. } => (
                tx.update_available.replace("{version}", version),
                tx.update_click.to_string(),
            ),
            Found::Current => (
                tx.up_to_date.to_string(),
                tx.up_to_date_detail.replace("{version}", update::VERSION),
            ),
            Found::Failed(_) => (
                tx.update_failed.to_string(),
                tx.update_failed_detail.to_string(),
            ),
        };
        self.release_page = match found {
            Found::Newer { url, .. } => Some(url),
            _ => None,
        };
        self.tray.balloon(&title, &text);
    }

    /// Sets the poll's interval: quick while a change is pending, slow otherwise. `restart`
    /// starts a full interval now even when it is unchanged.
    fn schedule(&mut self, restart: bool) {
        let busy = self.candidate.0 != self.target || (self.session.is_none() && self.retry > 0);
        let ms = if busy { POLL_BUSY_MS } else { POLL_IDLE_MS };
        if restart || ms != self.poll_ms {
            self.poll_ms = ms;
            unsafe { SetTimer(self.tray.hwnd, POLL_TIMER, ms, None) };
        }
    }

    /// Decides what to record. `poll` is true on the timer, false on a window event.
    fn tick(&mut self, poll: bool) {
        if self.halted() {
            return;
        }
        // A new target must hold for two polls (~1 s): a quick Alt+Tab or a glance at another
        // monitor does not restart capture. Window events only start the count, and the poll
        // restarts with them, so a burst of events cannot confirm a target at once.
        let (want, game) = self.want();
        if want != self.candidate.0 {
            self.candidate = (want, 1);
            self.schedule(true);
        } else if poll {
            self.candidate.1 = self.candidate.1.saturating_add(1);
        }
        let settled = want != self.target && self.candidate.1 >= 2;
        // Windows ends a session when its window closes or its monitor changes (resolution,
        // unplugging, sleep). A game switching the display mode is compared against the mode
        // the session started in. A reset GPU ends everything on it.
        let dead = match self.target {
            Target::Idle => false,
            _ if self.gpu.removed() => true,
            Target::Monitor(m) => {
                self.session.as_ref().is_none_or(|s| s.is_stale())
                    || capture::monitor_pixels(HMONITOR(m as _)) != self.mode
            }
            Target::Window(h) => {
                self.session.as_ref().is_none_or(|s| s.is_stale())
                    || unsafe { IsWindow(h as _) } == 0
            }
        };
        // A capture that failed to start is retried every few seconds, not on every tick.
        if self.session.is_none() && self.retry > 0 && !settled {
            if poll {
                self.retry -= 1;
            }
            return;
        }
        if settled || dead {
            if dead && matches!(self.target, Target::Monitor(_)) {
                self.fallback = fallback_monitor(&self.cfg);
            }
            let (target, game) = if settled { (want, game) } else { self.want() };
            self.switch(target, game);
        }
    }
}

/// Explains a problem that stops Clipper from starting, then exits.
fn fatal(message: &str) -> ! {
    log(message);
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
            null_mut(),
            wide(message).as_ptr(),
            wide("Clipper").as_ptr(),
            windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
        )
    };
    std::process::exit(1)
}

/// Holds the single-instance lock. Returns false when another Clipper already runs.
fn single_instance() -> bool {
    {
        unsafe {
            let h = CreateMutexW(null_mut(), 1, wide("Local\\ClipperTray").as_ptr());
            if !h.is_null() && GetLastError() != ERROR_ALREADY_EXISTS {
                return true; // keep the handle for the life of the process
            }
            windows_sys::Win32::Foundation::CloseHandle(h);
        }
    }
    false
}

pub fn run() {
    if !single_instance() {
        // Launching Clipper again (Start menu, shortcut) opens its settings instead.
        open_settings();
        return;
    }
    let cfg = Config::load();
    if fs::metadata(crate::config::dir().join("config.ini")).is_err() {
        let _ = cfg.save();
    }
    let segs = env::temp_dir().join("Clipper");
    let _ = fs::remove_dir_all(&segs);
    // Not fatal: every new encoder tries again, and until it can write, clips report it.
    if let Err(e) = fs::create_dir_all(&segs) {
        log(&format!("cannot create {}: {e}", segs.display()));
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
            fatal(t().no_media);
        }
    }
    let gpu = match capture::Gpu::new(&cfg.gpu) {
        Ok(g) => Arc::new(g),
        Err(e) => fatal(&format!("{} ({e})", t().no_capture)),
    };
    log(&format!("using {}", gpu.name));
    let tray = Tray::new();
    let hwnd = tray.hwnd as usize;

    let mixer = audio::Mixer::default();
    mixer.apply(&cfg);
    audio::spawn(mixer.clone());
    let (saved_tx, saved_rx) = mpsc::channel();
    let tx = saved_tx.clone();
    let rec = Recorder::new(
        Arc::new(Hardware::new(gpu.clone())),
        segs.clone(),
        params(&cfg),
        Arc::new(now_ticks),
        move |outcome| post_saved(&tx, hwnd, Saved::Clip(outcome)),
    );
    {
        let (rec, mixer) = (rec.clone(), mixer.clone());
        thread::spawn(move || {
            let mut recording = false;
            loop {
                thread::sleep(Duration::from_millis(20));
                if rec.pump_audio(now_ticks(), &mixer) {
                    unsafe { PostMessageW(hwnd as _, tray::WM_RESTART, 0, 0) };
                }
                if rec.recording() != recording {
                    recording = !recording;
                    unsafe { PostMessageW(hwnd as _, tray::WM_STATE, 0, 0) };
                }
            }
        });
    }

    let fallback = fallback_monitor(&cfg);
    let monitor = target_monitor(&cfg, fallback);
    let games = Games::new(&cfg.extra_games, &cfg.ignored_games, tray.hwnd);
    let mut app = App {
        cfg,
        tray,
        gpu,
        rec,
        mixer,
        session: None,
        target: Target::Idle,
        game: String::new(),
        named: "Desktop".to_string(),
        monitor,
        fallback,
        candidate: (Target::Idle, 0),
        games,
        retry: 0,
        paused: false,
        keys_on: true,
        overlay: Overlay::new(),
        mode: None,
        failed_gpu: None,
        gpu_lost: None,
        asleep: false,
        saved_tx,
        saved_rx,
        pending_shots: 0,
        issued: HashSet::new(),
        segs,
        quit: false,
        poll_ms: 0,
        updates: Updates::new(),
        release_page: None,
    };
    set_autostart(app.cfg.autostart);
    hotkeys::start(app.tray.hwnd as usize);
    app.register_keys();
    let (target, game) = app.want();
    if target == Target::Idle {
        // switch() only logs changes, and the app starts out idle.
        log("no game open; waiting");
    }
    app.switch(target, game);
    log(&format!(
        "Clipper running; clip {}, screenshot {}",
        app.cfg.clip_key.label(),
        app.cfg.shot_key.label()
    ));

    app.schedule(true);
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        match msg.message {
            WM_TIMER if msg.wParam == KEYS_TIMEOUT => {
                // The settings window never re-enabled the shortcuts (it crashed or was killed).
                unsafe { KillTimer(app.tray.hwnd, KEYS_TIMEOUT) };
                app.keys_on = true;
                app.register_keys();
            }
            WM_TIMER if msg.wParam == OVERLAY_TIMER => {
                if !app.overlay.tick() {
                    unsafe { KillTimer(app.tray.hwnd, OVERLAY_TIMER) };
                }
            }
            WM_TIMER if msg.wParam == POLL_TIMER => {
                app.tick(true);
                app.schedule(false);
                app.updates.daily(app.cfg.update_check, app.tray.hwnd);
            }
            tray::WM_RECHECK => {
                games::rechecking();
                app.tick(false);
                app.schedule(false);
            }
            tray::WM_UPDATE => app.update_checked(),
            WM_HOTKEY => app.hotkey(msg.wParam as i32, now_ticks()),
            tray::WM_HOTKEY_AT => app.hotkey(msg.wParam as i32, msg.lParam as i64),
            tray::WM_TRAY => match msg.wParam {
                NIN_SELECT | NIN_KEYSELECT => open_settings(),
                x if x == WM_CONTEXTMENU as usize => app.menu(msg.lParam),
                x if x == NIN_BALLOONUSERCLICK as usize => {
                    if let Some(page) = app.release_page.take() {
                        update::open(&page);
                    }
                }
                _ => {}
            },
            tray::WM_SAVED => {
                while let Ok(saved) = app.saved_rx.try_recv() {
                    app.saved(saved);
                }
            }
            tray::WM_POWER => app.power(msg.wParam as u32),
            tray::WM_RESTART => {
                if !app.halted() && app.target != Target::Idle {
                    app.begin();
                }
            }
            tray::WM_RELOAD => app.apply(Config::load()),
            tray::WM_STATE => app.publish(),
            tray::WM_KEYS_OFF | tray::WM_KEYS_ON => {
                app.keys_on = msg.message == tray::WM_KEYS_ON;
                app.register_keys();
                unsafe {
                    if app.keys_on {
                        KillTimer(app.tray.hwnd, KEYS_TIMEOUT);
                    } else {
                        SetTimer(app.tray.hwnd, KEYS_TIMEOUT, 15_000, None);
                    }
                }
            }
            tray::WM_RECREATE => {
                app.tray.add();
                app.publish();
            }
            _ => unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }
        if app.quit {
            // Dropping the app removes the tray icon.
            break;
        }
    }
}

/// Updates the name used for saved clips and screenshots only once a new capture has started;
/// while idle or when a capture fails to open, saves keep the previous recording's name.
fn update_clip_name(named: &mut String, target: Target, game: &str, started: bool) {
    if !started {
        return;
    }
    match target {
        Target::Window(_) => *named = crate::file_safe(game),
        Target::Monitor(_) => *named = "Desktop".to_string(),
        Target::Idle => {}
    }
}

/// Unregisters every hotkey id before registering any so swapping two shortcuts does not make
/// the first collide with the second's old registration.
fn register_hotkeys(
    keys: [Hotkey; 3],
    keys_on: bool,
    mut unregister: impl FnMut(i32),
    mut register: impl FnMut(i32, Hotkey) -> bool,
) -> [Hotkey; 3] {
    for i in 0..keys.len() {
        unregister(i as i32 + 1);
    }
    let mut hooked = [Hotkey::NONE; 3];
    for (i, key) in keys.into_iter().enumerate() {
        let id = i as i32 + 1;
        // A shortcut set twice in config.ini stays with the first action; the hook must not
        // take it for the second.
        if keys[..i].contains(&key) {
            continue;
        }
        let registered = keys_on && key.is_set() && register(id, key);
        if keys_on && key.is_set() && !registered {
            log(&format!(
                "{} is reserved by another app; using the keyboard hook",
                key.label()
            ));
            hooked[i] = key;
        }
    }
    hooked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[test]
    fn swapping_shortcuts_does_not_fall_back_to_hook() {
        let k1 = Hotkey {
            mods: 1,
            vk: b'G' as u32,
        };
        let k2 = Hotkey { mods: 1, vk: 0x70 };
        let k3 = Hotkey { mods: 1, vk: 0x78 };
        let os_table: RefCell<HashMap<i32, Hotkey>> = RefCell::new(HashMap::new());
        let apply = |keys: [Hotkey; 3]| {
            register_hotkeys(
                keys,
                true,
                |id| {
                    os_table.borrow_mut().remove(&id);
                },
                |id, key| {
                    let mut table = os_table.borrow_mut();
                    if table.values().any(|&existing| existing == key) {
                        false
                    } else {
                        table.insert(id, key);
                        true
                    }
                },
            )
        };

        // Initial registration succeeds for all three.
        assert_eq!(apply([k1, k2, k3]), [Hotkey::NONE; 3]);

        // Swapping k1 and k2 must unregister both before re-registering so k2 does not collide
        // with its previous registration under id 2.
        assert_eq!(apply([k2, k1, k3]), [Hotkey::NONE; 3]);
        let table = os_table.borrow();
        assert_eq!(table.get(&1), Some(&k2));
        assert_eq!(table.get(&2), Some(&k1));
        assert_eq!(table.get(&3), Some(&k3));
    }

    #[test]
    fn clip_name_updates_only_when_capture_starts() {
        let mut named = "Desktop".to_string();
        // Capture of GameA fails to open: name stays "Desktop".
        update_clip_name(&mut named, Target::Window(1), "GameA", false);
        assert_eq!(named, "Desktop");
        // Capture of GameA succeeds: name updates.
        update_clip_name(&mut named, Target::Window(1), "GameA", true);
        assert_eq!(named, "GameA");
        // Idle keeps the last recorded name.
        update_clip_name(&mut named, Target::Idle, "", true);
        assert_eq!(named, "GameA");
        // Failed switch to GameB keeps GameA.
        update_clip_name(&mut named, Target::Window(2), "GameB", false);
        assert_eq!(named, "GameA");
        // Successful switch to Desktop updates to "Desktop".
        update_clip_name(&mut named, Target::Monitor(1), "", true);
        assert_eq!(named, "Desktop");
    }
}
