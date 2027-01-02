//! Tzofar websocket. This thread only moves text. Parsing happens on the
//! alert thread, so a bad frame cannot tear the socket down.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use warroom_core::{
    FeedSource, FeedSourceOrder, Reconnect, RELAY_WS_URL, TZOFAR_ORIGIN, TZOFAR_USER_AGENT,
    TZOFAR_WS_URL,
};

use crate::runtime::Cmd;
use crate::wslog::{Ev, Recorder};

/// Currently active live source: 0 = none, 1 = Direct, 2 = Relay.
pub static ACTIVE_SOURCE: AtomicU8 = AtomicU8::new(0);

pub fn active_source() -> Option<FeedSource> {
    match ACTIVE_SOURCE.load(Ordering::Relaxed) {
        1 => Some(FeedSource::Direct),
        2 => Some(FeedSource::Relay),
        _ => None,
    }
}

fn store_active_source(src: Option<FeedSource>) {
    let v = match src {
        None => 0,
        Some(FeedSource::Direct) => 1,
        Some(FeedSource::Relay) => 2,
    };
    ACTIVE_SOURCE.store(v, Ordering::Relaxed);
}

pub fn spawn(
    tx: Sender<Cmd>,
    stop: std::sync::Arc<AtomicBool>,
    log: Recorder,
    order: std::sync::Arc<AtomicU8>,
) {
    // The overrides are local test seams: release builds never read them.
    #[cfg(any(debug_assertions, feature = "update-mock"))]
    let direct_over = std::env::var("WARROOM_WS_URL").ok();
    #[cfg(not(any(debug_assertions, feature = "update-mock")))]
    let direct_over: Option<String> = None;

    #[cfg(any(debug_assertions, feature = "update-mock"))]
    let relay_over = std::env::var("WARROOM_RELAY_WS_URL").ok();
    #[cfg(not(any(debug_assertions, feature = "update-mock")))]
    let relay_over: Option<String> = None;

    spawn_dual(
        ws_url(direct_over.as_deref()),
        relay_ws_url(relay_over.as_deref()),
        tx,
        stop,
        log,
        order,
    );
}

fn spawn_dual(
    direct_url: String,
    relay_url: String,
    tx: Sender<Cmd>,
    stop: std::sync::Arc<AtomicBool>,
    log: Recorder,
    order: std::sync::Arc<AtomicU8>,
) {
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
                    source: None,
                    relay_source_down: false,
                });
                return;
            };
            rt.block_on(run_dual(
                tx,
                stop,
                log,
                direct_url,
                relay_url,
                order,
                Timing::default(),
            ));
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
/// answers (it does: `the_real_feed_answers_a_ping`).
///
/// Measured against live `wss://ws.tzevaadom.co.il/socket?platform=ANDROID`: Tzofar sends no guaranteed
/// short-cadence application heartbeat between alerts (occasional 0-byte binary frames, with 45+ s quiet spans),
/// but answers RFC 6455 WebSocket `Ping` frames with `Pong` in ~214 ms.
///
/// Therefore we ping every `PING_EVERY = 15 s` when idle and declare a source silent/dead after `DEAD_AFTER = 40 s`
/// (2 missed 15 s ping cycles + 10 s margin, >2.5x `PING_EVERY` and >180x observed RTT). When the primary goes
/// silent or drops, the coordinator immediately fails over to the hot-standby backup while reconnecting the primary.
pub const PING_EVERY: Duration = Duration::from_secs(15);

/// When anything last arrived from the feed (unix ms; 0 before the first connection). Read by the header.
pub static LAST_HEARD_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

#[cfg(test)]
fn mark_heard() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    LAST_HEARD_MS.store(now, Ordering::Relaxed);
}
pub const DEAD_AFTER: Duration = Duration::from_secs(40);
/// Relay sends WARROOM_RELAY_STATUS every 10 s; treat heartbeat as lost after 35 s (3 missed heartbeats + margin, per warroom-relay README).
pub const RELAY_STATUS_TIMEOUT: Duration = Duration::from_secs(35);
/// Maximum age of the relay's last upstream frame/pong relative to server_time before upstream is stale.
pub const RELAY_UPSTREAM_STALE_MS: i64 = 45_000;

/// The timing of one connection: when it counts as a good session, and the liveness check.
#[derive(Clone, Copy)]
pub struct Timing {
    pub stable_after: Duration,
    pub ping_every: Duration,
    pub dead_after: Duration,
    pub relay_status_timeout: Duration,
    pub relay_upstream_stale_ms: i64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            stable_after: STABLE_AFTER,
            ping_every: PING_EVERY,
            dead_after: DEAD_AFTER,
            relay_status_timeout: RELAY_STATUS_TIMEOUT,
            relay_upstream_stale_ms: RELAY_UPSTREAM_STALE_MS,
        }
    }
}

#[cfg(test)]
fn spawn_to(url: String, tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder) {
    std::thread::Builder::new()
        .name("warroom-ws-test".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(rt) = rt else {
                let _ = tx.send(Cmd::Conn {
                    state: 0,
                    backoff_ms: 0,
                    detail: "tokio runtime failed".into(),
                    source: None,
                    relay_source_down: false,
                });
                return;
            };
            rt.block_on(run(tx, stop, log, url));
        })
        .ok();
}

