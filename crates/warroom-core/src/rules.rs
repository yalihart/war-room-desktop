//! Priority rules.
//!
//! List order is precedence. The first rule that matches a city wins for that
//! city. There is no hidden specificity score. The frame's one-shot outputs
//! (sound, popup, focus, priority) come from the highest-priority match in
//! the frame. Announcements are the union of every city whose own rule asked
//! to be read.
//!
//! Non-conventional threats cannot be demoted. Unmatched alerts still play
//! the baseline tone. All-clear never plays the siren.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cities::City;
use crate::model::{Alert, AlertPriority, ThreatKind, SOUND_SILENT};

#[derive(Clone, Debug, PartialEq)]
pub struct AlertDecision {
    pub priority: AlertPriority,
    pub popup: bool,
    pub focus_window: bool,
    pub play_sound: bool,
    pub sound_id: String,
    pub volume: f32,
    pub muted: bool,
    pub announce_cities: bool,
    /// `None` means every resolved city. `Some` is the subset whose own rule
    /// requested an announcement.
    pub announce_city_ids: Option<Vec<i64>>,
    pub matched_rule_id: Option<String>,
    /// The matched rule's sound sequence, resolved (`sound_id` is its first sound). Empty: play `sound_id` once.
    pub sequence: Vec<SoundPlay>,
    /// The matched rule asks for its sound to repeat until the alert is acknowledged.
    pub repeat_until_ack: bool,
    /// Set when a rule requested the event-over voice. Holds the generic sound to use instead
    /// for a simulator or test alert, or `SOUND_SILENT` when that generic sound is off.
    pub event_over_fallback: Option<String>,
    /// The winning rule's playback order (spec 27).
    pub playback_order: Vec<Part>,
    /// The winning rule speaks the alert type.
    pub announce_alert_type: bool,
    /// The alert's threat, for the alert-type clip.
    pub threat: ThreatKind,
    /// The feed marked the alert as a drill.
    pub is_drill: bool,
}

#[derive(Clone, Debug)]
pub struct EngineSettings {
    pub globally_muted: bool,
    pub mute_unmatched: bool,
    pub alert_sound: String,
    pub baseline_sound: String,
    pub all_clear_sound: String,
    pub silent_exit: bool,
    pub alert_volume: f32,
    pub baseline_volume: f32,
    pub all_clear_volume: f32,
    pub master_volume: f32,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            globally_muted: false,
            mute_unmatched: false,
            alert_sound: "threat0".into(),
            baseline_sound: "early_warning".into(),
            all_clear_sound: "event_ended".into(),
            silent_exit: true,
            alert_volume: 1.0,
            baseline_volume: 0.5,
            all_clear_volume: 0.3,
            master_volume: 1.0,
        }
    }
}

impl EngineSettings {
    pub fn clamp(&mut self) {
        self.alert_volume = clamp01(self.alert_volume);
        self.baseline_volume = clamp01(self.baseline_volume);
        self.all_clear_volume = clamp01(self.all_clear_volume);
        self.master_volume = clamp01(self.master_volume);
        if self.alert_sound.is_empty() {
            self.alert_sound = "threat0".into();
        }
        if self.baseline_sound.is_empty() {
            self.baseline_sound = "early_warning".into();
        }
        if self.all_clear_sound.is_empty() {
            self.all_clear_sound = "event_ended".into();
        }
    }
}

fn clamp01(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

/// Conditions are ANDed across categories. Within a category the match is an OR.
/// An empty category means "any".
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PriorityRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub locked: bool,
    pub city_ids: Vec<i64>,
    pub area_codes: Vec<i64>,
    pub threat_kinds: Vec<ThreatKind>,
    pub nationwide_only: bool,
    pub match_drills: bool,
    pub priority: AlertPriority,
    pub popup: bool,
    pub focus_window: bool,
    pub play_sound: bool,
    pub sound_asset: Option<String>,
    /// How many times the first sound plays back to back (1 to `MAX_REPEAT`), and the quiet after it (seconds).
    #[serde(skip_serializing_if = "is_one")]
    pub sound_repeat: u8,
    #[serde(skip_serializing_if = "is_zero")]
    pub sound_pause_s: u16,
    /// The rest of the rule's sound sequence, played in order after the first sound.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub then_sounds: Vec<SoundStep>,
    /// The sound starts again, a few seconds after it ends, until the alert is acknowledged (or `REPEAT_CAP_S`).
    #[serde(skip_serializing_if = "is_false")]
    pub repeat_until_ack: bool,
    pub volume: f32,
    pub announce_cities: bool,
    /// Play the event-over sound when an all-clear covers this rule's places.
    pub event_over_sound: bool,
    /// The order of the three playback parts (spec 27). Missing in older files: Sound, Alert type, Place names.
    #[serde(default = "legacy_playback_order")]
    pub playback_order: Vec<Part>,
    /// Speak the alert type ("אזעקה", ...). Off for rules saved before this field existed.
    #[serde(default)]
    pub announce_alert_type: bool,
}

/// One part of a rule's playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Part {
    Sound,
    AlertType,
    Places,
}

impl Part {
    pub const ALL: [Part; 3] = [Part::Sound, Part::AlertType, Part::Places];
}

pub fn legacy_playback_order() -> Vec<Part> {
    vec![Part::Sound, Part::AlertType, Part::Places]
}

