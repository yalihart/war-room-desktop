//! Rules tab: the parts that are not pixels. Row text, reorder, duplicate, validation, what
//! is persisted, the sound-preview request. Everything is built from `PriorityRule` only; no field is invented.
//! `main.rs` calls these from the Slint callbacks, so the same functions are what the tests exercise.

use warroom_core::{tr, CityIndex, Lang, PriorityRule, ThreatKind};

/// Places or areas named on line 1 before "+N more".
pub const MAX_NAMES: usize = 3;
/// Threats named on line 2 before "+N more".
pub const MAX_THREATS: usize = 2;

/// A rule is "unnamed" when it has no name, the Rust default ("Rule") or the old new-rule label.
pub fn is_unnamed(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n == "Rule" || n == "כלל חדש"
}

/// The three-way Where control. Not stored: derived from the two id lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Where {
    Places,
    Areas,
    Everywhere,
}

impl Where {
    pub fn index(self) -> i32 {
        match self {
            Where::Places => 0,
            Where::Areas => 1,
            Where::Everywhere => 2,
        }
    }
    pub fn from_index(i: i32) -> Self {
        match i {
            0 => Where::Places,
            1 => Where::Areas,
            _ => Where::Everywhere,
        }
    }
}

pub fn where_of(r: &PriorityRule) -> Where {
    if !r.city_ids.is_empty() {
        Where::Places
    } else if !r.area_codes.is_empty() {
        Where::Areas
    } else {
        Where::Everywhere
    }
}

/// `Some(copy key)` when Save must stay disabled: Places or Areas chosen with nothing picked. This is UI
/// validation only; an empty list in a file still means everywhere at runtime.
pub fn validate(w: Where, n_cities: usize, n_areas: usize) -> Option<&'static str> {
    match w {
        Where::Places if n_cities == 0 => Some("rules.need_place"),
        Where::Areas if n_areas == 0 => Some("rules.need_area"),
        _ => None,
    }
}

/// The glyph kind `ThreatGlyph` draws for a threat (the same numbers as the alert rows).
pub fn glyph_of(k: ThreatKind) -> i32 {
    match k {
        ThreatKind::RedAlert => 0,
        ThreatKind::TerrorInfiltration => 2,
        ThreatKind::HostileAircraft => 5,
        ThreatKind::NonConventional => 7,
        ThreatKind::EarlyWarning => 10,
        _ => 9,
    }
}

fn more(lang: Lang, n: usize) -> String {
    tr(lang, "rules.more").replace("{n}", &n.to_string())
}

/// Place or area names, or "Everywhere".
pub fn where_text(r: &PriorityRule, cities: &CityIndex, lang: Lang) -> String {
    let names: Vec<String> = match where_of(r) {
        Where::Places => r.city_ids.iter().filter_map(|id| cities.by_id(*id).map(|c| c.display(lang).to_string())).collect(),
        Where::Areas => r
            .area_codes
            .iter()
            .filter_map(|code| cities.areas().iter().find(|a| a.code == *code).map(|a| a.display(lang).to_string()))
            .collect(),
        Where::Everywhere => Vec::new(),
    };
    if names.is_empty() {
        return tr(lang, "rules.every");
    }
    let mut out = names.iter().take(MAX_NAMES).cloned().collect::<Vec<_>>().join(" · ");
    if names.len() > MAX_NAMES {
        out.push_str(" · ");
        out.push_str(&more(lang, names.len() - MAX_NAMES));
    }
    out
}

/// (glyph kinds for the first threats, text). Empty `threat_kinds` means any.
pub fn threat_text(r: &PriorityRule, lang: Lang) -> (Vec<i32>, String) {
    if r.threat_kinds.is_empty() {
        return (Vec::new(), tr(lang, "rules.all_threats"));
    }
    let shown: Vec<ThreatKind> = r.threat_kinds.iter().copied().take(MAX_THREATS).collect();
    let mut text = shown.iter().map(|k| if *k == ThreatKind::Unknown { tr(lang, "rules.threat_other") } else { tr(lang, &format!("threat.{}", k.as_str())) }).collect::<Vec<_>>().join(" · ");
    if r.threat_kinds.len() > MAX_THREATS {
        text.push_str(" · ");
        text.push_str(&more(lang, r.threat_kinds.len() - MAX_THREATS));
    }
    (shown.iter().map(|k| glyph_of(*k)).collect(), text)
}

/// The rule's own sound, else the Settings alert sound, else "No sound" when it does not play one.
pub fn sound_text(r: &PriorityRule, default_sound: &str, lang: Lang) -> String {
    if !r.play_sound {
        return tr(lang, "rules.no_sound");
    }
    let id = r.sound_asset.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(default_sound);
    warroom_core::sounds::CATALOG
        .iter()
        .find(|c| c.id == id)
        .map(|c| if lang == Lang::He { c.he } else { c.en }.to_string())
        .unwrap_or_else(|| id.to_string())
}

