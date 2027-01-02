//! Operator settings. Corrupt files fall back to defaults so startup continues.

use serde::{Deserialize, Serialize};

use crate::i18n::Lang;
use crate::model::FeedSourceOrder;
use crate::rules::EngineSettings;

/// Settings keys earlier versions wrote and no version reads any more.
pub const RETIRED_KEYS: [&str; 1] = ["offlineTiles"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub lang: Lang,
    #[serde(default)]
    pub muted: bool,
    /// Mute alerts that do not match any rule. Nationwide alerts still come through.
    #[serde(default)]
    pub mute_unmatched: bool,
    /// Home city ID chosen during first-run setup (SPEC §25.5).
    #[serde(default)]
    pub home_city_id: Option<i64>,
    /// True once first-run setup has completed and saved (SPEC §25.1).
    #[serde(default)]
    pub setup_completed: bool,
    #[serde(default = "yes")]
    pub silent_exit: bool,
    #[serde(default = "default_alert_sound")]
    pub alert_sound: String,
    #[serde(default = "default_baseline_sound")]
    pub baseline_sound: String,
    #[serde(default = "default_clear_sound")]
    pub all_clear_sound: String,
    #[serde(default = "one")]
    pub alert_volume: f32,
    #[serde(default = "half")]
    pub baseline_volume: f32,
    #[serde(default = "third")]
    pub all_clear_volume: f32,
    #[serde(default = "one")]
    pub master_volume: f32,
    #[serde(default)]
    pub auto_ack_secs: u32,
    #[serde(default = "yes")]
    pub file_log: bool,
    #[serde(default = "yes")]
    pub log_cities: bool,
    /// 0 follow the OS, 1 light, 2 dark.
    #[serde(default)]
    pub appearance: u8,
    /// Animations: 0 off, 1 follow the OS (default), 2 on.
    #[serde(default = "one_u8")]
    pub motion: u8,
    /// Download updates in the background. Off = check only. Installing always waits for a restart.
    #[serde(default = "yes")]
    pub auto_update: bool,
    /// The monitor the window opens on (its OS name); "" = where it was last.
    #[serde(default)]
    pub open_monitor: String,
    /// The monitor wall mode (the map alone, fullscreen) uses; "" = the one the window is on.
    #[serde(default)]
    pub wall_monitor: String,
    /// While muted: when the mute ends by itself (unix ms); 0 = until it is turned back on by hand.
    #[serde(default)]
    pub mute_until_ms: i64,
    /// The Earlier list in the sidebar is open.
    #[serde(default = "yes")]
    pub earlier_open: bool,
    /// The map legend (what the mark colours mean) is shown.
    #[serde(default)]
    pub legend: bool,
    /// Start when the user signs in to the computer.
    #[serde(default)]
    pub autostart: bool,
    /// Open minimized (the alerts still raise the window).
    #[serde(default)]
    pub start_minimized: bool,
    /// The hour (0..=23, local) of the daily self-test; negative = off.
    #[serde(default = "eight")]
    pub self_test_hour: i8,
    /// The wall map window (a second window with the map alone) was open: it opens again at the next start.
    #[serde(default)]
    pub wall_window: bool,
    /// Primary vs backup alert feed order.
    #[serde(default)]
    pub feed_source_order: FeedSourceOrder,
    /// Set once the old default all-clear tone has been migrated to the event-ended voice.
    /// Later explicit choices of "clear" are kept.
    #[serde(default)]
    pub event_over_sound_migrated: bool,
}

fn eight() -> i8 {
    8
}

