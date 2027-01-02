//! First-run setup logic (SPEC §25, D293).
//!
//! Shown only on a fresh install detected BEFORE default settings/rules/db are written.
//! Existing installs never see setup. A pending marker ensures closing midway shows
//! setup again on the next launch until Finish saves cleanly.

use std::path::Path;

use crate::cities::CityIndex;
use crate::i18n::{tr, Lang};
use crate::model::{AlertPriority, ThreatKind};
use crate::rules::{ensure_nationwide_first, PriorityRule, NATIONWIDE_RULE_ID};
use crate::settings::AppSettings;

/// Stable rule ID for the home-city early-warning rule (SPEC §25.5).
pub const HOME_EARLY_WARNING_RULE_ID: &str = "setup-home-early";
/// Stable rule ID for the home-city rockets-and-missiles (red alert) rule (SPEC §25.5).
pub const HOME_RED_ALERT_RULE_ID: &str = "setup-home-red";

const PENDING_FILE: &str = "setup.pending";

/// Starter control-room rule IDs replaced by the two home-city rules on a new install.
/// The locked `seed-nationwide` rule is always kept so nationwide alerts continue to work.
const STARTER_CONTROL_RULE_IDS: [&str; 2] = ["seed-control-active", "seed-control-preemptive"];

/// Choices collected by the two-screen first-run setup flow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupChoice {
    pub lang: Lang,
    /// Selected home city ID from `CityIndex`. Required to finish.
    pub home_city_id: Option<i64>,
    /// When true, unmatched non-nationwide alerts are silent (nationwide still come through).
    pub mute_unmatched: bool,
}

/// Detect the initial UI language from an OS locale string (SPEC §25.3).
/// `he`, `he-*`, `he_*`, or legacy `iw` -> Hebrew; anything else -> English.
pub fn detect_os_lang(locale: Option<&str>) -> Lang {
    let Some(raw) = locale else {
        return Lang::En;
    };
    let lower = raw.trim().to_ascii_lowercase();
    let tag = lower.split(['.', '@']).next().unwrap_or("");
    if tag == "he"
        || tag.starts_with("he-")
        || tag.starts_with("he_")
        || tag == "iw"
        || tag.starts_with("iw-")
        || tag.starts_with("iw_")
    {
        Lang::He
    } else {
        Lang::En
    }
}

/// Detect the OS UI language from standard environment variables (`LC_ALL`, `LC_MESSAGES`, `LANG`).
pub fn os_default_lang() -> Lang {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return detect_os_lang(Some(&val));
            }
        }
    }
    Lang::En
}

/// True only on a new install (no prior settings, rules, or db) OR when a previous
/// new-install setup was closed before Finish (`setup.pending` exists).
///
/// Must be called at startup BEFORE writing default settings, rules, or opening `warroom.db`.
pub fn is_first_run(data_dir: &Path) -> bool {
    if data_dir.join(PENDING_FILE).exists() {
        return true;
    }
    let existing = [
        "settings.json",
        "settings.json.bak",
        "rules.json",
        "rules.json.bak",
        "history.db",
        "warroom.db",
    ];
    !existing.iter().any(|name| data_dir.join(name).exists())
}

/// Persist the pending marker so closing midway shows setup again on next launch (SPEC §25.1).
pub fn mark_setup_pending(data_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(data_dir.join(PENDING_FILE), b"pending\n")
}

/// Clear the pending marker after Finish saves settings and rules cleanly.
pub fn clear_setup_pending(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(PENDING_FILE));
}

