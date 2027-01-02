//! The sidebar's data: live alerts grouped into events, their rows, the header counts and the
//! place list of the one open row.
//!
//! Everything here is plain functions over board data, so it is testable without a window.
//! The UI timer calls it when the board changes, and once a second for the open row's list.

use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Mutex, OnceLock};

use slint::{ComponentHandle, SharedString};
use warroom_core::{
    tr, ActiveCity, AlertClass, AlertPriority, CityIndex, CityState, FeedGroup, Lang, Nationwide, PriorityRule, ThreatKind,
    NATIONWIDE_TTL_MS, UPGRADE_BADGE_MS,
};

use crate::runtime::ViewState;
use crate::viewsync::RowSync;
use crate::{AlertRow, AppWindow, PlaceLine, SideItem};

/// Places shown before the "Show all" line.
pub const CAP_PLACES: usize = 12;
/// More places than this, or a nationwide alert: area summaries only.
pub const SUMMARY_ABOVE: usize = 100;
/// Framing ids kept per row. A row that stands for more cities frames the first of these.
pub const FRAME_IDS: usize = 60;

pub fn state_num(state: CityState) -> i32 {
    state as i32
}

/// `ThreatGlyph.kind` for a threat (glyphs/glyphs.json ids).
pub fn glyph_kind(threat: ThreatKind) -> i32 {
    match threat {
        ThreatKind::RedAlert => 0,
        ThreatKind::TerrorInfiltration => 2,
        ThreatKind::HostileAircraft => 5,
        ThreatKind::NonConventional => 7,
        ThreatKind::EarlyWarning => 10,
        ThreatKind::AllClear => 11,
        ThreatKind::Earthquake => 20,
        ThreatKind::Tsunami => 21,
        ThreatKind::Hazmat => 22,
        ThreatKind::Unknown => 9,
    }
}

/// One live alert: the cities that still carry it on the board.
#[derive(Clone)]
pub struct Event<'a> {
    pub key: &'a str,
    /// The places of the event. In the one sort order of (state, rule priority, newest
    /// stamp, name) for the first `FRAME_IDS`; the rest of a larger event is in no particular order.
    pub cities: Vec<&'a ActiveCity>,
    /// The most urgent place. It decides the event's state, priority and its place among the
    /// events and the cards; `cities[0]` (the lead) is the same place unless a place-naming rule matched a
    /// place, which is then pinned first.
    pub urgent: &'a ActiveCity,
    pub state: CityState,
    /// The rule priority of the top place.
    pub priority: AlertPriority,
    pub drill: bool,
    /// An early warning upgraded to active within the badge window.
    pub upgraded: bool,
}

/// Names in the UI language: Hebrew as it is, English without regard to case.
fn name_cmp(lang: Lang, a: &str, b: &str) -> Ordering {
    if lang == Lang::En {
        if a.is_ascii() && b.is_ascii() {
            // the common case: no per-character case mapping, no allocation
            return a.bytes().map(|x| x.to_ascii_lowercase()).cmp(b.bytes().map(|x| x.to_ascii_lowercase()));
        }
        a.chars().flat_map(char::to_lowercase).cmp(b.chars().flat_map(char::to_lowercase))
    } else {
        a.cmp(b)
    }
}

/// The one order of places, areas, rows and the card's "next": state class, then rule
/// priority (high first), then stamp (newest first), then name. Shelter time is never a key.
fn city_cmp(lang: Lang, now_ms: i64, a: &ActiveCity, b: &ActiveCity) -> Ordering {
    urgency_cmp(&urgency_of(a, now_ms), &urgency_of(b, now_ms)).then_with(|| name_cmp(lang, city_name(a, lang), city_name(b, lang)))
}

/// What the one order looks at: state class, rule priority, stamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Urgency {
    /// 0 active, 1 early warning, 2 stay nearby, 3 event over
    pub state: i32,
    pub priority: AlertPriority,
    pub stamp_ms: i64,
}

/// THE comparator: active before early warning (and both before stay nearby and over), then
/// rule priority (high first), then the newest stamp. The sidebar's places, areas and rows and the card
/// queue (which alert is the headline, and the pager order) all sort with this one function.
pub fn urgency_cmp(a: &Urgency, b: &Urgency) -> Ordering {
    (a.state, Reverse(a.priority), Reverse(a.stamp_ms)).cmp(&(b.state, Reverse(b.priority), Reverse(b.stamp_ms)))
}

fn urgency_of(c: &ActiveCity, now_ms: i64) -> Urgency {
    Urgency { state: state_num(c.state(now_ms)), priority: c.priority, stamp_ms: c.anchor_ms }
}

/// The card queue in the order of the pager: the same comparator as the sidebar rows, applied to the
/// top place of the event each alert belongs to (an alert that has left the board is read as early or
/// over). Alerts of one event tie; the newest arrival goes first, then the id.
#[cfg(test)]
pub fn card_order<'a>(popups: &'a [warroom_core::Alert], active: &[ActiveCity], now_ms: i64, lang: Lang) -> Vec<&'a warroom_core::Alert> {
    card_order_in(popups, &group_events(active, now_ms, lang), now_ms)
}

/// `card_order` over events the caller already built (the UI tick builds them once per tick and
/// shares them with the sidebar, the open row and the card).
pub fn card_order_in<'a>(popups: &'a [warroom_core::Alert], events: &[Event<'_>], now_ms: i64) -> Vec<&'a warroom_core::Alert> {
    let key = |a: &warroom_core::Alert| popup_urgency(a, events, now_ms);
    let mut keyed: Vec<(Urgency, Option<&str>, &warroom_core::Alert)> = popups.iter().map(|a| { let (u, k) = key(a); (u, k, a) }).collect();
    // Pop-up queue: rule priority (Critical > High > Medium > Low), then arrival order, oldest first.
    keyed.sort_by(|(_, _, a), (_, _, b)| b.priority.cmp(&a.priority).then_with(|| (a.receipt_ms, &a.id).cmp(&(b.receipt_ms, &b.id))));
    // One event, one card: every message of an event, and an early warning whose places
    // have all been taken over by the active alert, show as ONE card, the most urgent message's. The
    // others are not pager pages. A message that has left the board is its own card.
    // One event, one card: the message that speaks for it is its most urgent one (active before early), as before;
    // the queue order above only decides where that card sits.
    let mut rep: HashMap<&str, usize> = HashMap::new();
    for (i, (u, k, _)) in keyed.iter().enumerate() {
        let Some(k) = k else { continue };
        let early = |a: &warroom_core::Alert| a.threat.alert_class() == AlertClass::Preemptive;
        match rep.get(k) {
            Some(&j) => {
                let (ju, _, ja) = &keyed[j];
                let better = match urgency_cmp(u, ju) {
                    Ordering::Less => true,
                    Ordering::Greater => false,
                    Ordering::Equal => early(ja) && !early(keyed[i].2),
                };
                if better {
                    rep.insert(k, i);
                }
            }
            None => {
                rep.insert(k, i);
            }
        }
    }
    keyed
        .iter()
        .enumerate()
        .filter(|(i, (_, k, _))| k.is_none_or(|k| rep.get(k) == Some(i)))
        .map(|(_, (_, _, a))| *a)
        .collect()
}

/// The urgency of a queued card (its event's top place; a message that has left the board is read as early
/// or over) and the key of its event, if it still has one.
fn popup_urgency<'e>(a: &warroom_core::Alert, events: &'e [Event<'_>], now_ms: i64) -> (Urgency, Option<&'e str>) {
    match event_of_popup(a, events).map(|e| (e.urgent, e.key)) {
        Some((top, ek)) => (urgency_of(top, now_ms), Some(ek)),
        None => (
            Urgency {
                state: if a.threat.alert_class() == AlertClass::Preemptive { 1 } else { 3 },
                priority: a.priority,
                stamp_ms: warroom_core::board::window_anchor(a.receipt_ms, a.time_ms),
            },
            None,
        ),
    }
}

/// What the card queue should look like this tick.
pub struct CardPlan<'a> {
    /// The pager, in order. Finished (Event over) cards are in it only while nothing live is queued.
    pub order: Vec<&'a warroom_core::Alert>,
    /// Ids of queued Event-over cards that must leave the queue now because a live card (Active, Early or
    /// Stay nearby) is queued. Quiet: no sound, no announcement, no toast.
    pub drop: Vec<String>,
    /// With nothing live queued: every queued Event-over card (each closes itself 10 s after it finished,
    /// on screen or not). Empty while something is live.
    pub finished: Vec<String>,
}

/// an Event-over card holds a pager slot only while nothing live is queued. Live cards are never
/// dropped here; they leave by Acknowledge or their own auto-ack.
pub fn plan_cards<'a>(popups: &'a [warroom_core::Alert], events: &[Event<'_>], now_ms: i64) -> CardPlan<'a> {
    let order = card_order_in(popups, events, now_ms);
    let over: Vec<String> = popups.iter().filter(|a| popup_urgency(a, events, now_ms).0.state == 3).map(|a| a.id.clone()).collect();
    let live = popups.iter().any(|a| popup_urgency(a, events, now_ms).0.state < 3);
    if live {
        let gone: HashSet<&str> = over.iter().map(String::as_str).collect();
        CardPlan { order: order.into_iter().filter(|a| !gone.contains(a.id.as_str())).collect(), drop: over, finished: Vec::new() }
    } else {
        CardPlan { order, drop: Vec::new(), finished: over }
    }
}

/// The event a card's alert message belongs to: the event that still owns one of the message's places, else
/// the event of any of its places (an early warning whose places an active alert has taken over belongs to
/// the active alert's event: it is the same event, upgraded).
pub fn event_of_popup<'e, 'a>(a: &warroom_core::Alert, events: &'e [Event<'a>]) -> Option<&'e Event<'a>> {
    let ids: HashSet<i64> = a.cities.iter().map(|c| c.id).collect();
    events
        .iter()
        .find(|e| e.cities.iter().any(|c| c.alert_id == a.id))
        .or_else(|| events.iter().find(|e| e.cities.iter().any(|c| ids.contains(&c.city_id))))
}

/// Ids of the queued cards that show the same event as the card `id` (including it). Dismissing a card
/// dismisses its event: the hidden messages of the event must not surface as the next page.
pub fn popup_siblings(popups: &[warroom_core::Alert], events: &[Event<'_>], id: &str) -> Vec<String> {
    let Some(card) = popups.iter().find(|a| a.id == id) else { return Vec::new() };
    let Some(ev) = event_of_popup(card, events) else { return vec![id.to_string()] };
    popups.iter().filter(|a| event_of_popup(a, events).is_some_and(|e| e.key == ev.key)).map(|a| a.id.clone()).collect()
}

/// A small multiplicative hasher for the per-tick message index (keys are alert ids we generate or
/// read from the feed, nothing an attacker picks; the index lives for one call).
#[derive(Default)]
pub struct FxHasher(u64);

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }
}

/// Group the board into events. Each alert message is first collected on its own (the alert that
/// last touched each city). Messages of the same threat (and drill flag) then form one event while
/// they start within `EVENT_GROUP_WINDOW_MS` of the event's FIRST message and their places share an area with
/// the event's. The event is keyed by its first message, so
/// the open row survives new messages joining it. Events sort like places, by their top place (a
/// stay-nearby event is still live, so it stays in this list).
pub fn group_events(active: &[ActiveCity], now_ms: i64, lang: Lang) -> Vec<Event<'_>> {
    // Messages are numbered in one pass (a hash of the id), ordered oldest first, and clustered; then
    // every place goes to the cluster of its message. No vector per message.
    struct Msg<'a> {
        key: &'a str,
        first_ms: i64,
        threat: ThreatKind,
        drill: bool,
        cluster: usize,
        areas: std::collections::BTreeSet<i64>,
        /// When the message's last place was cleared, if every place of it is cleared; None while any is live.
        over: Option<i64>,
    }
    struct Cluster<'a> {
        first_ms: i64,
        key: &'a str,
        cities: Vec<&'a ActiveCity>,
        areas: std::collections::BTreeSet<i64>,
        /// When the event ended, if every message in it is over. A message that arrives after that is a new event,
        /// the way the Earlier rows never reopen an ended group (`feed::group_feed`).
        over: Option<i64>,
    }
    let mut index: HashMap<&str, usize, BuildHasherDefault<FxHasher>> = HashMap::with_capacity_and_hasher(active.len().min(4096), Default::default());
    let mut msgs: Vec<Msg<'_>> = Vec::new();
    let mut of_city: Vec<usize> = Vec::with_capacity(active.len());
    for c in active {
        let i = *index.entry(c.alert_id.as_str()).or_insert_with(|| {
            msgs.push(Msg { key: c.alert_id.as_str(), first_ms: i64::MAX, threat: c.threat, drill: c.is_drill, cluster: 0, areas: Default::default(), over: Some(i64::MIN) });
            msgs.len() - 1
        });
        msgs[i].first_ms = msgs[i].first_ms.min(c.receipt_ms);
        msgs[i].over = later_end(msgs[i].over, c.cleared_at_ms);
        msgs[i].areas.insert(c.area);
        of_city.push(i);
    }
    // oldest message first (first receipt, then id)
    let mut order: Vec<usize> = (0..msgs.len()).collect();
    order.sort_by(|&x, &y| (msgs[x].first_ms, msgs[x].key).cmp(&(msgs[y].first_ms, msgs[y].key)));
    let mut clusters: Vec<Cluster<'_>> = Vec::new();
    // the clusters of each (threat, drill), oldest first: a message joins the newest one that is still in its window
    // and shares an area with it (the north and the south at the same time are two events)
    let mut by_kind: Vec<(ThreatKind, bool, Vec<usize>)> = Vec::new();
    for m in order {
        let (threat, drill, first_ms, key, over) = (msgs[m].threat, msgs[m].drill, msgs[m].first_ms, msgs[m].key, msgs[m].over);
        let areas = std::mem::take(&mut msgs[m].areas);
        let pos = match by_kind.iter().position(|(t, d, _)| *t == threat && *d == drill) {
            Some(p) => p,
            None => {
                by_kind.push((threat, drill, Vec::new()));
                by_kind.len() - 1
            }
        };
        let mut joined = None;
        for &ci in by_kind[pos].2.iter().rev() {
            if !warroom_core::feed::in_group_window(clusters[ci].first_ms, first_ms) {
                break; // older clusters start earlier still
            }
            if clusters[ci].over.is_some_and(|t| first_ms > t) {
                continue; // that event had ended before this message came: this one is a new event
            }
            let area_ids: Vec<i64> = areas.iter().copied().collect();
            if warroom_core::feed::areas_meet(&clusters[ci].areas, &area_ids) {
                joined = Some(ci);
                break;
            }
        }
        let ci = match joined {
            Some(ci) => ci,
            None => {
                clusters.push(Cluster { first_ms, key, cities: Vec::new(), areas: std::collections::BTreeSet::new(), over });
                by_kind[pos].2.push(clusters.len() - 1);
                clusters.len() - 1
            }
        };
        clusters[ci].areas.extend(areas);
        clusters[ci].over = later_end(clusters[ci].over, over);
        msgs[m].cluster = ci;
    }
    for (c, m) in active.iter().zip(of_city) {
        clusters[msgs[m].cluster].cities.push(c);
    }
    let mut events: Vec<Event<'_>> = clusters
        .into_iter()
        .map(|mut cl| {
            // The urgency is computed once per place, not on every comparison; the name only breaks
            // ties. Same order as `city_cmp`.
            let mut keyed: Vec<(Urgency, &ActiveCity)> = cl.cities.iter().map(|c| (urgency_of(c, now_ms), *c)).collect();
            // The most urgent place decides the event's rank; a place a rule matched is pinned first inside
            // the event only, so the lead place is the matched one.
            let urgent = keyed
                .iter()
                .min_by(|a, b| urgency_cmp(&a.0, &b.0).then_with(|| name_cmp(lang, city_name(a.1, lang), city_name(b.1, lang))))
                .map(|k| k.1)
                .expect("an event has a place");
            let by = |a: &(Urgency, &ActiveCity), b: &(Urgency, &ActiveCity)| {
                b.1.matched
                    .cmp(&a.1.matched)
                    .then_with(|| urgency_cmp(&a.0, &b.0))
                    .then_with(|| name_cmp(lang, city_name(a.1, lang), city_name(b.1, lang)))
            };
            // Only the first FRAME_IDS places are ever read in order (the row's place, the ids the map
            // frames); the open row and the card sort their own lists. So a large event is partitioned
            // (linear) and only that head is sorted.
            if keyed.len() > FRAME_IDS {
                keyed.select_nth_unstable_by(FRAME_IDS, by);
                keyed[..FRAME_IDS].sort_by(by);
            } else {
                keyed.sort_by(by);
            }
            cl.cities = keyed.into_iter().map(|(_, c)| c).collect();
            let top = urgent;
            Event {
                key: cl.key,
                urgent,
                state: top.state(now_ms),
                priority: top.priority,
                drill: top.is_drill,
                upgraded: cl.cities.iter().any(|c| c.upgraded_at_ms.is_some_and(|u| now_ms < u + UPGRADE_BADGE_MS)),
                cities: cl.cities,
            }
        })
        .collect();
    events.sort_by(|a, b| city_cmp(lang, now_ms, a.urgent, b.urgent).then_with(|| a.key.cmp(b.key)));
    events
}

/// Over only while both are over, at the later of the two ends.
fn later_end(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    Some(a?.max(b?))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Active plus stay nearby (both are live instructions), drills excluded.
    pub active: usize,
    pub early: usize,
    /// Cities in drill events.
    pub drill_cities: usize,
    /// The places in the active events that are still live (not yet cleared): what "1 active" stands for when
    /// one event covers a thousand places.
    pub active_places: usize,
}

pub fn counts(events: &[Event<'_>], nationwide: Option<&Nationwide>) -> Counts {
    let mut n = Counts::default();
    for e in events {
        if e.drill {
            n.drill_cities += e.cities.len();
            continue;
        }
        match e.state {
            CityState::Active | CityState::StayNearby => {
                n.active += 1;
                n.active_places += e.cities.iter().filter(|c| c.cleared_at_ms.is_none()).count();
            }
            CityState::Early => n.early += 1,
            CityState::EventOver => {}
        }
    }
    if let Some(nat) = nationwide {
        if nat.is_drill {
            n.drill_cities += 1;
        } else if nat.class == AlertClass::Preemptive {
            n.early += 1;
        } else {
            n.active += 1;
        }
    }
    n
}

/// "3 active · 1 early" pieces for the header: (active text, early text, drill text). Each is
/// empty when it has nothing to say; "No alerts" when all three are.
pub fn header_texts(lang: Lang, c: Counts) -> (String, String, String) {
    // "1 active" for one event in one place; "1 active · 2,431 places" when the events cover more places than that
    let active = if c.active > 0 && c.active_places > c.active {
        tr(lang, "header.active_places").replace("{n}", &c.active.to_string()).replace("{p}", &thousands(c.active_places))
    } else if c.active > 0 {
        tr(lang, "header.active_n").replace("{n}", &c.active.to_string())
    } else {
        String::new()
    };
    let early = if c.early > 0 { tr(lang, "header.early_n").replace("{n}", &c.early.to_string()) } else { String::new() };
    let drill =
        if c.drill_cities > 0 { tr(lang, "header.drill_n").replace("{n}", &c.drill_cities.to_string()) } else { String::new() };
    if active.is_empty() && early.is_empty() && drill.is_empty() {
        return (tr(lang, "header.none"), String::new(), String::new());
    }
    (active, early, drill)
}

fn city_name(c: &ActiveCity, lang: Lang) -> &str {
    if lang == Lang::He || c.en.is_empty() {
        &c.he
    } else {
        &c.en
    }
}

fn ids_of<'a>(cities: impl Iterator<Item = &'a ActiveCity>) -> String {
    cities.take(FRAME_IDS).map(|c| c.city_id.to_string()).collect::<Vec<_>>().join(",")
}

// ---------------------------------------------------------------- times and areas

/// Group id of places whose area code is not in the catalog. Always listed last.
pub const UNKNOWN_AREA: i64 = -2;

/// Left-to-right isolation (U+2066... U+2069): a time keeps its order inside Hebrew text.
pub fn iso(s: &str) -> String {
    format!("\u{2066}{s}\u{2069}")
}

/// A place's alert stamp, "08:41:07".
pub fn stamp_text(ms: i64) -> String {
    iso(&crate::clock(ms))
}

/// First to last stamp as "08:39\u{2013}08:41", one time when both fall in the same minute.
pub fn range_text(lo_ms: i64, hi_ms: i64) -> String {
    let (a, b) = (crate::clock_hm(lo_ms), crate::clock_hm(hi_ms));
    if a == b {
        iso(&a)
    } else {
        iso(&format!("{a}\u{2013}{b}"))
    }
}

/// 1420 -> "1,420".
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A time that came from a real alert. A row with no timestamp shows no time at all, never "00:00".
fn real_ms(ms: i64) -> bool {
    ms > 0
}

/// Area names in the UI language, from the catalog. A code that is not in the catalog is the
/// "Unknown area" group; the id is logged once.
pub struct AreaNames {
    names: HashMap<i64, String>,
    unknown: String,
}

impl AreaNames {
    pub fn new(cities: &CityIndex, lang: Lang) -> Self {
        Self {
            names: cities.areas().iter().map(|a| (a.code, a.display(lang).to_string())).collect(),
            unknown: tr(lang, "area.unknown"),
        }
    }

    /// Every catalog area's name in the UI language.
    pub fn all(&self) -> &HashMap<i64, String> {
        &self.names
    }

    /// The group id for an area code: the code, or `UNKNOWN_AREA`.
    pub fn norm(&self, code: i64, city_id: i64) -> i64 {
        if self.names.contains_key(&code) {
            return code;
        }
        static LOGGED: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();
        if let Ok(mut seen) = LOGGED.get_or_init(Default::default).lock() {
            if seen.insert(code) {
                eprintln!("warroom: area id {code} (city {city_id}) is not in the catalog; listed as unknown area");
            }
        }
        UNKNOWN_AREA
    }

    pub fn label(&self, area: i64) -> &str {
        self.names.get(&area).map(String::as_str).unwrap_or(&self.unknown)
    }
}

/// The real stamps among `lo` and `hi` as (first, last); `None` when neither is a real time.
fn real_span(lo: i64, hi: i64) -> Option<(i64, i64)> {
    match (real_ms(lo), real_ms(hi)) {
        (true, true) => Some((lo.min(hi), lo.max(hi))),
        (true, false) => Some((lo, lo)),
        (false, true) => Some((hi, hi)),
        (false, false) => None,
    }
}

/// The group's time as one string (HH:MM, LTR-isolated): "08:41" when every alert is in one minute,
/// "08:39\u{2013}08:41" when the group spans more than one minute (L). The second is the
/// "range" flag. Seconds are never shown here; the expanded list has them.
pub fn span_text(lo: i64, hi: i64) -> Option<(String, bool)> {
    let (a, b) = real_span(lo, hi)?;
    let text = range_text(a, b);
    Some((text, crate::clock_hm(a) != crate::clock_hm(b)))
}

/// The fields of a row that say when: (pre, time, spoken). One minute: "at " / "ב־", "08:41", "Alert at
/// 08:41". More than one minute (first and latest HH:MM differ): no pre, the range "08:39\u{2013}08:41",
/// "Alerts from 08:39 to 08:41". The time is LTR-isolated, never has seconds. All three are empty when
/// the group has no real time: no time is shown and the label skips it.
pub fn at_texts(lang: Lang, lo: i64, hi: i64) -> (String, String, String) {
    let Some((a, b)) = real_span(lo, hi) else { return (String::new(), String::new(), String::new()) };
    if crate::clock_hm(a) == crate::clock_hm(b) {
        let t = iso(&crate::clock_hm(a));
        return (tr(lang, "row.at_pre"), t.clone(), tr(lang, "card.when_at").replace("{t}", &t));
    }
    let (from, to) = (iso(&crate::clock_hm(a)), iso(&crate::clock_hm(b)));
    (String::new(), range_text(a, b), tr(lang, "row.range_a11y").replace("{a}", &from).replace("{b}", &to))
}

