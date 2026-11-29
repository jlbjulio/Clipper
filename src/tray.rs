//! The notification-area icon, its menu, and the "saved" notifications. A hidden window owns
//! the icon and the global shortcuts; the settings window finds it by class name.

use std::cell::{Cell, RefCell};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NONE, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, EndMenu,
    GetSystemMetrics, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LoadIconW, LoadImageW,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SM_CXSMICON, SetForegroundWindow, SetWindowTextW, TPM_BOTTOMALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_DISPLAYCHANGE, WM_HOTKEY, WM_NULL,
    WM_POWERBROADCAST, WNDCLASSW,
};

pub const CLASS: &str = "ClipperTray";
/// Icon callbacks, re-posted from the window procedure so the main loop sees them.
pub const WM_TRAY: u32 = WM_APP + 1;
/// Sent by the settings window after it saved the config file.
pub const WM_RELOAD: u32 = WM_APP + 2;
/// Sent by the settings window while it listens for a new shortcut, so ours don't fire.
pub const WM_KEYS_OFF: u32 = WM_APP + 3;
pub const WM_KEYS_ON: u32 = WM_APP + 4;
/// A clip or screenshot finished; the results wait in the app's channel.
pub const WM_SAVED: u32 = WM_APP + 5;
/// Explorer restarted and the icon must be added again.
pub const WM_RECREATE: u32 = WM_APP + 6;
/// The PC is going to sleep or woke up; `wParam` is the `PBT_*` event.
pub const WM_POWER: u32 = WM_APP + 7;
/// Recording skipped a gap (the PC stalled or slept) and needs a fresh capture session.
pub const WM_RESTART: u32 = WM_APP + 8;
/// The focus moved, a window was minimized, dragged or closed, or the display changed: what to
/// record is decided again now rather than on the next poll.
pub const WM_RECHECK: u32 = WM_APP + 9;
/// An update check finished; the result waits in the app's channel.
pub const WM_UPDATE: u32 = WM_APP + 10;
/// The video encoder started or stopped producing: the icon and status change.
pub const WM_STATE: u32 = WM_APP + 11;
/// A hotkey deferred while the tray menu was open; `lParam` holds its original `now_ticks()`.
pub const WM_HOTKEY_AT: u32 = WM_APP + 12;

const CALLBACK: u32 = WM_APP + 100;

thread_local! {
    /// Messages for the main loop that arrived while a modal loop (the tray menu) dispatched
    /// them here; posted again once it ends.
    static DEFERRED: RefCell<Vec<(u32, WPARAM, LPARAM)>> = const { RefCell::new(Vec::new()) };
    /// Active while `popup_menu` runs so power events (sleep/resume) are handled immediately
    /// instead of waiting for the user to close the menu.
    static POWER_CB: Cell<Option<*mut dyn FnMut(u32)>> = const { Cell::new(None) };
}

struct PowerGuard;
impl Drop for PowerGuard {
    fn drop(&mut self) {
        POWER_CB.set(None);
    }
}

fn defer_message(msg: u32, w: WPARAM, l: LPARAM, now: i64) -> (u32, WPARAM, LPARAM) {
    if msg == WM_HOTKEY {
        (WM_HOTKEY_AT, w, now as LPARAM)
    } else {
        (msg, w, l)
    }
}

unsafe fn run_power_cb(event: u32) -> bool {
    if let Some(cb) = POWER_CB.get() {
        unsafe {
            EndMenu();
            (*cb)(event);
        }
        true
    } else {
        false
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The program file of the process that owns `hwnd`.
pub fn window_exe(hwnd: HWND) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]).into())
    }
}