/// Build the two ordinary §23 rules for the chosen home city (SPEC §25.5):
/// 1. `{city} · Early warning` / `{city} · התרעה מקדימה` (`EarlyWarning`, Medium)
/// 2. `{city} · Rockets and missiles` / `{city} · ירי רקטות וטילים` (`RedAlert`, Critical)
pub fn build_home_city_rules(city_id: i64, city_name: &str, lang: Lang) -> Vec<PriorityRule> {
    let early_name = tr(lang, "setup.rule.early").replace("{city}", city_name);
    let red_name = tr(lang, "setup.rule.red").replace("{city}", city_name);
    vec![
        PriorityRule {
            id: HOME_EARLY_WARNING_RULE_ID.into(),
            name: early_name,
            enabled: true,
            locked: false,
            city_ids: vec![city_id],
            area_codes: Vec::new(),
            threat_kinds: vec![ThreatKind::EarlyWarning],
            nationwide_only: false,
            match_drills: false,
            priority: AlertPriority::Medium,
            popup: true,
            focus_window: false,
            play_sound: true,
            sound_asset: Some("warning".into()),
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: false,
            playback_order: crate::rules::legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: false,
        },
        PriorityRule {
            id: HOME_RED_ALERT_RULE_ID.into(),
            name: red_name,
            enabled: true,
            locked: false,
            city_ids: vec![city_id],
            area_codes: Vec::new(),
            threat_kinds: vec![ThreatKind::RedAlert],
            nationwide_only: false,
            match_drills: false,
            priority: AlertPriority::Critical,
            popup: true,
            focus_window: true,
            play_sound: true,
            sound_asset: Some("redalert3".into()),
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: false,
            playback_order: crate::rules::legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: true,
        },
    ]
}

