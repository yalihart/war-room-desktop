//! Tzofar websocket. This thread only moves text. Parsing happens on the
//! alert thread, so a bad frame cannot tear the socket down.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use warroom_core::{Reconnect, TZOFAR_ORIGIN, TZOFAR_USER_AGENT, TZOFAR_WS_URL};

use crate::runtime::Cmd;
use crate::wslog::{Ev, Recorder};

pub fn spawn(tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder) {
    // The override is a local test seam: release builds never read it.
    #[cfg(any(debug_assertions, feature = "update-mock"))]
    let over = std::env::var("WARROOM_WS_URL").ok();
    #[cfg(not(any(debug_assertions, feature = "update-mock")))]
    let over: Option<String> = None;
    spawn_to(ws_url(over.as_deref()), tx, stop, log);
}

fn spawn_to(url: String, tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder) {
    std::thread::Builder::new()
        .name("warroom-ws".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(rt) = rt else {
                let _ = tx.send(Cmd::Conn {
                    state: 0,
                    backoff_ms: 0,
                    detail: "tokio runtime failed".into(),
                });
                return;
            };
            rt.block_on(run(tx, stop, log, url));
        })
        .ok();
}

/// A connection that stayed open this long counts as a good session: the next drop reconnects from the first
/// backoff step. Time, not a first frame, because the feed can be silent for hours between alerts (a frame-based
/// rule would never fire in quiet times); and a server that accepts and drops at once never reaches it, so a
/// flapping server still backs off.
pub const STABLE_AFTER: Duration = Duration::from_secs(20);

/// Whether a connection that was open for `open_for` (None: it never opened) earns a fresh backoff.
pub fn earned_reset(open_for: Option<Duration>, stable_after: Duration) -> bool {
    open_for.is_some_and(|d| d >= stable_after)
}

/// The connection is checked for life: after `PING_EVERY` with nothing received the app pings, and the server
/// answers (it does: `the_real_feed_answers_a_ping`). When nothing at all has arrived for `DEAD_AFTER` (no alert,
/// no ping, no answer to ours) the connection is dead even though the socket still looks open (a sleeping laptop, a
/// router that dropped the route, a pulled cable): it is closed and connected again, so the header never says
/// "Connected" over a feed that cannot deliver an alert.
pub const PING_EVERY: Duration = Duration::from_secs(15);

/// When anything last arrived from the feed (unix ms; 0 before the first connection). Read by the header.
pub static LAST_HEARD_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

fn mark_heard() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    LAST_HEARD_MS.store(now, Ordering::Relaxed);
}
pub const DEAD_AFTER: Duration = Duration::from_secs(40);

/// The timing of one connection: when it counts as a good session, and the liveness check.
#[derive(Clone, Copy)]
pub struct Timing {
    pub stable_after: Duration,
    pub ping_every: Duration,
    pub dead_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { stable_after: STABLE_AFTER, ping_every: PING_EVERY, dead_after: DEAD_AFTER }
    }
}

async fn run(tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder, url: String) {
    run_timed(tx, stop, log, url, Timing::default()).await
}

#[cfg(test)]
async fn run_with(tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder, url: String, stable_after: Duration) {
    run_timed(tx, stop, log, url, Timing { stable_after, ..Timing::default() }).await
}

async fn run_timed(tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder, url: String, timing: Timing) {
    let stable_after = timing.stable_after;
    let mut reconnect = Reconnect::default();
    // Connect tries since the last good session (the first ever connect is try 1).
    let mut tries: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        tries += 1;
        log.record(Ev::Connecting { attempt: tries });
        let _ = tx.send(Cmd::Conn {
            state: if reconnect.attempt() == 0 { 1 } else { 2 },
            backoff_ms: 0,
            detail: String::new(),
        });
        let mut opened: Option<Instant> = None;
        let res = connect_once(&tx, &stop, &log, &url, &mut opened, timing).await;
        if earned_reset(opened.map(|t| t.elapsed()), stable_after) {
            reconnect.reset();
            tries = 0;
        }
        match res {
            Ok(()) => {
                reconnect.reset();
                tries = 0;
            }
            Err(err) => {
                let unit = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(1);
                let delay = reconnect.next_delay_ms(unit);
                log.record(Ev::Reconnect { attempt: reconnect.attempt(), delay_ms: delay });
                let _ = tx.send(Cmd::Conn {
                    state: 2,
                    backoff_ms: delay,
                    detail: err,
                });
                let _ = tx.send(Cmd::Reconnected);
                sleep_interruptible(delay, &stop).await;
            }
        }
    }
}

