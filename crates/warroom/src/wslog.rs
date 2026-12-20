//! The connection log: every WebSocket event and message, kept locally in a bounded ring.
//!
//! Recording is off the hot path. The WS thread builds an `Ev` and `try_send`s it into a small bounded
//! channel; a separate thread moves entries into the ring. A full channel drops the entry and bumps a
//! counter, it never blocks, so the alert path cannot be slowed by the log. Ping and pong frames are
//! never recorded. Nothing here leaves the machine.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

use warroom_core::{tr, Lang};

/// How many entries the ring keeps. Older ones are evicted, so memory stays flat.
pub const RING_CAP: usize = 2000;
/// How many entries can wait for the consumer thread before new ones are dropped (and counted).
pub const CHAN_CAP: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    Connecting { attempt: u32 },
    Open,
    /// `code` is None when the stream ended without a close frame.
    Close { code: Option<u16>, reason: String },
    Error { msg: String },
    Reconnect { attempt: u32, delay_ms: u64 },
    Received { raw: String },
    /// The client sends no data frames today (only ping/pong, which are not logged); kept so a future send is logged too.
    #[allow(dead_code)]
    Sent { raw: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub seq: u64,
    /// Unix milliseconds.
    pub at_ms: i64,
    pub ev: Ev,
}

/// Colour class for the row: 0 plain text, 2 error (critical, always with the word), 3 a message,
/// whose summary is only a size and sits in the quietest text colour. Reconnect and Closed stay plain; amber
/// belongs to alerts and to the header's reconnecting dot.
pub fn tone(ev: &Ev) -> i32 {
    match ev {
        Ev::Connecting { .. } | Ev::Open | Ev::Close { .. } | Ev::Reconnect { .. } => 0,
        Ev::Error { .. } => 2,
        Ev::Received { .. } | Ev::Sent { .. } => 3,
    }
}

/// What a received payload is, for its plain name on the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Alert,
    Heartbeat,
    System,
}

/// Classify a received body by its `type` field. Anything that is not an alert or a heartbeat is a system message.
pub fn kind_of(raw: &str) -> Kind {
    let t = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(|s| s.to_ascii_lowercase()))
        .unwrap_or_default();
    if t == "alert" {
        Kind::Alert
    } else if ["heartbeat", "ping", "keepalive", "keep_alive", "hb"].iter().any(|k| t == *k) {
        Kind::Heartbeat
    } else {
        Kind::System
    }
}

/// True for the events that carry a body that can be expanded: messages, and the close and error rows, whose
/// plain-language summary hides the raw code or text (they sit in the expanded well, not on the row).
pub fn has_raw(ev: &Ev) -> bool {
    !matches!(ev, Ev::Connecting { .. } | Ev::Open | Ev::Reconnect { .. })
}

/// The raw body of an expandable event: the message as received, or a small JSON object for close and error.
pub fn raw_of(ev: &Ev) -> Option<String> {
    match ev {
        Ev::Received { raw } | Ev::Sent { raw } => Some(raw.clone()),
        Ev::Close { code, reason } => Some(serde_json::json!({ "code": code, "reason": reason }).to_string()),
        Ev::Error { msg } => Some(serde_json::json!({ "error": msg }).to_string()),
        _ => None,
    }
}

#[derive(Default)]
pub struct Ring {
    items: VecDeque<Arc<Entry>>,
    /// Bumped on every push, so the UI knows when to rebuild.
    pub rev: u64,
    /// How many entries the bound has pushed out so far.
    pub evicted: u64,
}

impl Ring {
    pub fn push(&mut self, e: Entry) {
        if self.items.len() >= RING_CAP {
            self.items.pop_front();
            self.evicted += 1;
        }
        self.items.push_back(Arc::new(e));
        self.rev = self.rev.wrapping_add(1);
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }
    /// Oldest first.
    pub fn snapshot(&self) -> Vec<Arc<Entry>> {
        self.items.iter().cloned().collect()
    }
}

