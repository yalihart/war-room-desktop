//! Alert thread. Socket text comes in, decisions go out. A panic inside one
//! frame is caught so the next frame still runs. Audio and focus are notified
//! after the decision; they cannot block this loop.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use warroom_core::{
    FeedSource,
    Alert, AlertDraft, AlertPriority, ActiveCity, AppSettings, CityIndex, Diagnostics, EngineSettings,
    FeedGroup, FrameOutcome, HistoryRow, HistoryStats, IngestOutcome, Nationwide, Pipeline,
    PriorityRule, ThreatKind,
};
use warroom_persist::{Db, DbMode};

use crate::audio::{city_clips, AudioCmd};

pub enum Cmd {
    /// Simulator frames.
    Frame(String),
    /// Frames received from the direct feed or the relay.
    LiveFrame(String),
    Rules(Vec<PriorityRule>),
    Settings(EngineSettings),
    Ack(String),
    /// Event-over cards that must leave the queue because a live card is queued (quietly).
    DropFinished(Vec<String>),
    Clear,
    Export(PathBuf),
    Conn {
        state: u8,
        backoff_ms: u64,
        detail: String,
        source: Option<FeedSource>,
        relay_source_down: bool,
    },
    Reconnected,
    Shutdown,
}

pub struct ViewState {
    pub conn: u8,
    pub backoff_ms: u64,
    pub conn_detail: String,
    pub conn_source: Option<FeedSource>,
    pub conn_relay_source_down: bool,
    pub active: Vec<ActiveCity>,
    pub nationwide: Option<Nationwide>,
    pub feed: Vec<FeedGroup>,
    pub popups: Vec<Alert>,
    pub diag: Diagnostics,
    pub db_memory: bool,
    pub focus_gen: u64,
    pub history: Vec<HistoryRow>,
    pub stats: HistoryStats,
    pub export_note: String,
    pub log_cities: bool,
    pub file_log: bool,
    /// Generation counters. The UI timer compares them with what it last painted and skips
    /// the work for anything that did not change. Every writer below bumps the right one
    /// while it holds the lock; a missed bump would leave the screen stale, so a new writer
    /// must call `touch_board` / `touch_popups` / `touch_history`.
    pub rev: u64,
    pub popup_rev: u64,
    pub history_rev: u64,
}

impl ViewState {
    pub(crate) fn new(db_memory: bool, settings: &AppSettings) -> Self {
        Self {
            conn: 0,
            backoff_ms: 0,
            conn_detail: String::new(),
            conn_source: None,
            conn_relay_source_down: false,
            active: Vec::new(),
            nationwide: None,
            feed: Vec::new(),
            popups: Vec::new(),
            diag: Diagnostics::default(),
            db_memory,
            focus_gen: 0,
            history: Vec::new(),
            stats: HistoryStats::default(),
            export_note: String::new(),
            log_cities: settings.log_cities,
            file_log: settings.file_log,
            rev: 1,
            popup_rev: 1,
            history_rev: 1,
        }
    }

    /// Board, feed, diagnostics, connection or export note changed.
    pub fn touch_board(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    /// The popup queue changed (card added, replaced or dismissed).
    pub fn touch_popups(&mut self) {
        self.popup_rev = self.popup_rev.wrapping_add(1);
    }

    /// History rows or statistics changed.
    pub fn touch_history(&mut self) {
        self.history_rev = self.history_rev.wrapping_add(1);
    }
}

pub struct Runtime {
    pub cmd_tx: Sender<Cmd>,
    pub audio_tx: Sender<AudioCmd>,
    pub view: Arc<Mutex<ViewState>>,
}

pub fn start(
    cities: CityIndex,
    rules: Vec<PriorityRule>,
    settings: AppSettings,
    db: Db,
    sounds: Option<PathBuf>,
    log_path: PathBuf,
) -> Runtime {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (audio_tx, audio_rx) = std::sync::mpsc::channel();
    let (ext_tx, ext_rx) = std::sync::mpsc::sync_channel(32);
    let view = Arc::new(Mutex::new(ViewState::new(
        db.mode() == DbMode::Memory,
        &settings,
    )));
    crate::audio::spawn(audio_rx, sounds.clone());
    std::thread::Builder::new()
        .name("warroom-ext".into())
        .spawn(move || while ext_rx.recv().is_ok() {})
        .ok();
    let view_thread = view.clone();
    let audio_for_thread = audio_tx.clone();
    std::thread::Builder::new()
        .name("warroom-alert".into())
        .spawn(move || {
            alert_loop(
                cmd_rx,
                view_thread,
                audio_for_thread,
                ext_tx,
                cities,
                rules,
                settings.engine(),
                db,
                sounds,
                log_path,
            )
        })
        .ok();
    Runtime {
        cmd_tx,
        audio_tx,
        view,
    }
}

fn parse_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Minimum gap between two copies of the board/feed into the view. The UI only looks every
/// 120 ms, so under a flood one copy per 40 ms shows the same thing as one copy per alert,
/// without cloning every active city and re-grouping the whole feed for each of them.
/// The first change after a quiet spell is copied at once; later changes inside the gap are
/// copied together as soon as the gap is over (the loop wakes up for it).
const PUBLISH_GAP: Duration = Duration::from_millis(40);

struct Publisher {
    dirty: bool,
    last: Option<Instant>,
}

impl Publisher {
    fn new() -> Self {
        Self { dirty: false, last: None }
    }

    fn mark(&mut self) {
        self.dirty = true;
    }

    /// How long until a pending publish is due; `None` when nothing is pending.
    fn due_in(&self, now: Instant) -> Option<Duration> {
        if !self.dirty {
            return None;
        }
        Some(match self.last {
            None => Duration::ZERO,
            Some(last) => (last + PUBLISH_GAP).saturating_duration_since(now),
        })
    }

