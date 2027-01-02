//! Per-city active state and the nationwide overlay.
//!
//! Windows are anchored to receipt time so a skewed feed clock cannot expire
//! an alert on arrival or cut a nationwide overlay short. A nationwide class
//! is never downgraded while it is still up. An all-clear with no cities, or
//! a nationwide all-clear, clears the whole board. A named all-clear removes
//! only those cities.

use std::collections::BTreeMap;

use crate::model::{
    Alert, AlertClass, AlertPriority, ThreatKind, CLEAR_HOLD_MS, MIN_VIVID_MS, NATIONWIDE_TTL_MS, UPGRADE_BADGE_MS,
};

/// Where a city is in its life. The number is the sidebar sort order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CityState {
    /// Inside the shelter window.
    Active = 0,
    Early = 1,
    /// Past the window, no all-clear yet.
    StayNearby = 2,
    /// All-clear received; on the board for the hold time.
    EventOver = 3,
}

#[derive(Clone, Debug)]
pub struct ActiveCity {
    pub city_id: i64,
    pub he: String,
    pub en: String,
    pub area: i64,
    pub lat: f64,
    pub lng: f64,
    pub countdown_s: i64,
    pub threat: ThreatKind,
    pub priority: AlertPriority,
    pub class: AlertClass,
    pub alert_id: String,
    pub receipt_ms: i64,
    /// When the city leaves the board if nothing else happens (early TTL, stale timeout,
    /// or the all-clear hold once cleared).
    pub remove_ms: i64,
    pub is_drill: bool,
    /// When the shelter window began: the feed's own time when it is a little behind receipt
    /// (so a late feed never overstates the time left), else receipt.
    pub anchor_ms: i64,
    /// End of the shelter window; "stay nearby" starts here.
    pub vivid_end_ms: i64,
    /// Set when an early warning became active (the "now active" badge).
    pub upgraded_at_ms: Option<i64>,
    /// Set by an all-clear. The city is removed `CLEAR_HOLD_MS` later.
    pub cleared_at_ms: Option<i64>,
    /// A rule that names places (cities or areas) matched this place when the alert arrived: the operator
    /// asked to watch it. Catch-all rules do not set it. Used to sort the place first and open its area.
    pub matched: bool,
    /// The match came from an area-mode rule (the area is marked; no single place is emphasised).
    pub matched_by_area: bool,
    /// Name of the rule that matched ("" when none): the rule chip's text.
    pub matched_rule: String,
}

/// A place a place-naming rule matched when its alert arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceMatch {
    pub id: i64,
    pub by_area: bool,
    pub rule: String,
}

impl ActiveCity {
    pub fn state(&self, now_ms: i64) -> CityState {
        if self.cleared_at_ms.is_some() {
            CityState::EventOver
        } else if self.class == AlertClass::Preemptive {
            CityState::Early
        } else if now_ms < self.vivid_end_ms {
            CityState::Active
        } else {
            CityState::StayNearby
        }
    }

    /// Past the shelter window and not cleared: "stay nearby".
    pub fn aged(&self, now_ms: i64) -> bool {
        self.state(now_ms) == CityState::StayNearby
    }

    /// Everything but an all-clear is still a live instruction.
    pub fn is_live(&self, now_ms: i64) -> bool {
        self.state(now_ms) != CityState::EventOver
    }

    /// True for the badge hold after an upgrade.
    pub fn just_upgraded(&self, now_ms: i64) -> bool {
        self.upgraded_at_ms.is_some_and(|t| now_ms >= t && now_ms - t < UPGRADE_BADGE_MS)
    }

    /// Whole milliseconds of shelter time left while active.
    pub fn left_ms(&self, now_ms: i64) -> i64 {
        (self.vivid_end_ms - now_ms).max(0)
    }
}

/// `min(receipt, time)` when the feed time trails receipt by 0..30 s, else receipt.
pub fn window_anchor(receipt_ms: i64, time_ms: i64) -> i64 {
    let lag = receipt_ms - time_ms;
    if (0..=MIN_VIVID_MS).contains(&lag) {
        time_ms
    } else {
        receipt_ms
    }
}

#[derive(Clone, Debug)]
pub struct Nationwide {
    pub until_ms: i64,
    pub class: AlertClass,
    pub threat: ThreatKind,
    pub priority: AlertPriority,
    pub is_drill: bool,
}

