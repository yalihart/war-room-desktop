//! Motion policy: what the OS asks for, and the flood guard. The rule that combines
//! them with the user's setting lives in `Tokens.reduce-motion` / `Tokens.alert-still`; this module
//! only produces the two inputs. Motion never delays ingest or sound: nothing here is on the alert
//! path, and a missed detection simply leaves animations on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Five alerts inside this window start a flood.
const FLOOD_ALERTS: usize = 5;
const FLOOD_WINDOW_MS: i64 = 1_000;
/// Motion comes back after this long with no new alert.
const FLOOD_QUIET_MS: i64 = 2_000;

/// "5 alerts in 1 s pauses alert-path motion; it resumes after 2 s of quiet."
#[derive(Default)]
pub struct FloodGuard {
    acted: u64,
    stamps: VecDeque<i64>,
    last_alert_ms: i64,
    on: bool,
}

impl FloodGuard {
    /// `acted` is the pipeline's running count of alerts it acted on. Called every UI tick.
    pub fn update(&mut self, acted: u64, now_ms: i64) -> bool {
        let new = acted.saturating_sub(self.acted);
        self.acted = acted;
        if new > 0 {
            // a burst is counted as it arrived: at most a handful of stamps are ever needed
            for _ in 0..new.min(FLOOD_ALERTS as u64 * 2) {
                self.stamps.push_back(now_ms);
            }
            self.last_alert_ms = now_ms;
        }
        while self.stamps.front().is_some_and(|t| now_ms - t > FLOOD_WINDOW_MS) {
            self.stamps.pop_front();
        }
        if self.stamps.len() >= FLOOD_ALERTS {
            self.on = true;
        } else if self.on && now_ms - self.last_alert_ms >= FLOOD_QUIET_MS {
            self.on = false;
            self.stamps.clear();
        }
        self.on
    }
}

/// The OS "reduce motion" setting. Windows: animations switched off in Settings (SPI_GETCLIENTAREAANIMATION).
/// macOS: Accessibility > Display > Reduce motion. GNOME: `enable-animations`. KDE: animation speed 0.
/// `WARROOM_REDUCE_MOTION=1` forces it on (for tests and kiosks).
pub fn os_reduce_motion() -> bool {
    if std::env::var("WARROOM_REDUCE_MOTION").map(|v| v == "1").unwrap_or(false) {
        return true;
    }
    imp::read()
}

#[cfg(windows)]
mod imp {
    pub fn read() -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};
        let mut on = windows::core::BOOL(1);
        // SAFETY: the out parameter is a BOOL that lives for the call, as the API requires.
        let ok = unsafe {
            SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut _ as *mut core::ffi::c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
        };
        ok.is_ok() && !on.as_bool()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub fn read() -> bool {
        std::process::Command::new("defaults")
            .args(["read", "com.apple.universalaccess", "reduceMotion"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
            .unwrap_or(false)
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use std::process::Command;

    fn out(cmd: &str, args: &[&str]) -> Option<String> {
        let o = Command::new(cmd).args(args).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    pub fn read() -> bool {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
        if desktop.contains("kde") {
            for tool in ["kreadconfig6", "kreadconfig5"] {
                if let Some(v) = out(tool, &["--file", "kdeglobals", "--group", "KDE", "--key", "AnimationDurationFactor"]) {
                    return v.parse::<f64>().map(|f| f == 0.0).unwrap_or(false);
                }
            }
            return false;
        }
        out("gsettings", &["get", "org.gnome.desktop.interface", "enable-animations"]).is_some_and(|v| v == "false")
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn read() -> bool {
        false
    }
}

/// Re-read the OS setting every few seconds on a thread of its own (the read can spawn a process),
/// so a change in the system settings applies without a restart and never blocks the UI.
pub fn watch_os() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(os_reduce_motion()));
    let shared = flag.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(5));
        shared.store(os_reduce_motion(), Ordering::Relaxed);
    });
    flag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_alerts_in_a_second_start_a_flood_and_two_quiet_seconds_end_it() {
        let mut g = FloodGuard::default();
        assert!(!g.update(1, 0));
        assert!(!g.update(4, 200)); // 4 within 1 s
        assert!(g.update(5, 400)); // the fifth
        assert!(g.update(5, 1_800)); // quiet 1.4 s: still paused
        assert!(!g.update(5, 2_500)); // quiet 2.1 s: resumes
    }

    #[test]
    fn a_slow_trickle_never_starts_one() {
        let mut g = FloodGuard::default();
        for i in 0..20u64 {
            assert!(!g.update(i + 1, i as i64 * 400));
        }
    }

    #[test]
    fn one_big_burst_counts_and_new_alerts_keep_the_pause_going() {
        let mut g = FloodGuard::default();
        assert!(g.update(100, 0));
        assert!(g.update(101, 1_900)); // an alert at 1.9 s restarts the quiet clock
        assert!(g.update(101, 3_000));
        assert!(!g.update(101, 4_000));
    }
}
