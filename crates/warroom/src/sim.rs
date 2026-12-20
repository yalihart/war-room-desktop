//! The simulator: scenarios, a step scheduler, flood and storm generators and log replay.
//!
//! It is isolated from the live alert path. Everything it makes is a raw feed frame (the same
//! JSON the socket delivers, `sim-` ids), sent through the one entry point the socket uses,
//! `Cmd::Frame`. Early warning and event over are SYSTEM_MESSAGE frames, so the real parser and
//! classifier run on them. Nothing here touches the board, the rules or the sounds.

use serde_json::{json, Value};
use warroom_core::{CityIndex, ThreatKind, NATIONWIDE_HE};

pub const EARLY_TEXT_HE: &str = "בדקות הקרובות צפויות להתקבל התרעות באזורך";
pub const OVER_TEXT_HE: &str = "האירוע הסתיים";

/// What a step sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An ALERT frame with this Tzofar threat id (0 rockets, 2 infiltration, 5 aircraft, 7 non-conventional).
    Alert(i64),
    /// A SYSTEM_MESSAGE with `instructionType` 0.
    Early,
    /// A SYSTEM_MESSAGE with `instructionType` 1. No cities: everything the run touched.
    Over,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Seconds after the previous step.
    pub gap_s: u32,
    pub kind: Kind,
    pub cities_he: Vec<String>,
    pub nationwide: bool,
    pub drill: bool,
}

impl Step {
    pub fn alert(gap_s: u32, threat: i64, cities: &[&str]) -> Self {
        Self { gap_s, kind: Kind::Alert(threat), cities_he: cities.iter().map(|s| s.to_string()).collect(), nationwide: false, drill: false }
    }
    pub fn early(gap_s: u32, cities: &[&str]) -> Self {
        Self { gap_s, kind: Kind::Early, cities_he: cities.iter().map(|s| s.to_string()).collect(), nationwide: false, drill: false }
    }
    pub fn over(gap_s: u32) -> Self {
        Self { gap_s, kind: Kind::Over, cities_he: Vec::new(), nationwide: false, drill: false }
    }
    fn nationwide(mut self) -> Self {
        self.nationwide = true;
        self
    }

    /// Plain-language label for lists ("Rockets · 4 cities").
    pub fn label(&self, lang: warroom_core::Lang) -> String {
        use warroom_core::tr;
        let what = match &self.kind {
            Kind::Alert(id) => tr(lang, ThreatKind::from_feed_id(*id).i18n_key()),
            Kind::Early => tr(lang, "threat.earlyWarning"),
            Kind::Over => tr(lang, "threat.allClear"),
        };
        let who = if self.nationwide {
            tr(lang, "popup.nationwide")
        } else if self.cities_he.is_empty() {
            String::new()
        } else {
            tr(lang, "sim.n_cities").replace("{n}", &self.cities_he.len().to_string())
        };
        if who.is_empty() { what } else { format!("{what} \u{b7} {who}") }
    }
}

pub struct Scenario {
    #[allow(dead_code)] // the scenario's stable name; the UI picks by index
    pub id: &'static str,
    pub name_en: &'static str,
    pub name_he: &'static str,
    pub steps: Vec<Step>,
}

impl Scenario {
    pub fn name(&self, lang: warroom_core::Lang) -> &'static str {
        if lang == warroom_core::Lang::He { self.name_he } else { self.name_en }
    }
}