#[derive(Clone, Debug, PartialEq)]
pub struct RowText {
    pub title: String,
    pub sub: String,
    pub glyphs: Vec<i32>,
    /// Just the text of line 2 without the glyph names' leading part, for the tooltip.
    pub tip: String,
}

/// Line 1 is what the rule matches; with a real name, the name, and the match moves to the start of line 2.
pub fn row_text(r: &PriorityRule, cities: &CityIndex, default_sound: &str, lang: Lang) -> RowText {
    let wh = where_text(r, cities, lang);
    let (glyphs, th) = threat_text(r, lang);
    // a rule that plays more than one sound says how many (every repeat counts)
    // Spec 27.5: the sound portion becomes the enabled parts in playback order; a rule that plays nothing keeps "No sound".
    let parts = r.enabled_parts();
    let snd = if parts.is_empty() {
        tr(lang, "rules.no_sound")
    } else {
        parts.iter().map(|p| tr(lang, match p {
            warroom_core::Part::Sound => "rules.list.sound",
            warroom_core::Part::AlertType => "rules.list.type",
            warroom_core::Part::Places => "rules.list.places",
        })).collect::<Vec<_>>().join(" · ")
    };
    let (title, sub) = if is_unnamed(&r.name) {
        (wh, format!("{th} · {snd}"))
    } else {
        // Under a name, two or more places or areas are counted ("3 places"); one is named.
        let wh = match where_of(r) {
            Where::Places if r.city_ids.len() > 1 => tr(lang, "rules.n_places").replace("{n}", &r.city_ids.len().to_string()),
            Where::Areas if r.area_codes.len() > 1 => tr(lang, "rules.n_areas").replace("{n}", &r.area_codes.len().to_string()),
            _ => wh,
        };
        (r.name.trim().to_string(), format!("{wh} · {th} · {snd}"))
    };
    let tip = format!("{title}\n{sub}\n{}", sound_sequence_text(r, default_sound, lang));
    RowText { title, sub, glyphs, tip }
}

/// "3 rules" / "1 rule".
pub fn count_text(n: usize, lang: Lang) -> String {
    if n == 1 {
        tr(lang, "rules.count_one")
    } else {
        tr(lang, "rules.count").replace("{n}", &n.to_string())
    }
}

// ---- list order. The list order IS the precedence: `RuleEngine::evaluate` takes the first match. ----
// A locked rule (the nationwide one) sits at the top: it never moves, nothing moves above it, it cannot be deleted.

/// How many locked rules lead the list: the first index another rule may take.
pub fn pinned(rules: &[PriorityRule]) -> usize {
    rules.iter().take_while(|r| r.locked).count()
}

/// Move the rule at `from` so it ends up at index `to` (insertion position in the final list). A locked rule stays,
/// and no rule goes above the locked ones (a drop there lands just below them).
pub fn move_to(rules: &mut Vec<PriorityRule>, from: usize, to: usize) -> bool {
    if from >= rules.len() || to >= rules.len() || rules[from].locked {
        return false;
    }
    let to = to.max(pinned(rules));
    if from == to {
        return false;
    }
    let r = rules.remove(from);
    rules.insert(to, r);
    true
}

pub fn index_of(rules: &[PriorityRule], id: &str) -> Option<usize> {
    rules.iter().position(|r| r.id == id)
}

/// Alt+↑/↓ and the menu's Move up / down. No wrap.
pub fn move_by(rules: &mut Vec<PriorityRule>, id: &str, delta: i32) -> bool {
    let Some(i) = index_of(rules, id) else { return false };
    let j = i as i64 + delta as i64;
    if j < 0 || j as usize >= rules.len() {
        return false;
    }
    move_to(rules, i, j as usize)
}

/// To the top: just below the locked rules.
pub fn move_top(rules: &mut Vec<PriorityRule>, id: &str) -> bool {
    let top = pinned(rules);
    match index_of(rules, id) {
        Some(i) if i > top => move_to(rules, i, top),
        _ => false,
    }
}

/// (can move up, can move down, can move to top): each false when it would do nothing. A locked rule cannot move.
pub fn can_move(rules: &[PriorityRule], id: &str) -> (bool, bool, bool) {
    let top = pinned(rules);
    match index_of(rules, id) {
        Some(i) if !rules[i].locked => (i > top, i + 1 < rules.len(), i > top),
        _ => (false, false, false),
    }
}

/// Whether the rule can be deleted (every rule but a locked one).
pub fn can_delete(rules: &[PriorityRule], id: &str) -> bool {
    rules.iter().any(|r| r.id == id && !r.locked)
}

/// Insert a copy right below the original, with a new id. The suffix goes on a real name only: an unnamed
/// rule stays unnamed (its row is named by what it matches, and a suffix would turn it into a "named" rule).
pub fn duplicate(rules: &mut Vec<PriorityRule>, id: &str, suffix: &str, new_id: String) -> Option<String> {
    let i = index_of(rules, id)?;
    let mut copy = rules[i].clone();
    copy.id = new_id.clone();
    copy.event_over_sound = false;
    copy.locked = false; // a copy of the nationwide rule is an ordinary rule, below the locked ones
    if !is_unnamed(&copy.name) {
        copy.name = format!("{}{}", copy.name.trim_end(), suffix);
    }
    let at = (i + 1).max(pinned(rules));
    rules.insert(at, copy);
    Some(new_id)
}

