//! Session feed collapsed into events.
//!
//! One row is one event, the way the board groups it (the one grouping rule): alerts of the same threat
//! and drill flag that start within 10 minutes of the group's FIRST alert AND whose places share an area with the
//! group's places  share a row, and the row keeps the union of every place alerted in it (it used to key on the exact place list, so one event sent as three
//! messages became three Earlier rows, each with only its first message's places). An all-clear
//! reaches EVERY open group that shares a place with it: a group whose places are all named by
//! the clear ends at once; a group only partly named stays open until its remaining places are cleared
//! (or it is alerted again), because Earlier holds finished events only. A nationwide
//! all-clear ends every open group. An all-clear that names no city changes nothing, and one that
//! overlaps no open group changes nothing either: a clear never makes a row by itself, and the
//! places in it that were never alerted are ignored.

use crate::model::{Alert, AlertPriority, ThreatKind, EVENT_GROUP_WINDOW_MS};

/// The grouping rule: `t_ms` joins a group whose first alert was at `first_ms` when it is at most
/// `EVENT_GROUP_WINDOW_MS` later (exactly 10:00 is still in; 10:00 and 1 ms starts a new group). The
/// window is measured from the FIRST alert and later members never extend it.
pub fn in_group_window(first_ms: i64, t_ms: i64) -> bool {
    (t_ms - first_ms).abs() <= EVENT_GROUP_WINDOW_MS
}

#[derive(Clone, Debug)]
pub struct FeedItem {
    pub id: String,
    pub threat: ThreatKind,
    pub priority: AlertPriority,
    pub time_ms: i64,
    pub is_drill: bool,
    pub is_nationwide: bool,
    pub is_clear: bool,
    /// An all-clear the board wrote itself: the city timed out after 60 minutes with none received.
    pub stale: bool,
    pub names_he: Vec<String>,
    pub names_en: Vec<String>,
    /// The catalog areas of the places (empty when unknown: such an alert joins by threat and window alone).
    pub areas: Vec<i64>,
}

#[derive(Clone, Debug)]
pub struct FeedGroup {
    pub id: String,
    pub names_he: Vec<String>,
    pub names_en: Vec<String>,
    pub is_nationwide: bool,
    pub threat: ThreatKind,
    pub priority: AlertPriority,
    pub first_ms: i64,
    pub last_ms: i64,
    pub count: u32,
    pub ended: bool,
    pub ended_ms: Option<i64>,
    /// The event was closed by the 60-minute safety timeout, not by an all-clear.
    pub stale: bool,
}

impl FeedGroup {
    /// Earlier is newest first by the group's latest alert receipt. An all-clear does not
    /// move the row: ended_ms is not a sort key.
    pub fn sort_ms(&self) -> i64 {
        self.last_ms
    }
}

#[derive(Clone, Debug)]
struct Open {
    index: usize,
    /// Every place alerted in the group, for the union (and a cheap membership test).
    members: std::collections::HashSet<String>,
    /// Places of the group a clear has named so far.
    cleared: std::collections::BTreeSet<String>,
    /// The group's first alert: the window runs from here and is never moved.
    first_ms: i64,
    /// Every area of the group's places.
    areas: std::collections::BTreeSet<i64>,
}

/// Where two alerts are one event: the areas of the alert's places meet the group's. Region is not in the catalog
/// (a city has an area code only), so an adjacent area does not count. An unknown area on either side does not
/// split (the alert then joins by threat and window alone).
pub fn areas_meet(group: &std::collections::BTreeSet<i64>, item: &[i64]) -> bool {
    group.is_empty() || item.is_empty() || item.iter().any(|a| group.contains(a))
}

