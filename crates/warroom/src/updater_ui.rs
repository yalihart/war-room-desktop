//! The updater inside the app: start-up swap and rollback, the About row, and the restart.
//!
//! Nothing here sits on the alert path. The updater runs on its own low-priority thread; this file only reads its
//! snapshot every half second and sends it small commands from button clicks.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Datelike, Local, TimeZone};
use slint::{ComponentHandle, Timer, TimerMode};
use warroom_core::{tr, Lang};
use warroom_update::controller::{Config, Env, Fail, Phase, Snapshot, Updater};
use warroom_update::install::{self, Applied, Boot, Layout};
use warroom_update::state;
use warroom_update::version::Version;

use crate::runtime::ViewState;
use crate::AppWindow;

/// Set once the main window has been shown: the new version is then kept.
static CONFIRMED: AtomicBool = AtomicBool::new(false);
/// `>= 0` once a restart was asked for: the page to reopen on.
static RESTART_PAGE: AtomicI32 = AtomicI32::new(-1);
const RESUME_ENV: &str = "WARROOM_RESUME_PAGE";

fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version { major: 0, minor: 0, patch: 0, pre: vec![] })
}

fn note_install_failure(dir: &Path, rejected: Option<String>) {
    let mut s = state::load(dir);
    s.failure = Some("install".into());
    if rejected.is_some() {
        s.rejected = rejected;
    }
    state::save(dir, &s);
}

pub struct Early {
    /// The page the previous run was on, when this start is an update restart.
    pub resume_page: Option<i32>,
}

/// First thing in `run`: swap in a staged update (and start it), keep an eye on a fresh one, roll back a bad one.
/// May re-launch the executable and exit; then it does not return.
pub fn early(data: &Path) -> Early {
    let resume_page = std::env::var(RESUME_ENV).ok().and_then(|v| v.parse::<i32>().ok());
    std::env::remove_var(RESUME_ENV);
    let Ok(exe) = std::env::current_exe().map(|e| install::install_exe(&e)) else { return Early { resume_page } };
    let dir = data.join("updates");
    let layout = Layout::new(&dir);
    let current = current_version();
    match install::apply(&layout, &exe, &current, now_s()) {
        Applied::Nothing => {}
        Applied::Failed => {
            eprintln!("[update] the swap failed; the current version stays");
            note_install_failure(&dir, None);
        }
        Applied::Swapped { from, to } => {
            eprintln!("[update] swapped {from} -> {to}; starting the new version and watching it");
            supervise_and_exit(&layout, &dir, &exe, resume_page);
        }
    }
    match install::boot_check(&layout, &exe, &current) {
        Boot::Normal | Boot::Stuck => {}
        Boot::RolledBack => {
            eprintln!("[update] the new version did not start; the previous one is back");
            note_install_failure(&dir, None);
            relaunch_and_exit(&exe, resume_page);
        }
        Boot::Watch => {
            if std::env::var_os("WARROOM_SUPERVISED").is_some() {
                // The previous version is watching from outside: it kills and rolls back a hang or a crash.
                return Early { resume_page };
            }
            // 30 s to reach the main window; a hang before that rolls back from this separate thread.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(install::WATCHDOG_S));
                if !CONFIRMED.load(Ordering::SeqCst) {
                    eprintln!("[update] no main window after {} s: rolling back", install::WATCHDOG_S);
                    let bad = install::unconfirmed_version(&Layout::new(&dir));
                    if install::rollback(&Layout::new(&dir), &exe).is_ok() {
                        note_install_failure(&dir, bad);
                        relaunch_and_exit(&exe, resume_page);
                    }
                }
            });
        }
    }
    Early { resume_page }
}

