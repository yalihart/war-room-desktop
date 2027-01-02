//! Alert, threat, and row types shared by the parser, rules, and history.

use serde::{Deserialize, Serialize};

use crate::cities::City;

/// How hard an alert cuts through. This is precedence, not color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertPriority {
    Low = 0,
    Medium = 1,
    High = 2,
    Critical = 3,
}

impl AlertPriority {
    pub fn rank(self) -> u8 {
        self as u8
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "critical" => Self::Critical,
            _ => Self::High,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// What kind of event this is. Color on the map comes from here, not priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertClass {
    Active,
    Preemptive,
    AllClear,
}

impl AlertClass {
    pub fn rank(self) -> u8 {
        match self {
            Self::AllClear => 0,
            Self::Preemptive => 1,
            Self::Active => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Preemptive => "preemptive",
            Self::AllClear => "allClear",
        }
    }
}

/// Canonical categories. Feed ids 0, 2, 5, and 7 are confirmed from Tzofar.
/// Anything else stays [`ThreatKind::Unknown`] so a new id cannot crash ingest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThreatKind {
    RedAlert,
    TerrorInfiltration,
    HostileAircraft,
    NonConventional,
    Earthquake,
    Tsunami,
    Hazmat,
    EarlyWarning,
    AllClear,
    Unknown,
}

impl ThreatKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RedAlert => "redAlert",
            Self::TerrorInfiltration => "terrorInfiltration",
            Self::HostileAircraft => "hostileAircraft",
            Self::NonConventional => "nonConventional",
            Self::Earthquake => "earthquake",
            Self::Tsunami => "tsunami",
            Self::Hazmat => "hazmat",
            Self::EarlyWarning => "earlyWarning",
            Self::AllClear => "allClear",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "redAlert" => Self::RedAlert,
            "terrorInfiltration" => Self::TerrorInfiltration,
            "hostileAircraft" => Self::HostileAircraft,
            "nonConventional" => Self::NonConventional,
            "earthquake" => Self::Earthquake,
            "tsunami" => Self::Tsunami,
            "hazmat" => Self::Hazmat,
            "earlyWarning" => Self::EarlyWarning,
            "allClear" => Self::AllClear,
            _ => Self::Unknown,
        }
    }

    pub fn from_feed_id(id: i64) -> Self {
        match id {
            0 => Self::RedAlert,
            2 => Self::TerrorInfiltration,
            5 => Self::HostileAircraft,
            7 => Self::NonConventional,
            _ => Self::Unknown,
        }
    }

    pub fn feed_id(self) -> Option<i64> {
        match self {
            Self::RedAlert => Some(0),
            Self::TerrorInfiltration => Some(2),
            Self::HostileAircraft => Some(5),
            Self::NonConventional => Some(7),
            _ => None,
        }
    }

    pub fn base_severity(self) -> AlertPriority {
        match self {
            Self::RedAlert | Self::TerrorInfiltration | Self::NonConventional => {
                AlertPriority::Critical
            }
            Self::HostileAircraft | Self::Unknown => AlertPriority::High,
            Self::EarlyWarning => AlertPriority::Medium,
            Self::AllClear => AlertPriority::Low,
            Self::Earthquake | Self::Tsunami | Self::Hazmat => AlertPriority::High,
        }
    }

    /// How long a place stays on the board after this alert when no all-clear comes: rockets
    /// and the other general alerts 11 min, hostile aircraft 15 min, tsunami 30 min, infiltration (and
    /// non-conventional) until the all-clear or `STALE_MS` (1 h). An early warning leaves after `EARLY_TTL_MS`.
    pub fn no_clear_ttl_ms(self) -> i64 {
        match self {
            Self::EarlyWarning => EARLY_TTL_MS,
            Self::HostileAircraft => 15 * 60_000,
            Self::Tsunami => 30 * 60_000,
            Self::TerrorInfiltration | Self::NonConventional => STALE_MS,
            Self::RedAlert | Self::Earthquake | Self::Hazmat | Self::Unknown | Self::AllClear => 11 * 60_000,
        }
    }

    pub fn alert_class(self) -> AlertClass {
        match self {
            Self::EarlyWarning => AlertClass::Preemptive,
            Self::AllClear => AlertClass::AllClear,
            _ => AlertClass::Active,
        }
    }

    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::RedAlert => "threat.redAlert",
            Self::TerrorInfiltration => "threat.terrorInfiltration",
            Self::HostileAircraft => "threat.hostileAircraft",
            Self::NonConventional => "threat.nonConventional",
            Self::Earthquake => "threat.earthquake",
            Self::Tsunami => "threat.tsunami",
            Self::Hazmat => "threat.hazmat",
            Self::EarlyWarning => "threat.earlyWarning",
            Self::AllClear => "threat.allClear",
            Self::Unknown => "threat.unknown",
        }
    }
}

