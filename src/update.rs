//! The check for a newer Clipper on GitHub Releases: on demand, plus once a day when the user
//! turned it on. It reads the latest release's version number and page, nothing else; nothing is
//! downloaded or run, and the page opens in the browser only when the user clicks the notice.

use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{GetLastError, HWND};
use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts,
};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::tray::{self, wide};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Only pages under this prefix are ever opened.
const RELEASES: &str = "https://github.com/jlbjulio/Clipper/releases/";
const HOST: &str = "api.github.com";
const LATEST: &str = "/repos/jlbjulio/Clipper/releases/latest";
const DAY: u64 = 24 * 3600;
/// After a failed daily check (no network yet after boot, say), the next try.
const RETRY: u64 = 3600;

#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Newer { version: String, url: String },
    Current,
    Failed(String),
}

/// Asks GitHub for the latest release. Blocks for a few seconds at most.
pub fn check() -> Found {
    match fetch() {
        Ok(body) => match release(&body) {
            Some((tag, url)) if newer(VERSION, &tag) => Found::Newer {
                version: tag.trim_start_matches(['v', 'V']).to_string(),
                url,
            },
            Some(_) => Found::Current,
            None => Found::Failed("no release in GitHub's answer".into()),
        },
        Err(e) => Found::Failed(e),
    }
}

/// A WinHTTP handle, closed when dropped.
struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn fetch() -> Result<String, String> {
    let failed = |step: &str| format!("{step} failed: error {}", unsafe { GetLastError() });
    unsafe {
        let agent = wide(&format!("Clipper/{VERSION}"));
        let session = Handle(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ));
        if session.0.is_null() {
            return Err(failed("WinHttpOpen"));
        }
        // Seconds rather than WinHTTP's minute-long defaults: only a notice waits on this.
        WinHttpSetTimeouts(session.0, 5_000, 5_000, 5_000, 10_000);
        let connection = Handle(WinHttpConnect(session.0, wide(HOST).as_ptr(), 443, 0));
        if connection.0.is_null() {
            return Err(failed("connecting"));
        }
        let request = Handle(WinHttpOpenRequest(
            connection.0,
            wide("GET").as_ptr(),
            wide(LATEST).as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err(failed("opening the request"));
        }
        let headers = wide("Accept: application/vnd.github+json");
        // A header length of -1 means "up to the terminating zero".
        if WinHttpSendRequest(request.0, headers.as_ptr(), u32::MAX, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
        {
            return Err(failed("the request"));
        }
        let (mut status, mut size) = (0u32, size_of::<u32>() as u32);
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status as *mut u32).cast(),
            &mut size,
            null_mut(),
        );
        if status != 200 {
            return Err(format!("GitHub answered {status}"));
        }
        let (mut body, mut chunk) = (Vec::new(), [0u8; 8192]);
        loop {
            let mut read = 0;
            if WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            ) == 0
            {
                return Err(failed("reading the answer"));
            }
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
            // A release is a few kB of JSON; far more is not one.
            if body.len() > 1 << 20 {
                return Err("the answer is too large".into());
            }
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}

/// The string values of `key` in `json`, in order. Values with escapes are skipped: a version
/// number or a release page never has one.
fn strings<'a>(json: &'a str, key: &str) -> impl Iterator<Item = &'a str> {
    let quoted = format!("\"{key}\"");
    json.match_indices(&quoted)
        .map(|(i, m)| i + m.len())
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(move |end| {
            let rest = json[end..].trim_start().strip_prefix(':')?;
            let rest = rest.trim_start().strip_prefix('"')?;
            let value = &rest[..rest.find('"')?];
            (!value.contains('\\')).then_some(value)
        })
}

/// The release's tag and page from GitHub's answer. The page must be one of Clipper's releases,
/// or the releases list is used instead: nothing from the network decides what gets opened.
fn release(json: &str) -> Option<(String, String)> {
    let tag = strings(json, "tag_name").next()?;
    let url = strings(json, "html_url")
        .find(|u| {
            u.starts_with(RELEASES)
                && u.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/:.-_".contains(c))
        })
        .map_or_else(|| format!("{RELEASES}latest"), str::to_string);
    Some((tag.to_string(), url))
}

/// `1.2.3`, `v1.2` or `1.2.3-beta`: the numbers, and whether it is a pre-release.
fn version(text: &str) -> Option<([u64; 3], bool)> {
    let text = text.trim().trim_start_matches(['v', 'V']);
    let text = text.split('+').next()?;
    let (numbers, pre) = text
        .split_once('-')
        .map_or((text, false), |(n, _)| (n, true));
    let mut parts = numbers.split('.').map(|p| p.parse::<u64>().ok());
    let v = [
        parts.next()??,
        parts.next().unwrap_or(Some(0))?,
        parts.next().unwrap_or(Some(0))?,
    ];
    parts.next().is_none().then_some((v, pre))
}

/// True when `latest` is a later version than `current`. Unreadable versions never are.
pub fn newer(current: &str, latest: &str) -> bool {
    match (version(current), version(latest)) {
        (Some((c, c_pre)), Some((l, l_pre))) => l > c || (l == c && c_pre && !l_pre),
        _ => false,
    }
}

/// Opens a release page in the browser. Anything else is refused.
pub fn open(url: &str) {
    if url.starts_with(RELEASES) {
        crate::app::shell_open(url);
    }
}

/// What a finished check shows the user. The user asked: every result, so they know it ran.
/// The daily check: only a version it has not announced before.
fn notice(found: &Found, asked: bool, announced: &str) -> Option<Found> {
    match found {
        Found::Newer { version, .. } if !asked && version == announced => None,
        Found::Newer { .. } => Some(found.clone()),
        _ => asked.then(|| found.clone()),
    }
}