/// What `expire` removed or changed.
#[derive(Clone, Debug, Default)]
pub struct ExpireReport {
    /// Anything the UI must redraw: a removal, or a city that changed state with the clock.
    pub changed: bool,
    /// Hebrew names of cities removed by the 60-minute safety timeout (logged, shown in Earlier).
    pub stale: Vec<String>,
}

/// What an all-clear did to the board.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClearReport {
    /// Places newly marked "event over".
    pub marked: usize,
    /// A general clear (nationwide): every place.
    pub general: bool,
    /// Named nothing at all: ignored, nothing changed.
    pub empty: bool,
    /// Names or ids in the clear that did not resolve to a catalog place (they cleared nothing).
    pub unresolved: usize,
}

/// A board slot: place id, threat code (0 = early warning), drill flag. Events are grouped by (threat,
/// drill) in the sidebar, so the board must keep what the sidebar groups: keying by place alone let a
/// second threat at the same place overwrite the first, and the first event vanished from the board.
type Slot = (i64, u8, bool);

fn slot_of(city_id: i64, threat: ThreatKind, drill: bool) -> Slot {
    let code = if threat.alert_class() == AlertClass::Preemptive {
        0
    } else {
        match threat {
            ThreatKind::RedAlert => 1,
            ThreatKind::TerrorInfiltration => 2,
            ThreatKind::HostileAircraft => 3,
            ThreatKind::NonConventional => 4,
            ThreatKind::Earthquake => 5,
            ThreatKind::Tsunami => 6,
            ThreatKind::Hazmat => 7,
            ThreatKind::Unknown => 8,
            ThreatKind::EarlyWarning | ThreatKind::AllClear => 9,
        }
    };
    (city_id, code, drill)
}

#[derive(Clone, Debug, Default)]
pub struct ActiveBoard {
    /// One entry per (place, threat, drill): two different threats at one place are two live events.
    by_city: BTreeMap<Slot, ActiveCity>,
    nationwide: Option<Nationwide>,
    last_tick_ms: i64,
}

impl ActiveBoard {
    pub fn cities(&self) -> impl Iterator<Item = &ActiveCity> {
        self.by_city.values()
    }

    /// The first entry at a place (by threat code), if any. A place can hold several: see `at`.
    pub fn get(&self, id: i64) -> Option<&ActiveCity> {
        self.at(id).next()
    }

    /// Every entry at a place: one per live threat.
    pub fn at(&self, id: i64) -> impl Iterator<Item = &ActiveCity> {
        self.by_city.range((id, 0, false)..=(id, u8::MAX, true)).map(|(_, c)| c)
    }

    pub fn len(&self) -> usize {
        self.by_city.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_city.is_empty() && self.nationwide.is_none()
    }

    pub fn nationwide(&self) -> Option<&Nationwide> {
        self.nationwide.as_ref()
    }

    /// Apply one alert. For an all-clear, says what it did (`Some`), so the caller can count and log
    /// clears that changed nothing.
    pub fn apply_alert(&mut self, alert: &Alert) -> Option<ClearReport> {
        self.apply_alert_matched(alert, &[])
    }

