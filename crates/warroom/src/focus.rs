//! Raise the console when a rule asks for focus. Failure is logged and ignored.
//! The alert has already been recorded by the time this runs.
//!
//! The rule: focusing the window on an alert never changes its state. A window that is
//! fullscreen or maximized stays so; a minimized window comes back to the state it had before it was minimized (not to
//! a normal window). The decision is `Memory`, pure and tested; the platform code below only carries it out and never
//! calls anything that sets a state: no `set_fullscreen(false)`, `set_maximized(false)` or Windows `SW_RESTORE` on a
//! window that is not minimized (that one un-maximizes, which is what took the window out of fullscreen/maximized).
//! The window is never pinned on top: the Windows foreground trick lifts it for 4 s and drops it again.

use std::cell::RefCell;

/// What the window is, as far as raising it cares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinState {
    pub minimized: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    /// The window has the keyboard focus (it is then in front).
    pub focused: bool,
}

/// What a raise does. There is no field that could leave fullscreen or maximized, by design.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RaisePlan {
    /// Ask the window system to un-minimize (it restores the state the window had when it was minimized).
    pub unminimize: bool,
    /// Ask for the keyboard focus / foreground.
    pub focus: bool,
}

/// What to put back after an un-minimize that came back in a lesser state (a window system that restores to normal).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settle {
    pub fullscreen: bool,
    pub maximized: bool,
}

impl Settle {
    pub fn is_none(self) -> bool {
        !self.fullscreen && !self.maximized
    }
}

/// How long after an un-minimize the state is compared with the one before it (the window system is asynchronous).
pub const SETTLE_MS: i64 = 700;

/// The state the window was last seen in while visible, and the check owed after an un-minimize.
#[derive(Debug, Default)]
pub struct Memory {
    stable: WinState,
    pending: Option<(WinState, i64)>,
}

impl Memory {
    /// Called every UI tick: remembers the visible state (a minimized window reports nothing reliable).
    pub fn observe(&mut self, now: WinState) {
        if !now.minimized && self.pending.is_none() {
            self.stable = now;
        }
    }

    /// The decision for one raise request. A focused, visible window needs nothing (a flood of alerts asks every tick);
    /// a visible one is only focused; a minimized one is un-minimized, and the state before it is kept to check on later.
    pub fn begin_raise(&mut self, now: WinState, now_ms: i64) -> RaisePlan {
        if now.focused && !now.minimized {
            return RaisePlan { unminimize: false, focus: false };
        }
        if now.minimized {
            if self.pending.is_none() {
                self.pending = Some((self.stable, now_ms + SETTLE_MS));
            }
            return RaisePlan { unminimize: true, focus: true };
        }
        RaisePlan { unminimize: false, focus: true }
    }

    /// Called every UI tick: once the settle time has passed after an un-minimize, what to restore (if anything).
    pub fn settle_due(&mut self, now: WinState, now_ms: i64) -> Option<Settle> {
        let (target, due) = self.pending?;
        if now_ms < due {
            return None;
        }
        if now.minimized && now_ms < due + 3_000 {
            return None; // still on its way back (or minimized again by hand): look again shortly
        }
        self.pending = None;
        Some(settle(target, now))
    }
}

/// The pure state decision: fullscreen beats maximized; only ever restores a lost state, never removes one.
pub fn settle(before: WinState, now: WinState) -> Settle {
    if now.minimized {
        return Settle::default();
    }
    Settle {
        fullscreen: before.fullscreen && !now.fullscreen,
        maximized: !before.fullscreen && before.maximized && !now.maximized && !now.fullscreen,
    }
}

