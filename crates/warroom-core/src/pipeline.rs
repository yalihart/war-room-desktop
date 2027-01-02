//! Single owner of alert state.
//!
//! `ingest_draft` is the whole critical path up to the decision: dedup, city
//! resolve, rules, board, feed. Persistence and audio are reported in the
//! outcome so the caller can do them after this returns. A duplicate is
//! dropped before any of that.

use std::collections::{HashMap, VecDeque};

use uuid::Uuid;

use crate::board::{ActiveBoard, PlaceMatch};
use crate::cities::CityIndex;
use crate::feed::{feed_item_from_alert, group_feed, FeedGroup, FeedItem};
use crate::model::{Alert, AlertPriority, AlertSummary, Diagnostics, ThreatKind, DEDUP_CAP, DEDUP_WINDOW_MS, FEED_CAP};
use crate::parse::{AlertDraft, FrameKind};
use crate::rules::{AlertDecision, EngineSettings, PriorityRule, RuleEngine};

#[derive(Clone, Debug)]
pub struct IngestOutcome {
    pub duplicate: bool,
    pub alert: Alert,
    pub decision: AlertDecision,
}

pub struct Pipeline {
    cities: CityIndex,
    rules: Vec<PriorityRule>,
    settings: EngineSettings,
    board: ActiveBoard,
    feed: Vec<FeedItem>,
    dedup: HashMap<String, i64>,
    dedup_order: VecDeque<(String, i64)>,
    pub diag: Diagnostics,
}

impl Pipeline {
    pub fn new(cities: CityIndex, rules: Vec<PriorityRule>, settings: EngineSettings) -> Self {
        Self {
            cities,
            rules,
            settings,
            board: ActiveBoard::default(),
            feed: Vec::new(),
            dedup: HashMap::new(),
            dedup_order: VecDeque::new(),
            diag: Diagnostics::default(),
        }
    }

    pub fn set_rules(&mut self, rules: Vec<PriorityRule>) {
        self.rules = rules;
    }

    pub fn rules(&self) -> &[PriorityRule] {
        &self.rules
    }

    pub fn set_settings(&mut self, settings: EngineSettings) {
        self.settings = settings;
    }

    pub fn settings(&self) -> &EngineSettings {
        &self.settings
    }

    pub fn board(&self) -> &ActiveBoard {
        &self.board
    }

    pub fn feed_groups(&self) -> Vec<FeedGroup> {
        group_feed(&self.feed)
    }

    pub fn session_count(&self) -> u64 {
        self.diag.acted
    }

    pub fn clear_board(&mut self) {
        self.board.clear_all();
    }

    /// Drops what has run out. A city removed by the 60-minute safety timeout is closed in the
    /// feed too, so its event moves to Earlier as "event over" instead of sitting open.
    pub fn expire(&mut self, now_ms: i64) -> crate::board::ExpireReport {
        while let Some((_, seen)) = self.dedup_order.front() {
            if now_ms.saturating_sub(*seen) > DEDUP_WINDOW_MS {
                if let Some((old_key, old_seen)) = self.dedup_order.pop_front() {
                    if self.dedup.get(&old_key) == Some(&old_seen) {
                        self.dedup.remove(&old_key);
                    }
                }
            } else {
                break;
            }
        }
        let report = self.board.expire_detail(now_ms);
        for he in &report.stale {
            let en = self.cities.by_hebrew(he).map(|c| c.en.clone()).into_iter().collect();
            self.feed.insert(
                0,
                FeedItem {
                    id: format!("stale-{now_ms}-{he}"),
                    threat: ThreatKind::AllClear,
                    priority: AlertPriority::Low,
                    time_ms: now_ms,
                    is_drill: false,
                    is_nationwide: false,
                    is_clear: true,
                    stale: true,
                    names_he: vec![he.clone()],
                    names_en: en,
                    areas: Vec::new(),
                },
            );
        }
        if self.feed.len() > FEED_CAP {
            self.feed.truncate(FEED_CAP);
        }
        report
    }

    pub fn note_db_failure(&mut self) {
        self.diag.db_failures = self.diag.db_failures.saturating_add(1);
    }