fn one_u8() -> u8 {
    1
}
fn yes() -> bool {
    true
}
fn one() -> f32 {
    1.0
}
fn half() -> f32 {
    0.5
}
fn third() -> f32 {
    0.3
}
fn default_alert_sound() -> String {
    "redalert".into()
}
fn default_baseline_sound() -> String {
    "message".into()
}
fn default_clear_sound() -> String {
    "event_ended".into()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            lang: Lang::En,
            muted: false,
            mute_unmatched: false,
            home_city_id: None,
            setup_completed: false,
            silent_exit: true,
            alert_sound: default_alert_sound(),
            baseline_sound: default_baseline_sound(),
            all_clear_sound: default_clear_sound(),
            alert_volume: 1.0,
            baseline_volume: 0.5,
            all_clear_volume: 0.3,
            master_volume: 1.0,
            auto_ack_secs: 0,
            file_log: true,
            log_cities: true,
            appearance: 0,
            motion: 1,
            auto_update: true,
            open_monitor: String::new(),
            wall_monitor: String::new(),
            mute_until_ms: 0,
            earlier_open: true,
            legend: false,
            autostart: false,
            start_minimized: false,
            self_test_hour: 8,
            wall_window: false,
            feed_source_order: FeedSourceOrder::DirectPrimary,
            event_over_sound_migrated: true,
        }
    }
}

impl AppSettings {
    pub fn sanitize(&mut self) {
        self.alert_volume = self.alert_volume.clamp(0.0, 1.0);
        self.baseline_volume = self.baseline_volume.clamp(0.0, 1.0);
        self.all_clear_volume = self.all_clear_volume.clamp(0.0, 1.0);
        self.master_volume = self.master_volume.clamp(0.0, 1.0);
        self.auto_ack_secs = self.auto_ack_secs.min(600);
        self.appearance = self.appearance.min(2);
        self.motion = self.motion.min(2);
        self.self_test_hour = self.self_test_hour.clamp(-1, 23);
        if self.alert_sound.is_empty() {
            self.alert_sound = default_alert_sound();
        }
        if self.baseline_sound.is_empty() {
            self.baseline_sound = default_baseline_sound();
        }
        if self.all_clear_sound.is_empty() {
            self.all_clear_sound = default_clear_sound();
        }
    }

    pub fn engine(&self) -> EngineSettings {
        EngineSettings {
            globally_muted: self.muted,
            mute_unmatched: self.mute_unmatched,
            alert_sound: self.alert_sound.clone(),
            baseline_sound: self.baseline_sound.clone(),
            all_clear_sound: self.all_clear_sound.clone(),
            silent_exit: self.silent_exit,
            alert_volume: self.alert_volume,
            baseline_volume: self.baseline_volume,
            all_clear_volume: self.all_clear_volume,
            master_volume: self.master_volume,
        }
    }

    /// One-time migration of a saved settings file: drops the keys of the retired tile basemap
    /// (`offlineTiles`) so the file no longer carries a setting that does nothing. `None` when there
    /// was nothing to drop (the usual case after the first start), so the caller rewrites only once.
    pub fn migrate(bytes: &[u8]) -> Option<Vec<u8>> {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let obj = v.as_object_mut()?;
        let mut changed = RETIRED_KEYS.iter().filter(|k| obj.remove(**k).is_some()).count() > 0;
        if obj.get("eventOverSoundMigrated").and_then(|v| v.as_bool()) != Some(true) {
            let old_default = match obj.get("allClearSound") {
                None => true,
                Some(serde_json::Value::String(s)) => s == "clear" || s.is_empty(),
                Some(_) => false,
            };
            if old_default {
                obj.insert("allClearSound".into(), serde_json::Value::String("event_ended".into()));
            }
            obj.insert("eventOverSoundMigrated".into(), serde_json::Value::Bool(true));
            changed = true;
        }
        changed.then(|| serde_json::to_vec_pretty(&v).unwrap_or_default())
    }