thread_local! {
    static MEMORY: RefCell<Memory> = RefCell::new(Memory::default());
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn read_state(window: &slint::Window) -> WinState {
    use slint::winit_030::WinitWindowAccessor;
    let state = WinState {
        minimized: window.is_minimized(),
        fullscreen: window.is_fullscreen(),
        maximized: window.is_maximized(),
        focused: window.with_winit_window(|w| w.has_focus()).unwrap_or(false),
    };
    // The system's own answer wins over Slint's mirror of it, which can lag behind a minimize done from the taskbar.
    #[cfg(windows)]
    if let Some(iconic) = windows_iconic(window) {
        return WinState { minimized: iconic, ..state };
    }
    // X11 and macOS answer this; Wayland does not (None), and there an un-minimize request is ignored anyway.
    #[cfg(not(windows))]
    if let Some(Some(true)) = window.with_winit_window(|w| w.is_minimized()) {
        return WinState { minimized: true, ..state };
    }
    state
}

/// Every UI tick: remember the visible state and put back one that an un-minimize lost.
pub fn tick(window: &slint::Window) {
    let state = read_state(window);
    let settle = MEMORY.with(|m| {
        let mut m = m.borrow_mut();
        m.observe(state);
        m.settle_due(state, now_ms())
    });
    if let Some(settle) = settle.filter(|s| !s.is_none()) {
        if settle.fullscreen {
            window.set_fullscreen(true);
        } else if settle.maximized {
            window.set_maximized(true);
        }
    }
}

pub fn raise(window: &slint::Window) {
    let state = read_state(window);
    let plan = MEMORY.with(|m| m.borrow_mut().begin_raise(state, now_ms()));
    if !plan.unminimize && !plan.focus {
        return;
    }
    #[cfg(windows)]
    {
        if let Err(err) = raise_windows(window, plan) {
            eprintln!("focus: {err}");
        }
    }
    #[cfg(not(windows))]
    raise_winit(window, plan);
}

/// macOS and Linux (X11 and Wayland): un-minimize (only when it is minimized) and ask the window system for
/// focus through winit. Wayland compositors may only flash the taskbar entry
/// instead of stealing focus; that is by design on those systems.
#[cfg(not(windows))]
fn raise_winit(window: &slint::Window, plan: RaisePlan) {
    use slint::winit_030::WinitWindowAccessor;
    if plan.unminimize {
        // Slint's own un-minimize keeps its state in step with the window; winit's is the system call (X11:
        // _NET_ACTIVE_WINDOW, macOS: deminiaturize; Wayland ignores it and logs a warning, so it is not made for a
        // window that is not minimized).
        window.set_minimized(false);
        window.with_winit_window(|w| w.set_minimized(false));
    }
    if plan.focus {
        window.with_winit_window(|w| w.focus_window());
    }
}

#[cfg(windows)]
fn hwnd_of(window: &slint::Window) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    let handle = window.window_handle();
    let handle = handle.window_handle().ok()?;
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return None;
    };
    Some(HWND(win.hwnd.get() as *mut _))
}

#[cfg(windows)]
fn windows_iconic(window: &slint::Window) -> Option<bool> {
    use windows::Win32::UI::WindowsAndMessaging::IsIconic;
    let hwnd = hwnd_of(window)?;
    Some(unsafe { IsIconic(hwnd) }.as_bool())
}

#[cfg(windows)]
fn raise_windows(window: &slint::Window, plan: RaisePlan) -> Result<(), String> {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow, SetWindowPos, ShowWindow,
        HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SW_RESTORE,
    };

    let hwnd = hwnd_of(window).ok_or_else(|| "not a win32 window".to_string())?;
    unsafe {
        // SW_RESTORE only for a minimized window: there it brings back the state before the minimize (maximized
        // stays maximized). On a window that is maximized or fullscreen it would un-maximize it.
        if plan.unminimize {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let fg = GetForegroundWindow();
        let fg_thread = GetWindowThreadProcessId(fg, None);
        let our = GetCurrentThreadId();
        if fg_thread != 0 && fg_thread != our {
            let _ = AttachThreadInput(fg_thread, our, true);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(fg_thread, our, false);
        } else {
            let _ = SetForegroundWindow(hwnd);
        }
        // Lift over other windows for a moment; never left pinned (see below). SWP_NOMOVE | SWP_NOSIZE: no state change.
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
    }
    // Drop topmost a few seconds later so the console does not cover other tools forever.
    let hwnd_later = hwnd.0 as isize;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(4));
        unsafe {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{HWND_NOTOPMOST, SetWindowPos, SWP_NOMOVE, SWP_NOSIZE};
            let hwnd = HWND(hwnd_later as *mut _);
            let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }
    });
    Ok(())
}

/// Authenticode check. Revocation lookups stay off so this does not phone home.
#[cfg(windows)]
pub fn authenticode(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::Security::WinTrust::{
        WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
        WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE,
        WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTD_UICONTEXT_EXECUTE,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: PCWSTR(wide.as_ptr()),
            hFile: HANDLE::default(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            pPolicyCallbackData: std::ptr::null_mut(),
            pSIPClientData: std::ptr::null_mut(),
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
            dwStateAction: WTD_STATEACTION_VERIFY,
            hWVTStateData: HANDLE::default(),
            pwszURLReference: windows::core::PWSTR::null(),
            dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
            dwUIContext: WTD_UICONTEXT_EXECUTE,
            pSignatureSettings: std::ptr::null_mut(),
        };
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let status = WinVerifyTrust(
            HWND::default(),
            &mut action,
            &mut data as *mut _ as *mut _,
        );
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut _);
        if status == 0 {
            Ok(())
        } else {
            Err(format!("WinVerifyTrust {status:?}"))
        }
    }
}