/// Switch a rule on or off (applies at once; it is not part of Save).
pub fn set_enabled(rules: &mut [PriorityRule], id: &str, on: bool) -> bool {
    match rules.iter_mut().find(|r| r.id == id) {
        Some(r) if r.enabled != on => {
            r.enabled = on;
            true
        }
        _ => false,
    }
}

/// Remove a rule; returns the id to select next (the one that takes its place, else the last).
/// A locked rule is not removed (None).
pub fn remove(rules: &mut Vec<PriorityRule>, id: &str) -> Option<String> {
    let i = index_of(rules, id).filter(|i| !rules[*i].locked)?;
    rules.remove(i);
    rules.get(i).or_else(|| rules.last()).map(|r| r.id.clone())
}

/// What goes to the file and to the engine: every rule except an unsaved new one.
pub fn persisted(rules: &[PriorityRule], draft: Option<&str>) -> Vec<PriorityRule> {
    rules.iter().filter(|r| Some(r.id.as_str()) != draft).cloned().collect()
}

/// The bytes of rules.json. A list written by the app is a plain array, as before (older files load
/// unchanged); an empty list is written as `{"rules": []}` so it does not load back as the seed rules.
pub fn file_bytes(rules: &[PriorityRule]) -> Vec<u8> {
    if rules.is_empty() {
        b"{\n  \"rules\": []\n}".to_vec()
    } else {
        serde_json::to_vec_pretty(rules).unwrap_or_default()
    }
}

/// True when two rules hold the same values (what "unsaved" compares).
pub fn same(a: &PriorityRule, b: &PriorityRule) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    // "Rule" and "" both mean no name (the file loader fills "Rule" in for an empty one).
    for r in [&mut a, &mut b] {
        if is_unnamed(&r.name) {
            r.name = String::new();
        }
    }
    a.to_value() == b.to_value()
}

/// A brand-new rule, the same defaults the old New button used. Not persisted until Save.
pub fn new_rule(id: String) -> PriorityRule {
    PriorityRule {
        id,
        name: String::new(),
        enabled: true,
        locked: false,
        city_ids: Vec::new(),
        area_codes: Vec::new(),
        threat_kinds: vec![ThreatKind::RedAlert],
        nationwide_only: false,
        match_drills: false,
        priority: warroom_core::AlertPriority::High,
        popup: true,
        focus_window: true,
        play_sound: true,
        sound_asset: None,
        sound_repeat: 1,
        sound_pause_s: 0,
        then_sounds: Vec::new(),
        repeat_until_ack: false,
        volume: 1.0,
        announce_cities: true,
        playback_order: warroom_core::legacy_playback_order(),
        announce_alert_type: true,
        event_over_sound: false,
    }
}

/// One edit of a rule's sound sequence in the editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepEdit {
    Sound(usize, Option<String>),
    Repeat(usize, i32),
    Pause(usize, i32),
    Move(usize, i32),
    Remove(usize),
    Add,
}

/// Apply one edit to a sound sequence, within its limits: 1 to 9 plays, 0 to 60 s of wait (1 s steps up to 10 s,
/// then 5 s), at most `MAX_SOUND_STEPS` steps and never fewer than one. True when it changed.
pub fn edit_steps(steps: &mut Vec<warroom_core::SoundStep>, edit: StepEdit) -> bool {
    use warroom_core::{SoundStep, MAX_PAUSE_S, MAX_REPEAT, MAX_SOUND_STEPS};
    let before = steps.clone();
    match edit {
        StepEdit::Sound(i, sound) => {
            if let Some(s) = steps.get_mut(i) {
                s.sound = sound.filter(|x| !x.trim().is_empty());
            }
        }
        StepEdit::Repeat(i, d) => {
            if let Some(s) = steps.get_mut(i) {
                s.repeat = (i32::from(s.repeat) + d.signum()).clamp(1, i32::from(MAX_REPEAT)) as u8;
            }
        }
        StepEdit::Pause(i, d) => {
            if let Some(s) = steps.get_mut(i) {
                let p = i32::from(s.pause_s);
                let by = if (d > 0 && p >= 10) || (d < 0 && p > 10) { 5 } else { 1 };
                s.pause_s = (p + d.signum() * by).clamp(0, i32::from(MAX_PAUSE_S)) as u16;
            }
        }
        StepEdit::Move(i, d) => {
            let j = i as i64 + i64::from(d.signum());
            if i < steps.len() && j >= 0 && (j as usize) < steps.len() {
                steps.swap(i, j as usize);
            }
        }
        StepEdit::Remove(i) => {
            if steps.len() > 1 && i < steps.len() {
                steps.remove(i);
            }
        }
        StepEdit::Add => {
            if steps.len() < MAX_SOUND_STEPS {
                steps.push(SoundStep::default());
            }
        }
    }
    *steps != before
}