/// `feed` is newest-first, matching the live sidebar source.
pub fn group_feed(feed: &[FeedItem]) -> Vec<FeedGroup> {
    let mut groups: Vec<FeedGroup> = Vec::new();
    let mut open: Vec<(String, Open)> = Vec::new();

    for item in feed.iter().rev() {
        let key = location_key(item);
        if item.is_clear {
            // A clear that names no place at all changes nothing (same rule as the board
            // "apply_clear"); only a nationwide one ends every group.
            if item.names_he.is_empty() && !item.is_nationwide {
                continue;
            }
            if item.is_nationwide || item.names_he.iter().any(|n| n == crate::model::NATIONWIDE_HE) {
                for (_, slot) in open.drain(..) {
                    let g = &mut groups[slot.index];
                    g.ended = true;
                    g.ended_ms = Some(item.time_ms);
                    g.stale = item.stale;
                }
            } else {
                let named: std::collections::BTreeSet<&str> = item.names_he.iter().map(String::as_str).collect();
                let mut finished = Vec::new();
                for (pos, (_, slot)) in open.iter_mut().enumerate() {
                    let places = &groups[slot.index].names_he;
                    let shared: Vec<&String> = places.iter().filter(|p| named.contains(p.as_str())).collect();
                    if shared.is_empty() {
                        continue;
                    }
                    slot.cleared.extend(shared.into_iter().cloned());
                    if places.iter().all(|p| slot.cleared.contains(p)) {
                        finished.push(pos);
                    }
                }
                for pos in finished.into_iter().rev() {
                    let slot = open.remove(pos).1;
                    let g = &mut groups[slot.index];
                    g.ended = true;
                    g.ended_ms = Some(item.time_ms);
                    g.stale = item.stale;
                }
                // a clear never makes a row by itself; a place in it that was never alerted is ignored.
            }
            continue;
        }
        // The newest open group of this kind in this window and area (an older one that is still open stays open: a
        // later clear can still end it).
        if let Some((_, slot)) = open.iter_mut().rev().find(|(k, s)| k == &key && in_group_window(s.first_ms, item.time_ms) && areas_meet(&s.areas, &item.areas)) {
            let g = &groups[slot.index];
            if !g.ended {
                let g = &mut groups[slot.index];
                g.count = g.count.saturating_add(1);
                // a place alerted again is live again; the others keep what a clear already said about them
                slot.cleared.retain(|p| !item.names_he.contains(p));
                for (i, he) in item.names_he.iter().enumerate() {
                    if slot.members.insert(he.clone()) {
                        g.names_he.push(he.clone());
                        if let Some(en) = item.names_en.get(i) {
                            g.names_en.push(en.clone());
                        }
                    }
                }
                slot.areas.extend(item.areas.iter().copied());
                g.last_ms = item.time_ms;
                g.threat = item.threat;
                g.priority = item.priority;
                continue;
            }
        }
        let index = groups.len();
        groups.push(group_from(item, false));
        open.push((
            key,
            Open {
                index,
                members: item.names_he.iter().cloned().collect(),
                cleared: Default::default(),
                first_ms: item.time_ms,
                areas: item.areas.iter().copied().collect(),
            },
        ));
    }

    groups.sort_by_key(|g| std::cmp::Reverse(g.sort_ms()));
    groups
}

/// What makes two alerts one event: the threat and the drill flag (a nationwide alert is its own kind). Where
/// they were sent does not matter: the row lists every place.
fn location_key(item: &FeedItem) -> String {
    if item.is_nationwide {
        return "*".into();
    }
    format!("{}|{}", item.threat.as_str(), item.is_drill)
}

fn group_from(item: &FeedItem, ended: bool) -> FeedGroup {
    FeedGroup {
        id: item.id.clone(),
        names_he: item.names_he.clone(),
        names_en: item.names_en.clone(),
        is_nationwide: item.is_nationwide,
        threat: item.threat,
        priority: item.priority,
        first_ms: item.time_ms,
        last_ms: item.time_ms,
        count: u32::from(!item.is_clear),
        ended,
        ended_ms: ended.then_some(item.time_ms),
        stale: ended && item.stale,
    }
}