    pub fn load(bytes: &[u8]) -> Self {
        match serde_json::from_slice::<AppSettings>(bytes) {
            Ok(mut s) => {
                if !s.event_over_sound_migrated {
                    if s.all_clear_sound == "clear" || s.all_clear_sound.is_empty() {
                        s.all_clear_sound = default_clear_sound();
                    }
                    s.event_over_sound_migrated = true;
                }
                s.sanitize();
                s
            }
            Err(_) => Self::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_settings_use_defaults() {
        let s = AppSettings::load(br#"{ "lang": "nope" }"#);
        assert_eq!(s.lang, Lang::En);
        assert!(s.silent_exit);
        let s = AppSettings::load(br#"{"lang":"he","masterVolume":2.5,"autoAckSecs":999}"#);
        assert_eq!(s.lang, Lang::He);
        assert!((s.master_volume - 1.0).abs() < f32::EPSILON);
        assert_eq!(s.auto_ack_secs, 600);
    }

    #[test]
    fn feed_source_order_defaults_to_direct_primary_and_roundtrips() {
        assert_eq!(AppSettings::default().feed_source_order, FeedSourceOrder::DirectPrimary);
        assert_eq!(AppSettings::load(br#"{"lang":"he"}"#).feed_source_order, FeedSourceOrder::DirectPrimary);
        let relay = AppSettings::load(br#"{"feedSourceOrder":"relayPrimary"}"#);
        assert_eq!(relay.feed_source_order, FeedSourceOrder::RelayPrimary);
        let json = serde_json::to_string(&relay).unwrap();
        assert!(json.contains("\"feedSourceOrder\":\"relayPrimary\""), "{json}");
    }

    #[test]
    fn automatic_updates_default_on_and_an_old_file_keeps_that() {
        assert!(AppSettings::default().auto_update);
        assert!(AppSettings::load(br#"{"lang":"he"}"#).auto_update, "a file from before the updater");
        assert!(!AppSettings::load(br#"{"autoUpdate":false}"#).auto_update);
        let text = serde_json::to_string(&AppSettings { auto_update: false, ..AppSettings::default() }).unwrap();
        assert!(text.contains("\"autoUpdate\":false"), "{text}");
    }

    #[test]
    fn the_retired_tile_key_is_dropped_once_and_everything_else_survives() {
        let old = br#"{"lang":"he","muted":true,"offlineTiles":false,"masterVolume":0.4}"#;
        let clean = AppSettings::migrate(old).expect("the old key is dropped");
        let text = String::from_utf8(clean.clone()).unwrap();
        assert!(!text.contains("offlineTiles"), "{text}");
        let s = AppSettings::load(&clean);
        assert_eq!((s.lang, s.muted), (Lang::He, true));
        assert!((s.master_volume - 0.4).abs() < 1e-6);
        // Already clean, or not JSON at all: nothing to rewrite.
        assert!(AppSettings::migrate(&clean).is_none());
        assert!(AppSettings::migrate(b"not json").is_none());
        // The old file still loads (unknown keys were always ignored), so a downgrade-then-upgrade is safe.
        assert_eq!(AppSettings::load(old).lang, Lang::He);
    }

    #[test]
    fn old_default_clear_migrates_to_event_ended_and_explicit_choices_stay() {
        assert_eq!(AppSettings::default().all_clear_sound, "event_ended");
        assert_eq!(AppSettings::load(br#"{"lang":"he"}"#).all_clear_sound, "event_ended");

        let old = br#"{"lang":"he","allClearSound":"clear","silentExit":true}"#;
        let migrated = AppSettings::migrate(old).expect("old default is rewritten");
        let loaded = AppSettings::load(&migrated);
        assert_eq!(loaded.all_clear_sound, "event_ended");
        assert!(loaded.event_over_sound_migrated);
        assert!(AppSettings::migrate(&migrated).is_none());

        let explicit = br#"{"allClearSound":"bell"}"#;
        let kept = AppSettings::migrate(explicit).expect("marker is written");
        assert_eq!(AppSettings::load(&kept).all_clear_sound, "bell");
        assert_eq!(AppSettings::load(explicit).all_clear_sound, "bell");

        let chosen_clear = br#"{"allClearSound":"clear","eventOverSoundMigrated":true}"#;
        assert!(AppSettings::migrate(chosen_clear).is_none());
        assert_eq!(AppSettings::load(chosen_clear).all_clear_sound, "clear");
    }
}
