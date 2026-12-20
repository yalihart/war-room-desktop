//! Defensive Tzofar frame parser.
//!
//! One bad frame returns [`FrameOutcome::Bad`] or [`FrameOutcome::Ignore`].
//! It never panics and never leaves a half-built alert for the caller to guess about.

use crate::model::{ThreatKind, NATIONWIDE_HE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Alert,
    System,
}

/// Unresolved frame. City ids and Hebrew names are filled as the feed sent them.
#[derive(Clone, Debug)]
pub struct AlertDraft {
    pub notification_id: Option<String>,
    pub time_ms: i64,
    pub threat: ThreatKind,
    pub feed_id: Option<i64>,
    pub names_he: Vec<String>,
    /// Structured ids from SYSTEM_MESSAGE `citiesIds`. Empty for ALERT frames.
    pub city_ids: Vec<i64>,
    pub is_drill: bool,
    pub is_nationwide: bool,
    pub system_text: Option<String>,
    pub kind: FrameKind,
    pub unknown_threat: bool,
}

#[derive(Debug)]
pub enum FrameOutcome {
    Alert(AlertDraft),
    Ignore { reason: &'static str },
    Bad { reason: String },
}

const EARLY_WARNING: &[&str] = &[
    "בדקות הקרובות",
    "צפויות להתקבל התרעות",
    "ייתכן ויופעלו התרעות",
    "זיהוי שיגורים",
    "שיגורים לעבר ישראל",
];

const ALL_CLEAR: &[&str] = &[
    "האירוע הסתיים",
    "הסתיים באזורים",
    "סיום אירוע",
    "incident ended",
];

/// Parse one websocket text frame.
///
/// `now_ms` is used only when the feed omits `time`, so tests stay deterministic
/// and a missing clock cannot panic.
pub fn parse_frame(raw: &str, now_ms: i64) -> FrameOutcome {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "pong" {
        return FrameOutcome::Ignore { reason: "keepalive" };
    }
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            return FrameOutcome::Bad {
                reason: format!("invalid json: {e}"),
            };
        }
    };
    let Some(obj) = value.as_object() else {
        return FrameOutcome::Bad {
            reason: "frame is not an object".into(),
        };
    };
    let data = match obj.get("data") {
        Some(d) if d.is_object() => d,
        Some(_) => {
            return FrameOutcome::Bad {
                reason: "data is not an object".into(),
            };
        }
        None => {
            return FrameOutcome::Bad {
                reason: "missing data".into(),
            };
        }
    };
    match obj.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        "ALERT" => parse_alert(data, now_ms),
        "SYSTEM_MESSAGE" => parse_system(data, now_ms),
        "" => FrameOutcome::Ignore {
            reason: "missing type",
        },
        _ => FrameOutcome::Ignore {
            reason: "unhandled type",
        },
    }
}

fn parse_alert(data: &serde_json::Value, now_ms: i64) -> FrameOutcome {
    let Some(list) = data.get("cities").and_then(|c| c.as_array()) else {
        return FrameOutcome::Ignore {
            reason: "alert without cities",
        };
    };
    let names: Vec<String> = list
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .collect();
    if names.is_empty() {
        return FrameOutcome::Ignore {
            reason: "alert cities empty",
        };
    }
    let (feed_id, unknown) = read_threat_id(data.get("threat"));
    let threat = feed_id
        .map(ThreatKind::from_feed_id)
        .unwrap_or(ThreatKind::Unknown);
    FrameOutcome::Alert(AlertDraft {
        notification_id: read_id(data.get("notificationId")),
        time_ms: read_time(data.get("time"), now_ms),
        threat,
        feed_id,
        is_nationwide: names.iter().any(|n| n == NATIONWIDE_HE),
        names_he: names,
        city_ids: Vec::new(),
        is_drill: read_bool(data.get("isDrill")),
        system_text: None,
        kind: FrameKind::Alert,
        unknown_threat: unknown || threat == ThreatKind::Unknown,
    })
}

fn parse_system(data: &serde_json::Value, now_ms: i64) -> FrameOutcome {
    let Some(threat) = classify_system(data) else {
        return FrameOutcome::Ignore {
            reason: "unclassified system message",
        };
    };
    let city_ids = read_id_list(data.get("citiesIds"));
    let explicit: Vec<String> = data
        .get("cities")
        .and_then(|c| c.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    // Unknown structured ids stay as "#id" markers. An empty name list is a
    // nationwide clear downstream, so dropping an unknown id here would wipe
    // the whole board.
    let names = if !explicit.is_empty() {
        explicit
    } else if !city_ids.is_empty() {
        city_ids.iter().map(|id| format!("#{id}")).collect()
    } else if data.get("instructionType").is_some() {
        vec!["#structured-empty".to_string()]
    } else {
        Vec::new()
    };

    let text = data
        .get("titleHe")
        .or_else(|| data.get("titleEn"))
        .or_else(|| data.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    FrameOutcome::Alert(AlertDraft {
        notification_id: read_id(data.get("notificationId")),
        time_ms: read_time(data.get("time"), now_ms),
        threat,
        feed_id: None,
        is_nationwide: names.iter().any(|n| n == NATIONWIDE_HE),
        names_he: names,
        city_ids,
        is_drill: false,
        system_text: if text.is_empty() { None } else { Some(text) },
        kind: FrameKind::System,
        unknown_threat: false,
    })
}

pub fn classify_system(data: &serde_json::Value) -> Option<ThreatKind> {
    if let Some(id) = read_i64(data.get("instructionType")) {
        return match id {
            0 => Some(ThreatKind::EarlyWarning),
            1 => Some(ThreatKind::AllClear),
            // A known numeric instruction we do not understand is ignored,
            // not guessed. Guessing could clear the board.
            _ => None,
        };
    }
    let text = match data.as_object() {
        Some(map) => map
            .iter()
            .filter(|(k, v)| {
                v.is_string()
                    && (k.starts_with("title") || k.starts_with("body") || k.starts_with("text"))
            })
            .filter_map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .to_lowercase(),
        None => return None,
    };
    if ALL_CLEAR.iter().any(|k| text.contains(k)) {
        return Some(ThreatKind::AllClear);
    }
    if EARLY_WARNING.iter().any(|k| text.contains(k)) {
        return Some(ThreatKind::EarlyWarning);
    }
    None
}

fn read_threat_id(v: Option<&serde_json::Value>) -> (Option<i64>, bool) {
    match read_i64(v) {
        Some(id) => {
            let unknown = !matches!(id, 0 | 2 | 5 | 7);
            (Some(id), unknown)
        }
        None => (None, true),
    }
}

fn read_i64(v: Option<&serde_json::Value>) -> Option<i64> {
    let v = v?;
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(n) = v.as_u64() {
        return i64::try_from(n).ok();
    }
    if let Some(n) = v.as_f64() {
        if n.is_finite() {
            return Some(n as i64);
        }
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(|n| n as i64)
        });
    }
    None
}