    /// `apply_alert`, with the ids of the alert's places that a place-naming rule matched.
    pub fn apply_alert_matched(&mut self, alert: &Alert, matched: &[PlaceMatch]) -> Option<ClearReport> {
        if alert.threat == ThreatKind::AllClear {
            return Some(self.apply_clear(alert));
        }
        let class = alert.threat.alert_class();
        for city in &alert.cities {
            let anchor_ms = window_anchor(alert.receipt_ms, alert.time_ms);
            let vivid_ms = city.countdown.max(0).saturating_mul(1000).max(MIN_VIVID_MS);
            // with no all-clear, the place leaves after its threat's time (11 min for rockets, 15 for aircraft,...)
            let remove_ms = alert.receipt_ms.saturating_add(alert.threat.no_clear_ttl_ms());
            let mut incoming = ActiveCity {
                city_id: city.id,
                he: city.he.clone(),
                en: city.en.clone(),
                area: city.area,
                lat: city.lat,
                lng: city.lng,
                countdown_s: city.countdown,
                threat: alert.threat,
                priority: alert.priority,
                class: alert.threat.alert_class(),
                alert_id: alert.id.clone(),
                receipt_ms: alert.receipt_ms,
                remove_ms,
                is_drill: alert.is_drill,
                anchor_ms,
                vivid_end_ms: anchor_ms.saturating_add(vivid_ms),
                upgraded_at_ms: None,
                cleared_at_ms: None,
                matched: matched.iter().any(|m| m.id == city.id),
                matched_by_area: matched.iter().any(|m| m.id == city.id && m.by_area),
                matched_rule: matched.iter().find(|m| m.id == city.id).map(|m| m.rule.clone()).unwrap_or_default(),
            };
            let slot = slot_of(city.id, alert.threat, alert.is_drill);
            // A new early warning is kept beside a live active threat at the same place.
            // It has its own slot, so it does not replace the active entry.
            // An active alert at a place under early warning upgrades it: the early entry leaves, the
            // active one takes its place and carries the upgrade badge.
            let early_slot = slot_of(city.id, ThreatKind::EarlyWarning, alert.is_drill);
            if class != AlertClass::Preemptive {
                if let Some(early) = self.by_city.get(&early_slot) {
                    if early.cleared_at_ms.is_none() {
                        incoming.upgraded_at_ms = Some(alert.receipt_ms);
                        self.by_city.remove(&early_slot);
                    }
                }
            }
            let replace = match self.by_city.get(&slot) {
                None => true,
                // A city that already got its all-clear starts a new event.
                Some(existing) if existing.cleared_at_ms.is_some() => true,
                Some(existing) => {
                    let (have, got) = (existing.class.rank(), incoming.class.rank());
                    if got < have {
                        // An early warning never overwrites a red city, whatever its priority.
                        false
                    } else if got > have {
                        // Active on an early warning: an upgrade.
                        incoming.upgraded_at_ms = Some(alert.receipt_ms);
                        true
                    } else if existing.aged(alert.receipt_ms) {
                        // A new active alert on "stay nearby" re-arms the window.
                        incoming.upgraded_at_ms = existing.upgraded_at_ms;
                        true
                    } else {
                        let wins = alert.priority > existing.priority
                            || (alert.priority == existing.priority
                                && alert.receipt_ms >= existing.receipt_ms);
                        if wins {
                            incoming.upgraded_at_ms = existing.upgraded_at_ms;
                        }
                        wins
                    }
                }
            };
            if replace {
                self.by_city.insert(slot, incoming);
            }
        }
        if alert.is_nationwide {
            self.merge_nationwide(alert);
        }
        None
    }

    fn merge_nationwide(&mut self, alert: &Alert) {
        let incoming_until = alert.receipt_ms.saturating_add(NATIONWIDE_TTL_MS);
        let incoming_class = alert.threat.alert_class();
        match &self.nationwide {
            Some(cur) if alert.receipt_ms < cur.until_ms => {
                let until_ms = incoming_until.max(cur.until_ms);
                let class = if incoming_class.rank() >= cur.class.rank() {
                    incoming_class
                } else {
                    cur.class
                };
                let threat = if incoming_class.rank() >= cur.class.rank() {
                    alert.threat
                } else {
                    cur.threat
                };
                let priority = alert.priority.max(cur.priority);
                self.nationwide = Some(Nationwide {
                    until_ms,
                    class,
                    threat,
                    priority,
                    is_drill: alert.is_drill && cur.is_drill,
                });
            }
            _ => {
                self.nationwide = Some(Nationwide {
                    until_ms: incoming_until,
                    class: incoming_class,
                    threat: alert.threat,
                    priority: alert.priority,
                    is_drill: alert.is_drill,
                });
            }
        }
    }