#[cfg(not(windows))]
#[allow(dead_code)]
pub fn authenticode(_path: &std::path::Path) -> Result<(), String> {
    Err("authenticode is windows-only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: WinState = WinState { minimized: false, fullscreen: true, maximized: false, focused: false };
    const MAX: WinState = WinState { minimized: false, fullscreen: false, maximized: true, focused: false };
    const NORMAL: WinState = WinState { minimized: false, fullscreen: false, maximized: false, focused: false };

    fn minimized(of: WinState) -> WinState {
        WinState { minimized: true, ..of }
    }

    #[test]
    fn a_focused_visible_window_is_left_alone() {
        let mut m = Memory::default();
        for s in [FULL, MAX, NORMAL] {
            let plan = m.begin_raise(WinState { focused: true, ..s }, 0);
            assert_eq!(plan, RaisePlan { unminimize: false, focus: false });
        }
    }

    #[test]
    fn a_fullscreen_or_maximized_window_is_only_focused_never_restored() {
        let mut m = Memory::default();
        for s in [FULL, MAX] {
            m.observe(s);
            let plan = m.begin_raise(s, 1_000);
            assert_eq!(plan, RaisePlan { unminimize: false, focus: true }, "no un-minimize / restore call for {s:?}");
            assert!(m.pending.is_none(), "nothing to put back: the state was never touched");
        }
    }

    #[test]
    fn a_minimized_window_is_unminimized_and_the_state_before_is_remembered() {
        let mut m = Memory::default();
        m.observe(FULL);
        let plan = m.begin_raise(minimized(FULL), 5_000);
        assert_eq!(plan, RaisePlan { unminimize: true, focus: true });
        // the window system brought it back as a normal window: fullscreen is put back after the settle time
        assert_eq!(m.settle_due(NORMAL, 5_100), None, "too early");
        let s = m.settle_due(NORMAL, 5_000 + SETTLE_MS).expect("due");
        assert_eq!(s, Settle { fullscreen: true, maximized: false });
        assert_eq!(m.settle_due(NORMAL, 9_000), None, "checked once");
    }

    #[test]
    fn maximized_comes_back_maximized_and_a_good_restore_changes_nothing() {
        let mut m = Memory::default();
        m.observe(MAX);
        m.begin_raise(minimized(MAX), 0);
        assert_eq!(m.settle_due(NORMAL, SETTLE_MS), Some(Settle { fullscreen: false, maximized: true }));
        // the system restored it properly: nothing to do
        m.observe(MAX);
        m.begin_raise(minimized(MAX), 10_000);
        assert!(m.settle_due(MAX, 10_000 + SETTLE_MS).unwrap().is_none());
    }

    #[test]
    fn a_normal_window_comes_back_normal() {
        let mut m = Memory::default();
        m.observe(NORMAL);
        m.begin_raise(minimized(NORMAL), 0);
        assert!(m.settle_due(NORMAL, SETTLE_MS).unwrap().is_none());
    }

    #[test]
    fn settle_never_removes_a_state_and_fullscreen_wins_over_maximized() {
        let both = WinState { fullscreen: true, maximized: true, ..NORMAL };
        // before: fullscreen (+ maximized under it). now: normal -> only fullscreen is restored
        assert_eq!(settle(both, NORMAL), Settle { fullscreen: true, maximized: false });
        // before: normal. now: fullscreen / maximized (the operator did it meanwhile) -> untouched
        assert!(settle(NORMAL, FULL).is_none());
        assert!(settle(NORMAL, MAX).is_none());
        // before: maximized, now fullscreen: fullscreen stays, nothing is asked
        assert!(settle(MAX, FULL).is_none());
        // still minimized: nothing yet
        assert!(settle(FULL, minimized(NORMAL)).is_none());
    }

    #[test]
    fn the_visible_state_is_not_overwritten_while_a_check_is_owed() {
        let mut m = Memory::default();
        m.observe(FULL);
        m.begin_raise(minimized(FULL), 0);
        m.observe(NORMAL); // the transient normal state right after the restore
        assert_eq!(m.settle_due(NORMAL, SETTLE_MS), Some(Settle { fullscreen: true, maximized: false }));
        m.observe(FULL);
        assert_eq!(m.stable, FULL);
    }

    #[test]
    fn a_window_still_minimized_at_the_check_is_looked_at_again_not_forgotten() {
        let mut m = Memory::default();
        m.observe(MAX);
        m.begin_raise(minimized(MAX), 0);
        assert_eq!(m.settle_due(minimized(NORMAL), SETTLE_MS), None);
        assert_eq!(m.settle_due(NORMAL, SETTLE_MS + 100), Some(Settle { fullscreen: false, maximized: true }));
    }

    #[test]
    fn a_second_raise_while_a_check_is_owed_keeps_the_first_target() {
        let mut m = Memory::default();
        m.observe(FULL);
        m.begin_raise(minimized(FULL), 0);
        m.begin_raise(minimized(NORMAL), 100); // the flood asks again, the window now reads normal
        assert_eq!(m.settle_due(NORMAL, SETTLE_MS), Some(Settle { fullscreen: true, maximized: false }));
    }
}