/// What the Play button asks the app's existing preview path to play: the rule's sound (or the Settings alert
/// sound when the rule uses the default) at the rule's volume times the master volume. Never played in tests.
pub fn preview_request(rule_sound: &str, default_sound: &str, rule_volume: f32, master: f32) -> (String, f32) {
    let id = if rule_sound.trim().is_empty() { default_sound } else { rule_sound };
    (id.to_string(), (rule_volume * master).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use warroom_core::{Alert, AlertPriority, City, EngineSettings, RuleEngine};

    fn rule(id: &str) -> PriorityRule {
        let mut r = new_rule(id.into());
        r.name = String::new();
        r
    }
    fn rules(n: usize) -> Vec<PriorityRule> {
        (0..n).map(|i| rule(&format!("r{i}"))).collect()
    }
    fn ids(v: &[PriorityRule]) -> String {
        v.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join(",")
    }
    fn index() -> CityIndex {
        CityIndex::bundled(crate::assets::CITIES_JSON).expect("bundled catalog")
    }

    #[test]
    fn an_unnamed_area_rule_titles_in_hebrew_with_the_hebrew_area_name_and_no_latin() {
        // "IT" was once shown as the title of the unnamed Dan / early-warning rule. That was the Hebrew word דן (dalet, final
        // nun) set in bold, which reads like "IT" at a glance. The title is the catalog's Hebrew name: never a code,
        // never a Latin fallback. Pinned here for the "Dan" area and for every area in the catalog.
        let ix = index();
        let mut r = rule("dan");
        r.area_codes = vec![18];
        r.threat_kinds = vec![ThreatKind::EarlyWarning];
        let he = row_text(&r, &ix, "", Lang::He);
        assert_eq!(he.title, "\u{5d3}\u{5df}", "{:?}", he.title);
        assert_eq!(row_text(&r, &ix, "", Lang::En).title, "Dan");
        for a in ix.areas() {
            let mut r = rule("x");
            r.area_codes = vec![a.code];
            let t = row_text(&r, &ix, "", Lang::He).title;
            assert_eq!(t, a.he, "area {}", a.code);
            assert!(!t.chars().any(|c| c.is_ascii_alphabetic()), "Latin letters in the Hebrew title of area {}: {t:?}", a.code);
        }
    }

    #[test]
    fn line_one_names_up_to_three_places_then_more_and_areas_by_area_name() {
        let ix = index();
        let mut r = rule("a");
        let c: Vec<_> = ix.cities().iter().take(5).collect();
        r.city_ids = c.iter().map(|c| c.id).collect();
        let en = where_text(&r, &ix, Lang::En);
        assert_eq!(en, format!("{} · {} · {} · +2 more", c[0].display(Lang::En), c[1].display(Lang::En), c[2].display(Lang::En)));
        let he = where_text(&r, &ix, Lang::He);
        assert!(he.starts_with(&c[0].he) && he.ends_with("ועוד 2"), "{he}");
        r.city_ids = vec![c[0].id, c[1].id];
        assert!(!where_text(&r, &ix, Lang::En).contains("more"));
        r.city_ids.clear();
        let area = &ix.areas()[0];
        r.area_codes = vec![area.code];
        assert_eq!(where_text(&r, &ix, Lang::En), area.display(Lang::En));
        r.area_codes.clear();
        assert_eq!(where_text(&r, &ix, Lang::He), "בכל הארץ");
        // an id the catalog does not know is skipped, and an all-unknown list reads as everywhere
        r.city_ids = vec![-5];
        assert_eq!(where_text(&r, &ix, Lang::En), "Everywhere");
    }

    #[test]
    fn unnamed_means_empty_rule_or_the_old_label() {
        for n in ["", "  ", "Rule", "כלל חדש"] {
            assert!(is_unnamed(n), "{n:?}");
        }
        assert!(!is_unnamed("Home"));
        assert!(!is_unnamed("בית"));
    }

    #[test]
    fn where_is_derived_from_the_two_lists() {
        let mut r = rule("a");
        assert_eq!(where_of(&r), Where::Everywhere);
        r.city_ids = vec![1];
        assert_eq!(where_of(&r), Where::Places);
        r.city_ids.clear();
        r.area_codes = vec![10];
        assert_eq!(where_of(&r), Where::Areas);
        for w in [Where::Places, Where::Areas, Where::Everywhere] {
            assert_eq!(Where::from_index(w.index()), w);
        }
    }

    #[test]
    fn save_is_blocked_for_places_or_areas_with_nothing_picked() {
        assert_eq!(validate(Where::Places, 0, 5), Some("rules.need_place"));
        assert_eq!(validate(Where::Areas, 5, 0), Some("rules.need_area"));
        assert_eq!(validate(Where::Everywhere, 0, 0), None);
        assert_eq!(validate(Where::Places, 1, 0), None);
        assert_eq!(validate(Where::Areas, 0, 2), None);
        // the messages exist in both languages and say what to do
        for k in ["rules.need_place", "rules.need_area"] {
            assert!(tr(Lang::He, k).contains("בכל הארץ") && tr(Lang::En, k).contains("Everywhere"), "{k}");
        }
    }

    #[test]
    fn threat_text_names_up_to_two_then_more_and_empty_means_all() {
        let mut r = rule("a");
        r.threat_kinds.clear();
        assert_eq!(threat_text(&r, Lang::En), (vec![], "All alert types".to_string()));
        assert_eq!(threat_text(&r, Lang::He).1, "כל סוגי ההתרעות");
        r.threat_kinds = vec![ThreatKind::RedAlert, ThreatKind::HostileAircraft, ThreatKind::EarlyWarning, ThreatKind::NonConventional];
        let (g, t) = threat_text(&r, Lang::En);
        assert_eq!(g, vec![0, 5]);
        assert_eq!(t, "Rockets and missiles · Hostile aircraft intrusion · +2 more");
        assert!(threat_text(&r, Lang::He).1.ends_with("ועוד 2"));
    }

    #[test]
    fn sound_text_is_the_rules_sound_the_default_or_no_sound() {
        let mut r = rule("a");
        assert_eq!(sound_text(&r, "redalert", Lang::En), "Red Alert siren (loud)");
        r.sound_asset = Some("bell".into());
        assert_eq!(sound_text(&r, "redalert", Lang::En), "Bell");
        assert_eq!(sound_text(&r, "redalert", Lang::He), "פעמון");
        r.play_sound = false;
        assert_eq!(sound_text(&r, "redalert", Lang::En), "No sound");
        assert_eq!(sound_text(&r, "redalert", Lang::He), "ללא צליל");
    }

    #[test]
    fn a_named_rule_puts_its_name_on_line_one_and_the_match_moves_to_line_two() {
        let ix = index();
        let mut r = rule("a");
        let t = row_text(&r, &ix, "redalert", Lang::En);
        assert_eq!(t.title, "Everywhere");
        assert!(t.sub.starts_with("Rockets and missiles · "), "{}", t.sub);
        r.name = "Home".into();
        let t = row_text(&r, &ix, "redalert", Lang::En);
        assert_eq!(t.title, "Home");
        assert!(t.sub.starts_with("Everywhere · Rockets and missiles · "), "{}", t.sub);
        assert!(t.tip.starts_with("Home\nEverywhere"), "the tooltip carries the whole text: {}", t.tip);
        // no engine words, and never the word "priority" for a list position
        for lang in [Lang::En, Lang::He] {
            let all = format!("{}{}", tr(lang, "rules.hint"), tr(lang, "rules.empty_body"));
            assert!(!all.contains("עדיפות") && !all.to_lowercase().contains("priority"), "{all}");
        }
    }

    #[test]
    fn counts_say_one_rule_or_n_rules() {
        assert_eq!(count_text(1, Lang::En), "1 rule");
        assert_eq!(count_text(12, Lang::En), "12 rules");
        assert_eq!(count_text(1, Lang::He), "כלל אחד");
        assert_eq!(count_text(12, Lang::He), "12 כללים");
    }

    #[test]
    fn reorder_by_drop_by_keys_and_by_menu() {
        let mut v = rules(5);
        // drag r3 up to the top
        assert!(move_to(&mut v, 3, 0));
        assert_eq!(ids(&v), "r3,r0,r1,r2,r4");
        // drag r3 to the end
        assert!(move_to(&mut v, 0, 4));
        assert_eq!(ids(&v), "r0,r1,r2,r4,r3");
        // a drop where it started, or off the list, changes nothing
        assert!(!move_to(&mut v, 2, 2));
        assert!(!move_to(&mut v, 2, 9));
        assert_eq!(ids(&v), "r0,r1,r2,r4,r3");
        // Alt+Up / Alt+Down: one step, no wrap
        assert!(move_by(&mut v, "r2", -1));
        assert_eq!(ids(&v), "r0,r2,r1,r4,r3");
        assert!(move_by(&mut v, "r2", 1));
        assert!(!move_by(&mut v, "r0", -1), "first row cannot go up");
        assert!(!move_by(&mut v, "r3", 1), "last row cannot go down");
        assert!(!move_by(&mut v, "nope", 1));
        assert_eq!(ids(&v), "r0,r1,r2,r4,r3");
        // menu: Move to top
        assert!(move_top(&mut v, "r4"));
        assert_eq!(ids(&v), "r4,r0,r1,r2,r3");
        assert!(!move_top(&mut v, "r4"));
    }

    #[test]
    fn menu_items_are_disabled_when_they_would_do_nothing() {
        let v = rules(3);
        assert_eq!(can_move(&v, "r0"), (false, true, false));
        assert_eq!(can_move(&v, "r1"), (true, true, true));
        assert_eq!(can_move(&v, "r2"), (true, false, true));
        assert_eq!(can_move(&v[..1], "r0"), (false, false, false));
    }

    #[test]
    fn duplicate_inserts_a_copy_below_with_a_new_id_and_the_suffix_on_a_real_name() {
        let mut v = rules(3);
        v[1].name = "Home".into();
        let id = duplicate(&mut v, "r1", " (copy)", "new1".into()).unwrap();
        assert_eq!(id, "new1");
        assert_eq!(ids(&v), "r0,r1,new1,r2");
        assert_eq!(v[2].name, "Home (copy)");
        assert_eq!(v[1].name, "Home");
        // an unnamed rule stays unnamed
        let id = duplicate(&mut v, "r0", " (copy)", "new0".into()).unwrap();
        assert_eq!(ids(&v), "r0,new0,r1,new1,r2");
        assert!(is_unnamed(&v.iter().find(|r| r.id == id).unwrap().name));
        assert!(duplicate(&mut v, "zz", " (copy)", "x".into()).is_none());
        assert_eq!(tr(Lang::He, "rules.copy_suffix"), " (עותק)");
    }

    #[test]
    fn the_switch_applies_at_once_and_reports_a_change() {
        let mut v = rules(2);
        assert!(set_enabled(&mut v, "r1", false));
        assert!(!v[1].enabled && v[0].enabled);
        assert!(!set_enabled(&mut v, "r1", false), "no change");
        assert!(!set_enabled(&mut v, "zz", true));
    }

    #[test]
    fn delete_selects_the_neighbour_and_can_empty_the_list() {
        let mut v = rules(3);
        assert_eq!(remove(&mut v, "r1").as_deref(), Some("r2"));
        assert_eq!(remove(&mut v, "r2").as_deref(), Some("r0"));
        assert_eq!(remove(&mut v, "r0"), None);
        assert!(v.is_empty());
        assert_eq!(remove(&mut v, "r0"), None);
    }

    #[test]
    fn an_unsaved_new_rule_is_not_persisted() {
        let v = rules(3);
        assert_eq!(ids(&persisted(&v, Some("r1"))), "r0,r2");
        assert_eq!(ids(&persisted(&v, None)), "r0,r1,r2");
    }

    #[test]
    fn round_trip_through_the_rules_file_keeps_every_field_and_the_order() {
        let mut v = rules(4);
        v[0].name = "בית".into();
        v[0].city_ids = vec![5000, 7];
        v[1].area_codes = vec![10, 20];
        v[1].threat_kinds = vec![ThreatKind::HostileAircraft, ThreatKind::EarlyWarning];
        v[1].enabled = false;
        v[1].priority = AlertPriority::Critical;
        v[2].sound_asset = Some("bell".into());
        v[2].volume = 0.4;
        v[2].play_sound = false;
        v[3].nationwide_only = true;
        v[3].match_drills = true;
        v[3].announce_cities = true;
        v[3].popup = false;
        v[3].focus_window = false;
        move_to(&mut v, 3, 0);
        let back = warroom_core::load_rules(&file_bytes(&v));
        // the locked nationwide rule comes back first (it was not in this list); the rest keep their order and fields
        assert_eq!(back.len(), 5);
        assert_eq!(back[0].id, warroom_core::NATIONWIDE_RULE_ID);
        for (a, b) in v.iter().zip(&back[1..]) {
            assert!(same(a, b), "{a:?} vs {b:?}");
        }
        assert_eq!(ids(&back[1..]), ids(&v));
    }

    /// The locked nationwide rule never moves, cannot be deleted, and no rule goes above it: by keys, menu or drop.
    #[test]
    fn the_locked_rule_stays_first_and_nothing_goes_above_it() {
        let mut v = rules(3);
        v[0].locked = true;
        assert_eq!(can_move(&v, "r0"), (false, false, false));
        assert_eq!(can_move(&v, "r1"), (false, true, false), "r1 is already the highest it can be");
        assert!(!move_by(&mut v, "r0", 1), "the locked rule does not move down");
        assert!(!move_by(&mut v, "r1", -1), "nothing moves above it");
        assert!(move_top(&mut v, "r2"));
        assert_eq!(ids(&v), "r0,r2,r1", "to the top means just below it");
        assert!(move_to(&mut v, 2, 0));
        assert_eq!(ids(&v), "r0,r1,r2", "a drop above it lands just below it");
        assert!(!can_delete(&v, "r0") && can_delete(&v, "r1"));
        assert_eq!(remove(&mut v, "r0"), None);
        assert_eq!(v.len(), 3);
        let copy = duplicate(&mut v, "r0", " copy", "c".into()).unwrap();
        let c = v.iter().position(|r| r.id == copy).unwrap();
        assert!(c == 1 && !v[c].locked, "the copy is an ordinary rule right below");
    }

    #[test]
    fn the_sound_sequence_editor_keeps_its_limits() {
        use warroom_core::{SoundStep, MAX_SOUND_STEPS};
        let mut s = vec![SoundStep::default()];
        assert!(!edit_steps(&mut s, StepEdit::Remove(0)), "the last step stays");
        assert!(!edit_steps(&mut s, StepEdit::Repeat(0, -1)), "at least one play");
        for _ in 0..20 {
            edit_steps(&mut s, StepEdit::Repeat(0, 1));
        }
        assert_eq!(s[0].repeat, 9);
        let mut waits = Vec::new();
        for _ in 0..20 {
            edit_steps(&mut s, StepEdit::Pause(0, 1));
            waits.push(s[0].pause_s);
        }
        assert_eq!(&waits[..13], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 15, 20, 25]);
        assert_eq!(s[0].pause_s, 60);
        edit_steps(&mut s, StepEdit::Pause(0, -1));
        assert_eq!(s[0].pause_s, 55);
        for _ in 0..20 {
            edit_steps(&mut s, StepEdit::Add);
        }
        assert_eq!(s.len(), MAX_SOUND_STEPS);
        assert!(edit_steps(&mut s, StepEdit::Sound(1, Some("warning".into()))));
        assert!(edit_steps(&mut s, StepEdit::Move(1, -1)));
        assert_eq!(s[0].sound.as_deref(), Some("warning"));
        assert!(!edit_steps(&mut s, StepEdit::Move(0, -1)));
        assert!(edit_steps(&mut s, StepEdit::Sound(0, Some(String::new()))), "an empty id is the alert sound");
        assert_eq!(s[0].sound, None);
    }

    #[test]
    fn an_empty_list_round_trips_as_only_the_nationwide_rule_not_as_the_seed_rules() {
        let back = warroom_core::load_rules(&file_bytes(&[]));
        assert_eq!(ids(&back), warroom_core::NATIONWIDE_RULE_ID, "{back:?}");
    }

    #[test]
    fn existing_rules_files_still_load_both_shapes_and_junk_falls_back_to_the_seeds() {
        let seeds = warroom_core::seed_rules();
        let plain = serde_json::to_vec_pretty(&seeds).unwrap();
        assert_eq!(warroom_core::load_rules(&plain).len(), seeds.len());
        let wrapped = serde_json::to_vec(&serde_json::json!({ "rules": seeds.iter().map(|r| r.to_value()).collect::<Vec<_>>() })).unwrap();
        assert_eq!(warroom_core::load_rules(&wrapped).len(), seeds.len());
        assert_eq!(warroom_core::load_rules(b"not json").len(), seeds.len());
        assert_eq!(warroom_core::load_rules(b"[]").len(), seeds.len(), "a bare empty array is still the safety net");
        assert_eq!(warroom_core::load_rules(b"{\"x\":1}").len(), seeds.len());
    }

    #[test]
    fn same_sees_every_edit() {
        let a = rule("a");
        assert!(same(&a, &a.clone()));
        let mut b = a.clone();
        b.volume = 0.5;
        assert!(!same(&a, &b));
        let mut c = a.clone();
        c.city_ids.push(3);
        assert!(!same(&a, &c));
    }

    fn city(id: i64, area: i64) -> City {
        City { id, he: String::new(), en: String::new(), ar: String::new(), ru: String::new(), es: String::new(), area, countdown: 60, lat: 0.0, lng: 0.0 }
    }

    /// The first rule that matches a city wins, so the order the list shows is the order that runs.
    #[test]
    fn evaluate_follows_list_order() {
        use warroom_core::ThreatKind::RedAlert;
        let mut loud = rule("loud");
        loud.priority = AlertPriority::Critical;
        loud.city_ids = vec![1];
        let mut quiet = rule("quiet");
        quiet.priority = AlertPriority::Low;
        quiet.city_ids = vec![1];
        let settings = EngineSettings::default();
        let run = |rules: &[PriorityRule]| {
            let mut a = Alert {
                id: "a".into(),
                notification_id: None,
                time_ms: 0,
                receipt_ms: 0,
                threat: RedAlert,
                feed_id: None,
                city_names_he: vec![],
                cities: vec![city(1, 10)],
                is_drill: false,
                is_nationwide: false,
                system_text: None,
                priority: AlertPriority::Low,
                matched_rule_id: None,
            };
            RuleEngine { rules, settings: &settings }.evaluate(&mut a);
            a.matched_rule_id.unwrap_or_default()
        };
        let mut v = vec![loud, quiet];
        assert_eq!(run(&v), "loud");
        assert!(move_by(&mut v, "loud", 1));
        assert_eq!(run(&v), "quiet", "moving a rule down hands the match to the one above it");
        assert!(move_top(&mut v, "loud"));
        assert_eq!(run(&v), "loud");
        // a duplicate sits below its original, so the original still wins
        let id = duplicate(&mut v, "loud", " (copy)", "dup".into()).unwrap();
        assert_eq!(run(&v), "loud");
        assert_eq!(v[1].id, id);
        // switching the winner off hands the match on
        assert!(set_enabled(&mut v, "loud", false));
        assert_eq!(run(&v), "dup");
    }

    #[test]
    fn the_preview_uses_the_rules_sound_or_the_default_at_rule_times_master_volume() {
        assert_eq!(preview_request("bell", "redalert", 0.5, 0.8), ("bell".to_string(), 0.4));
        assert_eq!(preview_request("", "redalert", 1.0, 0.0), ("redalert".to_string(), 0.0));
        assert_eq!(preview_request("  ", "redalert", 2.0, 1.0).1, 1.0);
    }

    #[test]
    fn a_new_rule_matches_the_old_defaults() {
        let r = new_rule("x".into());
        assert!(r.enabled && r.popup && r.focus_window && r.play_sound);
        assert_eq!(r.threat_kinds, vec![ThreatKind::RedAlert]);
        assert!(is_unnamed(&r.name));
        assert_eq!(where_of(&r), Where::Everywhere);
    }
    #[test]
    fn rule_and_an_empty_name_are_the_same_so_a_loaded_rule_is_not_dirty() {
        let mut a = rule("a");
        let mut b = rule("a");
        a.name = "Rule".into();
        b.name = String::new();
        assert!(same(&a, &b));
        b.name = "Home".into();
        assert!(!same(&a, &b));
    }

    #[test]
    fn under_a_name_two_or_more_places_are_counted() {
        let ix = index();
        let mut r = rule("a");
        r.name = "Home".into();
        r.city_ids = vec![ix.cities().first().map(|c| c.id).unwrap_or(1)];
        assert!(row_text(&r, &ix, "redalert", Lang::En).sub.starts_with(&where_text(&r, &ix, Lang::En)));
        let two: Vec<i64> = ix.cities().iter().take(2).map(|c| c.id).collect();
        if two.len() == 2 {
            r.city_ids = two;
            assert!(row_text(&r, &ix, "redalert", Lang::En).sub.starts_with("2 places"));
            assert!(row_text(&r, &ix, "redalert", Lang::He).sub.starts_with("2 מקומות"));
        }
    }
    #[test]
    fn new_and_duplicated_rules_start_with_event_over_sound_off() {
        assert!(!new_rule("user-1".into()).event_over_sound);
        let mut rules = warroom_core::seed_rules();
        assert!(rules.iter().find(|r| r.id == "seed-control-active").unwrap().event_over_sound);
        let id = duplicate(&mut rules, "seed-control-active", " copy", "user-2".into()).unwrap();
        assert!(!rules.iter().find(|r| r.id == id).unwrap().event_over_sound);
    }
}