    /// An all-clear marks the places it names as "event over"; they leave the board `CLEAR_HOLD_MS` later.
    ///
    /// Only an explicit general clear (nationwide, or the nationwide token among the names) clears every
    /// place. A clear that names places clears exactly those: ids are resolved through the catalog before
    /// this point (current, moved and legacy ids), and an id the catalog does not know stays a `#id`
    /// marker, so it clears nothing and is counted in the report. A clear that names nothing at all (no
    /// ids, no names) is an ambiguous message, not a general clear: it changes nothing and is reported as
    /// `empty` so it can be logged.
    fn apply_clear(&mut self, alert: &Alert) -> ClearReport {
        let at = alert.receipt_ms;
        let mut report = ClearReport::default();
        let mark = |city: &mut ActiveCity, report: &mut ClearReport| {
            if city.cleared_at_ms.is_none() {
                city.cleared_at_ms = Some(at);
                city.remove_ms = at.saturating_add(CLEAR_HOLD_MS);
                report.marked += 1;
            }
        };
        let general = alert.is_nationwide || alert.city_names_he.iter().any(|n| n == crate::model::NATIONWIDE_HE);
        if general {
            report.general = true;
            self.by_city.values_mut().for_each(|c| mark(c, &mut report));
            self.nationwide = None;
            return report;
        }
        if alert.city_names_he.is_empty() && alert.cities.is_empty() {
            report.empty = true;
            return report;
        }
        // The place is the unit an all-clear names (it carries no threat): every threat at it ends.
        for city in &alert.cities {
            let mut known = false;
            for (_, entry) in self.by_city.range_mut((city.id, 0, false)..=(city.id, u8::MAX, true)) {
                known = true;
                mark(entry, &mut report);
            }
            // Map and sidebar show the event over for every place an all-clear names, even when the board
            // holds nothing for it: the alert expired, was missed while closed, or only an early warning came.
            // Display only: sounds and pop-ups are decided elsewhere and stay rule-based.
            if !known {
                let mut entry = ActiveCity {
                    city_id: city.id,
                    he: city.he.clone(),
                    en: city.en.clone(),
                    area: city.area,
                    lat: city.lat,
                    lng: city.lng,
                    countdown_s: city.countdown,
                    threat: ThreatKind::AllClear,
                    priority: AlertPriority::Low,
                    class: AlertClass::Active,
                    alert_id: alert.id.clone(),
                    receipt_ms: at,
                    remove_ms: at.saturating_add(CLEAR_HOLD_MS),
                    is_drill: alert.is_drill,
                    anchor_ms: at,
                    vivid_end_ms: at,
                    upgraded_at_ms: None,
                    cleared_at_ms: None,
                    matched: false,
                    matched_by_area: false,
                    matched_rule: String::new(),
                };
                mark(&mut entry, &mut report);
                self.by_city.insert(slot_of(city.id, ThreatKind::AllClear, alert.is_drill), entry);
            }
        }
        report.unresolved = alert.city_names_he.len().saturating_sub(alert.cities.len());
        report
    }

    /// Drop what has run out and report whether the board needs a redraw.
    pub fn expire_detail(&mut self, now_ms: i64) -> ExpireReport {
        let mut report = ExpireReport::default();
        let prev = self.last_tick_ms;
        self.last_tick_ms = now_ms;
        let before = self.by_city.len() + usize::from(self.nationwide.is_some());
        self.by_city.retain(|_, city| {
            if now_ms < city.remove_ms {
                return true;
            }
            if city.cleared_at_ms.is_none() && city.class == AlertClass::Active {
                report.stale.push(city.he.clone());
            }
            false
        });
        if let Some(nat) = &self.nationwide {
            if now_ms >= nat.until_ms {
                self.nationwide = None;
            }
        }
        let after = self.by_city.len() + usize::from(self.nationwide.is_some());
        // States that turned over with the clock since the last call.
        let crossed = |t: i64| t > prev && t <= now_ms;
        let turned = prev != 0
            && self.by_city.values().any(|c| {
                c.cleared_at_ms.is_none()
                    && (crossed(c.vivid_end_ms) || c.upgraded_at_ms.is_some_and(|u| crossed(u + UPGRADE_BADGE_MS)))
            });
        report.changed = before != after || turned;
        report
    }

    pub fn expire(&mut self, now_ms: i64) -> bool {
        self.expire_detail(now_ms).changed
    }