/// Flutter's `kSimScenarios`, in Flutter's order, with the lifecycle first and the
/// Rust-only extras after. Names are exact catalog keys; any that do not resolve are skipped.
pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            id: "lifecycle_center",
            name_en: "Early \u{2192} active \u{2192} over (centre)",
            name_he: "מקדימה \u{2190} פעילה \u{2190} סיום (מרכז)",
            steps: vec![
                Step::early(2, &["תל אביב - מרכז העיר", "רמת גן - מערב", "גבעתיים"]),
                Step::alert(6, 0, &["תל אביב - מרכז העיר", "רמת גן - מערב"]),
                Step::alert(5, 0, &["חולון", "בת ים"]),
                Step::over(12),
            ],
        },
        Scenario {
            id: "gaza_envelope",
            name_en: "Gaza Envelope barrage",
            name_he: "מטח עוטף עזה",
            steps: vec![
                Step::alert(2, 0, &["שדרות, איבים", "נחל עוז", "כפר עזה", "מגן", "ניר עוז", "עין השלושה"]),
                Step::alert(4, 0, &["נתיבות", "אופקים", "כיסופים", "סופה"]),
                Step::alert(5, 0, &["אשקלון - דרום", "אשקלון - צפון"]),
                Step::over(14),
            ],
        },
        Scenario {
            id: "south_coast",
            name_en: "Southern coast (Ashkelon\u{2013}Ashdod)",
            name_he: "מישור החוף הדרומי",
            steps: vec![
                Step::alert(2, 0, &["אשקלון - צפון", "אשקלון - דרום"]),
                Step::alert(4, 0, &["אשדוד - א,ב,ד,ה", "אשדוד - ג,ו,ז", "גן יבנה"]),
                Step::alert(5, 0, &["יבנה", "קריית גת, כרמי גת"]),
                Step::over(14),
            ],
        },
        Scenario {
            id: "gush_dan",
            name_en: "Tel Aviv metro (Gush Dan)",
            name_he: "מטח גוש דן",
            steps: vec![
                Step::alert(2, 0, &["תל אביב - מרכז העיר", "תל אביב - מזרח", "רמת גן - מערב", "גבעתיים"]),
                Step::alert(4, 0, &["תל אביב - דרום העיר ויפו", "חולון", "בת ים", "בני ברק"]),
                Step::alert(5, 0, &["ראשון לציון - מערב", "ראשון לציון - מזרח", "הרצליה - מערב"]),
                Step::over(16),
            ],
        },
        Scenario {
            id: "jerusalem",
            name_en: "Jerusalem area",
            name_he: "אזור ירושלים",
            steps: vec![
                Step::alert(2, 0, &["ירושלים - מרכז", "ירושלים - מזרח", "ירושלים - דרום"]),
                Step::alert(5, 0, &["בית שמש", "מודיעין מכבים רעות"]),
                Step::over(14),
            ],
        },
        Scenario {
            id: "north_border",
            name_en: "Northern border salvo",
            name_he: "מטח גבול הצפון",
            steps: vec![
                Step::alert(2, 0, &["קריית שמונה", "מטולה", "מרגליות", "מנרה"]),
                Step::alert(4, 0, &["זרעית", "שתולה", "אבירים", "חניתה", "גורן", "עין יעקב"]),
                Step::alert(5, 0, &["שלומי", "נהריה", "מעלות תרשיחא"]),
                Step::over(16),
            ],
        },
        Scenario {
            id: "haifa_bay",
            name_en: "Haifa bay",
            name_he: "מפרץ חיפה",
            steps: vec![
                Step::alert(2, 0, &["חיפה - מפרץ", "חיפה - מערב", "קריית ביאליק", "קריית מוצקין"]),
                Step::alert(5, 0, &["עכו", "כרמיאל"]),
                Step::over(14),
            ],
        },
        Scenario {
            id: "uav_south",
            name_en: "Hostile aircraft: South and Arava",
            name_he: "כלי טיס עוין: דרום וערבה",
            steps: vec![
                Step::alert(2, 5, &["אילת"]),
                Step::alert(6, 5, &["מצפה רמון", "דימונה", "ערד"]),
                Step::over(14),
            ],
        },
        Scenario {
            id: "nationwide_ballistic",
            name_en: "Nationwide ballistic threat",
            name_he: "איום בליסטי ארצי",
            steps: vec![Step::alert(2, 7, &[]).nationwide(), Step::over(10).nationwide()],
        },
        Scenario {
            id: "control_room_cutthrough",
            name_en: "Multi-city frame (control-room cut-through)",
            name_he: "מסגרת רב-יישובית (חיתוך חדר בקרה)",
            steps: vec![
                Step::alert(2, 0, &["תל אביב - מרכז העיר", "ראשון לציון - מערב", "רחובות", "נס ציונה", "יבנה"]),
                Step::alert(8, 0, &["תל אביב - מרכז העיר"]),
                Step::over(12),
            ],
        },
        // Rust-only extras: the states the new design shows.
        Scenario {
            id: "early_nationwide",
            name_en: "Nationwide early warning",
            name_he: "התרעה מקדימה ארצית",
            steps: vec![Step::early(2, &[]).nationwide(), Step::alert(8, 0, &[]).nationwide(), Step::over(20).nationwide()],
        },
        Scenario {
            id: "stay_nearby",
            name_en: "Stay nearby (window ends, no all-clear)",
            name_he: "להישאר ליד המרחב המוגן (בלי הודעת סיום)",
            steps: vec![
                Step::early(1, &["נתיבות", "שדרות, איבים"]),
                Step::alert(4, 0, &["נתיבות", "שדרות, איבים"]),
                Step::over(75),
            ],
        },
        Scenario {
            id: "drill_center",
            name_en: "Drill (centre)",
            name_he: "תרגיל (מרכז)",
            steps: vec![
                Step { drill: true, ..Step::alert(2, 0, &["תל אביב - מרכז העיר", "רמת גן - מערב", "גבעתיים"]) },
                Step::over(10),
            ],
        },
    ]
}