    pub fn note_frame_bad(&mut self, reason: &str) {
        self.diag.frames_bad = self.diag.frames_bad.saturating_add(1);
        self.diag.last_error = reason.chars().take(180).collect();
    }

    pub fn note_frame_ignored(&mut self) {
        self.diag.frames_ignored = self.diag.frames_ignored.saturating_add(1);
    }

    pub fn note_reconnect(&mut self) {
        self.diag.reconnects = self.diag.reconnects.saturating_add(1);
    }

    /// Resolve a draft and run rules + board. `None` means an exact replay.
    pub fn ingest_draft(&mut self, draft: AlertDraft, now_ms: i64) -> Option<IngestOutcome> {
        let mut alert = self.materialize(draft, now_ms);
        let key = alert.dedup_key();
        // O(1) bounded dedup check on the hot alert path.
        if let Some(&seen) = self.dedup.get(&key) {
            if now_ms.saturating_sub(seen) <= DEDUP_WINDOW_MS {
                self.diag.duplicates = self.diag.duplicates.saturating_add(1);
                return None;
            }
        }
        self.dedup.insert(key.clone(), now_ms);
        self.dedup_order.push_back((key, now_ms));
        while self.dedup_order.len() > DEDUP_CAP {
            if let Some((old_key, old_seen)) = self.dedup_order.pop_front() {
                if self.dedup.get(&old_key) == Some(&old_seen) {
                    self.dedup.remove(&old_key);
                }
            }
        }

        if alert.threat == ThreatKind::Unknown {
            self.diag.unknown_threats = self.diag.unknown_threats.saturating_add(1);
        }
        if !alert.is_nationwide && alert.city_names_he.len() > alert.cities.len() {
            let missing = (alert.city_names_he.len() - alert.cities.len()) as u64;
            self.diag.unmapped_cities = self.diag.unmapped_cities.saturating_add(missing);
        }

        let decision = RuleEngine {
            rules: &self.rules,
            settings: &self.settings,
        }
        .evaluate(&mut alert);

        // The places a place-naming rule matched (the first rule that matches a place decides). Catch-all rules
        // never mark a place; a nationwide alert marks none. A rule that names cities marks those places; a rule
        // that names only areas marks the area.
        let matched: Vec<PlaceMatch> = if alert.is_nationwide {
            Vec::new()
        } else {
            alert
                .cities
                .iter()
                .filter_map(|c| {
                    let r = self.rules.iter().find(|r| r.matches_city(&alert, c))?;
                    r.names_places().then(|| PlaceMatch { id: c.id, by_area: r.city_ids.is_empty(), rule: r.name.clone() })
                })
                .collect()
        };
        if let Some(report) = self.board.apply_alert_matched(&alert, &matched) {
            if report.empty {
                self.diag.ignored_clears = self.diag.ignored_clears.saturating_add(1);
                eprintln!("warroom: all-clear names no place (no ids, no names); ignored, the board is unchanged");
            }
            if report.unresolved > 0 {
                self.diag.unresolved_clear_ids = self.diag.unresolved_clear_ids.saturating_add(report.unresolved as u64);
                eprintln!("warroom: all-clear names {} place(s) the catalog does not know; they clear nothing", report.unresolved);
            }
        }
        self.feed.insert(0, feed_item_from_alert(&alert));
        if self.feed.len() > FEED_CAP {
            self.feed.truncate(FEED_CAP);
        }
        self.diag.frames_ok = self.diag.frames_ok.saturating_add(1);
        self.diag.acted = self.diag.acted.saturating_add(1);
        self.diag.last_decision = format!(
            "{} {} pr={} rule={} popup={} sound={}",
            alert.threat.as_str(),
            if alert.is_nationwide {
                "nationwide"
            } else {
                "local"
            },
            decision.priority.as_str(),
            decision.matched_rule_id.as_deref().unwrap_or("-"),
            decision.popup,
            decision.sound_id,
        );

        Some(IngestOutcome {
            duplicate: false,
            alert,
            decision,
        })
    }