/// The "where" of a live row's line 2: the places themselves for one or two ("Ofakim \u{b7} Western Negev",
/// "Alpha, Beta \u{b7} Dan", "Alpha, Beta" across two areas), else the where-summary ("13 places \u{b7} 3 areas",
/// "9 places \u{b7} Dan", "Nationwide \u{b7} 1,420 places"). Never a list of areas: at 300 px two area names already overflow.
/// `places` is (name, area) in event order, lead first.
pub fn row_where(lang: Lang, names: &AreaNames, places: &[(&str, i64)], nationwide: bool) -> String {
    if nationwide {
        return where_text(lang, names, &[], places.len(), true);
    }
    let area_of = |i: usize| names.label(places[i].1);
    match places {
        [] => String::new(),
        [(n, _)] => format!("{n} \u{b7} {}", area_of(0)),
        [(a, x), (b, y)] if x == y => format!("{a}, {b} \u{b7} {}", area_of(0)),
        [(a, _), (b, _)] => format!("{a}, {b}"),
        many => {
            let mut areas: Vec<i64> = Vec::new();
            for (_, a) in many {
                if !areas.contains(a) {
                    areas.push(*a);
                }
            }
            where_text(lang, names, &areas, many.len(), false)
        }
    }
}

/// "+2" for the matched names a row does not show; LTR-isolated so it never reads "2+" in Hebrew. "" for none.
pub fn more_text(n: usize) -> String {
    if n == 0 {
        String::new()
    } else {
        iso(&format!("+{n}"))
    }
}

/// The spoken where of a row: the text, ", +N" for the matched names not shown, and for a matched place the phrase
/// "matches a rule" (the rule itself is never named).
pub fn where_spoken(lang: Lang, text: &str, more: usize, kind: i32) -> String {
    let mut out = text.to_string();
    if more > 0 {
        out.push_str(&format!(", +{more}"));
    }
    if kind == 2 {
        out.push_str(&format!(", {}", tr(lang, "pl.matched")));
    }
    out
}

/// Sidebar width the rows lay out in: 300 px below a 1240 px window, else 360 (`sidebar-w-min` / `sidebar-w`).
pub fn side_width(window_w: f32) -> f32 {
    if window_w < 1240.0 {
        300.0
    } else {
        360.0
    }
}

/// The sidebar width the window has right now (logical px).
pub fn window_side_width(ui: &AppWindow) -> f32 {
    side_width(ui.window().size().width as f32 / ui.window().scale_factor())
}

/// Room for the "where" text of a live row's line 2: the row minus its padding, marker, chevron, glyph and the
/// longest time ("14:19\u{2013}14:21"). needs it to decide whether a second matched name fits before "+N".
pub fn live_where_room(side_w: f32) -> f32 {
    side_w - 84.0 - 18.0 - 6.0 - 86.0
}

/// Room for an Earlier row's line 1 (no time on it): the row minus padding, check mark and chevron.
pub fn earlier_where_room(side_w: f32) -> f32 {
    side_w - 84.0
}

/// the matched names that lead a row, in `text` at 600, joined by " \u{b7} " (spaces both sides). Two names when
/// they fit `room` px at `size`, else one; "+N" counts the matched names not shown and never elides. The names are
/// measured in the semibold face they are drawn in.
pub fn matched_lead(matched: &[&str], room: f32, size: f32) -> (String, usize) {
    if matched.is_empty() {
        return (String::new(), 0);
    }
    let mut k = matched.len().min(2);
    loop {
        let text = matched[..k].join(" \u{b7} ");
        let more = matched.len() - k;
        let more_w = if more > 0 { 4.0 + text_width(&format!("+{more}"), size) } else { 0.0 };
        if k == 1 || text_width_w(&text, size, 600) + more_w <= room {
            return (text, more);
        }
        k -= 1;
    }
}

/// An Earlier group's places the way the pipeline marked them on arrival, re-evaluated with today's rules (the feed does
/// not keep per-place matches): the first enabled rule that covers the place decides, and only a rule that names
/// places marks it. Returns (matched, by_area).
pub fn earlier_match(rules: &[PriorityRule], threat: ThreatKind, city_id: i64, area: i64) -> (bool, bool) {
    let hit = rules.iter().find(|r| {
        r.enabled
            && !r.nationwide_only
            && (r.threat_kinds.is_empty() || r.threat_kinds.contains(&threat))
            && ((r.city_ids.is_empty() && r.area_codes.is_empty()) || r.city_ids.contains(&city_id) || r.area_codes.contains(&area))
    });
    match hit {
        Some(r) if !r.city_ids.is_empty() || !r.area_codes.is_empty() => (true, r.city_ids.is_empty()),
        _ => (false, false),
    }
}

/// An Earlier row leads with where: one or two places are named, one area is "{area} \u{b7} {n} places",
/// several are "{n} places \u{b7} {k} areas". A catalog area missing from the names shows the unknown-area label.
pub fn earlier_where(lang: Lang, names: &AreaNames, places: &[(&str, i64)], total: usize) -> String {
    let n = total.max(places.len());
    match places {
        [] => String::new(),
        _ if n <= 2 => places.iter().map(|(p, _)| *p).collect::<Vec<_>>().join(", "),
        many => {
            let mut areas: Vec<i64> = Vec::new();
            for (_, a) in many {
                if !areas.contains(a) {
                    areas.push(*a);
                }
            }
            match areas.as_slice() {
                [one] => tr(lang, "row.earlier_one").replace("{area}", names.label(*one)).replace("{n}", &thousands(n)),
                k => tr(lang, "card.where_many").replace("{n}", &thousands(n)).replace("{k}", &k.len().to_string()),
            }
        }
    }
}

/// The state word at the end of line 1: only Active and Stay near shelter have one.
fn state_word_for_row(lang: Lang, state: i32) -> String {
    match state {
        0 => tr(lang, "row.state0"),
        2 => tr(lang, "row.state2"),
        _ => String::new(),
    }
}

/// Rows of the Active list: one per event, then the nationwide overlay when it is up.
/// `fresh` marks rows that grow in (a new event after the first paint). A row is two lines (
/// 19.3): the top place, the count of the others and a state word; the threat and "at 08:41". Areas,
/// ranges and seconds are in the expanded list only.
#[cfg(test)]
pub fn active_rows(
    events: &[Event<'_>],
    nationwide: Option<&Nationwide>,
    lang: Lang,
    cities: &CityIndex,
    now_ms: i64,
    fresh: &dyn Fn(&str) -> bool,
) -> Vec<AlertRow> {
    let names = AreaNames { names: (1..=40).map(|a| (a, format!("Area {a}"))).collect(), unknown: "Unknown area".into() };
    active_rows_in(events, nationwide, lang, cities, &names, 360.0, now_ms, fresh)
}

#[allow(clippy::too_many_arguments)]
pub fn active_rows_in(
    events: &[Event<'_>],
    nationwide: Option<&Nationwide>,
    lang: Lang,
    cities: &CityIndex,
    names: &AreaNames,
    row_w: f32,
    now_ms: i64,
    fresh: &dyn Fn(&str) -> bool,
) -> Vec<AlertRow> {
    let mut rows = Vec::with_capacity(events.len() + 1);
    if let Some(nat) = nationwide {
        let state = if nat.class == AlertClass::Preemptive { 1 } else { 0 };
        let (at_pre, at_time, at_a11y) = at_texts(lang, nat.until_ms - NATIONWIDE_TTL_MS, 0);
        rows.push(AlertRow {
            id: "country".into(),
            key: "country".into(),
            ids: "country".into(),
            place: tr(lang, "popup.nationwide").into(),
            threat: card_headline(lang, state, nat.threat).into(),
            where_text: where_text(lang, names, &[], cities.cities().len(), true).into(),
            where_a11y: where_text(lang, names, &[], cities.cities().len(), true).into(),
            severity: nat.priority.rank() as i32,
            active: true,
            drill: nat.is_drill,
            state,
            kind: glyph_kind(nat.threat),
            multi: true,
            state_word: state_word_for_row(lang, state).into(),
            at_pre: at_pre.into(),
            at_time: at_time.into(),
            at_a11y: at_a11y.into(),
            fresh: fresh("country"),
            rule_matched: false,
            ..AlertRow::default()
        });
    }
    let mut threats: Vec<((ThreatKind, i32), SharedString)> = Vec::new();
    for e in events {
        let Some(head) = e.cities.first() else { continue };
        let state = state_num(e.state);
        // line 1 is the kicker: the threat word, or the state word for early warning / event over
        let threat = match threats.iter().find(|(k, _)| *k == (head.threat, state)) {
            Some((_, text)) => text.clone(),
            None => {
                let text: SharedString = card_headline(lang, state, head.threat).into();
                threats.push(((head.threat, state), text.clone()));
                text
            }
        };
        // a place cleared inside a live event stays for its hold (`CLEAR_HOLD_MS`) but after the live ones, and never leads as a match
        let mut in_event: Vec<(&str, i64, bool)> = e.cities.iter().map(|c| (city_name(c, lang), names.norm(c.area, c.city_id), state_num(c.state(now_ms)) == 3)).collect();
        in_event.sort_by_key(|x| x.2);
        let in_event: Vec<(&str, i64)> = in_event.into_iter().map(|(n, a, _)| (n, a)).collect();
        // places a rule named (place mode) lead the where-text at 600; else the places or the count form
        let matched: Vec<&str> = e.cities.iter().filter(|c| c.matched && !c.matched_by_area && state_num(c.state(now_ms)) != 3).map(|c| city_name(c, lang)).collect();
        let mut full_where = String::new();
        let (where_t, more, kind) = if matched.is_empty() {
            // An event that is over reads the way its Earlier row will ("Dan \u{b7} 3 places"), so the row does not
            // change its words when the hold ends and it moves down.
            let w = if state == 3 { earlier_where(lang, names, &in_event, in_event.len()) } else { row_where(lang, names, &in_event, false) };
            // Two places that do not fit the line (300 px sidebar) lead with the first and "+1", never an ellipsis
            // ("Givatayim, Ramat Gan - West..." became "Givatayim +1" at 527d215 for matched names; same for unmatched).
            if in_event.len() == 2 && text_width_w(&w, 13.0, 400) > live_where_room(row_w) {
                full_where = w.clone();
                (in_event[0].0.to_string(), 1, 1)
            } else {
                (w, 0, if in_event.len() <= 2 { 1 } else { 0 })
            }
        } else {
            let (text, more) = matched_lead(&matched, live_where_room(row_w), 14.0);
            (text, more, 2)
        };
        let lo = e.cities.iter().map(|c| c.anchor_ms).filter(|m| real_ms(*m)).min().unwrap_or(0);
        let hi = e.cities.iter().map(|c| c.anchor_ms).max().unwrap_or(0);
        let (at_pre, at_time, at_a11y) = at_texts(lang, lo, hi);
        rows.push(AlertRow {
            id: e.key.into(),
            key: e.key.into(),
            ids: ids_of(e.cities.iter().copied()).into(),
            place: city_name(head, lang).into(),
            threat,
            severity: e.priority.rank() as i32,
            active: state <= 2,
            drill: e.drill,
            state,
            kind: glyph_kind(head.threat),
            badge: if e.upgraded { tr(lang, "state.upgraded").into() } else { SharedString::default() },
            multi: e.cities.len() > 1,
            where_a11y: if kind == 1 && more > 0 { full_where.into() } else { where_spoken(lang, &where_t, more, kind).into() },
            where_text: where_t.into(),
            where_more: more_text(more).into(),
            where_kind: kind,
            state_word: state_word_for_row(lang, state).into(),
            at_pre: at_pre.into(),
            at_time: at_time.into(),
            at_a11y: at_a11y.into(),
            fresh: fresh(e.key),
            // Emphasis only. A place a rule named, or an area a rule named, counts. Order is unchanged.
            rule_matched: e.cities.iter().any(|c| c.matched),
            ..AlertRow::default()
        });
    }
    rows
}

// ---------------------------------------------------------------- place list

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceIn<'a> {
    pub id: i64,
    pub name: Cow<'a, str>,
    /// An area code of the catalog, or `UNKNOWN_AREA`.
    pub area: i64,
    /// 0 active · 1 early · 2 stay nearby · 3 event over
    pub state: i32,
    pub priority: AlertPriority,
    /// The alert's anchor: the time the list shows for this place.
    pub stamp_ms: i64,
    /// Catalog shelter time. Only the card's shelter line reads it, never a sort.
    pub countdown_s: i64,
    pub drill: bool,
    /// A rule that names places matched this place (sorted first, its area opens).
    pub matched: bool,
    /// ... by an area-mode rule: the area is marked, the place itself is not emphasised.
    pub by_area: bool,
}

/// for places.
pub fn place_cmp(lang: Lang, a: &PlaceIn<'_>, b: &PlaceIn<'_>) -> Ordering {
    let key = |p: &PlaceIn<'_>| Urgency { state: p.state, priority: p.priority, stamp_ms: p.stamp_ms };
    // Event over (state 3) is the last class, so a place cleared inside a live event goes after every live
    // place, matched or not; then matched first, then the state, priority, stamp order
    (a.state == 3).cmp(&(b.state == 3)).then_with(|| b.matched.cmp(&a.matched)).then_with(|| urgency_cmp(&key(a), &key(b))).then_with(|| name_cmp(lang, &a.name, &b.name))
}

pub fn sort_places(places: &mut [PlaceIn<'_>], lang: Lang) {
    places.sort_by(|a, b| place_cmp(lang, a, b));
}

pub fn places_of_cities<'a>(
    cities: impl Iterator<Item = &'a ActiveCity>,
    now_ms: i64,
    lang: Lang,
    names: &AreaNames,
) -> Vec<PlaceIn<'a>> {
    cities
        .map(|c| PlaceIn {
            id: c.city_id,
            name: Cow::Borrowed(city_name(c, lang)),
            area: names.norm(c.area, c.city_id),
            state: state_num(c.state(now_ms)),
            priority: c.priority,
            stamp_ms: c.anchor_ms,
            countdown_s: c.countdown_s,
            drill: c.is_drill,
            matched: c.matched && state_num(c.state(now_ms)) != 3,
            by_area: c.matched_by_area,
        })
        .collect()
}

/// The places of the row whose id is `key`: a live event on the board, the nationwide
/// overlay, or an Earlier group. `None` when it is gone altogether.
/// The flag says the list is the nationwide one (area summaries only).
pub fn places_for_key<'a>(
    key: &str,
    events: &[Event<'a>],
    nationwide: Option<&Nationwide>,
    feed: &'a [FeedGroup],
    cities: &'a CityIndex,
    names: &AreaNames,
    now_ms: i64,
    lang: Lang,
) -> Option<(Vec<PlaceIn<'a>>, bool)> {
    if key == "country" {
        if let Some(nat) = nationwide {
            return Some((places_of_nationwide(nat, cities, names, now_ms, lang), true));
        }
    }
    // A live row is an event: every alert message of its cluster, not only the first (the row's key).
    if let Some(ev) = events.iter().find(|e| e.key == key) {
        return Some((places_of_cities(ev.cities.iter().copied(), now_ms, lang, names), false));
    }
    feed.iter().find(|g| g.id == key).map(|g| (places_of_group(g, cities, names, lang), false))
}

/// The places of an Earlier event: all event over. The catalog has no per-place alert time for
/// them, so each shows the time the event began.
pub fn places_of_group<'a>(group: &FeedGroup, cities: &'a CityIndex, names: &AreaNames, lang: Lang) -> Vec<PlaceIn<'a>> {
    group
        .names_he
        .iter()
        .filter_map(|n| cities.by_hebrew(n))
        .map(|c| PlaceIn {
            id: c.id,
            name: Cow::Borrowed(c.display(lang)),
            area: names.norm(c.area, c.id),
            state: 3,
            priority: group.priority,
            stamp_ms: group.first_ms,
            countdown_s: c.countdown,
            drill: false,
            matched: false,
            by_area: false,
        })
        .collect()
}

/// Every place of the nationwide overlay, from the catalog.
pub fn places_of_nationwide<'a>(
    nat: &Nationwide,
    cities: &'a CityIndex,
    names: &AreaNames,
    now_ms: i64,
    lang: Lang,
) -> Vec<PlaceIn<'a>> {
    let began = nat.until_ms - NATIONWIDE_TTL_MS;
    let early = nat.class == AlertClass::Preemptive;
    cities
        .cities()
        .iter()
        .map(|c| {
            let left = c.countdown.max(0) * 1000 - (now_ms - began);
            PlaceIn {
                id: c.id,
                name: Cow::Borrowed(c.display(lang)),
                area: names.norm(c.area, c.id),
                state: if early { 1 } else if left > 0 { 0 } else { 2 },
                priority: nat.priority,
                stamp_ms: began,
                countdown_s: c.countdown,
                drill: nat.is_drill,
                matched: false,
                by_area: false,
            }
        })
        .collect()
}

/// What the user chose in the list of the open row. Reset whenever a row is opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListOpts {
    /// `Some(-1)`: the whole list (or every area); `Some(area)`: every place of that area.
    pub show_all: Option<i64>,
    /// Summary mode only: the area whose places are open.
    pub open_area: Option<i64>,
    /// Row list only: the areas the user opened or folded by hand.
    pub folds: Vec<AreaFold>,
}

/// One area header the user clicked: the state they chose and how many rule-matched places the area had then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AreaFold {
    pub area: i64,
    pub open: bool,
    pub matches: usize,
}

impl ListOpts {
    /// The user clicked the header of `area` while it was `open_now`. `matches` is the area's matched-place count
    /// now: a fold of a matched area is remembered with it and gives way when the count goes up.
    pub fn set_area(&mut self, area: i64, open_now: bool, matches: usize) {
        self.folds.retain(|f| f.area != area);
        self.folds.push(AreaFold { area, open: !open_now, matches });
    }
}

fn line(kind: i32, id: i64, label: String, state: i32, drill: bool, time: String, count: usize) -> PlaceLine {
    PlaceLine {
        kind,
        id: id as i32,
        label: label.into(),
        state,
        drill,
        time: time.into(),
        count: count as i32,
        fresh: false,
        matched: false,
        tip: Default::default(),
        open: true,
        y: 0,
        h: LINE_H,
        name: Default::default(),
        sub: Default::default(),
        matches: 0,
    }
}

fn range_of(places: &[&PlaceIn<'_>]) -> String {
    let lo = places.iter().map(|p| p.stamp_ms).min().unwrap_or(0);
    let hi = places.iter().map(|p| p.stamp_ms).max().unwrap_or(0);
    range_text(lo, hi)
}

/// The flat list under an open row, already grouped, sorted and capped.
///
/// Every place sits under the header of its area ("{area} · {n} places", the area's range at the end edge),
/// also a place alone in its area and also when the event has one area. Areas follow the order (an area
/// takes the key of its top place; the unknown area is last).
///
/// Cap: 12 PLACE lines in total. Headers, "N more in this area" and "Show all" lines are not counted, and a
/// collapsed area counts as its header only. When the fully open list would pass the cap, areas start collapsed,
/// except (a) an area with a rule-matched place, (b) the area of the event's top place and (c) a one-place
/// area; the user's flips are in `opts.fold`. A matched place is never cut by the cap. An open area the cap
/// cuts ends with "N more in this area".
///
/// Nationwide events and events of more than `SUMMARY_ABOVE` places keep the area summaries and carry no
/// per-area headers; an area with a matched place opens there too.
///
/// A rule-matched place is pinned first inside its area (`place_cmp`); the line carries `matched`, `chip` and
/// `tip` so the emphasis is styled in the view only (tokens), never decided here.
pub fn place_lines(places: &[PlaceIn<'_>], names: &AreaNames, lang: Lang, nationwide: bool, opts: ListOpts) -> Vec<PlaceLine> {
    let mut out = build_lines(places, names, lang, nationwide, opts);
    // positions (px): an area header is 32 tall with an 8 px gap above it (4 px for the first); other lines are 28
    let mut y = 0;
    let mut first = true;
    for l in &mut out {
        if l.kind == 6 {
            y += if first { FIRST_GAP } else { HEADER_GAP };
            first = false;
        }
        l.y = y;
        l.h = if l.kind == 6 { HEADER_H } else { LINE_H };
        y += l.h;
    }
    out
}

/// Height of a place line and of an area header, in px.
pub const LINE_H: i32 = 28;
/// Mirrors of the Tokens `area-head-h` and `area-gap` (a source-level test keeps them equal).
pub const HEADER_H: i32 = 32;
pub const HEADER_GAP: i32 = 8;
pub const FIRST_GAP: i32 = 4;

fn build_lines(places: &[PlaceIn<'_>], names: &AreaNames, lang: Lang, nationwide: bool, opts: ListOpts) -> Vec<PlaceLine> {
    let mut sorted: Vec<&PlaceIn<'_>> = places.iter().collect();
    sorted.sort_by(|a, b| place_cmp(lang, a, b));
    // Areas in the order of their top place; the unknown area last.
    let mut order: Vec<i64> = Vec::new();
    let mut groups: HashMap<i64, Vec<&PlaceIn<'_>>> = HashMap::new();
    for p in &sorted {
        if !groups.contains_key(&p.area) {
            order.push(p.area);
        }
        groups.entry(p.area).or_default().push(p);
    }
    order.sort_by_key(|a| *a == UNKNOWN_AREA);
    let n = places.len();
    let summary_mode = nationwide || n > SUMMARY_ABOVE;
    let fewer = || line(3, -1, tr(lang, "pl.fewer"), 0, false, String::new(), 0);
    let mut out: Vec<PlaceLine> = Vec::new();
    // a place the operator's own rule names (by place, not by area) is emphasised
    let pinned = |p: &PlaceIn<'_>| p.matched && !p.by_area;
    let place_line = |p: &PlaceIn<'_>| {
        let mut l = line(0, p.id, p.name.to_string(), p.state, p.drill, stamp_text(p.stamp_ms), 0);
        if pinned(p) {
            // bold only (no chip, bar or tint); the accessible name appends "matches a rule", never the rule
            l.matched = true;
            l.tip = tr(lang, "pl.matched").into();
        }
        l
    };
    let summary = |a: i64| {
        let g = &groups[&a];
        line(2, a, names.label(a).to_string(), g[0].state, g[0].drill, range_of(g), g.len())
    };

    if summary_mode {
        let all_areas = opts.show_all == Some(-1);
        let shown = if all_areas { order.len() } else { order.len().min(CAP_PLACES) };
        for &a in &order[..shown] {
            out.push(summary(a));
            // open by the user, or by itself when a rule matched one of its places
            if opts.open_area == Some(a) || groups[&a].iter().any(|p| p.matched) {
                let g = &groups[&a];
                let scoped_all = opts.show_all == Some(a);
                let take = if scoped_all { g.len() } else { g.len().min(CAP_PLACES) };
                out.extend(g[..take].iter().map(|p| place_line(p)));
                if g.len() > CAP_PLACES {
                    let label = if scoped_all {
                        tr(lang, "pl.fewer")
                    } else {
                        tr(lang, "pl.all").replace("{n}", &g.len().to_string())
                    };
                    out.push(line(3, a, label, 0, false, String::new(), 0));
                }
            }
        }
        if order.len() > CAP_PLACES {
            out.push(if all_areas {
                fewer()
            } else {
                line(3, -1, tr(lang, "pl.allAreas").replace("{n}", &order.len().to_string()), 0, false, String::new(), 0)
            });
        }
        return out;
    }

    let show_all = opts.show_all == Some(-1);
    let collapsible = !show_all && n > CAP_PLACES;
    let top_area = sorted.first().map(|p| p.area);
    let mut used = 0usize;
    for &a in &order {
        let g = &groups[&a];
        let matches = g.iter().filter(|p| p.matched).count();
        // default: past the cap everything but a matched area, the top place's area and a one-place area starts folded
        let default_open = show_all || !collapsible || matches > 0 || Some(a) == top_area || g.len() == 1;
        let open = match opts.folds.iter().find(|f| f.area == a) {
            // the user's choice; a folded matched area opens again when a new match arrives (count went up)
            Some(f) if !f.open && matches > f.matches => true,
            Some(f) => f.open,
            None => default_open,
        };
        let count = if g.len() == 1 { tr(lang, "pl.place1") } else { tr(lang, "pl.places").replace("{n}", &g.len().to_string()) };
        let name = names.label(a).to_string();
        let mut head = line(6, a, format!("{name} \u{b7} {count}"), g[0].state, g[0].drill, range_of(g), g.len());
        head.open = open;
        head.name = name.into();
        head.sub = count.into();
        head.matches = matches as i32;
        out.push(head);
        if !open {
            continue;
        }
        // matched places are never cut: they are taken first and the cap fills around them
        let must = g.iter().filter(|p| pinned(p)).count();
        let mut room = if show_all { usize::MAX } else { CAP_PLACES.saturating_sub(used).saturating_sub(must) };
        let mut shown = 0usize;
        for p in g {
            if pinned(p) {
                out.push(place_line(p));
                shown += 1;
            } else if room > 0 {
                out.push(place_line(p));
                room = room.saturating_sub(1);
                shown += 1;
            }
        }
        used += shown;
        if shown < g.len() {
            let rest = g.len() - shown;
            out.push(line(5, a, tr(lang, "pl.area_more").replace("{n}", &rest.to_string()), 0, false, String::new(), rest));
        }
    }
    if n > CAP_PLACES {
        out.push(if show_all {
            fewer()
        } else {
            line(3, -1, tr(lang, "pl.all").replace("{n}", &n.to_string()), 0, false, String::new(), 0)
        });
    }
    out
}

/// Marks lines for places that were not in the list the last time it was built.
pub fn mark_fresh(lines: &mut [PlaceLine], seen: &mut HashSet<i64>, first_build: bool) {
    for l in lines.iter_mut().filter(|l| l.kind == 0) {
        let new = seen.insert(l.id as i64);
        l.fresh = new && !first_build;
    }
}

// ---------------------------------------------------------------- the card

/// What the card shows about its places: the facts the shelter line and the "when" line need, the place list
/// (plain names, matched first) and the where-summary that opens the sidebar row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardOthers {
    /// The top place by `place_cmp` (the shelter line reads its countdown).
    pub place: String,
    /// The list: the names that fit, in `place_cmp` order.
    pub names: Vec<CardName>,
    /// "+9 more" / "ועוד 9" when some places are not named; "" otherwise.
    pub tail: String,
    /// How many text lines the names + tail take (1 or 2): the list's height is lines x 20 px.
    pub lines: usize,
    /// How many places the list does not name.
    pub hidden: usize,
    /// "13 places \u{b7} 3 areas": the control that opens the row; "" for 1-2 places in one area.
    pub where_text: String,
    pub top: Option<TopPlace>,
}

/// One name of the card's place list. A rule match is `text` at 600, the rest `text-2` at 400.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardName {
    pub text: String,
    pub matched: bool,
    /// A place cleared inside a live event (state 3): drawn in the ended style (text-3, regular) like the expanded list, and never as a match.
    pub ended: bool,
}

