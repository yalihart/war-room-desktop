//! "Keep screen awake" (Settings > Displays): while it is on, the display does not dim or sleep, the screensaver does
//! not start, and the computer does not go to idle sleep. Turning it off, or quitting, lets go of that hold.
//!
//! Each system has its own way:
//! - Windows: SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED). The state belongs to
//!   the calling thread, so it is set and cleared on the UI thread only.
//! - macOS: power assertions PreventUserIdleDisplaySleep (which also keeps the system from idle sleep) and
//!   PreventUserIdleSystemSleep.
//! - Linux: org.freedesktop.ScreenSaver.Inhibit on the session bus (screensaver and display blanking), plus
//!   systemd-logind "idle" and "sleep" inhibitor locks on the system bus. A desktop without one of these services
//!   still gets whatever the others provide; nothing here panics when a service is missing.
//!
//! Nothing is on the alert path. A failure is logged and shown as a small note in Settings.

use std::sync::Mutex;

/// What asking the system for the hold achieved.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))] // Windows either holds everything or nothing.
pub enum Outcome {
    /// Everything this system offers is held.
    Held,
    /// Some of it is held (one of the services was missing). The text says what failed.
    Partial(String),
    /// Nothing could be held.
    Failed(String),
}

static HELD: Mutex<Option<imp::Hold>> = Mutex::new(None);

/// Take the hold (if it is not held yet) or release it. Returns what the system granted.
pub fn set(on: bool) -> Outcome {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if !on {
        if let Some(hold) = held.take() {
            hold.release();
            log("keep screen awake: released");
        }
        return Outcome::Held;
    }
    if held.is_some() {
        return Outcome::Held;
    }
    match imp::Hold::acquire() {
        Ok((hold, outcome)) => {
            match &outcome {
                Outcome::Held => log("keep screen awake: on"),
                Outcome::Partial(why) => log(&format!("keep screen awake: on, partly: {why}")),
                Outcome::Failed(why) => log(&format!("keep screen awake: failed: {why}")),
            }
            *held = Some(hold);
            outcome
        }
        Err(why) => {
            log(&format!("keep screen awake: failed: {why}"));
            Outcome::Failed(why)
        }
    }
}

/// Let go of the hold before the process ends (quitting).
pub fn release() {
    let _ = set(false);
}

/// One line in <data>/logs/awake.log, and on stderr.
fn log(line: &str) {
    eprintln!("{line}");
    let dir = warroom_security::data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("awake.log")) {
        use std::io::Write;
        let t = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "{t}\t{line}");
    }
}

