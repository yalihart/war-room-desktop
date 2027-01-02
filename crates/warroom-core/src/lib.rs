//! Domain core for War Room. No UI types, no sockets, no database handles.
//!
//! The alert path is synchronous and panic-free at the API boundary: callers
//! pass raw frames in and get a [`IngestOutcome`] out. I/O (sound, focus,
//! SQLite, a future news feed) stays outside this crate so a slow subscriber
//! cannot wedge parsing or the rule engine.
//!
//! # Operational model
//!
//! Ported from the hardened Flutter engine, not invented:
//! - Each city in a frame is judged by the first matching rule in list order.
//! - Popup, focus, sound, and priority escalate to the highest-priority city
//!   match. Announcements are the union of every city whose own rule asked
//!   to be read (a louder rule must not swallow them).
//! - No match still plays the baseline tone. Nothing is silently missed.
//! - Non-conventional threats are always critical, with popup and focus.
//! - All-clear never uses the alert siren.
//! - Exact-replay dedup is 120s. Active windows are anchored to receipt time.

#![forbid(unsafe_code)]

pub mod board;
pub mod cities;
pub mod feed;
pub mod i18n;
pub mod loopback;
pub mod model;
pub mod parse;
pub mod pipeline;
pub mod polygons;
pub mod reconnect;
pub mod rules;
pub mod settings;
pub mod setup;
pub mod sound_gate;
pub mod sounds;

pub use board::{ActiveBoard, ActiveCity, CityState, ExpireReport, Nationwide, PlaceMatch};
pub use cities::{City, CityIndex};
pub use feed::{FeedGroup, FeedItem};
pub use i18n::{tr, Lang, KEYS};
pub use loopback::{allowed_relay_ws_url, loopback_ws_url};
pub use model::*;
pub use parse::{parse_frame, AlertDraft, FrameKind, FrameOutcome};
pub use pipeline::{IngestOutcome, Pipeline};
pub use polygons::PolygonSet;
pub use reconnect::Reconnect;
pub use rules::{legacy_playback_order, normalize_playback_order, Part, ensure_nationwide_first, load_rules, migrate_rule_cities, migrate_seed_default_sounds, seed_rules, AlertDecision, NATIONWIDE_RULE_ID, EngineSettings, PriorityRule, RuleEngine, SoundPlay, SoundStep, MAX_PAUSE_S, MAX_REPEAT, MAX_SOUND_STEPS, REPEAT_CAP_S, REPEAT_GAP_S};
pub use settings::AppSettings;
pub use setup::{apply_first_run_setup, build_home_city_rules, clear_setup_pending, detect_os_lang, is_first_run, mark_setup_pending, os_default_lang, SetupChoice, HOME_EARLY_WARNING_RULE_ID, HOME_RED_ALERT_RULE_ID};
pub use sound_gate::{SoundAdmit, SoundGate};
pub use sounds::{cycle as cycle_sound, label as sound_label};