fn city_ids(cities: &CityIndex, names: &[String]) -> Vec<i64> {
    names.iter().filter_map(|n| cities.by_hebrew(n)).map(|c| c.id).collect()
}

fn now_secs(now_ms: i64) -> i64 {
    now_ms.div_euclid(1000)
}

/// The raw frame for one step, or `None` when none of its cities resolve (a scenario degrades
/// gracefully). `touched` is what the run has hit so far, for an all-clear with no cities.
pub fn frame(step: &Step, cities: &CityIndex, touched: &[String], now_ms: i64, nonce: u64) -> Option<String> {
    let id = format!("sim-{now_ms}-{nonce}");
    let names: Vec<String> = if step.nationwide {
        vec![NATIONWIDE_HE.to_string()]
    } else {
        step.cities_he.iter().filter(|n| cities.by_hebrew(n).is_some()).cloned().collect()
    };
    let value = match &step.kind {
        Kind::Alert(threat) => {
            if names.is_empty() {
                return None;
            }
            json!({"type": "ALERT", "data": {
                "notificationId": id, "time": now_secs(now_ms), "threat": threat,
                "isDrill": step.drill, "cities": names }})
        }
        Kind::Early => {
            if names.is_empty() {
                return None;
            }
            if step.nationwide {
                json!({"type": "SYSTEM_MESSAGE", "data": {
                    "notificationId": id, "time": now_secs(now_ms), "instructionType": 0,
                    "titleHe": EARLY_TEXT_HE, "cities": names }})
            } else {
                json!({"type": "SYSTEM_MESSAGE", "data": {
                    "notificationId": id, "time": now_secs(now_ms), "instructionType": 0,
                    "titleHe": EARLY_TEXT_HE, "citiesIds": city_ids(cities, &names) }})
            }
        }
        Kind::Over => {
            // The named cities, else every city the run touched, else everything.
            let target: Vec<String> = if step.nationwide || (names.is_empty() && touched.is_empty()) {
                vec![NATIONWIDE_HE.to_string()]
            } else if names.is_empty() {
                touched.to_vec()
            } else {
                names
            };
            if target.len() == 1 && target[0] == NATIONWIDE_HE {
                json!({"type": "SYSTEM_MESSAGE", "data": {
                    "notificationId": id, "time": now_secs(now_ms), "instructionType": 1,
                    "titleHe": OVER_TEXT_HE, "cities": target }})
            } else {
                json!({"type": "SYSTEM_MESSAGE", "data": {
                    "notificationId": id, "time": now_secs(now_ms), "instructionType": 1,
                    "titleHe": OVER_TEXT_HE, "citiesIds": city_ids(cities, &target) }})
            }
        }
    };
    Some(value.to_string())
}

// ---------------------------------------------------------------- scheduler

struct Item {
    id: u64,
    due_ms: i64,
    step: Step,
    /// Scenario / sequence run this item belongs to, and its index in it.
    run: Option<(u64, usize)>,
}

struct Run {
    id: u64,
    name: String,
    labels: Vec<String>,
    done: Vec<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flood {
    pub rate_per_s: u32,
    pub until_ms: i64,
    last_ms: i64,
    carry_milli: u64,
}

/// A line of the pending list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRow {
    pub id: u64,
    pub label: String,
    pub left_s: i64,
}

/// A line of the running scenario's step list: 0 waiting · 1 next · 2 done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRow {
    pub label: String,
    pub state: u8,
    pub at_s: i64,
}

pub struct Engine {
    items: Vec<Item>,
    runs: Vec<Run>,
    next_id: u64,
    nonce: u64,
    touched: Vec<String>,
    flood: Option<Flood>,
    rng: u64,
    pub sent: u64,
}

impl Default for Engine {
    fn default() -> Self {
        Self { items: Vec::new(), runs: Vec::new(), next_id: 1, nonce: 0, touched: Vec::new(), flood: None, rng: 0x9E37_79B9_7F4A_7C15, sent: 0 }
    }
}

impl Engine {
    /// Fire one step now.
    pub fn send_now(&mut self, step: &Step, cities: &CityIndex, now_ms: i64, send: &mut dyn FnMut(String)) -> bool {
        self.fire(step, cities, now_ms, send)
    }