/// The old code starts the new version and stays up to 30 s to see it confirm; a crash or hang before that is rolled back.
fn supervise_and_exit(layout: &Layout, dir: &Path, exe: &Path, page: Option<i32>) -> ! {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let env: Vec<(&str, String)> = page.map(|p| vec![(RESUME_ENV, p.to_string())]).unwrap_or_default();
    crate::release_instance_lock();
    match install::supervise(layout, exe, &args, &env, Duration::from_secs(install::WATCHDOG_S)) {
        Ok(Some(bad)) => {
            eprintln!("[update] version {bad} did not reach the main window (within {} s): rolled back", install::WATCHDOG_S);
            note_install_failure(dir, Some(bad));
            relaunch_and_exit(exe, page);
        }
        Ok(None) => std::process::exit(0),
        Err(e) => {
            eprintln!("[update] could not start the new version: {e}");
            if install::rollback(layout, exe).is_ok() {
                note_install_failure(dir, None);
            }
            relaunch_and_exit(exe, page);
        }
    }
}

fn relaunch_and_exit(exe: &Path, page: Option<i32>) -> ! {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let env: Vec<(&str, String)> = page.map(|p| vec![(RESUME_ENV, p.to_string())]).unwrap_or_default();
    // The macOS bundle is started as the bundle's executable, which is what `current_exe` already is.
    let _ = install::relaunch(exe, &args, &env);
    std::process::exit(0);
}

/// Called by `run` after the event loop ended: if the updater asked for a restart, start again now.
pub fn relaunch_if_requested() {
    let page = RESTART_PAGE.load(Ordering::SeqCst);
    if page < 0 {
        return;
    }
    if let Ok(exe) = std::env::current_exe().map(|e| install::install_exe(&e)) {
        // The database and sockets of this process are closing; give them a moment before the new one opens them.
        std::thread::sleep(Duration::from_millis(300));
        crate::release_instance_lock();
        relaunch_and_exit(&exe, Some(page));
    }
}

/// Anything on the board that is not over: an active, pre-alert or still-in-window alert, a nationwide overlay, or a card.
/// "Event over" (all-clear received) does not count. When in doubt this says yes.
pub fn alert_blocks_restart(state: &ViewState, now_ms: i64) -> bool {
    state.nationwide.as_ref().is_some_and(|n| n.until_ms > now_ms)
        || state.active.iter().any(|c| c.cleared_at_ms.is_none())
        || !state.popups.is_empty()
}

struct AppEnv {
    view: Option<Arc<Mutex<ViewState>>>,
    ui: slint::Weak<AppWindow>,
}

impl Env for AppEnv {
    fn alert_active(&self) -> bool {
        let Some(view) = &self.view else { return false };
        let now_ms = now_s() * 1000;
        // A plain lock: the worker holds nothing else and keeps this one for a few microseconds, so it cannot hold up
        // the alert path; and a try-lock that fails on a busy UI tick would keep resetting the 60 s quiet period.
        match view.lock() {
            Ok(s) => alert_blocks_restart(&s, now_ms),
            Err(p) => alert_blocks_restart(&p.into_inner(), now_ms),
        }
    }
    fn restart(&self) {
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let page = ui.upgrade().map(|u| u.get_page()).unwrap_or(0).max(0);
            RESTART_PAGE.store(page, Ordering::SeqCst);
            let _ = slint::quit_event_loop();
        });
    }
}

/// What the row shows. Plain data so the mapping from a snapshot is testable.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RowView {
    pub state: i32,
    pub line: String,
    pub sub: String,
    pub percent: f32,
    pub action: String,
    pub limit: String,
    pub defer: String,
    pub undefer: String,
    pub label: String,
    pub auto_label: String,
    pub auto_note: String,
}

fn when_text(lang: Lang, at: i64, now: i64) -> String {
    let (Some(t), Some(n)) = (Local.timestamp_opt(at, 0).single(), Local.timestamp_opt(now, 0).single()) else { return String::new() };
    let time = t.format("%H:%M").to_string();
    let days = (n.date_naive() - t.date_naive()).num_days();
    match days {
        0 => tr(lang, "upd.today").replace("{time}", &time),
        1 => tr(lang, "upd.yesterday").replace("{time}", &time),
        _ => format!("{:02}.{:02}.{}, {}", t.day(), t.month(), t.year(), time),
    }
}