    fn materialize(&self, draft: AlertDraft, now_ms: i64) -> Alert {
        let mut cities = if draft.kind == FrameKind::System && !draft.city_ids.is_empty() {
            self.cities.resolve_ids(&draft.city_ids)
        } else {
            self.cities.resolve_names(&draft.names_he)
        };
        // A message may carry both ids and real names: the places are the union, so a mixed clear clears
        // every place it names however it names them (and an id-only or name-only one is unchanged).
        if draft.kind == FrameKind::System && !draft.city_ids.is_empty() {
            for extra in self.cities.resolve_names(&draft.names_he) {
                if !cities.iter().any(|c| c.id == extra.id) {
                    cities.push(extra);
                }
            }
        } else if cities.is_empty() && draft.names_he.iter().any(|n| !n.starts_with('#')) {
            // Prefer names when the id list resolved nothing and names are real.
            cities = self.cities.resolve_names(&draft.names_he);
        }
        let mut names = draft.names_he;
        // A structured message (citiesIds) names its places by "#id". Once the catalog has
        // resolved them, the feed and history should carry the real names, or the event can
        // never be matched to the places on the board. Ids the catalog does not know stay as
        // markers so an all-clear for them is still not a general clear.
        if draft.kind == FrameKind::System && !draft.city_ids.is_empty() && !cities.is_empty() {
            let mut resolved: Vec<String> = cities.iter().map(|c| c.he.clone()).collect();
            resolved.extend(names.iter().filter(|n| n.starts_with('#') && !cities.iter().any(|c| format!("#{}", c.id) == **n)).cloned());
            names = resolved;
        }
        if names.is_empty() {
            names = cities.iter().map(|c| c.he.clone()).collect();
        }
        Alert {
            id: Uuid::new_v4().to_string(),
            notification_id: draft.notification_id,
            time_ms: draft.time_ms,
            receipt_ms: now_ms,
            threat: draft.threat,
            feed_id: draft.feed_id,
            is_nationwide: draft.is_nationwide,
            city_names_he: names,
            cities,
            is_drill: draft.is_drill,
            system_text: draft.system_text,
            priority: draft.threat.base_severity(),
            matched_rule_id: None,
        }
    }
}

impl IngestOutcome {
    pub fn summary(&self) -> AlertSummary {
        AlertSummary {
            id: self.alert.id.clone(),
            threat: self.alert.threat,
            priority: self.decision.priority,
            is_drill: self.alert.is_drill,
            is_nationwide: self.alert.is_nationwide,
            city_ids: self.alert.cities.iter().map(|c| c.id).collect(),
            receipt_ms: self.alert.receipt_ms,
            matched_rule_id: self.decision.matched_rule_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cities::CityIndex;
    use crate::parse::{parse_frame, FrameOutcome};

    fn index() -> CityIndex {
        CityIndex::from_json(
            r#"{"cities":{
                "חיפה":{"id":1,"he":"חיפה","en":"Haifa","area":1,"countdown":30,"lat":32.8,"lng":34.99},
                "אשדוד":{"id":2,"he":"אשדוד","en":"Ashdod","area":2,"countdown":45,"lat":31.8,"lng":34.65}
            },"areas":{}}"#
            .as_bytes(),
        )
        .unwrap()
    }

    fn pipeline() -> Pipeline {
        Pipeline::new(index(), crate::rules::seed_rules(), EngineSettings::default())
    }

