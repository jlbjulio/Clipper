//! Finds the game to record.
//!
//! A process counts as a game when it runs from a game library installed on this PC (Steam,
//! Epic, Riot, GOG, Ubisoft, EA, the Xbox app), when Windows itself lists it as one (the
//! GameConfigStore the Xbox Game Bar fills as games run), when its file has the name of a game
//! Windows listed (a copy elsewhere, such as a private-server client of an official game), or
//! once it has covered its whole monitor while in front, as full-screen games do. Launchers, chat apps and browsers are never
//! games, even when they sit in a library, Windows lists them, or they go full screen, and
//! neither is a program the user marked as not a game.
//!
//! Window events (focus, minimize, the end of a drag, the recorded game's window closing) wake
//! the tray at once; a slow poll catches what no event reports, such as a game starting behind
//! another window.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromWindow,
};
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey,
    RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_OBJECT_DESTROY, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EnumWindows, GW_OWNER, GWL_EXSTYLE,
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, OBJID_WINDOW, PostMessageW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_TOOLWINDOW,
};

use crate::tray::{self, wide};

/// Programs Windows sometimes lists as games, that sit in a game library, or that go full
/// screen (video and music players, streaming apps, slides, calls), but are not games.
/// `wwahost.exe` hosts Store web apps such as Netflix and Disney+.
const NOT_GAMES: &[&str] = &[
    "5kplayer.exe",
    "aimp.exe",
    "applicationframehost.exe",
    "battle.net.exe",
    "brave.exe",
    "chrome.exe",
    "clipper.exe",
    "code.exe",
    "discord.exe",
    "eadesktop.exe",
    "epicgameslauncher.exe",
    "explorer.exe",
    "firefox.exe",
    "foobar2000.exe",
    "galaxyclient.exe",
    "gom.exe",
    "itunes.exe",
    "jellyfinmediaplayer.exe",
    "kmplayer.exe",
    "kmplayer64x.exe",
    "kodi.exe",
    "leagueclient.exe",
    "leagueclientux.exe",
    "leagueclientuxrender.exe",
    "microsoft.media.player.exe",
    "microsoft.photos.exe",
    "mpc-be64.exe",
    "mpc-hc.exe",
    "mpc-hc64.exe",
    "mpc-qt.exe",
    "mpv.exe",
    "ms-teams.exe",
    "msedge.exe",
    "msedgewebview2.exe",
    "musicbee.exe",
    "obs64.exe",
    "opera.exe",
    "plex.exe",
    "plexamp.exe",
    "potplayermini.exe",
    "potplayermini64.exe",
    "powerpnt.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "riotclientuxrender.exe",
    "robloxstudiobeta.exe",
    "smplayer.exe",
    "spotify.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "stremio-runtime.exe",
    "stremio-shell-ng.exe",
    "stremio.exe",
    "teams.exe",
    "ubisoftconnect.exe",
    "ui32.exe",
    "video.ui.exe",
    "vlc.exe",
    "wallpaper32.exe",
    "wallpaper64.exe",
    "wmplayer.exe",
    "wwahost.exe",
    "zoom.exe",
];

/// File names too common to identify a game on their own: runtimes and engines many programs
/// share.
const GENERIC_NAMES: &[&str] = &[
    "electron.exe",
    "game.exe",
    "java.exe",
    "javaw.exe",
    "launcher.exe",
    "love.exe",
    "nw.exe",
    "python.exe",
    "pythonw.exe",
];

/// How often the libraries and Windows' list are read again, to pick up games installed since.
const RELOAD: Duration = Duration::from_secs(60);
/// GetDriveTypeW for a local disk.
const DRIVE_FIXED: u32 = 3;

pub struct Game {
    pub hwnd: usize,
    /// The window title, for the status line.
    pub name: String,
}

/// What the game libraries and Windows' list hold.
struct Lists {
    /// Lower-cased executable paths Windows lists as games.
    known: HashSet<String>,
    /// Their distinctive file names, such as wow.exe.
    known_names: HashSet<String>,
    /// Lower-cased library folders, each ending in a backslash.
    libraries: Vec<String>,
}

impl Lists {
    fn read() -> Lists {
        let known = known_games();
        Lists {
            known_names: file_names(&known),
            known,
            libraries: libraries(),
        }
    }
}