pub fn row_view(s: &Snapshot, lang: Lang, auto: bool, now: i64) -> RowView {
    let mut v = RowView {
        label: tr(lang, "upd.label"),
        auto_label: tr(lang, "upd.auto"),
        auto_note: tr(lang, if auto { "upd.auto_on" } else { "upd.auto_off" }),
        undefer: tr(lang, "upd.cancel_restart"),
        ..RowView::default()
    };
    let latest = s.latest.clone().unwrap_or_default();
    match s.phase {
        Phase::Idle => {
            v.state = 0;
            v.line = tr(lang, "upd.uptodate").replace("{v}", &s.current);
            if let Some(at) = s.last_checked {
                v.sub = tr(lang, "upd.checked").replace("{when}", &when_text(lang, at, now));
            }
            v.action = tr(lang, "upd.check_now");
        }
        Phase::Checking => {
            v.state = 1;
            v.line = tr(lang, "upd.checking");
        }
        Phase::Downloading => {
            v.state = 2;
            v.percent = f32::from(s.percent);
            v.line = tr(lang, "upd.downloading").replace("{v}", &latest).replace("{p}", &s.percent.to_string());
            v.sub = tr(lang, "upd.alerts_safe");
        }
        Phase::Available => {
            v.state = 5;
            v.line = tr(lang, "upd.available").replace("{v}", &latest);
            v.action = tr(lang, "upd.install");
        }
        Phase::Ready => {
            v.state = 3;
            v.line = tr(lang, "upd.ready");
            v.sub = tr(lang, "upd.ready_sub").replace("{v}", &latest);
            v.action = tr(lang, "upd.restart_now");
            if s.deferred {
                v.defer = tr(lang, "upd.deferred");
            }
        }
        Phase::Failed(why) => {
            v.state = 4;
            let key = match why {
                Fail::Offline => "upd.why_net",
                Fail::Disk => "upd.why_disk",
                Fail::Corrupt => "upd.why_bad",
                Fail::Install => "upd.why_install",
            };
            v.line = tr(lang, "upd.failed").replace("{why}", &tr(lang, key));
            v.sub = tr(lang, "upd.failed_sub");
            v.action = tr(lang, "upd.retry");
        }
    }
    // The rate-limit note sits with the last good state, and only while it still applies.
    if let Some(until) = s.limited_until.filter(|u| *u > now) {
        if matches!(s.phase, Phase::Idle | Phase::Available) {
            let minutes = ((until - now + 59) / 60).max(1);
            v.limit = tr(lang, "upd.limited").replace("{n}", &minutes.to_string());
        }
    }
    v
}

fn apply_row(ui: &AppWindow, v: &RowView) {
    ui.set_upd_state(v.state);
    ui.set_upd_line(v.line.as_str().into());
    ui.set_upd_sub(v.sub.as_str().into());
    ui.set_upd_percent(v.percent);
    ui.set_upd_action(v.action.as_str().into());
    ui.set_upd_limit(v.limit.as_str().into());
    ui.set_upd_defer(v.defer.as_str().into());
    ui.set_upd_undefer(v.undefer.as_str().into());
    ui.set_upd_label(v.label.as_str().into());
    ui.set_upd_auto_label(v.auto_label.as_str().into());
    ui.set_upd_auto_note(v.auto_note.as_str().into());
}