/// What the UI and the exporter read.
#[derive(Clone)]
pub struct Shared {
    pub ring: Arc<Mutex<Ring>>,
    pub dropped: Arc<AtomicU64>,
}

impl Shared {
    pub fn new() -> Self {
        Self { ring: Arc::new(Mutex::new(Ring::default())), dropped: Arc::new(AtomicU64::new(0)) }
    }
    /// Events that are not in the log any more: pushed out of the ring, or never recorded because the channel was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed) + self.ring.lock().map(|r| r.evicted).unwrap_or(0)
    }
    pub fn rev(&self) -> u64 {
        self.ring.lock().map(|r| r.rev).unwrap_or(0)
    }
    pub fn snapshot(&self) -> Vec<Arc<Entry>> {
        self.ring.lock().map(|r| r.snapshot()).unwrap_or_default()
    }
}

/// The handle the WS thread records through. Cloning is cheap.
#[derive(Clone)]
pub struct Recorder {
    tx: Option<SyncSender<Entry>>,
    seq: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
}

impl Recorder {
    /// A recorder that records nothing (the bench baseline).
    #[cfg(test)]
    pub fn off() -> Self {
        Self { tx: None, seq: Arc::new(AtomicU64::new(0)), dropped: Arc::new(AtomicU64::new(0)) }
    }