#[cfg(windows)]
mod imp {
    use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};

    pub struct Hold;

    impl Hold {
        pub fn acquire() -> Result<(Self, super::Outcome), String> {
            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
            if prev.0 == 0 {
                return Err(format!("SetThreadExecutionState failed: {}", std::io::Error::last_os_error()));
            }
            Ok((Hold, super::Outcome::Held))
        }

        pub fn release(self) {
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_char, c_void, CString};

    type CFStringRef = *const c_void;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, c_str: *const c_char, encoding: u32) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(kind: CFStringRef, level: u32, name: CFStringRef, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }

    fn cfstring(s: &str) -> CFStringRef {
        let c = CString::new(s).unwrap_or_default();
        unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
    }

    fn assert_kind(kind: &str) -> Result<u32, String> {
        let k = cfstring(kind);
        let name = cfstring("War Room: Keep screen awake");
        let mut id = 0u32;
        let rc = unsafe { IOPMAssertionCreateWithName(k, K_IOPM_ASSERTION_LEVEL_ON, name, &mut id) };
        unsafe {
            if !k.is_null() {
                CFRelease(k);
            }
            if !name.is_null() {
                CFRelease(name);
            }
        }
        if rc == 0 {
            Ok(id)
        } else {
            Err(format!("{kind}: IOReturn {rc:#x}"))
        }
    }

    pub struct Hold {
        ids: Vec<u32>,
    }

    impl Hold {
        pub fn acquire() -> Result<(Self, super::Outcome), String> {
            let mut ids = Vec::new();
            let mut errors = Vec::new();
            for kind in ["PreventUserIdleDisplaySleep", "PreventUserIdleSystemSleep"] {
                match assert_kind(kind) {
                    Ok(id) => ids.push(id),
                    Err(e) => errors.push(e),
                }
            }
            if ids.is_empty() {
                return Err(errors.join("; "));
            }
            let outcome = if errors.is_empty() { super::Outcome::Held } else { super::Outcome::Partial(errors.join("; ")) };
            Ok((Hold { ids }, outcome))
        }

        pub fn release(self) {
            for id in self.ids {
                unsafe {
                    IOPMAssertionRelease(id);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::OwnedFd;

    const SCREENSAVER: (&str, &str, &str) = ("org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver");

    pub struct Hold {
        screensaver: Option<(Connection, u32)>,
        // The logind locks last as long as their file descriptors are open.
        _logind: Option<Connection>,
        _locks: Vec<OwnedFd>,
    }

    fn screensaver_proxy(conn: &Connection) -> zbus::Result<Proxy<'_>> {
        Proxy::new(conn, SCREENSAVER.0, SCREENSAVER.1, SCREENSAVER.2)
    }

    fn screensaver_inhibit() -> Result<(Connection, u32), String> {
        let conn = Connection::session().map_err(|e| format!("session bus: {e}"))?;
        let cookie: u32 = screensaver_proxy(&conn)
            .and_then(|proxy| proxy.call("Inhibit", &("War Room", "Keep screen awake")))
            .map_err(|e| format!("screensaver: {e}"))?;
        Ok((conn, cookie))
    }

    /// The logind locks that could be taken, and what failed.
    fn logind_inhibit() -> (Option<Connection>, Vec<OwnedFd>, Vec<String>) {
        let conn = match Connection::system() {
            Ok(c) => c,
            Err(e) => return (None, Vec::new(), vec![format!("system bus: {e}")]),
        };
        let proxy = match Proxy::new(&conn, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager") {
            Ok(p) => p,
            Err(e) => return (None, Vec::new(), vec![format!("logind: {e}")]),
        };
        let mut locks = Vec::new();
        let mut errors = Vec::new();
        for what in ["idle", "sleep"] {
            match proxy.call::<_, _, OwnedFd>("Inhibit", &(what, "War Room", "Keep screen awake", "block")) {
                Ok(fd) => locks.push(fd),
                Err(e) => errors.push(format!("logind {what}: {e}")),
            }
        }
        (Some(conn), locks, errors)
    }

    impl Hold {
        pub fn acquire() -> Result<(Self, super::Outcome), String> {
            let mut problems = Vec::new();
            let screensaver = match screensaver_inhibit() {
                Ok(s) => Some(s),
                Err(e) => {
                    problems.push(e);
                    None
                }
            };
            let (logind, locks, errors) = logind_inhibit();
            problems.extend(errors);
            if screensaver.is_none() && locks.is_empty() {
                return Err(problems.join("; "));
            }
            let outcome = if problems.is_empty() { super::Outcome::Held } else { super::Outcome::Partial(problems.join("; ")) };
            Ok((Hold { screensaver, _logind: logind, _locks: locks }, outcome))
        }

        pub fn release(mut self) {
            if let Some((conn, cookie)) = self.screensaver.take() {
                if let Ok(proxy) = screensaver_proxy(&conn) {
                    let _ = proxy.call::<_, _, ()>("UnInhibit", &(cookie,));
                }
            }
            self._locks.clear();
            self._logind = None;
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod imp {
    pub struct Hold;
    impl Hold {
        pub fn acquire() -> Result<(Self, super::Outcome), String> {
            Err("not supported on this system".into())
        }
        pub fn release(self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turning_it_off_when_nothing_is_held_is_harmless() {
        assert_eq!(set(false), Outcome::Held);
        release();
    }
}