/// The feed URL. `WARROOM_WS_URL` replaces it for local testing, but only with a loopback address, so
/// the override can never point the app at another host.
/// The check is strict (`loopback_ws_url`): userinfo such as `ws://localhost:80@evil.com/` names `evil.com` as the
/// host and is rejected.
pub fn ws_url(over: Option<&str>) -> String {
    match over {
        Some(u) if warroom_core::loopback_ws_url(u) => u.to_string(),
        _ => TZOFAR_WS_URL.to_string(),
    }
}

/// What the log records for a received frame. Ping and pong are never logged.
fn log_event(msg: &Message) -> Option<Ev> {
    match msg {
        Message::Text(t) => Some(Ev::Received { raw: t.to_string() }),
        Message::Binary(b) => Some(Ev::Received { raw: String::from_utf8_lossy(b).into_owned() }),
        Message::Close(frame) => Some(match frame {
            Some(f) => Ev::Close { code: Some(u16::from(f.code)), reason: f.reason.to_string() },
            None => Ev::Close { code: None, reason: String::new() },
        }),
        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => None,
    }
}

async fn connect_once(tx: &Sender<Cmd>, stop: &AtomicBool, log: &Recorder, url: &str, opened: &mut Option<Instant>, timing: Timing) -> Result<(), String> {
    let fail = |e: String| {
        log.record(Ev::Error { msg: e.clone() });
        e
    };
    let mut request = url
        .into_client_request()
        .map_err(|e| fail(e.to_string()))?;
    let headers = request.headers_mut();
    headers.insert("Origin", TZOFAR_ORIGIN.parse().map_err(|e| format!("{e}"))?);
    headers.insert(
        "User-Agent",
        TZOFAR_USER_AGENT.parse().map_err(|e| format!("{e}"))?,
    );
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(12), tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| fail("connect timeout".to_string()))?
        .map_err(|e| fail(e.to_string()))?;
    log.record(Ev::Open);
    *opened = Some(Instant::now());
    let _ = tx.send(Cmd::Conn {
        state: 3,
        backoff_ms: 0,
        detail: String::new(),
    });
    // when anything last arrived from the server (a frame, a ping, the answer to ours)
    let mut heard = Instant::now();
    mark_heard();
    loop {
        if stop.load(Ordering::Relaxed) {
            log.record(Ev::Close { code: Some(1000), reason: "closed by the app".into() });
            let _ = socket.close(None).await;
            return Ok(());
        }
        tokio::select! {
            msg = socket.next() => {
                if matches!(msg, Some(Ok(_))) {
                    heard = Instant::now();
                    mark_heard();
                }
                // Copy to the log first thing off the hot path: a non-blocking try_send, then the frame
                // goes on to the alert thread exactly as before.
                match &msg {
                    Some(Ok(m)) => {
                        if let Some(ev) = log_event(m) {
                            log.record(ev);
                        }
                    }
                    Some(Err(e)) => {
                        log.record(Ev::Error { msg: e.to_string() });
                    }
                    None => {
                        log.record(Ev::Close { code: None, reason: String::new() });
                    }
                }
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let _ = tx.send(Cmd::Frame(text.to_string()));
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        socket.send(Message::Pong(payload)).await.map_err(|_| fail("pong failed".into()))?;
                    }
                    Some(Ok(Message::Close(_))) | None => return Err("closed".into()),
                    Some(Err(e)) => return Err(e.to_string()),
                    _ => {}
                }
            }
            _ = tokio::time::sleep(timing.ping_every) => {
                if heard.elapsed() >= timing.dead_after {
                    return Err(fail(format!("no reply from the server for {} s", heard.elapsed().as_secs())));
                }
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return Err(fail("ping failed".into()));
                }
            }
        }
    }
}