/// The facts the shelter line and the "when" line need about the top place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopPlace {
    pub id: i64,
    pub state: i32,
    pub drill: bool,
    pub countdown_s: i64,
    pub stamp_ms: i64,
    /// First and last real stamp over every place of the event (0 when none): the "when" range.
    pub first_ms: i64,
    pub last_ms: i64,
}

/// Area names that start with the article "ה" and drop it after "ב" ("בשפלה"). An allowlist: any other name
/// keeps its ה ("הרצליה" -> "בהרצליה"). Extend it when the catalog adds such a name.
pub const HE_DROP_ARTICLE: [&str; 4] = ["המפרץ", "הכרמל", "השפלה", "העמקים"];

/// "ב" before an area name ("ב־" with a maqaf before a name that does not start with a Hebrew letter).
/// `and` adds the conjunction vav ("וב..."). English reads "in X" and "and X" from the templates.
#[cfg_attr(not(test), allow(dead_code))] // kept for the expanded list's a11y and future copy
fn he_in(name: &str, and: bool) -> String {
    let vav = if and { "ו" } else { "" };
    let hebrew = name.chars().next().is_some_and(|c| ('\u{5d0}'..='\u{5ea}').contains(&c));
    if !hebrew {
        return format!("{vav}ב\u{5be}{name}");
    }
    let rest = if HE_DROP_ARTICLE.contains(&name) { name.strip_prefix('ה').unwrap_or(name) } else { name };
    format!("{vav}ב{rest}")
}

/// card place list: at most this many names...
pub const CARD_NAMES_MAX: usize = 6;
/// ... and at most this many text lines (line height 20 px, 40 px cap).
pub const CARD_LINES_MAX: usize = 2;
/// Card text column: `card-w` 440 minus 2 x `s5` 24 (tokens.slint). A narrower column is a parameter so a test can
/// check the 300 px case.
pub const CARD_TEXT_W: f32 = 392.0;
/// `t-card-places`: 15 px, line height 20.
pub const CARD_PLACES_PX: f32 = 15.0;

/// Width of `s` in px at `size` in IBM Plex Sans Hebrew medium: the sum of the bundled font's own advances (see
/// `fontw`), plus 1 px for rounding. Slint cannot be asked for a width before it lays out, and the card's list must know
/// where line 2 ends to place the "+N" tail, so Rust measures. No percentage margin: the sum is exact for Hebrew and an
/// upper bound for kerned Latin.
pub fn text_width(s: &str, size: f32) -> f32 {
    text_width_w(s, size, 500)
}

/// `text_width` in the weight the text is drawn in (400 regular, 500 medium, 600 semibold).
pub fn text_width_w(s: &str, size: f32, weight: u16) -> f32 {
    crate::fontw::width(s, size, weight) + 1.0
}

/// The where-summary: "13 places \u{b7} 3 areas" (the control that opens the row), "9 places \u{b7} Dan" when every place is in
/// one area, "Nationwide \u{b7} 1,420 places". Empty for no places.
pub fn where_text(lang: Lang, names: &AreaNames, areas: &[i64], total: usize, nationwide: bool) -> String {
    if nationwide {
        return tr(lang, "card.aff_nat").replace("{n}", &thousands(total));
    }
    match areas {
        [] => String::new(),
        [one] if total == 1 => tr(lang, "card.where_one1").replace("{area}", names.label(*one)),
        [one] => tr(lang, "card.where_one").replace("{n}", &thousands(total)).replace("{area}", names.label(*one)),
        many => tr(lang, "card.where_many").replace("{n}", &thousands(total)).replace("{k}", &many.len().to_string()),
    }
}