    /// Never blocks. A full channel drops the entry and counts it.
    pub fn record(&self, ev: Ev) {
        let Some(tx) = &self.tx else { return };
        let e = Entry { seq: self.seq.fetch_add(1, Ordering::Relaxed), at_ms: now_ms(), ev };
        match tx.try_send(e) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Start the consumer thread. The recorder is for the WS thread, `Shared` for the UI.
pub fn start() -> (Recorder, Shared) {
    let shared = Shared::new();
    let (tx, rx) = sync_channel::<Entry>(CHAN_CAP);
    let ring = shared.ring.clone();
    let spawned = std::thread::Builder::new().name("warroom-wslog".into()).spawn(move || {
        while let Ok(e) = rx.recv() {
            if let Ok(mut r) = ring.lock() {
                r.push(e);
            }
        }
    });
    let tx = spawned.ok().map(|_| tx);
    (Recorder { tx, seq: Arc::new(AtomicU64::new(0)), dropped: shared.dropped.clone() }, shared)
}

#[cfg(test)]
pub fn start_with_cap(cap: usize) -> (Recorder, std::sync::mpsc::Receiver<Entry>, Shared) {
    let shared = Shared::new();
    let (tx, rx) = sync_channel::<Entry>(cap);
    (Recorder { tx: Some(tx), seq: Arc::new(AtomicU64::new(0)), dropped: shared.dropped.clone() }, rx, shared)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 24-hour local time with milliseconds, e.g. `13:05:09.042`.
pub fn clock(at_ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(at_ms) {
        chrono::LocalResult::Single(t) => t.format("%H:%M:%S%.3f").to_string(),
        _ => "--:--:--.---".into(),
    }
}

fn clock_full(at_ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(at_ms) {
        chrono::LocalResult::Single(t) => t.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        _ => "----".into(),
    }
}

fn seconds(ms: u64) -> String {
    format!("{:.1}", ms as f64 / 1000.0)
}

/// Plain-language summary of a close: why it ended, then the close code (a number, which reads the same either way).
fn close_text(code: Option<u16>, reason: &str, lang: Lang) -> String {
    let base = match code {
        None | Some(1005) | Some(1006) => tr(lang, "wslog.noclose"),
        Some(1000) if reason == "closed by the app" => tr(lang, "wslog.closed_app"),
        Some(1000) => tr(lang, "wslog.closed_normal"),
        Some(1001) => tr(lang, "wslog.peer_closed"),
        Some(1011) => tr(lang, "wslog.server_error"),
        Some(1012..=1014) => tr(lang, "wslog.server_busy"),
        Some(_) => tr(lang, "wslog.closed_other"),
    };
    match code {
        Some(c) => format!("{base} · {c}"),
        None => base,
    }
}

/// Plain-language summary of a connection error. The library's own text (OS codes, English) is never shown on the
/// row; it stays in the expanded detail and the export.
pub fn error_text(msg: &str, lang: Lang) -> String {
    let m = msg.to_lowercase();
    let has = |ks: &[&str]| ks.iter().any(|k| m.contains(k));
    let key = if has(&["refused"]) {
        "wslog.err.refused"
    } else if has(&["timeout", "timed out", "deadline"]) {
        "wslog.err.timeout"
    } else if has(&["lookup", "resolve", "dns", "name or service", "no such host", "nodename"]) {
        "wslog.err.dns"
    } else if has(&["unreachable", "no route", "network is", "network error"]) {
        "wslog.err.network"
    } else if has(&["tls", "certificate", "ssl", "handshake failed"]) {
        "wslog.err.tls"
    } else if has(&["http error", "http status", "status code", "forbidden", "unauthorized"]) {
        "wslog.err.http"
    } else if has(&["reset", "broken pipe", "aborted", "closed", "eof", "pong failed", "ping failed", "without closing"]) {
        "wslog.err.lost"
    } else {
        "wslog.err.other"
    };
    tr(lang, key)
}

/// (label, summary) for a row, in the UI language. Plain words only: no protocol terms, no raw frames, no OS codes.
pub fn describe(ev: &Ev, lang: Lang) -> (String, String) {
    let n = |key: &str, v: &dyn std::fmt::Display| tr(lang, key).replace("{n}", &v.to_string());
    match ev {
        Ev::Connecting { attempt } => (tr(lang, "wslog.ev.connecting"), n("wslog.attempt", attempt)),
        Ev::Open => (tr(lang, "wslog.ev.open"), String::new()),
        Ev::Close { code, reason } => (tr(lang, "wslog.ev.close"), close_text(*code, reason, lang)),
        Ev::Error { msg } => (tr(lang, "wslog.ev.error"), error_text(msg, lang)),
        Ev::Reconnect { attempt, delay_ms } => (
            tr(lang, "wslog.ev.reconnect"),
            format!("{} · {}", n("wslog.attempt", attempt), tr(lang, "wslog.in").replace("{s}", &seconds(*delay_ms))),
        ),
        Ev::Received { raw } => {
            let key = match kind_of(raw) {
                Kind::Alert => "wslog.ev.alert",
                Kind::Heartbeat => "wslog.ev.heartbeat",
                Kind::System => "wslog.ev.system",
            };
            (tr(lang, key), n("wslog.bytes", &raw.len()))
        }
        Ev::Sent { raw } => (tr(lang, "wslog.ev.sent"), n("wslog.bytes", &raw.len())),
    }
}

/// The raw body as indented JSON, or as received when it is not valid JSON. It re-indents the text itself instead
/// of parsing and re-writing it, so key order, number spelling and string escapes are exactly what the feed sent.
pub fn pretty(raw: &str) -> String {
    if serde_json::from_str::<serde_json::Value>(raw).is_err() {
        return raw.to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() * 2);
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth {
            out.push_str("  ");
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                let close = if c == '{' { '}' } else { ']' };
                let next = chars[i..].iter().position(|x| !x.is_whitespace()).map(|k| i + k);
                if next.is_some_and(|k| chars[k] == close) {
                    out.push(close);
                    i = next.unwrap_or(i) + 1;
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(',');
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    out
}

/// For a label that is read in a right-to-left layout: a left-to-right mark in front of every line
/// makes each line its own LTR paragraph, so Hebrew inside the JSON cannot flip the layout.
pub fn ltr_lines(text: &str) -> String {
    text.lines().map(|l| format!("\u{200e}{l}")).collect::<Vec<_>>().join("\n")
}

/// Plain text for Copy all and Export: English labels, full local date and time, newest last. Every event that has a
/// raw body (a message, or the code or text behind a close or error) gets it pretty-printed and indented under its line.
pub fn export_text(entries: &[Arc<Entry>], dropped: u64) -> String {
    let mut out = String::new();
    out.push_str(&format!("War Room connection log · {} events", entries.len()));
    if dropped > 0 {
        out.push_str(&format!(" · {}", tr(Lang::En, "wslog.dropped").replace("{n}", &dropped.to_string())));
    }
    out.push('\n');
    for e in entries {
        let (label, detail) = describe(&e.ev, Lang::En);
        if detail.is_empty() {
            out.push_str(&format!("{}  {}\n", clock_full(e.at_ms), label));
        } else {
            out.push_str(&format!("{}  {}  {}\n", clock_full(e.at_ms), label, detail));
        }
        if let Some(raw) = raw_of(&e.ev) {
            for l in pretty(&raw).lines() {
                out.push_str("    ");
                out.push_str(l);
                out.push('\n');
            }
        }
    }
    out
}

/// Write the export under `dir` as `ws-log-YYYYMMDD-HHMMSS.txt`; returns the path.
pub fn export_to(dir: &std::path::Path, entries: &[Arc<Entry>], dropped: u64) -> std::io::Result<std::path::PathBuf> {
    use chrono::TimeZone;
    std::fs::create_dir_all(dir)?;
    let stamp = match chrono::Local.timestamp_millis_opt(now_ms()) {
        chrono::LocalResult::Single(t) => t.format("%Y%m%d-%H%M%S").to_string(),
        _ => "log".into(),
    };
    let path = dir.join(format!("ws-log-{stamp}.txt"));
    std::fs::write(&path, export_text(entries, dropped))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(seq: u64, ev: Ev) -> Entry {
        Entry { seq, at_ms: 1_700_000_000_000 + seq as i64, ev }
    }
    fn a(seq: u64, ev: Ev) -> Arc<Entry> {
        Arc::new(e(seq, ev))
    }

    #[test]
    fn the_ring_never_grows_past_its_bound_and_evicts_the_oldest() {
        let mut r = Ring::default();
        for i in 0..(RING_CAP as u64 + 500) {
            r.push(e(i, Ev::Open));
        }
        assert_eq!(r.len(), RING_CAP);
        let s = r.snapshot();
        assert_eq!(s.first().unwrap().seq, 500);
        assert_eq!(s.last().unwrap().seq, RING_CAP as u64 + 499);
        assert_eq!(r.rev, RING_CAP as u64 + 500);
        assert_eq!(r.evicted, 500);
    }

    #[test]
    fn evicted_entries_count_as_not_kept_together_with_channel_drops() {
        let shared = Shared::new();
        {
            let mut r = shared.ring.lock().unwrap();
            for i in 0..(RING_CAP as u64 + 3) {
                r.push(e(i, Ev::Open));
            }
        }
        assert_eq!(shared.dropped(), 3);
        shared.dropped.fetch_add(4, Ordering::Relaxed);
        assert_eq!(shared.dropped(), 7);
    }

    #[test]
    fn a_full_channel_drops_and_counts_without_blocking() {
        let (rec, rx, shared) = start_with_cap(4);
        let t0 = std::time::Instant::now();
        for i in 0..10_000 {
            rec.record(Ev::Received { raw: format!("{{\"i\":{i}}}") });
        }
        // Nobody is draining, so only 4 fit; the other 9,996 were dropped, and none of the calls waited.
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "record blocked: {:?}", t0.elapsed());
        assert_eq!(shared.dropped(), 9_996);
        assert_eq!(rx.try_iter().count(), 4);
    }

    #[test]
    fn the_consumer_thread_moves_entries_into_the_ring() {
        let (rec, shared) = start();
        rec.record(Ev::Open);
        rec.record(Ev::Close { code: Some(1006), reason: "x".into() });
        for _ in 0..200 {
            if shared.snapshot().len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let s = shared.snapshot();
        assert_eq!(s.len(), 2);
        assert!(s[0].seq < s[1].seq);
        assert_eq!(shared.dropped(), 0);
    }

    /// Cost of one `record` call with the consumer draining (run with `--ignored --nocapture`).
    #[test]
    #[ignore]
    fn bench_record_cost() {
        let (rec, shared) = start();
        let raw = "x".repeat(600);
        let n = 200_000;
        let mut worst = 0u128;
        let t0 = std::time::Instant::now();
        for _ in 0..n {
            let t = std::time::Instant::now();
            rec.record(Ev::Received { raw: raw.clone() });
            worst = worst.max(t.elapsed().as_nanos());
        }
        let total = t0.elapsed();
        println!(
            "record(): {:.0} ns/call average (incl. building the 600-byte entry), worst {} ns, {} recorded then {} dropped by the full channel",
            total.as_nanos() as f64 / n as f64,
            worst,
            n as u64 - shared.dropped(),
            shared.dropped()
        );
        let off = Recorder::off();
        let t0 = std::time::Instant::now();
        for _ in 0..n {
            off.record(Ev::Open);
        }
        println!("off recorder: {:.1} ns/call", t0.elapsed().as_nanos() as f64 / n as f64);
    }

    #[test]
    fn an_off_recorder_records_nothing() {
        let rec = Recorder::off();
        rec.record(Ev::Open);
        assert_eq!(rec.dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_close_is_plain_language_in_both_languages_with_no_english_in_hebrew() {
        let ev = Ev::Close { code: Some(1001), reason: "going away".into() };
        let (l, d) = describe(&ev, Lang::En);
        assert_eq!(l, "Closed");
        assert_eq!(d, "The other side disconnected · 1001");
        let (l, d) = describe(&ev, Lang::He);
        assert_eq!(l, "נסגר");
        assert_eq!(d, "הצד השני התנתק · 1001");
        // The server's own free text never reaches the row; it is in the expanded detail.
        assert!(!d.contains("going away"));
        let (_, d) = describe(&Ev::Close { code: None, reason: String::new() }, Lang::En);
        assert_eq!(d, "The connection ended without notice");
        let (_, d) = describe(&Ev::Close { code: Some(1000), reason: "closed by the app".into() }, Lang::En);
        assert_eq!(d, "Closed by the app · 1000");
        let (_, d) = describe(&Ev::Close { code: Some(1011), reason: String::new() }, Lang::He);
        assert_eq!(d, "הייתה תקלה בשרת · 1011");
        let (_, d) = describe(&Ev::Close { code: Some(4001), reason: "x".into() }, Lang::En);
        assert_eq!(d, "Closed by the other side · 4001");
        // Every Hebrew close summary is free of Latin letters.
        for c in [None, Some(1000), Some(1001), Some(1006), Some(1011), Some(1013), Some(4000)] {
            let (_, d) = describe(&Ev::Close { code: c, reason: "going away".into() }, Lang::He);
            assert!(!d.chars().any(|ch| ch.is_ascii_alphabetic()), "{d}");
        }
    }

    #[test]
    fn an_error_row_has_no_os_codes_and_no_library_text() {
        let cases = [
            ("IO error: Connection refused (os error 111)", "Connection refused", "החיבור נדחה"),
            ("IO error: Connection reset by peer (os error 104)", "Connection lost", "החיבור נותק"),
            ("connect timeout", "Connection timed out", "תם הזמן לחיבור"),
            ("IO error: failed to lookup address information: Name or service not known", "Server address not found", "כתובת השרת לא נמצאה"),
            ("IO error: Network is unreachable (os error 101)", "No route to the network", "אין גישה לרשת"),
            ("TLS error: invalid certificate", "Secure connection failed", "החיבור המאובטח נכשל"),
            ("HTTP error: 403 Forbidden", "The server turned the request down", "השרת דחה את הבקשה"),
            ("pong failed", "Connection lost", "החיבור נותק"),
            ("WebSocket protocol error: something new", "Connection error", "שגיאת חיבור"),
        ];
        for (raw, en, he) in cases {
            let ev = Ev::Error { msg: raw.into() };
            let (l, d) = describe(&ev, Lang::En);
            assert_eq!((l.as_str(), d.as_str()), ("Error", en), "{raw}");
            assert!(!d.contains("IO error") && !d.contains("os error"), "{d}");
            let (_, d) = describe(&ev, Lang::He);
            assert_eq!(d, he, "{raw}");
            assert!(!d.chars().any(|c| c.is_ascii_alphabetic()), "{d}");
            // The original text is kept for the expanded detail.
            let v: serde_json::Value = serde_json::from_str(&raw_of(&ev).unwrap()).unwrap();
            assert_eq!(v["error"], raw);
        }
    }

    #[test]
    fn a_close_keeps_its_raw_code_and_text_for_the_expanded_detail() {
        let raw = raw_of(&Ev::Close { code: Some(1001), reason: "going away".into() }).unwrap();
        assert_eq!(pretty(&raw), "{\n  \"code\": 1001,\n  \"reason\": \"going away\"\n}");
        assert!(raw_of(&Ev::Close { code: None, reason: String::new() }).unwrap().contains("\"code\":null"));
        assert!(raw_of(&Ev::Open).is_none());
        assert!(has_raw(&Ev::Error { msg: String::new() }) && has_raw(&Ev::Close { code: None, reason: String::new() }));
        assert!(!has_raw(&Ev::Reconnect { attempt: 1, delay_ms: 1 }) && !has_raw(&Ev::Connecting { attempt: 1 }));
    }

    #[test]
    fn a_reconnect_shows_the_attempt_and_the_backoff() {
        let (l, d) = describe(&Ev::Reconnect { attempt: 3, delay_ms: 8200 }, Lang::En);
        assert_eq!(l, "Reconnect");
        assert_eq!(d, "attempt 3 · in 8.2 s");
        let (_, d) = describe(&Ev::Reconnect { attempt: 3, delay_ms: 8200 }, Lang::He);
        assert_eq!(d, "ניסיון 3 · בעוד 8.2 שנ׳");
    }

    #[test]
    fn a_message_row_is_a_plain_type_and_a_size_never_the_json() {
        let alert = "{\"type\":\"ALERT\",\"data\":{\"cities\":[\"x\"]}}";
        let (l, d) = describe(&Ev::Received { raw: alert.into() }, Lang::En);
        assert_eq!((l.as_str(), d.as_str()), ("Alert", format!("{} B", alert.len()).as_str()));
        let (l, d) = describe(&Ev::Received { raw: alert.into() }, Lang::He);
        assert_eq!(l, "התרעה");
        assert_eq!(d, format!("{} בייט", alert.len()));
        let hb = "{\"type\":\"HEARTBEAT\",\"data\":{\"seq\":1}}";
        assert_eq!(describe(&Ev::Received { raw: hb.into() }, Lang::En).0, "Heartbeat");
        assert_eq!(describe(&Ev::Received { raw: hb.into() }, Lang::He).0, "פעימה");
        for raw in ["{\"type\":\"SYSTEM_MESSAGE\"}", "{\"x\":1}", "not json", "", "[1]"] {
            let (l, d) = describe(&Ev::Received { raw: raw.into() }, Lang::En);
            assert_eq!(l, "System message", "{raw}");
            assert!(!d.contains('{') && !d.contains("Received"), "{d}");
        }
        assert_eq!(describe(&Ev::Received { raw: "{\"type\":\"SYSTEM_MESSAGE\"}".into() }, Lang::He).0, "הודעת מערכת");
        assert_eq!(kind_of("{\"type\":\"alert\"}"), Kind::Alert);
        assert_eq!(kind_of("{\"type\":\"Ping\"}"), Kind::Heartbeat);
    }

    #[test]
    fn times_are_24_hour() {
        // Every hour of a day shows as HH with two digits and no AM/PM.
        for h in 0..24i64 {
            let c = clock(1_700_000_000_000 + h * 3_600_000);
            assert_eq!(c.len(), 12, "{c}");
            assert!(!c.contains('M'));
            let hh: u32 = c[..2].parse().unwrap();
            assert!(hh < 24);
        }
        assert!(clock_full(1_700_000_000_000).starts_with("2023-"));
    }

    #[test]
    fn pretty_json_is_indented_and_other_text_is_untouched() {
        assert_eq!(pretty("{\"a\":[1,2]}"), "{\n  \"a\": [\n    1,\n    2\n  ]\n}");
        // Key order, number spelling and escapes stay as sent; empty containers stay compact.
        assert_eq!(
            pretty("{ \"type\" : \"A\", \"n\":1.50, \"s\":\"q\\\"{,}\\u05d0\", \"e\": { }, \"l\":[ ], \"o\":[{\"z\":null,\"a\":true}] }"),
            "{\n  \"type\": \"A\",\n  \"n\": 1.50,\n  \"s\": \"q\\\"{,}\\u05d0\",\n  \"e\": {},\n  \"l\": [],\n  \"o\": [\n    {\n      \"z\": null,\n      \"a\": true\n    }\n  ]\n}"
        );
        assert_eq!(pretty("not json"), "not json");
        assert_eq!(ltr_lines("a\nב"), "\u{200e}a\n\u{200e}ב");
    }

    #[test]
    fn export_has_every_event_and_the_pretty_body_and_the_drop_count() {
        let entries = vec![
            a(0, Ev::Connecting { attempt: 1 }),
            a(1, Ev::Open),
            a(2, Ev::Received { raw: "{\"cat\":\"1\",\"data\":[\"תל אביב\"]}".into() }),
            a(3, Ev::Close { code: Some(1011), reason: "boom".into() }),
            a(4, Ev::Reconnect { attempt: 1, delay_ms: 1900 }),
        ];
        let t = export_text(&entries, 7);
        assert!(t.starts_with("War Room connection log · 5 events · 7 older events weren\u{2019}t kept\n"), "{t}");
        assert!(t.contains("Connecting  attempt 1"));
        assert!(t.contains("Closed  The server had a problem · 1011\n"), "{t}");
        // The raw code and text behind a plain summary are in the export.
        assert!(t.contains("    {\n      \"code\": 1011,\n      \"reason\": \"boom\"\n    }"), "{t}");
        assert!(t.contains("Reconnect  attempt 1 · in 1.9 s"));
        assert!(t.contains("    {\n      \"cat\": \"1\",\n      \"data\": [\n        \"תל אביב\"\n      ]\n    }"), "{t}");
        // Oldest first, so the file reads top to bottom in time.
        assert!(t.find("Connecting").unwrap() < t.find("Reconnect").unwrap());
    }

    #[test]
    fn export_writes_a_file_with_the_same_text() {
        let dir = std::env::temp_dir().join(format!("wr-wslog-test-{}", std::process::id()));
        let entries = vec![a(0, Ev::Open), a(1, Ev::Error { msg: "refused".into() })];
        let path = export_to(&dir, &entries, 0).unwrap();
        assert!(path.file_name().unwrap().to_string_lossy().starts_with("ws-log-"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), export_text(&entries, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_error_is_coloured_and_reconnect_and_closed_stay_plain() {
        assert_eq!(tone(&Ev::Open), 0);
        assert_eq!(tone(&Ev::Reconnect { attempt: 1, delay_ms: 1 }), 0);
        assert_eq!(tone(&Ev::Close { code: Some(1001), reason: String::new() }), 0);
        assert_eq!(tone(&Ev::Error { msg: String::new() }), 2);
        assert_eq!(tone(&Ev::Received { raw: String::new() }), 3);
        assert!(has_raw(&Ev::Sent { raw: String::new() }) && !has_raw(&Ev::Open));
    }
}