#[cfg(test)]
async fn run(tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder, url: String) {
    run_timed(tx, stop, log, url, Timing::default()).await
}

#[cfg(test)]
async fn run_with(tx: Sender<Cmd>, stop: std::sync::Arc<AtomicBool>, log: Recorder, url: String, stable_after: Duration) {
    run_timed(tx, stop, log, url, Timing { stable_after, ..Timing::default() }).await
}

#[cfg(test)]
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
            source: None,
            relay_source_down: false,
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
                    source: None,
                    relay_source_down: false,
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

/// The relay feed URL. Always pinned to `wss://alerts.yalihart.com` in release builds;
/// loopback test overrides are allowed only in debug/test builds via `loopback_ws_url`.
pub fn relay_ws_url(over: Option<&str>) -> String {
    match over {
        Some(u) if warroom_core::loopback_ws_url(u) => u.to_string(),
        _ if warroom_core::allowed_relay_ws_url(RELAY_WS_URL) => RELAY_WS_URL.to_string(),
        _ => TZOFAR_WS_URL.to_string(),
    }
}

fn unix_ms_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parsed health status sent by the Israeli relay (`WARROOM_RELAY_STATUS`).
/// Handled strictly on the health side and never forwarded to the alert pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayStatus {
    pub v: u64,
    pub upstream_connected: bool,
    pub last_upstream_frame_at: Option<i64>,
    pub last_upstream_pong_at: Option<i64>,
    pub server_time: i64,
}