pub fn feed_item_from_alert(alert: &Alert) -> FeedItem {
    FeedItem {
        id: alert.id.clone(),
        threat: alert.threat,
        priority: alert.priority,
        time_ms: alert.receipt_ms,
        is_drill: alert.is_drill,
        is_nationwide: alert.is_nationwide,
        is_clear: alert.threat == ThreatKind::AllClear,
        stale: false,
        names_he: alert.city_names_he.clone(),
        names_en: alert.cities.iter().map(|c| c.en.clone()).collect(),
        areas: {
            let mut a: Vec<i64> = alert.cities.iter().map(|c| c.area).collect();
            a.sort_unstable();
            a.dedup();
            a
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, names: &[&str], t: i64, clear: bool, nationwide: bool) -> FeedItem {
        FeedItem {
            id: id.into(),
            threat: if clear {
                ThreatKind::AllClear
            } else {
                ThreatKind::RedAlert
            },
            priority: AlertPriority::High,
            time_ms: t,
            is_drill: false,
            is_nationwide: nationwide,
            is_clear: clear,
            stale: false,
            names_he: names.iter().map(|s| (*s).to_string()).collect(),
            names_en: names.iter().map(|s| (*s).to_string()).collect(),
            areas: Vec::new(),
        }
    }

    #[test]
    fn same_place_within_window_collapses_and_clear_ends_it() {
        let feed = vec![
            item("c", &["חיפה"], 1_000 + 20 * 60_000, true, false),
            item("b", &["חיפה"], 1_000 + 60_000, false, false),
            item("a", &["חיפה"], 1_000, false, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].ended);
        assert_eq!(groups[0].count, 2);
    }

    #[test]
    fn the_window_is_ten_minutes_from_the_first_alert_inclusive() {
        use crate::model::EVENT_GROUP_WINDOW_MS as W;
        assert_eq!(W, 600_000);
        assert!(in_group_window(1_000, 1_000));
        assert!(in_group_window(1_000, 1_000 + W));
        assert!(!in_group_window(1_000, 1_000 + W + 1));
        // exactly 10:00 after the first alert: one group
        let same = group_feed(&[item("b", &["חיפה"], 1_000 + W, false, false), item("a", &["חיפה"], 1_000, false, false)]);
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].count, 2);
        // 10:00 and 1 ms: a new group
        let split = group_feed(&[item("b", &["חיפה"], 1_000 + W + 1, false, false), item("a", &["חיפה"], 1_000, false, false)]);
        assert_eq!(split.len(), 2);
    }

    #[test]
    fn later_alerts_of_a_group_do_not_extend_its_window() {
        use crate::model::EVENT_GROUP_WINDOW_MS as W;
        // a at 0, b at 6 min (joins), c at 12 min: 6 min after b but 12 after the first, so new group
        let feed = vec![
            item("c", &["חיפה"], 12 * 60_000, false, false),
            item("b", &["חיפה"], 6 * 60_000, false, false),
            item("a", &["חיפה"], 0, false, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2);
        let first = groups.iter().find(|g| g.first_ms == 0).unwrap();
        assert_eq!((first.count, first.last_ms), (2, 6 * 60_000));
        let second = groups.iter().find(|g| g.first_ms == 12 * 60_000).unwrap();
        assert_eq!(second.count, 1);
        const _: () = assert!(12 * 60_000 > W);
        // the new group's window starts at its own first alert
        let more = vec![
            item("d", &["חיפה"], 12 * 60_000 + W, false, false),
            item("c", &["חיפה"], 12 * 60_000, false, false),
            item("a", &["חיפה"], 0, false, false),
        ];
        assert_eq!(group_feed(&more).len(), 2);
    }

    #[test]
    fn a_clear_naming_no_place_ends_nothing_and_only_a_nationwide_one_ends_every_open_group() {
        let none = vec![item("c", &[], 5_000, true, false), item("a", &["א"], 1_000, false, false)];
        let groups = group_feed(&none);
        assert!(groups.len() == 1 && !groups[0].ended);
        let mut aircraft = item("b", &["ב"], 2_000, false, false);
        aircraft.threat = ThreatKind::HostileAircraft;
        let feed = vec![item("c", &[crate::model::NATIONWIDE_HE], 5_000, true, true), aircraft, item("a", &["א"], 1_000, false, false)];
        let groups = group_feed(&feed);
        assert!(groups.iter().all(|g| g.ended));
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn a_clear_naming_a_superset_of_the_alerts_places_gives_one_event_over_row() {
        // the alert names {א, ב}; the all-clear names {א, ב, ג}: one row, ended
        let feed = vec![
            item("c", &["א", "ב", "ג"], 5_000, true, false),
            item("a", &["א", "ב"], 1_000, false, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1, "no second Event over row");
        assert!(groups[0].ended && groups[0].count == 1);
        assert_eq!(groups[0].ended_ms, Some(5_000));
        // and it reaches several open groups at once (another threat is another event)
        let mut other = item("b", &["ג"], 2_000, false, false);
        other.threat = ThreatKind::HostileAircraft;
        let feed = vec![item("c", &["א", "ב", "ג"], 5_000, true, false), other, item("a", &["א", "ב"], 1_000, false, false)];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|g| g.ended));
    }

    #[test]
    fn a_partly_naming_clear_keeps_the_group_open_until_its_other_places_are_cleared() {
        let feed = vec![
            item("c2", &["ב", "ג"], 9_000, true, false),
            item("c1", &["א"], 5_000, true, false),
            item("a", &["א", "ב", "ג"], 1_000, false, false),
        ];
        // after the first clear only: still open, one row, no Event over row beside it
        let groups = group_feed(&feed[1..]);
        assert_eq!(groups.len(), 1);
        assert!(!groups[0].ended, "a group with places still active is not a finished event");
        // after both clears: one row, ended at the last clear
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].ended);
        assert_eq!(groups[0].ended_ms, Some(9_000));
        // a new alert for the group's places after a partial clear counts them as live again
        let again = vec![
            item("c2", &["ב", "ג"], 9_000, true, false),
            item("a2", &["א", "ב", "ג"], 6_000, false, false),
            item("c1", &["א"], 5_000, true, false),
            item("a", &["א", "ב", "ג"], 1_000, false, false),
        ];
        let groups = group_feed(&again);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].count, 2);
        assert!(!groups[0].ended, "the earlier partial clear no longer counts after a new alert");
    }

    #[test]
    fn a_clear_that_overlaps_no_open_group_makes_no_row_and_ends_nothing() {
        let feed = vec![item("c", &["ד"], 5_000, true, false), item("a", &["א", "ב"], 1_000, false, false)];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1, "a clear never creates a row by itself");
        assert!(!groups[0].ended && groups[0].names_he.len() == 2);
        // a clear alone is no row at all
        assert!(group_feed(&[item("c", &["ד"], 5_000, true, false)]).is_empty());
        // an alert group that already ended is not reopened or touched by a later clear for the same place
        let feed = vec![
            item("c2", &["א"], 9_000, true, false),
            item("c1", &["א"], 5_000, true, false),
            item("a", &["א"], 1_000, false, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1, "a later clear for a place that already ended adds nothing");
        assert!(groups[0].ended);
    }

    /// one event sent as three messages (Dan: Givatayim and Ramat Gan - West, then Holon, then Givatayim
    /// again) is ONE row with the union of every place, in the order they were first alerted, whatever a clear named.
    #[test]
    fn messages_of_one_event_are_one_row_with_the_union_of_their_places() {
        let feed = vec![
            item("c", &["א", "ב", "ג", "ד"], 9_000, true, false),
            item("m3", &["א"], 3_000, false, false),
            item("m2", &["ג"], 2_000, false, false),
            item("m1", &["א", "ב"], 1_000, false, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1, "one event, one Earlier row");
        assert_eq!(groups[0].names_he, vec!["א", "ב", "ג"], "the places alerted, not the four the clear named");
        assert_eq!(groups[0].names_en, vec!["א", "ב", "ג"]);
        assert_eq!((groups[0].count, groups[0].first_ms, groups[0].last_ms), (3, 1_000, 3_000));
        assert!(groups[0].ended);
        // the same names the moment before the clear (the row is open) and after it
        let open = group_feed(&feed[1..]);
        assert_eq!(open[0].names_he, groups[0].names_he);
        // another threat, a drill, and a nationwide alert are other events
        let mut aircraft = item("x", &["ד"], 2_500, false, false);
        aircraft.threat = ThreatKind::HostileAircraft;
        let mut drill = item("y", &["ה"], 2_600, false, false);
        drill.is_drill = true;
        let more = vec![drill, aircraft, item("m1", &["א"], 1_000, false, false)];
        assert_eq!(group_feed(&more).len(), 3);
    }

    /// the row stays what it was while the hold runs out (the feed never reads the clock) and a clear that
    /// names only part of it, or places it never had, leaves its places alone.
    #[test]
    fn the_finished_row_keeps_its_places_through_and_after_the_hold() {
        let alerts = vec![item("m2", &["ג"], 2_000, false, false), item("m1", &["א", "ב"], 1_000, false, false)];
        let mut feed = vec![item("c", &["א", "ב", "ג", "ד"], 5_000, true, false)];
        feed.extend(alerts);
        let at_clear = group_feed(&feed);
        for _later in [10_000i64, 65_000, 3_600_000] {
            // grouping has no clock: the same feed gives the same row at any time
            let g = group_feed(&feed);
            assert_eq!(g.len(), 1);
            assert_eq!(g[0].names_he, at_clear[0].names_he);
        }
        assert_eq!(at_clear[0].names_he, vec!["א", "ב", "ג"]);
    }

    /// An old group that is still open (its window passed) is still ended by a later clear.
    #[test]
    fn an_older_open_group_is_still_ended_by_a_later_clear() {
        let feed = vec![
            item("c", &["א", "ב"], 30 * 60_000, true, false),
            item("b", &["ב"], 12 * 60_000, false, false),
            item("a", &["א"], 0, false, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|g| g.ended));
    }
    /// An item with the areas of its places.
    fn item_in(id: &str, names: &[&str], areas: &[i64], t: i64, clear: bool) -> FeedItem {
        FeedItem { areas: areas.to_vec(), ..item(id, names, t, clear, false) }
    }

    #[test]
    fn r12_the_north_and_the_south_at_the_same_time_with_one_threat_are_two_rows() {
        let feed = vec![item_in("b", &["באר שבע"], &[9], 1_000, false), item_in("a", &["קריית שמונה"], &[1], 1_000, false)];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2, "no shared area: two events");
        assert!(groups.iter().all(|g| g.names_he.len() == 1));
        // a different drill flag or threat still splits, and the same area at the same time still joins
        let feed = vec![item_in("c", &["חיפה"], &[1], 2_000, false), item_in("b", &["באר שבע"], &[9], 1_000, false), item_in("a", &["קריית שמונה"], &[1], 1_000, false)];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups.iter().find(|g| g.names_he.contains(&"חיפה".to_string())).unwrap().names_he.len(), 2);
    }

    #[test]
    fn r12_dan_sent_as_split_messages_is_one_row() {
        let feed = vec![
            item_in("m3", &["בת ים"], &[5], 30_000, false),
            item_in("m2", &["חולון"], &[5], 20_000, false),
            item_in("m1", &["גבעתיים", "רמת גן - מערב"], &[5, 5], 10_000, false),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].names_he, ["גבעתיים", "רמת גן - מערב", "חולון", "בת ים"]);
        assert_eq!(groups[0].count, 3);
        // a message that names two areas joins the group it shares one with, and brings its other area along
        let feed = vec![item_in("m2", &["אשדוד", "חולון"], &[7, 5], 20_000, false), item_in("m1", &["גבעתיים"], &[5], 10_000, false)];
        assert_eq!(group_feed(&feed).len(), 1);
    }

    #[test]
    fn r12_a_clear_spanning_both_groups_ends_each_correctly_whole_or_in_part() {
        let alerts = || vec![item_in("s", &["ס1", "ס2"], &[9], 2_000, false), item_in("n", &["נ1", "נ2"], &[1], 1_000, false)];
        // the clear covers the north group fully and the south group only in part
        let mut feed = alerts();
        feed.insert(0, item("c1", &["נ1", "נ2", "ס1"], 5_000, true, false));
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2);
        let north = groups.iter().find(|g| g.names_he[0] == "נ1").unwrap();
        let south = groups.iter().find(|g| g.names_he[0] == "ס1").unwrap();
        assert!(north.ended && north.ended_ms == Some(5_000), "north is named whole");
        assert!(!south.ended, "south is named in part: still open");
        // the rest of the south later: it ends then, and the north keeps its own end time
        feed.insert(0, item("c2", &["ס2"], 9_000, true, false));
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2, "no row of its own for the second clear");
        let north = groups.iter().find(|g| g.names_he[0] == "נ1").unwrap();
        let south = groups.iter().find(|g| g.names_he[0] == "ס1").unwrap();
        assert_eq!((north.ended, north.ended_ms), (true, Some(5_000)));
        assert_eq!((south.ended, south.ended_ms), (true, Some(9_000)));
        // one clear that names everything ends both at once
        let mut all = alerts();
        all.insert(0, item("c", &["נ1", "נ2", "ס1", "ס2", "אחר"], 5_000, true, false));
        let groups = group_feed(&all);
        assert!(groups.len() == 2 && groups.iter().all(|g| g.ended && g.ended_ms == Some(5_000)));
    }

    #[test]
    fn earlier_groups_are_newest_first_by_latest_alert_receipt_not_by_clear_time() {
        // Older alert, cleared late. Newer alert, cleared earlier. Receipt order must win.
        let feed = [
            item_in("old", &["אילת"], &[26], 1_000, false),
            item_in("new", &["חיפה"], &[19], 2_000, false),
            item_in("clear-new", &["חיפה"], &[19], 3_000, true),
            item_in("clear-old", &["אילת"], &[26], 9_000, true),
        ];
        let groups = group_feed(&feed);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].names_he, vec!["חיפה".to_string()], "newer receipt stays on top even if it was cleared first");
        assert_eq!(groups[1].names_he, vec!["אילת".to_string()]);
        assert_eq!(groups[0].sort_ms(), 2_000);
        assert_eq!(groups[1].sort_ms(), 1_000);
    }

}
