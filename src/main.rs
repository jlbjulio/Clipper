#![windows_subsystem = "windows"]

mod amf;
mod app;
mod audio;
mod capture;
mod config;
mod convert;
mod encoder;
mod games;
mod hdr;
mod hotkeys;
mod mp4;
mod nvenc;
mod overlay;
mod recorder;
mod ring;
mod settings;
mod text;
mod tray;
mod update;

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

static LOG: OnceLock<PathBuf> = OnceLock::new();
/// The argument Windows passes when it restarts Clipper after a crash, followed by how many
/// restarts in a row this is.
const RESTARTED: &str = "--restarted";
const MAX_RESTARTS: u32 = 3;

/// How many crash restarts in a row led to this run: 0 for a normal start.
fn restarts(args: &[String]) -> u32 {
    args.iter().position(|a| a == RESTARTED).map_or(0, |i| {
        args.get(i + 1).and_then(|n| n.parse().ok()).unwrap_or(1)
    })
}

/// Appends a line to the log. A message repeated within a second is skipped, so an error that
/// recurs every frame costs one file write a second, not sixty.
pub fn log(msg: &str) {
    static LAST: std::sync::Mutex<Option<(String, std::time::Instant)>> =
        std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if let Some((text, at)) = &*last
            && text == msg
            && at.elapsed() < std::time::Duration::from_secs(1)
        {
            return;
        }
        *last = Some((msg.to_string(), std::time::Instant::now()));
    }
    let Some(path) = LOG.get() else {
        if cfg!(test) {
            eprintln!("{msg}");
        }
        return;
    };
    // Weeks without a restart, or errors that alternate and so dodge the repeat filter, must
    // not fill the disk: past 1 MB the log starts over, keeping the previous one.
    if fs::metadata(path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = fs::rename(path, path.with_file_name("clipper.old.log"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} {msg}", stamp());
    }
}

/// Local time as `2026-10-16 22-05-08`, safe for file names.
pub fn stamp() -> String {
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// `path` with `.part` added: where a file is written before it gets its real name.
pub fn part_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".part");
    p.into()
}

/// Where a new `<prefix> <stamp>.<ext>` file goes in `dir`: ` (2)`, ` (3)`... is added while
/// that name is on disk, still being written (`.part`), or already handed out this run, so two
/// saves in the same second never overwrite each other.
pub fn unique_path(
    dir: &Path,
    prefix: &str,
    stamp: &str,
    ext: &str,
    issued: &mut HashSet<PathBuf>,
) -> PathBuf {
    let path = (1..)
        .map(|n| match n {
            1 => dir.join(format!("{prefix} {stamp}.{ext}")),
            n => dir.join(format!("{prefix} {stamp} ({n}).{ext}")),
        })
        .find(|p| !p.exists() && !part_path(p).exists() && !issued.contains(p))
        .unwrap();
    issued.insert(path.clone());
    path
}

/// `name` (a game's window title) made safe to start a file or folder name with: no characters
/// Windows forbids, no trailing dots or spaces, no reserved device name (CON, COM1...), and
/// short enough to leave room for the date and a deep folder.
pub fn file_safe(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let short: String = clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(60)
        .collect();
    let safe = short.trim_end_matches(['.', ' ']);
    let stem = safe
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|p| {
            stem.strip_prefix(p).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
    match safe {
        "" => "Game".to_string(),
        // In front: Windows ignores what follows a device name's dot.
        _ if device => format!("_{safe}"),
        _ => safe.to_string(),
    }
}

/// Writes `path` through its `.part` sibling, which gets the real name only once `write`
/// succeeded: a full disk or a crash never leaves a broken file under that name.
pub fn write_through_part<E: From<std::io::Error>>(
    path: &Path,
    write: impl FnOnce(&Path) -> Result<(), E>,
) -> Result<(), E> {
    let part = part_path(path);
    let result = write(&part).and_then(|()| Ok(fs::rename(&part, path)?));
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// QPC time in 100 ns units: the clock Windows.Graphics.Capture stamps frames with.
pub fn now_ticks() -> i64 {
    let (mut count, mut freq) = (0i64, 0i64);
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut freq);
    }
    (count as i128 * 10_000_000 / freq as i128) as i64
}