/// Apply the user's first-run setup choices to `settings` and `rules` (SPEC §25.5).
///
/// Replaces the starter control-room rules with the two home-city rules while keeping
/// the locked `seed-nationwide` rule first. Idempotent on retry/double-click.
pub fn apply_first_run_setup(
    settings: &mut AppSettings,
    rules: &mut Vec<PriorityRule>,
    choice: &SetupChoice,
    cities: &CityIndex,
) -> Result<(), String> {
    let raw_id = choice
        .home_city_id
        .ok_or_else(|| "a home city is required to finish setup".to_string())?;
    let city_id = cities.current_id(raw_id);
    let city = cities
        .by_id(city_id)
        .ok_or_else(|| format!("unknown city id {city_id}"))?;
    let city_name = city.display(choice.lang);

    settings.lang = choice.lang;
    settings.mute_unmatched = choice.mute_unmatched;
    settings.home_city_id = Some(city_id);
    settings.setup_completed = true;

    // Replace the starter control-room rules and any prior setup rules; keep nationwide.
    rules.retain(|r| {
        r.id == NATIONWIDE_RULE_ID
            || (!STARTER_CONTROL_RULE_IDS.contains(&r.id.as_str())
                && r.id != HOME_EARLY_WARNING_RULE_ID
                && r.id != HOME_RED_ALERT_RULE_ID)
    });
    ensure_nationwide_first(rules);
    let home_rules = build_home_city_rules(city_id, city_name, choice.lang);
    let insert_at = usize::from(!rules.is_empty());
    for (offset, rule) in home_rules.into_iter().enumerate() {
        rules.insert(insert_at + offset, rule);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cities::City;
    use crate::model::Alert;
    use crate::rules::{seed_rules, RuleEngine};

    fn sample_index() -> CityIndex {
        let json = r#"{
            "cities": {
                "רעננה": {"id": 100, "he": "רעננה", "en": "Ra'anana", "area": 10, "countdown": 90, "lat": 32.18, "lng": 34.87},
                "חיפה": {"id": 200, "he": "חיפה", "en": "Haifa", "area": 20, "countdown": 60, "lat": 32.8, "lng": 34.99},
                "תל אביב - מרכז": {"id": 300, "he": "תל אביב - מרכז", "en": "Tel Aviv - Center", "area": 30, "countdown": 90, "lat": 32.08, "lng": 34.78},
                "חולון": {"id": 400, "he": "חולון", "en": "Holon", "area": 30, "countdown": 90, "lat": 32.01, "lng": 34.77}
            },
            "areas": {
                "10": {"he": "שרון", "en": "Sharon"},
                "20": {"he": "כרמל", "en": "Carmel"},
                "30": {"he": "דן", "en": "Dan"}
            }
        }"#;
        CityIndex::from_json(json.as_bytes()).expect("valid sample catalog")
    }

    fn make_alert(threat: ThreatKind, cities: Vec<City>, is_nationwide: bool) -> Alert {
        Alert {
            id: "a1".into(),
            notification_id: Some("n1".into()),
            time_ms: 1_700_000_000_000,
            receipt_ms: 1_700_000_000_000,
            threat,
            is_drill: false,
            is_nationwide,
            feed_id: None,
            city_names_he: cities.iter().map(|c| c.he.clone()).collect(),
            cities,
            system_text: None,
            priority: AlertPriority::Low,
            matched_rule_id: None,
        }
    }

    #[test]
    fn os_locale_detection_matches_spec_25_3() {
        assert_eq!(detect_os_lang(Some("he")), Lang::He);
        assert_eq!(detect_os_lang(Some("he-IL")), Lang::He);
        assert_eq!(detect_os_lang(Some("he_IL.UTF-8")), Lang::He);
        assert_eq!(detect_os_lang(Some("iw_IL")), Lang::He);
        assert_eq!(detect_os_lang(Some("IW")), Lang::He);
        assert_eq!(detect_os_lang(Some("en_US.UTF-8")), Lang::En);
        assert_eq!(detect_os_lang(Some("fr-FR")), Lang::En);
        assert_eq!(detect_os_lang(None), Lang::En);
    }

    #[test]
    fn first_run_detection_checks_existing_files_and_pending_marker() {
        let dir = std::env::temp_dir().join(format!(
            "warroom-setup-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // Non-existent dir -> fresh install.
        assert!(is_first_run(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(is_first_run(&dir));

        // Closing midway: warroom.db exists + setup.pending exists -> still first run.
        mark_setup_pending(&dir).unwrap();
        std::fs::write(dir.join("warroom.db"), b"").unwrap();
        assert!(is_first_run(&dir));

        // After Finish: pending cleared and settings.json exists -> not first run.
        std::fs::write(dir.join("settings.json"), b"{}").unwrap();
        clear_setup_pending(&dir);
        assert!(!is_first_run(&dir));

        // Existing rules.json alone (even empty rules) -> not first run.
        std::fs::remove_file(dir.join("settings.json")).unwrap();
        std::fs::remove_file(dir.join("warroom.db")).unwrap();
        std::fs::write(dir.join("rules.json"), br#"{"rules":[]}"#).unwrap();
        assert!(!is_first_run(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_creates_two_spec_rules_replaces_control_seeds_and_keeps_nationwide() {
        let index = sample_index();
        let mut settings = AppSettings::default();
        let mut rules = seed_rules();
        let choice = SetupChoice {
            lang: Lang::He,
            home_city_id: Some(100),
            mute_unmatched: true,
        };
        apply_first_run_setup(&mut settings, &mut rules, &choice, &index).unwrap();
        // Idempotent on retry / double-click.
        apply_first_run_setup(&mut settings, &mut rules, &choice, &index).unwrap();

        assert_eq!(settings.lang, Lang::He);
        assert!(settings.mute_unmatched);
        assert_eq!(settings.home_city_id, Some(100));
        assert!(settings.setup_completed);

        // Exactly 3 rules: locked nationwide + early warning + rockets and missiles.
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].id, NATIONWIDE_RULE_ID);
        assert!(rules[0].locked);
        assert_eq!(rules[1].id, HOME_EARLY_WARNING_RULE_ID);
        assert_eq!(rules[1].name, "רעננה · התרעה מקדימה");
        assert_eq!(rules[1].threat_kinds, vec![ThreatKind::EarlyWarning]);
        assert_eq!(rules[1].priority, AlertPriority::Medium);
        assert_eq!(rules[1].sound_asset.as_deref(), Some("warning"));
        assert!(!rules[1].focus_window);

        assert_eq!(rules[2].id, HOME_RED_ALERT_RULE_ID);
        assert_eq!(rules[2].name, "רעננה · ירי רקטות וטילים");
        assert_eq!(rules[2].threat_kinds, vec![ThreatKind::RedAlert]);
        assert_eq!(rules[2].priority, AlertPriority::Critical);
        assert_eq!(rules[2].sound_asset.as_deref(), Some("redalert3"));
        assert!(rules[2].focus_window);
    }

    #[test]
    fn finish_requires_home_city() {
        let index = sample_index();
        let mut settings = AppSettings::default();
        let mut rules = seed_rules();
        let err = apply_first_run_setup(
            &mut settings,
            &mut rules,
            &SetupChoice {
                lang: Lang::En,
                home_city_id: None,
                mute_unmatched: false,
            },
            &index,
        );
        assert!(err.is_err());
        assert!(!settings.setup_completed);
    }

    #[test]
    fn mute_unmatched_silences_other_cities_keeps_home_and_nationwide_and_popups_rule_decided() {
        let index = sample_index();
        let mut settings = AppSettings::default();
        let mut rules = seed_rules();
        apply_first_run_setup(
            &mut settings,
            &mut rules,
            &SetupChoice {
                lang: Lang::En,
                home_city_id: Some(100),
                mute_unmatched: true,
            },
            &index,
        )
        .unwrap();
        let eng_settings = settings.engine();
        let engine = RuleEngine {
            rules: &rules,
            settings: &eng_settings,
        };

        // 1. Unmatched city (Haifa) -> silent, no popup.
        let haifa = index.by_id(200).unwrap().clone();
        let mut unmatched = make_alert(ThreatKind::RedAlert, vec![haifa.clone()], false);
        let d_unmatched = engine.evaluate(&mut unmatched);
        assert!(!d_unmatched.play_sound);
        assert!(d_unmatched.muted);
        assert!(!d_unmatched.popup);

        // 2. Home city red alert -> plays sound and opens popup.
        let raanana = index.by_id(100).unwrap().clone();
        let mut home_red = make_alert(ThreatKind::RedAlert, vec![raanana.clone()], false);
        let d_home_red = engine.evaluate(&mut home_red);
        assert!(d_home_red.play_sound);
        assert!(d_home_red.popup);
        assert_eq!(
            d_home_red.matched_rule_id.as_deref(),
            Some(HOME_RED_ALERT_RULE_ID)
        );

        // 3. Home city early warning -> plays warning sound and opens popup.
        let mut home_warn = make_alert(ThreatKind::EarlyWarning, vec![raanana], false);
        let d_home_warn = engine.evaluate(&mut home_warn);
        assert!(d_home_warn.play_sound);
        assert!(d_home_warn.popup);
        assert_eq!(
            d_home_warn.matched_rule_id.as_deref(),
            Some(HOME_EARLY_WARNING_RULE_ID)
        );

        // 4. Nationwide alert -> comes through with sound and popup.
        let mut nationwide = make_alert(ThreatKind::RedAlert, vec![haifa.clone()], true);
        let d_nationwide = engine.evaluate(&mut nationwide);
        assert!(d_nationwide.play_sound);
        assert!(!d_nationwide.muted);
        assert!(d_nationwide.popup);
        assert_eq!(
            d_nationwide.matched_rule_id.as_deref(),
            Some(NATIONWIDE_RULE_ID)
        );

        // 5. Unmatched NonConventional non-nationwide -> visual popup stays, sound silenced (§25.5).
        let mut nonconv = make_alert(ThreatKind::NonConventional, vec![haifa], false);
        let d_nonconv = engine.evaluate(&mut nonconv);
        assert!(d_nonconv.popup);
        assert!(!d_nonconv.play_sound);
        assert!(d_nonconv.muted);
    }

    #[test]
    fn city_search_handles_niqqud_final_letters_maqaf_and_separator_free_fallback() {
        let index = sample_index();
        // Separator-free fallback: "telaviv" matches "Tel Aviv - Center".
        let hits = index.search("telaviv", 8);
        assert_eq!(hits.first().map(|c| c.id), Some(300));
        // Maqaf / hyphen / underscore variants.
        assert_eq!(index.search("תל־אביב", 8).first().map(|c| c.id), Some(300));
        assert_eq!(index.search("Tel_Aviv", 8).first().map(|c| c.id), Some(300));
        // Hebrew final letter folding: "חולונ" matches "חולון".
        assert_eq!(index.search("חולונ", 8).first().map(|c| c.id), Some(400));
        // Hebrew niqqud stripped: "חֵיפָה" matches "חיפה".
        assert_eq!(index.search("חֵיפָה", 8).first().map(|c| c.id), Some(200));
    }

    #[test]
    fn existing_emergency_settings_files_deserialize_untouched() {
        let emergency_1 = br#"{"lang":"he","muted":false,"silentExit":true,"alertSound":"redalert","baselineSound":"message","allClearSound":"clear","alertVolume":1.0,"baselineVolume":0.5,"allClearVolume":0.3,"masterVolume":1.0,"autoAckSecs":0,"fileLog":true,"logCities":true,"appearance":2,"motion":1,"autoUpdate":true}"#;
        let emergency_4 = br#"{"lang":"en","muted":false,"silentExit":false,"alertSound":"redalert3","baselineSound":"message","allClearSound":"event_ended","alertVolume":0.9,"baselineVolume":0.4,"allClearVolume":0.3,"masterVolume":0.8,"autoAckSecs":30,"fileLog":true,"logCities":true,"appearance":1,"motion":1,"autoUpdate":true,"feedSourceOrder":"relayPrimary","eventOverSoundMigrated":true}"#;

        for (label, raw) in [("emergency.1", emergency_1.as_slice()), ("emergency.4", emergency_4.as_slice())] {
            let s: AppSettings = serde_json::from_slice(raw).expect(label);
            assert!(!s.mute_unmatched, "{label}");
            assert_eq!(s.home_city_id, None, "{label}");
            assert!(!s.setup_completed, "{label}");
        }
    }
    #[test]
    fn alert_during_setup_notifies_with_fresh_defaults_and_is_not_held() {
        let index = sample_index();
        // Before Finish: fresh-install defaults apply (not muted, mute_unmatched off, seed_rules active).
        let settings = AppSettings::default();
        let rules = seed_rules();
        assert!(!settings.muted);
        assert!(!settings.mute_unmatched);

        let eng_settings = settings.engine();
        let engine = RuleEngine {
            rules: &rules,
            settings: &eng_settings,
        };

        // Regular unmatched city alert plays baseline sound (not held/muted); popup follows rule engine (false).
        let haifa = index.by_id(200).unwrap().clone();
        let mut regular = make_alert(ThreatKind::RedAlert, vec![haifa.clone()], false);
        let d_reg = engine.evaluate(&mut regular);
        assert!(d_reg.play_sound, "unmatched alert during setup must play baseline sound");
        assert!(!d_reg.muted);
        assert!(!d_reg.popup, "popups follow fresh default rules without inventing new popup logic");

        // Nationwide alert matches locked seed-nationwide -> plays sound and opens popup over setup.
        let mut nationwide = make_alert(ThreatKind::RedAlert, vec![haifa], true);
        let d_nw = engine.evaluate(&mut nationwide);
        assert!(d_nw.play_sound);
        assert!(!d_nw.muted);
        assert!(d_nw.popup);
        assert_eq!(d_nw.matched_rule_id.as_deref(), Some(NATIONWIDE_RULE_ID));
    }

    #[test]
    fn setup_state_survives_alert_and_finish_applies_saved_rules() {
        let index = sample_index();
        let mut settings = AppSettings::default();
        let mut rules = seed_rules();

        // User is mid-setup with choices in memory.
        let in_progress = SetupChoice {
            lang: Lang::He,
            home_city_id: Some(100),
            mute_unmatched: true,
        };

        // An alert arrives during setup and is evaluated against fresh defaults.
        let haifa = index.by_id(200).unwrap().clone();
        let raanana = index.by_id(100).unwrap().clone();
        {
            let eng_settings = settings.engine();
            let engine = RuleEngine {
                rules: &rules,
                settings: &eng_settings,
            };
            let mut mid_alert = make_alert(ThreatKind::RedAlert, vec![haifa.clone()], false);
            let d = engine.evaluate(&mut mid_alert);
            assert!(d.play_sound);
            assert!(!d.muted);
        }

        // In-progress setup choices are intact; user now clicks Finish.
        assert_eq!(in_progress.lang, Lang::He);
        assert_eq!(in_progress.home_city_id, Some(100));
        assert!(in_progress.mute_unmatched);

        apply_first_run_setup(&mut settings, &mut rules, &in_progress, &index).unwrap();
        assert!(settings.setup_completed);

        // After Finish, saved rules + mute_unmatched govern subsequent alerts.
        let eng_after = settings.engine();
        let engine_after = RuleEngine {
            rules: &rules,
            settings: &eng_after,
        };
        let mut after_unmatched = make_alert(ThreatKind::RedAlert, vec![haifa], false);
        let d_unm = engine_after.evaluate(&mut after_unmatched);
        assert!(!d_unm.play_sound);
        assert!(d_unm.muted);

        let mut after_home = make_alert(ThreatKind::RedAlert, vec![raanana], false);
        let d_home = engine_after.evaluate(&mut after_home);
        assert!(d_home.play_sound);
        assert!(d_home.popup);
        assert_eq!(d_home.matched_rule_id.as_deref(), Some(HOME_RED_ALERT_RULE_ID));
    }
}