/// Hebrew name the feed uses for a country-wide event.
pub const NATIONWIDE_HE: &str = "רחבי הארץ";

/// Official Tzofar socket. The server rejects the upgrade without Origin.
pub const TZOFAR_WS_URL: &str = "wss://ws.tzevaadom.co.il/socket?platform=ANDROID";
/// Israeli relay fallback (transparent websocket relay for networks blocking international traffic).
pub const RELAY_WS_URL: &str = "wss://alerts.yalihart.com/socket?platform=ANDROID";
pub const TZOFAR_ORIGIN: &str = "https://www.tzevaadom.co.il";
pub const TZOFAR_USER_AGENT: &str = "Mozilla/5.0 (WarRoom)";

/// Which upstream websocket serves the live alert feed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeedSource {
    #[default]
    Direct,
    Relay,
}

/// Operator preference for primary vs backup alert feed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeedSourceOrder {
    #[default]
    DirectPrimary,
    RelayPrimary,
}

impl FeedSourceOrder {
    pub fn primary(self) -> FeedSource {
        match self {
            Self::DirectPrimary => FeedSource::Direct,
            Self::RelayPrimary => FeedSource::Relay,
        }
    }

    pub fn backup(self) -> FeedSource {
        match self {
            Self::DirectPrimary => FeedSource::Relay,
            Self::RelayPrimary => FeedSource::Direct,
        }
    }

    pub fn from_index(idx: i32) -> Self {
        if idx == 1 {
            Self::RelayPrimary
        } else {
            Self::DirectPrimary
        }
    }

    pub fn as_index(self) -> i32 {
        match self {
            Self::DirectPrimary => 0,
            Self::RelayPrimary => 1,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        if v == 1 {
            Self::RelayPrimary
        } else {
            Self::DirectPrimary
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Self::DirectPrimary => 0,
            Self::RelayPrimary => 1,
        }
    }
}

/// Exact-replay window. A genuine re-alert in a new second is a different key.
pub const DEDUP_WINDOW_MS: i64 = 120_000;
/// Hard bound on the in-memory dedup table so the alert path stays O(1) and bounded.
pub const DEDUP_CAP: usize = 2_048;
/// Nationwide overlay length, measured from receipt, never from the feed clock.
pub const NATIONWIDE_TTL_MS: i64 = 120_000;
/// Extra time a city polygon stays after its shelter countdown, then it drops.
pub const AGING_EXTRA_MS: i64 = 120_000;
/// An early warning that is never upgraded or cleared leaves the board after this long.
pub const EARLY_TTL_MS: i64 = 15 * 60_000;
/// The longest a city waits for an all-clear before it is removed (and logged): infiltration and non-conventional.
/// Other threats leave sooner, see `ThreatKind::no_clear_ttl_ms`.
pub const STALE_MS: i64 = 60 * 60_000;
/// How long a city stays on the board, as "event over", after its all-clear.
pub const CLEAR_HOLD_MS: i64 = 20_000;
/// How long the "now active" badge shows after an early warning is upgraded.
pub const UPGRADE_BADGE_MS: i64 = 10_000;
/// Floor so a 0-second countdown does not vanish on the next tick.
pub const MIN_VIVID_MS: i64 = 30_000;
pub const FEED_CAP: usize = 500;
/// The one grouping window: an alert for the same event or place set that
/// arrives more than this long after the group's FIRST alert starts a new group. Later alerts of the
/// group never extend it. Exactly this long still belongs to the group (see `in_group_window`).
/// Used by the Earlier rows (`feed.rs`) and the Active events and the card (`sidebar.rs`).
pub const EVENT_GROUP_WINDOW_MS: i64 = 10 * 60 * 1000;
pub const SOUND_LOCK_MS: i64 = 20_000;
pub const MAX_ANNOUNCE_CITIES: usize = 8;
pub const MAX_ANNOUNCE_QUEUE: usize = 24;
pub const RECONNECT_INITIAL_MS: u64 = 2_000;
pub const RECONNECT_MAX_MS: u64 = 30_000;

/// Sentinel sound id: the gate must not start playback and must not hold the lock.
pub const SOUND_SILENT: &str = "silent";

/// A normalized alert. `priority` and `matched_rule_id` are filled by the engine.
#[derive(Clone, Debug)]
pub struct Alert {
    pub id: String,
    pub notification_id: Option<String>,
    /// Feed timestamp, milliseconds. Dedup uses this, not receipt time.
    pub time_ms: i64,
    /// When this process accepted the frame. TTL is anchored here.
    pub receipt_ms: i64,
    pub threat: ThreatKind,
    pub feed_id: Option<i64>,
    pub city_names_he: Vec<String>,
    pub cities: Vec<City>,
    pub is_drill: bool,
    pub is_nationwide: bool,
    pub system_text: Option<String>,
    pub priority: AlertPriority,
    pub matched_rule_id: Option<String>,
}

impl Alert {
    pub fn dedup_key(&self) -> String {
        let mut names = self.city_names_he.clone();
        names.sort();
        let threat = self
            .feed_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| self.threat.as_str().to_string());
        format!("{}|{threat}|{}", self.time_ms / 1000, names.join(","))
    }