    /// Copies the pipeline into the view if a change is pending and the gap has passed.
    fn flush_if_due(&mut self, pipeline: &Pipeline, view: &Mutex<ViewState>) {
        let now = Instant::now();
        if self.due_in(now) == Some(Duration::ZERO) {
            publish(pipeline, view);
            self.dirty = false;
            self.last = Some(now);
        }
    }
}

fn alert_loop(
    rx: Receiver<Cmd>,
    view: Arc<Mutex<ViewState>>,
    audio: Sender<AudioCmd>,
    extensions: SyncSender<warroom_core::AlertSummary>,
    cities: CityIndex,
    rules: Vec<PriorityRule>,
    settings: EngineSettings,
    db: Db,
    sounds: Option<PathBuf>,
    log_path: PathBuf,
) {
    let mut pipeline = Pipeline::new(cities, rules, settings);
    let mut history_due = parse_now();
    let mut publisher = Publisher::new();
    // Whether the decision log is written and whether it names places: set when the view is made and never
    // changed, so they are read once here. (They used to be read under the view lock for every alert, before the
    // sound was sent, and the UI holds that lock through a whole sidebar rebuild.)
    let log_flags = view.lock().map(|v| (v.file_log, v.log_cities)).unwrap_or((true, false));
    loop {
        let wait = publisher
            .due_in(Instant::now())
            .map_or(Duration::from_millis(400), |due| due.min(Duration::from_millis(400)));
        let cmd = match rx.recv_timeout(wait) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = parse_now();
        if let Some(cmd) = cmd {
            let view = view.clone();
            let audio = audio.clone();
            let extensions = extensions.clone();
            let sounds = sounds.clone();
            let log_path = log_path.clone();
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match cmd {
                Cmd::Shutdown => false,
                cmd @ (Cmd::Frame(_) | Cmd::LiveFrame(_)) => {
                    let (text, live) = match cmd {
                        Cmd::LiveFrame(text) => (text, true),
                        Cmd::Frame(text) => (text, false),
                        _ => unreachable!(),
                    };
                    match warroom_core::parse_frame(&text, now) {
                        FrameOutcome::Alert(draft) => {
                            let voice = real_live_all_clear(live, &draft, &text);
                            handle_draft(
                            &mut pipeline,
                            draft,
                            now,
                            &db,
                            &view,
                            &audio,
                            &extensions,
                            &sounds,
                            &log_path,
                            &mut publisher,
                            log_flags,
                            voice,
                            )
                        }
                        FrameOutcome::Bad { reason } => {
                            pipeline.note_frame_bad(&reason);
                            publisher.mark();
                        }
                        FrameOutcome::Ignore { .. } => pipeline.note_frame_ignored(),
                    }
                    true
                }
                Cmd::Rules(rules) => {
                    pipeline.set_rules(rules);
                    true
                }
                Cmd::Settings(settings) => {
                    pipeline.set_settings(settings);
                    true
                }
                Cmd::Ack(id) => {
                    // an acknowledged alert stops a sound that repeats until acknowledged
                    let _ = audio.send(AudioCmd::Acked);
                    if let Ok(mut view) = view.lock() {
                        // One event, one card: closing the card closes every queued message of its event
                        // (the pager never shows them as pages), so none of them surfaces as "the next card".
                        let siblings = if id.is_empty() {
                            Vec::new()
                        } else {
                            let events = crate::sidebar::group_events(&view.active, parse_now(), warroom_core::Lang::En);
                            crate::sidebar::popup_siblings(&view.popups, &events, &id)
                        };
                        // the shift log: which cards this closed (the front one when no id is given)
                        let mut acked: Vec<String> = siblings.clone();
                        acked.push(if id.is_empty() { view.popups.first().map(|a| a.id.clone()).unwrap_or_default() } else { id.to_string() });
                        if let Some(dir) = log_path.parent() {
                            crate::ops::shift_ack(dir, &acked, parse_now());
                        }
                        dismiss_popup(&mut view.popups, &id);
                        for other in &siblings {
                            dismiss_popup(&mut view.popups, other);
                        }
                        view.touch_popups();
                    }
                    true
                }
                Cmd::DropFinished(ids) => {
                    if let Ok(mut view) = view.lock() {
                        drop_finished(&mut view, &ids);
                    }
                    true
                }
                Cmd::Clear => {
                    pipeline.clear_board();
                    publisher.mark();
                    true
                }
                Cmd::Export(path) => {
                    let note = match db.export_csv(&path) {
                        Ok(n) => format!("{n} {}", path.display()),
                        Err(e) => {
                            pipeline.note_db_failure();
                            e.to_string()
                        }
                    };
                    if let Ok(mut view) = view.lock() {
                        view.export_note = note;
                        view.touch_board();
                    }
                    true
                }
                Cmd::Conn {
                    state,
                    backoff_ms,
                    detail,
                    source,
                    relay_source_down,
                } => {
                    if let Ok(mut view) = view.lock() {
                        view.conn = state;
                        view.backoff_ms = backoff_ms;
                        view.conn_source = source;
                        view.conn_relay_source_down = relay_source_down;
                        if !detail.is_empty() {
                            view.conn_detail = detail.chars().take(180).collect();
                            view.diag.last_error = view.conn_detail.clone();
                        }
                        view.touch_board();
                    }
                    true
                }
                Cmd::Reconnected => {
                    pipeline.note_reconnect();
                    true
                }
            }));
            match ran {
                Ok(false) => break,
                Ok(true) => {}
                Err(_) => {
                    pipeline.note_frame_bad("panic isolated");
                    publisher.mark();
                }
            }
        }
        let expired = pipeline.expire(now);
        if expired.changed {
            publisher.mark();
        }
        for he in &expired.stale {
            log_stale(log_flags, &log_path, now, he);
        }
        publisher.flush_if_due(&pipeline, &view);
        if now >= history_due {
            history_due = now.saturating_add(2_000);
            refresh_history(&db, &view, &mut pipeline, now);
        }
    }
}

fn handle_draft(
    pipeline: &mut Pipeline,
    draft: AlertDraft,
    now: i64,
    db: &Db,
    view: &Mutex<ViewState>,
    audio: &Sender<AudioCmd>,
    extensions: &SyncSender<warroom_core::AlertSummary>,
    sounds: &Option<PathBuf>,
    log_path: &Path,
    publisher: &mut Publisher,
    log_flags: (bool, bool),
    voice: bool,
) {
    let Some(mut outcome) = pipeline.ingest_draft(draft, now) else {
        publisher.mark();
        return;
    };
    select_live_voice(&mut outcome, voice);
    if db.insert_alert(&outcome.alert.to_row()).is_err() {
        pipeline.note_db_failure();
    }
    log_decision(log_flags, log_path, &outcome);
    // the shift log: every alert that opens a card, and later how fast it was acknowledged
    if outcome.decision.popup {
        if let Some(dir) = log_path.parent() {
            let a = &outcome.alert;
            let places: Vec<&str> = a.cities.iter().map(|c| c.en.as_str()).take(40).collect();
            let places = if a.is_nationwide { "nationwide".to_string() } else { places.join("; ") };
            crate::ops::shift_alert(dir, &a.id, now, a.threat.as_str(), &format!("{:?}", a.priority).to_lowercase(), &places);
        }
    }
    dispatch_audio(audio, sounds, &outcome);
    if extensions.try_send(outcome.summary()).is_err() {
        pipeline.diag.extension_drops = pipeline.diag.extension_drops.saturating_add(1);
    }
    if let Ok(mut view) = view.lock() {
        if outcome.decision.focus_window {
            view.focus_gen = view.focus_gen.saturating_add(1);
        }
        if outcome.decision.popup {
            enqueue_popup(&mut view.popups, outcome.alert.clone());
            view.touch_popups();
        }
    }
    publisher.mark();
}