fn read_bool(v: Option<&serde_json::Value>) -> bool {
    match v {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64() == Some(1),
        Some(serde_json::Value::String(s)) => {
            let s = s.trim();
            s.eq_ignore_ascii_case("true") || s == "1"
        }
        _ => false,
    }
}

fn read_id(v: Option<&serde_json::Value>) -> Option<String> {
    match v {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn read_id_list(v: Option<&serde_json::Value>) -> Vec<i64> {
    let Some(list) = v.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    list.iter().filter_map(|item| read_i64(Some(item))).collect()
}

/// Feed sends epoch seconds. Values that already look like milliseconds pass through.
fn read_time(v: Option<&serde_json::Value>, now_ms: i64) -> i64 {
    let Some(n) = read_i64(v) else {
        return now_ms;
    };
    if n.abs() > 1_000_000_000_000 {
        n
    } else {
        n.saturating_mul(1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;

    #[test]
    fn alert_happy_path_and_string_threat() {
        let raw = r#"{"type":"ALERT","data":{"notificationId":"n1","time":1719300000,"threat":"0","isDrill":false,"cities":["תל אביב - מרכז העיר","רחבי הארץ"]}}"#;
        match parse_frame(raw, NOW) {
            FrameOutcome::Alert(a) => {
                assert_eq!(a.threat, ThreatKind::RedAlert);
                assert!(a.is_nationwide);
                assert_eq!(a.time_ms, 1_719_300_000_000);
                assert_eq!(a.notification_id.as_deref(), Some("n1"));
                assert!(!a.is_drill);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bad_json_and_bad_shape_do_not_panic() {
        assert!(matches!(
            parse_frame("{{", NOW),
            FrameOutcome::Bad { .. }
        ));
        assert!(matches!(
            parse_frame(r#"{"type":"ALERT","data":[]}"#, NOW),
            FrameOutcome::Bad { .. }
        ));
        assert!(matches!(
            parse_frame(r#"{"type":"ALERT","data":{"cities":[]}}"#, NOW),
            FrameOutcome::Ignore { .. }
        ));
        assert!(matches!(parse_frame("pong", NOW), FrameOutcome::Ignore { .. }));
    }

    #[test]
    fn drill_flag_and_unknown_threat_survive() {
        let raw = r#"{"type":"ALERT","data":{"threat":9,"isDrill":"true","time":10,"cities":["א"]}}"#;
        match parse_frame(raw, NOW) {
            FrameOutcome::Alert(a) => {
                assert!(a.is_drill);
                assert_eq!(a.threat, ThreatKind::Unknown);
                assert!(a.unknown_threat);
                assert_eq!(a.feed_id, Some(9));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn system_instruction_and_keywords() {
        let early = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":0,"titleHe":"x"}}"#;
        match parse_frame(early, NOW) {
            FrameOutcome::Alert(a) => {
                assert_eq!(a.threat, ThreatKind::EarlyWarning);
                assert_eq!(a.names_he, vec!["#structured-empty".to_string()]);
            }
            other => panic!("unexpected {other:?}"),
        }
        let clear = r#"{"type":"SYSTEM_MESSAGE","data":{"titleHe":"האירוע הסתיים","cities":["חיפה"]}}"#;
        match parse_frame(clear, NOW) {
            FrameOutcome::Alert(a) => {
                assert_eq!(a.threat, ThreatKind::AllClear);
                assert_eq!(a.names_he, vec!["חיפה".to_string()]);
            }
            other => panic!("unexpected {other:?}"),
        }
        let english = r#"{"type":"SYSTEM_MESSAGE","data":{"titleEn":"Incident Ended"}}"#;
        match parse_frame(english, NOW) {
            FrameOutcome::Alert(a) => assert_eq!(a.threat, ThreatKind::AllClear),
            other => panic!("unexpected {other:?}"),
        }
        let unknown_instr = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":9,"titleHe":"האירוע הסתיים"}}"#;
        assert!(matches!(
            parse_frame(unknown_instr, NOW),
            FrameOutcome::Ignore { .. }
        ));
    }

    #[test]
    fn unknown_city_ids_are_preserved() {
        let raw = r#"{"type":"SYSTEM_MESSAGE","data":{"instructionType":1,"citiesIds":[42,7]}}"#;
        match parse_frame(raw, NOW) {
            FrameOutcome::Alert(a) => {
                assert_eq!(a.city_ids, vec![42, 7]);
                assert_eq!(a.names_he, vec!["#42".to_string(), "#7".to_string()]);
                assert!(!a.is_nationwide);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