    #[test]
    fn a_structured_message_carries_resolved_names_into_the_feed_and_keeps_unknown_ids_as_markers() {
        let mut p = pipeline();
        let raw = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":0,"citiesIds":[1,999]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(raw, 1_000) else {
            panic!("parse");
        };
        let out = p.ingest_draft(d, 1_000).unwrap();
        assert_eq!(out.alert.city_names_he, vec!["חיפה".to_string(), "#999".to_string()]);
        assert!(p.board().get(1).is_some());
    }

    /// Two places on the board (Haifa 1, Ashdod 2) and one frame ingested at `t`.
    fn two_active() -> Pipeline {
        let mut p = pipeline();
        let raw = r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה","אשדוד"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(raw, 1_000) else { panic!("parse") };
        p.ingest_draft(d, 1_000).unwrap();
        assert_eq!(p.board().len(), 2);
        p
    }

    fn ingest(p: &mut Pipeline, raw: &str, t: i64) {
        let FrameOutcome::Alert(d) = parse_frame(raw, t) else { panic!("parse") };
        p.ingest_draft(d, t).unwrap();
    }

    fn cleared(p: &Pipeline, id: i64) -> bool {
        p.board().get(id).unwrap().cleared_at_ms.is_some()
    }

    #[test]
    fn only_a_rule_that_names_places_marks_a_place_as_matched() {
        // the seed rules are catch-alls: nothing is matched
        let p = two_active();
        assert!(p.board().cities().all(|c| !c.matched));
        // a rule for Ashdod (id 2) marks Ashdod only, and the first rule that matches a place decides
        let mut rules = crate::rules::seed_rules();
        let mut watch = rules.iter().find(|r| r.id == "seed-control-active").unwrap().clone();
        watch.id = "watch".into();
        watch.name = "Home".into();
        watch.threat_kinds = Vec::new();
        watch.city_ids = vec![2];
        watch.enabled = true;
        rules.insert(0, watch);
        let mut p = Pipeline::new(index(), rules, EngineSettings::default());
        ingest(&mut p, r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה","אשדוד"]}}"#, 1_000);
        assert!(p.board().get(2).unwrap().matched);
        assert!(!p.board().get(1).unwrap().matched);
    }

    #[test]
    fn an_ids_only_clear_of_one_place_leaves_the_others() {
        let mut p = two_active();
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[1]}}"#, 2_000);
        assert!(cleared(&p, 1));
        assert!(!cleared(&p, 2), "Ashdod is still active");
    }

    #[test]
    fn a_clear_by_a_moved_or_retired_id_clears_that_place_only() {
        let legacy = r#"{"retired":[{"id":500,"he":"ישן","en":"Old","area":3,"countdown":30,"lat":31.0,"lng":34.0}],"moved":{"700":2}}"#;
        let mut p = Pipeline::new(index().with_legacy(legacy.as_bytes()).unwrap(), crate::rules::seed_rules(), EngineSettings::default());
        ingest(&mut p, r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה","אשדוד","ישן"]}}"#, 1_000);
        assert_eq!(p.board().len(), 3);
        // 700 is the old id of Ashdod (moved to 2): it clears Ashdod, not Haifa or the retired place
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[700]}}"#, 2_000);
        assert!(cleared(&p, 2) && !cleared(&p, 1) && !cleared(&p, 500));
        // 500 is a retired place: still resolved, clears only it
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[500]}}"#, 3_000);
        assert!(cleared(&p, 500) && !cleared(&p, 1));
    }

    #[test]
    fn an_unknown_id_is_ignored_and_counted() {
        let mut p = two_active();
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[999]}}"#, 2_000);
        assert!(!cleared(&p, 1) && !cleared(&p, 2), "an id nobody knows clears nothing");
        assert_eq!(p.diag.unresolved_clear_ids, 1);
        // a known and an unknown id together: the known one clears, the unknown one is counted
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[2,998]}}"#, 3_000);
        assert!(cleared(&p, 2) && !cleared(&p, 1));
        assert_eq!(p.diag.unresolved_clear_ids, 2);
    }

    #[test]
    fn a_clear_with_ids_and_names_clears_both_and_nothing_else() {
        let mut p = pipeline();
        let raw = r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה","אשדוד"]}}"#;
        ingest(&mut p, raw, 1_000);
        ingest(&mut p, r#"{"type":"ALERT","data":{"time":101,"threat":5,"cities":["חיפה"]}}"#, 1_100);
        // ids name Haifa, names name Ashdod
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[1],"cities":["אשדוד"]}}"#, 2_000);
        assert!(cleared(&p, 1) && cleared(&p, 2));
        // a third place that is not named stays
        let mut q = pipeline();
        ingest(&mut q, r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה","אשדוד"]}}"#, 1_000);
        ingest(&mut q, r##"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[1],"cities":["#999"]}}"##, 2_000);
        assert!(cleared(&q, 1) && !cleared(&q, 2));
    }

    #[test]
    fn a_clear_that_names_nothing_does_not_wipe_the_board() {
        let mut p = two_active();
        // structured, no ids and no names
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1}}"#, 2_000);
        // text only, nothing structured
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"titleHe":"סיום אירוע"}}"#, 3_000);
        assert!(!cleared(&p, 1) && !cleared(&p, 2));
        assert_eq!(p.diag.ignored_clears, 1, "the text-only one is the empty clear; the structured-empty one carries a marker");
        assert_eq!(p.diag.unresolved_clear_ids, 1);
        // an explicit general clear still ends everything
        ingest(&mut p, r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"cities":["רחבי הארץ"]}}"#, 4_000);
        assert!(cleared(&p, 1) && cleared(&p, 2));
    }

    #[test]
    fn exact_replay_is_dropped_and_a_new_second_is_not() {
        let mut p = pipeline();
        let raw = r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה"]}}"#;
        let FrameOutcome::Alert(d1) = parse_frame(raw, 5_000) else {
            panic!("parse");
        };
        let FrameOutcome::Alert(d2) = parse_frame(raw, 5_000) else {
            panic!("parse");
        };
        assert!(p.ingest_draft(d1, 5_000).is_some());
        assert!(p.ingest_draft(d2, 6_000).is_none());
        assert_eq!(p.diag.duplicates, 1);
        assert_eq!(p.board().len(), 1);

        let later = r#"{"type":"ALERT","data":{"time":101,"threat":0,"cities":["חיפה"]}}"#;
        let FrameOutcome::Alert(d3) = parse_frame(later, 7_000) else {
            panic!("parse");
        };
        assert!(p.ingest_draft(d3, 7_000).is_some());
        assert_eq!(p.diag.acted, 2);
    }

    #[test]
    fn bad_frame_does_not_stick_and_clear_removes_the_city() {
        let mut p = pipeline();
        p.note_frame_bad("nope");
        let raw = r#"{"type":"ALERT","data":{"time":50,"threat":"2","isDrill":1,"cities":["חיפה","אין עיר"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(raw, 1_000) else {
            panic!("parse");
        };
        let out = p.ingest_draft(d, 1_000).unwrap();
        assert_eq!(out.alert.threat, ThreatKind::TerrorInfiltration);
        assert!(out.alert.is_drill);
        assert_eq!(out.alert.cities.len(), 1);
        assert_eq!(p.diag.unmapped_cities, 1);
        // Drill does not match the nationwide seed (not nationwide) so baseline.
        assert_eq!(out.decision.sound_id, "early_warning");
        assert!(p.board().get(1).is_some());

        let clear = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[1]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(clear, 2_000) else {
            panic!("parse");
        };
        let out = p.ingest_draft(d, 2_000).unwrap();
        assert_eq!(out.alert.threat, ThreatKind::AllClear);
        assert!(!out.decision.play_sound);
        // The all-clear marks the city "event over"; the board drops it after the hold.
        assert_eq!(p.board().get(1).unwrap().cleared_at_ms, Some(2_000));
        assert!(p.expire(2_000 + crate::model::CLEAR_HOLD_MS).changed);
        assert!(p.board().get(1).is_none());
    }

    #[test]
    fn general_clear_and_nationwide_receipt_ttl() {
        let mut p = pipeline();
        let a = r#"{"type":"ALERT","data":{"time":10,"threat":0,"cities":["חיפה"]}}"#;
        let b = r#"{"type":"ALERT","data":{"time":11,"threat":5,"cities":["אשדוד"]}}"#;
        let n = r#"{"type":"ALERT","data":{"time":12,"threat":0,"cities":["רחבי הארץ"]}}"#;
        for (raw, t) in [(a, 1_000i64), (b, 1_100), (n, 1_200)] {
            let FrameOutcome::Alert(d) = parse_frame(raw, t) else {
                panic!("parse");
            };
            p.ingest_draft(d, t).unwrap();
        }
        assert!(p.board().nationwide().is_some());
        assert_eq!(p.board().len(), 2);
        let early = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":0,"titleHe":"בדקות הקרובות","cities":["רחבי הארץ"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(early, 2_000) else {
            panic!("parse");
        };
        p.ingest_draft(d, 2_000).unwrap();
        assert_eq!(
            p.board().nationwide().unwrap().class,
            crate::model::AlertClass::Active
        );

        let clear = r#"{"type":"SYSTEM_MESSAGE","data":{"titleHe":"סיום אירוע"}}"#;
        let FrameOutcome::Alert(d) = parse_frame(clear, 3_000) else {
            panic!("parse");
        };
        // A text-only clear that names no place is ambiguous, not a general clear: it changes nothing
        // The nationwide overlay and every place stay.
        p.ingest_draft(d, 3_000).unwrap();
        assert!(p.board().nationwide().is_some());
        assert!(p.board().cities().all(|c| c.cleared_at_ms.is_none()));
        assert_eq!(p.diag.ignored_clears, 1);
        // A clear that names the whole country ends everything.
        let general = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"cities":["רחבי הארץ"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(general, 3_500) else {
            panic!("parse");
        };
        p.ingest_draft(d, 3_500).unwrap();
        assert!(p.board().nationwide().is_none());
        assert!(p.board().cities().all(|c| c.cleared_at_ms == Some(3_500)));
        assert!(p.expire(3_500 + crate::model::CLEAR_HOLD_MS).changed);
        assert!(p.board().is_empty());
        assert!(p.feed_groups().iter().all(|g| g.ended));
    }

    #[test]
    fn a_city_that_never_gets_an_all_clear_is_closed_in_the_feed_after_an_hour() {
        let mut p = pipeline();
        let a = r#"{"type":"ALERT","data":{"time":10,"threat":0,"cities":["חיפה"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(a, 1_000) else {
            panic!("parse");
        };
        p.ingest_draft(d, 1_000).unwrap();
        assert!(!p.feed_groups()[0].ended);
        let report = p.expire(1_000 + crate::model::STALE_MS);
        assert_eq!(report.stale, vec!["חיפה".to_string()]);
        let groups = p.feed_groups();
        assert!(groups[0].ended && groups[0].stale);
        assert!(p.board().get(1).is_none());
    }

    #[test]
    fn nonconventional_floor_on_the_live_path() {
        let mut p = pipeline();
        let raw = r#"{"type":"ALERT","data":{"time":10,"threat":7,"cities":["אשדוד"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(raw, 9_000) else {
            panic!("parse");
        };
        let out = p.ingest_draft(d, 9_000).unwrap();
        assert_eq!(out.decision.priority, crate::model::AlertPriority::Critical);
        assert!(out.decision.popup && out.decision.focus_window);
        assert_eq!(out.decision.sound_id, "threat0");
    }

    #[test]
    fn flood_keeps_every_unique_alert_and_drops_replays() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/data/cities.json");
        let index = CityIndex::from_json(&std::fs::read(&path).unwrap()).unwrap();
        let names: Vec<String> = index.cities().iter().take(400).map(|c| c.he.clone()).collect();
        let mut pipeline = Pipeline::new(
            index,
            crate::rules::seed_rules(),
            crate::rules::EngineSettings::default(),
        );
        let n = 2000usize;
        let started = std::time::Instant::now();
        let mut kept = 0usize;
        for i in 0..n {
            let name = &names[i % names.len()];
            let raw = format!(
                r#"{{"type":"ALERT","data":{{"time":{},"threat":0,"cities":[{name:?}]}}}}"#,
                1_000_000 + i
            );
            let FrameOutcome::Alert(draft) = parse_frame(&raw, i as i64) else {
                panic!("parse {i}");
            };
            if pipeline
                .ingest_draft(draft, 10_000_000 + i as i64)
                .is_some()
            {
                kept += 1;
            }
        }
        let elapsed = started.elapsed();
        let mut dropped = 0usize;
        for i in 0..500 {
            let name = &names[i % names.len()];
            let raw = format!(
                r#"{{"type":"ALERT","data":{{"time":{},"threat":0,"cities":[{name:?}]}}}}"#,
                1_000_000 + i
            );
            let FrameOutcome::Alert(draft) = parse_frame(&raw, i as i64) else {
                panic!("replay {i}");
            };
            if pipeline
                .ingest_draft(draft, 10_000_000 + i as i64)
                .is_none()
            {
                dropped += 1;
            }
        }
        let per_sec = n as f64 / elapsed.as_secs_f64();
        eprintln!(
            "rust flood {n} unique in {elapsed:?} ({per_sec:.0}/s), active={}, feed={}, replays dropped {dropped}",
            pipeline.board().len(),
            pipeline.feed_groups().len()
        );
        assert_eq!(kept, n);
        assert_eq!(dropped, 500);
        assert_eq!(pipeline.board().len(), names.len());
        assert!(pipeline.feed_groups().len() <= crate::model::FEED_CAP);
    }

    #[test]
    fn dedup_is_bounded_and_dedupes_across_dual_sources() {
        let mut p = pipeline();
        let draft = AlertDraft {
            kind: FrameKind::Alert,
            notification_id: Some("n1".into()),
            time_ms: 1_700_000_000_000,
            threat: ThreatKind::RedAlert,
            feed_id: Some(0),
            names_he: vec!["תל אביב".into()],
            unknown_threat: false,
            city_ids: vec![],
            is_drill: false,
            is_nationwide: false,
            system_text: None,
        };
        // First source delivers alert -> ingested.
        assert!(p.ingest_draft(draft.clone(), 1_000).is_some());
        // Second source delivers same alert 50 ms later -> deduped.
        assert!(p.ingest_draft(draft.clone(), 1_050).is_none());
        // Same alert delivered again after a switchover 5 s later -> still deduped.
        assert!(p.ingest_draft(draft, 6_000).is_none());
        assert_eq!(p.diag.acted, 1);
        assert_eq!(p.diag.duplicates, 2);

        // Hard bound: inserting more than DEDUP_CAP distinct alerts caps the table size.
        for i in 0..(DEDUP_CAP + 64) {
            let d = AlertDraft {
                kind: FrameKind::Alert,
                notification_id: None,
                time_ms: 1_700_000_000_000 + (i as i64 + 10) * 1000,
                threat: ThreatKind::RedAlert,
                feed_id: Some(0),
                names_he: vec!["תל אביב".into()],
            unknown_threat: false,
                city_ids: vec![],
                is_drill: false,
                is_nationwide: false,
                system_text: None,
            };
            let _ = p.ingest_draft(d, 10_000 + i as i64);
        }
        assert!(p.dedup.len() <= DEDUP_CAP);
        assert!(p.dedup_order.len() <= DEDUP_CAP);
    }

    #[test]
    fn an_early_warning_repeat_stays_deduped_for_120_seconds() {
        let mut p = pipeline();
        let draft = AlertDraft {
            kind: FrameKind::System,
            notification_id: Some("ew-1".into()),
            time_ms: 1_700_000_000_000,
            threat: ThreatKind::EarlyWarning,
            feed_id: None,
            names_he: vec![],
            unknown_threat: false,
            city_ids: vec![722, 724, 742, 783],
            is_drill: false,
            is_nationwide: false,
            system_text: Some("התרעה מקדימה".into()),
        };
        assert!(p.ingest_draft(draft.clone(), 1_000).is_some(), "first early warning is new");
        assert!(p.ingest_draft(draft.clone(), 1_000 + 119_000).is_none(), "repeat inside 120 s is a duplicate");
        assert!(p.ingest_draft(draft, 1_000 + 120_001).is_some(), "the same early warning after the window is new again");
    }


    #[test]
    fn early_warning_after_live_red_alert_is_kept_on_the_board() {
        let mut p = pipeline();
        let red = r#"{"type":"ALERT","data":{"time":100,"threat":0,"cities":["חיפה"]}}"#;
        let FrameOutcome::Alert(d) = parse_frame(red, 1_000) else { panic!("parse red") };
        p.ingest_draft(d, 1_000).unwrap();
        let ew = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":0,"time":200,"titleHe":"התרעה מקדימה","citiesIds":[1],"notificationId":"ew-after-red"}}"#;
        let FrameOutcome::Alert(d) = parse_frame(ew, 2_000) else { panic!("parse ew") };
        p.ingest_draft(d, 2_000).unwrap();
        let threats: Vec<_> = p.board().at(1).map(|c| c.threat).collect();
        assert!(threats.contains(&ThreatKind::RedAlert), "{threats:?}");
        assert!(threats.contains(&ThreatKind::EarlyWarning), "{threats:?}");
    }

}