    fn fire(&mut self, step: &Step, cities: &CityIndex, now_ms: i64, send: &mut dyn FnMut(String)) -> bool {
        self.nonce += 1;
        let Some(text) = frame(step, cities, &self.touched, now_ms, self.nonce) else { return false };
        match step.kind {
            Kind::Over => self.touched.clear(),
            _ => {
                if step.nationwide {
                    self.touched.clear();
                } else {
                    for n in &step.cities_he {
                        if !self.touched.contains(n) {
                            self.touched.push(n.clone());
                        }
                    }
                }
            }
        }
        send(text);
        self.sent += 1;
        true
    }

    /// Schedule one step `delay_s` from now.
    pub fn schedule(&mut self, now_ms: i64, delay_s: u32, step: Step) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Item { id, due_ms: now_ms + i64::from(delay_s) * 1000, step, run: None });
        id
    }

    /// Schedule a sequence: each step fires `gap_s` after the one before it.
    pub fn run_steps(&mut self, now_ms: i64, name: &str, steps: &[Step], lang: warroom_core::Lang) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut at = now_ms;
        let mut labels = Vec::new();
        for (i, s) in steps.iter().enumerate() {
            at += i64::from(s.gap_s) * 1000;
            let item_id = self.next_id;
            self.next_id += 1;
            self.items.push(Item { id: item_id, due_ms: at, step: s.clone(), run: Some((id, i)) });
            labels.push(s.label(lang));
        }
        self.runs.retain(|r| r.done.iter().any(|d| !d));
        self.runs.push(Run { id, name: name.to_string(), done: vec![false; labels.len()], labels });
        id
    }

    pub fn cancel(&mut self, id: u64) {
        self.items.retain(|i| i.id != id);
    }

    pub fn cancel_all(&mut self) {
        self.items.clear();
        self.flood = None;
        self.runs.clear();
    }

    #[cfg(test)]
    pub fn busy(&self) -> bool {
        !self.items.is_empty() || self.flood.is_some()
    }

    pub fn flooding(&self) -> bool {
        self.flood.is_some()
    }

    pub fn start_flood(&mut self, now_ms: i64, rate_per_s: u32, secs: u32) {
        self.flood = Some(Flood { rate_per_s: rate_per_s.max(1), until_ms: now_ms + i64::from(secs.max(1)) * 1000, last_ms: now_ms, carry_milli: 0 });
    }

    /// Flutter's storm test: 40 alerts, one every 130 ms, 1-3 random cities each.
    pub fn start_storm(&mut self, now_ms: i64) {
        self.flood = Some(Flood { rate_per_s: 8, until_ms: now_ms + 5_200, last_ms: now_ms, carry_milli: 0 });
    }

    pub fn stop_flood(&mut self) {
        self.flood = None;
    }

    /// Queue recorded frames at their offsets (already scaled by the caller).
    pub fn schedule_frames(&mut self, now_ms: i64, frames: Vec<(i64, Step)>) -> usize {
        let n = frames.len();
        for (off, step) in frames {
            let id = self.next_id;
            self.next_id += 1;
            self.items.push(Item { id, due_ms: now_ms + off, step, run: None });
        }
        n
    }

    fn rand(&mut self) -> u64 {
        // xorshift64*: reproducible, no dependency
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn random_cities(&mut self, cities: &CityIndex, n: usize) -> Vec<i64> {
        let all = cities.cities();
        if all.is_empty() {
            return Vec::new();
        }
        (0..n).map(|_| all[(self.rand() % all.len() as u64) as usize].id).collect()
    }

    /// Fire everything that is due. Returns true when the lists on screen changed.
    pub fn tick(&mut self, now_ms: i64, cities: &CityIndex, send: &mut dyn FnMut(String)) -> bool {
        let mut changed = false;
        let (mut fired, keep): (Vec<Item>, Vec<Item>) =
            std::mem::take(&mut self.items).into_iter().partition(|i| i.due_ms <= now_ms);
        self.items = keep;
        fired.sort_by_key(|i| (i.due_ms, i.id));
        for item in fired {
            changed = true;
            self.fire(&item.step, cities, now_ms, send);
            if let Some((run, idx)) = item.run {
                if let Some(r) = self.runs.iter_mut().find(|r| r.id == run) {
                    r.done[idx] = true;
                }
            }
        }
        if let Some(mut f) = self.flood {
            let dt = (now_ms - f.last_ms).max(0) as u64;
            f.carry_milli += dt * u64::from(f.rate_per_s);
            let n = f.carry_milli / 1000;
            f.carry_milli %= 1000;
            f.last_ms = now_ms;
            for _ in 0..n.min(2000) {
                let k = 1 + (self.rand() % 3) as usize;
                let ids = self.random_cities(cities, k);
                let names: Vec<String> = ids.iter().filter_map(|id| cities.by_id(*id)).map(|c| c.he.clone()).collect();
                let threat = [0, 2, 5, 7][(self.rand() % 4) as usize];
                let step = Step { gap_s: 0, kind: Kind::Alert(threat), cities_he: names, nationwide: false, drill: false };
                self.nonce += 1;
                if let Some(text) = frame(&step, cities, &[], now_ms, self.nonce) {
                    send(text);
                    self.sent += 1;
                }
            }
            if n > 0 || now_ms >= f.until_ms {
                changed = true;
            }
            self.flood = if now_ms >= f.until_ms { None } else { Some(f) };
        }
        changed
    }

    pub fn pending(&self, now_ms: i64, lang: warroom_core::Lang) -> Vec<PendingRow> {
        let mut rows: Vec<PendingRow> = self
            .items
            .iter()
            .map(|i| PendingRow { id: i.id, label: i.step.label(lang), left_s: ((i.due_ms - now_ms).max(0) + 999) / 1000 })
            .collect();
        rows.sort_by_key(|r| (r.left_s, r.id));
        rows
    }

    /// The latest run's steps: done, the next one, waiting.
    pub fn run_rows(&self, now_ms: i64) -> (String, Vec<RunRow>) {
        let Some(run) = self.runs.last() else { return (String::new(), Vec::new()) };
        let next = run.done.iter().position(|d| !d);
        let rows = run
            .labels
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let at_s = self
                    .items
                    .iter()
                    .find(|it| it.run == Some((run.id, i)))
                    .map(|it| ((it.due_ms - now_ms).max(0) + 999) / 1000)
                    .unwrap_or(0);
                RunRow { label: label.clone(), state: if run.done[i] { 2 } else if Some(i) == next { 1 } else { 0 }, at_s }
            })
            .collect();
        (run.name.clone(), rows)
    }

    pub fn run_active(&self) -> bool {
        self.runs.last().is_some_and(|r| r.done.iter().any(|d| !d)) && self.items.iter().any(|i| i.run.is_some())
    }

    /// Stop the running scenario: its steps that have not fired are cancelled.
    pub fn stop_run(&mut self) {
        self.items.retain(|i| i.run.is_none());
    }
}