pub struct Games {
    /// Lower-cased executable paths the user added as games in settings.
    added: HashSet<String>,
    /// Lower-cased executable paths the user marked as not games.
    ignored: HashSet<String>,
    lists: Lists,
    /// Fresh lists from the reading thread.
    updates: Receiver<Lists>,
    /// Per process id: its executable path (empty when unreadable) and whether it is listed
    /// as a game or installed in a library.
    exes: HashMap<u32, (String, bool)>,
    /// Processes with a hidden path seen covering their monitor while in front.
    full_screen: HashSet<u32>,
    /// Window events for every program.
    hooks: Vec<HWINEVENTHOOK>,
    /// The recorded game's window and the hook that reports it closing.
    followed: (usize, HWINEVENTHOOK),
}

/// The tray window that window events wake.
static NOTIFY: AtomicUsize = AtomicUsize::new(0);
/// The window `Games::follow` watches for closing.
static FOLLOWED: AtomicUsize = AtomicUsize::new(0);
/// A wake-up is posted and not handled yet: a burst of events needs one look, not one each.
static QUEUED: AtomicBool = AtomicBool::new(false);

/// Runs on the tray thread (out-of-context hooks are called from its message loop).
unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    // Carets, menus and other parts of a window raise the same events.
    if object != OBJID_WINDOW || child != CHILDID_SELF as i32 {
        return;
    }
    if event == EVENT_OBJECT_DESTROY && hwnd as usize != FOLLOWED.load(Ordering::Relaxed) {
        return;
    }
    if !QUEUED.swap(true, Ordering::Relaxed)
        && unsafe {
            PostMessageW(
                NOTIFY.load(Ordering::Relaxed) as HWND,
                tray::WM_RECHECK,
                0,
                0,
            )
        } == 0
    {
        QUEUED.store(false, Ordering::Relaxed);
    }
}

/// Called when the tray handles `WM_RECHECK`, so the next event wakes it again.
pub fn rechecking() {
    QUEUED.store(false, Ordering::Relaxed);
}

struct Window {
    hwnd: HWND,
    pid: u32,
    area: i64,
}