/// Keep the first occurrence of each part and append the missing ones in the default order.
pub fn normalize_playback_order(order: &[Part]) -> Vec<Part> {
    let mut out: Vec<Part> = Vec::with_capacity(3);
    for p in order {
        if !out.contains(p) {
            out.push(*p);
        }
    }
    for p in Part::ALL {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The saved `playbackOrder`, read leniently: missing, malformed or with an unknown part gives the legacy order.
fn playback_order_from_value(value: &Value) -> Vec<Part> {
    let Some(v) = value.get("playbackOrder") else { return legacy_playback_order() };
    let Some(items) = v.as_array() else { return legacy_playback_order() };
    let mut out = Vec::new();
    for item in items {
        match item.as_str() {
            Some("sound") => out.push(Part::Sound),
            Some("alertType") => out.push(Part::AlertType),
            Some("places") => out.push(Part::Places),
            _ => return legacy_playback_order(),
        }
    }
    normalize_playback_order(&out)
}

impl PriorityRule {
    /// Whether a part is switched on.
    pub fn part_on(&self, part: Part) -> bool {
        match part {
            Part::Sound => self.play_sound,
            Part::AlertType => self.announce_alert_type,
            Part::Places => self.announce_cities,
        }
    }

    pub fn set_part(&mut self, part: Part, on: bool) {
        match part {
            Part::Sound => self.play_sound = on,
            Part::AlertType => self.announce_alert_type = on,
            Part::Places => self.announce_cities = on,
        }
    }

    /// The parts that are on, in playback order.
    pub fn enabled_parts(&self) -> Vec<Part> {
        normalize_playback_order(&self.playback_order).into_iter().filter(|p| self.part_on(*p)).collect()
    }

    /// True when the rule plays through the path older versions used: legacy order, alert type off.
    pub fn legacy_playback(&self) -> bool {
        !self.announce_alert_type && normalize_playback_order(&self.playback_order) == legacy_playback_order()
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A sound that repeats until it is acknowledged stops by itself after this long, so an empty room does not sound
/// for hours.
pub const REPEAT_CAP_S: u64 = 300;
/// The quiet between two rounds of a repeating sound.
pub const REPEAT_GAP_S: u64 = 3;

fn is_one(n: &u8) -> bool {
    *n == 1
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

/// Most steps a rule's sound sequence holds, the most a step repeats, the longest pause after a step.
pub const MAX_SOUND_STEPS: usize = 8;
pub const MAX_REPEAT: u8 = 9;
pub const MAX_PAUSE_S: u16 = 60;

/// One step of a rule's sound sequence: a sound, played `repeat` times back to back, then `pause_s` of quiet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SoundStep {
    /// A catalog id; None is the alert sound from Settings.
    pub sound: Option<String>,
    pub repeat: u8,
    pub pause_s: u16,
}

impl Default for SoundStep {
    fn default() -> Self {
        Self { sound: None, repeat: 1, pause_s: 0 }
    }
}

impl SoundStep {
    /// Within range: 1..=MAX_REPEAT plays, 0..=MAX_PAUSE_S seconds; an empty id is the alert sound.
    pub fn clamped(self) -> Self {
        Self {
            sound: self.sound.filter(|s| !s.trim().is_empty()),
            repeat: self.repeat.clamp(1, MAX_REPEAT),
            pause_s: self.pause_s.min(MAX_PAUSE_S),
        }
    }
}

/// A step as the audio thread plays it: the sound resolved to a catalog id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundPlay {
    pub sound_id: String,
    pub repeat: u8,
    pub pause_s: u16,
}

impl PriorityRule {
    /// Whether this rule wants an event-over sound for an all-clear. Only cities listed explicitly in
    /// `city_ids` count. An all-clear carries no threat, so `threat_kinds` is ignored.
    pub fn plays_event_over(&self, alert: &Alert) -> bool {
        if !self.enabled || !self.event_over_sound || self.city_ids.is_empty() {
            return false;
        }
        if alert.is_nationwide {
            return true;
        }
        if self.nationwide_only {
            return false;
        }
        alert.cities.iter().any(|c| self.city_ids.contains(&c.id))
    }

    /// The whole sound sequence: the first sound (with its repeat and pause), then `then_sounds`.
    pub fn sound_steps(&self) -> Vec<SoundStep> {
        let first = SoundStep { sound: self.sound_asset.clone(), repeat: self.sound_repeat, pause_s: self.sound_pause_s };
        std::iter::once(first).chain(self.then_sounds.iter().cloned()).collect()
    }

    /// Set the sequence from a list of steps (the first becomes the rule's sound). An empty list is one play of the
    /// alert sound. At most `MAX_SOUND_STEPS`, each clamped.
    pub fn set_sound_steps(&mut self, steps: Vec<SoundStep>) {
        let mut it = steps.into_iter().take(MAX_SOUND_STEPS).map(SoundStep::clamped);
        let first = it.next().unwrap_or_default();
        self.sound_asset = first.sound;
        self.sound_repeat = first.repeat;
        self.sound_pause_s = first.pause_s;
        self.then_sounds = it.collect();
    }

    /// More than one play: a repeat, or more than one step.
    pub fn has_sequence(&self) -> bool {
        self.sound_repeat > 1 || !self.then_sounds.is_empty()
    }

    pub fn matches(&self, alert: &Alert) -> bool {
        if !self.enabled {
            return false;
        }
        if alert.is_drill && !self.match_drills {
            return false;
        }
        if self.nationwide_only && !alert.is_nationwide {
            return false;
        }
        if !self.threat_kinds.is_empty() && !self.threat_kinds.contains(&alert.threat) {
            return false;
        }
        if !self.city_ids.is_empty() || !self.area_codes.is_empty() {
            let touched_city = alert.cities.iter().any(|c| self.city_ids.contains(&c.id));
            let touched_area = alert.cities.iter().any(|c| self.area_codes.contains(&c.area));
            if !touched_city && !touched_area && !alert.is_nationwide {
                return false;
            }
        }
        true
    }

    /// A rule limits itself by cities OR by areas, never both. Keeps the list
    /// the operator chose (`prefer_areas`) and clears the other.
    pub fn enforce_exclusive_places(&mut self, prefer_areas: bool) {
        if prefer_areas {
            self.city_ids.clear();
        } else {
            self.area_codes.clear();
        }
    }

    /// The rule names places (cities or areas), so a match is the operator's own watch-list, not a catch-all.
    pub fn names_places(&self) -> bool {
        !self.city_ids.is_empty() || !self.area_codes.is_empty()
    }

    pub fn matches_city(&self, alert: &Alert, city: &City) -> bool {
        if !self.enabled {
            return false;
        }
        if alert.is_drill && !self.match_drills {
            return false;
        }
        if self.nationwide_only && !alert.is_nationwide {
            return false;
        }
        if !self.threat_kinds.is_empty() && !self.threat_kinds.contains(&alert.threat) {
            return false;
        }
        if !self.city_ids.is_empty() || !self.area_codes.is_empty() {
            let hit = self.city_ids.contains(&city.id)
                || self.area_codes.contains(&city.area)
                || alert.is_nationwide;
            if !hit {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RuleDto {
    id: String,
    name: String,
    enabled: bool,
    locked: bool,
    city_ids: Vec<i64>,
    area_codes: Vec<i64>,
    threat_kinds: Vec<String>,
    nationwide_only: bool,
    match_drills: bool,
    priority: String,
    popup: bool,
    focus_window: bool,
    play_sound: bool,
    sound_asset: Option<String>,
    sound_repeat: u8,
    sound_pause_s: u16,
    then_sounds: Vec<SoundStep>,
    repeat_until_ack: bool,
    volume: f32,
    announce_cities: bool,
    /// `None` when an older file has no such field; the default then depends on the rule.
    event_over_sound: Option<bool>,
    #[serde(default)]
    announce_alert_type: bool,
}

impl Default for RuleDto {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Rule".into(),
            enabled: true,
            locked: false,
            city_ids: Vec::new(),
            area_codes: Vec::new(),
            threat_kinds: Vec::new(),
            nationwide_only: false,
            match_drills: false,
            priority: "high".into(),
            popup: true,
            focus_window: true,
            play_sound: true,
            sound_asset: None,
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: false,
            announce_alert_type: false,
            event_over_sound: None,
        }
    }
}

/// Stable id of the "Control room — active" starter rule.
pub const CONTROL_ACTIVE_RULE_ID: &str = "seed-control-active";

/// Default of the event-over toggle. Only "Control room — active" starts on.
/// The stable id wins over the name, so renaming the rule does not change its default.
pub fn default_event_over_sound(id: &str, name: &str) -> bool {
    if id == CONTROL_ACTIVE_RULE_ID {
        return true;
    }
    if id == "seed-control-preemptive" || id == NATIONWIDE_RULE_ID {
        return false;
    }
    // Fallback for legacy rules that carry the control-room name under another id.
    let normalized = name
        .replace(['—', '–', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    matches!(
        normalized.as_str(),
        "control room active"
            | "חדר בקרה פעיל"
            | "חדר הבקרה פעיל"
            | "חדר שליטה פעיל"
            | "חדר מלחמה פעיל"
    )
}

impl PriorityRule {
    pub fn from_value(value: &Value) -> Option<Self> {
        let dto: RuleDto = serde_json::from_value(value.clone()).ok()?;
        let event_over_sound = dto
            .event_over_sound
            .unwrap_or_else(|| default_event_over_sound(&dto.id, &dto.name));
        if dto.id.trim().is_empty() {
            return None;
        }
        let threat_kinds = dto
            .threat_kinds
            .iter()
            .map(|s| ThreatKind::parse(s))
            .filter(|k| *k != ThreatKind::Unknown || dto.threat_kinds.iter().any(|s| s == "unknown"))
            .collect();
        Some(Self {
            id: dto.id,
            name: if dto.name.is_empty() {
                "Rule".into()
            } else {
                dto.name
            },
            enabled: dto.enabled,
            locked: dto.locked,
            city_ids: dto.city_ids,
            area_codes: dto.area_codes,
            threat_kinds,
            nationwide_only: dto.nationwide_only,
            match_drills: dto.match_drills,
            priority: AlertPriority::parse(&dto.priority),
            popup: dto.popup,
            focus_window: dto.focus_window,
            play_sound: dto.play_sound,
            sound_asset: dto.sound_asset.filter(|s| !s.is_empty()),
            sound_repeat: dto.sound_repeat.clamp(1, MAX_REPEAT),
            sound_pause_s: dto.sound_pause_s.min(MAX_PAUSE_S),
            then_sounds: dto.then_sounds.into_iter().take(MAX_SOUND_STEPS - 1).map(SoundStep::clamped).collect(),
            repeat_until_ack: dto.repeat_until_ack,
            volume: dto.volume.clamp(0.0, 1.0),
            announce_cities: dto.announce_cities,
            playback_order: playback_order_from_value(value),
            announce_alert_type: dto.announce_alert_type,
            event_over_sound,
        })
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Starter set. Control-room templates stay disabled until the operator adds
/// cities. A nationwide rule is enabled. Everything else falls through to the
/// baseline tone.
/// The one locked rule: nationwide alerts. It is always first in the list, so a nationwide alert uses it before any
/// place rule (a place rule also matches a nationwide alert, since the place is inside the country). It cannot be
/// moved or deleted; its settings can be edited and it can be switched off.
pub const NATIONWIDE_RULE_ID: &str = "seed-nationwide";

/// Put the nationwide rule first and lock it, adding it back when the list lacks it. Only it is locked.
pub fn ensure_nationwide_first(rules: &mut Vec<PriorityRule>) {
    let mut rule = match rules.iter().position(|r| r.id == NATIONWIDE_RULE_ID) {
        Some(i) => rules.remove(i),
        None => starter_rules().into_iter().find(|r| r.id == NATIONWIDE_RULE_ID).expect("the starter list has the nationwide rule"),
    };
    rule.locked = true;
    rule.nationwide_only = true;
    for r in rules.iter_mut() {
        r.locked = false;
    }
    rules.insert(0, rule);
}

/// The starter rules: the nationwide rule (first, locked) and two control-room rules, off until set up.
pub fn seed_rules() -> Vec<PriorityRule> {
    let mut rules = starter_rules();
    ensure_nationwide_first(&mut rules);
    rules
}

fn starter_rules() -> Vec<PriorityRule> {
    vec![
        PriorityRule {
            id: "seed-control-active".into(),
            name: "Control room — active".into(),
            enabled: false,
            locked: false,
            city_ids: Vec::new(),
            area_codes: Vec::new(),
            threat_kinds: vec![
                ThreatKind::RedAlert,
                ThreatKind::TerrorInfiltration,
                ThreatKind::HostileAircraft,
                ThreatKind::NonConventional,
                ThreatKind::Unknown,
            ],
            nationwide_only: false,
            match_drills: false,
            priority: AlertPriority::Critical,
            popup: true,
            focus_window: true,
            play_sound: true,
            sound_asset: Some("threat0".into()),
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: true,
            playback_order: legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: true,
        },
        PriorityRule {
            id: "seed-control-preemptive".into(),
            name: "Control room — preemptive".into(),
            enabled: false,
            locked: false,
            city_ids: Vec::new(),
            area_codes: Vec::new(),
            threat_kinds: vec![ThreatKind::EarlyWarning],
            nationwide_only: false,
            match_drills: false,
            priority: AlertPriority::Medium,
            popup: true,
            focus_window: false,
            play_sound: true,
            sound_asset: Some("early_warning".into()),
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 0.75,
            announce_cities: false,
            playback_order: legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: false,
        },
        PriorityRule {
            id: "seed-nationwide".into(),
            name: "Nationwide alert".into(),
            enabled: true,
            locked: false,
            city_ids: Vec::new(),
            area_codes: Vec::new(),
            threat_kinds: Vec::new(),
            nationwide_only: true,
            match_drills: false,
            priority: AlertPriority::High,
            popup: true,
            focus_window: false,
            play_sound: true,
            sound_asset: None,
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: false,
            playback_order: legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: false,
        },
    ]
}

/// Saved rules name places by id. A place that has a new id in the current catalog is renamed to it
/// (so the rule still matches the alert for that place); an id with no replacement stays, and the
/// catalog keeps it as a hidden legacy place so the rule still shows its name. Returns how many
/// ids were changed.
pub fn migrate_rule_cities(rules: &mut [PriorityRule], index: &crate::cities::CityIndex) -> usize {
    let mut changed = 0;
    for rule in rules {
        let mut next: Vec<i64> = Vec::with_capacity(rule.city_ids.len());
        for id in &rule.city_ids {
            let now = index.current_id(*id);
            if now != *id {
                changed += 1;
            }
            if !next.contains(&now) {
                next.push(now);
            }
        }
        rule.city_ids = next;
    }
    changed
}

/// One-time move of the seed rules' own sounds to the new default voice clips: the active control-room rule
/// from "redalert3" to the "אזעקה" voice ("threat0"), and the preemptive control-room rule from "warning" to the
/// "התרעה מקדימה" voice ("early_warning"). Only a seed rule whose sound is still its original seed value changes;
/// a seed rule the user gave another sound, and every user-created rule, stays as it is. Returns how many changed.
pub fn migrate_seed_default_sounds(rules: &mut [PriorityRule]) -> usize {
    let mut changed = 0;
    for rule in rules {
        let new = match (rule.id.as_str(), rule.sound_asset.as_deref()) {
            ("seed-control-active", Some("redalert3")) => "threat0",
            ("seed-control-preemptive", Some("warning")) => "early_warning",
            _ => continue,
        };
        rule.sound_asset = Some(new.into());
        changed += 1;
    }
    changed
}

/// Read rules.json. Whatever it holds, the nationwide rule comes back first and locked.
pub fn load_rules(bytes: &[u8]) -> Vec<PriorityRule> {
    let mut rules = load_rules_raw(bytes);
    ensure_nationwide_first(&mut rules);
    rules
}

fn load_rules_raw(bytes: &[u8]) -> Vec<PriorityRule> {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return seed_rules();
    };
    let list = if let Some(arr) = value.as_array() {
        arr
    } else if let Some(arr) = value.get("rules").and_then(|v| v.as_array()) {
        // `{"rules": []}` is how the app writes a list the user emptied on purpose (the Rules tab allows it), so it
        // loads back with only the nationwide rule. A bare `[]` or anything unreadable falls back to the starter rules.
        if arr.is_empty() {
            return Vec::new();
        }
        arr
    } else {
        return seed_rules();
    };
    let rules: Vec<PriorityRule> = list.iter().filter_map(PriorityRule::from_value).collect();
    if rules.is_empty() {
        seed_rules()
    } else {
        rules
    }
}

pub struct RuleEngine<'a> {
    pub rules: &'a [PriorityRule],
    pub settings: &'a EngineSettings,
}

impl<'a> RuleEngine<'a> {
    pub fn evaluate(&self, alert: &mut Alert) -> AlertDecision {
        if alert.threat == ThreatKind::AllClear {
            alert.priority = AlertPriority::Low;
            alert.matched_rule_id = None;
            let relevant = self.rules.iter().any(|r| r.plays_event_over(alert));
            let muted = self.settings.globally_muted;
            // The rule toggle controls the voice. The global setting controls only the generic tone.
            let generic = !self.settings.silent_exit && !muted;
            let voice = relevant && !muted;
            let silent = !voice && !generic;
            // Non-matched all-clears keep the generic clear tone. The event-over setting
            // selects only the sound of a matched all-clear.
            let generic_sound = if generic {
                crate::sounds::CLEAR_TONE.to_string()
            } else {
                SOUND_SILENT.to_string()
            };
            return AlertDecision {
                priority: AlertPriority::Low,
                popup: false,
                focus_window: false,
                play_sound: !silent,
                sound_id: if voice {
                    self.settings.all_clear_sound.clone()
                } else {
                    generic_sound.clone()
                },
                volume: self.settings.all_clear_volume * self.settings.master_volume,
                muted: silent,
                announce_cities: false,
                playback_order: legacy_playback_order(),
                announce_alert_type: false,
                announce_city_ids: None,
                matched_rule_id: None,
                sequence: Vec::new(),
                repeat_until_ack: false,
                event_over_fallback: voice.then_some(generic_sound),
                threat: alert.threat,
                is_drill: alert.is_drill,
            };
        }

        let raw = if alert.is_nationwide || alert.cities.is_empty() {
            let hit = self.rules.iter().find(|r| r.matches(alert));
            self.decision(alert, hit, None)
        } else {
            let mut best: Option<&PriorityRule> = None;
            let mut announce_ids = Vec::new();
            for city in &alert.cities {
                let Some(hit) = self.rules.iter().find(|r| r.matches_city(alert, city)) else {
                    continue;
                };
                if hit.announce_cities {
                    announce_ids.push(city.id);
                }
                best = Some(match best {
                    None => hit,
                    Some(cur) if hit.priority > cur.priority => hit,
                    Some(cur) => cur,
                });
            }
            self.decision(alert, best, Some(announce_ids))
        };
        self.apply_type_floor(alert, raw)
    }

    fn apply_type_floor(&self, alert: &mut Alert, d: AlertDecision) -> AlertDecision {
        if alert.threat != ThreatKind::NonConventional {
            return d;
        }
        let silent_unmatched =
            d.matched_rule_id.is_none() && self.settings.mute_unmatched && !alert.is_nationwide;
        let muted = self.settings.globally_muted || silent_unmatched;
        let needs_loud = d.sound_id == self.settings.baseline_sound
            || d.sound_id == SOUND_SILENT
            || !d.play_sound
            || d.priority < AlertPriority::Critical;
        alert.priority = AlertPriority::Critical;
        AlertDecision {
            priority: AlertPriority::Critical,
            popup: true,
            focus_window: true,
            play_sound: !muted,
            sound_id: if needs_loud {
                self.settings.alert_sound.clone()
            } else {
                d.sound_id
            },
            volume: if needs_loud {
                self.settings.alert_volume * self.settings.master_volume
            } else {
                d.volume
            },
            muted,
            announce_cities: d.announce_cities,
            playback_order: d.playback_order,
            announce_alert_type: d.announce_alert_type,
            announce_city_ids: d.announce_city_ids,
            matched_rule_id: d.matched_rule_id,
            // a rule that was too quiet for this threat gets the alert sound once; a loud rule keeps its sequence
            sequence: if needs_loud { Vec::new() } else { d.sequence },
            repeat_until_ack: d.repeat_until_ack,
            event_over_fallback: d.event_over_fallback,
            threat: alert.threat,
            is_drill: alert.is_drill,
        }
    }

    fn decision(
        &self,
        alert: &mut Alert,
        best: Option<&PriorityRule>,
        announce_ids: Option<Vec<i64>>,
    ) -> AlertDecision {
        if let Some(best) = best {
            alert.priority = best.priority;
            alert.matched_rule_id = Some(best.id.clone());
            let announce = announce_ids
                .as_ref()
                .map(|ids| !ids.is_empty())
                .unwrap_or(best.announce_cities);
            let own_sound = best.sound_asset.is_some();
            return AlertDecision {
                priority: best.priority,
                popup: best.popup,
                focus_window: best.focus_window,
                play_sound: best.play_sound && !self.settings.globally_muted,
                sound_id: best
                    .sound_asset
                    .clone()
                    .unwrap_or_else(|| self.settings.alert_sound.clone()),
                volume: (if own_sound {
                    best.volume
                } else {
                    self.settings.alert_volume
                }) * self.settings.master_volume,
                muted: self.settings.globally_muted,
                announce_cities: announce && !self.settings.globally_muted,
                playback_order: normalize_playback_order(&best.playback_order),
                announce_alert_type: best.announce_alert_type,
                announce_city_ids: announce_ids,
                matched_rule_id: Some(best.id.clone()),
                sequence: if best.has_sequence() {
                    best.sound_steps()
                        .into_iter()
                        .map(|st| SoundPlay {
                            sound_id: st.sound.unwrap_or_else(|| self.settings.alert_sound.clone()),
                            repeat: st.repeat,
                            pause_s: st.pause_s,
                        })
                        .collect()
                } else {
                    Vec::new()
                },
                repeat_until_ack: best.repeat_until_ack && best.play_sound && !self.settings.globally_muted,
                event_over_fallback: None,
                threat: alert.threat,
                is_drill: alert.is_drill,
            };
        }

        alert.priority = AlertPriority::Low;
        alert.matched_rule_id = None;
        let mute_unmatched = self.settings.mute_unmatched && !alert.is_nationwide;
        let muted = self.settings.globally_muted || mute_unmatched;
        AlertDecision {
            priority: AlertPriority::Low,
            popup: false,
            focus_window: false,
            play_sound: !muted,
            sound_id: self.settings.baseline_sound.clone(),
            volume: self.settings.baseline_volume * self.settings.master_volume,
            muted,
            announce_cities: false,
            playback_order: legacy_playback_order(),
            announce_alert_type: false,
            announce_city_ids: None,
            matched_rule_id: None,
            sequence: Vec::new(),
            repeat_until_ack: false,
            event_over_fallback: None,
            threat: alert.threat,
            is_drill: alert.is_drill,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cities::City;

    fn city(id: i64, area: i64) -> City {
        City {
            id,
            he: format!("c{id}"),
            en: format!("C{id}"),
            ar: String::new(),
            ru: String::new(),
            es: String::new(),
            area,
            countdown: 30,
            lat: 32.0,
            lng: 35.0,
        }
    }

    fn alert(threat: ThreatKind, cities: Vec<City>, drill: bool, nationwide: bool) -> Alert {
        Alert {
            id: "a".into(),
            notification_id: None,
            time_ms: 1_000,
            receipt_ms: 2_000,
            threat,
            feed_id: threat.feed_id(),
            city_names_he: cities.iter().map(|c| c.he.clone()).collect(),
            cities,
            is_drill: drill,
            is_nationwide: nationwide,
            system_text: None,
            priority: threat.base_severity(),
            matched_rule_id: None,
        }
    }

    fn rule(
        id: &str,
        priority: AlertPriority,
        cities: Vec<i64>,
        kinds: Vec<ThreatKind>,
        announce: bool,
    ) -> PriorityRule {
        PriorityRule {
            id: id.into(),
            name: id.into(),
            enabled: true,
            locked: false,
            city_ids: cities,
            area_codes: Vec::new(),
            threat_kinds: kinds,
            nationwide_only: false,
            match_drills: false,
            priority,
            popup: priority >= AlertPriority::High,
            focus_window: priority >= AlertPriority::High,
            play_sound: true,
            sound_asset: Some(id.into()),
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: announce,
            playback_order: legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: true,
        }
    }

    #[test]
    fn saved_rules_follow_a_place_that_got_a_new_id_and_keep_retired_ones() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/data/cities.json");
        let idx = crate::cities::CityIndex::bundled(&std::fs::read(path).unwrap()).unwrap();
        let mut rules = load_rules(br#"[{"id":"r","name":"mine","cityIds":[1026,1758,2237,511]}]"#);
        let changed = migrate_rule_cities(&mut rules, &idx);
        assert_eq!(changed, 1, "only the moved id changes");
        // 1026 became 2237 (already listed once, so no duplicate); the retired 1758 and current 511 stay
        let mine = rules.iter().find(|r| r.id == "r").unwrap();
        assert_eq!(mine.city_ids, vec![2237, 1758, 511]);
        // the rule matches the alert for the place under its new id, and still names the retired one
        let alert_city = idx.by_id(2237).unwrap().clone();
        assert_eq!(alert_city.he, "חוות עדן");
        assert!(mine.city_ids.contains(&alert_city.id));
        assert_eq!(idx.by_id(1758).map(|c| c.he.as_str()), Some("אזור תעשייה טירה"));
        // running it again changes nothing
        assert_eq!(migrate_rule_cities(&mut rules, &idx), 0);
    }

    #[test]
    fn first_match_order_and_per_city_escalation() {
        let rules = vec![
            rule("low", AlertPriority::Low, vec![1], vec![ThreatKind::RedAlert], false),
            rule(
                "crit",
                AlertPriority::Critical,
                vec![2],
                vec![ThreatKind::RedAlert],
                true,
            ),
        ];
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &rules,
            settings: &settings,
        };
        let mut a = alert(
            ThreatKind::RedAlert,
            vec![city(1, 1), city(2, 1)],
            false,
            false,
        );
        let d = engine.evaluate(&mut a);
        assert_eq!(d.priority, AlertPriority::Critical);
        assert_eq!(d.matched_rule_id.as_deref(), Some("crit"));
        assert_eq!(d.sound_id, "crit");
        assert!(d.popup && d.focus_window);
        assert_eq!(d.announce_city_ids, Some(vec![2]));
        assert!(d.announce_cities);
    }

    #[test]
    fn higher_rule_does_not_swallow_lower_announce() {
        let mut top = rule(
            "room",
            AlertPriority::Critical,
            vec![1],
            vec![ThreatKind::RedAlert],
            false,
        );
        top.sound_asset = Some("redalert3".into());
        let mut lower = rule(
            "speak",
            AlertPriority::Low,
            vec![2],
            vec![ThreatKind::RedAlert],
            true,
        );
        lower.popup = false;
        let rules = vec![top, lower];
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &rules,
            settings: &settings,
        };
        let mut a = alert(
            ThreatKind::RedAlert,
            vec![city(1, 1), city(2, 9)],
            false,
            false,
        );
        let d = engine.evaluate(&mut a);
        assert_eq!(d.sound_id, "redalert3");
        assert!(d.announce_cities);
        assert_eq!(d.announce_city_ids, Some(vec![2]));
    }

    #[test]
    fn unmatched_is_audible_baseline_without_popup() {
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &[],
            settings: &settings,
        };
        let mut a = alert(ThreatKind::RedAlert, vec![city(1, 1)], false, false);
        let d = engine.evaluate(&mut a);
        assert_eq!(d.priority, AlertPriority::Low);
        assert!(!d.popup && !d.focus_window);
        assert!(d.play_sound);
        assert_eq!(d.sound_id, "early_warning");
        assert!((d.volume - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn nonconventional_floor_cannot_be_demoted() {
        let quiet = rule(
            "quiet",
            AlertPriority::Low,
            vec![],
            vec![ThreatKind::NonConventional],
            false,
        );
        let rules = vec![PriorityRule {
            popup: false,
            focus_window: false,
            sound_asset: None,
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            ..quiet
        }];
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &rules,
            settings: &settings,
        };
        let mut a = alert(ThreatKind::NonConventional, vec![city(9, 1)], false, false);
        let d = engine.evaluate(&mut a);
        assert_eq!(d.priority, AlertPriority::Critical);
        assert!(d.popup && d.focus_window && d.play_sound);
        assert_eq!(d.sound_id, "threat0");
    }

    #[test]
    fn custom_sound_survives_the_floor() {
        let rules = vec![rule(
            "horn",
            AlertPriority::Critical,
            vec![],
            vec![ThreatKind::NonConventional],
            true,
        )];
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &rules,
            settings: &settings,
        };
        let mut a = alert(ThreatKind::NonConventional, vec![city(1, 1)], false, false);
        let d = engine.evaluate(&mut a);
        assert_eq!(d.sound_id, "horn");
        assert!(d.announce_cities);
    }

    #[test]
    fn drills_miss_rules_that_do_not_opt_in_and_still_ding() {
        let rules = vec![rule("live", AlertPriority::Critical, vec![], vec![], false)];
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &rules,
            settings: &settings,
        };
        let mut a = alert(ThreatKind::RedAlert, vec![city(1, 1)], true, false);
        let d = engine.evaluate(&mut a);
        assert_eq!(d.sound_id, "early_warning");
        assert!(!d.popup);
    }

    #[test]
    fn mute_silences_audio_but_keeps_popup_and_focus() {
        let rules = vec![rule("live", AlertPriority::Critical, vec![], vec![], true)];
        let settings = EngineSettings {
            globally_muted: true,
            ..EngineSettings::default()
        };
        let engine = RuleEngine {
            rules: &rules,
            settings: &settings,
        };
        let mut a = alert(ThreatKind::RedAlert, vec![city(1, 1)], false, false);
        let d = engine.evaluate(&mut a);
        assert!(d.popup && d.focus_window);
        assert!(!d.play_sound);
        assert!(!d.announce_cities);
        assert!(d.muted);
    }

    fn event_over_rule(id: &str, cities: Vec<i64>) -> PriorityRule {
        rule(id, AlertPriority::High, cities, vec![ThreatKind::RedAlert], false)
    }

    fn audible_clear() -> EngineSettings {
        EngineSettings {
            silent_exit: false,
            ..EngineSettings::default()
        }
    }

    fn decide_clear(rules: &[PriorityRule], settings: &EngineSettings, mut a: Alert) -> AlertDecision {
        let d = RuleEngine { rules, settings }.evaluate(&mut a);
        assert!(!d.popup && !d.focus_window && !d.announce_cities);
        d
    }

    fn assert_clear_silent(d: &AlertDecision) {
        assert!(!d.play_sound);
        assert!(d.muted);
        assert_eq!(d.sound_id, SOUND_SILENT);
    }

    #[test]
    fn all_clear_is_silent_by_default_and_never_the_siren() {
        let settings = EngineSettings::default();
        let a = alert(ThreatKind::AllClear, vec![city(1, 1)], false, false);
        let mut rules = seed_rules();
        rules.push(PriorityRule {
            event_over_sound: false,
            ..event_over_rule("mine", vec![1])
        });
        let d = decide_clear(&rules, &settings, a.clone());
        assert_clear_silent(&d);
        assert_eq!(d.priority, AlertPriority::Low);

        let enabled = [event_over_rule("mine", vec![1])];
        let d = decide_clear(&enabled, &audible_clear(), a);
        assert!(d.play_sound);
        assert_eq!(d.sound_id, "event_ended");
        assert!(d.event_over_fallback.is_some());
        assert!(!d.popup);
    }

    #[test]
    fn all_clear_for_a_city_listed_in_city_ids_plays() {
        let settings = EngineSettings::default();
        let r = event_over_rule("mine", vec![1]);
        let a = alert(ThreatKind::AllClear, vec![city(2, 2), city(1, 1)], false, false);
        let d = decide_clear(&[r], &settings, a);
        assert!(d.play_sound);
        assert_eq!(d.sound_id, "event_ended");
        assert_eq!(d.volume, settings.all_clear_volume * settings.master_volume);
    }

    #[test]
    fn all_clear_matching_only_through_an_area_stays_silent() {
        let settings = EngineSettings::default();
        let mut r = event_over_rule("area", vec![]);
        r.area_codes = vec![4];
        let a = alert(ThreatKind::AllClear, vec![city(3, 4)], false, false);
        assert_clear_silent(&decide_clear(&[r], &settings, a));
    }

    #[test]
    fn all_clear_for_an_unmatched_city_stays_silent() {
        let settings = EngineSettings::default();
        let mut disabled = event_over_rule("disabled", vec![2]);
        disabled.enabled = false;
        let anywhere = event_over_rule("anywhere", vec![]);
        let mut rules = seed_rules();
        rules.extend([event_over_rule("mine", vec![1]), disabled, anywhere]);
        let a = alert(ThreatKind::AllClear, vec![city(2, 2)], false, false);
        assert_clear_silent(&decide_clear(&rules, &settings, a));
        // A structured clear that names no place is not a nationwide clear.
        let mut empty = alert(ThreatKind::AllClear, vec![], false, false);
        empty.city_names_he = vec!["#structured-empty".into()];
        assert_clear_silent(&decide_clear(&rules, &settings, empty));
    }

    #[test]
    fn all_clear_with_the_rule_toggle_off_stays_silent() {
        let settings = EngineSettings::default();
        let mut r = event_over_rule("mine", vec![1]);
        r.event_over_sound = false;
        for a in [
            alert(ThreatKind::AllClear, vec![city(1, 1)], false, false),
            alert(ThreatKind::AllClear, vec![], false, true),
        ] {
            assert_clear_silent(&decide_clear(&[r.clone()], &settings, a));
        }
    }

    #[test]
    fn nationwide_all_clear_plays_when_an_enabled_rule_names_cities() {
        let settings = EngineSettings::default();
        let mine = event_over_rule("mine", vec![1]);
        let raw = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"cities":["רחבי הארץ"]}}"#;
        let crate::parse::FrameOutcome::Alert(draft) = crate::parse::parse_frame(raw, 1_000) else {
            panic!("parse nationwide clear");
        };
        let mut p = crate::pipeline::Pipeline::new(
            crate::cities::CityIndex::default(),
            vec![mine],
            settings,
        );
        let out = p.ingest_draft(draft, 1_000).unwrap();
        assert!(out.alert.is_nationwide);
        assert!(out.decision.play_sound);
        assert_eq!(out.decision.sound_id, "event_ended");
        assert!(!out.decision.popup && !out.decision.focus_window);
    }

    #[test]
    fn nationwide_all_clear_stays_silent_when_no_rule_names_cities() {
        let settings = EngineSettings::default();
        let mut rules = seed_rules();
        let everywhere = event_over_rule("everywhere", vec![]);
        let mut area = event_over_rule("area", vec![]);
        area.area_codes = vec![1];
        let mut disabled = event_over_rule("disabled", vec![1]);
        disabled.enabled = false;
        rules.extend([everywhere, area, disabled]);
        let a = alert(ThreatKind::AllClear, vec![], false, true);
        assert_clear_silent(&decide_clear(&rules, &settings, a.clone()));
        assert_clear_silent(&decide_clear(&[], &settings, a));
    }

    #[test]
    fn nationwide_all_clear_stays_silent_when_the_rule_toggle_is_off() {
        let settings = EngineSettings::default();
        let mut r = event_over_rule("mine", vec![1]);
        r.event_over_sound = false;
        let a = alert(ThreatKind::AllClear, vec![], false, true);
        assert_clear_silent(&decide_clear(&[r], &settings, a));
    }

    #[test]
    fn all_clear_without_cities_that_is_not_nationwide_stays_silent() {
        let settings = EngineSettings::default();
        for raw in [
            r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"cities":[]}}"#,
            r#"{"type":"SYSTEM_MESSAGE","data":{"titleHe":"האירוע הסתיים"}}"#,
        ] {
            let crate::parse::FrameOutcome::Alert(draft) = crate::parse::parse_frame(raw, 1_000) else {
                panic!("parse clear: {raw}");
            };
            let mut p = crate::pipeline::Pipeline::new(
                crate::cities::CityIndex::default(),
                vec![event_over_rule("mine", vec![1])],
                settings.clone(),
            );
            let out = p.ingest_draft(draft, 1_000).unwrap();
            assert!(!out.alert.is_nationwide);
            assert_clear_silent(&out.decision);
        }
        let mut nationwide = event_over_rule("nationwide", vec![]);
        nationwide.nationwide_only = true;
        let everywhere = event_over_rule("everywhere", vec![]);
        let local = alert(ThreatKind::AllClear, vec![city(1, 1)], false, false);
        assert_clear_silent(&decide_clear(&[nationwide, everywhere], &settings, local));
    }

    #[test]
    fn mute_overrides_every_all_clear_sound() {
        let rules = vec![event_over_rule("mine", vec![1])];
        for silent_exit in [true, false] {
            let settings = EngineSettings { silent_exit, globally_muted: true, ..EngineSettings::default() };
            for a in [
                alert(ThreatKind::AllClear, vec![city(1, 1)], false, false),
                alert(ThreatKind::AllClear, vec![city(2, 2)], false, false),
                alert(ThreatKind::AllClear, vec![], false, true),
            ] {
                assert_clear_silent(&decide_clear(&rules, &settings, a.clone()));
                assert_clear_silent(&decide_clear(&[], &settings, a));
            }
        }
    }

    #[test]
    fn event_over_rule_plays_even_when_silent_exit_is_on() {
        let settings = EngineSettings { silent_exit: true, ..EngineSettings::default() };
        let rules = [event_over_rule("mine", vec![1])];
        for a in [
            alert(ThreatKind::AllClear, vec![city(1, 1)], false, false),
            alert(ThreatKind::AllClear, vec![], false, true),
        ] {
            let d = decide_clear(&rules, &settings, a);
            assert!(d.play_sound && !d.muted);
            assert_eq!(d.event_over_fallback.as_deref(), Some(SOUND_SILENT));
        }
    }

    #[test]
    fn matched_all_clear_plays_the_selected_event_over_sound() {
        let rules = [event_over_rule("mine", vec![1])];
        let matched = alert(ThreatKind::AllClear, vec![city(1, 1)], false, false);
        for chosen in ["clear", "event_ended", "bell"] {
            let settings = EngineSettings {
                all_clear_sound: chosen.into(),
                silent_exit: false,
                ..EngineSettings::default()
            };
            let d = decide_clear(&rules, &settings, matched.clone());
            assert!(d.play_sound, "{chosen}");
            assert_eq!(d.sound_id, chosen);
            // The generic tone stays the clear tone, even when the event-over sound is the voice.
            assert_eq!(d.event_over_fallback.as_deref(), Some("clear"));
        }
        let unmatched = alert(ThreatKind::AllClear, vec![city(2, 2)], false, false);
        let settings = EngineSettings {
            all_clear_sound: "event_ended".into(),
            silent_exit: false,
            ..EngineSettings::default()
        };
        let d = decide_clear(&rules, &settings, unmatched);
        assert_eq!(d.sound_id, "clear");
    }

    #[test]
    fn silent_exit_controls_only_the_generic_clear_tone() {
        let mut off = event_over_rule("off", vec![2]);
        off.event_over_sound = false;
        let rules = [event_over_rule("mine", vec![1]), off];
        let generic = alert(ThreatKind::AllClear, vec![city(2, 2)], false, false);
        assert_clear_silent(&decide_clear(&rules, &EngineSettings::default(), generic.clone()));
        assert_clear_silent(&decide_clear(&[], &EngineSettings::default(), generic.clone()));

        let d = decide_clear(&rules, &audible_clear(), generic);
        assert!(d.play_sound);
        assert_eq!(d.sound_id, "clear");
        assert!(d.event_over_fallback.is_none());
    }

    #[test]
    fn only_the_active_control_room_seed_starts_with_event_over_sound() {
        let seeds = seed_rules();
        assert_eq!(seeds.len(), 3);
        for r in seeds {
            assert_eq!(r.event_over_sound, r.id == "seed-control-active", "{}", r.id);
        }
    }

    #[test]
    fn migrated_event_over_toggle_uses_the_rule_id_and_keeps_saved_choices() {
        let old = serde_json::json!([
            {"id":"seed-control-active","name":"Renamed active","cityIds":[1]},
            {"id":"seed-control-preemptive","name":"Control room — preemptive","cityIds":[1]},
            {"id":"seed-nationwide","name":"Control room — active"},
            {"id":"mine","name":"Mine","cityIds":[1]},
            {"id":"legacy-en","name":"Control room — active","cityIds":[1]},
            {"id":"legacy-he","name":"חדר בקרה — פעיל","cityIds":[1]},
            {"id":"legacy-pre","name":"Control room — preemptive","cityIds":[1]},
            {"id":"explicit-on","name":"Mine","eventOverSound":true},
            {"id":"seed-control-active-copy","name":"Control room — preemptive"}
        ]);
        let loaded = load_rules(&serde_json::to_vec(&old).unwrap());
        for r in &loaded {
            let expected = matches!(r.id.as_str(), "seed-control-active" | "legacy-en" | "legacy-he" | "explicit-on");
            assert_eq!(r.event_over_sound, expected, "{}", r.id);
        }
        let explicit = load_rules(r#"[{"id":"seed-control-active","name":"Control room — active","eventOverSound":false},{"id":"seed-control-preemptive","name":"Control room — active"}]"#.as_bytes());
        assert!(explicit.iter().all(|r| !r.event_over_sound));

        let mut changed = loaded.clone();
        for r in &mut changed {
            if r.id == "seed-control-active" {
                r.event_over_sound = false;
                r.name = "Another name".into();
            }
            if r.id == "mine" {
                r.event_over_sound = true;
            }
        }
        let back = load_rules(&serde_json::to_vec(&changed).unwrap());
        for r in &changed {
            assert_eq!(back.iter().find(|b| b.id == r.id).unwrap().event_over_sound, r.event_over_sound, "{}", r.id);
        }
    }



    #[test]
    fn area_match_and_json_roundtrip() {
        let rule = PriorityRule {
            id: "area".into(),
            name: "North".into(),
            enabled: true,
            locked: false,
            city_ids: vec![],
            area_codes: vec![4],
            threat_kinds: vec![ThreatKind::HostileAircraft],
            nationwide_only: false,
            match_drills: true,
            priority: AlertPriority::High,
            popup: true,
            focus_window: false,
            play_sound: true,
            sound_asset: None,
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 0.8,
            announce_cities: false,
            playback_order: legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: true,
        };
        let value = rule.to_value();
        let back = PriorityRule::from_value(&value).unwrap();
        assert_eq!(back.area_codes, vec![4]);
        assert!(back.match_drills);
        let settings = EngineSettings::default();
        let engine = RuleEngine {
            rules: &[back],
            settings: &settings,
        };
        let mut a = alert(
            ThreatKind::HostileAircraft,
            vec![city(3, 4)],
            true,
            false,
        );
        let d = engine.evaluate(&mut a);
        assert_eq!(d.matched_rule_id.as_deref(), Some("area"));
        assert_eq!(d.sound_id, "threat0");
        assert!((d.volume - 1.0).abs() < f32::EPSILON);
    }

    /// A nationwide alert uses the nationwide rule even when a place rule for a place in the country exists: that rule
    /// is always first and locked, whatever order the file had, and it comes back if the file lost it.
    #[test]
    fn the_nationwide_rule_is_always_first_and_locked_and_wins_a_nationwide_alert() {
        let mut place = seed_rules().into_iter().find(|r| r.id == "seed-control-active").unwrap();
        place.enabled = true;
        place.city_ids = vec![5];
        place.priority = AlertPriority::Critical;
        let mut nat = seed_rules().into_iter().find(|r| r.id == NATIONWIDE_RULE_ID).unwrap();
        nat.locked = false;
        nat.priority = AlertPriority::High;
        // a file with the place rule above the nationwide one, and one where the nationwide rule is gone
        let file = serde_json::to_vec(&vec![place.clone(), nat.clone()]).unwrap();
        let rules = load_rules(&file);
        assert_eq!(rules[0].id, NATIONWIDE_RULE_ID);
        assert!(rules[0].locked && rules[0].nationwide_only);
        assert!(rules[1..].iter().all(|r| !r.locked));
        let gone = load_rules(&serde_json::to_vec(&vec![place.clone()]).unwrap());
        assert_eq!((gone.len(), gone[0].id.as_str()), (2, NATIONWIDE_RULE_ID));
        let emptied = load_rules(br#"{"rules": []}"#);
        assert_eq!(emptied.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), [NATIONWIDE_RULE_ID]);
        // the engine: a nationwide red alert takes the nationwide rule, not the place rule
        let settings = EngineSettings::default();
        let engine = RuleEngine { rules: &rules, settings: &settings };
        let mut alert = alert(ThreatKind::RedAlert, vec![city(5, 1)], false, true);
        let d = engine.evaluate(&mut alert);
        assert_eq!(d.matched_rule_id.as_deref(), Some(NATIONWIDE_RULE_ID));
    }

    /// A rule's sound sequence: the first sound with its repeat and pause, then more steps. It survives the file, is
    /// clamped to its limits, resolves "the alert sound" to the Settings sound, and a plain rule has no sequence.
    #[test]
    fn a_rule_sound_sequence_round_trips_resolves_and_clamps() {
        let mut r = rule("seq", AlertPriority::High, vec![], vec![ThreatKind::RedAlert], false);
        assert!(!r.has_sequence() && r.sound_steps().len() == 1);
        r.set_sound_steps(vec![
            SoundStep { sound: Some("redalert3".into()), repeat: 3, pause_s: 2 },
            SoundStep { sound: None, repeat: 40, pause_s: 900 },
            SoundStep { sound: Some("warning".into()), repeat: 1, pause_s: 0 },
        ]);
        assert_eq!((r.sound_asset.as_deref(), r.sound_repeat, r.sound_pause_s), (Some("redalert3"), 3, 2));
        assert_eq!(r.then_sounds[0], SoundStep { sound: None, repeat: MAX_REPEAT, pause_s: MAX_PAUSE_S }, "clamped");
        let back = load_rules(&serde_json::to_vec(&vec![r.clone()]).unwrap());
        let back = back.iter().find(|x| x.id == "seq").unwrap();
        assert_eq!(back.sound_steps(), r.sound_steps());
        // repeat-until-acknowledged survives the file and reaches the decision; a muted app never repeats
        let mut rep = rule("rep", AlertPriority::Critical, vec![], vec![ThreatKind::RedAlert], false);
        rep.repeat_until_ack = true;
        let back2 = load_rules(&serde_json::to_vec(&vec![rep.clone()]).unwrap());
        assert!(back2.iter().find(|x| x.id == "rep").unwrap().repeat_until_ack);
        let (on, off) = (EngineSettings::default(), EngineSettings { globally_muted: true, ..EngineSettings::default() });
        let reps = vec![rep];
        let mut a1 = alert(ThreatKind::RedAlert, vec![city(1, 1)], false, false);
        assert!(RuleEngine { rules: &reps, settings: &on }.evaluate(&mut a1).repeat_until_ack);
        assert!(!RuleEngine { rules: &reps, settings: &off }.evaluate(&mut a1).repeat_until_ack);
        // a plain rule writes no sequence keys, so older readers see the file they know
        let plain = rule("p", AlertPriority::High, vec![], vec![], false);
        let text = serde_json::to_string(&plain).unwrap();
        assert!(!text.contains("thenSounds") && !text.contains("soundRepeat"), "{text}");
        // the engine hands the resolved sequence to the audio thread
        let settings = EngineSettings::default();
        let rules = vec![r];
        let engine = RuleEngine { rules: &rules, settings: &settings };
        let mut a = alert(ThreatKind::RedAlert, vec![city(1, 1)], false, false);
        let d = engine.evaluate(&mut a);
        assert_eq!(d.sound_id, "redalert3");
        assert_eq!(d.sequence.iter().map(|p| (p.sound_id.as_str(), p.repeat, p.pause_s)).collect::<Vec<_>>(), [("redalert3", 3, 2), ("threat0", MAX_REPEAT, MAX_PAUSE_S), ("warning", 1, 0)]);
    }

    #[test]
    fn corrupt_rule_file_falls_back_to_seed() {
        let rules = load_rules(b"not json");
        assert!(rules.iter().any(|r| r.id == "seed-nationwide"));
        let rules = load_rules(br#"{"rules":[{"name":"no id"}]}"#);
        assert!(rules.iter().any(|r| r.id == "seed-nationwide"));
    }

    #[test]
    fn a_rule_uses_cities_or_areas_never_both() {
        let mut rule = seed_rules().remove(0);
        rule.city_ids = vec![1, 2];
        rule.area_codes = vec![7];
        rule.enforce_exclusive_places(false);
        assert_eq!(rule.city_ids, vec![1, 2]);
        assert!(rule.area_codes.is_empty());
        rule.area_codes = vec![7];
        rule.enforce_exclusive_places(true);
        assert!(rule.city_ids.is_empty());
        assert_eq!(rule.area_codes, vec![7]);
    }

    #[test]
    fn seed_rules_start_with_the_voice_defaults() {
        let seeds = seed_rules();
        let sound = |id: &str| seeds.iter().find(|r| r.id == id).unwrap().sound_asset.clone();
        assert_eq!(sound("seed-control-active").as_deref(), Some("threat0"));
        assert_eq!(sound("seed-control-preemptive").as_deref(), Some("early_warning"));
        assert_eq!(sound(NATIONWIDE_RULE_ID), None, "the nationwide rule uses the Settings alert sound");
    }

    #[test]
    fn seed_rules_still_on_their_original_sound_move_to_the_voice_defaults_and_others_stay() {
        let mut rules = seed_rules();
        rules.iter_mut().find(|r| r.id == "seed-control-active").unwrap().sound_asset = Some("redalert3".into());
        rules.iter_mut().find(|r| r.id == "seed-control-preemptive").unwrap().sound_asset = Some("warning".into());
        let mut user = rules.iter().find(|r| r.id == "seed-control-active").unwrap().clone();
        user.id = "my-rule".into();
        user.sound_asset = Some("redalert3".into());
        rules.push(user);
        assert_eq!(migrate_seed_default_sounds(&mut rules), 2);
        let sound = |id: &str| rules.iter().find(|r| r.id == id).unwrap().sound_asset.clone();
        assert_eq!(sound("seed-control-active").as_deref(), Some("threat0"));
        assert_eq!(sound("seed-control-preemptive").as_deref(), Some("early_warning"));
        assert_eq!(sound("my-rule").as_deref(), Some("redalert3"), "a user-created rule is untouched");
        assert_eq!(migrate_seed_default_sounds(&mut rules), 0, "running it again changes nothing");

        // A seed rule the user gave another sound keeps it.
        let mut rules = seed_rules();
        rules.iter_mut().find(|r| r.id == "seed-control-active").unwrap().sound_asset = Some("bell".into());
        rules.iter_mut().find(|r| r.id == "seed-control-preemptive").unwrap().sound_asset = None;
        assert_eq!(migrate_seed_default_sounds(&mut rules), 0);
        assert_eq!(rules.iter().find(|r| r.id == "seed-control-active").unwrap().sound_asset.as_deref(), Some("bell"));
        assert_eq!(rules.iter().find(|r| r.id == "seed-control-preemptive").unwrap().sound_asset, None);
    }

    #[test]
    fn playback_order_migrates_existing_rules_and_normalises_bad_orders() {
        let base = seed_rules().remove(0);
        let mut v = base.to_value();
        let o = v.as_object_mut().unwrap();
        o.remove("playbackOrder");
        o.remove("announceAlertType");
        o.insert("announceCities".into(), serde_json::json!(true));
        let r = PriorityRule::from_value(&v).unwrap();
        assert_eq!(r.playback_order, legacy_playback_order(), "missing order: legacy order");
        assert!(!r.announce_alert_type, "existing rules keep the alert type off");
        assert!(r.announce_cities && r.play_sound, "existing flags unchanged");
        assert!(r.legacy_playback());

        // Duplicates dropped, missing parts appended in the default order.
        let mut v2 = v.clone();
        v2.as_object_mut().unwrap().insert("playbackOrder".into(), serde_json::json!(["places", "places"]));
        let r = PriorityRule::from_value(&v2).unwrap();
        assert_eq!(r.playback_order, vec![Part::Places, Part::Sound, Part::AlertType]);

        // Unknown or malformed: legacy order, rule kept.
        for bad in [serde_json::json!(["sound", "music"]), serde_json::json!("places"), serde_json::json!([1])] {
            let mut v3 = v.clone();
            v3.as_object_mut().unwrap().insert("playbackOrder".into(), bad);
            let r = PriorityRule::from_value(&v3).expect("rule kept");
            assert_eq!(r.playback_order, legacy_playback_order());
        }

        // Round trip keeps order and flag.
        let mut r = base.clone();
        r.playback_order = vec![Part::AlertType, Part::Places, Part::Sound];
        r.announce_alert_type = true;
        let back = PriorityRule::from_value(&r.to_value()).unwrap();
        assert_eq!(back.playback_order, r.playback_order);
        assert!(back.announce_alert_type);
        assert_eq!(back.enabled_parts(), vec![Part::AlertType, Part::Places, Part::Sound].into_iter().filter(|p| back.part_on(*p)).collect::<Vec<_>>());
    }
}