/// The Sound row's sample: each step's sound name, joined in order ("Red Alert siren → Bell", "←" in Hebrew).
pub fn sound_sequence_text(r: &PriorityRule, default_sound: &str, lang: Lang) -> String {
    let name = |id: Option<&str>| -> String {
        let id = id.filter(|s| !s.trim().is_empty()).unwrap_or(default_sound);
        warroom_core::sounds::CATALOG
            .iter()
            .find(|c| c.id == id)
            .map(|c| if lang == Lang::He { c.he } else { c.en }.to_string())
            .or_else(|| crate::custom_sound_name(id))
            .unwrap_or_else(|| id.to_string())
    };
    let arrow = if lang == Lang::He { " ← " } else { " → " };
    r.sound_steps()
        .iter()
        .map(|s| {
            let mut t = name(s.sound.as_deref());
            if s.repeat > 1 {
                t.push_str(&format!(" ×{}", s.repeat));
            }
            t
        })
        .collect::<Vec<_>>()
        .join(arrow)
}

/// The Place names row's sample: the rule's first one or two places, or the first place of its first area,
/// or Haifa for a rule that matches everywhere.
pub fn places_sample(r: &PriorityRule, cities: &CityIndex, lang: Lang) -> String {
    match where_of(r) {
        Where::Places => {
            let names: Vec<String> = r.city_ids.iter().filter_map(|id| cities.by_id(*id).map(|c| c.display(lang).to_string())).collect();
            let mut out = names.iter().take(2).cloned().collect::<Vec<_>>().join(", ");
            if names.len() > 2 {
                out.push('…');
            }
            if out.is_empty() { haifa(cities, lang) } else { out }
        }
        Where::Areas => r
            .area_codes
            .first()
            .and_then(|code| cities.cities().iter().find(|c| c.area == *code))
            .map(|c| c.display(lang).to_string())
            .unwrap_or_else(|| haifa(cities, lang)),
        Where::Everywhere => haifa(cities, lang),
    }
}

fn haifa(cities: &CityIndex, lang: Lang) -> String {
    cities
        .by_hebrew("חיפה")
        .or_else(|| cities.cities().iter().find(|c| c.he.starts_with("חיפה")))
        .map(|c| c.display(lang).to_string())
        .unwrap_or_else(|| if lang == Lang::He { "חיפה".into() } else { "Haifa".into() })
}