impl Games {
    /// Must run on the thread that owns `notify`: window events arrive through its messages.
    pub fn new(
        added: &[std::path::PathBuf],
        ignored: &[std::path::PathBuf],
        notify: HWND,
    ) -> Games {
        NOTIFY.store(notify as usize, Ordering::Relaxed);
        // Reading the libraries touches the registry and the disks; a slow or waking drive must
        // not stall the tray, so later reads run on their own thread.
        let (tx, updates) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("game lists".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(RELOAD);
                    if tx.send(Lists::read()).is_err() {
                        break;
                    }
                }
            });
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let hooks = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        ]
        .into_iter()
        .map(|(first, last)| unsafe {
            SetWinEventHook(first, last, null_mut(), Some(on_event), 0, 0, flags)
        })
        .filter(|h| !h.is_null())
        .collect();
        Games {
            added: lower_paths(added),
            ignored: lower_paths(ignored),
            // The first read happens here, before the tray starts answering.
            lists: Lists::read(),
            updates,
            exes: HashMap::new(),
            full_screen: HashSet::new(),
            hooks,
            followed: (0, null_mut()),
        }
    }

    /// Replaces the programs the user added as games and those marked as not games.
    pub fn set_lists(&mut self, added: &[std::path::PathBuf], ignored: &[std::path::PathBuf]) {
        let (added, ignored) = (lower_paths(added), lower_paths(ignored));
        if added != self.added || ignored != self.ignored {
            self.added = added;
            self.ignored = ignored;
            self.exes.clear();
        }
    }

    /// Watches `hwnd`, the game window being recorded, so its closing wakes the tray at once.
    pub fn follow(&mut self, hwnd: Option<usize>) {
        let hwnd = hwnd.unwrap_or(0);
        if hwnd == self.followed.0 {
            return;
        }
        unsafe {
            if !self.followed.1.is_null() {
                UnhookWinEvent(self.followed.1);
            }
            let mut pid = 0;
            if hwnd != 0 {
                GetWindowThreadProcessId(hwnd as HWND, &mut pid);
            }
            // Only the game's process: every program's closing menus and tooltips would wake
            // the tray otherwise.
            let hook = if pid == 0 {
                null_mut()
            } else {
                SetWinEventHook(
                    EVENT_OBJECT_DESTROY,
                    EVENT_OBJECT_DESTROY,
                    null_mut(),
                    Some(on_event),
                    pid,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            self.followed = (hwnd, hook);
        }
        FOLLOWED.store(hwnd, Ordering::Relaxed);
    }

    /// The game window to record: the focused one if it is a game, else `current` while it is
    /// still a visible game, else the biggest visible game window. Minimized games are skipped.
    pub fn find(&mut self, current: Option<usize>) -> Option<Game> {
        if let Some(lists) = self.updates.try_iter().last() {
            self.lists = lists;
            self.exes.clear();
        }
        let windows = top_windows();
        let alive: HashSet<u32> = windows.iter().map(|w| w.pid).collect();
        self.exes.retain(|pid, _| alive.contains(pid));
        self.full_screen.retain(|pid| alive.contains(pid));

        // Going full screen does not make a program a game: videos, slides, browsers and
        // streaming apps do it too. Only a program whose path is hidden (anti-cheat can protect
        // a game's process), so no list can match it, counts by covering its monitor in front.
        let fg = unsafe { GetForegroundWindow() };
        if let Some(w) = windows.iter().find(|w| w.hwnd == fg)
            && self.exe(w.pid).0.is_empty()
            && covers_monitor(fg)
        {
            self.full_screen.insert(w.pid);
        }

        let games: Vec<&Window> = windows
            .iter()
            .filter(|w| unsafe { IsIconic(w.hwnd) } == 0 && self.is_game(w.pid))
            .collect();
        let pick = games
            .iter()
            .find(|w| w.hwnd == fg)
            .or_else(|| games.iter().find(|w| Some(w.hwnd as usize) == current))
            .or_else(|| games.iter().max_by_key(|w| w.area))?;
        Some(Game {
            hwnd: pick.hwnd as usize,
            name: title(pick.hwnd).unwrap_or_else(|| {
                let exe = self
                    .exes
                    .get(&pick.pid)
                    .map(|e| e.0.clone())
                    .unwrap_or_default();
                Path::new(&exe)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            }),
        })
    }

    fn exe(&mut self, pid: u32) -> &(String, bool) {
        let (added, lists) = (&self.added, &self.lists);
        self.exes.entry(pid).or_insert_with(|| {
            let exe = exe_path(pid);
            let listed = listed(&exe.to_lowercase(), added, lists);
            (exe, listed)
        })
    }

    fn is_game(&mut self, pid: u32) -> bool {
        let exe = self.exe(pid).0.to_lowercase();
        if never_game(&exe, &self.added, &self.ignored) {
            return false;
        }
        self.full_screen.contains(&pid) || self.exe(pid).1
    }
}

impl Drop for Games {
    fn drop(&mut self) {
        for hook in self.hooks.iter().copied().chain(Some(self.followed.1)) {
            if !hook.is_null() {
                unsafe { UnhookWinEvent(hook) };
            }
        }
    }
}

/// True when the lower-cased executable path `exe` is a game by the lists: the user added it,
/// Windows lists it or a game of the same distinctive name, or it sits in a game library.
fn listed(exe: &str, added: &HashSet<String>, lists: &Lists) -> bool {
    let name = exe.rsplit('\\').next().unwrap_or_default();
    !exe.is_empty()
        && (added.contains(exe)
            || lists.known.contains(exe)
            || lists.known_names.contains(name)
            || lists.libraries.iter().any(|l| exe.starts_with(l)))
}

/// True when the lower-cased executable path `exe` is never a game: the user marked it so, or it
/// is a known non-game (launchers, browsers, players) the user did not add as a game.
fn never_game(exe: &str, added: &HashSet<String>, ignored: &HashSet<String>) -> bool {
    if ignored.contains(exe) {
        return true;
    }
    if added.contains(exe) {
        return false;
    }
    NOT_GAMES.contains(&exe.rsplit('\\').next().unwrap_or_default())
}

/// Visible top-level application windows: no owner, not tool windows, minimized included.
fn top_windows() -> Vec<Window> {
    unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            if IsWindowVisible(hwnd) == 0
                || !GetWindow(hwnd, GW_OWNER).is_null()
                || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0
            {
                return 1;
            }
            // Cloaked windows count as visible but show nothing: on another virtual desktop, or
            // a suspended Store app kept alive in the background.
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            ) == 0
                && cloaked != 0
            {
                return 1;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut r);
            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
            (*(list as *mut Vec<Window>)).push(Window { hwnd, pid, area });
        }
        1
    }
    let mut list = Vec::new();
    unsafe { EnumWindows(Some(collect), &mut list as *mut Vec<Window> as LPARAM) };
    list
}