/// A live all-clear that is not a drill, a test, or a simulator message.
/// Only these keep the event-over sound chosen in Settings.
fn real_live_all_clear(live: bool, draft: &warroom_core::AlertDraft, raw: &str) -> bool {
    let simulated = draft
        .notification_id
        .as_deref()
        .is_some_and(|id| id.starts_with("sim-"));
    live && draft.threat == ThreatKind::AllClear
        && !simulated
        && !warroom_core::sounds::frame_marked_test(raw)
}

fn select_live_voice(outcome: &mut IngestOutcome, live: bool) {
    let d = &mut outcome.decision;
    if !d.play_sound || !d.sequence.is_empty() {
        return;
    }
    let Some(fallback) = d.event_over_fallback.take() else {
        return; // generic clear tone outside rules
    };
    // A live, real all-clear keeps the sound chosen in Settings.
    // Tests and the simulator fall back to the generic clear tone, which silent_exit can silence.
    if !live {
        d.sound_id = fallback;
        if d.sound_id == warroom_core::SOUND_SILENT {
            d.play_sound = false;
            d.muted = true;
        }
    }
}

fn dispatch_audio(audio: &Sender<AudioCmd>, sounds: &Option<PathBuf>, outcome: &IngestOutcome) {
    let d = &outcome.decision;
    if d.play_sound && d.sound_id != warroom_core::SOUND_SILENT {
        // the rule's sequence, or its one sound played once
        let steps = if d.sequence.is_empty() {
            vec![warroom_core::SoundPlay { sound_id: d.sound_id.clone(), repeat: 1, pause_s: 0 }]
        } else {
            d.sequence.clone()
        };
        let _ = audio.send(AudioCmd::Play { steps, priority: d.priority, volume: d.volume, repeat: d.repeat_until_ack });
    }
    if d.announce_cities {
        if let Some(dir) = sounds {
            let ids: Vec<i64> = match &d.announce_city_ids {
                Some(ids) => ids.clone(),
                None => outcome.alert.cities.iter().map(|c| c.id).collect(),
            };
            let files = city_clips(dir, &ids);
            if !files.is_empty() {
                let _ = audio.send(AudioCmd::Announce {
                    files,
                    priority: d.priority,
                    volume: d.volume,
                });
            }
        }
    }
}

fn publish(pipeline: &Pipeline, view: &Mutex<ViewState>) {
    if let Ok(mut view) = view.lock() {
        view.active = pipeline.board().cities().cloned().collect();
        view.nationwide = pipeline.board().nationwide().cloned();
        view.feed = pipeline.feed_groups();
        view.diag = pipeline.diag.clone();
        view.touch_board();
    }
}

fn refresh_history(db: &Db, view: &Mutex<ViewState>, pipeline: &mut Pipeline, now: i64) {
    let history = db.recent(200).unwrap_or_default();
    let since = now - 24 * 60 * 60 * 1000;
    let stats = db.stats(now).unwrap_or_default();
    let today = db.count_since(since).unwrap_or(stats.last_24h);
    if history.is_empty() && stats.total == 0 && db.alert_count().is_err() {
        pipeline.note_db_failure();
    }
    if let Ok(mut view) = view.lock() {
        let stats = HistoryStats { today, ..stats };
        // Only a real change bumps the counter, so an unchanged table is not repainted every 2 s.
        if view.history != history || view.stats != stats {
            view.history = history;
            view.stats = stats;
            view.touch_history();
        }
    }
}

