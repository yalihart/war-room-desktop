//! The notification-area (tray) icon on Windows: a click shows the window; the menu has Show, Mute / Turn sound on,
//! and Quit. It is there so a minimized War Room is one click away and visibly running.
//!
//! The icon lives on a hidden message window on the UI thread; its clicks only set a flag, which the window timer
//! reads (`take`). Nothing here is on the alert path. On macOS and Linux there is no tray icon (closing the window
//! minimizes it to the dock / task bar as before) and every function here does nothing.

/// What the tray asked for. Only the Windows tray constructs these; elsewhere there is no tray.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Show,
    ToggleMute,
    Quit,
}

#[cfg(windows)]
mod imp {
    use super::Ask;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
    use std::sync::Mutex;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, GetCursorPos, LoadIconW, RegisterClassW, SetForegroundWindow, TrackPopupMenu, HICON, HWND_MESSAGE, IDI_APPLICATION,
        MF_SEPARATOR, MF_STRING, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
    };

    const WM_TRAY: u32 = WM_APP + 71;
    static ASKED: AtomicU8 = AtomicU8::new(0);
    static MUTED: AtomicBool = AtomicBool::new(false);
    static WINDOW: AtomicIsize = AtomicIsize::new(0);
    /// Show, Mute, Turn sound on, Quit, the tooltip: wide, zero-ended.
    static WORDS: Mutex<[Vec<u16>; 5]> = Mutex::new([Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()]);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if msg == WM_TRAY {
            match lp.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => ASKED.store(1, Ordering::Relaxed),
                WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }

    unsafe fn menu(hwnd: HWND) {
        let Ok(words) = WORDS.lock() else { return };
        let Ok(menu) = CreatePopupMenu() else { return };
        let mute = if MUTED.load(Ordering::Relaxed) { &words[2] } else { &words[1] };
        let _ = AppendMenuW(menu, MF_STRING, 1, PCWSTR(words[0].as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, 2, PCWSTR(mute.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, 3, PCWSTR(words[3].as_ptr()));
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // the menu closes when the user clicks elsewhere only if its owner is the foreground window
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        if (1..=3).contains(&picked.0) {
            ASKED.store(picked.0 as u8, Ordering::Relaxed);
        }
    }

    fn data(hwnd: HWND) -> NOTIFYICONDATAW {
        let mut d = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
        d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        d.uCallbackMessage = WM_TRAY;
        if let Ok(words) = WORDS.lock() {
            for (to, from) in d.szTip.iter_mut().zip(words[4].iter().take(127)) {
                *to = *from;
            }
        }
        d
    }

    pub fn install(show: &str, mute: &str, unmute: &str, quit: &str, tip: &str) {
        if let Ok(mut words) = WORDS.lock() {
            *words = [wide(show), wide(mute), wide(unmute), wide(quit), wide(tip)];
        }
        let existing = WINDOW.load(Ordering::Relaxed);
        if existing != 0 {
            // already there: the words changed (language), refresh the tooltip
            let d = data(HWND(existing as *mut _));
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
            }
            return;
        }
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else { return };
            let class = w!("WarRoomTray");
            let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
            RegisterClassW(&wc);
            let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("War Room"), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(module.into()), None) else { return };
            // the program's own icon (the first icon resource), else the system's application icon
            let icon: HICON = LoadIconW(Some(module.into()), PCWSTR(std::ptr::without_provenance::<u16>(1))).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default();
            let mut d = data(hwnd);
            d.hIcon = icon;
            if Shell_NotifyIconW(NIM_ADD, &d).as_bool() {
                WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
            }
        }
    }

    pub fn set_muted(muted: bool) {
        MUTED.store(muted, Ordering::Relaxed);
    }

    pub fn take() -> Option<Ask> {
        match ASKED.swap(0, Ordering::Relaxed) {
            1 => Some(Ask::Show),
            2 => Some(Ask::ToggleMute),
            3 => Some(Ask::Quit),
            _ => None,
        }
    }

    pub fn remove() {
        let hwnd = WINDOW.swap(0, Ordering::Relaxed);
        if hwnd != 0 {
            let d = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: HWND(hwnd as *mut _), uID: 1, ..Default::default() };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &d);
            }
        }
    }

}

#[cfg(not(windows))]
mod imp {
    use super::Ask;
    pub fn install(_show: &str, _mute: &str, _unmute: &str, _quit: &str, _tip: &str) {}
    pub fn set_muted(_muted: bool) {}
    pub fn take() -> Option<Ask> {
        None
    }
    pub fn remove() {}
}

/// Put the icon in the tray (or refresh its words). Call on the UI thread, once the event loop runs.
pub fn install(show: &str, mute: &str, unmute: &str, quit: &str, tip: &str) {
    imp::install(show, mute, unmute, quit, tip)
}

/// Tell the menu whether the sound is muted now (it offers the other state).
pub fn set_muted(muted: bool) {
    imp::set_muted(muted)
}

/// What the tray asked for since the last call, if anything.
pub fn take() -> Option<Ask> {
    imp::take()
}

/// Take the icon out of the tray (at quit, so it does not linger until the mouse passes over it).
pub fn remove() {
    imp::remove()
}
