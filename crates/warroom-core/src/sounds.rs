//! Bundled tone catalog. The ids match files under assets/sounds.
//! An empty id means "use the alert siren" on a rule.

use crate::i18n::Lang;

/// Hebrew voice clip ("האירוע הסתיים") for a real all-clear from the feed.
pub const EVENT_ENDED: &str = "event_ended";
pub const CLEAR_TONE: &str = "clear";

/// True when the feed itself marks a message as a drill or a test.
pub fn frame_marked_test(raw: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return true;
    };
    let truthy = |v: &serde_json::Value| match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_i64() == Some(1),
        serde_json::Value::String(s) => {
            let s = s.trim();
            s.eq_ignore_ascii_case("true") || s == "1"
        }
        _ => false,
    };
    let marked = |obj: &serde_json::Value| {
        ["isDrill", "isTest", "test", "drill"]
            .iter()
            .any(|key| obj.get(*key).is_some_and(truthy))
    };
    marked(&value) || value.get("data").is_some_and(marked)
}

pub struct SoundChoice {
    pub id: &'static str,
    pub en: &'static str,
    pub he: &'static str,
}

pub const CATALOG: &[SoundChoice] = &[
    SoundChoice { id: "redalert", en: "Red Alert siren (loud)", he: "צבע אדום (חזק)" },
    SoundChoice { id: "redalert3", en: "Red Alert siren", he: "צבע אדום (צופר)" },
    SoundChoice { id: "alarm", en: "Alarm", he: "אזעקה" },
    SoundChoice { id: "warning", en: "Warning", he: "אזהרה" },
    SoundChoice { id: "message", en: "Message (soft ding)", he: "הודעה (עדין)" },
    SoundChoice { id: "early_warning", en: "Early warning (voice)", he: "התרעה מקדימה (קולי)" },
    SoundChoice { id: "clear", en: "All-clear", he: "הרגעה" },
    SoundChoice { id: "bell", en: "Bell", he: "פעמון" },
    SoundChoice { id: "tone", en: "Tone", he: "צליל" },
    SoundChoice { id: "notice", en: "Notice", he: "הודעה" },
    SoundChoice { id: "drill", en: "Drill", he: "תרגיל" },
    SoundChoice { id: "hfcdrill", en: "Home Front drill", he: "תרגיל פיקוד העורף" },
    SoundChoice { id: "nearby", en: "Nearby", he: "בקרבת מקום" },
    SoundChoice { id: "threat0", en: "Alert (voice)", he: "אזעקה (קולי)" },
    SoundChoice { id: "threat2", en: "Terrorist infiltration (voice)", he: "חדירת מחבלים (קולי)" },
    SoundChoice { id: "threat5", en: "Hostile aircraft intrusion (voice)", he: "חדירת כלי טיס עוין (קולי)" },
    SoundChoice { id: "threat7", en: "Chemical, non-conventional (voice)", he: "אירוע כימי, בלתי קונבנציונלי (קולי)" },
    SoundChoice { id: "threat1", en: "Hazardous materials (voice)", he: "חומרים מסוכנים (קולי)" },
    SoundChoice { id: "threat3", en: "Earthquake (voice)", he: "רעידת אדמה (קולי)" },
    SoundChoice { id: "threat4", en: "Tsunami (voice)", he: "צונאמי (קולי)" },
    SoundChoice { id: "threat6", en: "Radiological event (voice)", he: "אירוע רדיולוגי (קולי)" },
    SoundChoice { id: "threat9", en: "Home Front drill (voice)", he: "תרגיל פיקוד העורף (קולי)" },
];

/// The event-over picker lists the voice next to the old all-clear tone.
/// Other pickers keep the shared catalog unchanged.
pub const EVENT_ENDED_CHOICE: SoundChoice = SoundChoice {
    id: "event_ended",
    en: "Event ended (voice)",
    he: "האירוע הסתיים (קולי)",
};

pub fn clear_sound_choices() -> Vec<&'static SoundChoice> {
    let mut choices: Vec<&SoundChoice> = CATALOG.iter().collect();
    let at = choices.iter().position(|c| c.id == CLEAR_TONE).map(|i| i + 1).unwrap_or(choices.len());
    choices.insert(at, &EVENT_ENDED_CHOICE);
    choices
}

pub fn label(id: &str, lang: Lang) -> &'static str {
    let Some(choice) = CATALOG.iter().find(|s| s.id == id) else {
        return "";
    };
    match lang {
        Lang::He => choice.he,
        Lang::En => choice.en,
    }
}