fn log_decision((file_log, log_cities): (bool, bool), path: &Path, outcome: &IngestOutcome) {
    if !file_log {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let cities = if log_cities {
        outcome.alert.city_names_he.join(",")
    } else {
        format!("n={}", outcome.alert.city_names_he.len())
    };
    let line = format!(
        "{}\t{}\t{}\t{}\t{}\t{}\n",
        outcome.alert.receipt_ms,
        outcome.alert.threat.as_str(),
        outcome.decision.priority.as_str(),
        outcome.decision.matched_rule_id.as_deref().unwrap_or("-"),
        outcome.decision.sound_id,
        cities
    );
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

/// One line in the decision log for a city the 60-minute safety timeout removed
/// ("<city> removed after 60 min with no all-clear").
fn log_stale((file_log, log_cities): (bool, bool), path: &Path, now: i64, he: &str) {
    if !file_log {
        return;
    }
    let city = if log_cities { he } else { "n=1" };
    let line = format!("{now}\tstale\t-\t-\t-\t{city} removed after 60 min with no all-clear\n");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

pub fn priority_from(index: i32) -> AlertPriority {
    match index {
        0 => AlertPriority::Low,
        1 => AlertPriority::Medium,
        3 => AlertPriority::Critical,
        _ => AlertPriority::High,
    }
}

const POPUP_CAP: usize = 30;

pub fn enqueue_popup(queue: &mut Vec<Alert>, alert: Alert) {
    if let Some(slot) = queue.iter_mut().find(|open| open.id == alert.id) {
        *slot = alert;
        return;
    }
    queue.push(alert);
    if queue.len() > POPUP_CAP {
        let overflow = queue.len() - POPUP_CAP;
        queue.drain(0..overflow);
    }
}

/// remove Event-over cards from the queue. Only the queue changes: no audio is touched, the board is
/// not changed (the sidebar row keeps its green check for its hold (`CLEAR_HOLD_MS`) and then moves to Earlier), and
/// History is not touched (the alert was recorded when it arrived).
pub fn drop_finished(view: &mut ViewState, ids: &[String]) {
    let before = view.popups.len();
    view.popups.retain(|a| !ids.contains(&a.id));
    if view.popups.len() != before {
        view.touch_popups();
    }
}

/// which ids of `finished` close themselves now. Each finished card closes 10 s after the tick that
/// first saw it finished, whether or not it is the card on screen. `since` is the caller's state and is
/// pruned to the ids still finished.
pub fn finished_due(since: &mut std::collections::HashMap<String, i64>, finished: &[String], now_ms: i64) -> Vec<String> {
    since.retain(|id, _| finished.contains(id));
    let mut due = Vec::new();
    for id in finished {
        let first = *since.entry(id.clone()).or_insert(now_ms);
        if now_ms - first >= FINISHED_CLOSE_MS {
            due.push(id.clone());
        }
    }
    for id in &due {
        since.remove(id);
    }
    due
}

pub const FINISHED_CLOSE_MS: i64 = 10_000;

/// Which page to show after the queue changed because finished cards were dropped. If the card on screen
/// was one of them, the live card takes the front (an exception to); otherwise as
/// `choose_popup_index`.
pub fn choose_popup_index_after_drop(prev: &[String], prev_index: usize, next: &[String], dropped: &[String]) -> usize {
    if prev.get(prev_index).is_some_and(|shown| dropped.contains(shown)) {
        return 0;
    }
    choose_popup_index(prev, prev_index, next)
}

pub fn dismiss_popup(queue: &mut Vec<Alert>, id: &str) {
    if id.is_empty() {
        if !queue.is_empty() {
            queue.remove(0);
        }
        return;
    }
    if let Some(index) = queue.iter().position(|open| open.id == id) {
        queue.remove(index);
    }
}

/// Which card to show after the queue changes. `next` is already in pager order (the one comparator,
/// `sidebar::card_order`), so the headline is index 0: a newly arrived alert shows the most urgent card
/// (an urgent card is not pushed aside by a lower one, and an upgrade to active goes in front of the
/// early warning). With no new alert the card being read stays by its id; if it is gone the next one
/// takes its place.
pub fn choose_popup_index(prev: &[String], prev_index: usize, next: &[String]) -> usize {
    if next.is_empty() {
        return 0;
    }
    if next.iter().any(|id| !prev.iter().any(|old| old == id)) {
        return 0;
    }
    if let Some(current) = prev.get(prev_index) {
        if let Some(index) = next.iter().position(|id| id == current) {
            return index;
        }
    }
    prev_index.min(next.len() - 1)
}

/// The sentence on the alert card while auto-acknowledge is counting down, for
/// example `Closes by itself in 0:42`. `template` holds `{m:ss}`. Whole seconds,
/// rounded up, so the card never shows 0:00 while it is still open.
pub fn ack_countdown_text(template: &str, left_ms: i64) -> String {
    let left = (left_ms.max(0) + 999) / 1000;
    template.replace("{m:ss}", &format!("{}:{:02}", left / 60, left % 60))
}

pub fn kinds_from(flags: [bool; 6]) -> Vec<ThreatKind> {
    let all = [
        ThreatKind::RedAlert,
        ThreatKind::TerrorInfiltration,
        ThreatKind::HostileAircraft,
        ThreatKind::NonConventional,
        ThreatKind::EarlyWarning,
        ThreatKind::Unknown,
    ];
    flags
        .into_iter()
        .zip(all)
        .filter(|(on, _)| *on)
        .map(|(_, k)| k)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use warroom_core::AlertPriority;

    fn alert(id: &str) -> Alert {
        Alert {
            id: id.into(),
            notification_id: None,
            time_ms: 0,
            receipt_ms: 0,
            threat: ThreatKind::RedAlert,
            feed_id: Some(0),
            city_names_he: Vec::new(),
            cities: Vec::new(),
            is_drill: false,
            is_nationwide: false,
            system_text: None,
            priority: AlertPriority::High,
            matched_rule_id: None,
        }
    }

    #[test]
    fn d266_dropping_finished_cards_changes_only_the_queue() {
        let mut view = ViewState::new(true, &AppSettings::default());
        for id in ["done", "live", "done2"] {
            enqueue_popup(&mut view.popups, alert(id));
        }
        let (rev, board, hist) = (view.rev, view.active.len(), view.history_rev);
        let popup_rev = view.popup_rev;
        drop_finished(&mut view, &["done".into(), "done2".into()]);
        let ids: Vec<_> = view.popups.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["live"], "the live card stays");
        assert_ne!(view.popup_rev, popup_rev);
        assert_eq!((view.rev, view.active.len(), view.history_rev), (rev, board, hist), "board and History untouched");
        // dropping something that is not queued is a no-op (no repaint)
        let rev2 = view.popup_rev;
        drop_finished(&mut view, &["done".into()]);
        assert_eq!(view.popup_rev, rev2);
    }

    #[test]
    fn d266_the_live_card_takes_the_front_when_the_shown_finished_card_is_dropped() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // queue [live1, live2, done]; the finished one is on screen (page 3): the front card is shown
        let (prev, next) = (s(&["live1", "live2", "done"]), s(&["live1", "live2"]));
        assert_eq!(choose_popup_index_after_drop(&prev, 2, &next, &s(&["done"])), 0);
        // the shown card is a live one: it stays where it is
        assert_eq!(choose_popup_index_after_drop(&prev, 1, &next, &s(&["done"])), 1);
        // nothing dropped: the ordinary rule
        assert_eq!(choose_popup_index_after_drop(&prev, 1, &prev, &[]), 1);
        // a pager that shrinks to nothing shows nothing
        assert_eq!(choose_popup_index_after_drop(&s(&["done"]), 0, &[], &s(&["done"])), 0);
    }

    #[test]
    fn d266_finished_cards_close_themselves_after_10_s_shown_or_not() {
        let mut since = std::collections::HashMap::new();
        let ids = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // two finished cards, one on screen and one not; the second finished 4 s later
        assert!(finished_due(&mut since, &ids(&["a"]), 1_000).is_empty());
        assert!(finished_due(&mut since, &ids(&["a", "b"]), 5_000).is_empty());
        assert_eq!(finished_due(&mut since, &ids(&["a", "b"]), 10_999), Vec::<String>::new());
        assert_eq!(finished_due(&mut since, &ids(&["a", "b"]), 11_000), ids(&["a"]));
        // the off-screen card has its own 10 s
        assert_eq!(finished_due(&mut since, &ids(&["b"]), 14_999), Vec::<String>::new());
        assert_eq!(finished_due(&mut since, &ids(&["b"]), 15_000), ids(&["b"]));
        // a card that left the queue forgets its clock
        finished_due(&mut since, &ids(&["c"]), 20_000);
        finished_due(&mut since, &[], 21_000);
        assert!(since.is_empty());
        assert_eq!(FINISHED_CLOSE_MS, 10_000);
    }

    #[test]
    fn a_second_alert_joins_the_open_card() {
        let mut queue = Vec::new();
        enqueue_popup(&mut queue, alert("a"));
        enqueue_popup(&mut queue, alert("b"));
        assert_eq!(queue.len(), 2);
        let ids: Vec<_> = queue.iter().map(|a| a.id.as_str()).collect();
        // the queue is in pager order; a new alert shows the headline, index 0
        let next = ids.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(choose_popup_index(&["a".into()], 0, &next), 0);
    }

    #[test]
    fn the_card_being_read_stays_when_only_the_order_changes() {
        let prev: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let next: Vec<String> = ["c", "a", "b"].iter().map(|s| s.to_string()).collect();
        // reading "b" (index 1): after the reorder it is at index 2
        assert_eq!(choose_popup_index(&prev, 1, &next), 2);
    }

    #[test]
    fn dismissing_the_visible_card_reveals_the_next() {
        let mut queue = vec![alert("a"), alert("b"), alert("c")];
        dismiss_popup(&mut queue, "b");
        let ids: Vec<String> = queue.iter().map(|a| a.id.clone()).collect();
        assert_eq!(ids, vec!["a".to_string(), "c".to_string()]);
        assert_eq!(choose_popup_index(&["a".into(), "b".into(), "c".into()], 1, &ids), 1);
    }

    #[test]
    fn a_flood_keeps_only_the_newest_cards() {
        let mut queue = Vec::new();
        for i in 0..2000 {
            enqueue_popup(&mut queue, alert(&format!("a{i}")));
        }
        assert_eq!(queue.len(), 30);
        assert_eq!(queue.last().unwrap().id, "a1999");
        assert_eq!(queue.first().unwrap().id, "a1970");
    }

    #[test]
    fn the_same_alert_does_not_open_twice() {
        let mut queue = vec![alert("a")];
        enqueue_popup(&mut queue, alert("a"));
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn countdown_text_counts_whole_seconds_down() {
        let en = "Closes by itself in {m:ss}";
        assert_eq!(ack_countdown_text(en, 42_000), "Closes by itself in 0:42");
        assert_eq!(ack_countdown_text(en, 14_001), "Closes by itself in 0:15");
        assert_eq!(ack_countdown_text(en, 1), "Closes by itself in 0:01");
        assert_eq!(ack_countdown_text(en, 0), "Closes by itself in 0:00");
        assert_eq!(ack_countdown_text(en, -500), "Closes by itself in 0:00");
        assert_eq!(ack_countdown_text(en, 125_000), "Closes by itself in 2:05");
        assert_eq!(ack_countdown_text("ייסגר אוטומטית בעוד {m:ss}", 9_000), "ייסגר אוטומטית בעוד 0:09");
    }

    #[test]
    fn publisher_sends_the_first_change_at_once_and_batches_the_rest() {
        let mut publisher = Publisher::new();
        let t0 = Instant::now();
        // Nothing pending, nothing to wait for.
        assert_eq!(publisher.due_in(t0), None);
        // The first change after a quiet spell is due immediately.
        publisher.mark();
        assert_eq!(publisher.due_in(t0), Some(Duration::ZERO));
        // After a publish, further changes wait out the rest of the gap...
        publisher.dirty = false;
        publisher.last = Some(t0);
        publisher.mark();
        assert_eq!(publisher.due_in(t0 + Duration::from_millis(10)), Some(Duration::from_millis(30)));
        // ...and are due once it has passed.
        assert_eq!(publisher.due_in(t0 + PUBLISH_GAP), Some(Duration::ZERO));
        assert_eq!(publisher.due_in(t0 + PUBLISH_GAP * 3), Some(Duration::ZERO));
        // Many changes inside one gap are still one pending publish.
        publisher.mark();
        publisher.mark();
        assert_eq!(publisher.due_in(t0 + Duration::from_millis(10)), Some(Duration::from_millis(30)));
    }

    #[test]
    fn each_generation_counter_moves_only_with_its_own_part_of_the_view() {
        let mut view = ViewState::new(true, &AppSettings::default());
        let (board, popups, history) = (view.rev, view.popup_rev, view.history_rev);
        view.touch_board();
        assert_eq!((view.rev > board, view.popup_rev, view.history_rev), (true, popups, history));
        view.touch_popups();
        assert!(view.popup_rev > popups);
        assert_eq!(view.history_rev, history);
        view.touch_history();
        assert!(view.history_rev > history);
    }

    fn event_over_pipeline() -> Pipeline {
        let cities = CityIndex::from_json(
            r#"{"cities":{
                "חיפה":{"id":1,"he":"חיפה","en":"Haifa","area":1,"countdown":30,"lat":32.8,"lng":34.99},
                "אשדוד":{"id":2,"he":"אשדוד","en":"Ashdod","area":2,"countdown":45,"lat":31.8,"lng":34.65}
            },"areas":{}}"#
                .as_bytes(),
        )
        .unwrap();
        let rules = warroom_core::load_rules(
            br#"[{"id":"mine","name":"mine","enabled":true,"cityIds":[1],"threatKinds":["redAlert"],"eventOverSound":true}]"#,
        );
        let settings = EngineSettings {
            silent_exit: false,
            all_clear_volume: 0.5,
            master_volume: 0.8,
            ..EngineSettings::default()
        };
        Pipeline::new(cities, rules, settings)
    }

    /// Receives audio commands on a channel only; never opens an audio device.
    fn clear_sound(p: &mut Pipeline, raw: &str, live: bool, now: i64) -> Option<String> {
        let FrameOutcome::Alert(draft) = warroom_core::parse_frame(raw, now) else {
            return None;
        };
        let voice = real_live_all_clear(live, &draft, raw);
        let mut outcome = p.ingest_draft(draft, now)?;
        select_live_voice(&mut outcome, voice);
        let (tx, rx) = std::sync::mpsc::channel();
        dispatch_audio(&tx, &None, &outcome);
        match rx.try_recv() {
            Ok(AudioCmd::Play { steps, volume, repeat, .. }) => {
                if steps[0].sound_id == warroom_core::sounds::EVENT_ENDED {
                    assert_eq!(steps.len(), 1);
                    assert_eq!(steps[0].repeat, 1);
                    assert!((volume - 0.4).abs() < 0.001);
                    assert!(!repeat);
                }
                Some(steps[0].sound_id.clone())
            }
            Ok(_) => panic!("unexpected audio command"),
            Err(_) => None,
        }
    }

    #[test]
    fn live_event_ended_replaces_the_clear_tone_with_the_voice_clip_once() {
        let mut quiet = event_over_pipeline();
        quiet.set_settings(EngineSettings {
            silent_exit: true,
            all_clear_volume: 0.5,
            master_volume: 0.8,
            ..EngineSettings::default()
        });
        let raw = r#"{"type":"SYSTEM_MESSAGE","data":{"notificationId":"quiet","time":100,"instructionType":1,"citiesIds":[1]}}"#;
        assert_eq!(clear_sound(&mut quiet, raw, true, 1_000).as_deref(), Some("event_ended"));
        let sim = r#"{"type":"SYSTEM_MESSAGE","data":{"notificationId":"quiet-sim","time":101,"instructionType":1,"citiesIds":[1]}}"#;
        assert_eq!(clear_sound(&mut quiet, sim, false, 1_000), None);

        for raw in [
            r#"{"type":"SYSTEM_MESSAGE","data":{"notificationId":"n1","time":100,"instructionType":1,"citiesIds":[1]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"notificationId":"n2","time":100,"titleHe":"האירוע הסתיים","cities":["חיפה"]}}"#,
        ] {
            let mut p = event_over_pipeline();
            // Direct and relay deliver the same frame; the second copy stays silent.
            assert_eq!(clear_sound(&mut p, raw, true, 1_000).as_deref(), Some("event_ended"));
            assert_eq!(clear_sound(&mut p, raw, true, 1_100), None);
        }
    }

    #[test]
    fn other_messages_tests_and_unmatched_places_do_not_play_the_event_ended_voice() {
        let mut p = event_over_pipeline();
        let others = [
            r#"{"type":"SYSTEM_MESSAGE","data":{"time":100,"instructionType":0,"titleHe":"האירוע הסתיים","citiesIds":[1]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"time":101,"titleHe":"בדקות הקרובות","cities":["חיפה"]}}"#,
            r#"{"type":"ALERT","data":{"time":102,"threat":0,"cities":["חיפה"]}}"#,
            r#"{"type":"ALERT","data":{"time":103,"threat":2,"cities":["חיפה"]}}"#,
            r#"{"type":"ALERT","data":{"time":104,"threat":5,"cities":["חיפה"]}}"#,
            r#"{"type":"ALERT","data":{"time":105,"threat":7,"cities":["חיפה"]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"time":106,"instructionType":1,"isDrill":true,"citiesIds":[1]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"time":107,"instructionType":1,"isTest":true,"citiesIds":[1]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"notificationId":"sim-1","time":108,"instructionType":1,"citiesIds":[1]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"time":109,"instructionType":1}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"time":110,"instructionType":9,"citiesIds":[1]}}"#,
            r#"{"type":"WARROOM_RELAY_STATUS","v":1,"upstream_connected":true,"server_time":1}"#,
            r#"{"type":"WARROOM_RELAY_STATUS","data":{"instructionType":1,"citiesIds":[1]}}"#,
            "pong",
        ];
        for raw in others {
            assert_ne!(
                clear_sound(&mut p, raw, true, 1_000).as_deref(),
                Some("event_ended"),
                "{raw}"
            );
        }
        let real = r#"{"type":"SYSTEM_MESSAGE","data":{"time":200,"instructionType":1,"citiesIds":[1]}}"#;
        assert_eq!(clear_sound(&mut p, real, false, 1_000).as_deref(), Some("clear"));

        let nationwide = r#"{"type":"SYSTEM_MESSAGE","data":{"time":250,"instructionType":1,"cities":["רחבי הארץ"]}}"#;
        assert_eq!(clear_sound(&mut p, nationwide, true, 1_000).as_deref(), Some("event_ended"));

        let elsewhere = r#"{"type":"SYSTEM_MESSAGE","data":{"time":300,"instructionType":1,"citiesIds":[2]}}"#;
        assert_eq!(clear_sound(&mut p, elsewhere, true, 1_000).as_deref(), Some("clear")); // generic tone: this test turned silent_exit off
        let mut default_clear = event_over_pipeline();
        default_clear.set_settings(EngineSettings {
            all_clear_volume: 0.5,
            master_volume: 0.8,
            ..EngineSettings::default()
        });
        assert_eq!(clear_sound(&mut default_clear, elsewhere, true, 1_000), None);

        let mut muted = event_over_pipeline();
        muted.set_settings(EngineSettings {
            globally_muted: true,
            silent_exit: false,
            ..EngineSettings::default()
        });
        assert_eq!(clear_sound(&mut muted, real, true, 1_000), None);
    }

    #[test]
    fn matched_live_all_clear_plays_the_selected_event_over_sound() {
        let real = r#"{"type":"SYSTEM_MESSAGE","data":{"time":400,"instructionType":1,"citiesIds":[1]}}"#;
        for chosen in ["clear", "event_ended"] {
            let mut p = event_over_pipeline();
            p.set_settings(EngineSettings {
                all_clear_sound: chosen.into(),
                silent_exit: true,
                all_clear_volume: 0.5,
                master_volume: 0.8,
                ..EngineSettings::default()
            });
            assert_eq!(clear_sound(&mut p, real, true, 1_000).as_deref(), Some(chosen), "{chosen}");
        }
    }
}