fn copy(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg == CALLBACK {
            // NOTIFYICON_VERSION_4: the low word of lParam is the event, wParam the anchor point
            // (where the menu goes, also when opened from the keyboard).
            PostMessageW(hwnd, WM_TRAY, (l as u32 & 0xFFFF) as usize, w as isize);
            return 0;
        }
        if msg == TASKBAR_CREATED.load(Ordering::Relaxed) && msg != 0 {
            PostMessageW(hwnd, WM_RECREATE, 0, 0);
            return 0;
        }
        if msg == WM_POWERBROADCAST {
            if !run_power_cb(w as u32) {
                PostMessageW(hwnd, WM_POWER, w, 0);
            }
            return 1;
        }
        if msg == WM_POWER && run_power_cb(w as u32) {
            return 0;
        }
        // A game switching the display mode: its capture needs restarting now.
        if msg == WM_DISPLAYCHANGE {
            PostMessageW(hwnd, WM_RECHECK, 0, 0);
        }
        // The main loop handles these before dispatching, so they only get here from a modal
        // loop. Clicks on the icon meanwhile are dropped, as menus do.
        if msg == WM_HOTKEY || (WM_RELOAD..=WM_HOTKEY_AT).contains(&msg) {
            let item = defer_message(msg, w, l, crate::now_ticks());
            DEFERRED.with_borrow_mut(|d| d.push(item));
            return 0;
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

pub struct Tray {
    pub hwnd: HWND,
    data: NOTIFYICONDATAW,
    icons: [HICON; 2],
}

fn icon(id: u16, size_metric: i32) -> HICON {
    unsafe {
        let size = GetSystemMetrics(size_metric);
        let h = LoadImageW(
            GetModuleHandleW(null_mut()),
            std::ptr::without_provenance::<u16>(id as usize),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        );
        if h.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            h
        }
    }
}

/// Lets the tray menu follow Windows' dark mode. uxtheme exposes this only by ordinal (135 =
/// SetPreferredAppMode, 136 = FlushMenuThemes, Windows 10 1903+); when missing, menus stay light.
fn allow_dark_menus() {
    unsafe {
        let ux = LoadLibraryW(wide("uxtheme.dll").as_ptr());
        if ux.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(ux, 135usize as *const u8) {
            let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 =
                std::mem::transmute(f);
            set_preferred_app_mode(1); // AllowDark: follow the system setting
        }
        if let Some(f) = GetProcAddress(ux, 136usize as *const u8) {
            let flush_menu_themes: unsafe extern "system" fn() = std::mem::transmute(f);
            flush_menu_themes();
        }
    }
}

impl Tray {
    pub fn new() -> Tray {
        allow_dark_menus();
        unsafe {
            let class = wide(CLASS);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: GetModuleHandleW(null_mut()),
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            TASKBAR_CREATED.store(
                RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                Ordering::Relaxed,
            );
            // A real (never shown) top-level window: message-only windows miss the TaskbarCreated
            // broadcast and cannot be found by the settings window.
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                wide("").as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                wc.hInstance,
                null_mut(),
            );
            if hwnd.is_null() {
                crate::log(&format!(
                    "tray window failed: error {}",
                    windows_sys::Win32::Foundation::GetLastError()
                ));
            }
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            data.uCallbackMessage = CALLBACK;
            let mut tray = Tray {
                hwnd,
                data,
                icons: [icon(1, SM_CXSMICON), icon(2, SM_CXSMICON)],
            };
            tray.add();
            tray
        }
    }

    /// Adds the icon (again, after an Explorer restart).
    pub fn add(&mut self) {
        unsafe {
            self.data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
            if self.data.hIcon.is_null() {
                self.data.hIcon = self.icons[0];
            }
            Shell_NotifyIconW(NIM_ADD, &self.data);
            self.data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &self.data);
        }
    }

    /// Shows the recording state in the icon and its tooltip.
    pub fn set_state(&mut self, recording: bool, tip: &str) {
        self.data.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        self.data.hIcon = self.icons[if recording { 0 } else { 1 }];
        copy(&mut self.data.szTip, tip);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data) };
    }

    /// Shows a Windows notification from the icon. Clicking it sends `NIN_BALLOONUSERCLICK`.
    pub fn balloon(&mut self, title: &str, text: &str) {
        self.data.uFlags = NIF_INFO;
        self.data.dwInfoFlags = NIIF_NONE;
        copy(&mut self.data.szInfoTitle, title);
        copy(&mut self.data.szInfo, text);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data) };
    }

    /// Publishes a status line for the settings window, which reads it as the window title.
    pub fn set_status(&self, status: &str) {
        unsafe { SetWindowTextW(self.hwnd, wide(status).as_ptr()) };
    }
}

