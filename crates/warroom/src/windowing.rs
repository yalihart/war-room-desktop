//! Where the window sits: remembered between runs, per monitor, and never left on a monitor that is gone.
//!
//! The pure part (`place`, `on_any`) decides; the glue reads the monitors and moves the real window through winit.
//! Everything is in physical px of the virtual desktop, the unit the OS reports monitors in.
//!
//! * The last position, size, maximized / fullscreen state and monitor are saved to `window.json`.
//! * At start the window opens on the monitor chosen in Settings, else where it was, else on the primary monitor.
//!   A saved position that is on no monitor any more (a monitor was unplugged, the layout changed) is not used.
//! * While running, a window that ends up on no monitor (its monitor was unplugged) comes back to the primary one.
//! * Wall mode: the map alone, fullscreen, on a chosen monitor.
//! * One copy only: a second start asks the first to show itself and exits (`Instance`).

use std::path::{Path, PathBuf};

/// One monitor as the OS reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mon {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub primary: bool,
}

impl Mon {
    fn holds(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w as i32 && py < self.y + self.h as i32
    }
}

/// What is remembered about the window (`window.json`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub maximized: bool,
    pub fullscreen: bool,
    /// The name of the monitor it was on.
    pub monitor: String,
}

/// Where to put the window, and on which monitor (an index into the list given to `place`).
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub maximized: bool,
    pub fullscreen: bool,
    pub monitor: usize,
}

/// The smallest window that is restored; a saved size below it is treated as no size.
const MIN_W: u32 = 480;
const MIN_H: u32 = 360;

/// The point that must be on a monitor for the window to be reachable: the middle of its title bar.
fn grip(x: i32, y: i32, w: u32) -> (i32, i32) {
    (x + w as i32 / 2, y + 16)
}

/// Whether a window at (x, y) of width `w` can be reached on some monitor.
pub fn on_any(mons: &[Mon], x: i32, y: i32, w: u32) -> bool {
    let (gx, gy) = grip(x, y, w);
    mons.iter().any(|m| m.holds(gx, gy))
}

/// Decide where the window opens. `want` is the monitor chosen in Settings ("" = where it was). None when there is
/// nothing to do (no monitors known, or nothing saved and nothing chosen: the OS places the window).
pub fn place(saved: Option<&Saved>, want: &str, mons: &[Mon]) -> Option<Placement> {
    if mons.is_empty() {
        return None;
    }
    let by_name = |name: &str| (!name.is_empty()).then(|| mons.iter().position(|m| m.name == name)).flatten();
    let primary = mons.iter().position(|m| m.primary).unwrap_or(0);
    let chosen = by_name(want);
    let saved = saved.filter(|s| s.w >= MIN_W && s.h >= MIN_H);
    if chosen.is_none() && saved.is_none() {
        return None;
    }
    let (state_max, state_full) = saved.map(|s| (s.maximized, s.fullscreen)).unwrap_or((false, false));
    // the saved rectangle is used as it is when it is reachable, and on the chosen monitor when one is chosen
    if let Some(s) = saved {
        let (gx, gy) = grip(s.x, s.y, s.w);
        if let Some(i) = mons.iter().position(|m| m.holds(gx, gy)) {
            if chosen.is_none_or(|c| c == i) {
                let m = &mons[i];
                return Some(Placement { x: s.x, y: s.y, w: s.w.min(m.w), h: s.h.min(m.h), maximized: s.maximized, fullscreen: s.fullscreen, monitor: i });
            }
        }
    }
    // else: centred on the chosen monitor, the one it was on (by name), or the primary one
    let i = chosen.or_else(|| saved.and_then(|s| by_name(&s.monitor))).unwrap_or(primary);
    let m = &mons[i];
    let fit = |want: u32, room: u32| want.min(room * 9 / 10).max(MIN_W.min(room));
    let (w, h) = match saved {
        Some(s) => (fit(s.w, m.w), fit(s.h, m.h)),
        None => (fit(1280, m.w), fit(820, m.h)),
    };
    Some(Placement { x: m.x + (m.w as i32 - w as i32) / 2, y: m.y + (m.h as i32 - h as i32) / 2, w, h, maximized: state_max, fullscreen: state_full, monitor: i })
}