#[cfg(test)]
mod verification {
    use super::*;
    use std::sync::mpsc::{channel, sync_channel, Receiver};

    struct Harness {
        tx: Sender<Cmd>,
        audio: Option<Receiver<AudioCmd>>,
        view: Arc<Mutex<ViewState>>,
        join: Option<std::thread::JoinHandle<()>>,
        n: u64,
    }

    fn cities() -> CityIndex {
        CityIndex::bundled(crate::assets::CITIES_JSON).unwrap()
    }

    fn start(rules: Vec<PriorityRule>, settings: &AppSettings, external: Option<Sender<AudioCmd>>) -> Harness {
        let (tx, rx) = channel::<Cmd>();
        let (own_tx, own_rx) = channel::<AudioCmd>();
        let (audio_tx, audio) = match external {
            Some(s) => (s, None),
            None => (own_tx, Some(own_rx)),
        };
        let view = Arc::new(Mutex::new(ViewState::new(true, settings)));
        let v = view.clone();
        let engine = settings.engine();
        let (ext, _ext_rx) = sync_channel(1024);
        let join = std::thread::spawn(move || {
            alert_loop(
                rx,
                v,
                audio_tx,
                ext,
                cities(),
                rules,
                engine,
                Db::memory(),
                None,
                std::env::temp_dir().join("warroom-verification-unused.log"),
            );
        });
        // Keep the extension receiver alive until the loop ends.
        EXT.with(|e| e.borrow_mut().push(_ext_rx));
        Harness { tx, audio, view, join: Some(join), n: 0 }
    }