/// Shows the menu at `anchor` (the shell's point for the icon, packed as in `wParam` of the
/// icon callback) and returns the chosen item id (0 when dismissed).
/// Items are (id, label, enabled); id 0 draws a separator.
/// Power events arriving while the menu is open invoke `on_power` immediately and dismiss it.
pub fn popup_menu(
    hwnd: HWND,
    anchor: isize,
    items: &[(u32, String, bool)],
    mut on_power: impl FnMut(u32),
) -> u32 {
    unsafe {
        let menu = CreatePopupMenu();
        for (id, label, enabled) in items {
            if *id == 0 {
                AppendMenuW(menu, MF_SEPARATOR, 0, null_mut());
            } else {
                let flags = MF_STRING | if *enabled { 0 } else { MF_GRAYED };
                AppendMenuW(menu, flags, *id as usize, wide(label).as_ptr());
            }
        }
        // GET_X_LPARAM / GET_Y_LPARAM: signed, since monitors left of or above the main
        // one have negative coordinates.
        let (x, y) = (
            anchor as u16 as i16 as i32,
            (anchor >> 16) as u16 as i16 as i32,
        );
        // Required so the menu closes when the user clicks elsewhere.
        SetForegroundWindow(hwnd);
        let chosen = {
            let cb: &mut dyn FnMut(u32) = &mut on_power;
            let raw: *mut (dyn FnMut(u32) + 'static) = std::mem::transmute(cb);
            POWER_CB.set(Some(raw));
            let _guard = PowerGuard;
            TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                x,
                y,
                0,
                hwnd,
                null_mut(),
            )
        };
        // Documented companion of SetForegroundWindow above: without it the menu can fail
        // to close or reopen on the next click.
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        for (msg, w, l) in DEFERRED.take() {
            PostMessageW(hwnd, msg, w, l);
        }
        chosen as u32
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_hotkey_keeps_its_original_timestamp() {
        let stamped = defer_message(WM_HOTKEY, 1, 0x0047_0001, 123_456_789);
        assert_eq!(stamped, (WM_HOTKEY_AT, 1, 123_456_789));
        // Already-stamped hotkeys and other app messages keep their payload intact.
        assert_eq!(
            defer_message(WM_HOTKEY_AT, 1, 123_456_789, 999_999_999),
            (WM_HOTKEY_AT, 1, 123_456_789)
        );
        assert_eq!(defer_message(WM_RELOAD, 0, 0, 999), (WM_RELOAD, 0, 0));
    }

    #[test]
    fn power_broadcast_runs_immediately_while_menu_is_open() {
        let mut seen = Vec::new();
        {
            let mut cb = |ev: u32| seen.push(ev);
            let dyn_cb: &mut dyn FnMut(u32) = &mut cb;
            let raw: *mut (dyn FnMut(u32) + 'static) = unsafe { std::mem::transmute(dyn_cb) };
            POWER_CB.set(Some(raw));
            let _guard = PowerGuard;
            let r = unsafe { wndproc(null_mut(), WM_POWERBROADCAST, 4, 0) };
            assert_eq!(r, 1);
            let r2 = unsafe { wndproc(null_mut(), WM_POWER, 18, 0) };
            assert_eq!(r2, 0);
        }
        assert_eq!(seen, vec![4, 18]);
        assert!(DEFERRED.take().is_empty());
    }
}