/// The daily check's record: when it last got an answer, and the version it announced.
fn stamp_path() -> PathBuf {
    crate::config::dir().join("update.txt")
}

fn parse_stamp(text: &str) -> (u64, String) {
    let mut parts = text.split_whitespace();
    let last = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    (last, parts.next().unwrap_or_default().to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The tray's side: one check at a time, on its own thread, its result posted back as
/// `WM_UPDATE`.
pub struct Updates {
    tx: Sender<Found>,
    rx: Receiver<Found>,
    busy: bool,
    /// The user asked for the check under way.
    asked: bool,
    /// Unix time the daily check is due.
    due: u64,
    announced: String,
}

impl Updates {
    pub fn new() -> Updates {
        let (last, announced) = parse_stamp(&fs::read_to_string(stamp_path()).unwrap_or_default());
        let (tx, rx) = mpsc::channel();
        Updates {
            tx,
            rx,
            busy: false,
            asked: false,
            // A record from the future (the clock was set back) must not stop the checks.
            due: if last > now() { 0 } else { last + DAY },
            announced,
        }
    }

    /// Starts a check unless one is under way; a request meanwhile gets that one's answer.
    pub fn start(&mut self, asked: bool, notify: HWND) {
        self.asked |= asked;
        if self.busy {
            return;
        }
        let (tx, notify) = (self.tx.clone(), notify as usize);
        self.busy = std::thread::Builder::new()
            .name("update check".into())
            .spawn(move || {
                if tx.send(check()).is_ok() {
                    unsafe { PostMessageW(notify as HWND, tray::WM_UPDATE, 0, 0) };
                }
            })
            .is_ok();
    }

    /// The daily check, when the user turned it on.
    pub fn daily(&mut self, on: bool, notify: HWND) {
        if on && !self.busy && now() >= self.due {
            self.start(false, notify);
        }
    }

    /// The finished check's result, when it is worth showing.
    pub fn finished(&mut self) -> Option<Found> {
        let found = self.rx.try_recv().ok()?;
        self.busy = false;
        let asked = std::mem::take(&mut self.asked);
        let shown = notice(&found, asked, &self.announced);
        let t = now();
        match &found {
            Found::Failed(e) => {
                crate::log(&format!("update check failed: {e}"));
                self.due = self.due.max(t + RETRY);
            }
            _ => {
                if let Found::Newer { version, .. } = &found {
                    crate::log(&format!("Clipper {version} is available"));
                    self.announced = version.clone();
                }
                self.due = t + DAY;
                let text = format!("{t} {}\n", self.announced);
                let _ = crate::write_through_part(&stamp_path(), |p| fs::write(p, text));
            }
        }
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_not_by_text() {
        assert!(newer("0.2.6", "v0.2.7"));
        assert!(newer("0.2.6", "0.10.0"));
        assert!(newer("0.9.9", "1.0"));
        assert!(newer("1.0.0-beta", "1.0.0"));
        assert!(!newer("0.2.6", "v0.2.6"));
        assert!(!newer("0.2.6", "0.2.5"));
        assert!(!newer("1.0.0", "1.0.0-rc1"));
        assert!(!newer("0.2.6", "0.2.6+build7"));
        // Anything unreadable is never an update.
        for bad in ["", "latest", "1.2.3.4", "v", "1..2", "nightly-2026"] {
            assert!(!newer("0.2.6", bad), "{bad}");
        }
    }

    #[test]
    fn the_release_page_comes_only_from_clippers_releases() {
        let answer = r#"{"url":"https://api.github.com/repos/jlbjulio/Clipper/releases/1",
            "html_url": "https://github.com/jlbjulio/Clipper/releases/tag/v0.3.0",
            "author":{"html_url":"https://github.com/jlbjulio"},
            "tag_name" : "v0.3.0","body":"Fixes \"tag_name\": \"v9\""}"#;
        assert_eq!(
            release(answer),
            Some((
                "v0.3.0".into(),
                "https://github.com/jlbjulio/Clipper/releases/tag/v0.3.0".into()
            ))
        );
        // A page elsewhere is replaced by the releases list.
        let elsewhere = r#"{"html_url":"https://example.com/x","tag_name":"v1.0.0"}"#;
        assert_eq!(
            release(elsewhere).unwrap().1,
            "https://github.com/jlbjulio/Clipper/releases/latest"
        );
        assert_eq!(release(r#"{"message":"Not Found"}"#), None);
    }

    #[test]
    fn the_daily_check_announces_a_version_once() {
        let newer = Found::Newer {
            version: "0.3.0".into(),
            url: format!("{RELEASES}tag/v0.3.0"),
        };
        assert_eq!(notice(&newer, false, ""), Some(newer.clone()));
        assert_eq!(notice(&newer, false, "0.3.0"), None);
        // Asked for, it always answers, failures and "up to date" included.
        assert_eq!(notice(&newer, true, "0.3.0"), Some(newer.clone()));
        assert_eq!(notice(&Found::Current, true, ""), Some(Found::Current));
        assert_eq!(notice(&Found::Current, false, ""), None);
        assert_eq!(notice(&Found::Failed("x".into()), false, ""), None);
    }

    #[test]
    fn the_daily_record_reads_back() {
        assert_eq!(
            parse_stamp("1764000000 0.3.0\n"),
            (1764000000, "0.3.0".into())
        );
        assert_eq!(parse_stamp("1764000000 \n"), (1764000000, String::new()));
        assert_eq!(parse_stamp("garbage"), (0, String::new()));
        assert_eq!(parse_stamp(""), (0, String::new()));
    }
}