    thread_local! {
        static EXT: std::cell::RefCell<Vec<Receiver<warroom_core::AlertSummary>>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    impl Harness {
        fn frame(&self, raw: &str) {
            self.tx.send(Cmd::LiveFrame(raw.to_string())).unwrap();
        }

        fn barrier(&mut self) {
            self.n += 1;
            let token = format!("verification-barrier-{}", self.n);
            self.tx.send(Cmd::Conn { state: 3, backoff_ms: 0, detail: token.clone(), source: None, relay_source_down: false }).unwrap();
            let t = Instant::now();
            while self.view.lock().unwrap().conn_detail != token {
                assert!(t.elapsed() < Duration::from_secs(10), "runtime did not finish the frame");
                std::thread::sleep(Duration::from_micros(200));
            }
        }

        fn take_audio(&self) -> Vec<String> {
            let mut out = Vec::new();
            if let Some(rx) = &self.audio {
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        AudioCmd::Play { steps, priority, volume, repeat } => {
                            let ids: Vec<String> = steps.iter().map(|s| s.sound_id.clone()).collect();
                            out.push(format!("play {} priority={} volume={:.2} repeat={}", ids.join("+"), priority.as_str(), volume, repeat));
                        }
                        AudioCmd::Announce { files, .. } => out.push(format!("announce {}", files.len())),
                        _ => out.push("other".into()),
                    }
                }
            }
            out
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = self.tx.send(Cmd::Shutdown);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn dir() -> Option<PathBuf> {
        std::env::var_os("WARROOM_VERIFY_DIR").map(PathBuf::from)
    }

    fn rules(city: &[i64], areas: &[i64]) -> Vec<PriorityRule> {
        let v = serde_json::json!([{
            "id": "mine", "name": "mine", "enabled": true,
            "cityIds": city, "areaCodes": areas,
            "priority": "high", "popup": true, "focusWindow": true, "playSound": true,
            "eventOverSound": true
        }]);
        warroom_core::load_rules(&serde_json::to_vec(&v).unwrap())
    }

    fn audible() -> AppSettings {
        AppSettings {
            muted: false,
            silent_exit: true,
            auto_update: false,
            file_log: false,
            all_clear_volume: 0.5,
            master_volume: 0.8,
            ..AppSettings::default()
        }
    }

    #[test]
    #[ignore = "verification replay; needs WARROOM_VERIFY_DIR"]
    fn replay_captured_frames() {
        let Some(dir) = dir() else { return };
        let frames: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(dir.join("replay-frames.json")).unwrap()).unwrap();
        let mut off = rules(&[788, 722, 566, 742], &[]);
        let mut off_json = serde_json::to_value(&off).unwrap();
        for r in off_json.as_array_mut().unwrap() {
            r["eventOverSound"] = serde_json::json!(false);
        }
        off = warroom_core::load_rules(&serde_json::to_vec(&off_json).unwrap());
        let mut muted = audible();
        muted.muted = true;
        let migrated_control = {
            let v = serde_json::json!([
                {"id":"seed-control-active","name":"Renamed control room","enabled":true,"cityIds":[788,722,566,742],"priority":"critical","popup":true},
                {"id":"seed-control-preemptive","name":"Control room — preemptive","enabled":true,"cityIds":[788,722,566,742],"priority":"medium","popup":true}
            ]);
            warroom_core::load_rules(&serde_json::to_vec(&v).unwrap())
        };
        let scenarios: Vec<(&str, Vec<PriorityRule>, AppSettings)> = vec![
            ("named-city", rules(&[788, 722, 566, 742], &[]), audible()),
            ("area-only", rules(&[], &[7, 11, 18]), audible()),
            ("unmatched", rules(&[4], &[]), audible()),
            ("nationwide-rule-only", warroom_core::seed_rules(), audible()),
            ("toggle-off", off, audible()),
            ("global-mute", rules(&[788, 722, 566, 742], &[]), muted),
            ("generic-tone-enabled", rules(&[788, 722, 566, 742], &[]), AppSettings { silent_exit: false, ..audible() }),
            ("migrated-control-room", migrated_control, audible()),
        ];
        let outdir = PathBuf::from(std::env::var_os("WARROOM_VERIFY_OUT").unwrap());
        std::fs::create_dir_all(&outdir).unwrap();
        for (name, rs, settings) in scenarios {
            let mut h = start(rs, &settings, None);
            let mut lines = Vec::new();
            let mut last_dup = 0;
            for (i, f) in frames.iter().enumerate() {
                let raw = f["raw"].as_str().unwrap();
                h.frame(raw);
                h.barrier();
                let audio = h.take_audio();
                let parsed = match warroom_core::parse_frame(raw, 0) {
                    FrameOutcome::Alert(d) => d.threat.as_str().to_string(),
                    FrameOutcome::Ignore { .. } => "ignored".to_string(),
                    FrameOutcome::Bad { .. } => "bad".to_string(),
                };
                let v = h.view.lock().unwrap();
                let mut board: Vec<String> = v.active.iter().map(|c| format!("{}:{:?}:{}", c.city_id, c.threat, c.cleared_at_ms.is_some())).collect();
                board.sort();
                let popups: Vec<String> = v.popups.iter().map(|a| format!("{}:{:?}", a.notification_id.as_deref().unwrap_or("-"), a.threat)).collect();
                let row = serde_json::json!({
                    "i": i,
                    "source": f["source"],
                    "kind": f["kind"],
                    "parsed": parsed,
                    "duplicate": v.diag.duplicates > last_dup,
                    "acted": v.diag.acted,
                    "duplicates": v.diag.duplicates,
                    "lastDecision": v.diag.last_decision,
                    "audio": audio,
                    "popups": popups,
                    "focusGen": v.focus_gen,
                    "boardSize": board.len(),
                    "boardCleared": v.active.iter().filter(|c| c.cleared_at_ms.is_some()).count(),
                    "board": board.join(";"),
                });
                last_dup = v.diag.duplicates;
                lines.push(row.to_string());
            }
            std::fs::write(outdir.join(format!("{name}.jsonl")), lines.join("\n") + "\n").unwrap();
        }
    }