/// "1: DELL U2720Q (2560 × 1440)": how a monitor is listed in Settings. The number is its place in the OS list.
pub fn label(i: usize, m: &Mon) -> String {
    let name = m.name.trim_start_matches(r"\\.\").trim();
    if name.is_empty() {
        format!("{}: {} \u{d7} {}", i + 1, m.w, m.h)
    } else {
        format!("{}: {} ({} \u{d7} {})", i + 1, name, m.w, m.h)
    }
}

pub fn load(data: &Path) -> Option<Saved> {
    load_from(&file(data))
}

pub fn save(data: &Path, s: &Saved) {
    save_to(&file(data), s)
}

/// The same, for another window's file (the news window).
pub fn load_from(path: &Path) -> Option<Saved> {
    let v: serde_json::Value = serde_json::from_slice(&crate::safety::read_json(path)?).ok()?;
    let n = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
    Some(Saved {
        x: n("x") as i32,
        y: n("y") as i32,
        w: n("w").clamp(0, 100_000) as u32,
        h: n("h").clamp(0, 100_000) as u32,
        maximized: b("maximized"),
        fullscreen: b("fullscreen"),
        monitor: v.get("monitor").and_then(|x| x.as_str()).unwrap_or("").to_string(),
    })
}

pub fn save_to(path: &Path, s: &Saved) {
    let v = serde_json::json!({ "x": s.x, "y": s.y, "w": s.w, "h": s.h, "maximized": s.maximized, "fullscreen": s.fullscreen, "monitor": s.monitor });
    let _ = crate::safety::write_atomic(path, &serde_json::to_vec_pretty(&v).unwrap_or_default());
}

fn file(data: &Path) -> PathBuf {
    data.join("window.json")
}

// ------------------------------------------------------------------ the real window (winit)

use slint::winit_030::winit;
use slint::winit_030::WinitWindowAccessor;

/// The monitors now, in the OS's order.
pub fn monitors(window: &slint::Window) -> Vec<Mon> {
    // The windowing library panics ("Invalid monitor handle") when a monitor goes away between listing it and
    // reading it (a display falling asleep, a cable, the session locking). That must never take the program down:
    // the call is guarded and an empty list means "ask again next time".
    crate::safety::guarded(|| monitors_now(window)).unwrap_or_default()
}

fn monitors_now(window: &slint::Window) -> Vec<Mon> {
    window
        .with_winit_window(|w| {
            let primary = w.primary_monitor();
            w.available_monitors()
                .map(|m| Mon {
                    name: m.name().unwrap_or_default(),
                    x: m.position().x,
                    y: m.position().y,
                    w: m.size().width,
                    h: m.size().height,
                    primary: primary.as_ref().is_some_and(|p| p == &m),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What to remember about the window now. None while it is minimized (the OS reports a parking position then) or
/// in wall mode (that is not the operator's layout).
pub fn capture(window: &slint::Window, mons: &[Mon]) -> Option<Saved> {
    crate::safety::guarded(|| capture_now(window, mons)).flatten()
}

fn capture_now(window: &slint::Window, mons: &[Mon]) -> Option<Saved> {
    window
        .with_winit_window(|w| {
            if w.is_minimized().unwrap_or(false) {
                return None;
            }
            let pos = w.outer_position().ok()?;
            let size = w.inner_size();
            let (gx, gy) = grip(pos.x, pos.y, size.width);
            let monitor = mons.iter().find(|m| m.holds(gx, gy)).map(|m| m.name.clone()).unwrap_or_default();
            Some(Saved { x: pos.x, y: pos.y, w: size.width, h: size.height, maximized: w.is_maximized(), fullscreen: w.fullscreen().is_some() || window.is_fullscreen(), monitor })
        })
        .flatten()
}

/// Move the window to a placement. Fullscreen goes through Slint (it keeps its own fullscreen state, and a
/// fullscreen set behind its back does not hold): the window is first put on the right monitor as a normal window,
/// then made fullscreen there.
pub fn apply(window: &slint::Window, p: &Placement) {
    let _ = crate::safety::guarded(|| apply_now(window, p));
}

fn apply_now(window: &slint::Window, p: &Placement) {
    if window.is_fullscreen() {
        window.set_fullscreen(false);
    }
    window.with_winit_window(|w| {
        w.set_maximized(false);
        let _ = w.request_inner_size(winit::dpi::PhysicalSize::new(p.w, p.h));
        w.set_outer_position(winit::dpi::PhysicalPosition::new(p.x, p.y));
        if p.maximized && !p.fullscreen {
            w.set_maximized(true);
        }
    });
    if p.fullscreen {
        window.set_fullscreen(true);
    }
}

/// Fullscreen on the named monitor (wall mode), or back to a window. An unknown name is the monitor it is on.
pub fn fullscreen_on(window: &slint::Window, name: &str, on: bool, mons: &[Mon]) {
    let _ = crate::safety::guarded(|| fullscreen_on_now(window, name, on, mons));
}

fn fullscreen_on_now(window: &slint::Window, name: &str, on: bool, mons: &[Mon]) {
    if !on {
        window.set_fullscreen(false);
        return;
    }
    window.set_minimized(false);
    if window.is_fullscreen() {
        window.set_fullscreen(false);
    }
    // a normal window in the middle of that monitor first: fullscreen takes the monitor the window is on
    if let Some(m) = mons.iter().find(|m| !name.is_empty() && m.name == name) {
        let (w, h) = (m.w * 6 / 10, m.h * 6 / 10);
        window.with_winit_window(|win| {
            win.set_maximized(false);
            let _ = win.request_inner_size(winit::dpi::PhysicalSize::new(w, h));
            win.set_outer_position(winit::dpi::PhysicalPosition::new(m.x + (m.w as i32 - w as i32) / 2, m.y + (m.h as i32 - h as i32) / 2));
        });
    }
    window.set_fullscreen(true);
}

// ------------------------------------------------------------------ one copy only

/// The running copy holds a lock on `<data>/warroom.lock`. A second start cannot take it: it leaves a request to
/// show the window (`show.request`) and exits, and the first copy, which looks for that file, comes to the front.
pub struct Instance {
    _lock: std::fs::File,
    request: PathBuf,
}

impl Instance {
    /// Take the lock, waiting up to `wait` for a copy that is just ending (a restart after an update or a crash).
    /// None: another copy is running, and it has been asked to show itself.
    pub fn acquire(data: &Path, wait: std::time::Duration) -> Option<Self> {
        let _ = std::fs::create_dir_all(data);
        let request = data.join("show.request");
        let end = std::time::Instant::now() + wait;
        loop {
            if let Ok(f) = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(data.join("warroom.lock")) {
                if f.try_lock().is_ok() {
                    let _ = std::fs::remove_file(&request);
                    return Some(Self { _lock: f, request });
                }
            }
            if std::time::Instant::now() >= end {
                let _ = std::fs::write(&request, b"show");
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }

    /// Give up the single-copy lock before this process starts the next copy and waits for it (the update
    /// supervisor). The lock file closes on exit anyway, but a supervisor stays alive while the new copy starts, and
    /// the new copy would otherwise find the lock taken, ask the old copy to show itself, and exit.
    pub fn release(self) {
        let _ = self._lock.unlock();
    }

    /// True once when another start asked for the window.
    pub fn show_requested(&self) -> bool {
        self.request.exists() && std::fs::remove_file(&self.request).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mons() -> Vec<Mon> {
        vec![
            Mon { name: "A".into(), x: 0, y: 0, w: 1920, h: 1080, primary: true },
            Mon { name: "B".into(), x: 1920, y: 0, w: 2560, h: 1440, primary: false },
            Mon { name: "C".into(), x: -1280, y: 56, w: 1280, h: 1024, primary: false },
        ]
    }

    fn saved(x: i32, y: i32, monitor: &str) -> Saved {
        Saved { x, y, w: 1300, h: 840, maximized: false, fullscreen: false, monitor: monitor.into() }
    }

    #[test]
    fn the_window_opens_where_it_was_when_that_place_still_exists() {
        let p = place(Some(&saved(2200, 100, "B")), "", &mons()).unwrap();
        assert_eq!((p.x, p.y, p.w, p.h, p.monitor), (2200, 100, 1300, 840, 1));
        // on the monitor to the left (negative coordinates)
        let p = place(Some(&saved(-1200, 100, "C")), "", &mons()).unwrap();
        assert_eq!((p.x, p.monitor), (-1200, 2));
        // maximized and fullscreen come back
        let mut s = saved(2200, 100, "B");
        s.maximized = true;
        s.fullscreen = true;
        let p = place(Some(&s), "", &mons()).unwrap();
        assert!(p.maximized && p.fullscreen);
    }

    #[test]
    fn a_window_whose_monitor_is_gone_comes_back_on_a_monitor_that_exists() {
        // monitor B was unplugged: the saved place is on no monitor
        let two = vec![mons()[0].clone(), mons()[2].clone()];
        let p = place(Some(&saved(2200, 100, "B")), "", &two).unwrap();
        assert_eq!(p.monitor, 0, "the primary monitor");
        assert!(on_any(&two, p.x, p.y, p.w), "reachable: {p:?}");
        assert!(p.x >= 0 && p.x + p.w as i32 <= 1920 && p.y >= 0 && p.y + p.h as i32 <= 1080, "inside it: {p:?}");
        // the layout changed but the monitor is still there under its name: it opens on that one
        let moved = vec![mons()[0].clone(), Mon { name: "B".into(), x: 0, y: -1440, w: 2560, h: 1440, primary: false }];
        let p = place(Some(&saved(2200, 100, "B")), "", &moved).unwrap();
        assert_eq!(p.monitor, 1);
        assert!(on_any(&moved, p.x, p.y, p.w));
        // a window bigger than the monitor it lands on is cut to it
        let small = vec![Mon { name: "S".into(), x: 0, y: 0, w: 1024, h: 600, primary: true }];
        let p = place(Some(&saved(2200, 100, "B")), "", &small).unwrap();
        assert!(p.w <= 1024 && p.h <= 600, "{p:?}");
    }

    #[test]
    fn the_monitor_chosen_in_settings_wins_and_nothing_saved_and_nothing_chosen_leaves_it_to_the_os() {
        assert_eq!(place(None, "", &mons()), None);
        assert_eq!(place(Some(&saved(100, 100, "A")), "", &[]), None, "no monitor list: leave it");
        // chosen B, saved on A: it opens on B, centred, with the saved size
        let p = place(Some(&saved(100, 100, "A")), "B", &mons()).unwrap();
        assert_eq!((p.monitor, p.w, p.h), (1, 1300, 840));
        assert!(on_any(&mons(), p.x, p.y, p.w));
        // chosen B, saved on B: exactly where it was
        let p = place(Some(&saved(2200, 100, "B")), "B", &mons()).unwrap();
        assert_eq!((p.x, p.y), (2200, 100));
        // a chosen monitor that is not connected is ignored
        let p = place(Some(&saved(100, 100, "A")), "Z", &mons()).unwrap();
        assert_eq!((p.x, p.monitor), (100, 0));
        // nothing saved, a monitor chosen: a default size on it
        let p = place(None, "C", &mons()).unwrap();
        assert_eq!(p.monitor, 2);
        // a saved size that is too small to be a real window is not used
        let mut tiny = saved(100, 100, "A");
        tiny.w = 10;
        assert_eq!(place(Some(&tiny), "", &mons()), None);
    }

    #[test]
    fn the_window_file_round_trips() {
        let d = std::env::temp_dir().join(format!("warroom-winfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(load(&d), None);
        let s = Saved { x: -1200, y: 40, w: 1300, h: 840, maximized: true, fullscreen: false, monitor: r"\.\DISPLAY2".into() };
        save(&d, &s);
        assert_eq!(load(&d), Some(s));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn monitors_are_listed_by_number_name_and_size() {
        assert_eq!(label(1, &mons()[1]), "2: B (2560 \u{d7} 1440)");
        assert_eq!(label(0, &Mon { name: r"\\.\DISPLAY1".into(), x: 0, y: 0, w: 1920, h: 1080, primary: true }), "1: DISPLAY1 (1920 \u{d7} 1080)");
        assert_eq!(label(0, &Mon { name: String::new(), x: 0, y: 0, w: 800, h: 600, primary: true }), "1: 800 \u{d7} 600");
    }

    #[test]
    fn only_one_copy_runs_and_the_second_asks_the_first_to_show() {
        let d = std::env::temp_dir().join(format!("warroom-instance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let first = Instance::acquire(&d, std::time::Duration::ZERO).expect("the first copy runs");
        assert!(!first.show_requested());
        assert!(Instance::acquire(&d, std::time::Duration::from_millis(200)).is_none(), "the second does not");
        assert!(first.show_requested(), "and the first is asked to show itself");
        assert!(!first.show_requested(), "once");
        drop(first);
        assert!(Instance::acquire(&d, std::time::Duration::ZERO).is_some(), "after it ends, a new copy runs");
        let _ = std::fs::remove_dir_all(&d);
    }
}