/// Start the updater and keep the row current. The returned timer must live as long as the window.
pub fn wire(
    ui: &AppWindow,
    data: &Path,
    lang: Rc<RefCell<Lang>>,
    auto: bool,
    view: Option<Arc<Mutex<ViewState>>>,
) -> Timer {
    let exe = std::env::current_exe().unwrap_or_default();
    let cfg = Config::production(current_version(), data.join("updates"), exe, auto);
    let env: Arc<dyn Env> = Arc::new(AppEnv { view: view.clone(), ui: ui.as_weak() });
    let updater = Rc::new(Updater::start(cfg, env));

    let u = updater.clone();
    ui.on_upd_action_clicked(move || match u.snapshot().phase {
        Phase::Idle => u.check_now(),
        Phase::Failed(_) => u.retry(),
        Phase::Available => u.install(),
        Phase::Ready => u.restart_now(),
        Phase::Checking | Phase::Downloading => {}
    });
    let u = updater.clone();
    ui.on_upd_undefer_clicked(move || u.cancel_restart());
    let auto_now = Rc::new(std::cell::Cell::new(auto));
    let (u, flag) = (updater.clone(), auto_now.clone());
    ui.on_upd_auto_toggled(move |on| {
        flag.set(on);
        u.set_auto(on);
    });

    let weak = ui.as_weak();
    let last = RefCell::new(RowView::default());
    let feed_told = std::cell::Cell::new(false);
    let layout = Layout::new(data.join("updates"));
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let Some(ui) = weak.upgrade() else { return };
        // The first tick of the running event loop means the main window is up: the new version stays.
        if !CONFIRMED.swap(true, Ordering::SeqCst) {
            install::confirm(&layout);
        }
        if !feed_told.get() {
            if let Some(v) = &view {
                if v.lock().map(|s| s.conn == 3).unwrap_or(false) {
                    feed_told.set(true);
                    updater.feed_connected();
                }
            }
        }
        let v = row_view(&updater.snapshot(), *lang.borrow(), auto_now.get(), now_s());
        if *last.borrow() != v {
            apply_row(&ui, &v);
            *last.borrow_mut() = v;
        }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ViewState;
    use warroom_core::{ActiveBoard, Alert, AppSettings, City, ThreatKind};

    fn snap(phase: Phase) -> Snapshot {
        Snapshot {
            phase,
            current: "2.4.0".into(),
            latest: Some("2.5.0".into()),
            percent: 42,
            last_checked: None,
            deferred: false,
            limited_until: None,
            configured: true,
            rev: 1,
        }
    }

    #[test]
    fn every_state_has_the_spec_strings_in_hebrew() {
        let now = 1_800_000_000;
        let he = |p| row_view(&snap(p), Lang::He, true, now);
        assert_eq!(he(Phase::Idle).line, "חמ\u{5f4}ל מעודכן · גרסה 2.4.0");
        assert_eq!(he(Phase::Idle).action, "בדיקה עכשיו");
        assert_eq!(he(Phase::Checking).line, "בודק אם יש עדכון…");
        assert_eq!(he(Phase::Checking).action, "");
        let d = he(Phase::Downloading);
        assert_eq!((d.line.as_str(), d.sub.as_str(), d.percent), ("מוריד את גרסה 2.5.0 · 42%", "ההתרעות לא מושפעות מההורדה.", 42.0));
        assert_eq!(he(Phase::Available).line, "יש עדכון: גרסה 2.5.0");
        assert_eq!(he(Phase::Available).action, "הורדה והתקנה");
        let r = he(Phase::Ready);
        assert_eq!((r.line.as_str(), r.sub.as_str(), r.action.as_str()), ("עדכון מוכן, יותקן בהפעלה מחדש", "גרסה 2.5.0. ההפעלה מחדש לוקחת כמה שניות.", "הפעלה מחדש עכשיו"));
        let f = he(Phase::Failed(Fail::Install));
        assert_eq!(f.line, "העדכון לא הצליח: לא הצלחנו להתקין את העדכון. הפעילו מחדש את המחשב ונסו שוב.");
        assert_eq!((f.sub.as_str(), f.action.as_str()), ("הגרסה הנוכחית ממשיכה לעבוד.", "ניסיון נוסף"));
        assert!(he(Phase::Failed(Fail::Disk)).line.contains("פנו כ־200MB"));
        assert!(he(Phase::Failed(Fail::Offline)).line.contains("אין חיבור לאינטרנט"));
        assert!(he(Phase::Failed(Fail::Corrupt)).line.contains("הקובץ שהורד פגום"));
    }

    #[test]
    fn deferred_restart_shows_its_note_and_the_helper_text_follows_the_toggle() {
        let mut s = snap(Phase::Ready);
        s.deferred = true;
        let v = row_view(&s, Lang::En, true, 0);
        assert_eq!(v.defer, "An alert is active, so we'll restart as soon as it ends.");
        assert_eq!(v.undefer, "Cancel restart");
        assert!(v.auto_note.starts_with("Checks at start-up, then about every 6 hours, and downloads in the background"));
        let off = row_view(&snap(Phase::Available), Lang::He, false, 0);
        assert_eq!(off.auto_note, "בודקים בהפעלה ואז בערך כל 6 שעות, ומציגים כאן אם יש עדכון, בלי להוריד.");
        assert_eq!(off.auto_label, "עדכונים אוטומטיים");
    }

    #[test]
    fn the_rate_limit_note_counts_minutes_and_goes_away() {
        let mut s = snap(Phase::Idle);
        s.limited_until = Some(1000 + 125);
        assert_eq!(row_view(&s, Lang::En, true, 1000).limit, "Too many checks from this network. We'll try again in 3 minutes.");
        assert_eq!(row_view(&s, Lang::He, true, 1000).limit, "יותר מדי בדיקות מהרשת הזו. ננסה שוב בעוד 3 דקות.");
        assert_eq!(row_view(&s, Lang::En, true, 1125).limit, "");
        // never over a failed or downloading row
        s.phase = Phase::Failed(Fail::Offline);
        assert_eq!(row_view(&s, Lang::En, true, 1000).limit, "");
    }

    #[test]
    fn last_checked_is_labelled_with_a_relative_day_and_a_24h_time() {
        let now = Local.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap().timestamp();
        let at = Local.with_ymd_and_hms(2026, 11, 30, 9, 14, 0).unwrap().timestamp();
        let mut s = snap(Phase::Idle);
        s.last_checked = Some(at);
        assert_eq!(row_view(&s, Lang::He, true, now).sub, "נבדק לאחרונה: היום, 09:14");
        assert_eq!(row_view(&s, Lang::En, true, now).sub, "Last checked: today, 09:14");
        let y = Local.with_ymd_and_hms(2026, 11, 29, 21, 5, 0).unwrap().timestamp();
        s.last_checked = Some(y);
        assert_eq!(row_view(&s, Lang::En, true, now).sub, "Last checked: yesterday, 21:05");
    }

    fn city(id: i64) -> City {
        City { id, he: format!("ע{id}"), en: format!("C{id}"), ar: String::new(), ru: String::new(), es: String::new(), area: 1, countdown: 45, lat: 31.0, lng: 35.0 }
    }
    fn alert(receipt: i64) -> Alert {
        Alert {
            id: format!("a{receipt}"),
            notification_id: None,
            time_ms: receipt,
            receipt_ms: receipt,
            threat: ThreatKind::RedAlert,
            feed_id: ThreatKind::RedAlert.feed_id(),
            city_names_he: vec!["ע1".into()],
            cities: vec![city(1)],
            is_drill: false,
            is_nationwide: false,
            system_text: None,
            priority: ThreatKind::RedAlert.base_severity(),
            matched_rule_id: None,
        }
    }

    #[test]
    fn an_alert_on_the_board_blocks_a_restart_until_it_is_over() {
        let mut v = ViewState::new(true, &AppSettings::default());
        assert!(!alert_blocks_restart(&v, 1_000));
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(1_000));
        v.active = board.cities().cloned().collect();
        assert!(alert_blocks_restart(&v, 1_000), "active");
        assert!(alert_blocks_restart(&v, 1_000 + 120_000), "past its window but no all-clear yet: still counts");
        v.active[0].cleared_at_ms = Some(2_000);
        assert!(!alert_blocks_restart(&v, 3_000), "event over");
    }
}