/// Step through the catalog. `dir` is -1 or +1.
/// When `allow_empty` is set, the blank choice (rule default) is included.
pub fn cycle(current: &str, dir: i32, allow_empty: bool) -> String {
    let step = if dir < 0 { -1 } else { 1 };
    if allow_empty {
        let pos = CATALOG
            .iter()
            .position(|s| s.id == current)
            .map(|i| i as i32)
            .unwrap_or(-1);
        let n = CATALOG.len() as i32 + 1;
        let next = (pos + 1 + step).rem_euclid(n) - 1;
        if next < 0 {
            return String::new();
        }
        return CATALOG[next as usize].id.to_string();
    }
    let pos = CATALOG
        .iter()
        .position(|s| s.id == current)
        .unwrap_or(0) as i32;
    let next = (pos + step).rem_euclid(CATALOG.len() as i32);
    CATALOG[next as usize].id.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tone_has_both_labels() {
        for tone in CATALOG {
            assert!(!tone.en.is_empty() && !tone.he.is_empty(), "{}", tone.id);
            assert_ne!(tone.en, tone.he, "{}", tone.id);
        }
    }

    #[test]
    fn the_early_warning_voice_is_in_the_catalog_right_after_message() {
        let at = CATALOG.iter().position(|c| c.id == "early_warning").expect("early_warning is listed");
        assert_eq!(CATALOG[at - 1].id, "message");
        assert_eq!((CATALOG[at].en, CATALOG[at].he), ("Early warning (voice)", "התרעה מקדימה (קולי)"));
        assert_eq!(CATALOG.iter().filter(|c| c.id == "early_warning").count(), 1);
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds/early_warning.mp3");
        assert!(file.is_file(), "{}", file.display());
    }

    #[test]
    fn cycle_wraps_and_can_be_blank() {
        let first = cycle("", 1, true);
        assert_eq!(first, "redalert");
        let back = cycle(&first, -1, true);
        assert!(back.is_empty());
        let wrapped = cycle("threat9", 1, false);
        assert_eq!(wrapped, "redalert");
    }
}

/// The spoken clip for an alert's type (spec 27), or None when no clip exists for it; the announcement is then
/// skipped. A drill marked by the feed speaks the Home Front drill clip.
pub fn alert_type_clip(threat: crate::model::ThreatKind, is_drill: bool) -> Option<&'static str> {
    use crate::model::ThreatKind::*;
    if is_drill && !matches!(threat, AllClear) {
        return Some("threat9");
    }
    match threat {
        RedAlert => Some("threat0"),
        Hazmat => Some("threat1"),
        TerrorInfiltration => Some("threat2"),
        Earthquake => Some("threat3"),
        Tsunami => Some("threat4"),
        HostileAircraft => Some("threat5"),
        NonConventional => Some("threat7"),
        EarlyWarning => Some("early_warning"),
        AllClear | Unknown => None,
    }
}

#[cfg(test)]
mod clip_tests {
    use super::*;
    use crate::model::ThreatKind;

    #[test]
    fn every_threat_kind_maps_to_its_spoken_clip() {
        let cases = [
            (ThreatKind::RedAlert, Some("threat0")),
            (ThreatKind::Hazmat, Some("threat1")),
            (ThreatKind::TerrorInfiltration, Some("threat2")),
            (ThreatKind::Earthquake, Some("threat3")),
            (ThreatKind::Tsunami, Some("threat4")),
            (ThreatKind::HostileAircraft, Some("threat5")),
            (ThreatKind::NonConventional, Some("threat7")),
            (ThreatKind::EarlyWarning, Some("early_warning")),
            (ThreatKind::AllClear, None),
            (ThreatKind::Unknown, None),
        ];
        for (kind, want) in cases {
            assert_eq!(alert_type_clip(kind, false), want, "{kind:?}");
        }
        assert_eq!(alert_type_clip(ThreatKind::RedAlert, true), Some("threat9"));
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds");
        for kind in [ThreatKind::RedAlert, ThreatKind::Hazmat, ThreatKind::TerrorInfiltration, ThreatKind::Earthquake, ThreatKind::Tsunami, ThreatKind::HostileAircraft, ThreatKind::NonConventional, ThreatKind::EarlyWarning] {
            let id = alert_type_clip(kind, false).unwrap();
            assert!(dir.join(format!("{id}.mp3")).is_file(), "{id} exists");
        }
        assert!(dir.join("threat9.mp3").is_file());
    }
}