impl RelayStatus {
    /// True when the relay's upstream connection has recent frame or pong activity.
    pub fn is_upstream_fresh(&self, max_stale_ms: i64) -> bool {
        let last = match (self.last_upstream_frame_at, self.last_upstream_pong_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let Some(last_ms) = last else {
            return false;
        };
        self.server_time.saturating_sub(last_ms) <= max_stale_ms
    }
}

/// Parses a `WARROOM_RELAY_STATUS` control message. Returns `None` for all normal Tzofar frames.
pub fn parse_relay_status(raw: &str) -> Option<RelayStatus> {
    if !raw.contains("WARROOM_RELAY_STATUS") {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    if val.get("type")?.as_str()? != "WARROOM_RELAY_STATUS" {
        return None;
    }
    let v = val.get("v").and_then(|v| v.as_u64()).unwrap_or(1);
    let upstream_connected = val.get("upstream_connected")?.as_bool()?;
    let last_upstream_frame_at = val.get("last_upstream_frame_at").and_then(|v| v.as_i64());
    let last_upstream_pong_at = val.get("last_upstream_pong_at").and_then(|v| v.as_i64());
    let server_time = val.get("server_time")?.as_i64()?;
    Some(RelayStatus {
        v,
        upstream_connected,
        last_upstream_frame_at,
        last_upstream_pong_at,
        server_time,
    })
}

#[derive(Clone, Debug)]
enum DirectHealth {
    Down {
        state: u8,
        backoff_ms: u64,
        detail: String,
    },
    /// Socket handshake completed, awaiting first pong/frame before claiming "Connected".
    Opening,
    /// Socket open and verified live via at least one pong or frame.
    Verified {
        last_heard: Instant,
        last_heard_unix_ms: i64,
    },
}

impl Default for DirectHealth {
    fn default() -> Self {
        Self::Down {
            state: 1,
            backoff_ms: 0,
            detail: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
enum RelayHealth {
    Down {
        state: u8,
        backoff_ms: u64,
        detail: String,
    },
    /// Socket open; tracks socket liveness and the latest WARROOM_RELAY_STATUS heartbeat.
    Open {
        last_heard: Instant,
        last_heard_unix_ms: i64,
        last_status: Option<(Instant, RelayStatus)>,
    },
}

impl Default for RelayHealth {
    fn default() -> Self {
        Self::Down {
            state: 1,
            backoff_ms: 0,
            detail: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnSnapshot {
    pub state: u8,
    pub source: Option<FeedSource>,
    pub backoff_ms: u64,
    pub detail: String,
    pub last_heard_unix_ms: i64,
    pub relay_source_down: bool,
}

/// Deterministic failover and switch-back state machine for the dual hot-standby feed.
/// Runs off the alert path so health tracking never delays frame delivery.
/// Never reports false confidence: Direct requires verified pong/frame liveness, and
/// Relay requires recent `WARROOM_RELAY_STATUS` heartbeats with a fresh connected upstream.
#[derive(Clone, Debug)]
pub struct SourceSelector {
    order: FeedSourceOrder,
    direct: DirectHealth,
    relay: RelayHealth,
}

impl SourceSelector {
    pub fn new(order: FeedSourceOrder) -> Self {
        Self {
            order,
            direct: DirectHealth::default(),
            relay: RelayHealth::default(),
        }
    }

    pub fn set_order(&mut self, order: FeedSourceOrder) {
        self.order = order;
    }

    pub fn on_socket_open(&mut self, src: FeedSource, now: Instant, unix_ms: i64) {
        match src {
            FeedSource::Direct => {
                self.direct = DirectHealth::Opening;
            }
            FeedSource::Relay => {
                self.relay = RelayHealth::Open {
                    last_heard: now,
                    last_heard_unix_ms: unix_ms,
                    last_status: None,
                };
            }
        }
    }

    pub fn on_heard(&mut self, src: FeedSource, now: Instant, unix_ms: i64) {
        match src {
            FeedSource::Direct => {
                self.direct = DirectHealth::Verified {
                    last_heard: now,
                    last_heard_unix_ms: unix_ms,
                };
            }
            FeedSource::Relay => match &mut self.relay {
                RelayHealth::Open {
                    last_heard,
                    last_heard_unix_ms,
                    ..
                } => {
                    *last_heard = now;
                    *last_heard_unix_ms = unix_ms;
                }
                slot => {
                    *slot = RelayHealth::Open {
                        last_heard: now,
                        last_heard_unix_ms: unix_ms,
                        last_status: None,
                    };
                }
            },
        }
    }

    pub fn on_relay_status(&mut self, now: Instant, unix_ms: i64, status: RelayStatus) {
        match &mut self.relay {
            RelayHealth::Open {
                last_heard,
                last_heard_unix_ms,
                last_status,
            } => {
                *last_heard = now;
                *last_heard_unix_ms = unix_ms;
                *last_status = Some((now, status));
            }
            slot => {
                *slot = RelayHealth::Open {
                    last_heard: now,
                    last_heard_unix_ms: unix_ms,
                    last_status: Some((now, status)),
                };
            }
        }
    }

    pub fn on_down(&mut self, src: FeedSource, state: u8, backoff_ms: u64, detail: String) {
        match src {
            FeedSource::Direct => {
                self.direct = DirectHealth::Down {
                    state,
                    backoff_ms,
                    detail,
                };
            }
            FeedSource::Relay => {
                self.relay = RelayHealth::Down {
                    state,
                    backoff_ms,
                    detail,
                };
            }
        }
    }

    pub fn is_healthy(&self, src: FeedSource, now: Instant, timing: Timing) -> bool {
        match src {
            FeedSource::Direct => match &self.direct {
                DirectHealth::Verified { last_heard, .. } => {
                    now.saturating_duration_since(*last_heard) < timing.dead_after
                }
                DirectHealth::Opening | DirectHealth::Down { .. } => false,
            },
            FeedSource::Relay => match &self.relay {
                RelayHealth::Open {
                    last_heard,
                    last_status: Some((status_at, status)),
                    ..
                } => {
                    now.saturating_duration_since(*last_heard) < timing.dead_after
                        && now.saturating_duration_since(*status_at) < timing.relay_status_timeout
                        && status.upstream_connected
                        && status.is_upstream_fresh(timing.relay_upstream_stale_ms)
                }
                _ => false,
            },
        }
    }

    /// True when the relay websocket is alive and sending timely status heartbeats,
    /// but its own upstream source is disconnected or stale.
    pub fn is_relay_reachable_source_down(&self, now: Instant, timing: Timing) -> bool {
        match &self.relay {
            RelayHealth::Open {
                last_heard,
                last_status: Some((status_at, status)),
                ..
            } => {
                now.saturating_duration_since(*last_heard) < timing.dead_after
                    && now.saturating_duration_since(*status_at) < timing.relay_status_timeout
                    && (!status.upstream_connected
                        || !status.is_upstream_fresh(timing.relay_upstream_stale_ms))
            }
            _ => false,
        }
    }

    fn heard_unix_ms(&self, src: FeedSource) -> i64 {
        match src {
            FeedSource::Direct => match &self.direct {
                DirectHealth::Verified { last_heard_unix_ms, .. } => *last_heard_unix_ms,
                _ => 0,
            },
            FeedSource::Relay => match &self.relay {
                RelayHealth::Open { last_heard_unix_ms, .. } => *last_heard_unix_ms,
                _ => 0,
            },
        }
    }

    pub fn evaluate(&self, now: Instant, timing: Timing) -> ConnSnapshot {
        let primary = self.order.primary();
        let backup = self.order.backup();
        if self.is_healthy(primary, now, timing) {
            return ConnSnapshot {
                state: 3,
                source: Some(primary),
                backoff_ms: 0,
                detail: String::new(),
                last_heard_unix_ms: self.heard_unix_ms(primary),
                relay_source_down: false,
            };
        }
        if self.is_healthy(backup, now, timing) {
            return ConnSnapshot {
                state: 3,
                source: Some(backup),
                backoff_ms: 0,
                detail: String::new(),
                last_heard_unix_ms: self.heard_unix_ms(backup),
                relay_source_down: false,
            };
        }
        let relay_source_down = self.is_relay_reachable_source_down(now, timing);
        let status_of = |src: FeedSource| match src {
            FeedSource::Direct => match &self.direct {
                DirectHealth::Down { state, backoff_ms, detail } => (*state, *backoff_ms, detail.clone()),
                DirectHealth::Opening => (1, 0, String::new()),
                DirectHealth::Verified { .. } => (2, 0, "direct: silent".to_string()),
            },
            FeedSource::Relay => match &self.relay {
                RelayHealth::Down { state, backoff_ms, detail } => (*state, *backoff_ms, detail.clone()),
                RelayHealth::Open { last_status: None, .. } => (1, 0, String::new()),
                RelayHealth::Open { last_status: Some(_), .. } => {
                    (2, 0, "relay: upstream unavailable".to_string())
                }
            },
        };
        let (ps, pb, pd) = status_of(primary);
        let (bs, bb, bd) = status_of(backup);
        let state = if relay_source_down {
            2
        } else if ps == 1 || bs == 1 {
            1
        } else if ps == 2 || bs == 2 {
            2
        } else {
            0
        };
        let backoff_ms = match (pb, bb) {
            (0, b) => b,
            (p, 0) => p,
            (p, b) => p.min(b),
        };
        let detail = if !pd.is_empty() { pd } else { bd };
        ConnSnapshot {
            state,
            source: None,
            backoff_ms,
            detail,
            last_heard_unix_ms: 0,
            relay_source_down,
        }
    }
}

enum SourceEv {
    SocketOpen { src: FeedSource, now: Instant, unix_ms: i64 },
    Heard { src: FeedSource, now: Instant, unix_ms: i64 },
    RelayStatus { now: Instant, unix_ms: i64, status: RelayStatus },
    Down { src: FeedSource, state: u8, backoff_ms: u64, detail: String },
}

async fn run_dual(
    tx: Sender<Cmd>,
    stop: std::sync::Arc<AtomicBool>,
    log: Recorder,
    direct_url: String,
    relay_url: String,
    order: std::sync::Arc<AtomicU8>,
    timing: Timing,
) {
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<SourceEv>();

    let direct_handle = tokio::spawn(run_source_task(
        FeedSource::Direct,
        direct_url,
        tx.clone(),
        ev_tx.clone(),
        stop.clone(),
        log.clone(),
        timing,
    ));
    let relay_handle = tokio::spawn(run_source_task(
        FeedSource::Relay,
        relay_url,
        tx.clone(),
        ev_tx,
        stop.clone(),
        log,
        timing,
    ));

    let mut selector = SourceSelector::new(FeedSourceOrder::from_u8(order.load(Ordering::Relaxed)));
    let mut last_pub: Option<(u8, u64, String, Option<FeedSource>, bool)> = None;
    let tick_ms = (timing.dead_after.as_millis() as u64 / 4).clamp(25, 250);
    let mut tick = tokio::time::interval(Duration::from_millis(tick_ms));

    while !stop.load(Ordering::Relaxed) {
        tokio::select! {
            ev = ev_rx.recv() => {
                match ev {
                    Some(SourceEv::SocketOpen { src, now, unix_ms }) => {
                        selector.on_socket_open(src, now, unix_ms);
                    }
                    Some(SourceEv::Heard { src, now, unix_ms }) => {
                        selector.on_heard(src, now, unix_ms);
                    }
                    Some(SourceEv::RelayStatus { now, unix_ms, status }) => {
                        selector.on_relay_status(now, unix_ms, status);
                    }
                    Some(SourceEv::Down { src, state, backoff_ms, detail }) => {
                        selector.on_down(src, state, backoff_ms, detail);
                    }
                    None => break,
                }
            }
            _ = tick.tick() => {}
        }
        selector.set_order(FeedSourceOrder::from_u8(order.load(Ordering::Relaxed)));
        let snap = selector.evaluate(Instant::now(), timing);
        store_active_source(snap.source);
        if snap.last_heard_unix_ms > 0 {
            LAST_HEARD_MS.store(snap.last_heard_unix_ms, Ordering::Relaxed);
        }
        let key = (
            snap.state,
            snap.backoff_ms,
            snap.detail.clone(),
            snap.source,
            snap.relay_source_down,
        );
        if last_pub.as_ref() != Some(&key) {
            last_pub = Some(key);
            let _ = tx.send(Cmd::Conn {
                state: snap.state,
                backoff_ms: snap.backoff_ms,
                detail: snap.detail,
                source: snap.source,
                relay_source_down: snap.relay_source_down,
            });
        }
    }

    let _ = direct_handle.await;
    let _ = relay_handle.await;
}

async fn run_source_task(
    src: FeedSource,
    url: String,
    tx: Sender<Cmd>,
    ev_tx: tokio::sync::mpsc::UnboundedSender<SourceEv>,
    stop: std::sync::Arc<AtomicBool>,
    log: Recorder,
    timing: Timing,
) {
    let tag = match src {
        FeedSource::Direct => "direct",
        FeedSource::Relay => "relay",
    };
    let mut reconnect = Reconnect::default();
    let mut tries: u32 = 0;
    while !stop.load(Ordering::Relaxed) {
        tries += 1;
        log.record(Ev::Connecting { attempt: tries });
        let _ = ev_tx.send(SourceEv::Down {
            src,
            state: if reconnect.attempt() == 0 { 1 } else { 2 },
            backoff_ms: 0,
            detail: String::new(),
        });
        let mut opened: Option<Instant> = None;
        let res = connect_source_once(src, &tx, &ev_tx, &stop, &log, &url, &mut opened, timing).await;
        if earned_reset(opened.map(|t| t.elapsed()), timing.stable_after) {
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
                log.record(Ev::Reconnect {
                    attempt: reconnect.attempt(),
                    delay_ms: delay,
                });
                let _ = ev_tx.send(SourceEv::Down {
                    src,
                    state: 2,
                    backoff_ms: delay,
                    detail: format!("{tag}: {err}"),
                });
                let _ = tx.send(Cmd::Reconnected);
                sleep_interruptible(delay, &stop).await;
            }
        }
    }
}

async fn connect_source_once(
    src: FeedSource,
    tx: &Sender<Cmd>,
    ev_tx: &tokio::sync::mpsc::UnboundedSender<SourceEv>,
    stop: &AtomicBool,
    log: &Recorder,
    url: &str,
    opened: &mut Option<Instant>,
    timing: Timing,
) -> Result<(), String> {
    let fail = |e: String| {
        log.record(Ev::Error { msg: e.clone() });
        e
    };
    let mut request = url.into_client_request().map_err(|e| fail(e.to_string()))?;
    let headers = request.headers_mut();
    headers.insert("Origin", TZOFAR_ORIGIN.parse().map_err(|e| format!("{e}"))?);
    headers.insert(
        "User-Agent",
        TZOFAR_USER_AGENT.parse().map_err(|e| format!("{e}"))?,
    );
    let (mut socket, _) = tokio::time::timeout(
        Duration::from_secs(12),
        tokio_tungstenite::connect_async(request),
    )
    .await
    .map_err(|_| fail("connect timeout".to_string()))?
    .map_err(|e| fail(e.to_string()))?;
    log.record(Ev::Open);
    let now = Instant::now();
    *opened = Some(now);
    let _ = ev_tx.send(SourceEv::SocketOpen {
        src,
        now,
        unix_ms: unix_ms_now(),
    });
    // Probe immediately on connect so a silently-hung socket never falsely reports "Connected".
    if socket.send(Message::Ping(b"wr".to_vec().into())).await.is_err() {
        return Err(fail("initial ping failed".into()));
    }
    let mut heard = now;
    loop {
        if stop.load(Ordering::Relaxed) {
            log.record(Ev::Close {
                code: Some(1000),
                reason: "closed by the app".into(),
            });
            let _ = socket.close(None).await;
            return Ok(());
        }
        tokio::select! {
            msg = socket.next() => {
                let mut handled_relay_status = false;
                if let Some(Ok(Message::Text(text))) = &msg {
                    if src == FeedSource::Relay {
                        if let Some(status) = parse_relay_status(text) {
                            heard = Instant::now();
                            let _ = ev_tx.send(SourceEv::RelayStatus {
                                now: heard,
                                unix_ms: unix_ms_now(),
                                status,
                            });
                            handled_relay_status = true;
                        }
                    }
                    if !handled_relay_status {
                        // Alert fast path: send text frames straight to the alert thread without waiting on health logic.
                        let _ = tx.send(Cmd::LiveFrame(text.to_string()));
                    }
                }
                if !handled_relay_status && matches!(msg, Some(Ok(_))) {
                    heard = Instant::now();
                    let _ = ev_tx.send(SourceEv::Heard {
                        src,
                        now: heard,
                        unix_ms: unix_ms_now(),
                    });
                }
                if !handled_relay_status {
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
                }
                match msg {
                    Some(Ok(Message::Text(_))) => {}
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

#[cfg(test)]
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
        source: Some(FeedSource::Direct),
        relay_source_down: false,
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
            let timing = Timing { stable_after: Duration::from_millis(50), ping_every: Duration::from_millis(100), dead_after: Duration::from_millis(350), ..Timing::default() };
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

    fn fresh_relay_status(server_time: i64) -> RelayStatus {
        RelayStatus {
            v: 1,
            upstream_connected: true,
            last_upstream_frame_at: Some(server_time - 1_000),
            last_upstream_pong_at: Some(server_time - 500),
            server_time,
        }
    }

    fn relay_status_json(upstream_connected: bool, age_ms: Option<i64>, server_time: i64) -> String {
        let ts = age_ms.map(|a| (server_time - a).to_string()).unwrap_or_else(|| "null".to_string());
        format!(
            r#"{{"type":"WARROOM_RELAY_STATUS","v":1,"upstream_connected":{upstream_connected},"last_upstream_frame_at":{ts},"last_upstream_pong_at":{ts},"server_time":{server_time}}}"#
        )
    }

    #[test]
    fn parse_relay_status_parses_valid_and_ignores_alerts() {
        let raw = relay_status_json(true, Some(1500), 1_700_000_000_000);
        let parsed = parse_relay_status(&raw).expect("valid status");
        assert!(parsed.upstream_connected);
        assert!(parsed.is_upstream_fresh(45_000));
        assert!(!parsed.is_upstream_fresh(1_000));

        let alert = r#"{"type":"ALERT","data":{"notificationId":"a1","time":1700000100,"threat":0,"isDrill":false,"cities":["תל אביב"]}}"#;
        assert!(parse_relay_status(alert).is_none());
    }

    #[test]
    fn selector_failover_on_drop_and_switch_back_for_both_orders() {
        let timing = Timing::default();
        let t0 = Instant::now();

        for order in [FeedSourceOrder::DirectPrimary, FeedSourceOrder::RelayPrimary] {
            let primary = order.primary();
            let backup = order.backup();
            let mut sel = SourceSelector::new(order);

            sel.on_socket_open(FeedSource::Direct, t0, 1000);
            sel.on_heard(FeedSource::Direct, t0, 1000);
            sel.on_socket_open(FeedSource::Relay, t0, 1000);
            sel.on_relay_status(t0, 1000, fresh_relay_status(1000));

            let snap = sel.evaluate(t0, timing);
            assert_eq!(snap.state, 3);
            assert_eq!(snap.source, Some(primary));

            // Primary drops -> instant failover to hot-standby backup.
            sel.on_down(primary, 2, 2000, "dropped".into());
            let snap = sel.evaluate(t0 + Duration::from_secs(1), timing);
            assert_eq!(snap.state, 3);
            assert_eq!(snap.source, Some(backup));

            // Primary recovers -> switches back to primary.
            match primary {
                FeedSource::Direct => {
                    sel.on_socket_open(FeedSource::Direct, t0 + Duration::from_secs(5), 6000);
                    sel.on_heard(FeedSource::Direct, t0 + Duration::from_secs(5), 6000);
                }
                FeedSource::Relay => {
                    sel.on_socket_open(FeedSource::Relay, t0 + Duration::from_secs(5), 6000);
                    sel.on_relay_status(t0 + Duration::from_secs(5), 6000, fresh_relay_status(6000));
                }
            }
            let snap = sel.evaluate(t0 + Duration::from_secs(5), timing);
            assert_eq!(snap.state, 3);
            assert_eq!(snap.source, Some(primary));
        }
    }

    #[test]
    fn selector_direct_open_but_silent_never_reports_connected_and_fails_over() {
        let timing = Timing::default();
        let t0 = Instant::now();
        let mut sel = SourceSelector::new(FeedSourceOrder::DirectPrimary);

        // Direct socket opened, but no pong/frame yet: MUST NOT claim connected.
        sel.on_socket_open(FeedSource::Direct, t0, 1000);
        let snap = sel.evaluate(t0, timing);
        assert_ne!(snap.state, 3);
        assert_eq!(snap.source, None);

        // Relay comes up healthy -> fails over to Relay while Direct is unverified.
        sel.on_socket_open(FeedSource::Relay, t0, 1000);
        sel.on_relay_status(t0, 1000, fresh_relay_status(1000));
        let snap = sel.evaluate(t0, timing);
        assert_eq!(snap.state, 3);
        assert_eq!(snap.source, Some(FeedSource::Relay));

        // Direct gets verified via pong -> switches back to Direct.
        sel.on_heard(FeedSource::Direct, t0 + Duration::from_secs(1), 2000);
        assert_eq!(sel.evaluate(t0 + Duration::from_secs(1), timing).source, Some(FeedSource::Direct));

        // Direct goes silent for >= dead_after while Relay keeps getting status -> fails over to Relay.
        sel.on_relay_status(t0 + Duration::from_secs(35), 36_000, fresh_relay_status(36_000));
        let snap = sel.evaluate(t0 + Duration::from_secs(42), timing);
        assert_eq!(snap.state, 3);
        assert_eq!(snap.source, Some(FeedSource::Relay));

        // Direct hears again -> switches back to Direct.
        sel.on_heard(FeedSource::Direct, t0 + Duration::from_secs(43), 44_000);
        assert_eq!(sel.evaluate(t0 + Duration::from_secs(43), timing).source, Some(FeedSource::Direct));
    }

    #[test]
    fn selector_relay_source_down_stale_missing_or_stopped_heartbeat_never_false_confidence() {
        let timing = Timing::default();
        let t0 = Instant::now();
        let mut sel = SourceSelector::new(FeedSourceOrder::RelayPrimary);
        sel.on_down(FeedSource::Direct, 2, 2000, "direct down".into());

        // 1. Relay socket open, status never arrived -> NOT connected, NOT source_down.
        sel.on_socket_open(FeedSource::Relay, t0, 1000);
        let snap = sel.evaluate(t0, timing);
        assert_ne!(snap.state, 3, "relay without status must never claim connected");
        assert_eq!(snap.source, None);
        assert!(!snap.relay_source_down);

        // 2. Relay sends status with upstream_connected = false -> NOT connected, shows relay_source_down.
        sel.on_relay_status(
            t0 + Duration::from_secs(1),
            2000,
            RelayStatus {
                v: 1,
                upstream_connected: false,
                last_upstream_frame_at: None,
                last_upstream_pong_at: None,
                server_time: 2000,
            },
        );
        let snap = sel.evaluate(t0 + Duration::from_secs(1), timing);
        assert_ne!(snap.state, 3);
        assert_eq!(snap.source, None);
        assert!(snap.relay_source_down, "must report Relay reachable, source down");

        // If Direct is healthy while relay's upstream is down -> fails over to Direct!
        sel.on_heard(FeedSource::Direct, t0 + Duration::from_secs(1), 2000);
        let snap = sel.evaluate(t0 + Duration::from_secs(1), timing);
        assert_eq!(snap.state, 3);
        assert_eq!(snap.source, Some(FeedSource::Direct));
        assert!(!snap.relay_source_down);

        // 3. Relay sends status with upstream_connected = true but STALE upstream timestamps -> still down!
        sel.on_down(FeedSource::Direct, 2, 2000, "direct down".into());
        sel.on_relay_status(
            t0 + Duration::from_secs(2),
            100_000,
            RelayStatus {
                v: 1,
                upstream_connected: true,
                last_upstream_frame_at: Some(10_000),
                last_upstream_pong_at: Some(20_000),
                server_time: 100_000, // 80 s stale > 45 s threshold
            },
        );
        let snap = sel.evaluate(t0 + Duration::from_secs(2), timing);
        assert_ne!(snap.state, 3, "stale relay upstream must never claim connected");
        assert!(snap.relay_source_down);

        // 4. Relay recovers with fresh upstream -> switches back to Relay!
        sel.on_relay_status(t0 + Duration::from_secs(3), 101_000, fresh_relay_status(101_000));
        let snap = sel.evaluate(t0 + Duration::from_secs(3), timing);
        assert_eq!(snap.state, 3);
        assert_eq!(snap.source, Some(FeedSource::Relay));
        assert!(!snap.relay_source_down);

        // 5. Heartbeat stops arriving even though socket stays open -> treated as down after relay_status_timeout!
        sel.on_heard(FeedSource::Relay, t0 + Duration::from_secs(20), 118_000); // pongs still arrive
        let snap = sel.evaluate(t0 + Duration::from_secs(40), timing); // 37 s since last status > 35 s
        assert_ne!(snap.state, 3, "stopped relay heartbeat must be treated as down");
        assert_eq!(snap.source, None);
    }

    #[test]
    fn selector_respects_runtime_source_order_change() {
        let timing = Timing::default();
        let t0 = Instant::now();
        let mut sel = SourceSelector::new(FeedSourceOrder::DirectPrimary);
        sel.on_heard(FeedSource::Direct, t0, 1000);
        sel.on_relay_status(t0, 1000, fresh_relay_status(1000));
        assert_eq!(sel.evaluate(t0, timing).source, Some(FeedSource::Direct));

        sel.set_order(FeedSourceOrder::RelayPrimary);
        assert_eq!(sel.evaluate(t0, timing).source, Some(FeedSource::Relay));

        sel.set_order(FeedSourceOrder::DirectPrimary);
        assert_eq!(sel.evaluate(t0, timing).source, Some(FeedSource::Direct));
    }

    /// End-to-end loopback test covering:
    /// - Both direct & relay connect hot; relay emits WARROOM_RELAY_STATUS (never forwarded as alert).
    /// - Same alert from both sources is deduped to 1.
    /// - Primary goes silent (stops answering pings) -> automatic failover to relay.
    /// - Replay across switch is deduped; new alert arrives immediately.
    /// - Relay's upstream goes down -> fails over / reports relay_source_down when direct is also silent.
    /// - Primary recovers -> switches back to primary.
    #[test]
    fn dual_ws_failover_on_silence_relay_status_recovery_and_dedupe_across_switch() {
        use std::sync::Arc;
        use tokio::sync::broadcast;
        use warroom_core::{parse_frame, CityIndex, EngineSettings, FrameOutcome, Pipeline};

        fn spawn_mock_ws(
            answer_pings: Arc<AtomicBool>,
            is_relay: bool,
            relay_upstream_ok: Arc<AtomicBool>,
            send_status: Arc<AtomicBool>,
            bcast: broadcast::Sender<String>,
        ) -> u16 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(async move {
                    listener.set_nonblocking(true).unwrap();
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    loop {
                        let Ok((sock, _)) = listener.accept().await else { break };
                        let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else { continue };
                        let answer = answer_pings.clone();
                        let up_ok = relay_upstream_ok.clone();
                        let emit_status = send_status.clone();
                        let mut rx = bcast.subscribe();
                        tokio::spawn(async move {
                            let mut hb = tokio::time::interval(Duration::from_millis(80));
                            loop {
                                if !answer.load(Ordering::Relaxed) {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                    continue;
                                }
                                tokio::select! {
                                    msg = ws.next() => {
                                        match msg {
                                            Some(Ok(Message::Ping(p))) => {
                                                let sent = ws.send(Message::Pong(p)).await;
                                                if sent.is_err() { break; }
                                            }
                                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                                            _ => {}
                                        }
                                    }
                                    _ = hb.tick(), if is_relay && emit_status.load(Ordering::Relaxed) => {
                                        let now = unix_ms_now();
                                        let ok = up_ok.load(Ordering::Relaxed);
                                        let st = relay_status_json(ok, if ok { Some(100) } else { None }, now);
                                        if ws.send(Message::Text(st.into())).await.is_err() { break; }
                                    }
                                    Ok(text) = rx.recv() => {
                                        if ws.send(Message::Text(text.into())).await.is_err() { break; }
                                    }
                                }
                            }
                        });
                    }
                });
            });
            port
        }

        let direct_pings = Arc::new(AtomicBool::new(true));
        let relay_pings = Arc::new(AtomicBool::new(true));
        let relay_upstream_ok = Arc::new(AtomicBool::new(true));
        let relay_send_status = Arc::new(AtomicBool::new(true));
        let (direct_bcast, _) = broadcast::channel::<String>(16);
        let (relay_bcast, _) = broadcast::channel::<String>(16);

        let direct_port = spawn_mock_ws(
            direct_pings.clone(),
            false,
            relay_upstream_ok.clone(),
            relay_send_status.clone(),
            direct_bcast.clone(),
        );
        let relay_port = spawn_mock_ws(
            relay_pings.clone(),
            true,
            relay_upstream_ok.clone(),
            relay_send_status.clone(),
            relay_bcast.clone(),
        );

        let (tx, rx) = std::sync::mpsc::channel::<Cmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let order = Arc::new(AtomicU8::new(FeedSourceOrder::DirectPrimary.as_u8()));
        let (rec, _shared) = crate::wslog::start();
        let stop2 = stop.clone();
        let order2 = order.clone();
        let timing = Timing {
            stable_after: Duration::from_millis(100),
            ping_every: Duration::from_millis(120),
            dead_after: Duration::from_millis(320),
            relay_status_timeout: Duration::from_millis(260),
            relay_upstream_stale_ms: 45_000,
        };
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(run_dual(
                tx,
                stop2,
                rec,
                format!("ws://127.0.0.1:{direct_port}/"),
                format!("ws://127.0.0.1:{relay_port}/"),
                order2,
                timing,
            ));
        });

        let mut pipeline = Pipeline::new(CityIndex::default(), vec![], EngineSettings::default());
        let mut live_source: Option<FeedSource> = None;
        let mut live_state: u8 = 0;
        let mut relay_src_down = false;
        let mut saw_status_as_frame = false;

        let drain = |rx: &std::sync::mpsc::Receiver<Cmd>,
                     pipeline: &mut Pipeline,
                     live: &mut Option<FeedSource>,
                     state: &mut u8,
                     rsd: &mut bool,
                     saw_st: &mut bool,
                     now_ms: i64| {
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::Conn { state: s, source, relay_source_down, .. } => {
                        *live = source;
                        *state = s;
                        *rsd = relay_source_down;
                    }
                    Cmd::LiveFrame(raw) => {
                        if raw.contains("WARROOM_RELAY_STATUS") {
                            *saw_st = true;
                        }
                        if let FrameOutcome::Alert(draft) = parse_frame(&raw, now_ms) {
                            let _ = pipeline.ingest_draft(draft, now_ms);
                        }
                    }
                    _ => {}
                }
            }
        };

        // Wait until Direct is live.
        let t0 = Instant::now();
        while live_source != Some(FeedSource::Direct) && t0.elapsed() < Duration::from_secs(3) {
            drain(&rx, &mut pipeline, &mut live_source, &mut live_state, &mut relay_src_down, &mut saw_status_as_frame, 10_000);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live_source, Some(FeedSource::Direct));
        std::thread::sleep(Duration::from_millis(160));

        // 1. Both sources deliver the exact same alert -> ingested once, deduped once.
        let alert1 = r#"{"type":"ALERT","data":{"notificationId":"a1","time":1700000100,"threat":0,"isDrill":false,"cities":["תל אביב"]}}"#;
        let _ = direct_bcast.send(alert1.to_string());
        let _ = relay_bcast.send(alert1.to_string());
        let t1 = Instant::now();
        while (pipeline.diag.acted < 1 || pipeline.diag.duplicates < 1) && t1.elapsed() < Duration::from_secs(2) {
            drain(&rx, &mut pipeline, &mut live_source, &mut live_state, &mut relay_src_down, &mut saw_status_as_frame, 10_100);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pipeline.diag.acted, 1);
        assert_eq!(pipeline.diag.duplicates, 1);
        assert!(!saw_status_as_frame, "WARROOM_RELAY_STATUS must never reach the alert path");

        // 2. Direct goes silent -> fails over automatically to Relay.
        direct_pings.store(false, Ordering::Relaxed);
        let t2 = Instant::now();
        while live_source != Some(FeedSource::Relay) && t2.elapsed() < Duration::from_secs(3) {
            drain(&rx, &mut pipeline, &mut live_source, &mut live_state, &mut relay_src_down, &mut saw_status_as_frame, 10_500);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live_source, Some(FeedSource::Relay));

        // 3. Across the switch: replay of alert1 on relay is still deduped; new alert2 fires!
        let alert2 = r#"{"type":"ALERT","data":{"notificationId":"a2","time":1700000105,"threat":0,"isDrill":false,"cities":["חיפה"]}}"#;
        let _ = relay_bcast.send(alert1.to_string());
        let _ = relay_bcast.send(alert2.to_string());
        let t3 = Instant::now();
        while pipeline.diag.acted < 2 && t3.elapsed() < Duration::from_secs(2) {
            drain(&rx, &mut pipeline, &mut live_source, &mut live_state, &mut relay_src_down, &mut saw_status_as_frame, 11_000);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pipeline.diag.acted, 2);
        assert_eq!(pipeline.diag.duplicates, 2);

        // 4. Relay's upstream goes down while Direct is still silent -> NOT connected, reports relay_source_down!
        relay_upstream_ok.store(false, Ordering::Relaxed);
        let t4 = Instant::now();
        while !relay_src_down && t4.elapsed() < Duration::from_secs(2) {
            drain(&rx, &mut pipeline, &mut live_source, &mut live_state, &mut relay_src_down, &mut saw_status_as_frame, 12_000);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(relay_src_down, "must report relay_source_down when relay upstream drops");
        assert_ne!(live_state, 3, "must never report connected when relay upstream is down");
        assert_eq!(live_source, None);

        // 5. Direct recovers -> switches back to Direct!
        direct_pings.store(true, Ordering::Relaxed);
        relay_upstream_ok.store(true, Ordering::Relaxed);
        let t5 = Instant::now();
        while live_source != Some(FeedSource::Direct) && t5.elapsed() < Duration::from_secs(5) {
            drain(&rx, &mut pipeline, &mut live_source, &mut live_state, &mut relay_src_down, &mut saw_status_as_frame, 13_000);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live_source, Some(FeedSource::Direct));
        assert!(!saw_status_as_frame);

        stop.store(true, Ordering::Relaxed);
    }
}