// ---------------------------------------------------------------- replay

/// Parse a recorded feed log into steps with millisecond offsets from the first line.
/// Accepts raw frames (one JSON object per line, as the socket delivered them, using each
/// frame's own `time` when it has one) and the app's own decision log (tab separated:
/// receipt ms, threat, priority, rule, sound, cities; only lines that name their cities
/// can be replayed). Lines that are neither are skipped. `speed` > 1 compresses time.
pub fn parse_replay(text: &str, speed: f64) -> (Vec<(i64, Step)>, usize) {
    let mut out: Vec<(i64, Step)> = Vec::new();
    let mut skipped = 0usize;
    let mut base: Option<i64> = None;
    let speed = if speed.is_finite() && speed > 0.0 { speed } else { 1.0 };
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parsed: Option<(Option<i64>, Step)> = if line.starts_with('{') {
            parse_frame_line(line)
        } else {
            parse_log_line(line)
        };
        match parsed {
            Some((at, step)) => {
                let at = at.unwrap_or(n as i64 * 500);
                let b = *base.get_or_insert(at);
                out.push((((at - b).max(0) as f64 / speed) as i64, step));
            }
            None => skipped += 1,
        }
        if out.len() >= 5000 {
            break;
        }
    }
    (out, skipped)
}

fn parse_frame_line(line: &str) -> Option<(Option<i64>, Step)> {
    let v: Value = serde_json::from_str(line).ok()?;
    let data = v.get("data")?;
    let at = data.get("time").and_then(|t| t.as_i64()).map(|t| if t > 1_000_000_000_000 { t } else { t * 1000 });
    let names: Vec<String> = data
        .get("cities")
        .and_then(|c| c.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let nationwide = names.iter().any(|n| n == NATIONWIDE_HE);
    let step = |kind| Step { gap_s: 0, kind, cities_he: if nationwide { Vec::new() } else { names.clone() }, nationwide, drill: false };
    match v.get("type").and_then(|t| t.as_str())? {
        "ALERT" => {
            let threat = data.get("threat").and_then(|t| t.as_i64()).unwrap_or(0);
            let mut s = step(Kind::Alert(threat));
            s.drill = data.get("isDrill").and_then(|d| d.as_bool()).unwrap_or(false);
            Some((at, s))
        }
        "SYSTEM_MESSAGE" => match data.get("instructionType").and_then(|t| t.as_i64()) {
            Some(0) => Some((at, step(Kind::Early))),
            Some(1) => Some((at, step(Kind::Over))),
            _ => None,
        },
        _ => None,
    }
}

fn parse_log_line(line: &str) -> Option<(Option<i64>, Step)> {
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() < 6 {
        return None;
    }
    let at: i64 = parts[0].parse().ok()?;
    let cities = parts[5];
    if cities.starts_with("n=") || cities.is_empty() {
        return None;
    }
    let names: Vec<String> = cities.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let nationwide = names.iter().any(|n| n == NATIONWIDE_HE);
    let kind = match ThreatKind::parse(parts[1]) {
        ThreatKind::EarlyWarning => Kind::Early,
        ThreatKind::AllClear => Kind::Over,
        t => Kind::Alert(t.feed_id().unwrap_or(0)),
    };
    Some((Some(at), Step { gap_s: 0, kind, cities_he: if nationwide { Vec::new() } else { names }, nationwide, drill: false }))
}

// ---------------------------------------------------------------- saved waves

/// Saved sequences as JSON (`sim_waves.json` in the data folder).
pub fn waves_to_json(waves: &[(String, Vec<Step>)]) -> String {
    let list: Vec<Value> = waves
        .iter()
        .map(|(name, steps)| {
            json!({"name": name, "steps": steps.iter().map(|s| json!({
                "gap": s.gap_s,
                "kind": match &s.kind { Kind::Alert(t) => json!(t), Kind::Early => json!("early"), Kind::Over => json!("over") },
                "cities": s.cities_he, "nationwide": s.nationwide, "drill": s.drill,
            })).collect::<Vec<_>>()})
        })
        .collect();
    serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into())
}