    #[test]
    #[ignore = "verification migration; needs WARROOM_VERIFY_DIR"]
    fn migration_files() {
        let Some(dir) = dir() else { return };
        let settings_path = dir.join("emergency1-settings/settings.json");
        let rules_path = dir.join("emergency1-settings/rules.json");
        if env!("CARGO_PKG_VERSION") == "0.1.1-emergency.1" {
            let mut settings = audible();
            settings.lang = warroom_core::Lang::He;
            settings.feed_source_order = warroom_core::FeedSourceOrder::RelayPrimary;
            let mut rs = rules(&[788, 566], &[]);
            let area = rules_area();
            rs.extend(area);
            std::fs::write(&settings_path, serde_json::to_vec_pretty(&settings).unwrap()).unwrap();
            std::fs::write(&rules_path, crate::rules_ui::file_bytes(&rs)).unwrap();
            println!("wrote {} rules with {}", rs.len(), env!("CARGO_PKG_VERSION"));
        } else {
            let old_rules: serde_json::Value = serde_json::from_slice(&std::fs::read(&rules_path).unwrap()).unwrap();
            let loaded = crate::load_rules(rules_path.parent().unwrap());
            let mut settings_bytes = std::fs::read(&settings_path).unwrap();
            if let Some(m) = AppSettings::migrate(&settings_bytes) {
                settings_bytes = m;
            }
            let settings = AppSettings::load(&settings_bytes);
            assert_eq!(loaded.len(), old_rules.as_array().unwrap().len());
            for old in old_rules.as_array().unwrap() {
                assert!(old.get("eventOverSound").is_none(), "emergency.1 file must not have the new field");
                let r = loaded.iter().find(|r| r.id == old["id"].as_str().unwrap()).expect("rule lost");
                let mut new = r.to_value();
                let expected = r.id == "seed-control-active";
                assert_eq!(new["eventOverSound"], serde_json::json!(expected), "{}", r.id);
                new.as_object_mut().unwrap().remove("eventOverSound");
                assert_eq!(&new, old, "rule changed");
                println!("rule {} ({}) loaded; unchanged except eventOverSound={}", r.id, r.name, expected);
            }
            assert_eq!(settings.feed_source_order, warroom_core::FeedSourceOrder::RelayPrimary);
            assert_eq!(settings.lang, warroom_core::Lang::He);
            assert!(!settings.silent_exit);
            let original: AppSettings = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
            assert_eq!(serde_json::to_value(&settings).unwrap(), serde_json::to_value(&original).unwrap());
            assert_eq!(settings.master_volume, 0.8_f32);
            assert_eq!(settings.all_clear_volume, 0.5_f32);
            println!("settings loaded unchanged by {}", env!("CARGO_PKG_VERSION"));
        }
    }