    pub fn to_row(&self) -> AlertRow {
        let areas: std::collections::BTreeSet<i64> = self.cities.iter().map(|c| c.area).collect();
        let area_codes = areas
            .iter()
            .map(|a| a.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let area_by_he: std::collections::HashMap<&str, i64> = self
            .cities
            .iter()
            .map(|c| (c.he.as_str(), c.area))
            .collect();
        let city_rows = if self.is_nationwide {
            Vec::new()
        } else {
            self.city_names_he
                .iter()
                .map(|name| CityInsert {
                    city_he: name.clone(),
                    area: area_by_he.get(name.as_str()).copied(),
                })
                .collect()
        };
        AlertRow {
            id: self.id.clone(),
            dedup_key: self.dedup_key(),
            notification_id: self.notification_id.clone(),
            time_ms: self.time_ms,
            threat_id: self.feed_id,
            threat_kind: self.threat.as_str().to_string(),
            cities_he: self.city_names_he.join("|"),
            area_codes,
            is_drill: self.is_drill,
            is_nationwide: self.is_nationwide,
            priority: self.priority.as_str().to_string(),
            matched_rule_id: self.matched_rule_id.clone(),
            system_text: self.system_text.clone(),
            city_rows,
        }
    }
}

/// Flat history row. The persist crate writes this; core does not open SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertRow {
    pub id: String,
    pub dedup_key: String,
    pub notification_id: Option<String>,
    pub time_ms: i64,
    pub threat_id: Option<i64>,
    pub threat_kind: String,
    pub cities_he: String,
    pub area_codes: String,
    pub is_drill: bool,
    pub is_nationwide: bool,
    pub priority: String,
    pub matched_rule_id: Option<String>,
    pub system_text: Option<String>,
    pub city_rows: Vec<CityInsert>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CityInsert {
    pub city_he: String,
    pub area: Option<i64>,
}

/// One history line for the table. Built by the persist crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryRow {
    pub time_ms: i64,
    pub threat_kind: String,
    pub cities_he: String,
    pub priority: String,
    pub is_drill: bool,
    pub is_nationwide: bool,
    /// Sent by the simulator (a `sim-` notification id): History marks it "Test".
    pub is_test: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryStats {
    pub total: i64,
    pub today: i64,
    pub last_24h: i64,
    pub top_cities: Vec<(String, i64)>,
    pub by_threat: Vec<(String, i64)>,
}

/// Counters for the diagnostics strip. Soft failures never block ingest.
#[derive(Clone, Debug, Default)]
pub struct Diagnostics {
    pub frames_ok: u64,
    pub frames_bad: u64,
    pub frames_ignored: u64,
    pub duplicates: u64,
    pub acted: u64,
    pub db_failures: u64,
    pub unmapped_cities: u64,
    /// All-clears that named no place at all (ignored: nothing was cleared), and ids/names in a clear that
    /// the catalog does not know (they cleared nothing).
    pub ignored_clears: u64,
    pub unresolved_clear_ids: u64,
    pub unknown_threats: u64,
    pub reconnects: u64,
    pub extension_drops: u64,
    pub last_error: String,
    pub last_decision: String,
}

/// Compact notice handed to optional modules after the alert path has committed.
/// A future news crate may subscribe to these. It must not be consulted to
/// decide sound, focus, or persistence.
#[derive(Clone, Debug)]
pub struct AlertSummary {
    pub id: String,
    pub threat: ThreatKind,
    pub priority: AlertPriority,
    pub is_drill: bool,
    pub is_nationwide: bool,
    pub city_ids: Vec<i64>,
    pub receipt_ms: i64,
    pub matched_rule_id: Option<String>,
}