fn main() {
    let dir = config::dir();
    let _ = fs::create_dir_all(&dir);
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--settings") {
        settings::run();
        return;
    }
    let log_path = dir.join("clipper.log");
    let restarts = restarts(&args);
    // Keep one previous run's log for bug reports; never let it grow without bound. After a
    // crash restart the log carries on, so the crash stays in it.
    if restarts == 0 {
        let _ = fs::rename(&log_path, dir.join("clipper.old.log"));
    }
    let _ = LOG.set(log_path);
    // Release builds abort on panic; leave the reason in the log for bug reports.
    std::panic::set_hook(Box::new(|info| log(&format!("crash: {info}"))));
    if restarts > 0 {
        log(&format!(
            "Clipper stopped unexpectedly and Windows restarted it ({restarts} in a row)"
        ));
    }
    // If Clipper ever crashes or hangs (a GPU driver fault included) after running a minute,
    // Windows starts it again instead of leaving the user without replays, up to three times in
    // a row so a fault that keeps coming back does not loop forever. Not after updates or
    // reboots: start with Windows already covers those.
    if restarts < MAX_RESTARTS {
        let restart: Vec<u16> = format!("{RESTARTED} {}", restarts + 1)
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            use windows_sys::Win32::System::Recovery::{
                RESTART_NO_PATCH, RESTART_NO_REBOOT, RegisterApplicationRestart,
            };
            RegisterApplicationRestart(restart.as_ptr(), RESTART_NO_PATCH | RESTART_NO_REBOOT);
        }
    }
    if restarts > 0 {
        // Ten healthy minutes end the run of crashes: the next one counts as the first again.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(600));
            let restart: Vec<u16> = format!("{RESTARTED} 1")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            unsafe {
                use windows_sys::Win32::System::Recovery::{
                    RESTART_NO_PATCH, RESTART_NO_REBOOT, RegisterApplicationRestart,
                };
                RegisterApplicationRestart(restart.as_ptr(), RESTART_NO_PATCH | RESTART_NO_REBOOT);
            }
        });
    }
    capture::yield_gpu();
    app::run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_restarts_are_counted_from_the_arguments() {
        let args = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(restarts(&args(&[])), 0);
        assert_eq!(restarts(&args(&["--restarted"])), 1);
        assert_eq!(restarts(&args(&["--restarted", "2"])), 2);
        assert_eq!(restarts(&args(&["--restarted", "junk"])), 1);
    }

    #[test]
    fn game_names_become_safe_file_names() {
        assert_eq!(file_safe("Counter-Strike 2"), "Counter-Strike 2");
        assert_eq!(file_safe(r#"Half-Life: "Alyx" <VR>"#), "Half-Life Alyx VR");
        assert_eq!(file_safe("a/b\\c|d?e*f\tg\n"), "a b c d e f g");
        assert_eq!(file_safe("  Spaces...  . "), "Spaces");
        assert_eq!(file_safe("???"), "Game");
        assert_eq!(file_safe(""), "Game");
        // Device names Windows reserves, with or without an extension or trailing dot.
        assert_eq!(file_safe("con"), "_con");
        assert_eq!(file_safe("NUL.txt"), "_NUL.txt");
        assert_eq!(file_safe("COM1."), "_COM1");
        assert_eq!(file_safe("lpt²"), "_lpt²");
        assert_eq!(file_safe("Console"), "Console");
        assert_eq!(file_safe("COM10"), "COM10");
        // Long titles are cut on a character boundary.
        let long = file_safe(&"é".repeat(200));
        assert_eq!(long.chars().count(), 60);
        assert!(file_safe(&format!("{}.", "x".repeat(59))).len() <= 60);
    }

    #[test]
    fn saves_in_the_same_second_get_their_own_names() {
        let dir = std::env::temp_dir().join(format!("clipper-test-names-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut issued = HashSet::new();
        let name = |issued: &mut HashSet<PathBuf>| {
            let p = unique_path(&dir, "Clip", "2026-10-16 22-05-08", "mp4", issued);
            p.file_name().unwrap().to_string_lossy().into_owned()
        };
        // A clip from an earlier run is on disk; one still being written has only its .part.
        fs::write(dir.join("Clip 2026-10-16 22-05-08.mp4"), b"old").unwrap();
        fs::write(dir.join("Clip 2026-10-16 22-05-08 (2).mp4.part"), b"").unwrap();
        assert_eq!(name(&mut issued), "Clip 2026-10-16 22-05-08 (3).mp4");
        // Handed out but not written yet: the next save in that second must not reuse it.
        assert_eq!(name(&mut issued), "Clip 2026-10-16 22-05-08 (4).mp4");
        fs::remove_dir_all(dir).ok();
    }
}