/// True when the window fills its whole monitor, as a full-screen game does. The desktop and
/// taskbar span monitors too, so they are left out.
fn covers_monitor(hwnd: HWND) -> bool {
    unsafe {
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) as usize;
        if matches!(
            String::from_utf16_lossy(&class[..n]).as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..std::mem::zeroed()
        };
        let mut r: RECT = std::mem::zeroed();
        if monitor.is_null()
            || GetMonitorInfoW(monitor, &mut info) == 0
            || GetWindowRect(hwnd, &mut r) == 0
        {
            return false;
        }
        let m = info.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

fn title(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) } as usize;
    let t = String::from_utf16_lossy(&buf[..n]).trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn exe_path(pid: u32) -> String {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

/// Lower-cased executable paths of the games Windows has recognized on this PC.
fn known_games() -> HashSet<String> {
    subkey_values(
        HKEY_CURRENT_USER,
        r"System\GameConfigStore\Children",
        "MatchedExeFullPath",
    )
    .into_iter()
    .map(|p| p.to_lowercase())
    .collect()
}

fn lower_paths(paths: &[std::path::PathBuf]) -> HashSet<String> {
    paths
        .iter()
        .map(|p| p.display().to_string().to_lowercase())
        .collect()
}

/// The distinctive file names among `paths`.
fn file_names(paths: &HashSet<String>) -> HashSet<String> {
    paths
        .iter()
        .filter_map(|p| p.rsplit('\\').next())
        .filter(|n| !GENERIC_NAMES.contains(n) && !NOT_GAMES.contains(n))
        .map(str::to_string)
        .collect()
}

/// Folders games are installed in, lower-cased and ending in a backslash.
fn libraries() -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    let program_data = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let files = |dir: &Path, ext: &str| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)))
            .collect()
    };

    // Steam: every library folder listed in libraryfolders.vdf.
    if let Some(steam) = string_value(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath") {
        let vdf = read(&Path::new(&steam).join(r"steamapps\libraryfolders.vdf"));
        for line in vdf
            .lines()
            .filter(|l| l.trim_start().starts_with("\"path\""))
        {
            if let Some(path) = line.split('"').nth(3) {
                dirs.push(format!(r"{}\steamapps\common", path.replace(r"\\", r"\")));
            }
        }
    }
    // Epic: one manifest per installed game.
    let epic = Path::new(&program_data).join(r"Epic\EpicGamesLauncher\Data\Manifests");
    for item in files(&epic, "item") {
        let text = read(&item);
        if let Some(line) = text.lines().find(|l| l.contains("\"InstallLocation\""))
            && let Some(path) = line.split('"').nth(3)
        {
            dirs.push(path.replace(r"\\", r"\"));
        }
    }
    // Riot: the default folder, plus any product installed elsewhere.
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    dirs.push(format!(r"{drive}\Riot Games"));
    let riot = Path::new(&program_data).join(r"Riot Games\Metadata");
    for product in std::fs::read_dir(riot).into_iter().flatten().flatten() {
        for yaml in files(&product.path(), "yaml") {
            for line in read(&yaml).lines() {
                if let Some(rest) = line.trim().strip_prefix("product_install_full_path:") {
                    dirs.push(rest.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    // GOG, Ubisoft and EA register each game's folder.
    for (key, value) in [
        (r"SOFTWARE\WOW6432Node\GOG.com\Games", "path"),
        (
            r"SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs",
            "InstallDir",
        ),
        (r"SOFTWARE\WOW6432Node\EA Games", "Install Dir"),
    ] {
        dirs.extend(subkey_values(HKEY_LOCAL_MACHINE, key, value));
    }
    // The Xbox app installs to an XboxGames folder at the root of a drive. Only fixed drives
    // are checked: a disconnected network drive could stall the lookup.
    for letter in 'C'..='Z' {
        let root = format!(r"{letter}:\");
        let folder = format!(r"{letter}:\XboxGames");
        if unsafe { GetDriveTypeW(wide(&root).as_ptr()) } == DRIVE_FIXED
            && Path::new(&folder).is_dir()
        {
            dirs.push(folder);
        }
    }

    let mut dirs: Vec<String> = dirs
        .into_iter()
        .map(|d| {
            let d = d.replace('/', r"\").trim_end_matches('\\').to_lowercase();
            format!(r"{d}\")
        })
        // A drive root or the Riot launcher's own folder would make everything there a game.
        .filter(|d| d.matches('\\').count() >= 2 && !d.ends_with(r"\riot client\"))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn string_value(root: HKEY, key: &str, value: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(value).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    } == 0;
    let chars = (size as usize / 2).saturating_sub(1);
    (ok && chars > 0).then(|| String::from_utf16_lossy(&buf[..chars]))
}

/// The string `value` of every subkey of `key`.
fn subkey_values(root: HKEY, key: &str, value: &str) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut handle: HKEY = null_mut();
        if RegOpenKeyExW(root, wide(key).as_ptr(), 0, KEY_READ, &mut handle) != 0 {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let r = RegEnumKeyExW(
                handle,
                i,
                name.as_mut_ptr(),
                &mut len,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            if r != 0 {
                break;
            }
            let sub = String::from_utf16_lossy(&name[..len as usize]);
            if let Some(v) = string_value(handle, &sub, value) {
                out.push(v);
            }
        }
        RegCloseKey(handle);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_of_a_listed_game_counts_by_name_but_runtimes_do_not() {
        let known: HashSet<String> = [
            r"c:\users\me\documents\world of warcraft 3.3.5a\wow.exe",
            r"c:\modrinth\bin\javaw.exe",
            r"c:\users\me\appdata\local\discord\app-1.0\discord.exe",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let names = file_names(&known);
        assert!(names.contains("wow.exe"));
        assert!(!names.contains("javaw.exe") && !names.contains("discord.exe"));
    }

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_program_marked_as_not_a_game_never_is_one() {
        let steam_game = r"d:\steam\steamapps\common\portal\portal.exe";
        let lists = Lists {
            known: set(&[r"c:\games\wow\wow.exe"]),
            known_names: set(&["wow.exe"]),
            libraries: vec![r"d:\steam\steamapps\common\".into()],
        };
        let none = HashSet::new();
        assert!(listed(steam_game, &none, &lists));
        assert!(!never_game(steam_game, &none, &none));
        // Marked as not a game: it wins over the library, and over the user's own added list.
        let ignored = set(&[steam_game]);
        assert!(never_game(steam_game, &none, &ignored));
        assert!(never_game(steam_game, &ignored, &ignored));
        // Other programs in the same library are still games.
        assert!(!never_game(
            r"d:\steam\steamapps\common\hl2\hl2.exe",
            &none,
            &ignored
        ));
    }

    #[test]
    fn known_non_games_count_only_when_the_user_added_them() {
        let lists = Lists {
            known: set(&[r"c:\program files\discord\discord.exe"]),
            known_names: HashSet::new(),
            libraries: Vec::new(),
        };
        let discord = r"c:\program files\discord\discord.exe";
        let none = HashSet::new();
        assert!(listed(discord, &none, &lists));
        assert!(never_game(discord, &none, &none));
        assert!(!never_game(discord, &set(&[discord]), &none));
        // A copy of a listed game counts by its name; a hidden path never matches a list.
        let copy = Lists {
            known: HashSet::new(),
            known_names: set(&["wow.exe"]),
            libraries: Vec::new(),
        };
        assert!(listed(r"e:\private server\wow.exe", &none, &copy));
        assert!(!listed("", &none, &copy));
    }

    #[test]
    fn libraries_are_folders_never_drive_roots() {
        for d in libraries() {
            assert!(d.ends_with('\\') && d.matches('\\').count() >= 2, "{d}");
            assert_eq!(d, d.to_lowercase());
        }
    }
}