    fn rules_area() -> Vec<PriorityRule> {
        let v = serde_json::json!([{
            "id": "area", "name": "area", "enabled": false,
            "areaCodes": [11], "threatKinds": ["redAlert"],
            "priority": "critical", "popup": true, "playSound": true,
            "soundAsset": "threat0", "soundRepeat": 2, "announceCities": true
        }]);
        warroom_core::load_rules(&serde_json::to_vec(&v).unwrap())
            .into_iter()
            .filter(|r| r.id == "area")
            .collect()
    }

    #[test]
    fn alerts_are_delivered_while_a_mock_audio_sink_blocks_on_the_event_ended_clip() {
        let (audio_tx, audio_rx) = channel::<AudioCmd>();
        let (started_tx, started_rx) = channel::<String>();
        let (release_tx, release_rx) = channel::<()>();
        let (played_tx, played_rx) = channel::<String>();
        let sink = std::thread::spawn(move || {
            if let Ok(AudioCmd::Play { steps, .. }) = audio_rx.recv() {
                started_tx.send(steps[0].sound_id.clone()).unwrap();
                // A slow sink: blocks until the test releases it.
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
            }
            while let Ok(cmd) = audio_rx.recv() {
                if let AudioCmd::Play { steps, .. } = cmd {
                    let _ = played_tx.send(steps[0].sound_id.clone());
                }
            }
        });
        let h = start(rules(&[788, 566], &[]), &audible(), Some(audio_tx));
        let clear = r#"{"type":"SYSTEM_MESSAGE","data":{"notificationId":"clear-1","time":1798850856,"instructionType":1,"citiesIds":[788]}}"#;
        h.frame(clear);
        let first = started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        println!("sink blocked on {first}");
        assert_eq!(first, "event_ended");

        let mut samples = Vec::new();
        for i in 1..=5 {
            let raw = format!(r#"{{"type":"ALERT","data":{{"notificationId":"alert-{i}","time":{},"threat":0,"isDrill":false,"cities":["יבנה"]}}}}"#, 1798850900 + i);
            let t = Instant::now();
            h.frame(&raw);
            loop {
                let found = h.view.lock().unwrap().popups.iter().any(|a| a.notification_id.as_deref() == Some(format!("alert-{i}").as_str()));
                if found {
                    break;
                }
                assert!(t.elapsed() < Duration::from_secs(2), "alert {i} was blocked by the audio sink");
                std::thread::sleep(Duration::from_micros(100));
            }
            samples.push(t.elapsed());
        }
        println!("alert delivery while sink blocked: {:?}", samples);
        for s in &samples {
            assert!(*s < Duration::from_millis(500), "slow delivery: {s:?}");
        }
        release_tx.send(()).unwrap();
        for _ in 0..5 {
            played_rx.recv_timeout(Duration::from_secs(5)).expect("queued alert sound");
        }
        drop(h);
        let _ = sink.join();
    }
}