    pub fn clear_all(&mut self) {
        self.by_city.clear();
        self.nationwide = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cities::City;
    use crate::model::{EARLY_TTL_MS, STALE_MS};

    /// With no all-clear, each threat leaves the board after its own time: rockets 11 min, aircraft 15, tsunami 30,
    /// infiltration and non-conventional 1 h. Not a millisecond early, and the removal is reported as stale.
    #[test]
    fn with_no_all_clear_each_threat_leaves_after_its_own_time() {
        for (threat, minutes) in [
            (ThreatKind::RedAlert, 11),
            (ThreatKind::Earthquake, 11),
            (ThreatKind::Hazmat, 11),
            (ThreatKind::HostileAircraft, 15),
            (ThreatKind::Tsunami, 30),
            (ThreatKind::TerrorInfiltration, 60),
            (ThreatKind::NonConventional, 60),
        ] {
            let mut board = ActiveBoard::default();
            board.apply_alert(&alert(threat, vec![city(1, 30)], 1_000, false));
            let ttl = minutes * 60_000;
            board.expire(1_000 + ttl - 1);
            assert!(board.get(1).is_some(), "{threat:?} is still on the board just before {minutes} min");
            let report = board.expire_detail(1_000 + ttl);
            assert!(board.get(1).is_none(), "{threat:?} leaves at {minutes} min");
            assert_eq!(report.stale.len(), 1, "{threat:?}: logged as stale");
        }
    }

    fn city(id: i64, countdown: i64) -> City {
        City {
            id,
            he: format!("ע{id}"),
            en: format!("C{id}"),
            ar: String::new(),
            ru: String::new(),
            es: String::new(),
            area: 1,
            countdown,
            lat: 31.0,
            lng: 35.0,
        }
    }

    fn alert(threat: ThreatKind, cities: Vec<City>, receipt: i64, nationwide: bool) -> Alert {
        Alert {
            id: format!("id-{receipt}"),
            notification_id: None,
            time_ms: receipt,
            receipt_ms: receipt,
            threat,
            feed_id: threat.feed_id(),
            city_names_he: if nationwide && cities.is_empty() {
                vec![crate::model::NATIONWIDE_HE.into()]
            } else {
                cities.iter().map(|c| c.he.clone()).collect()
            },
            cities,
            is_drill: false,
            is_nationwide: nationwide,
            system_text: None,
            priority: threat.base_severity(),
            matched_rule_id: None,
        }
    }

    #[test]
    fn an_active_city_goes_stay_nearby_after_its_window_and_is_removed_when_no_clear_comes() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 45)], 1_000, false));
        let c = board.get(1).unwrap();
        assert_eq!(c.state(1_000), CityState::Active);
        assert_eq!(c.state(1_000 + 44_999), CityState::Active);
        assert_eq!(c.state(1_000 + 45_000), CityState::StayNearby);
        assert!(c.is_live(1_000 + 45_000));
        // The window ending is a change the UI has to draw, but not a removal.
        assert!(!board.expire(1_000 + 10_000));
        assert!(board.expire(1_000 + 45_000));
        assert!(board.get(1).is_some());
        let report = board.expire_detail(1_000 + STALE_MS);
        assert!(report.changed);
        assert_eq!(report.stale, vec!["ע1".to_string()]);
        assert!(board.get(1).is_none());
    }

    #[test]
    fn the_shelter_window_is_at_least_thirty_seconds_and_never_overstated_for_a_late_feed() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 0)], 1_000, false));
        assert_eq!(board.get(1).unwrap().vivid_end_ms, 1_000 + 30_000);
        // The feed stamped the alert 10 s before we got it: the window runs from the feed time.
        let mut late = alert(ThreatKind::RedAlert, vec![city(2, 60)], 100_000, false);
        late.time_ms = 90_000;
        board.apply_alert(&late);
        assert_eq!(board.get(2).unwrap().vivid_end_ms, 90_000 + 60_000);
        // A feed time far in the past (or the future) is not trusted: receipt is the anchor.
        let mut stale_feed = alert(ThreatKind::RedAlert, vec![city(3, 60)], 100_000, false);
        stale_feed.time_ms = 10_000;
        board.apply_alert(&stale_feed);
        assert_eq!(board.get(3).unwrap().vivid_end_ms, 100_000 + 60_000);
    }

    #[test]
    fn an_early_warning_never_overwrites_a_red_city_whatever_its_priority() {
        let mut board = ActiveBoard::default();
        let mut red = alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false);
        red.priority = AlertPriority::Low;
        board.apply_alert(&red);
        let mut early = alert(ThreatKind::EarlyWarning, vec![city(1, 60)], 2_000, false);
        early.priority = AlertPriority::Critical;
        board.apply_alert(&early);
        let threats: Vec<_> = board.at(1).map(|c| c.threat).collect();
        assert!(threats.contains(&ThreatKind::RedAlert));
        assert!(threats.contains(&ThreatKind::EarlyWarning), "a new early warning stays beside the live red alert");
        let red = board.at(1).find(|c| c.threat == ThreatKind::RedAlert).unwrap();
        assert_eq!(red.state(3_000), CityState::Active);
        assert_eq!(red.upgraded_at_ms, None);
    }

    #[test]
    fn lower_priority_does_not_replace_inside_one_class() {
        let mut board = ActiveBoard::default();
        let mut high = alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false);
        high.priority = AlertPriority::Critical;
        board.apply_alert(&high);
        let mut low = alert(ThreatKind::HostileAircraft, vec![city(1, 60)], 2_000, false);
        low.priority = AlertPriority::Medium;
        board.apply_alert(&low);
        assert_eq!(board.get(1).unwrap().priority, AlertPriority::Critical);
        assert_eq!(board.get(1).unwrap().threat, ThreatKind::RedAlert);
        // Same priority, newer: refreshes the window.
        let mut again = alert(ThreatKind::RedAlert, vec![city(1, 60)], 5_000, false);
        again.priority = AlertPriority::Critical;
        board.apply_alert(&again);
        assert_eq!(board.get(1).unwrap().receipt_ms, 5_000);
    }

    #[test]
    fn active_on_an_early_warning_is_an_upgrade_with_a_ten_second_badge() {
        let mut board = ActiveBoard::default();
        let mut early = alert(ThreatKind::EarlyWarning, vec![city(1, 60)], 1_000, false);
        early.priority = AlertPriority::Critical;
        board.apply_alert(&early);
        assert_eq!(board.get(1).unwrap().state(2_000), CityState::Early);
        let mut red = alert(ThreatKind::RedAlert, vec![city(1, 60)], 7_000, false);
        red.priority = AlertPriority::Low; // priority does not matter across classes
        board.apply_alert(&red);
        let c = board.get(1).unwrap();
        assert_eq!(c.state(7_001), CityState::Active);
        assert_eq!(c.upgraded_at_ms, Some(7_000));
        assert!(c.just_upgraded(16_999));
        assert!(!c.just_upgraded(17_000));
        // The badge ending is a redraw.
        board.expire(8_000);
        assert!(board.expire(17_500));
    }

    #[test]
    fn a_new_active_alert_on_stay_nearby_re_arms_even_at_lower_priority() {
        let mut board = ActiveBoard::default();
        let mut first = alert(ThreatKind::RedAlert, vec![city(1, 30)], 1_000, false);
        first.priority = AlertPriority::Critical;
        board.apply_alert(&first);
        assert_eq!(board.get(1).unwrap().state(40_000), CityState::StayNearby);
        let mut second = alert(ThreatKind::RedAlert, vec![city(1, 30)], 40_000, false);
        second.priority = AlertPriority::Low;
        board.apply_alert(&second);
        let c = board.get(1).unwrap();
        assert_eq!(c.threat, ThreatKind::RedAlert);
        assert_eq!(c.state(41_000), CityState::Active);
        assert_eq!(board.at(1).count(), 1);
        // a different threat at the place is a second event; it does not touch the first
        board.apply_alert(&alert(ThreatKind::HostileAircraft, vec![city(1, 30)], 42_000, false));
        assert_eq!(board.at(1).count(), 2);
    }

    #[test]
    fn early_warnings_time_out_after_fifteen_minutes() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::EarlyWarning, vec![city(1, 60)], 1_000, false));
        assert!(!board.expire(1_000 + EARLY_TTL_MS - 1));
        let report = board.expire_detail(1_000 + EARLY_TTL_MS);
        assert!(report.changed);
        assert!(report.stale.is_empty(), "only red cities are logged as stale");
        assert!(board.get(1).is_none());
    }

    #[test]
    fn a_named_clear_marks_only_that_city_and_removes_it_after_the_hold() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60), city(2, 60)], 1_000, false));
        let mut clear = alert(ThreatKind::AllClear, vec![city(1, 0)], 2_000, false);
        clear.priority = AlertPriority::Low;
        board.apply_alert(&clear);
        let one = board.get(1).unwrap();
        assert_eq!(one.cleared_at_ms, Some(2_000));
        assert_eq!(one.state(2_500), CityState::EventOver);
        assert!(!one.is_live(2_500));
        assert_eq!(board.get(2).unwrap().cleared_at_ms, None);
        assert!(!board.expire(2_000 + CLEAR_HOLD_MS - 1));
        assert!(board.expire(2_000 + CLEAR_HOLD_MS));
        assert!(board.get(1).is_none());
        assert!(board.get(2).is_some());
        // A new alert for a cleared city is a new event.
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false));
        board.apply_alert(&alert(ThreatKind::AllClear, vec![city(1, 0)], 2_000, false));
        board.apply_alert(&alert(ThreatKind::EarlyWarning, vec![city(1, 60)], 3_000, false));
        assert_eq!(board.get(1).unwrap().state(3_100), CityState::Early);
        assert_eq!(board.get(1).unwrap().cleared_at_ms, None);
    }

    #[test]
    fn empty_clear_changes_nothing_and_only_an_explicit_general_clear_wipes() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false));
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![], 1_000, true));
        let clear = alert(ThreatKind::AllClear, vec![], 2_000, false);
        assert!(clear.city_names_he.is_empty());
        let report = board.apply_alert(&clear).unwrap();
        assert!(report.empty && report.marked == 0 && !report.general);
        assert_eq!(board.get(1).unwrap().cleared_at_ms, None);
        assert!(board.nationwide().is_some());
        // The explicit general clear (nationwide) marks every city event over and drops the overlay.
        let report = board.apply_alert(&alert(ThreatKind::AllClear, vec![], 3_000, true)).unwrap();
        assert!(report.general && report.marked == 1);
        assert_eq!(board.get(1).unwrap().cleared_at_ms, Some(3_000));
        assert!(board.nationwide().is_none());
        assert!(board.expire(3_000 + CLEAR_HOLD_MS));
        assert!(board.is_empty());
    }

    #[test]
    fn two_threats_at_one_place_are_two_entries_and_one_threat_twice_is_one() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false));
        board.apply_alert(&alert(ThreatKind::HostileAircraft, vec![city(1, 60), city(2, 60)], 2_000, false));
        assert_eq!(board.len(), 3, "rockets and aircraft at place 1, aircraft at place 2");
        let at1: Vec<_> = board.at(1).map(|c| c.threat).collect();
        assert_eq!(at1, vec![ThreatKind::RedAlert, ThreatKind::HostileAircraft]);
        // the same threat again at the same place is the same entry
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 3_000, false));
        assert_eq!(board.at(1).count(), 2);
        // a drill of the same threat is its own entry (it is its own event)
        let mut drill = alert(ThreatKind::RedAlert, vec![city(1, 60)], 4_000, false);
        drill.is_drill = true;
        board.apply_alert(&drill);
        assert_eq!(board.at(1).count(), 3);
    }

    #[test]
    fn a_clear_ends_the_named_place_only_and_a_live_threat_at_another_place_stays() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false));
        board.apply_alert(&alert(ThreatKind::HostileAircraft, vec![city(1, 60), city(2, 60)], 2_000, false));
        // an all-clear names places and carries no threat, so it ends every threat at the place it names
        board.apply_alert(&alert(ThreatKind::AllClear, vec![city(2, 0)], 3_000, false));
        assert!(board.at(1).all(|c| c.cleared_at_ms.is_none()), "place 1 was not named");
        assert!(board.at(2).all(|c| c.cleared_at_ms == Some(3_000)));
        board.apply_alert(&alert(ThreatKind::AllClear, vec![city(1, 0)], 4_000, false));
        assert!(board.at(1).all(|c| c.cleared_at_ms == Some(4_000)));
        // a new alert of one threat at a cleared place starts a new event and leaves the other cleared one alone
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 5_000, false));
        let states: Vec<_> = board.at(1).map(|c| (c.threat, c.cleared_at_ms.is_some())).collect();
        assert_eq!(states, vec![(ThreatKind::RedAlert, false), (ThreatKind::HostileAircraft, true)]);
    }

    #[test]
    fn an_early_warning_is_upgraded_by_any_active_threat_and_never_overwrites_one() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::EarlyWarning, vec![city(1, 60)], 1_000, false));
        board.apply_alert(&alert(ThreatKind::HostileAircraft, vec![city(1, 60)], 2_000, false));
        assert_eq!(board.at(1).count(), 1, "the early entry became the active one");
        assert_eq!(board.get(1).unwrap().upgraded_at_ms, Some(2_000));
        board.apply_alert(&alert(ThreatKind::EarlyWarning, vec![city(1, 60)], 3_000, false));
        assert_eq!(board.at(1).count(), 2, "a later early warning sits beside the live active threat");
        assert!(board.at(1).any(|c| c.class == AlertClass::Active && c.cleared_at_ms.is_none()));
        assert!(board.at(1).any(|c| c.threat == ThreatKind::EarlyWarning));
    }

    #[test]
    fn nationwide_never_shortens_or_downgrades() {
        let mut board = ActiveBoard::default();
        let red = alert(ThreatKind::RedAlert, vec![], 10_000, true);
        board.apply_alert(&red);
        let early = alert(ThreatKind::EarlyWarning, vec![], 20_000, true);
        board.apply_alert(&early);
        let nat = board.nationwide().unwrap();
        assert_eq!(nat.class, AlertClass::Active);
        assert_eq!(nat.until_ms, 20_000 + NATIONWIDE_TTL_MS);
        // A late frame with an earlier receipt must not pull the window back.
        // Receipt is monotonic in practice; this guards a replayed older stamp
        // that still arrives while the overlay is up. The merge uses receipt
        // only as the anchor of the *incoming* window, then keeps the later end.
        let older = alert(ThreatKind::RedAlert, vec![], 5_000, true);
        board.apply_alert(&older);
        assert_eq!(
            board.nationwide().unwrap().until_ms,
            20_000 + NATIONWIDE_TTL_MS
        );
        assert!(!board.expire(20_000 + NATIONWIDE_TTL_MS - 1));
        assert!(board.expire(20_000 + NATIONWIDE_TTL_MS));
        assert!(board.nationwide().is_none());
    }

    #[test]
    fn unresolved_clear_ids_do_not_wipe() {
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(1, 60)], 1_000, false));
        let mut clear = alert(ThreatKind::AllClear, vec![], 2_000, false);
        clear.city_names_he = vec!["#999".into()];
        board.apply_alert(&clear);
        assert!(board.get(1).is_some());
    }

    #[test]
    fn the_board_keeps_every_city_however_many_alerts_arrive() {
        // The card queue is capped at 30; the board is a separate list and is not.
        let mut board = ActiveBoard::default();
        for n in 0..200 {
            board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(n, 30)], 1_000 + n, false));
        }
        assert_eq!(board.len(), 200);
        assert!(board.get(0).is_some() && board.get(199).is_some());
    }

    #[test]
    fn an_all_clear_for_a_place_with_no_prior_alert_shows_event_over() {
        // Nothing on the board: the alert expired, was missed, or never came.
        let mut board = ActiveBoard::default();
        let mut clear = alert(ThreatKind::AllClear, vec![city(7, 0)], 5_000, false);
        clear.priority = AlertPriority::Low;
        let report = board.apply_alert(&clear).unwrap();
        assert_eq!(report.marked, 1);
        let c = board.get(7).expect("the named place is on the board as event over");
        assert_eq!(c.state(5_100), CityState::EventOver);
        assert_eq!(c.cleared_at_ms, Some(5_000));
        // Same hold as any event over, then it leaves.
        board.expire(5_000 + CLEAR_HOLD_MS - 1);
        assert!(board.get(7).is_some());
        board.expire(5_000 + CLEAR_HOLD_MS);
        assert!(board.get(7).is_none());

        // A red that expired after 11 minutes: the all-clear still shows green.
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(3, 30)], 1_000, false));
        board.expire(1_000 + 11 * 60_000);
        assert!(board.get(3).is_none());
        board.apply_alert(&alert(ThreatKind::AllClear, vec![city(3, 0)], 1_000 + 12 * 60_000, false));
        assert_eq!(board.get(3).unwrap().state(1_000 + 12 * 60_000), CityState::EventOver);

        // A place that is still alerted is marked, not duplicated.
        let mut board = ActiveBoard::default();
        board.apply_alert(&alert(ThreatKind::RedAlert, vec![city(4, 30)], 1_000, false));
        board.apply_alert(&alert(ThreatKind::AllClear, vec![city(4, 0)], 2_000, false));
        assert_eq!(board.cities().filter(|c| c.city_id == 4).count(), 1);
        assert_eq!(board.get(4).unwrap().threat, ThreatKind::RedAlert);
    }
}