async fn sleep_interruptible(ms: u64, stop: &AtomicBool) {
    let steps = (ms / 200).max(1);
    for _ in 0..steps {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    /// `cargo test --release -p warroom the_real_feed_answers_a_ping -- --ignored --nocapture`: the liveness check
    /// relies on the server answering a ping with a pong. Talks to the real feed; run by hand.
    #[test]
    #[ignore]
    fn the_real_feed_answers_a_ping() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let mut request = TZOFAR_WS_URL.into_client_request().unwrap();
            request.headers_mut().insert("Origin", TZOFAR_ORIGIN.parse().unwrap());
            request.headers_mut().insert("User-Agent", TZOFAR_USER_AGENT.parse().unwrap());
            let (mut socket, _) = tokio_tungstenite::connect_async(request).await.expect("connect");
            let t = Instant::now();
            socket.send(Message::Ping(vec![7].into())).await.unwrap();
            let got = tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Pong(p))) => return Some(p.to_vec()),
                        Some(Ok(_)) => continue,
                        _ => return None,
                    }
                }
            })
            .await;
            println!("PONG {got:?} after {:?}", t.elapsed());
            assert_eq!(got, Ok(Some(vec![7])));
        });
    }

    /// A server that accepts the connection and then goes silent (it reads nothing, answers no ping, never closes):
    /// the socket still looks open, but the app drops it after `dead_after` and connects again. A server that
    /// answers pings is left alone.
    #[test]
    fn a_feed_that_goes_silent_is_dropped_and_reconnected_and_a_live_one_is_kept() {
        fn serve(answer: bool) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = accepted.clone();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(async move {
                    listener.set_nonblocking(true).unwrap();
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    loop {
                        let Ok((sock, _)) = listener.accept().await else { break };
                        let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else { continue };
                        count.fetch_add(1, Ordering::Relaxed);
                        tokio::spawn(async move {
                            if answer {
                                // reading the stream answers pings
                                while let Some(Ok(_)) = ws.next().await {}
                            } else {
                                // hold the socket open and never read it: no pong ever goes back
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                drop(ws);
                            }
                        });
                    }
                });
            });
            (port, accepted)
        }
        let run_for = |port: u16, secs: f32| {
            let (tx, _rx) = std::sync::mpsc::channel();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let (rec, shared) = crate::wslog::start();
            let stop2 = stop.clone();
            let timing = Timing { stable_after: Duration::from_millis(50), ping_every: Duration::from_millis(100), dead_after: Duration::from_millis(350) };
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(run_timed(tx, stop2, rec, format!("ws://127.0.0.1:{port}/"), timing));
            });
            std::thread::sleep(Duration::from_secs_f32(secs));
            stop.store(true, Ordering::Relaxed);
            shared
        };
        let (silent, silent_sessions) = serve(false);
        run_for(silent, 2.5);
        assert!(silent_sessions.load(Ordering::Relaxed) >= 2, "the silent feed was dropped and connected again: {} session(s)", silent_sessions.load(Ordering::Relaxed));
        let (live, live_sessions) = serve(true);
        run_for(live, 1.5);
        assert_eq!(live_sessions.load(Ordering::Relaxed), 1, "a feed that answers is never dropped");
    }

    #[test]
    fn ping_and_pong_are_not_logged_but_messages_and_closes_are() {
        assert_eq!(log_event(&Message::Ping(vec![1].into())), None);
        assert_eq!(log_event(&Message::Pong(vec![1].into())), None);
        assert_eq!(log_event(&Message::Text("{\"a\":1}".into())), Some(Ev::Received { raw: "{\"a\":1}".into() }));
        let close = Message::Close(Some(CloseFrame { code: CloseCode::Away, reason: "bye".into() }));
        assert_eq!(log_event(&close), Some(Ev::Close { code: Some(1001), reason: "bye".into() }));
        assert_eq!(log_event(&Message::Close(None)), Some(Ev::Close { code: None, reason: String::new() }));
    }

    #[test]
    fn the_url_override_only_accepts_loopback() {
        assert_eq!(ws_url(None), TZOFAR_WS_URL);
        assert_eq!(ws_url(Some("ws://127.0.0.1:9100/x")), "ws://127.0.0.1:9100/x");
        assert_eq!(ws_url(Some("ws://localhost:9100")), "ws://localhost:9100");
        assert_eq!(ws_url(Some("ws://[::1]:9100/")), "ws://[::1]:9100/");
        for bad in [
            "wss://127.0.0.1/x",
            "ws://example.com/",
            "ws://127.0.0.1.evil.com/",
            "ws://evil.com/127.0.0.1",
            "http://127.0.0.1/",
            "",
            "ws://localhost:80@evil.com/",
            "ws://127.0.0.1@evil.com/",
            "ws://localhost.evil.com/",
        ] {
            assert_eq!(ws_url(Some(bad)), TZOFAR_WS_URL, "{bad}");
        }
    }
    /// Alert-path latency with the log off and on (run with `--ignored --nocapture`). A loopback server sends
    /// timestamped alert-sized frames in bursts; the receiver stamps each `Cmd::Frame` the moment the alert thread's
    /// channel gets it. The time is server-send to channel-receive, so it covers the socket read, the log call, and the
    /// hand-off to the alert thread. Everything after the channel (the alert thread) is not touched by the log.
    #[test]
    #[ignore]
    fn bench_alert_path_latency_log_off_vs_on() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Instant;

        const FRAMES: usize = 20_000;
        fn one_run(log: Recorder) -> Vec<u64> {
            let base = Instant::now();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let srv = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(async move {
                    listener.set_nonblocking(true).unwrap();
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    let (sock, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                    let pad = "x".repeat(480);
                    let mut i = 0;
                    while i < FRAMES {
                        for _ in 0..50 {
                            let t = base.elapsed().as_nanos() as u64;
                            let body = format!("{{\"t\":{t},\"i\":{i},\"pad\":\"{pad}\"}}");
                            ws.send(Message::Text(body.into())).await.unwrap();
                            i += 1;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let _ = ws.close(None).await;
                });
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            spawn_to(format!("ws://127.0.0.1:{port}/"), tx, stop.clone(), log);
            let mut lat = Vec::with_capacity(FRAMES);
            while lat.len() < FRAMES {
                match rx.recv_timeout(Duration::from_secs(20)) {
                    Ok(Cmd::Frame(text)) => {
                        let now = base.elapsed().as_nanos() as u64;
                        let t: u64 = text[5..].split(',').next().unwrap().parse().unwrap();
                        lat.push(now.saturating_sub(t));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            stop.store(true, Ordering::Relaxed);
            let _ = srv.join();
            lat
        }
        fn pct(v: &mut [u64], p: f64) -> f64 {
            v.sort_unstable();
            v[((v.len() - 1) as f64 * p) as usize] as f64 / 1000.0
        }
        let report = |name: &str, runs: &mut Vec<Vec<u64>>| {
            let mut all: Vec<u64> = runs.iter().flatten().copied().collect();
            println!(
                "{name:>8}: n={} p50={:.1}us p90={:.1}us p99={:.1}us p99.9={:.1}us max={:.1}us",
                all.len(),
                pct(&mut all, 0.5),
                pct(&mut all, 0.9),
                pct(&mut all, 0.99),
                pct(&mut all, 0.999),
                pct(&mut all, 1.0)
            );
        };
        let (mut off, mut on) = (Vec::new(), Vec::new());
        for round in 0..4 {
            off.push(one_run(Recorder::off()));
            let (rec, shared) = crate::wslog::start();
            on.push(one_run(rec));
            println!("round {round}: log holds {} entries, {} dropped", shared.snapshot().len(), shared.dropped());
        }
        report("log off", &mut off);
        report("log on", &mut on);
    }
    #[test]
    fn only_a_session_that_lasted_resets_the_backoff() {
        let st = Duration::from_secs(20);
        assert!(!earned_reset(None, st), "never opened");
        assert!(!earned_reset(Some(Duration::from_millis(50)), st), "accepted and dropped at once");
        assert!(!earned_reset(Some(Duration::from_secs(19)), st));
        assert!(earned_reset(Some(Duration::from_secs(20)), st));
        assert!(earned_reset(Some(Duration::from_secs(3 * 3600)), st));
    }

    /// A loopback server that completes the handshake, keeps the socket for `hold`, then drops it.
    /// `sessions` connections are served (0 = until the listener is dropped by the test ending).
    fn serve_then_drop(hold: Duration, sessions: usize) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                listener.set_nonblocking(true).unwrap();
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let mut n = 0;
                while sessions == 0 || n < sessions {
                    let Ok((sock, _)) = listener.accept().await else { break };
                    n += 1;
                    if let Ok(ws) = tokio_tungstenite::accept_async(sock).await {
                        tokio::time::sleep(hold).await;
                        // A dropped TCP connection, not a close frame.
                        drop(ws);
                    }
                }
            });
        });
        port
    }

    fn reconnects(shared: &crate::wslog::Shared) -> Vec<(u32, u64)> {
        shared
            .snapshot()
            .iter()
            .filter_map(|e| match e.ev {
                Ev::Reconnect { attempt, delay_ms } => Some((attempt, delay_ms)),
                _ => None,
            })
            .collect()
    }

    fn run_against(port: u16, stable_after: Duration) -> (std::sync::Arc<AtomicBool>, crate::wslog::Shared) {
        let (rec, shared) = crate::wslog::start();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || for _ in rx {});
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let url = format!("ws://127.0.0.1:{port}/");
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(run_with(tx, stop2, rec, url, stable_after));
        });
        (stop, shared)
    }

    fn wait_for(shared: &crate::wslog::Shared, n: usize, secs: u64) -> Vec<(u32, u64)> {
        let t0 = Instant::now();
        loop {
            let r = reconnects(shared);
            if r.len() >= n || t0.elapsed() > Duration::from_secs(secs) {
                return r;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_drop_after_a_good_session_reconnects_at_the_first_step() {
        // Sessions of 700 ms with a 300 ms "stable" threshold: every drop follows a good session.
        let port = serve_then_drop(Duration::from_millis(700), 0);
        let (stop, shared) = run_against(port, Duration::from_millis(300));
        // Wait for two drops: the second reconnect must again be attempt 1 and short (it would be attempt 2, 3.2 s+, before).
        let r = wait_for(&shared, 2, 8);
        stop.store(true, Ordering::Relaxed);
        assert!(r.len() >= 2, "{r:?}");
        for (attempt, delay) in &r[..2] {
            assert_eq!(*attempt, 1, "{r:?}");
            assert!((1_600..=2_000).contains(delay), "{r:?}");
        }
        // The connect try counter restarts too.
        let tries: Vec<u32> = shared
            .snapshot()
            .iter()
            .filter_map(|e| match e.ev {
                Ev::Connecting { attempt } => Some(attempt),
                _ => None,
            })
            .collect();
        assert!(tries.iter().all(|t| *t == 1), "{tries:?}");
    }

    #[test]
    fn a_server_that_drops_at_once_still_backs_off() {
        // Accepts and drops immediately: never stable, so the delays keep growing.
        let port = serve_then_drop(Duration::from_millis(0), 0);
        let (stop, shared) = run_against(port, Duration::from_millis(300));
        let r = wait_for(&shared, 2, 10);
        stop.store(true, Ordering::Relaxed);
        assert!(r.len() >= 2, "{r:?}");
        assert_eq!(r[0].0, 1);
        assert_eq!(r[1].0, 2, "{r:?}");
        assert!((3_200..=4_000).contains(&r[1].1), "{r:?}");
    }
}