pub fn waves_from_json(text: &str) -> Vec<(String, Vec<Step>)> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(text) else { return Vec::new() };
    list.iter()
        .filter_map(|w| {
            let name = w.get("name")?.as_str()?.to_string();
            let steps = w
                .get("steps")?
                .as_array()?
                .iter()
                .filter_map(|s| {
                    let kind = match s.get("kind")? {
                        Value::String(k) if k == "early" => Kind::Early,
                        Value::String(k) if k == "over" => Kind::Over,
                        Value::Number(n) => Kind::Alert(n.as_i64()?),
                        _ => return None,
                    };
                    Some(Step {
                        gap_s: s.get("gap").and_then(|g| g.as_u64()).unwrap_or(4).min(3600) as u32,
                        kind,
                        cities_he: s.get("cities").and_then(|c| c.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                        nationwide: s.get("nationwide").and_then(|b| b.as_bool()).unwrap_or(false),
                        drill: s.get("drill").and_then(|b| b.as_bool()).unwrap_or(false),
                    })
                })
                .collect();
            Some((name, steps))
        })
        .collect()
}

/// Move step `i` of a sequence one place up (`dir` < 0) or down, keeping its own wait. The step being edited (if any)
/// follows its step. Returns false when there is nowhere to go.
pub fn move_step(seq: &mut [Step], editing: &mut Option<usize>, i: usize, dir: i32) -> bool {
    let j = if dir < 0 { i.checked_sub(1) } else { Some(i + 1) };
    let Some(j) = j.filter(|j| *j < seq.len() && i < seq.len()) else { return false };
    seq.swap(i, j);
    *editing = editing.map(|e| if e == i { j } else if e == j { i } else { e });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use warroom_core::{parse_frame, FrameKind, FrameOutcome, Lang};

    #[test]
    fn a_step_moves_up_and_down_with_its_wait_and_the_edited_step_follows() {
        let mut seq = vec![Step::alert(0, 0, &["a"]), Step::early(5, &["b"]), Step::over(30)];
        let mut editing = Some(1);
        assert!(move_step(&mut seq, &mut editing, 1, -1));
        assert_eq!((seq[0].kind.clone(), seq[0].gap_s, editing), (Kind::Early, 5, Some(0)));
        assert!(!move_step(&mut seq, &mut editing, 0, -1), "the first step cannot go up");
        assert!(!move_step(&mut seq, &mut editing, 2, 1), "the last step cannot go down");
        assert!(move_step(&mut seq, &mut editing, 1, 1));
        assert_eq!(seq.iter().map(|s| s.gap_s).collect::<Vec<_>>(), [5, 30, 0]);
        assert_eq!(editing, Some(0), "an edit elsewhere stays on its step");
    }

    fn catalog() -> CityIndex {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/data/cities.json");
        CityIndex::from_json(&std::fs::read(path).expect("cities.json")).expect("catalog")
    }

    const NOW: i64 = 1_800_000_000_000;

    fn outcome(raw: &str) -> warroom_core::AlertDraft {
        match parse_frame(raw, NOW) {
            FrameOutcome::Alert(d) => d,
            other => panic!("not an alert: {other:?}"),
        }
    }

    #[test]
    fn every_scenario_city_resolves_in_the_catalog() {
        let cities = catalog();
        for sc in scenarios() {
            for step in &sc.steps {
                for name in &step.cities_he {
                    assert!(cities.by_hebrew(name).is_some(), "{}: {name}", sc.id);
                }
            }
        }
        assert!(scenarios().len() >= 10, "all of Flutter's scenarios");
    }

    #[test]
    fn flutter_scenario_ids_are_all_present() {
        let ids: Vec<&str> = scenarios().iter().map(|s| s.id).collect();
        for want in [
            "gaza_envelope", "south_coast", "gush_dan", "jerusalem", "north_border", "haifa_bay",
            "uav_south", "nationwide_ballistic", "lifecycle_center", "control_room_cutthrough",
        ] {
            assert!(ids.contains(&want), "{want}");
        }
        assert_eq!(ids[0], "lifecycle_center");
    }

    #[test]
    fn alert_early_and_over_frames_go_through_the_real_parser_and_classifier() {
        let cities = catalog();
        let early = Step::early(0, &["תל אביב - מרכז העיר", "גבעתיים"]);
        let d = outcome(&frame(&early, &cities, &[], NOW, 1).unwrap());
        assert_eq!((d.threat, d.kind), (ThreatKind::EarlyWarning, FrameKind::System));
        assert_eq!(d.city_ids.len(), 2);
        assert!(d.notification_id.as_deref().unwrap().starts_with("sim-"));

        let rockets = Step::alert(0, 0, &["חולון", "בת ים"]);
        let d = outcome(&frame(&rockets, &cities, &[], NOW, 2).unwrap());
        assert_eq!((d.threat, d.kind, d.names_he.len()), (ThreatKind::RedAlert, FrameKind::Alert, 2));
        let mut drill = rockets.clone();
        drill.drill = true;
        assert!(outcome(&frame(&drill, &cities, &[], NOW, 3).unwrap()).is_drill);

        let over = Step::over(0);
        // no cities: the cities the run touched
        let touched = vec!["חולון".to_string(), "בת ים".to_string()];
        let d = outcome(&frame(&over, &cities, &touched, NOW, 4).unwrap());
        assert_eq!((d.threat, d.kind, d.city_ids.len()), (ThreatKind::AllClear, FrameKind::System, 2));
        // nothing touched: everything
        let d = outcome(&frame(&over, &cities, &[], NOW, 5).unwrap());
        assert!(d.is_nationwide && d.threat == ThreatKind::AllClear);
        // nationwide alert and nationwide early warning
        let nat = Step::alert(0, 7, &[]).nationwide();
        let d = outcome(&frame(&nat, &cities, &[], NOW, 6).unwrap());
        assert!(d.is_nationwide && d.threat == ThreatKind::NonConventional);
        let d = outcome(&frame(&Step::early(0, &[]).nationwide(), &cities, &[], NOW, 7).unwrap());
        assert!(d.is_nationwide && d.threat == ThreatKind::EarlyWarning);
    }

    #[test]
    fn unresolved_cities_are_skipped_and_an_empty_step_sends_nothing() {
        let cities = catalog();
        let step = Step::alert(0, 0, &["אין עיר כזו", "חולון"]);
        let d = outcome(&frame(&step, &cities, &[], NOW, 1).unwrap());
        assert_eq!(d.names_he, ["חולון"]);
        assert!(frame(&Step::alert(0, 0, &["אין עיר כזו"]), &cities, &[], NOW, 2).is_none());
    }

    #[test]
    fn a_run_fires_steps_at_their_cumulative_gaps_and_marks_them_done() {
        let cities = catalog();
        let mut e = Engine::default();
        let steps = vec![Step::early(2, &["חולון"]), Step::alert(6, 0, &["חולון"]), Step::over(12)];
        e.run_steps(NOW, "x", &steps, Lang::En);
        let mut sent = Vec::new();
        assert!(!e.tick(NOW + 1_000, &cities, &mut |f| sent.push(f)));
        assert!(e.tick(NOW + 2_000, &cities, &mut |f| sent.push(f)));
        assert_eq!(sent.len(), 1);
        let (_, rows) = e.run_rows(NOW + 2_000);
        assert_eq!(rows.iter().map(|r| r.state).collect::<Vec<_>>(), [2, 1, 0]);
        assert_eq!(rows[1].at_s, 6);
        e.tick(NOW + 8_000, &cities, &mut |f| sent.push(f));
        e.tick(NOW + 20_000, &cities, &mut |f| sent.push(f));
        assert_eq!(sent.len(), 3);
        assert!(!e.run_active());
        // the all-clear named the city the run touched, not the whole country
        let d = outcome(&sent[2]);
        assert!(!d.is_nationwide && d.city_ids.len() == 1);
    }

    #[test]
    fn stop_cancels_what_has_not_fired_and_pending_lists_the_rest() {
        let cities = catalog();
        let mut e = Engine::default();
        e.run_steps(NOW, "x", &[Step::alert(1, 0, &["חולון"]), Step::alert(5, 0, &["בת ים"])], Lang::En);
        let id = e.schedule(NOW, 30, Step::alert(0, 0, &["אילת"]));
        assert_eq!(e.pending(NOW, Lang::En).len(), 3);
        let mut sent = 0;
        e.tick(NOW + 1_000, &cities, &mut |_| sent += 1);
        e.stop_run();
        assert_eq!(e.pending(NOW + 1_000, Lang::En).len(), 1);
        e.cancel(id);
        assert!(!e.busy());
        assert_eq!(sent, 1);
        assert_eq!(e.pending(NOW, Lang::En), Vec::new());
    }

    #[test]
    fn the_flood_generator_holds_its_rate_and_stops_at_its_end() {
        let cities = catalog();
        let mut e = Engine::default();
        e.start_flood(NOW, 100, 2);
        let mut sent = 0usize;
        for step in 1..=25 {
            e.tick(NOW + step * 100, &cities, &mut |_| sent += 1);
        }
        // 2 s at 100 per second, ticked every 100 ms
        assert!((195..=205).contains(&sent), "{sent}");
        assert!(!e.flooding());
        let mut e = Engine::default();
        e.start_storm(NOW);
        let mut n = 0;
        for step in 1..=60 {
            e.tick(NOW + step * 100, &cities, &mut |_| n += 1);
        }
        assert!((38..=44).contains(&n), "storm is about 40 alerts: {n}");
    }

    #[test]
    fn replay_reads_raw_frames_and_the_decision_log_and_scales_time() {
        let frames = "{\"type\":\"ALERT\",\"data\":{\"time\":1000,\"threat\":0,\"cities\":[\"חולון\"]}}\n\
{\"type\":\"SYSTEM_MESSAGE\",\"data\":{\"time\":1010,\"instructionType\":1,\"cities\":[\"חולון\"]}}\nnot a frame\n";
        let (steps, skipped) = parse_replay(frames, 1.0);
        assert_eq!((steps.len(), skipped), (2, 1));
        assert_eq!(steps[1].0, 10_000);
        assert_eq!(steps[1].1.kind, Kind::Over);
        let (fast, _) = parse_replay(frames, 10.0);
        assert_eq!(fast[1].0, 1_000);
        let log = "1000\tredAlert\thigh\t-\tdefault\tחולון,בת ים\n3000\tallClear\thigh\t-\tdefault\tחולון\n4000\tredAlert\thigh\t-\tdefault\tn=3\n";
        let (steps, skipped) = parse_replay(log, 1.0);
        assert_eq!((steps.len(), skipped), (2, 1));
        assert_eq!(steps[0].1.cities_he, ["חולון", "בת ים"]);
        assert_eq!(steps[1].0, 2_000);
        assert_eq!(steps[1].1.kind, Kind::Over);
    }

    #[test]
    fn saved_waves_round_trip() {
        let waves = vec![("mine".to_string(), vec![Step::early(2, &["חולון"]), Step::alert(5, 5, &["אילת"]), Step::over(9)])];
        assert_eq!(waves_from_json(&waves_to_json(&waves)), waves);
        assert!(waves_from_json("not json").is_empty());
    }
}