/// The names of the list and its tail. Order is `place_cmp` (a rule-matched place first, then state, priority, newest).
/// Up to `CARD_NAMES_MAX` names, fewer when `CARD_LINES_MAX` lines of `width` px fill first; then the tail
/// ("+N more" / "ועוד N"), which is never cut: if it does not fit it takes the place of the last name.
/// Names wrap whole (an item is "name \u{b7}"), a name wider than the column takes its own line and elides.
pub fn card_list(lang: Lang, sorted: &[&PlaceIn<'_>], total: usize, width: f32) -> (Vec<CardName>, String, usize) {
    if total == 0 {
        return (Vec::new(), String::new(), 0);
    }
    let gap = 4.0;
    let item_w = |text: &str, weight: u16| text_width_w(text, CARD_PLACES_PX, weight).min(width);
    // How many lines `names` (each "name \u{b7}" except a last one with no tail) plus the tail take; None when over the cap.
    let lines_for = |n: usize, tail: Option<&str>| -> Option<usize> {
        let (mut line, mut x) = (1usize, 0.0f32);
        let mut put = |w: f32| {
            if x > 0.0 && x + gap + w > width {
                line += 1;
                x = w;
            } else {
                x += if x > 0.0 { gap + w } else { w };
            }
        };
        for (i, p) in sorted[..n].iter().enumerate() {
            let last = i + 1 == n && tail.is_none();
            put(item_w(&if last { p.name.to_string() } else { format!("{} \u{b7}", p.name) }, if p.matched && p.state != 3 { 600 } else { 400 }));
        }
        if let Some(t) = tail {
            put(item_w(t, 400));
        }
        (line <= CARD_LINES_MAX).then_some(line)
    };
    let tail_for = |n: usize| tr(lang, "card.names_tail").replace("{n}", &thousands(total - n));
    let mut n = CARD_NAMES_MAX.min(sorted.len());
    // grow-only first: the longest prefix that fits in the cap (without a tail when it is everything)
    let mut best = 0;
    for k in 1..=n {
        let tail = (k < total).then(|| tail_for(k));
        if lines_for(k, tail.as_deref()).is_some() {
            best = k;
        } else {
            break;
        }
    }
    n = best.max(1);
    let tail = (n < total).then(|| tail_for(n));
    let lines = lines_for(n, tail.as_deref()).unwrap_or(CARD_LINES_MAX);
    let names = sorted[..n].iter().map(|p| CardName { text: p.name.to_string(), matched: p.matched && p.state != 3, ended: p.state == 3 }).collect();
    (names, tail.unwrap_or_default(), lines)
}

pub fn card_others(places: &[PlaceIn<'_>], names: &AreaNames, lang: Lang, nationwide: bool) -> CardOthers {
    card_others_in(places, names, lang, nationwide, CARD_TEXT_W)
}

pub fn card_others_in(places: &[PlaceIn<'_>], names: &AreaNames, lang: Lang, nationwide: bool, width: f32) -> CardOthers {
    if places.is_empty() {
        return CardOthers::default();
    }
    // The card is rebuilt on every board change and an event can be the whole country: only the first
    // CARD_NAMES_MAX + 1 places are ordered (select, then sort that prefix).
    let mut refs: Vec<&PlaceIn<'_>> = places.iter().collect();
    let k = (CARD_NAMES_MAX + 1).min(refs.len());
    if refs.len() > k {
        refs.select_nth_unstable_by(k - 1, |a, b| place_cmp(lang, a, b));
        refs.truncate(k);
    }
    refs.sort_by(|a, b| place_cmp(lang, a, b));
    let top = refs[0];
    let (list, tail, lines) = if nationwide { (Vec::new(), String::new(), 0) } else { card_list(lang, &refs, places.len(), width) };
    let hidden = if nationwide { places.len() } else { places.len() - list.len() };
    let area_list: Vec<i64> = places.iter().map(|p| p.area).collect::<HashSet<_>>().into_iter().collect();
    let k_areas = area_list.len();
    // the control shows when some places are not named, there are 2+ areas, or it is nationwide
    let show = nationwide || hidden > 0 || k_areas >= 2;
    CardOthers {
        place: top.name.to_string(),
        names: list,
        tail,
        lines,
        hidden,
        where_text: if show { where_text(lang, names, &area_list, places.len(), nationwide) } else { String::new() },
        top: Some(TopPlace {
            id: top.id,
            state: top.state,
            drill: top.drill,
            countdown_s: top.countdown_s,
            stamp_ms: top.stamp_ms,
            first_ms: places.iter().map(|p| p.stamp_ms).filter(|m| real_ms(*m)).min().unwrap_or(0),
            last_ms: places.iter().map(|p| p.stamp_ms).filter(|m| real_ms(*m)).max().unwrap_or(0),
        }),
    }
}

/// The card headline: the threat word for Active and Stay near shelter, the state word for early warning and
/// event over. Never a place. It wraps and is never elided.
pub fn card_headline(lang: Lang, state: i32, threat: ThreatKind) -> String {
    match state {
        1 => tr(lang, "threat.earlyWarning"),
        3 => tr(lang, "threat.allClear"),
        _ => tr(lang, threat.i18n_key()),
    }
}

/// The threat a card speaks about. An early-warning card whose top place has since been upgraded
/// (Active, or Stay near shelter after it) names the threat the place carries now, never "Early
/// warning" over a shelter instruction; every other card keeps the threat of its own alert.
pub fn card_threat(alert: ThreatKind, state: i32, on_board: Option<ThreatKind>) -> ThreatKind {
    match (alert, state, on_board) {
        (ThreatKind::EarlyWarning, 0 | 2, Some(now)) if now != ThreatKind::EarlyWarning => now,
        _ => alert,
    }
}

/// What to do, in Pikud HaOref's words; states 1 to 3 read the phase lines.
pub fn card_todo(lang: Lang, state: i32, threat: ThreatKind) -> String {
    match state {
        1 => tr(lang, "card.early_phase"),
        2 => tr(lang, "card.aged_phase"),
        3 => tr(lang, "card.clear_phase"),
        _ => tr(
            lang,
            match threat {
                ThreatKind::TerrorInfiltration => "card.todo_building",
                ThreatKind::NonConventional => "card.todo_sealed",
                _ => "card.todo_shelter",
            },
        ),
    }
}

/// "Alert at 08:41 \u{b7} 2 min ago", or "Alerts 08:39\u{2013}08:41 \u{b7} 2 min ago" when the group spans more
/// than one minute (the age counts from the last alert). "just now" under a minute; the age is dropped after 60 minutes.
/// Empty when the alert has no real time. Only changes at minute marks.
pub fn card_when(lang: Lang, first_ms: i64, last_ms: i64, now_ms: i64) -> (String, String) {
    let Some((lo, hi)) = real_span(first_ms, last_ms) else { return (String::new(), String::new()) };
    let (at, spoken) = match span_text(lo, hi) {
        Some((t, true)) => (
            tr(lang, "card.when_range").replace("{t}", &t),
            tr(lang, "row.range_a11y").replace("{a}", &iso(&crate::clock_hm(lo))).replace("{b}", &iso(&crate::clock_hm(hi))),
        ),
        _ => {
            let t = iso(&crate::clock_hm(lo));
            (tr(lang, "card.when_at").replace("{t}", &t), tr(lang, "card.when_at").replace("{t}", &t))
        }
    };
    let mins = (now_ms - hi).max(0) / 60_000;
    let (age, age_spoken) = match mins {
        0 => (tr(lang, "card.ago_now"), tr(lang, "card.ago_now")),
        1 => (tr(lang, "card.ago_min").replace("{n}", "1"), tr(lang, "card.ago_min1_spoken")),
        2..=60 => (tr(lang, "card.ago_min").replace("{n}", &mins.to_string()), tr(lang, "card.ago_min_spoken").replace("{n}", &mins.to_string())),
        _ => return (at, spoken),
    };
    (format!("{at} \u{b7} {age}"), format!("{spoken}, {age_spoken}"))
}

/// "Alert at 08:41:07" for Details; empty without a real time.
pub fn card_stamp_full(lang: Lang, stamp_ms: i64) -> String {
    if !real_ms(stamp_ms) {
        return String::new();
    }
    tr(lang, "card.when_at").replace("{t}", &stamp_text(stamp_ms))
}

/// "1/3" (LTR) for the compact pager.
pub fn pager_short(index: usize, count: usize) -> String {
    iso(&format!("{}/{}", index + 1, count))
}

/// "1:30" for the card's shelter line.
fn mmss(secs: i64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The only countdown left in the app: rockets and missiles, the top place active, not
/// a drill, and the catalog shelter time still running. Empty when it does not apply; it is never
/// "0:00".
pub fn shelter_line(lang: Lang, rockets: bool, top: Option<TopPlace>, now_ms: i64) -> String {
    let Some(t) = top else { return String::new() };
    if !rockets || t.state != 0 || t.drill {
        return String::new();
    }
    let word = if t.countdown_s <= 0 {
        if now_ms - t.stamp_ms >= 30_000 {
            return String::new();
        }
        tr(lang, "popup.immediate")
    } else {
        let left_ms = t.stamp_ms + t.countdown_s * 1000 - now_ms;
        if left_ms <= 0 {
            return String::new();
        }
        iso(&mmss((left_ms + 999) / 1000))
    };
    tr(lang, "card.shelter_line").replace("{t}", &word)
}

// ---------------------------------------------------------------- Earlier rows

pub fn feed_rows(
    groups: &[&FeedGroup],
    lang: Lang,
    cities: &CityIndex,
    names: &AreaNames,
    rules: &[PriorityRule],
    row_w: f32,
    fresh: &dyn Fn(&str) -> bool,
) -> Vec<AlertRow> {
    groups
        .iter()
        .map(|g| {
            let mut places = places_of_group(g, cities, names, lang);
            for p in places.iter_mut() {
                (p.matched, p.by_area) = earlier_match(rules, g.threat, p.id, p.area);
            }
            sort_places(&mut places, lang);
            let fallback = if lang == Lang::He || g.names_en.is_empty() { g.names_he.first() } else { g.names_en.first() };
            let place = if g.is_nationwide {
                tr(lang, "popup.nationwide")
            } else {
                match places.first() {
                    Some(p) => p.name.to_string(),
                    None => fallback.cloned().unwrap_or_default(),
                }
            };
            let total = if g.is_nationwide { 0 } else { places.len().max(g.names_he.len()) };
            let in_group: Vec<(&str, i64)> = places.iter().map(|p| (&*p.name, p.area)).collect();
            let matched: Vec<&str> = places.iter().filter(|p| p.matched && !p.by_area).map(|p| &*p.name).collect();
            let (where_t, more, kind) = if g.is_nationwide {
                (tr(lang, "popup.nationwide"), 0, 0)
            } else if !matched.is_empty() {
                let (text, more) = matched_lead(&matched, earlier_where_room(row_w), 16.0);
                (text, more, 2)
            } else if in_group.is_empty() {
                (place.clone(), 0, 0)
            } else {
                (earlier_where(lang, names, &in_group, total), 0, 0)
            };
            let ids = if g.is_nationwide {
                "country".to_string()
            } else {
                places.iter().take(FRAME_IDS).map(|p| p.id.to_string()).collect::<Vec<_>>().join(",")
            };
            let (at_pre, at_time, at_a11y) = at_texts(lang, g.first_ms, g.last_ms);
            AlertRow {
                id: g.id.as_str().into(),
                key: g.id.as_str().into(),
                ids: ids.into(),
                place: place.into(),
                threat: tr(lang, if g.threat == ThreatKind::AllClear { "threat.allClear" } else { g.threat.i18n_key() }).into(),
                severity: 4,
                active: false,
                drill: false,
                state: 3,
                kind: glyph_kind(g.threat),
                multi: places.len() > 1,
                where_a11y: where_spoken(lang, &where_t, more, kind).into(),
                where_text: where_t.into(),
                where_more: more_text(more).into(),
                where_kind: kind,
                where_first: true,
                at_pre: at_pre.into(),
                at_time: at_time.into(),
                at_a11y: at_a11y.into(),
                fresh: fresh(&g.id),
                rule_matched: places.iter().any(|p| p.matched),
                ..AlertRow::default()
            }
        })
        .collect()
}

// ---------------------------------------------------------------- UI-side state

/// What the sidebar remembers between ticks: the one open row, the highlighted place, and what
/// has already been painted (so only new rows grow in).
pub struct SideUi {
    pub open: Option<String>,
    pub opts: ListOpts,
    pub highlighted: i64,
    pub seen: HashSet<i64>,
    built_for: Option<String>,
    pub lines: RowSync<PlaceLine>,
    pub items: RowSync<SideItem>,
    /// Row key by index into the list (empty for titles).
    pub keys: Vec<String>,
    known: HashSet<String>,
    painted: bool,
    /// The open row's (place id, area) pairs and whether the list is area summaries (for framing an area).
    pub places: Vec<(i64, i64)>,
    pub summary_mode: bool,
    /// The list as last built, and rows that left it and are still fading out (row, remove at ms).
    last: Vec<SideItem>,
    dying: Vec<(SideItem, i64)>,
}

impl Default for SideUi {
    fn default() -> Self {
        Self {
            open: None,
            opts: ListOpts::default(),
            highlighted: -1,
            seen: HashSet::new(),
            built_for: None,
            lines: RowSync::default(),
            items: RowSync::default(),
            keys: Vec::new(),
            known: HashSet::new(),
            painted: false,
            places: Vec::new(),
            summary_mode: false,
            last: Vec::new(),
            dying: Vec::new(),
        }
    }
}

impl SideUi {
    pub fn close(&mut self) {
        self.open = None;
        self.opts = ListOpts::default();
        self.highlighted = -1;
        self.built_for = None;
        self.seen.clear();
    }

    /// City ids of one area of the open list, for framing it on the map.
    pub fn area_ids(&self, area: i64) -> String {
        self.places.iter().filter(|p| p.1 == area).take(FRAME_IDS).map(|p| p.0.to_string()).collect::<Vec<_>>().join(",")
    }

    /// The framing ids of a row of the list as last built.
    pub fn row_ids(&self, key: &str) -> Option<String> {
        self.last.iter().find(|i| i.kind == 2 && i.row.key.as_str() == key).map(|i| i.row.ids.to_string())
    }

    /// A leaving row is due to be dropped from the list (its `a-base` fade is over).
    pub fn dying_due(&self, now_ms: i64) -> bool {
        self.dying.iter().any(|(_, t)| *t <= now_ms)
    }

    pub fn open_key(&mut self, key: &str) {
        self.close();
        self.open = Some(key.to_string());
    }
}

/// Rebuild the place list of the open row. Called when the row opens, when its options change,
/// and when the board changes. Nothing in it counts down, so nothing refreshes it per second.
pub fn refresh_open(
    ui: &AppWindow,
    state: &ViewState,
    side: &mut SideUi,
    cities: &CityIndex,
    lang: Lang,
    now_ms: i64,
    events: &[Event<'_>],
) {
    let key = side.open.clone().unwrap_or_default();
    if ui.get_open_key().as_str() != key {
        ui.set_open_key(key.clone().into());
    }
    if ui.get_highlighted() != side.highlighted as i32 {
        ui.set_highlighted(side.highlighted as i32);
    }
    if key.is_empty() {
        side.lines.sync(Vec::new());
        side.places.clear();
        return;
    }
    let names = AreaNames::new(cities, lang);
    let found = places_for_key(&key, events, state.nationwide.as_ref(), &state.feed, cities, &names, now_ms, lang);
    let (places, nationwide) = found.unwrap_or_default();
    let mut lines = place_lines(&places, &names, lang, nationwide, side.opts.clone());
    let first = side.built_for.as_deref() != Some(key.as_str());
    if first {
        side.seen.clear();
        side.built_for = Some(key.clone());
    }
    mark_fresh(&mut lines, &mut side.seen, first);
    side.lines.sync(lines);
    ui.set_open_label(tr(lang, "pl.count").replace("{n}", &places.len().to_string()).into());
    side.summary_mode = nationwide || places.len() > SUMMARY_ABOVE;
    side.places = places.iter().map(|p| (p.id, p.area)).collect();
}

/// Rebuild the whole sidebar list and the header counts. `flood` stops rows from animating in.
/// How long a removed row stays, fading, before it leaves the list (Tokens.a-base).
const LEAVE_MS: i64 = 200;


/// Sidebar sections: Active (including stay nearby, then event over) and Early warning.
/// Each section is newest receipt first. An upgrade writes a new receipt, so it rises.
fn sidebar_section_order<'a>(events: &[Event<'a>]) -> (Vec<Event<'a>>, Vec<Event<'a>>) {
    let newest = |e: &Event<'a>| e.cities.iter().map(|c| c.receipt_ms).max().unwrap_or(0);
    let mut active: Vec<Event<'a>> = events.iter().filter(|e| e.state != CityState::Early).cloned().collect();
    let mut early: Vec<Event<'a>> = events.iter().filter(|e| e.state == CityState::Early).cloned().collect();
    active.sort_by(|a, b| {
        // Live active first. Stay nearby, then event over, stay at the bottom of Active.
        let rank = |e: &Event<'a>| match e.state {
            CityState::StayNearby => 1,
            CityState::EventOver => 2,
            _ => 0,
        };
        rank(a).cmp(&rank(b)).then_with(|| newest(b).cmp(&newest(a))).then_with(|| a.key.cmp(b.key))
    });
    early.sort_by(|a, b| newest(b).cmp(&newest(a)).then_with(|| a.key.cmp(b.key)));
    (active, early)
}

pub fn refresh_list(ui: &AppWindow, state: &ViewState, side: &mut SideUi, cities: &CityIndex, rules: &[PriorityRule], lang: Lang, now_ms: i64, flood: bool, events: &[Event<'_>]) {
    let side_w = window_side_width(ui);
    let names = AreaNames::new(cities, lang);
    let c = counts(events, state.nationwide.as_ref());
    ui.set_active_count((c.active + c.early) as i32);
    let (a, e, d) = header_texts(lang, c);
    ui.set_active_text(a.into());
    ui.set_early_text(e.into());
    ui.set_drill_text(d.into());

    let earlier = crate::earlier_groups(&state.feed, &state.active, state.nationwide.is_some(), now_ms);

    let known = std::mem::take(&mut side.known);
    let new_n = events.iter().filter(|e| !known.contains(e.key)).count();
    let animate = side.painted && !flood && new_n <= 4;
    let fresh = |k: &str| animate && !known.contains(k);
    let (active_events, early_events) = sidebar_section_order(events);
    let nat_early = state.nationwide.as_ref().is_some_and(|n| n.class == AlertClass::Preemptive);
    let active = active_rows_in(&active_events, if nat_early { None } else { state.nationwide.as_ref() }, lang, cities, &names, side_w, now_ms, &fresh);
    let early = active_rows_in(&early_events, if nat_early { state.nationwide.as_ref() } else { None }, lang, cities, &names, side_w, now_ms, &fresh);
    let feed = feed_rows(&earlier, lang, cities, &names, rules, side_w, &|_| false);

    let mut keys: HashSet<String> = HashSet::with_capacity(active.len() + feed.len());
    let mut items: Vec<SideItem> = Vec::with_capacity(active.len() + feed.len() + 3);
    let blank = |kind: i32, title: String, count: i32| SideItem {
        kind,
        title: title.into(),
        count,
        row: AlertRow::default(),
        leaving: false,
    };
    items.push(blank(0, tr(lang, "feed.active"), (active.len() + early.len()) as i32));
    if active.is_empty() && early.is_empty() {
        items.push(blank(1, String::new(), 0));
    }
    if !active.is_empty() {
        items.push(blank(0, tr(lang, "feed.section_active"), active.len() as i32));
    }
    for row in active {
        keys.insert(row.key.to_string());
        items.push(SideItem { kind: 2, title: SharedString::default(), count: 0, row, leaving: false });
    }
    if !early.is_empty() {
        items.push(blank(0, tr(lang, "feed.section_early"), early.len() as i32));
    }
    for row in early {
        keys.insert(row.key.to_string());
        items.push(SideItem { kind: 2, title: SharedString::default(), count: 0, row, leaving: false });
    }
    // The Earlier title folds its rows (open by default); folded, it carries how many it hides.
    let earlier_open = ui.get_earlier_open();
    if !feed.is_empty() {
        items.push(blank(3, tr(lang, "feed.recent"), if earlier_open { 0 } else { feed.len() as i32 }));
    }
    for row in feed.into_iter().filter(|_| earlier_open) {
        keys.insert(row.key.to_string());
        items.push(SideItem { kind: 2, title: SharedString::default(), count: 0, row, leaving: false });
    }
    // Rows that left since the last build fade out for LEAVE_MS before they are dropped, unless
    // motion is still (reduced, or a flood): then they go at once. The row keeps its place.
    let still = flood || slint::ComponentHandle::global::<crate::Tokens>(ui).get_alert_still();
    side.dying.retain(|(it, t)| *t > now_ms && !keys.contains(it.row.key.as_str()));
    if !still {
        for (idx, old) in side.last.iter().enumerate() {
            let k = old.row.key.as_str();
            if old.kind == 2 && !old.leaving && !keys.contains(k) && !side.dying.iter().any(|(d, _)| d.row.key == old.row.key) {
                let mut gone = old.clone();
                gone.leaving = true;
                side.dying.push((gone, now_ms + LEAVE_MS));
                let _ = idx;
            }
        }
    } else {
        side.dying.clear();
    }
    for (row, _) in &side.dying {
        // back at its old index, or at the end of the list when that is past it
        let at = side.last.iter().position(|o| o.row.key == row.row.key).unwrap_or(items.len()).min(items.len());
        items.insert(at, row.clone());
    }
    side.last = items.iter().filter(|i| !i.leaving).cloned().collect();
    side.keys = items.iter().map(|i| if i.leaving { String::new() } else { i.row.key.to_string() }).collect();
    side.known = keys;
    side.painted = true;
    side.items.sync_keyed(items, |i| (i.kind, i.row.key.clone()));
    if let Some(model) = side.items.take_replaced() {
        ui.set_side_items(model);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn city(id: i64, he: &str, en: &str, area: i64, alert: &str, countdown: i64) -> ActiveCity {
        ActiveCity {
            city_id: id,
            he: he.into(),
            en: en.into(),
            area,
            lat: 0.0,
            lng: 0.0,
            countdown_s: countdown,
            threat: ThreatKind::RedAlert,
            priority: AlertPriority::High,
            class: AlertClass::Active,
            alert_id: alert.into(),
            receipt_ms: 1_000,
            remove_ms: 10_000_000,
            is_drill: false,
            anchor_ms: 1_000,
            vivid_end_ms: 1_000 + countdown.max(30) * 1000,
            upgraded_at_ms: None,
            cleared_at_ms: None,
            matched: false,
            matched_by_area: false,
            matched_rule: String::new(),
        }
    }

    fn early(mut c: ActiveCity) -> ActiveCity {
        c.class = AlertClass::Preemptive;
        c.threat = ThreatKind::EarlyWarning;
        c
    }

    /// The message's receipt time, which the grouping window runs on.
    fn rx(mut c: ActiveCity, ms: i64) -> ActiveCity {
        c.receipt_ms = ms;
        c
    }

    const W: i64 = warroom_core::model::EVENT_GROUP_WINDOW_MS;

    fn stay(mut c: ActiveCity) -> ActiveCity {
        c.vivid_end_ms = 2_000;
        c
    }

    fn at(mut c: ActiveCity, anchor: i64) -> ActiveCity {
        c.anchor_ms = anchor;
        c.receipt_ms = anchor;
        c.vivid_end_ms = anchor + c.countdown_s.max(30) * 1000;
        c
    }

    fn names() -> AreaNames {
        AreaNames {
            names: (1..=40).map(|a| (a, format!("Area {a}"))).collect(),
            unknown: "Unknown area".into(),
        }
    }

    fn place(id: i64, name: &str, area: i64, state: i32, prio: AlertPriority, stamp: i64) -> PlaceIn<'static> {
        PlaceIn {
            id,
            name: Cow::Owned(name.into()),
            area,
            state,
            priority: prio,
            stamp_ms: stamp,
            countdown_s: 30,
            drill: false,
            matched: false,
            by_area: false,
        }
    }

    /// matched by a rule that names this place
    fn m(mut x: PlaceIn<'static>) -> PlaceIn<'static> {
        x.matched = true;
        x
    }

    /// matched by a rule that names the place's area
    fn ma(mut x: PlaceIn<'static>) -> PlaceIn<'static> {
        x.matched = true;
        x.by_area = true;
        x
    }

    fn p(id: i64, name: &str, area: i64, stamp: i64) -> PlaceIn<'static> {
        place(id, name, area, 0, AlertPriority::High, stamp)
    }

    fn labels(lines: &[PlaceLine]) -> Vec<String> {
        lines.iter().map(|l| l.label.to_string()).collect()
    }

    fn kinds(lines: &[PlaceLine]) -> Vec<i32> {
        lines.iter().map(|l| l.kind).collect()
    }

    fn lines_of(places: &[PlaceIn<'_>], opts: ListOpts) -> Vec<PlaceLine> {
        place_lines(places, &names(), Lang::En, false, opts)
    }

    #[test]
    #[ignore = "timing probe: cargo test --release -p warroom group_events_timing -- --ignored --nocapture"]
    fn group_events_timing() {
        // a flood: ~1450 places over ~100 alert messages of 4 threats
        let board: Vec<ActiveCity> = (0..1450)
            .map(|i| {
                let mut c = at(city(i, &format!("עיר {i}"), &format!("City {}", 1450 - i), 1 + i % 30, &format!("msg-{:08}-{}", i % 1000, i % 1000), 30), T0 + (i % 1000) * 10);
                c.threat = [ThreatKind::RedAlert, ThreatKind::TerrorInfiltration, ThreatKind::HostileAircraft, ThreatKind::NonConventional][(i % 1000 % 4) as usize];
                c
            })
            .collect();
        let step = W + 60_000;
        let spread: Vec<ActiveCity> = board
            .iter()
            .map(|c| {
                let mut c = c.clone();
                let k = c.city_id % 100;
                c.receipt_ms = T0 + k * step;
                c.anchor_ms = c.receipt_ms;
                c
            })
            .collect();
        {
            let one: Vec<ActiveCity> = board.iter().map(|c| { let mut c = c.clone(); c.threat = ThreatKind::RedAlert; c.alert_id = format!("{:08}", c.city_id / 14); c.receipt_ms = T0 + c.city_id / 14 * 1000; c.anchor_ms = c.receipt_ms; c }).collect();
            let ev = group_events(&one, T0 + 200_000, Lang::He);
            let t = std::time::Instant::now();
            let mut n = 0;
            for _ in 0..500 {
                n += group_events(&one, T0 + 200_000, Lang::He).len();
            }
            eprintln!("ONE event of {} cities: group_events {} us", ev[0].cities.len(), t.elapsed().as_micros() / 500);
            let t = std::time::Instant::now();
            for _ in 0..500 {
                n += active_rows(&ev, None, Lang::He, &CityIndex::default(), 0, &|_| false).len();
            }
            eprintln!("ONE event: active_rows {} us ({n})", t.elapsed().as_micros() / 500);
        }
        for lang in [Lang::En, Lang::He] {
            let events = group_events(&spread, T0 + 100 * step, lang);
            let t = std::time::Instant::now();
            let mut n = 0;
            for _ in 0..200 {
                n += active_rows(&events, None, lang, &CityIndex::default(), 0, &|_| false).len();
            }
            eprintln!("active_rows {lang:?}: {} us per call ({} events, {n})", t.elapsed().as_micros() / 200, events.len());
        }
        for lang in [Lang::En, Lang::He] {
            let t = std::time::Instant::now();
            let mut n = 0;
            for _ in 0..200 {
                n += group_events(&board, T0 + 5_000, lang).len();
            }
            eprintln!("group_events {lang:?}: {} us per call ({n} events)", t.elapsed().as_micros() / 200);
        }
    }

    #[test]
    fn glyphs_follow_threat_type_and_unknown_is_generic() {
        assert_eq!(glyph_kind(ThreatKind::RedAlert), 0);
        assert_eq!(glyph_kind(ThreatKind::TerrorInfiltration), 2);
        assert_eq!(glyph_kind(ThreatKind::HostileAircraft), 5);
        assert_eq!(glyph_kind(ThreatKind::NonConventional), 7);
        assert_eq!(glyph_kind(ThreatKind::Unknown), 9);
        assert_eq!(glyph_kind(ThreatKind::EarlyWarning), 10);
        assert_eq!(glyph_kind(ThreatKind::AllClear), 11);
    }

    #[test]
    fn times_are_ltr_isolated_and_a_range_in_one_minute_is_one_time() {
        let t = 1_700_000_000_000;
        let s = stamp_text(t);
        assert!(s.starts_with('\u{2066}') && s.ends_with('\u{2069}'));
        assert_eq!(s.chars().count(), 8 + 2);
        assert_eq!(range_text(t, t + 20_000), iso(&crate::clock_hm(t)));
        let r = range_text(t, t + 120_000);
        assert!(r.starts_with('\u{2066}') && r.ends_with('\u{2069}') && r.contains('\u{2013}'));
        assert_eq!(r.chars().count(), 11 + 2);
        assert_eq!(thousands(1420), "1,420");
        assert_eq!(thousands(12), "12");
        assert_eq!(thousands(1_000_000), "1,000,000");
    }

    #[test]
    fn one_sort_state_then_priority_then_newest_stamp_then_name_and_never_shelter_time() {
        let mut v = vec![
            place(1, "Zeta", 1, 0, AlertPriority::High, 100),
            place(2, "Alpha", 1, 0, AlertPriority::High, 100),
            place(3, "Newer", 1, 0, AlertPriority::High, 200),
            place(4, "Critical", 1, 0, AlertPriority::Critical, 50),
            place(5, "Early", 1, 1, AlertPriority::Critical, 900),
            place(6, "Stay", 1, 2, AlertPriority::Critical, 900),
            place(7, "Over", 1, 3, AlertPriority::Critical, 900),
        ];
        // shelter time must not matter: give the oldest a very short one
        v[0].countdown_s = 0;
        v[2].countdown_s = 600;
        sort_places(&mut v, Lang::En);
        let order: Vec<&str> = v.iter().map(|x| x.name.as_ref()).collect();
        assert_eq!(order, ["Critical", "Newer", "Alpha", "Zeta", "Early", "Stay", "Over"]);
        // names follow the UI locale: English ignores case, Hebrew is plain
        let mut w = vec![p(1, "b", 1, 1), p(2, "A", 1, 1)];
        sort_places(&mut w, Lang::En);
        assert_eq!(w[0].name, "A");
        let mut h = vec![p(1, "ב", 1, 1), p(2, "א", 1, 1)];
        sort_places(&mut h, Lang::He);
        assert_eq!(h[0].name, "א");
    }

    #[test]
    fn events_group_by_alert_and_sort_like_places_by_their_top_place() {
        let mut a = at(city(1, "א", "A", 1, "ev-a", 30), 1_000);
        let b = rx(stay(city(2, "ב", "B", 1, "ev-b", 30)), 1_000 + 2 * W);
        let c = early(city(3, "ג", "C", 1, "ev-c", 90));
        let d = at(city(4, "ד", "D", 1, "ev-a", 45), 5_000);
        a.priority = AlertPriority::Critical;
        let board = vec![b, c, a, d];
        let events = group_events(&board, 5_000, Lang::En);
        let keys: Vec<&str> = events.iter().map(|e| e.key).collect();
        // active first, then early, then stay nearby (a stay-nearby event is still live)
        assert_eq!(keys, ["ev-a", "ev-c", "ev-b"]);
        assert_eq!(events[0].cities.len(), 2);
        // the top place is the higher priority one, not the newer one or the shorter shelter time
        assert_eq!(events[0].cities[0].city_id, 1);
        assert_eq!(events[0].priority, AlertPriority::Critical);
        // two active events of one priority: the newest stamp leads
        let x = rx(at(city(10, "י", "X", 1, "ev-x", 30), 3_000), 3_000);
        let y = rx(at(city(11, "יא", "Y", 1, "ev-y", 30), 4_000), 4_000 + 2 * W);
        let pair = [x, y];
        let events = group_events(&pair, 4_500, Lang::En);
        assert_eq!(events.iter().map(|e| e.key).collect::<Vec<_>>(), ["ev-y", "ev-x"]);
    }

    #[test]
    fn stay_nearby_is_live_and_counted_in_the_header_but_event_over_and_drills_are_not() {
        let mut over = city(5, "ה", "E", 1, "ev-e", 30);
        over.cleared_at_ms = Some(1_500);
        let mut drill = city(6, "ו", "F", 1, "ev-f", 30);
        drill.is_drill = true;
        let board = vec![
            city(1, "א", "A", 1, "ev-a", 30),
            rx(stay(city(2, "ב", "B", 1, "ev-b", 30)), 1_000 + 2 * W),
            early(city(3, "ג", "C", 1, "ev-c", 90)),
            rx(over, 1_000 + 4 * W),
            drill,
        ];
        let events = group_events(&board, 5_000, Lang::En);
        let n = counts(&events, None);
        assert_eq!(n, Counts { active: 2, early: 1, drill_cities: 1, active_places: 2 });
        let (a, e, d) = header_texts(Lang::En, n);
        assert_eq!((a.as_str(), e.as_str(), d.as_str()), ("2 active", "1 early", "Drill: 1 places"));
        assert_eq!(header_texts(Lang::En, Counts::default()).0, "No alerts");
        // one event that covers many places says so (it used to read "1 active" over two thousand places)
        let many: Vec<ActiveCity> = (0..2431).map(|i| city(100 + i, "x", "X", 1, "ev-big", 30)).collect();
        let big = counts(&group_events(&many, 5_000, Lang::En), None);
        assert_eq!((big.active, big.active_places), (1, 2431));
        assert!(header_texts(Lang::En, big).0.starts_with("1 active") && header_texts(Lang::En, big).0.ends_with("2,431 places"));
    }

    fn rows_for(board: &[ActiveCity], now: i64) -> Vec<AlertRow> {
        let events = group_events(board, now, Lang::En);
        let cities = CityIndex::default();
        active_rows(&events, None, Lang::En, &cities, now, &|k| k == "ev-c")
    }

    #[test]
    fn a_row_is_two_lines_place_count_state_word_then_type_and_time() {
        let t = 1_700_000_000_000;
        let board = vec![at(city(1, "תל אביב", "Tel Aviv", 1, "ev-a", 90), t)];
        let rows = rows_for(&board, t + 5_000);
        let r = &rows[0];
        assert_eq!((r.place.as_str(), r.state, r.kind), ("Tel Aviv", 0, 0));
        assert_eq!(r.state_word.as_str(), "Active");
        assert_eq!((r.at_pre.as_str(), r.at_time.as_str()), ("at ", iso(&crate::clock_hm(t)).as_str()));
        assert_eq!(r.at_a11y.as_str(), format!("Alert at {}", iso(&crate::clock_hm(t))));
        // one place: no count, no expansion; the collapsed summary fields stay empty
        assert!(!r.multi);
        // v4: line 1 is the kicker (threat), line 2 says where: the place and its area
        assert_eq!(r.threat.as_str(), "Rockets and missiles");
        assert_eq!(r.where_text.as_str(), "Tel Aviv \u{b7} Area 1");
        assert!(!r.where_first);
        for f in [&r.ctl, &r.sum_area, &r.sum_count, &r.sum_range, &r.prio, &r.stamp, &r.left] {
            assert_eq!(f.as_str(), "");
        }
    }

    #[test]
    fn a_multi_place_row_counts_the_others_and_the_state_word_follows_the_state() {
        let t = 1_700_000_000_000;
        let mut up = at(city(1, "תל אביב", "Tel Aviv", 1, "ev-a", 90), t + 4_000);
        up.upgraded_at_ms = Some(t + 4_000);
        let board = vec![
            up,
            at(city(2, "בת ים", "Bat Yam", 1, "ev-a", 0), t + 3_000),
            at(city(3, "חולון", "Holon", 2, "ev-a", 45), t + 1_000),
            early(at(city(4, "חיפה", "Haifa", 5, "ev-c", 90), t)),
            rx(stay(at(city(5, "נתיבות", "Netivot", 5, "ev-s", 30), t)), t + 2 * W),
        ];
        let rows = rows_for(&board, t + 5_000);
        let a = rows.iter().find(|r| r.key == "ev-a").unwrap();
        assert_eq!((a.place.as_str(), a.badge.as_str(), a.multi), ("Tel Aviv", "Now active", true));
        // no "+N" on the row any more: three places in two areas read "3 places \u{b7} 2 areas"
        assert_eq!(a.where_text.as_str(), "3 places \u{b7} 2 areas");
        assert_eq!(a.state_word.as_str(), "Active");
        // early has no state word (its type line says it); stay nearby has its own
        let c = rows.iter().find(|r| r.key == "ev-c").unwrap();
        assert_eq!((c.state, c.state_word.as_str(), c.fresh, c.multi), (1, "", true, false));
        assert_eq!(c.threat.as_str(), "Early warning");
        let s = rows.iter().find(|r| r.key == "ev-s").unwrap();
        assert_eq!((s.state, s.state_word.as_str()), (2, "Stay near shelter"));
        // the badge goes away after ten seconds
        assert_eq!(rows_for(&board, t + 15_001).iter().find(|r| r.key == "ev-a").unwrap().badge.as_str(), "");
    }

    #[test]
    fn a_live_row_says_what_on_line_one_and_where_on_line_two() {
        let n = names();
        let w = |ps: &[(&str, i64)]| row_where(Lang::En, &n, ps, false);
        assert_eq!(w(&[("Ofakim", 5)]), "Ofakim \u{b7} Area 5");
        assert_eq!(w(&[("Alpha", 1), ("Beta", 1)]), "Alpha, Beta \u{b7} Area 1", "two in one area: the names, the area last");
        assert_eq!(w(&[("Alpha", 1), ("Beta", 2)]), "Alpha, Beta", "two areas: just the names (no list of areas)");
        assert_eq!(w(&[("A", 1), ("B", 1), ("C", 1)]), "3 places \u{b7} Area 1");
        assert_eq!(w(&[("A", 1), ("B", 2), ("C", 3), ("D", 3)]), "4 places \u{b7} 3 areas");
        assert_eq!(row_where(Lang::He, &n, &[("א", 1), ("ב", 2), ("ג", 3)], false), "3 מקומות \u{b7} 3 אזורים");
        assert_eq!(row_where(Lang::En, &n, &[("A", 1); 1420], true), "Nationwide \u{b7} 1,420 places");
        // the old "+N" is gone from the model
        let t = 1_700_000_000_000;
        let board = vec![at(city(1, "a", "Alpha", 1, "ev", 30), t), at(city(2, "b", "Beta", 1, "ev", 30), t)];
        let r = &rows_for(&board, t + 1_000)[0];
        assert_eq!((r.threat.as_str(), r.where_text.as_str()), ("Rockets and missiles", "Alpha, Beta \u{b7} Area 1"));
    }

    #[test]
    fn matched_names_lead_a_row_joined_by_spaced_dots_and_plus_n_counts_the_ones_that_do_not_fit() {
        // two names fit at the default width: "A \u{b7} B" with spaces on both sides (the mock draws it tight; the is right)
        let room = live_where_room(side_width(1280.0));
        assert_eq!(matched_lead(&["Givatayim", "Kfar Azza"], room, 14.0), ("Givatayim \u{b7} Kfar Azza".to_string(), 0));
        // at 300 px the sidebar is narrower: one name and "+1"
        let narrow = live_where_room(side_width(1100.0));
        assert_eq!(matched_lead(&["Givatayim", "Kfar Azza"], narrow, 14.0), ("Givatayim".to_string(), 1));
        // three matched names: two and "+1" when two fit; always at least one name
        assert_eq!(matched_lead(&["Ab", "Cd", "Ef"], 400.0, 14.0), ("Ab \u{b7} Cd".to_string(), 1));
        assert_eq!(matched_lead(&["A very long matched place name indeed", "Another"], 120.0, 14.0), ("A very long matched place name indeed".to_string(), 1));
        assert_eq!(matched_lead(&[], 100.0, 14.0), (String::new(), 0));
        assert_eq!(more_text(0), "");
        assert_eq!(more_text(2), iso("+2"), "LTR-isolated so Hebrew never reads 2+");
        // spoken form: the rule is never named
        assert_eq!(where_spoken(Lang::En, "Givatayim", 1, 2), "Givatayim, +1, matches a rule");
        assert_eq!(where_spoken(Lang::He, "גבעתיים", 0, 2), "גבעתיים, תואם לכלל");
        assert_eq!(where_spoken(Lang::En, "13 places \u{b7} 3 areas", 0, 0), "13 places \u{b7} 3 areas");
    }

    #[test]
    fn a_live_row_with_a_place_mode_match_leads_with_the_matched_place_at_the_standard_height() {
        let t = 1_700_000_000_000;
        let mut hit = at(city(2, "בת ים", "Bat Yam", 1, "ev", 30), t + 1_000);
        hit.matched = true;
        let board = vec![at(city(1, "תל אביב", "Tel Aviv", 1, "ev", 30), t + 5_000), hit, at(city(3, "חולון", "Holon", 1, "ev", 30), t)];
        let r = &rows_for(&board, t + 6_000)[0];
        assert_eq!((r.where_text.as_str(), r.where_kind, r.where_more.as_str()), ("Bat Yam", 2, ""));
        assert_eq!(r.where_a11y.as_str(), "Bat Yam, matches a rule");
        assert_eq!(r.threat.as_str(), "Rockets and missiles", "line 1 stays the kicker");
        // an area-mode match is not a matched name (every place in the area would be); the place only sorts first
        let mut by_area = at(city(2, "בת ים", "Bat Yam", 1, "ev", 30), t + 1_000);
        by_area.matched = true;
        by_area.matched_by_area = true;
        let board = vec![at(city(1, "תל אביב", "Tel Aviv", 1, "ev", 30), t + 5_000), by_area];
        let r = &rows_for(&board, t + 6_000)[0];
        assert_eq!((r.where_kind, r.where_text.as_str()), (1, "Bat Yam, Tel Aviv \u{b7} Area 1"));
    }

    /// The live row's matched lead goes through the real row builder at the real sidebar width of a 1100 px window
    /// (300 px): two long matched names fall back to the first and "+1", in both scripts; at 1280 px (360 px) the
    /// same names that fit lead together. (The running app once kept the 360 px rows after a resize to 1100.)
    #[test]
    fn the_live_row_builder_falls_back_to_one_matched_name_at_the_300_px_sidebar() {
        let t = 1_700_000_000_000;
        for (lang, a, b) in [(Lang::En, "Givatayim", "Ramat Gan - West"), (Lang::He, "גבעתיים", "רמת גן - מערב")] {
            let mk = |id: i64, name: &str| {
                let mut c = at(city(id, name, name, 1, "ev", 30), t + 5_000 / id);
                c.matched = true;
                c
            };
            let board = vec![mk(1, a), mk(2, b)];
            let events = group_events(&board, t + 6_000, lang);
            let cities = CityIndex::default();
            let names = AreaNames::new(&cities, lang);
            let narrow = &active_rows_in(&events, None, lang, &cities, &names, side_width(1100.0), t + 6_000, &|_| false)[0];
            assert_eq!(narrow.where_kind, 2);
            assert!(!narrow.where_text.contains('\u{b7}'), "{lang:?}: one name at 300 px, got {}", narrow.where_text);
            assert_eq!(narrow.where_more.as_str(), more_text(1), "{lang:?}");
            // measured: what the row shows plus its tail fits the line room
            assert!(text_width_w(&narrow.where_text, 14.0, 600) + 4.0 + text_width("+1", 14.0) <= live_where_room(300.0), "{lang:?}");
        }
        let board = {
            let mk = |id: i64, name: &str| {
                let mut c = at(city(id, name, name, 1, "ev", 30), t + id);
                c.matched = true;
                c
            };
            vec![mk(1, "Holon"), mk(2, "Bat Yam")]
        };
        let events = group_events(&board, t + 6_000, Lang::En);
        let cities = CityIndex::default();
        let names = AreaNames::new(&cities, Lang::En);
        let wide = &active_rows_in(&events, None, Lang::En, &cities, &names, side_width(1280.0), t + 6_000, &|_| false)[0];
        assert_eq!(wide.where_more.as_str(), "", "short names lead together when the row has room");
    }

    /// The running app's path after a real window resize: the window width gives the sidebar width, `Seen` says it
    /// changed, the rows are rebuilt with that width. Two unmatched places (the miss: "Givatayim, Ramat Gan - West...")
    /// lead with the first and "+1" at the 300 px sidebar, in both scripts, and the full pair at 360 px.
    #[test]
    fn a_real_resize_across_1240_rebuilds_the_two_place_row_with_plus_one_in_both_scripts() {
        let t = 1_700_000_000_000;
        for (lang, a, b) in [(Lang::En, "Givatayim", "Ramat Gan - West"), (Lang::He, "גבעתיים", "רמת גן - מערב")] {
            let board = vec![at(city(1, a, a, 1, "ev", 30), t + 5_000), at(city(2, b, b, 1, "ev", 30), t + 1_000)];
            let events = group_events(&board, t + 6_000, lang);
            let cities = CityIndex::default();
            let names = AreaNames::new(&cities, lang);
            let mut seen = crate::viewsync::Seen::default();
            let mut shown = String::new();
            for window_w in [1280.0, 1280.0, 1100.0, 1100.0, 1300.0, 1000.0] {
                let side_w = side_width(window_w);
                if seen.side_width_changed(side_w) {
                    let r = &active_rows_in(&events, None, lang, &cities, &names, side_w, t + 6_000, &|_| false)[0];
                    shown = format!("{}{}", r.where_text, r.where_more);
                    assert!(r.where_a11y.as_str().contains(b), "{lang:?}: the spoken row keeps both names at {window_w}");
                }
                if side_w == 300.0 {
                    assert_eq!(shown, format!("{a}{}", more_text(1)), "{lang:?} at {window_w}");
                    assert!(text_width_w(a, 13.0, 400) + 4.0 + text_width("+1", 13.0) <= live_where_room(300.0), "{lang:?}");
                } else {
                    // the full pair when it fits the 360 px line, else the same first-and-"+1" rule (never an ellipsis)
                    let full = row_where(lang, &names, &[(a, 1), (b, 1)], false);
                    if text_width_w(&full, 13.0, 400) <= live_where_room(360.0) {
                        assert_eq!(shown, full, "{lang:?} at {window_w}");
                    } else {
                        assert_eq!(shown, format!("{a}{}", more_text(1)), "{lang:?} at {window_w}");
                    }
                }
            }
        }
    }

    /// Text widths come from the bundled font's advances (no percentage margin). Reference widths are measured from the
    /// r8 shots (15 px regular, Slint on the box): the Hebrew list line was 354 px, the English one 341 px; the sum of
    /// advances may not be below the drawn width (a fit decision must never be too generous) and stays within 4 percent.
    #[test]
    fn text_width_is_the_sum_of_the_font_advances_for_both_scripts() {
        // the card lays out one Text per "name \u{b7}" with a 4 px gap, so the line is the sum of the items plus the gaps
        let line = |items: &[&str]| items.iter().map(|t| text_width_w(t, 15.0, 400)).sum::<f32>() + 4.0 * (items.len() - 1) as f32;
        let he = line(&["אופקים \u{b7}", "כיסופים \u{b7}", "נתיבות \u{b7}", "סופה \u{b7}", "כפר עזה \u{b7}", "מגן \u{b7}", "ועוד 4"]);
        assert!((354.0..=368.0).contains(&he), "Hebrew list line measured 354 px, estimated {he}");
        let en = line(&["Kissufim \u{b7}", "Netivot \u{b7}", "Ofakim \u{b7}", "Sufa \u{b7}", "Ein HaShlosha \u{b7}"]);
        assert!((341.0..=355.0).contains(&en), "English list line measured 341 px, estimated {en}");
        assert!(text_width_w("גבעתיים", 14.0, 600) > text_width_w("גבעתיים", 14.0, 400), "semibold is wider than regular");
        assert_eq!(text_width_w("\u{2066}+2\u{2069}", 14.0, 500), text_width_w("+2", 14.0, 500), "bidi isolates take no room");
        assert_eq!(text_width_w("", 14.0, 500), 1.0);
    }

    /// at the narrow sidebar (300 px window): two matched names lead only when both fit; otherwise the first and "+1",
    /// in both scripts (the Hebrew estimate used to be too generous and let the second name through to be elided).
    #[test]
    fn two_matched_names_fall_back_to_the_first_and_plus_one_at_300_px_in_both_scripts() {
        let room = live_where_room(side_width(1100.0));
        assert_eq!(side_width(1100.0), 300.0);
        assert_eq!(matched_lead(&["Givatayim", "Ramat Gan - West"], room, 14.0), ("Givatayim".to_string(), 1));
        assert_eq!(matched_lead(&["גבעתיים", "רמת גן - מערב"], room, 14.0), ("גבעתיים".to_string(), 1));
        // and they lead together when there is room (360 px sidebar), so the rule is the width, not the count
        let wide = live_where_room(side_width(1400.0));
        assert_eq!(matched_lead(&["Ab", "Cd"], wide, 14.0).1, 0);
        assert_eq!(matched_lead(&["גבעתיים", "חולון"], wide, 14.0).1, 0);
        // the Earlier row has more room (no time on line 1)
        assert_eq!(matched_lead(&["Givatayim", "Holon"], earlier_where_room(300.0), 16.0).1, 0);
    }

    /// The card at 300 px: the names a narrower column keeps are measured in the weights they are drawn in; two
    /// matched names lead in both scripts and the 2-line cap holds with the tail.
    #[test]
    fn the_card_list_with_two_matches_fits_two_lines_at_300_px_in_both_scripts() {
        let n = names();
        for (lang, a, b, rest) in [(Lang::En, "Givatayim", "Ramat Gan - West", ["Tel Aviv - City Center", "Tel Aviv - East", "Herzliya - West", "Bat-Yam", "Holon"]), (Lang::He, "גבעתיים", "רמת גן - מערב", ["תל אביב - מרכז העיר", "תל אביב - מזרח", "הרצליה - מערב", "בת ים", "חולון"])] {
            let mut places = vec![m(p(1, a, 1, 1_000)), m(p(2, b, 1, 900))];
            places.extend(rest.iter().enumerate().map(|(i, nm)| p(10 + i as i64, nm, 1, 800 - i as i64)));
            let o = card_others_in(&places, &n, lang, false, 300.0);
            assert_eq!((o.names[0].text.as_str(), o.names[0].matched, o.names[1].text.as_str(), o.names[1].matched), (a, true, b, true), "{lang:?}: matched first");
            assert!(o.names.len() <= CARD_NAMES_MAX && o.lines <= 2 && o.names.len() + o.hidden == 7, "{lang:?}: {} names, {} lines, {} hidden", o.names.len(), o.lines, o.hidden);
            assert!(o.tail.contains(&o.hidden.to_string()), "{lang:?}: tail {}", o.tail);
            // every line the names and tail take is within the column, measured per weight
            let (mut line, mut x) = (1, 0.0f32);
            let mut items: Vec<(String, u16)> = o.names.iter().map(|c| (format!("{} \u{b7}", c.text), if c.matched { 600 } else { 400 })).collect();
            items.push((o.tail.clone(), 400));
            for (t, wt) in &items {
                let iw = text_width_w(t, CARD_PLACES_PX, *wt).min(300.0);
                if x > 0.0 && x + 4.0 + iw > 300.0 { line += 1; x = iw } else { x += if x > 0.0 { 4.0 + iw } else { iw } }
            }
            assert!(line <= 2, "{lang:?}: {line} lines");
        }
    }

    /// (state 3 "Event over: all-clear received... for 60 s, then removed") and 18.2 (the one sort: state class
    /// 0 to 3 first): a place cleared inside a still-live event stays for its hold (`CLEAR_HOLD_MS`), after every live place, matched or
    /// not, and it no longer leads as a match.
    #[test]
    fn a_place_cleared_inside_a_live_event_stays_for_its_hold_after_the_live_places() {
        let n = names();
        let ended_matched = {
            let mut x = place(3, "Netivot", 5, 3, AlertPriority::High, 9_000);
            x.matched = true;
            x
        };
        let mut places = vec![ended_matched, p(1, "Tel Aviv - East", 1, 1_000), p(2, "Zeta", 1, 500)];
        sort_places(&mut places, Lang::En);
        assert_eq!(places.iter().map(|x| &*x.name).collect::<Vec<_>>(), ["Tel Aviv - East", "Zeta", "Netivot"], "the cleared place is last even though it is newer and matched");
        // through the card: live names first, the ended one last and not bold
        let o = card_others(&places, &n, Lang::En, false);
        assert_eq!(o.names.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["Tel Aviv - East", "Zeta", "Netivot"]);
        assert_eq!(o.names.iter().map(|c| (c.ended, c.matched)).collect::<Vec<_>>(), [(false, false), (false, false), (true, false)], "the collapsed list marks the cleared place ended (text-3, regular) like the expanded list, and never as a match");
        // from the board: the cleared place is not "matched" any more, so it neither leads a row nor pins in the list
        let t = 1_700_000_000_000;
        let mut hit = at(city(2, "נתיבות", "Netivot", 5, "ev-c", 30), t + 5_000);
        hit.matched = true;
        hit.cleared_at_ms = Some(t + 10_000);
        hit.remove_ms = t + 10_000 + warroom_core::model::CLEAR_HOLD_MS;
        let live = at(city(1, "תל אביב - מזרח", "Tel Aviv - East", 1, "ev-c", 30), t);
        let board = vec![hit.clone(), live.clone()];
        let now = t + 20_000;
        let ps = places_of_cities(board.iter(), now, Lang::En, &n);
        let netivot = ps.iter().find(|x| &*x.name == "Netivot").unwrap();
        assert_eq!((netivot.state, netivot.matched), (3, false), "cleared: state 3, no match lead");
        let r = &rows_for(&board, now)[0];
        assert_eq!(r.where_kind, 1, "the row does not lead with the cleared match");
        assert!(r.where_text.as_str().starts_with("Tel Aviv - East"), "live place first: {}", r.where_text);
    }

    #[test]
    fn an_earlier_group_is_marked_by_the_first_enabled_rule_that_names_places() {
        let rule = |ids: &[i64], areas: &[i64]| PriorityRule {
            id: "r".into(),
            name: "r".into(),
            enabled: true,
            locked: false,
            city_ids: ids.to_vec(),
            area_codes: areas.to_vec(),
            threat_kinds: Vec::new(),
            nationwide_only: false,
            match_drills: false,
            priority: AlertPriority::High,
            popup: true,
            focus_window: false,
            play_sound: false,
            sound_asset: None,
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: false,
            playback_order: warroom_core::legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: false,
        };
        let t = ThreatKind::RedAlert;
        assert_eq!(earlier_match(&[rule(&[5], &[])], t, 5, 1), (true, false), "place mode");
        assert_eq!(earlier_match(&[rule(&[5], &[])], t, 6, 1), (false, false));
        assert_eq!(earlier_match(&[rule(&[], &[1])], t, 6, 1), (true, true), "area mode marks the area, not a name");
        assert_eq!(earlier_match(&[rule(&[], &[])], t, 5, 1), (false, false), "an everywhere rule never marks a place");
        // the first rule that covers the place decides: a catch-all above hides the watch rule
        assert_eq!(earlier_match(&[rule(&[], &[]), rule(&[5], &[])], t, 5, 1), (false, false));
        let mut off = rule(&[5], &[]);
        off.enabled = false;
        assert_eq!(earlier_match(&[off], t, 5, 1), (false, false));
        let mut other = rule(&[5], &[]);
        other.threat_kinds = vec![ThreatKind::HostileAircraft];
        assert_eq!(earlier_match(&[other], t, 5, 1), (false, false), "another threat");
    }

    #[test]
    fn an_earlier_row_leads_with_where() {
        let n = names();
        assert_eq!(earlier_where(Lang::En, &n, &[("Ashkelon - South", 1), ("Ashkelon - North", 1)], 2), "Ashkelon - South, Ashkelon - North");
        assert_eq!(earlier_where(Lang::En, &n, &[("A", 4), ("B", 4), ("C", 4)], 3), "Area 4 \u{b7} 3 places");
        assert_eq!(earlier_where(Lang::He, &n, &[("א", 1), ("ב", 2), ("ג", 2), ("ד", 2)], 4), "4 מקומות \u{b7} 2 אזורים");
        // a place missing from the catalog still counts
        assert_eq!(earlier_where(Lang::En, &n, &[("A", 1)], 5), "Area 1 \u{b7} 5 places");
        assert_eq!(earlier_where(Lang::En, &n, &[("A", 1)], 1), "A");
    }

    #[test]
    fn a_row_without_a_real_time_shows_no_time_never_00_00() {
        // No timestamp: hide the time, in rows, the card and Details
        assert_eq!(at_texts(Lang::He, 0, 0), (String::new(), String::new(), String::new()));
        assert_eq!(at_texts(Lang::En, -5, 0), (String::new(), String::new(), String::new()));
        assert_eq!(card_when(Lang::He, 0, 0, 1_700_000_000_000), (String::new(), String::new()));
        assert_eq!(card_stamp_full(Lang::He, 0), "");
        let board = vec![at(city(1, "נתיבות", "Netivot", 1, "ev-a", 30), 0)];
        let r = &rows_for(&board, 5_000)[0];
        assert_eq!((r.at_pre.as_str(), r.at_time.as_str(), r.at_a11y.as_str()), ("", "", ""));
        // an Earlier group that never recorded a start behaves the same
        let cities = CityIndex::default();
        let g = FeedGroup {
            id: "g".into(),
            names_he: vec!["נתיבות".into()],
            names_en: vec!["Netivot".into()],
            is_nationwide: false,
            threat: ThreatKind::RedAlert,
            priority: AlertPriority::High,
            first_ms: 0,
            last_ms: 0,
            count: 1,
            ended: true,
            ended_ms: None,
            stale: false,
        };
        let rows = feed_rows(&[&g], Lang::He, &cities, &names(), &[], 360.0, &|_| false);
        assert_eq!((rows[0].at_pre.as_str(), rows[0].at_time.as_str(), rows[0].at_a11y.as_str()), ("", "", ""));
        // a real time keeps its "ב־" in Hebrew
        let t = 1_700_000_000_000;
        assert!(at_texts(Lang::He, t, t).0.starts_with("ב\u{5be}"));
        assert!(!at_texts(Lang::He, t, t).1.contains("00:00"));
    }

    /// Regression (Dan, three places sent as two messages, a superset clear, then the hold running out): the
    /// finished event reads the same while it is held on the Active list and after it moves to Earlier, and keeps
    /// every place that was alerted (not what the clear named, not what is left on the board).
    #[test]
    fn a_finished_event_keeps_its_places_and_its_words_when_the_hold_ends() {
        let cities = CityIndex::bundled(crate::assets::CITIES_JSON).unwrap();
        let he = ["\u{5d2}\u{5d1}\u{5e2}\u{5ea}\u{5d9}\u{5d9}\u{5dd}", "\u{5e8}\u{5de}\u{5ea} \u{5d2}\u{5df} - \u{5de}\u{5e2}\u{5e8}\u{5d1}", "\u{5d7}\u{5d5}\u{5dc}\u{5d5}\u{5df}"];
        let found: Vec<&warroom_core::City> = he.iter().map(|n| cities.by_hebrew(n).expect("catalog place")).collect();
        assert!(found.iter().all(|c| c.area == found[0].area), "the three places are one area (Dan)");
        let bat_yam = cities.by_hebrew("\u{5d1}\u{5ea} \u{5d9}\u{5dd}").expect("catalog place");
        let item = |id: &str, names: &[&str], t: i64, clear: bool| warroom_core::FeedItem {
            id: id.into(),
            threat: if clear { ThreatKind::AllClear } else { ThreatKind::RedAlert },
            priority: AlertPriority::High,
            time_ms: t,
            is_drill: false,
            is_nationwide: false,
            is_clear: clear,
            stale: false,
            names_he: names.iter().map(|s| s.to_string()).collect(),
            names_en: Vec::new(),
            areas: vec![found[0].area],
        };
        let bat = bat_yam.he.clone();
        let feed_items = vec![
            item("c", &[he[0], he[1], he[2], bat.as_str()], 100_000, true),
            item("m2", &[he[2]], 20_000, false),
            item("m1", &[he[0], he[1]], 10_000, false),
        ];
        let groups = warroom_core::feed::group_feed(&feed_items);
        assert_eq!(groups.len(), 1, "one event, one row");
        let held_board: Vec<ActiveCity> = found
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut a = city(c.id, &c.he, &c.en, c.area, if i < 2 { "m1" } else { "m2" }, 30);
                a.receipt_ms = 10_000 + i as i64 * 5_000;
                a.anchor_ms = a.receipt_ms;
                a.cleared_at_ms = Some(100_000);
                a
            })
            .collect();
        for lang in [Lang::En, Lang::He] {
            let area = AreaNames::new(&cities, lang);
            let label = area.label(found[0].area).to_string();
            let want = tr(lang, "row.earlier_one").replace("{area}", &label).replace("{n}", "3");
            // during the hold: the board's event row, and nothing in Earlier
            let now = 100_000 + warroom_core::model::CLEAR_HOLD_MS / 2;
            let events = group_events(&held_board, now, lang);
            assert_eq!(events.len(), 1);
            let rows = active_rows_in(&events, None, lang, &cities, &area, 360.0, now, &|_| false);
            assert_eq!(rows[0].where_text.as_str(), want, "{lang:?}: held row");
            assert_eq!(rows[0].state, 3);
            assert!(crate::earlier_groups(&groups, &held_board, false, now).is_empty(), "held, not Earlier yet");
            // the hold has ended and the board has dropped them: the same words, in Earlier
            let later = 100_000 + warroom_core::model::CLEAR_HOLD_MS + 1_000;
            let earlier = crate::earlier_groups(&groups, &[], false, later);
            assert_eq!(earlier.len(), 1);
            let rows = feed_rows(&earlier, lang, &cities, &area, &[], 360.0, &|_| false);
            assert_eq!(rows[0].where_text.as_str(), want, "{lang:?}: Earlier row");
        }
    }

    /// Regression (after a partial clear and a re-alert the map showed Holon live while the card still drew it as
    /// ended): the collapsed card's ended style is the board's own state of that place now, so the re-alert makes it
    /// look live again, in the same list, with the matched places still first.
    #[test]
    fn a_re_alert_makes_a_cleared_place_look_live_again_on_the_collapsed_card() {
        let n = names();
        let mut giv = at(city(1, "גבעתיים", "Givatayim", 1, "m1", 30), 1_000);
        giv.matched = true;
        let holon_old = at(city(2, "חולון", "Holon", 1, "m1", 30), 1_000);
        // partial clear: Holon is held as ended, the others are not
        let mut cleared = holon_old.clone();
        cleared.cleared_at_ms = Some(20_000);
        let card = |board: &[ActiveCity], now: i64| {
            let places = places_of_cities(board.iter(), now, Lang::En, &n);
            let o = card_others(&places, &n, Lang::En, false);
            o.names.iter().map(|c| (c.text.clone(), c.ended)).collect::<Vec<_>>()
        };
        assert_eq!(card(&[giv.clone(), cleared.clone()], 30_000), [("Givatayim".to_string(), false), ("Holon".to_string(), true)]);
        // the re-alert replaces the cleared entry with a live one (what the board does): not ended any more
        let again = at(city(2, "חולון", "Holon", 1, "m2", 30), 40_000);
        let live = card(&[giv.clone(), again.clone()], 45_000);
        assert_eq!(live, [("Givatayim".to_string(), false), ("Holon".to_string(), false)], "{live:?}");
        // long after: the matched place has gone stay-nearby, the re-alerted one is live and still not ended
        let late = card(&[giv, again], 40_000 + 200_000);
        assert!(late.iter().all(|(_, ended)| !ended), "{late:?}");
    }

    /// the board groups the way the feed does: same threat and drill, in the window, AND a shared area.
    #[test]
    fn r12_the_north_and_the_south_at_the_same_time_are_two_events_and_split_dan_messages_are_one() {
        let rows = |board: &[ActiveCity]| group_events(board, 5_000, Lang::En).len();
        let north = at(city(1, "קריית שמונה", "Kiryat Shmona", 1, "n", 30), 1_000);
        let south = at(city(2, "באר שבע", "Beer Sheva", 9, "s", 30), 1_000);
        assert_eq!(rows(&[north.clone(), south.clone()]), 2, "no shared area");
        // Dan as split messages: one event, with every place
        let giv = at(city(3, "גבעתיים", "Givatayim", 5, "m1", 30), 1_000);
        let rg = at(city(4, "רמת גן - מערב", "Ramat Gan - West", 5, "m1", 30), 1_000);
        let holon = at(city(5, "חולון", "Holon", 5, "m2", 30), 2_000);
        let dan = [giv.clone(), rg.clone(), holon.clone()];
        let events = group_events(&dan, 5_000, Lang::En);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].cities.len(), 3);
        // the same threat in the same area but a different drill flag, or outside the window, stays separate
        let mut drill = holon.clone();
        drill.is_drill = true;
        assert_eq!(rows(&[giv.clone(), drill]), 2);
        let late = rx(city(6, "בת ים", "Bat Yam", 5, "m3", 30), 1_000 + W + 1);
        assert_eq!(group_events(&[giv.clone(), late], 5_000 + W, Lang::En).len(), 2);
        // north, south and Dan: three events; a message that names the south and Dan joins the first it shares an area with
        let both = vec![north, south.clone(), giv, rx(city(7, "אשדוד", "Ashdod", 9, "m4", 30), 1_500)];
        assert_eq!(rows(&both), 3);
    }

    /// An event that ended (every place cleared) is not joined by an alert that came after the clear, even in the
    /// same area and window: the ended one keeps its own finished row while it is held, the new one is its own live
    /// row (the Earlier rows never reopen an ended group either). A partial clear inside a live event still stays in it.
    #[test]
    fn an_alert_after_an_event_ended_is_a_new_event_not_part_of_the_ended_one() {
        let cleared = |mut c: ActiveCity, t: i64| {
            c.cleared_at_ms = Some(t);
            c
        };
        let giv = cleared(at(city(1, "גבעתיים", "Givatayim", 5, "m1", 90), 1_000), 60_000);
        let holon = cleared(at(city(2, "חולון", "Holon", 5, "m1", 90), 1_000), 60_000);
        let bat_yam = at(city(3, "בת ים", "Bat Yam", 5, "m2", 90), 70_000);
        let board = [giv.clone(), holon.clone(), bat_yam.clone()];
        let events = group_events(&board, 75_000, Lang::En);
        assert_eq!(events.len(), 2, "the ended event and the new alert are two rows");
        let live = events.iter().find(|e| e.cities.iter().any(|c| c.city_id == 3)).unwrap();
        assert_eq!(live.cities.len(), 1, "the new event holds only its own place");
        assert_eq!(live.state, CityState::Active);
        let over = events.iter().find(|e| e.cities.iter().any(|c| c.city_id == 1)).unwrap();
        assert_eq!((over.cities.len(), over.state), (2, CityState::EventOver));
        // a message that came before the clear but is still live (a partial clear) stays one live event
        let early = at(city(3, "בת ים", "Bat Yam", 5, "m2", 90), 30_000);
        let board = [giv.clone(), holon.clone(), early];
        let events = group_events(&board, 75_000, Lang::En);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, CityState::Active);
        // a message cleared later than the first one, both before the new alert: still one ended event, and the
        // new alert after both clears is its own
        let late_clear = cleared(at(city(4, "רמת גן - מערב", "Ramat Gan - West", 5, "m3", 90), 20_000), 65_000);
        let board = [giv, holon, late_clear, bat_yam];
        let events = group_events(&board, 75_000, Lang::En);
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|e| e.cities.len() == 3 && e.state == CityState::EventOver));
    }

    #[test]
    fn every_place_sits_under_its_area_header_also_when_it_is_the_only_area_or_the_only_place_in_it() {
        // (replaces the 18.3 line-817 "a single-area event has no header"):
        // one area, 3 places: one header (count and range) over its places, sorted by the one order
        let places = vec![p(1, "Zeta", 1, 1_000), p(2, "Alpha", 1, 1_000), p(3, "Mid", 1, 61_000)];
        let lines = lines_of(&places, ListOpts::default());
        assert_eq!(kinds(&lines), [6, 0, 0, 0]);
        assert_eq!(labels(&lines), ["Area 1 · 3 places", "Mid", "Alpha", "Zeta"]);
        assert_eq!((lines[0].count, lines[0].time.as_str()), (3, range_text(1_000, 61_000).as_str()));
        // one area, 2 places
        let two = lines_of(&[p(1, "A", 1, 1_000), p(2, "B", 1, 2_000)], ListOpts::default());
        assert_eq!(kinds(&two), [6, 0, 0]);
        assert_eq!(two[0].label.as_str(), "Area 1 · 2 places");
        // one area, one place: a header too, with the singular copy
        let one = lines_of(&[p(1, "Solo", 1, 1_000)], ListOpts::default());
        assert_eq!(kinds(&one), [6, 0]);
        assert_eq!(labels(&one), ["Area 1 · 1 place", "Solo"]);
        // a place line carries its alert stamp, never a countdown
        assert_eq!(lines[1].time.as_str(), stamp_text(61_000));
        // Hebrew copy
        let he = place_lines(&[p(1, "Solo", 1, 1_000)], &names(), Lang::He, false, ListOpts::default());
        assert_eq!(he[0].label.as_str(), "Area 1 · מקום אחד");
        let he3 = place_lines(&[p(1, "a", 1, 1), p(2, "b", 1, 2), p(3, "c", 1, 3)], &names(), Lang::He, false, ListOpts::default());
        assert_eq!(he3[0].label.as_str(), "Area 1 · 3 מקומות");
    }

    #[test]
    fn mixed_areas_each_get_a_header_in_the_existing_area_order() {
        // A x3 (newest), B x1, C x2 (oldest): the area order is that of each area's top place
        let places = vec![
            p(1, "a1", 1, 9_000), p(2, "a2", 1, 8_000), p(3, "a3", 1, 7_000),
            p(4, "b1", 2, 5_000),
            p(5, "c1", 3, 2_000), p(6, "c2", 3, 1_000),
        ];
        let lines = lines_of(&places, ListOpts::default());
        assert_eq!(kinds(&lines), [6, 0, 0, 0, 6, 0, 6, 0, 0], "a header per area, B's one place included; no lone list");
        assert_eq!(labels(&lines), ["Area 1 · 3 places", "a1", "a2", "a3", "Area 2 · 1 place", "b1", "Area 3 · 2 places", "c1", "c2"]);
        assert_eq!((lines[0].count, lines[4].count, lines[6].count), (3, 1, 2));
        // no hairline / gap hooks are left: the list is flat
        assert!(lines.iter().all(|l| !l.matched));
    }

    #[test]
    fn header_lines_do_not_count_toward_the_cap_of_twelve_place_lines() {
        // "Cap: 12 place lines in total; collapsed areas count as their header only".
        // A x8 (top place), B x1, C x5 = 14 places: more than 12, so C starts folded; A and B (one place) are open.
        let mut places = Vec::new();
        for i in 0..8 { places.push(p(i, &format!("A{i}"), 1, 900_000 - i)); }
        places.push(p(20, "B0", 2, 500_000));
        for i in 0..5 { places.push(p(30 + i, &format!("C{i}"), 3, 100_000 - i)); }
        let lines = lines_of(&places, ListOpts::default());
        assert_eq!(lines.iter().filter(|l| l.kind == 6).map(|l| (l.id, l.open)).collect::<Vec<_>>(), [(1, true), (2, true), (3, false)], "A (top area) is open, B has one place so it starts open, C is folded");
        assert_eq!(lines.iter().filter(|l| l.kind == 0).count(), 9, "A 8 + B 1; the folded C is its header only");
        assert_eq!(lines.iter().filter(|l| l.kind == 6).count(), 3, "3 headers, which do not count toward the 12");
        let c = lines.iter().find(|l| l.kind == 6 && l.id == 3).unwrap();
        assert_eq!((c.id, c.open, c.count, c.label.as_str()), (3, false, 5, "Area 3 · 5 places"));
        assert_eq!(lines.last().unwrap().label.as_str(), "Show all 14 places");
        // opening C: the cap fills around what is shown: 3 more places fit (12 - 9), the rest is "2 more in this area"
        let mut o = ListOpts::default();
        o.set_area(3, false, 0);
        let open = lines_of(&places, o.clone());
        assert_eq!(open.iter().filter(|l| l.kind == 0).count(), CAP_PLACES);
        assert_eq!(open.iter().find(|l| l.kind == 5).unwrap().label.as_str(), "2 more in this area");
        assert_eq!(open.len(), CAP_PLACES + 3 + 1 + 1, "12 places + 3 headers + the caption + Show all");
        // Show all: every place, every area open, a header each, nothing foldable
        let all = lines_of(&places, ListOpts { show_all: Some(-1), ..ListOpts::default() });
        assert_eq!((all.iter().filter(|l| l.kind == 0).count(), all.iter().filter(|l| l.kind == 6).count()), (14, 3));
        assert!(all.iter().all(|l| l.kind != 5) && all.iter().filter(|l| l.kind == 6).all(|l| l.open), "Show all opens every area");
    }

    #[test]
    fn a_two_area_list_has_headers_with_ranges() {
        let two = vec![p(1, "A", 1, 1_000), p(2, "B", 2, 61_000), p(3, "C", 2, 62_000)];
        let lines = lines_of(&two, ListOpts::default());
        // area 2 has the newest top place, so it leads
        assert_eq!(kinds(&lines), [6, 0, 0, 6, 0]);
        assert_eq!(labels(&lines), ["Area 2 · 2 places", "C", "B", "Area 1 · 1 place", "A"]);
        assert_eq!((lines[0].count, lines[0].time.as_str()), (2, range_text(61_000, 62_000).as_str()));
        assert_eq!((lines[3].count, lines[3].time.as_str()), (1, range_text(1_000, 1_000).as_str()));
    }

    #[test]
    fn past_the_cap_areas_start_folded_except_the_top_area_a_one_place_area_and_a_matched_area() {
        let mut places = Vec::new();
        for i in 0..10 { places.push(p(i, &format!("P{i:02}"), 1, 300_000 - i)); }
        for i in 10..20 { places.push(p(i, &format!("Q{i:02}"), 2, 200_000 - i)); }
        for i in 20..26 { places.push(p(i, &format!("R{i:02}"), 3, 100_000 - i)); }
        places.push(p(40, "S40", 4, 50_000));
        let lines = lines_of(&places, ListOpts::default());
        // Area 1 (top place) open, 2 and 3 folded, Area 4 has one place so it is open (folding saves nothing)
        let heads: Vec<(i32, i64, bool)> = lines.iter().filter(|l| l.kind == 6).map(|l| (l.kind, l.id as i64, l.open)).collect();
        assert_eq!(heads, [(6, 1, true), (6, 2, false), (6, 3, false), (6, 4, true)]);
        assert_eq!(lines.iter().filter(|l| l.kind == 0).count(), 11, "10 + 1; folded areas count as their header only");
        assert_eq!(lines.last().unwrap().label.as_str(), "Show all 27 places");
        // the range of a folded area stays visible on its header
        assert_eq!(lines.iter().find(|l| l.id == 2 && l.kind == 6).unwrap().time.as_str(), range_text(199_980, 199_990));
        // the user opens Area 2: two places fit under the 12 (10 + 2), the rest is "8 more in this area"; flipping again folds it
        let mut o = ListOpts::default();
        o.set_area(2, false, 0);
        let l2 = lines_of(&places, o.clone());
        assert_eq!(l2.iter().filter(|l| l.kind == 0).count(), CAP_PLACES);
        let more = l2.iter().find(|l| l.kind == 5).expect("an open area the cap cuts ends with a caption");
        assert_eq!((more.label.as_str(), more.id), ("8 more in this area", 2));
        o.set_area(2, true, 0);
        assert_eq!(lines_of(&places, o.clone()), lines);
        // Show all: every place, no folding, no captions, "Show fewer" at the end
        let all = lines_of(&places, ListOpts { show_all: Some(-1), ..ListOpts::default() });
        assert_eq!(all.iter().filter(|l| l.kind == 0).count(), 27);
        assert!(all.iter().all(|l| l.kind != 5 && l.kind != 2) && all.iter().filter(|l| l.kind == 6).all(|l| l.open));
        assert_eq!(all.last().unwrap().label.as_str(), "Show fewer");
        // a single area cut by the cap: its header, 12 places, the caption and the button
        let one: Vec<_> = (0..20).map(|i| p(i, &format!("P{i:02}"), 1, 1_000 + i)).collect();
        let l = lines_of(&one, ListOpts::default());
        assert_eq!(kinds(&l).iter().filter(|k| **k == 5).count(), 1);
        assert_eq!((l[0].kind, l[0].count, l[0].open), (6, 20, true), "the only area is the top area: open by default");
        assert_eq!(l.len(), 1 + CAP_PLACES + 1 + 1);
        // positions: headers are 32 px, everything else 28 px, stacked
        let mut y = 0;
        for (i, x) in lines.iter().enumerate() {
            if x.kind == 6 {
                y += if i == 0 { FIRST_GAP } else { HEADER_GAP };
            }
            assert_eq!((x.y, x.h), (y, if x.kind == 6 { 32 } else { 28 }));
            y += x.h;
        }
        assert_eq!((FIRST_GAP, HEADER_GAP), (4, 8), "4 px before the first header, 8 px before every other");
    }

    #[test]
    fn an_area_with_a_matched_place_is_open_pinned_and_its_places_are_never_cut_by_the_cap() {
        // 3 areas x 10 places = 30 > 12: unmatched areas fold. Area 3 (oldest) holds two matched places.
        let mut places = Vec::new();
        for i in 0..10 { places.push(p(i, &format!("P{i:02}"), 1, 300_000 - i)); }
        for i in 10..20 { places.push(p(i, &format!("Q{i:02}"), 2, 200_000 - i)); }
        for i in 20..30 { places.push(p(i, &format!("R{i:02}"), 3, 100_000 - i)); }
        places[28] = m(places[28].clone());
        places[29] = m(places[29].clone());
        let lines = lines_of(&places, ListOpts::default());
        let heads: Vec<(i32, i64, bool)> = lines.iter().filter(|l| l.kind == 6).map(|l| (l.kind, l.id as i64, l.open)).collect();
        // the matched area leads, is open and cannot fold; the top-place area is open too; the third folds
        // (the top place is the matched one, so the top-place area is the matched area too)
        assert_eq!(heads, [(6, 3, true), (6, 1, false), (6, 2, false)]);
        assert_eq!(lines[1].label.as_str(), "R28");
        assert_eq!(lines[2].label.as_str(), "R29");
        assert!(lines[1].matched && lines[2].matched && !lines[3].matched);
        // the cap fills around the two matched places: 2 + 10 more of the 12 are unmatched places, matched ones are never cut
        let shown = lines.iter().filter(|l| l.kind == 0).count();
        assert!(shown <= CAP_PLACES + 2 && lines.iter().filter(|l| l.matched).count() == 2);
    }

    #[test]
    fn an_area_mode_rule_marks_the_area_and_pins_no_single_place() {
        let places = vec![ma(p(1, "Alpha", 1, 2_000)), ma(p(2, "Beta", 1, 1_000)), p(3, "Gamma", 2, 500)];
        let lines = lines_of(&places, ListOpts::default());
        assert_eq!(lines[0].kind, 6);
        // no rule label anywhere, and no single place is bold (all of them would be)
        assert!(lines.iter().all(|l| !l.matched && l.tip.is_empty()), "no place line is emphasised");
        // but the area is marked: it sorts first and never folds
        assert_eq!(labels(&lines)[0], "Area 1 \u{b7} 2 places");
    }

    #[test]
    fn a_folded_matched_area_stays_folded_until_a_new_match_arrives_and_an_unmatched_fold_has_no_such_rule() {
        // area 1: two matched places (open by default, cannot be hidden by the cap); area 2: ten unmatched
        let mk = |matches: usize| {
            let mut v: Vec<_> = (0..10).map(|i| p(100 + i, &format!("Q{i}"), 2, 50_000 - i)).collect();
            for i in 0..matches {
                v.push(m(p(i as i64, &format!("W{i}"), 1, 90_000 + i as i64)));
            }
            v.extend((0..4).map(|i| p(200 + i, &format!("X{i}"), 3, 10_000 - i)));
            v
        };
        let head = |ls: &[PlaceLine], a: i64| ls.iter().find(|l| l.kind == 6 && l.id == a as i32).map(|l| (l.open, l.matches)).unwrap();
        let two = mk(2);
        let mut o = ListOpts::default();
        assert_eq!(head(&lines_of(&two, o.clone()), 1), (true, 2), "a matched area starts open");
        // the user folds it (the header showed 2 matches): it stays folded while nothing new matches
        o.set_area(1, true, 2);
        assert_eq!(head(&lines_of(&two, o.clone()), 1), (false, 2));
        assert_eq!(head(&lines_of(&two, o.clone()), 1), (false, 2), "still folded on the next build");
        // a third matched place arrives: the count went up, so it re-opens by itself
        let three = mk(3);
        assert_eq!(head(&lines_of(&three, o.clone()), 1), (true, 3));
        // the user folds it again (now remembered with 3): folded until a 4th
        o.set_area(1, true, 3);
        assert_eq!(head(&lines_of(&three, o.clone()), 1), (false, 3));
        assert_eq!(head(&lines_of(&mk(4), o.clone()), 1), (true, 4));
        // an unmatched area: the fold is just remembered, there is no re-open logic (more places do not open it)
        let mut u = ListOpts::default();
        assert_eq!(head(&lines_of(&two, u.clone()), 2), (false, 0), "past the cap an unmatched area starts folded");
        u.set_area(2, false, 0);
        assert!(head(&lines_of(&two, u.clone()), 2).0);
        u.set_area(2, true, 0);
        let mut more = two.clone();
        more.push(p(300, "Q-new", 2, 60_000));
        assert!(!head(&lines_of(&more, u), 2).0, "a new place in an unmatched area does not re-open it");
        // the list is hand-foldable even for a one-place area and below the cap
        let few = vec![p(1, "A", 1, 2_000), p(2, "B", 2, 1_000)];
        let mut f = ListOpts::default();
        f.set_area(2, true, 0);
        let ls = lines_of(&few, f);
        assert_eq!(kinds(&ls), [6, 0, 6], "the folded one-place area keeps its header and hides its place");
    }

    #[test]
    fn the_area_header_geometry_is_the_designers_tokens_and_the_rule_label_tokens_are_gone() {
        // the Rust positions mirror the Tokens; the.slint reads the tokens, so a token edit moves both
        let tokens = include_str!("../ui/tokens.slint");
        let val = |name: &str| {
            let line = tokens.lines().find(|l| l.contains(&format!("{name}:"))).unwrap_or_else(|| panic!("token {name}"));
            line.split(':').nth(1).unwrap().split(';').next().unwrap().trim().trim_end_matches("px").parse::<i32>().unwrap()
        };
        assert_eq!(val("area-head-h"), HEADER_H);
        assert_eq!(val("area-gap"), HEADER_GAP);
        assert_eq!(val("place-indent"), 16);
        assert_eq!(val("area-chev"), 12);
        let ui = include_str!("../ui/components.slint");
        // a place line is exactly the indent in from the list edge; the line's label carries "matches a rule"
        assert!(ui.contains("root.edge + Tokens.place-indent"));
        assert!(ui.contains("accessible-label: l.label"));
        // retired every rule-label token and string: nothing may come back
        let all = format!("{tokens}{ui}{}{}", include_str!("../ui/app.slint"), include_str!("../../warroom-core/src/i18n.rs"));
        for gone in ["match-bg", "match-bar", "rule-chip-size", "row-h-match", "RuleChip", "pl.rule", "pl.match\"", "pl.areaMatch", "card.meta", "popup-prio", "prio-text"] {
            assert!(!all.contains(gone), "{gone} is retired");
        }
    }

    #[test]
    fn hebrew_in_drops_the_article_only_for_the_allowlist_and_keeps_it_for_every_other_name() {
        assert_eq!(HE_DROP_ARTICLE, ["המפרץ", "הכרמל", "השפלה", "העמקים"]);
        for (name, want) in [("המפרץ", "במפרץ"), ("הכרמל", "בכרמל"), ("השפלה", "בשפלה"), ("העמקים", "בעמקים"), ("הרצליה", "בהרצליה"), ("הנגב", "בהנגב"), ("עוטף עזה", "בעוטף עזה")] {
            assert_eq!(he_in(name, false), want);
        }
        assert_eq!(he_in("השפלה", true), "ובשפלה");
        assert_eq!(he_in("Area 1", false), "ב\u{5be}Area 1", "a name that does not start with a Hebrew letter takes the maqaf form");
    }

    #[test]
    fn the_unknown_area_is_last_and_named() {
        let n = names();
        let places = vec![p(1, "Lost", UNKNOWN_AREA, 9_000_000), p(2, "Found", 4, 1_000)];
        let lines = place_lines(&places, &n, Lang::En, false, ListOpts::default());
        assert_eq!(labels(&lines), ["Area 4 · 1 place", "Found", "Unknown area · 1 place", "Lost"], "the unknown area is last");
        let crowd = vec![p(1, "Lost", UNKNOWN_AREA, 9_000_000), p(3, "Lost2", UNKNOWN_AREA, 8_000_000), p(2, "Found", 4, 1_000)];
        let lines = place_lines(&crowd, &n, Lang::En, false, ListOpts::default());
        assert_eq!(labels(&lines), ["Area 4 · 1 place", "Found", "Unknown area · 2 places", "Lost", "Lost2"], "the unknown area is last");
        assert_eq!(n.norm(99, 7), UNKNOWN_AREA);
        assert_eq!(n.norm(3, 7), 3);
        assert_eq!(n.label(UNKNOWN_AREA), "Unknown area");
    }

    #[test]
    fn a_matched_place_is_pinned_first_in_its_area_and_its_area_leads_the_list() {
        // area 1 is newer and bigger; the matched place is the OLDEST of area 2's ten places
        let mut places: Vec<_> = (0..10).map(|i| p(100 + i, &format!("Q{i}"), 2, 50_000 - i)).collect();
        places.push(m(p(150, "Watched", 2, 1_000)));
        places.extend((0..3).map(|i| p(i, &format!("P{i}"), 1, 90_000 - i)));
        let lines = lines_of(&places, ListOpts::default());
        assert_eq!(lines[0].label.as_str(), "Area 2 · 11 places", "the area with the matched place leads");
        assert_eq!(lines[1].label.as_str(), "Watched", "and the matched place is first in it");
        assert!(lines[1].matched);
        // the accessible name says "matches a rule" and never names it; no chip, bar or tint exists to assert
        assert_eq!(lines[1].tip.as_str(), "matches a rule");
        assert_eq!(place_lines(&places, &names(), Lang::He, false, ListOpts::default())[1].tip.as_str(), "תואם לכלל");
        assert!(lines.iter().filter(|l| l.matched).count() == 1);
        // no match: the order is the plain urgency order (area 1 first)
        places.iter_mut().for_each(|x| x.matched = false);
        let plain = lines_of(&places, ListOpts::default());
        assert_eq!(plain[0].label.as_str(), "Area 1 · 3 places");
        assert!(plain.iter().all(|l| !l.matched && l.tip.is_empty()));
    }

    #[test]
    fn in_a_long_list_an_area_with_a_matched_place_opens_by_itself_and_others_stay_closed() {
        // 14 areas x 10 places = 140 > 100: summaries only. Areas 5 and 9 each hold a matched place.
        let mut places = Vec::new();
        for a in 1..=14 {
            for i in 0..10 {
                let x = p(a * 100 + i, &format!("Place {a}-{i}"), a, 1_000 * (20 - a) + i);
                places.push(if (a == 5 || a == 9) && i == 9 { m(x) } else { x });
            }
        }
        let lines = place_lines(&places, &names(), Lang::En, false, ListOpts::default());
        let open: Vec<i64> = lines.iter().filter(|l| l.kind == 2).filter(|l| {
            let i = lines.iter().position(|x| std::ptr::eq(x, *l)).unwrap();
            lines.get(i + 1).is_some_and(|n| n.kind == 0)
        }).map(|l| l.id as i64).collect();
        assert_eq!(open.len(), 2, "both matched areas open, no other");
        assert!(open.contains(&5) && open.contains(&9));
        // the matched place is the first under its summary
        let i = lines.iter().position(|l| l.kind == 2 && l.id == 5).unwrap();
        assert_eq!((lines[i + 1].label.as_str(), lines[i + 1].matched), ("Place 5-9", true));
        // no header lines in a summary list
        assert!(lines.iter().all(|l| l.kind != 1));
        // no match: nothing opens
        places.iter_mut().for_each(|x| x.matched = false);
        let closed = place_lines(&places, &names(), Lang::En, false, ListOpts::default());
        assert!(closed.iter().all(|l| l.kind != 0));
    }

    #[test]
    fn the_matched_place_leads_the_row_and_the_card_headline_but_not_the_event_order() {
        let t = 1_700_000_000_000;
        let a = at(city(1, "שדרות", "Sderot", 1, "ev-a", 15), t);
        let b = at(city(2, "נתיבות", "Netivot", 1, "ev-a", 30), t - 5_000);
        let mut watched = b.clone();
        watched.matched = true;
        // another event, less urgent than ev-a's top place (an early warning)
        let other = at(early(city(9, "חיפה", "Haifa", 3, "ev-b", 60)), t - 1_000);
        let plain = vec![a.clone(), b.clone(), other.clone()];
        let pinned = vec![a.clone(), watched.clone(), other.clone()];
        let ev_plain = group_events(&plain, t + 5_000, Lang::En);
        let ev_pinned = group_events(&pinned, t + 5_000, Lang::En);
        // collapsed row: no match leads with the most urgent (newest) place; a match leads with it
        assert_eq!(ev_plain[0].cities[0].en, "Sderot");
        assert_eq!(ev_pinned[0].cities[0].en, "Netivot");
        let cities = CityIndex::default();
        let rows = active_rows(&ev_pinned, None, Lang::En, &cities, t + 5_000, &|_| false);
        assert_eq!(rows[0].place.as_str(), "Netivot");
        let rows = active_rows(&ev_plain, None, Lang::En, &cities, t + 5_000, &|_| false);
        assert_eq!(rows[0].place.as_str(), "Sderot");
        // the event order and state still come from the most urgent place
        assert_eq!(ev_pinned.iter().map(|e| e.key).collect::<Vec<_>>(), ev_plain.iter().map(|e| e.key).collect::<Vec<_>>());
        assert_eq!(ev_pinned[0].urgent.en, "Sderot");
        assert_eq!((ev_pinned[0].state, ev_pinned[0].priority), (ev_plain[0].state, ev_plain[0].priority));
        // card headline: the matched place
        let names = names();
        let places = places_of_cities(ev_pinned[0].cities.iter().copied(), t + 5_000, Lang::En, &names);
        assert_eq!(card_others(&places, &names, Lang::En, false).place, "Netivot");
        let places = places_of_cities(ev_plain[0].cities.iter().copied(), t + 5_000, Lang::En, &names);
        assert_eq!(card_others(&places, &names, Lang::En, false).place, "Sderot");
    }

    #[test]
    fn nationwide_and_huge_lists_show_area_summaries_sorted_and_open_one_area_at_a_time() {
        let mut places = Vec::new();
        for a in 1..=14 {
            for i in 0..10 {
                places.push(p(a * 100 + i, &format!("Place {a}-{i}"), a, 1_000 * (20 - a) + i));
            }
        }
        let n = names();
        let lines = place_lines(&places, &n, Lang::En, true, ListOpts::default());
        // 12 areas, then "Show all 14 areas"
        assert_eq!(lines.iter().filter(|l| l.kind == 2).count(), 12);
        assert!(lines.iter().all(|l| l.kind != 0));
        assert_eq!(lines.last().unwrap().label.as_str(), "Show all 14 areas");
        // the area of the newest top place leads, and it shows its time range
        assert_eq!(lines[0].label.as_str(), "Area 1");
        assert_eq!(lines[0].time.as_str(), range_text(19_000, 19_009));
        // opening an area shows its places under it (12 at most)
        let open = place_lines(&places, &n, Lang::En, true, ListOpts { show_all: None, open_area: Some(2), ..ListOpts::default() });
        let i = open.iter().position(|l| l.kind == 2 && l.id == 2).unwrap();
        assert_eq!(open[i + 1].kind, 0);
        assert_eq!(open.iter().filter(|l| l.kind == 0).count(), 10);
        // a list over 100 places is summary-only even when it is not nationwide
        assert!(place_lines(&places, &n, Lang::En, false, ListOpts::default()).iter().all(|l| l.kind != 0));
    }

    #[test]
    fn only_places_that_arrive_after_the_list_opened_are_fresh() {
        let mut seen = HashSet::new();
        let places = vec![p(1, "A", 1, 1_000), p(2, "B", 1, 2_000)];
        let mut lines = lines_of(&places, ListOpts::default());
        mark_fresh(&mut lines, &mut seen, true);
        assert!(lines.iter().all(|l| !l.fresh));
        let mut more = places.clone();
        more.push(p(3, "C", 1, 3_000));
        let mut lines = lines_of(&more, ListOpts::default());
        mark_fresh(&mut lines, &mut seen, false);
        assert_eq!(lines.iter().filter(|l| l.fresh).count(), 1);
        let mut again = lines_of(&more, ListOpts::default());
        mark_fresh(&mut again, &mut seen, false);
        assert!(again.iter().all(|l| !l.fresh));
    }

    #[test]
    fn an_upgraded_early_card_names_the_threat_the_place_carries_now() {
        let rockets = Some(ThreatKind::RedAlert);
        assert_eq!(card_threat(ThreatKind::EarlyWarning, 0, rockets), ThreatKind::RedAlert);
        assert_eq!(card_threat(ThreatKind::EarlyWarning, 2, rockets), ThreatKind::RedAlert);
        // still early, over, or not on the board: the alert's own threat
        assert_eq!(card_threat(ThreatKind::EarlyWarning, 1, rockets), ThreatKind::EarlyWarning);
        assert_eq!(card_threat(ThreatKind::EarlyWarning, 3, rockets), ThreatKind::EarlyWarning);
        assert_eq!(card_threat(ThreatKind::EarlyWarning, 0, None), ThreatKind::EarlyWarning);
        assert_eq!(card_threat(ThreatKind::EarlyWarning, 0, Some(ThreatKind::EarlyWarning)), ThreatKind::EarlyWarning);
        // an active card is never changed
        assert_eq!(card_threat(ThreatKind::HostileAircraft, 0, rockets), ThreatKind::HostileAircraft);
    }

    /// A minute boundary, so +59 s stays in the minute and +60 s leaves it in any time zone.
    const T0: i64 = 1_700_000_000_000 / 60_000 * 60_000;

    #[test]
    fn a_group_in_one_minute_shows_one_time_and_a_longer_one_shows_the_range() {
        let hm = |ms: i64| crate::clock_hm(ms);
        let iso_hm = |ms: i64| format!("\u{2066}{}\u{2069}", hm(ms));
        let rng = |a: i64, b: i64| format!("\u{2066}{}\u{2013}{}\u{2069}", hm(a), hm(b));
        // one minute: pre "at " / "ב־" + "08:41" (two fields), and the spoken form
        let (pre, time, spoken) = at_texts(Lang::En, T0, T0 + 59_000);
        assert_eq!((pre.as_str(), time.as_str()), ("at ", iso_hm(T0).as_str()));
        assert_eq!(spoken, format!("Alert at {}", iso_hm(T0)));
        let (pre, time, _) = at_texts(Lang::He, T0, T0);
        assert_eq!((pre.as_str(), time.as_str()), ("ב\u{5be}", iso_hm(T0).as_str()));
        // more than one minute: no pre, the bare range, LTR-isolated in Hebrew too, never seconds
        for lang in [Lang::En, Lang::He] {
            let (pre, time, spoken) = at_texts(lang, T0, T0 + 125_000);
            assert_eq!(pre, "");
            assert_eq!(time, rng(T0, T0 + 125_000));
            assert!(time.starts_with('\u{2066}') && time.ends_with('\u{2069}') && time.contains('\u{2013}'));
            assert_eq!(time.chars().count(), 11 + 2, "HH:MM-HH:MM and nothing else: {time}");
            assert!(spoken.contains(&hm(T0)) && spoken.contains(&hm(T0 + 125_000)));
        }
        assert_eq!(at_texts(Lang::He, T0, T0 + 125_000).2, format!("התרעות בין {} ל\u{5be}{}", iso_hm(T0), iso_hm(T0 + 125_000)));
        assert_eq!(at_texts(Lang::En, T0, T0 + 125_000).2, format!("Alerts from {} to {}", iso_hm(T0), iso_hm(T0 + 125_000)));
        // the order of the arguments does not matter; a missing time is ignored, none at all hides it
        assert_eq!(at_texts(Lang::En, T0 + 125_000, T0), at_texts(Lang::En, T0, T0 + 125_000));
        assert_eq!(at_texts(Lang::En, 0, T0), at_texts(Lang::En, T0, T0));
        assert_eq!(at_texts(Lang::He, 0, 0), (String::new(), String::new(), String::new()));
        // the card says the same range, with the age counted from the latest alert
        let (when, spoken) = card_when(Lang::En, T0, T0 + 125_000, T0 + 125_000 + 61_000);
        assert_eq!(when, format!("Alerts {} \u{b7} 1 min ago", rng(T0, T0 + 125_000)));
        assert_eq!(spoken, format!("Alerts from {} to {}, 1 minute ago", iso_hm(T0), iso_hm(T0 + 125_000)));
        let (when, spoken) = card_when(Lang::He, T0, T0 + 125_000, T0 + 125_000 + 180_000);
        assert_eq!(when, format!("התרעות {} \u{b7} לפני 3 דק\u{5f3}", rng(T0, T0 + 125_000)));
        assert_eq!(spoken, format!("התרעות בין {} ל\u{5be}{}, לפני 3 דקות", iso_hm(T0), iso_hm(T0 + 125_000)));
        assert_eq!(card_when(Lang::He, T0, T0 + 125_000, T0 + 125_000).0, format!("התרעות {} \u{b7} עכשיו", rng(T0, T0 + 125_000)));
        assert!(card_when(Lang::En, T0, T0 + 59_000, T0).0.starts_with("Alert at "), "one minute keeps the single time");
        assert_eq!(card_when(Lang::En, 0, 0, T0), (String::new(), String::new()));
    }

    /// a missing or 0 ms time hides every time segment and its separator and age; a real alert at
    /// 00:00:41 local time still shows its time.
    #[test]
    fn a_missing_time_hides_every_time_segment_but_a_real_00_00_41_shows() {
        use chrono::TimeZone;
        let t41 = chrono::Local.with_ymd_and_hms(2026, 11, 29, 0, 0, 41).unwrap().timestamp_millis();
        for lang in [Lang::En, Lang::He] {
            // none: row pre/time/spoken, card text/spoken (no separator, no age), Details stamp
            assert_eq!(at_texts(lang, 0, 0), (String::new(), String::new(), String::new()));
            assert_eq!(card_when(lang, 0, 0, t41 + 300_000), (String::new(), String::new()));
            assert_eq!(card_stamp_full(lang, 0), "");
            // 00:00:41 is a real time
            let (pre, time, spoken) = at_texts(lang, t41, t41);
            assert!(time.contains("00:00") && !pre.is_empty() && !spoken.is_empty(), "{time}");
            let (when, spoken) = card_when(lang, t41, t41, t41 + 30_000);
            assert!(when.contains("00:00") && spoken.contains("00:00"), "{when}");
            assert_eq!(card_stamp_full(lang, t41), tr(lang, "card.when_at").replace("{t}", &stamp_text(t41)));
            assert!(card_stamp_full(lang, t41).contains("00:00:41"));
        }
        // the row's spoken label has no time phrase and no "unknown" when the time is missing
        let board = vec![at(city(1, "נתיבות", "Netivot", 1, "ev-a", 30), 0)];
        let r = &rows_for(&board, 5_000)[0];
        assert!(r.at_a11y.is_empty() && r.at_time.is_empty() && r.at_pre.is_empty());
    }

    #[test]
    fn a_collapsed_row_and_the_card_take_their_time_from_the_whole_group() {
        let mut a = at(city(1, "p1", "P1", 1, "a", 30), T0);
        let mut b = at(city(2, "p2", "P2", 1, "a", 30), T0 + 130_000);
        a.receipt_ms = T0;
        b.receipt_ms = T0;
        let board = vec![a, b];
        let events = group_events(&board, T0 + 140_000, Lang::En);
        assert_eq!(events.len(), 1);
        let rows = active_rows(&events, None, Lang::En, &CityIndex::default(), T0 + 140_000, &|_| false);
        assert_eq!((rows[0].at_pre.as_str(), rows[0].at_time.as_str()), ("", range_text(T0, T0 + 130_000).as_str()));
        assert_eq!(rows[0].at_time.matches(':').count(), 2, "no seconds on a collapsed row");
        // one minute: the single time
        let board = vec![at(city(1, "p1", "P1", 1, "a", 30), T0), at(city(2, "p2", "P2", 1, "a", 30), T0 + 20_000)];
        let events = group_events(&board, T0 + 30_000, Lang::He);
        let rows = active_rows(&events, None, Lang::He, &CityIndex::default(), T0 + 30_000, &|_| false);
        assert_eq!(rows[0].at_pre.as_str(), "ב\u{5be}");
        // the card's span covers every place
        let names = names();
        let places = places_of_cities(events[0].cities.iter().copied(), T0, Lang::En, &names);
        let top = card_others(&places, &names, Lang::En, false).top.unwrap();
        assert_eq!((top.first_ms, top.last_ms), (T0, T0 + 20_000));
    }

    fn alert_of(id: &str, threat: ThreatKind, prio: AlertPriority, rx_ms: i64) -> warroom_core::Alert {
        warroom_core::Alert {
            id: id.into(),
            notification_id: None,
            time_ms: rx_ms,
            receipt_ms: rx_ms,
            threat,
            feed_id: Some(0),
            city_names_he: Vec::new(),
            cities: Vec::new(),
            is_drill: false,
            is_nationwide: false,
            system_text: None,
            priority: prio,
            matched_rule_id: None,
        }
    }

    fn alert_with(id: &str, threat: ThreatKind, rx_ms: i64, place_ids: &[i64]) -> warroom_core::Alert {
        let mut a = alert_of(id, threat, AlertPriority::High, rx_ms);
        a.cities = place_ids
            .iter()
            .map(|&n| warroom_core::City { id: n, he: format!("p{n}"), en: format!("P{n}"), ar: String::new(), ru: String::new(), es: String::new(), area: 1, countdown: 30, lat: 0.0, lng: 0.0 })
            .collect();
        a
    }

    /// A board with a live active event (place 1, alert "live"), a finished event (place 2, alert "done",
    /// cleared) and the queue holding one card for each.
    fn d266_fixture() -> (Vec<ActiveCity>, Vec<warroom_core::Alert>) {
        let mut over = at(city(2, "p2", "P2", 1, "done", 30), T0);
        over.cleared_at_ms = Some(T0 + 20_000);
        let live = at(city(1, "p1", "P1", 1, "live", 30), T0 + 3 * W);
        let popups = vec![alert_with("done", ThreatKind::RedAlert, T0, &[2]), alert_with("live", ThreatKind::RedAlert, T0 + 3 * W, &[1])];
        (vec![over, live], popups)
    }

    /// Events and header counts for a board built by really applying alert messages.
    fn board_events(alerts: &[warroom_core::Alert], now: i64) -> (Vec<ActiveCity>, usize, Counts) {
        let mut board = warroom_core::ActiveBoard::default();
        for a in alerts {
            board.apply_alert(a);
        }
        let active: Vec<ActiveCity> = board.cities().cloned().collect();
        let events = group_events(&active, now, Lang::En);
        let n = counts(&events, None);
        (active.clone(), events.len(), n)
    }

    #[test]
    fn two_different_threats_at_one_place_are_two_live_events_and_the_header_says_two() {
        // Regression: rockets at Netivot, then hostile aircraft that also includes Netivot.
        let now = T0 + 10_000;
        let rockets = alert_with("rk", ThreatKind::RedAlert, T0, &[1]);
        let aircraft = alert_with("ha", ThreatKind::HostileAircraft, T0 + 5_000, &[1, 2]);
        let (_, events, n) = board_events(&[rockets.clone(), aircraft.clone()], now);
        assert_eq!((events, n.active), (2, 2));
        // an alert at a separate place still counts (a third threat, so it is not part of either event)
        let tlv = alert_with("tl", ThreatKind::TerrorInfiltration, T0 + 8_000, &[3]);
        let (_, events, n) = board_events(&[rockets, aircraft, tlv], now);
        assert_eq!((events, n.active), (3, 3));
    }

    #[test]
    fn the_same_threat_at_the_same_place_inside_the_group_window_is_still_one_event() {
        let now = T0 + 20_000;
        let a = alert_with("a", ThreatKind::RedAlert, T0, &[1]);
        let b = alert_with("b", ThreatKind::RedAlert, T0 + 10_000, &[1, 2]);
        let (active, events, n) = board_events(&[a, b], now);
        assert_eq!((events, n.active), (1, 1));
        assert_eq!(active.len(), 2, "one entry per place");
    }

    #[test]
    fn clearing_the_place_of_one_event_leaves_the_other_event_live() {
        let now = T0 + 20_000;
        let rockets = alert_with("rk", ThreatKind::RedAlert, T0, &[1]);
        let aircraft = alert_with("ha", ThreatKind::HostileAircraft, T0 + 5_000, &[2]);
        let clear = alert_with("cl", ThreatKind::AllClear, T0 + 15_000, &[1]);
        let (_, events, n) = board_events(&[rockets, aircraft, clear], now);
        assert_eq!(events, 2, "the finished one keeps its row for the hold");
        assert_eq!(n.active, 1, "only the aircraft event is live");
    }

    #[test]
    fn d266_a_finished_card_leaves_when_a_live_card_arrives() {
        let now = T0 + 3 * W + 1_000;
        // before the live alert: the finished card is alone and keeps its slot
        let (board, popups) = d266_fixture();
        let events = group_events(&board[..1], now, Lang::En);
        let plan = plan_cards(&popups[..1], &events, now);
        assert_eq!(plan.order.len(), 1);
        assert!(plan.drop.is_empty());
        assert_eq!(plan.finished, vec!["done".to_string()]);
        // the live alert arrives: the finished card is dropped, the pager has one page
        let events = group_events(&board, now, Lang::En);
        let plan = plan_cards(&popups, &events, now);
        assert_eq!(plan.drop, vec!["done".to_string()]);
        assert_eq!(plan.order.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), vec!["live"]);
        assert!(plan.finished.is_empty(), "no 10 s timer runs for a card that is being dropped");
    }

    #[test]
    fn d266_a_finished_card_is_dropped_when_a_live_card_was_already_queued() {
        // the live card is queued first; the other event finishes later (its card turns Event over)
        let now = T0 + 3 * W + 1_000;
        let mut board = d266_fixture().0;
        board[0].cleared_at_ms = None;
        let popups = d266_fixture().1;
        let plan = plan_cards(&popups, &group_events(&board, now, Lang::En), now);
        assert!(plan.drop.is_empty(), "two live cards: nothing to drop");
        assert_eq!(plan.order.len(), 2);
        board[0].cleared_at_ms = Some(T0 + 20_000);
        let plan = plan_cards(&popups, &group_events(&board, now, Lang::En), now);
        assert_eq!(plan.drop, vec!["done".to_string()]);
        assert_eq!(plan.order.len(), 1);
    }

    #[test]
    fn d266_early_and_stay_nearby_cards_also_drop_finished_cards_and_are_never_dropped() {
        let now = T0 + 3 * W + 1_000;
        let (mut board, popups) = d266_fixture();
        // the live one is a Stay nearby (past its shelter window)
        board[1].vivid_end_ms = T0;
        let plan = plan_cards(&popups, &group_events(&board, now, Lang::En), now);
        assert_eq!((plan.drop, plan.order.len()), (vec!["done".to_string()], 1));
        // the live one is an early warning
        let (mut board, popups) = d266_fixture();
        board[1] = early(board[1].clone());
        let plan = plan_cards(&popups, &group_events(&board, now, Lang::En), now);
        assert_eq!((plan.drop, plan.order.len()), (vec!["done".to_string()], 1));
        // an early warning that left the board is still a live card: never in `drop`
        let gone = vec![alert_with("gone-early", ThreatKind::EarlyWarning, T0, &[9]), alert_with("done", ThreatKind::RedAlert, T0, &[2])];
        let events = group_events(&board[..1], now, Lang::En);
        let plan = plan_cards(&gone, &events, now);
        assert_eq!(plan.drop, vec!["done".to_string()]);
        assert_eq!(plan.order.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), vec!["gone-early"]);
        // every live card of any kind survives, however many finished ones there are
        let many: Vec<_> = (0..5).map(|i| alert_with(&format!("f{i}"), ThreatKind::RedAlert, T0, &[2])).chain(popups.iter().cloned()).collect();
        let plan = plan_cards(&many, &group_events(&d266_fixture().0, now, Lang::En), now);
        assert!(plan.order.iter().any(|a| a.id == "live"));
        assert!(!plan.drop.contains(&"live".to_string()));
    }

    #[test]
    fn d266_the_board_row_and_history_source_are_not_touched_by_the_plan() {
        // The plan only reads the board. The finished event is still a row in the ✓ state for its hold
        // and then it moves to Earlier (the hold is the board's, not the card's).
        let now = T0 + 3 * W + 1_000;
        let (board, popups) = d266_fixture();
        let events = group_events(&board, now, Lang::En);
        let plan = plan_cards(&popups, &events, now);
        assert_eq!(plan.drop, vec!["done".to_string()]);
        let done = events.iter().find(|e| e.key == "done").expect("the finished event keeps its row");
        assert_eq!(urgency_of(done.cities[0], now).state, 3, "✓ state");
        assert_eq!(board[0].cleared_at_ms, Some(T0 + 20_000), "board entry untouched");
    }

    #[test]
    fn an_early_warning_upgraded_to_active_is_one_card_not_a_pager() {
        // early warning for places 1 and 2, then the active alert for the same places.
        // The board now holds only the active message; the early message is still queued as a card.
        let board = vec![at(city(1, "p1", "P1", 1, "act", 30), T0 + 5_000), at(city(2, "p2", "P2", 1, "act", 30), T0 + 5_000)];
        let popups = vec![alert_with("early", ThreatKind::EarlyWarning, T0, &[1, 2]), alert_with("act", ThreatKind::RedAlert, T0 + 5_000, &[1, 2])];
        let events = group_events(&board, T0 + 6_000, Lang::En);
        let cards: Vec<&str> = card_order_in(&popups, &events, T0 + 6_000).iter().map(|a| a.id.as_str()).collect();
        assert_eq!(cards, vec!["act"], "one event, one card (no 1/2)");
        // acking the card closes the event's hidden message too
        assert_eq!(popup_siblings(&popups, &events, "act").len(), 2);
    }

    #[test]
    fn a_second_message_of_the_same_event_is_not_a_second_card_but_a_different_event_is() {
        let board = vec![
            at(city(1, "p1", "P1", 1, "m1", 30), T0),
            at(city(2, "p2", "P2", 1, "m2", 30), T0 + 20_000),
            // a different threat in the same minute is its own event
            { let mut c = at(city(3, "p3", "P3", 1, "m3", 30), T0 + 25_000); c.threat = ThreatKind::HostileAircraft; c },
        ];
        let popups = vec![
            alert_with("m1", ThreatKind::RedAlert, T0, &[1]),
            alert_with("m2", ThreatKind::RedAlert, T0 + 20_000, &[2]),
            alert_with("m3", ThreatKind::HostileAircraft, T0 + 25_000, &[3]),
        ];
        let events = group_events(&board, T0 + 30_000, Lang::En);
        let cards = card_order_in(&popups, &events, T0 + 30_000);
        assert_eq!(cards.len(), 2, "m1 and m2 are one event; m3 is another");
        // an early warning for places that are still early stays its own card beside the active one
        let board = vec![at(city(1, "p1", "P1", 1, "act", 30), T0 + 5_000), at(early(city(2, "p2", "P2", 1, "early", 30)), T0)];
        let popups = vec![alert_with("early", ThreatKind::EarlyWarning, T0, &[2]), alert_with("act", ThreatKind::RedAlert, T0 + 5_000, &[1])];
        let events = group_events(&board, T0 + 6_000, Lang::En);
        assert_eq!(card_order_in(&popups, &events, T0 + 6_000).len(), 2);
    }

    #[test]
    fn the_card_queue_and_the_sidebar_rows_share_one_order_on_a_mixed_set() {
        use AlertPriority::{High, Medium as Normal};
        let step = W + 60_000; // every alert is an event of its own
        let mk = |id: &str, n: i64, threat: ThreatKind, prio: AlertPriority, k: i64| {
            let mut c = at(city(n, &format!("p{n}"), &format!("P{n}"), 1, id, 30), T0 + k * step);
            c.threat = threat;
            c.priority = prio;
            c.vivid_end_ms = i64::MAX / 2; // still inside the shelter window
            if threat == ThreatKind::EarlyWarning {
                c = early(c);
            }
            c
        };
        // arrival order (oldest first): a normal active, a high early, a high active, a normal early, a normal active (newest)
        let board = vec![
            mk("a1", 1, ThreatKind::RedAlert, Normal, 0),
            mk("e2", 2, ThreatKind::EarlyWarning, High, 1),
            mk("a3", 3, ThreatKind::HostileAircraft, High, 2),
            mk("e4", 4, ThreatKind::EarlyWarning, Normal, 3),
            mk("a5", 5, ThreatKind::TerrorInfiltration, Normal, 4),
        ];
        let now = T0 + 5 * step;
        let popups: Vec<_> = board
            .iter()
            .map(|c| alert_of(&c.alert_id, c.threat, c.priority, c.anchor_ms))
            .collect();
        let events = group_events(&board, now, Lang::En);
        let sidebar: Vec<&str> = events.iter().map(|e| e.key).collect();
        let cards: Vec<&str> = card_order(&popups, &board, now, Lang::En).iter().map(|a| a.id.as_str()).collect();
        let _ = &sidebar;
        // The pop-up queue: rule priority first, then arrival order, oldest first.
        assert_eq!(cards, vec!["e2", "a3", "a1", "e4", "a5"]);
        assert_eq!(sidebar, vec!["a3", "a5", "a1", "e2", "e4"]);
        // an early warning that was upgraded moves to its active place on both
        let mut upgraded = board.clone();
        upgraded[1] = at(city(2, "p2", "P2", 1, "e2", 30), T0 + step);
        upgraded[1].vivid_end_ms = i64::MAX / 2;
        let events = group_events(&upgraded, now, Lang::En);
        let sidebar: Vec<&str> = events.iter().map(|e| e.key).collect();
        let cards: Vec<&str> = card_order(&popups, &upgraded, now, Lang::En).iter().map(|a| a.id.as_str()).collect();
        // The upgraded early warning is now an active card; the queue stays priority first, oldest first.
        assert_eq!(cards, vec!["e2", "a3", "a1", "e4", "a5"]);
        let _ = &sidebar;
        // places use the same comparator
        let ucmp = |a: &PlaceIn<'_>, b: &PlaceIn<'_>| urgency_cmp(
            &Urgency { state: a.state, priority: a.priority, stamp_ms: a.stamp_ms },
            &Urgency { state: b.state, priority: b.priority, stamp_ms: b.stamp_ms },
        );
        let (act, ear) = (place(1, "A", 1, 0, High, 1), place(2, "B", 1, 1, High, 9));
        assert_eq!(ucmp(&act, &ear), Ordering::Less);
        assert_eq!(place_cmp(Lang::En, &act, &ear), Ordering::Less);
    }

    #[test]
    fn an_open_row_lists_the_places_of_every_alert_message_of_its_event() {
        // The row is keyed by the first message; places that arrive in later messages still belong to it.
        let msg = |id: i64, alert: &str, at_ms: i64| rx(city(id, &format!("p{id}"), &format!("P{id}"), 1, alert, 30), at_ms);
        let board = vec![msg(1, "a", 0), msg(2, "a", 0), msg(3, "b", 60_000), msg(4, "c", 3 * 60_000)];
        let cities = CityIndex::default();
        let (places, nationwide) =
            places_for_key("a", &group_events(&board, 1_000_000_000, Lang::En), None, &[], &cities, &names(), 1_000_000_000, Lang::En).expect("the event is live");
        assert!(!nationwide);
        let mut ids: Vec<i64> = places.iter().map(|p| p.id).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        // a message that is not the first one is not a row of its own
        assert!(places_for_key("b", &group_events(&board, 1_000_000_000, Lang::En), None, &[], &cities, &names(), 1_000_000_000, Lang::En).is_none());
    }

    #[test]
    fn alerts_of_one_threat_form_one_event_inside_ten_minutes_of_the_first_and_a_new_one_after() {
        let msg = |id: i64, alert: &str, at_ms: i64| rx(city(id, &format!("p{id}"), &format!("P{id}"), 1, alert, 30), at_ms);
        let n = 1_000_000_000;
        // exactly 10:00 after the first alert: the same event, keyed by the first message
        let board = vec![msg(1, "a", 0), msg(2, "b", W)];
        let ev = group_events(&board, n, Lang::En);
        assert_eq!((ev.len(), ev[0].cities.len(), ev[0].key), (1, 2, "a"));
        // 10:00 and 1 ms: a new event
        let board = vec![msg(1, "a", 0), msg(2, "b", W + 1)];
        assert_eq!(group_events(&board, n, Lang::En).len(), 2);
        // later members never extend the window: b joins at 6 min, c at 12 min starts a new event
        let board = vec![msg(1, "a", 0), msg(2, "b", 6 * 60_000), msg(3, "c", 12 * 60_000)];
        let ev = group_events(&board, n, Lang::En);
        assert_eq!(ev.len(), 2);
        assert!(ev.iter().any(|e| e.key == "a" && e.cities.len() == 2));
        assert!(ev.iter().any(|e| e.key == "c" && e.cities.len() == 1));
        // another threat or a drill never joins
        let mut other = msg(4, "d", 1_000);
        other.threat = ThreatKind::HostileAircraft;
        let mut drill = msg(5, "e", 1_000);
        drill.is_drill = true;
        let board = vec![msg(1, "a", 0), other, drill];
        assert_eq!(group_events(&board, n, Lang::En).len(), 3);
        // a row of a merged event shows its areas
        let mut two = msg(2, "b", 60_000);
        two.area = 2;
        let three = msg(3, "b", 60_000); // the same message also names a place of area 1, so it joins the event
        let board = vec![msg(1, "a", 0), two.clone(), three];
        let events = group_events(&board, n, Lang::En);
        let cities = CityIndex::default();
        let rows = active_rows(&events, None, Lang::En, &cities, n, &|_| false);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].multi);
        // while a message that shares no area is an event of its own
        assert_eq!(group_events(&[msg(1, "a", 0), two], n, Lang::En).len(), 2);
    }

    fn texts(o: &CardOthers) -> Vec<&str> {
        o.names.iter().map(|n| n.text.as_str()).collect()
    }

    #[test]
    fn the_card_list_orders_matched_first_then_urgency_and_caps_at_six_names() {
        let n = names();
        // 9 places in one area: no match -> the plain urgency order (newest first), 6 names, "+3 more", control shown (names hidden)
        let places: Vec<_> = (1..=9).map(|i| p(i, &format!("P{i}"), 1, 1_000 + i)).collect();
        let o = card_others(&places, &n, Lang::En, false);
        assert_eq!(texts(&o), ["P9", "P8", "P7", "P6", "P5", "P4"], "capped at 6, newest first");
        assert_eq!((o.tail.as_str(), o.hidden, o.lines), ("+3 more", 3, 1));
        assert_eq!(o.where_text, "9 places \u{b7} Area 1");
        assert!(o.names.iter().all(|x| !x.matched));
        // a rule match is first whatever its age or state, and is flagged for the 600 weight
        let mut with: Vec<_> = places.clone();
        with[0] = m(with[0].clone());
        let o = card_others(&with, &n, Lang::En, false);
        assert_eq!(texts(&o)[0], "P1");
        assert!(o.names[0].matched && o.names[1..].iter().all(|x| !x.matched));
        // matched places order among themselves by the same comparator: state, then rule/alert priority, then newest
        let mut two = places.clone();
        two[2] = m(place(3, "P3", 1, 0, AlertPriority::Critical, 1_003));
        two[5] = m(place(6, "P6", 1, 0, AlertPriority::Low, 9_999));
        let o = card_others(&two, &n, Lang::En, false);
        assert_eq!(&texts(&o)[..2], ["P3", "P6"], "the higher rule priority leads even though P6 is newer");
        // the Hebrew tail
        let o = card_others(&places, &n, Lang::He, false);
        assert_eq!(o.tail, "ועוד 3");
        assert_eq!(o.where_text, "9 מקומות \u{b7} Area 1");
    }

    #[test]
    fn the_card_list_counts_hidden_places_exactly_and_the_where_summary_follows_the_spec() {
        let n = names();
        for total in 1..=12usize {
            let places: Vec<_> = (1..=total as i64).map(|i| p(i, &format!("P{i}"), 1, 1_000 + i)).collect();
            let o = card_others(&places, &n, Lang::En, false);
            assert_eq!(o.names.len() + o.hidden, total, "names + hidden = places ({total})");
            if o.hidden == 0 {
                assert!(o.tail.is_empty());
            } else {
                assert_eq!(o.tail, format!("+{} more", o.hidden), "the tail counts exactly what is not named ({total})");
            }
            // one area: the control shows only when some names are hidden
            assert_eq!(o.where_text.is_empty(), o.hidden == 0, "{total} places in one area");
        }
        // one place and two places in one area: the list says it all, no control
        let two: Vec<_> = (1..=2).map(|i| p(i, &format!("P{i}"), 1, i)).collect();
        assert_eq!(card_others(&two, &n, Lang::En, false).where_text, "");
        // two areas: the control shows even when every name is shown, with the count of areas
        let areas = vec![p(1, "A", 1, 3), p(2, "B", 2, 2)];
        let o = card_others(&areas, &n, Lang::En, false);
        assert_eq!((o.hidden, o.where_text.as_str()), (0, "2 places \u{b7} 2 areas"));
        assert_eq!(card_others(&areas, &n, Lang::He, false).where_text, "2 מקומות \u{b7} 2 אזורים");
        // nationwide: no list, the control carries the count
        let o = card_others(&areas, &n, Lang::En, true);
        assert!(o.names.is_empty() && o.tail.is_empty());
        assert_eq!(o.where_text, "Nationwide \u{b7} 2 places");
        assert_eq!(card_others(&areas, &n, Lang::He, true).where_text, "בכל הארץ \u{b7} 2 מקומות");
        assert!(card_others(&[], &n, Lang::En, false).top.is_none());
    }

    #[test]
    fn the_card_list_never_passes_two_lines_even_with_long_names_at_300_px() {
        let n = names();
        let long_en = ["Beer Sheva - North and the Industrial Zone", "Kiryat Gat - Eastern Neighbourhoods", "Ashkelon - South and Marina", "Rishon LeZion - East", "Modiin - Maccabim - Reut", "Kfar Saba - West"];
        let long_he = ["באר שבע - צפון והאזור התעשייתי", "קריית גת - שכונות מזרחיות", "אשקלון - דרום ומרינה", "ראשון לציון - מזרח", "מודיעין מכבים רעות", "כפר סבא - מערב"];
        for (lang, names_list) in [(Lang::En, long_en), (Lang::He, long_he)] {
            let places: Vec<_> = (0..14).map(|i| p(i as i64, names_list[i % 6], 1, 1_000 + i as i64)).collect();
            for width in [300.0f32, 392.0] {
                let o = card_others_in(&places, &n, lang, false, width);
                assert!(o.lines >= 1 && o.lines <= CARD_LINES_MAX, "{lang:?} {width}: {} lines", o.lines);
                assert!(!o.names.is_empty() && o.names.len() <= CARD_NAMES_MAX);
                assert_eq!(o.names.len() + o.hidden, 14);
                assert!(!o.tail.is_empty(), "names hidden -> a tail");
                assert!(o.tail.contains(&o.hidden.to_string()), "the tail's n is the hidden count: {}", o.tail);
                // greedy placement with the same widths: names + tail fill at most two lines of `width`
                let w = |t: &str| text_width_w(t, CARD_PLACES_PX, 400).min(width);
                let (mut line, mut x) = (1, 0.0f32);
                let mut items: Vec<String> = o.names.iter().map(|x| format!("{} \u{b7}", x.text)).collect();
                items.push(o.tail.clone());
                for it in &items {
                    let iw = w(it);
                    if x > 0.0 && x + 4.0 + iw > width { line += 1; x = iw } else { x += if x > 0.0 { 4.0 + iw } else { iw } }
                }
                assert!(line <= 2, "{lang:?} at {width}px needs {line} lines for {items:?}");
            }
            // a narrower column shows no more names than a wider one
            let narrow = card_others_in(&places, &n, lang, false, 300.0);
            let wide = card_others_in(&places, &n, lang, false, 392.0);
            assert!(narrow.names.len() <= wide.names.len());
        }
        // short names fill up to six, not more, and "or fewer if two lines fill first" is the long-name case above
        let short: Vec<_> = (0..10).map(|i| p(i, &format!("N{i}"), 1, 100 + i)).collect();
        assert_eq!(card_others(&short, &n, Lang::En, false).names.len(), 6);
    }

    #[test]
    fn hebrew_in_an_area_contracts_the_article_and_joins_the_second_area_with_vav() {
        assert_eq!(he_in("עוטף עזה", false), "בעוטף עזה");
        assert_eq!(he_in("השפלה", false), "בשפלה");
        assert_eq!(he_in("המפרץ", false), "במפרץ");
        assert_eq!(he_in("מערב הנגב", true), "ובמערב הנגב");
        assert_eq!(he_in("העמקים", true), "ובעמקים");
        // a name that is just the letter is left alone
        assert_eq!(he_in("ה", false), "בה");
    }

    #[test]
    fn the_card_headline_when_line_instruction_and_pager() {
        let t = 1_700_000_000_000;
        // the headline is the threat (or the state word) and never a place
        assert_eq!(card_headline(Lang::En, 0, ThreatKind::RedAlert), "Rockets and missiles");
        assert_eq!(card_headline(Lang::En, 1, ThreatKind::EarlyWarning), "Early warning");
        assert_eq!(card_headline(Lang::He, 3, ThreatKind::RedAlert), "האירוע הסתיים");
        assert_eq!(card_todo(Lang::He, 0, ThreatKind::RedAlert), "היכנסו למרחב המוגן");
        assert_eq!(card_todo(Lang::He, 0, ThreatKind::TerrorInfiltration), "היכנסו למבנה ונעלו את הדלת");
        assert_eq!(card_todo(Lang::He, 0, ThreatKind::NonConventional), "היכנסו למרחב המוגן וסגרו דלתות וחלונות");
        assert_eq!(card_todo(Lang::En, 0, ThreatKind::RedAlert), "Go to your shelter now");
        assert_eq!(card_todo(Lang::En, 2, ThreatKind::RedAlert), tr(Lang::En, "card.aged_phase"));
        // when: just now, minutes, dropped after an hour
        let hm = iso(&crate::clock_hm(t));
        assert_eq!(card_when(Lang::En, t, t, t + 59_999).0, format!("Alert at {hm} \u{b7} just now"));
        assert_eq!(card_when(Lang::En, t, t, t + 60_000), (format!("Alert at {hm} \u{b7} 1 min ago"), format!("Alert at {hm}, 1 minute ago")));
        assert_eq!(card_when(Lang::He, t, t, t + 120_000).0, format!("התרעה ב\u{5be}{hm} \u{b7} לפני 2 דק\u{5f3}"));
        assert_eq!(card_when(Lang::En, t, t, t + 3_600_000).0, format!("Alert at {hm} \u{b7} 60 min ago"));
        assert_eq!(card_when(Lang::En, t, t, t + 3_660_000).0, format!("Alert at {hm}"));
        assert_eq!(card_stamp_full(Lang::En, t), format!("Alert at {}", stamp_text(t)));
        assert_eq!(pager_short(0, 3), iso("1/3"));
    }

    #[test]
    fn the_shelter_line_shows_only_for_active_rockets_with_catalog_time_running_and_never_reads_0_00() {
        let top = |state, drill, cd| TopPlace { id: 1, state, drill, countdown_s: cd, stamp_ms: 100_000, first_ms: 100_000, last_ms: 100_000 };
        let now = 100_000 + 30_000;
        let t = |rockets, tp, now| shelter_line(Lang::En, rockets, Some(tp), now);
        assert_eq!(t(true, top(0, false, 90), now), format!("Time to shelter {}", iso("1:00")));
        assert_eq!(t(true, top(0, false, 90), 100_000 + 89_100), format!("Time to shelter {}", iso("0:01")));
        assert_eq!(t(true, top(0, false, 90), 100_000 + 90_000), "");
        assert_eq!(t(false, top(0, false, 90), now), "");
        assert_eq!(t(true, top(1, false, 90), now), "");
        assert_eq!(t(true, top(2, false, 90), now), "");
        assert_eq!(t(true, top(3, false, 90), now), "");
        assert_eq!(t(true, top(0, true, 90), now), "");
        // catalog 0: "immediately" for the first 30 s only
        assert_eq!(t(true, top(0, false, 0), 100_000 + 29_999), "Time to shelter Immediately");
        assert_eq!(t(true, top(0, false, 0), 100_000 + 30_000), "");
        assert_eq!(shelter_line(Lang::He, true, Some(top(0, false, 0)), 100_001), "זמן התגוננות מיידי");
        assert_eq!(shelter_line(Lang::En, true, None, now), "");
    }

    #[test]
    fn the_catalog_stays_consistent_with_the_area_table() {
        // every place of every list is grouped under a known area or the unknown one
        let n = names();
        assert_ne!(n.norm(1, 1), UNKNOWN_AREA);
        assert_eq!(n.norm(-5, 1), UNKNOWN_AREA);
    }

    #[test]
    fn sidebar_sections_put_active_first_and_newest_receipt_on_top() {
        let a_old = at(city(1, "ישן", "Old", 1, "a-old", 90), 1_000);
        let a_new = at(city(2, "חדש", "New", 8, "a-new", 90), 5_000);
        let e_old = early(at(city(3, "מוקדם", "Early old", 2, "e-old", 90), 2_000));
        let e_new = early(at(city(4, "מאוחר", "Early new", 9, "e-new", 90), 6_000));
        let all = [a_old, e_old, a_new, e_new];
        let events = group_events(&all, 7_000, Lang::En);
        let (active, early_rows) = sidebar_section_order(&events);
        let keys = |rows: &[Event<'_>]| rows.iter().map(|e| e.key.to_string()).collect::<Vec<_>>();
        assert_eq!(keys(&active), ["a-new", "a-old"]);
        assert_eq!(keys(&early_rows), ["e-new", "e-old"]);
    }

    #[test]
    fn an_upgrade_resets_receipt_and_moves_to_the_top_of_active() {
        // After an upgrade the place carries the active alert's receipt, which is newer.
        let mut upgraded = at(city(1, "שדרוג", "Upgraded", 1, "up", 90), 4_000);
        upgraded.upgraded_at_ms = Some(4_000);
        let other = at(city(2, "אחר", "Other", 8, "other", 90), 2_000);
        let all = [other, upgraded];
        let events = group_events(&all, 4_500, Lang::En);
        let (active, early_rows) = sidebar_section_order(&events);
        assert!(early_rows.is_empty());
        assert_eq!(active[0].cities[0].city_id, 1);
        assert_eq!(active[0].cities[0].receipt_ms, 4_000);
    }

    #[test]
    fn a_new_early_warning_beside_a_live_red_alert_lands_in_the_early_section() {
        let red = at(city(1, "תל אביב", "Tel Aviv", 1, "red", 90), 1_000);
        let mut ew = early(at(city(1, "תל אביב", "Tel Aviv", 1, "ew", 90), 3_000));
        ew.city_id = 1;
        let all = [red, ew];
        let events = group_events(&all, 4_000, Lang::En);
        let (active, early_rows) = sidebar_section_order(&events);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].state, CityState::Active);
        assert_eq!(early_rows.len(), 1);
        assert_eq!(early_rows[0].state, CityState::Early);
        assert_eq!(early_rows[0].cities[0].city_id, 1);
    }

    #[test]
    fn stay_nearby_and_event_over_stay_at_the_bottom_of_active() {
        let live_old = at(city(1, "חי", "Live old", 1, "live-old", 90), 1_000);
        let live_new = at(city(2, "חדש", "Live new", 8, "live-new", 90), 4_000);
        let mut nearby = at(city(3, "סמוך", "Nearby", 2, "nearby", 90), 8_000);
        nearby.vivid_end_ms = 2_000;
        let mut over = at(city(4, "נגמר", "Over", 9, "over", 90), 9_000);
        over.cleared_at_ms = Some(9_500);
        let all = [nearby, over, live_old, live_new];
        let events = group_events(&all, 10_000, Lang::En);
        let (active, early_rows) = sidebar_section_order(&events);
        let keys: Vec<_> = active.iter().map(|e| e.key.to_string()).collect();
        assert!(early_rows.is_empty());
        assert_eq!(keys, ["live-new", "live-old", "nearby", "over"], "{:?}", active.iter().map(|e| e.state).collect::<Vec<_>>());
    }

    #[test]
    fn rule_match_sets_emphasis_and_does_not_change_order() {
        let mut matched_old = at(city(1, "כלל", "Matched", 1, "matched", 90), 1_000);
        matched_old.matched = true;
        let unmatched_new = at(city(2, "רגיל", "Unmatched", 8, "unmatched", 90), 5_000);
        let mut early_matched = early(at(city(3, "מוקדם", "Early matched", 2, "early-m", 90), 3_000));
        early_matched.matched = true;
        let early_unmatched = early(at(city(4, "מוקדם ב", "Early unmatched", 9, "early-u", 90), 6_000));
        let all = [matched_old, unmatched_new, early_matched, early_unmatched];
        let events = group_events(&all, 7_000, Lang::En);
        let (active, early_rows) = sidebar_section_order(&events);
        let cities = warroom_core::cities::CityIndex::bundled(crate::assets::CITIES_JSON).unwrap();
        let names = AreaNames::new(&cities, Lang::En);
        let active_rows = active_rows_in(&active, None, Lang::En, &cities, &names, 360.0, 7_000, &|_| false);
        let early_built = active_rows_in(&early_rows, None, Lang::En, &cities, &names, 360.0, 7_000, &|_| false);
        assert_eq!(active_rows.iter().map(|r| r.key.to_string()).collect::<Vec<_>>(), ["unmatched", "matched"]);
        assert!(!active_rows[0].rule_matched);
        assert!(active_rows[1].rule_matched);
        assert_eq!(early_built.iter().map(|r| r.key.to_string()).collect::<Vec<_>>(), ["early-u", "early-m"]);
        assert!(!early_built[0].rule_matched);
        assert!(early_built[1].rule_matched);
    }


    #[test]
    fn earlier_rows_mark_rule_matched_groups_without_reordering_them() {
        let group = |id: &str, he: &str, en: &str, t: i64| FeedGroup {
            id: id.into(),
            names_he: vec![he.into()],
            names_en: vec![en.into()],
            is_nationwide: false,
            threat: ThreatKind::RedAlert,
            priority: AlertPriority::High,
            first_ms: t,
            last_ms: t,
            count: 1,
            ended: true,
            ended_ms: Some(t + 1_000),
            stale: false,
        };
        let newer = group("newer", "חיפה - מערב", "Haifa - West", 5_000);
        let older = group("older", "אילת", "Eilat", 1_000);
        let groups = [&newer, &older];
        let rule = PriorityRule {
            id: "r".into(),
            name: "r".into(),
            enabled: true,
            locked: false,
            city_ids: vec![4],
            area_codes: vec![],
            threat_kinds: Vec::new(),
            nationwide_only: false,
            match_drills: false,
            priority: AlertPriority::High,
            popup: true,
            focus_window: false,
            play_sound: false,
            sound_asset: None,
            sound_repeat: 1,
            sound_pause_s: 0,
            then_sounds: Vec::new(),
            repeat_until_ack: false,
            volume: 1.0,
            announce_cities: false,
            playback_order: warroom_core::legacy_playback_order(),
            announce_alert_type: false,
            event_over_sound: false,
        };
        let cities = CityIndex::bundled(crate::assets::CITIES_JSON).unwrap();
        let names = AreaNames::new(&cities, Lang::En);
        let rows = feed_rows(&groups, Lang::En, &cities, &names, &[rule], 360.0, &|_| false);
        assert_eq!(rows.iter().map(|r| r.key.to_string()).collect::<Vec<_>>(), ["newer", "older"]);
        assert!(!rows[0].rule_matched, "Haifa is not named by the rule");
        assert!(rows[1].rule_matched, "Eilat is named by the rule");
    }

}
