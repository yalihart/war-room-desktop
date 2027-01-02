//! The updater's state machine. One low-priority worker thread owns all the network and disk work; the rest of the app only
//! reads a `Snapshot` and sends small commands. Nothing here is on the alert path: the worker asks `Env::alert_active` and
//! never holds a lock the alert path needs.

use crate::config;
use crate::download::{self, DownloadError, Policy};
use crate::github::{self, Checked, NetError};
use crate::install::{self, Layout};
use crate::manifest::{self, Manifest};
use crate::schedule;
use crate::state::{self, Saved};
use crate::version::Version;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fail {
    Offline,
    Disk,
    Corrupt,
    Install,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Up to date (or nothing known).
    Idle,
    Checking,
    Downloading,
    /// A newer version exists and automatic updates are off.
    Available,
    Ready,
    Failed(Fail),
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub phase: Phase,
    pub current: String,
    pub latest: Option<String>,
    pub percent: u8,
    pub last_checked: Option<i64>,
    /// "Restart now" was pressed during an alert: restart as soon as it has been quiet for a minute.
    pub deferred: bool,
    /// A manual check hit the rate limit; the epoch when we may ask again.
    pub limited_until: Option<i64>,
    pub configured: bool,
    /// Bumped on every change, so the UI only repaints when needed.
    pub rev: u64,
}

pub trait Env: Send + Sync + 'static {
    /// True for an active, pre-alert or in-window alert. When in doubt, say true.
    fn alert_active(&self) -> bool;
    fn now(&self) -> i64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
    }
    /// Quit and start the new version. Called on the worker thread, never during an alert.
    fn restart(&self);
    fn log(&self, msg: &str) {
        eprintln!("[update] {msg}");
    }
    /// The server's `Date` header from a successful reply (the trusted-time feed).
    fn server_date(&self, _http_date: &str) {}
}

/// How to ask for the free bytes on a volume (injectable for the disk-full test).
pub type FreeSpace = Arc<dyn Fn(&std::path::Path) -> Option<u64> + Send + Sync>;

pub struct Config {
    pub owner: String,
    pub repo: String,
    pub base: String,
    pub pubkey: [u8; 32],
    pub current: Version,
    pub os: String,
    pub arch: String,
    /// `<data>/updates`
    pub dir: PathBuf,
    pub exe: PathBuf,
    pub policy: Policy,
    pub auto: bool,
    /// Seconds to the first scheduled check after start; `None` turns scheduling off (tests drive `check_now`).
    pub first_check_in: Option<i64>,
    pub quiet_secs: i64,
    pub free_space: FreeSpace,
    pub api_timeout: Duration,
}

impl Config {
    pub fn production(current: Version, dir: PathBuf, exe: PathBuf, auto: bool) -> Config {
        #[allow(unused_mut)]
        let mut first = Some(schedule::FIRST_CHECK_MAX_S);
        // Test seam of an `update-mock` build only: a shorter first check for the end-to-end run.
        #[cfg(feature = "update-mock")]
        if let Some(s) = std::env::var("WARROOM_UPDATE_FIRST_CHECK_S").ok().and_then(|v| v.parse::<i64>().ok()) {
            first = Some(s);
        }
        Config {
            owner: config::UPDATE_OWNER.into(),
            repo: config::UPDATE_REPO.into(),
            base: config::api_base(),
            pubkey: config::pubkey(),
            current,
            os: config::os_name().into(),
            arch: config::arch_name().into(),
            dir,
            exe,
            policy: Policy::standard(),
            auto,
            first_check_in: first,
            quiet_secs: schedule::RESTART_QUIET_S,
            free_space: Arc::new(download::free_space),
            api_timeout: config::API_TIMEOUT,
        }
    }
}

enum Cmd {
    CheckNow,
    Install,
    Retry,
    RestartNow,
    CancelRestart,
    SetAuto(bool),
    FeedConnected,
}

pub struct Updater {
    tx: Sender<Cmd>,
    shared: Arc<Mutex<Snapshot>>,
    cancel: Arc<AtomicBool>,
}

impl Updater {
    pub fn start(cfg: Config, env: Arc<dyn Env>) -> Updater {
        let saved = state::load(&cfg.dir);
        let phase = if saved.failure.is_some() { Phase::Failed(Fail::Install) } else { Phase::Idle };
        let snap = Snapshot {
            phase,
            current: cfg.current.to_string(),
            latest: None,
            percent: 0,
            last_checked: saved.last_checked,
            deferred: false,
            limited_until: None,
            configured: config::key_configured(&cfg.pubkey),
            rev: 1,
        };
        let shared = Arc::new(Mutex::new(snap));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let mut w = Worker {
            shared: shared.clone(),
            cancel: cancel.clone(),
            env,
            saved,
            next_check_at: cfg.first_check_in.map(|s| s.min(schedule::FIRST_CHECK_MAX_S)),
            first_done: false,
            quiet_since: None,
            pending: None,
            install_requested: false,
            cfg,
        };
        let now = w.env.now();
        w.next_check_at = w.next_check_at.map(|s| now + s);
        if let Some(until) = w.saved.limited_until {
            if until > now {
                w.next_check_at = w.next_check_at.map(|t| t.max(until + (fastrand::f64() * schedule::JITTER_S as f64) as i64));
            }
        }
        std::thread::Builder::new()
            .name("warroom-update".into())
            .spawn(move || {
                crate::prio::lower_current_thread();
                w.run(rx);
            })
            .ok();
        Updater { tx, shared, cancel }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.lock().map(|s| s.clone()).unwrap_or_else(|p| p.into_inner().clone())
    }
    pub fn check_now(&self) {
        let _ = self.tx.send(Cmd::CheckNow);
    }
    /// "Download and install" while automatic updates are off.
    pub fn install(&self) {
        let _ = self.tx.send(Cmd::Install);
    }
    pub fn retry(&self) {
        let _ = self.tx.send(Cmd::Retry);
    }
    pub fn restart_now(&self) {
        let _ = self.tx.send(Cmd::RestartNow);
    }
    pub fn cancel_restart(&self) {
        let _ = self.tx.send(Cmd::CancelRestart);
    }
    pub fn set_auto(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetAuto(on));
    }
    /// The first feed connection of this run: brings the first check forward (still at most 2 minutes away).
    pub fn feed_connected(&self) {
        let _ = self.tx.send(Cmd::FeedConnected);
    }
    /// Stop a download in progress and let the worker end. Dropping the `Updater` does the same.
    pub fn shutdown(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

struct Worker {
    cfg: Config,
    shared: Arc<Mutex<Snapshot>>,
    cancel: Arc<AtomicBool>,
    env: Arc<dyn Env>,
    saved: Saved,
    next_check_at: Option<i64>,
    first_done: bool,
    quiet_since: Option<i64>,
    pending: Option<Manifest>,
    install_requested: bool,
}

impl Worker {
    fn edit(&self, f: impl FnOnce(&mut Snapshot)) {
        let mut g = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut g);
        g.rev += 1;
    }
    fn phase(&self) -> Phase {
        self.shared.lock().map(|s| s.phase).unwrap_or(Phase::Idle)
    }
    fn set_phase(&self, p: Phase) {
        self.edit(|s| {
            s.phase = p;
            if p != Phase::Downloading {
                s.percent = 0;
            }
        });
    }
    fn save(&self) {
        state::save(&self.cfg.dir, &self.saved);
    }

    fn run(&mut self, rx: mpsc::Receiver<Cmd>) {
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return;
            }
            let now = self.env.now();
            let deferred = self.shared.lock().map(|s| s.deferred).unwrap_or(false);
            let mut wait = match self.next_check_at {
                Some(t) => (t - now).clamp(0, 60) as u64,
                None => 60,
            };
            if deferred {
                wait = wait.min(1);
            }
            match rx.recv_timeout(Duration::from_millis(if wait == 0 { 1 } else { wait * 1000 }.min(1000))) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick_restart();
            if let Some(t) = self.next_check_at {
                if self.env.now() >= t && !matches!(self.phase(), Phase::Downloading | Phase::Checking) {
                    self.check(false);
                }
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::CheckNow => {
                let now = self.env.now();
                if let Some(until) = self.saved.limited_until.filter(|u| *u > now) {
                    self.edit(|s| s.limited_until = Some(until));
                    return;
                }
                if matches!(self.phase(), Phase::Ready | Phase::Downloading | Phase::Checking) {
                    return;
                }
                self.check(true);
            }
            Cmd::Install => {
                if self.phase() == Phase::Available {
                    if let Some(m) = self.pending.clone() {
                        self.get_and_stage(&m);
                    }
                }
            }
            Cmd::Retry => {
                if matches!(self.phase(), Phase::Failed(_)) {
                    self.install_requested = true;
                    self.saved.failure = None;
                    self.save();
                    self.check(true);
                }
            }
            Cmd::RestartNow => {
                if self.phase() != Phase::Ready {
                    return;
                }
                if self.env.alert_active() {
                    self.quiet_since = None;
                    self.edit(|s| s.deferred = true);
                    self.env.log("restart deferred: an alert is active");
                } else {
                    self.env.log("restarting now");
                    self.env.restart();
                }
            }
            Cmd::CancelRestart => {
                self.quiet_since = None;
                self.edit(|s| s.deferred = false);
            }
            Cmd::SetAuto(on) => {
                self.cfg.auto = on;
                if on && self.phase() == Phase::Available {
                    if let Some(m) = self.pending.clone() {
                        self.get_and_stage(&m);
                    }
                }
            }
            Cmd::FeedConnected => {
                if !self.first_done {
                    if let Some(t) = self.next_check_at {
                        let soon = self.env.now() + 3;
                        if t > soon {
                            self.next_check_at = Some(soon);
                        }
                    }
                }
            }
        }
    }

    /// A deferred restart waits for 60 s without an alert, then goes; any alert in between restarts the count.
    fn tick_restart(&mut self) {
        let deferred = self.shared.lock().map(|s| s.deferred).unwrap_or(false);
        if !deferred {
            self.quiet_since = None;
            return;
        }
        let now = self.env.now();
        if self.env.alert_active() {
            self.quiet_since = None;
            return;
        }
        let since = *self.quiet_since.get_or_insert(now);
        if now - since >= self.cfg.quiet_secs {
            self.edit(|s| s.deferred = false);
            self.env.log("restarting: no alert for the quiet period");
            self.env.restart();
        }
    }

    fn schedule_next(&mut self) {
        if self.cfg.first_check_in.is_some() {
            self.next_check_at = Some(self.env.now() + schedule::next_delay_s(fastrand::f64()));
        }
    }

    /// One scheduled (`manual == false`) or user-requested check. One GET, then, if there is something newer, the small
    /// manifest files and the package.
    fn check(&mut self, manual: bool) {
        self.first_done = true;
        if !config::key_configured(&self.cfg.pubkey) {
            self.env.log("no update key is embedded in this build: not checking");
            self.schedule_next();
            return;
        }
        let before = self.phase();
        let was_failed = matches!(before, Phase::Failed(_));
        self.set_phase(Phase::Checking);
        let restore = |w: &Worker| w.set_phase(if was_failed && !manual { before } else if matches!(before, Phase::Failed(_)) { Phase::Idle } else { before });
        let agent = github::agent(self.cfg.api_timeout);
        let etag = self.saved.etag.clone();
        let mut result = None;
        for attempt in 0..self.cfg.policy.tries.max(1) {
            if self.cancel.load(Ordering::SeqCst) {
                return;
            }
            match github::check_latest(&agent, &self.cfg.base, &self.cfg.owner, &self.cfg.repo, etag.as_deref()) {
                Ok(c) => {
                    result = Some(Ok(c));
                    break;
                }
                Err(NetError::Offline(why)) => {
                    self.env.log(&format!("check: offline ({why})"));
                    result = Some(Err(()));
                    if attempt + 1 < self.cfg.policy.tries {
                        std::thread::sleep(self.cfg.policy.delay(attempt));
                    }
                }
                Err(NetError::Bad(why)) => {
                    self.env.log(&format!("check: bad answer ({why})"));
                    result = Some(Err(()));
                    break;
                }
            }
        }
        let now = self.env.now();
        self.schedule_next();
        match result {
            Some(Ok(Checked::NoInfo { status })) => {
                // A private or missing repository: no update information. Quiet: no banner, no error.
                self.env.log(&format!("no update information (http {status}); staying quiet"));
                restore(self);
            }
            Some(Ok(Checked::RateLimited { reset_epoch, retry_after_s })) => {
                let wait = schedule::after_limit_s(now, reset_epoch, retry_after_s, fastrand::f64());
                self.next_check_at = Some(now + wait);
                self.saved.limited_until = Some(now + wait);
                self.save();
                self.env.log(&format!("rate limited: next check in {wait} s"));
                restore(self);
                if manual {
                    self.edit(|s| s.limited_until = Some(now + wait));
                }
            }
            Some(Ok(Checked::NotModified { date })) => {
                if let Some(d) = date {
                    self.env.server_date(&d);
                }
                self.checked_ok(now);
                // Same release as last time: whatever we knew stays true (a pending download resumes below).
                restore(self);
                if matches!(self.phase(), Phase::Idle) {
                    if let Some(m) = self.pending.clone() {
                        self.after_manifest(m);
                    }
                }
            }
            Some(Ok(Checked::Found { release, etag, date })) => {
                if let Some(d) = date {
                    self.env.server_date(&d);
                }
                self.checked_ok(now);
                self.handle_release(release, etag, manual, before);
            }
            _ => {
                if manual {
                    self.set_phase(Phase::Failed(Fail::Offline));
                } else {
                    restore(self);
                }
            }
        }
    }

    fn checked_ok(&mut self, now: i64) {
        self.saved.last_checked = Some(now);
        self.saved.limited_until = None;
        self.saved.failure = None;
        self.save();
        self.edit(|s| {
            s.last_checked = Some(now);
            s.limited_until = None;
        });
    }

    fn handle_release(&mut self, release: github::Release, etag: Option<String>, manual: bool, before: Phase) {
        let calm = |w: &Worker, fail: bool| {
            if fail && manual {
                w.set_phase(Phase::Failed(Fail::Corrupt));
            } else if before == Phase::Failed(Fail::Install) && !manual {
                // A failed install (or a rollback) stays on the row until the user presses "Try again".
                w.set_phase(before);
            } else {
                w.set_phase(if matches!(before, Phase::Failed(_) | Phase::Checking) { Phase::Idle } else { before });
            }
        };
        // The merged manifest.json when the release has one; otherwise the legacy per-platform manifest that v0.1.0
        // releases carry. A merged manifest without its signature is refused, never skipped in favour of the legacy one.
        let merged = release.asset(config::MERGED_MANIFEST);
        let legacy_name = config::manifest_asset(&self.cfg.os, &self.cfg.arch);
        let (m_asset, s_asset, is_merged) = match (merged, release.asset(&format!("{}.sig", config::MERGED_MANIFEST))) {
            (Some(m), Some(sig)) => (m, sig, true),
            (Some(_), None) => {
                self.env.log(&format!("update refused: release {} has {} without its signature", release.tag, config::MERGED_MANIFEST));
                calm(self, true);
                return;
            }
            (None, _) => {
                let (Some(m), Some(sig)) = (release.asset(&legacy_name), release.asset(&format!("{legacy_name}.sig"))) else {
                    self.env.log(&format!("release {} has no {} or {legacy_name}: nothing for this platform", release.tag, config::MERGED_MANIFEST));
                    self.saved.etag = etag;
                    self.save();
                    calm(self, false);
                    return;
                };
                (m, sig, false)
            }
        };
        let agent = github::agent(self.cfg.api_timeout);
        let mut fetched = Vec::new();
        for a in [m_asset, s_asset] {
            let mut got = None;
            for attempt in 0..self.cfg.policy.tries.max(1) {
                match github::fetch_small(&agent, &a.url) {
                    Ok(b) => {
                        got = Some(b);
                        break;
                    }
                    Err(e) => {
                        self.env.log(&format!("manifest: {e}"));
                        if matches!(e, NetError::Bad(_)) {
                            break;
                        }
                        if attempt + 1 < self.cfg.policy.tries {
                            std::thread::sleep(self.cfg.policy.delay(attempt));
                        }
                    }
                }
            }
            match got {
                Some(b) => fetched.push(b),
                None => {
                    if manual {
                        self.set_phase(Phase::Failed(Fail::Offline));
                    } else {
                        calm(self, false);
                    }
                    return;
                }
            }
        }
        // The signature is checked over the exact manifest bytes before anything in the manifest is read.
        let verified = if is_merged {
            manifest::verify_merged(&fetched[0], &fetched[1], &self.cfg.pubkey, &self.cfg.os, &self.cfg.arch)
        } else {
            manifest::verify(&fetched[0], &fetched[1], &self.cfg.pubkey)
        };
        let m = match verified {
            Ok(m) => m,
            Err(e) => {
                // An unsigned or invalid update is refused. It never reaches the download.
                self.env.log(&format!("update refused: {e}"));
                calm(self, true);
                return;
            }
        };
        let tag_ok = Version::parse(&release.tag).is_some_and(|t| t == m.version);
        if !tag_ok || !manifest::fits(&m, &self.cfg.os, &self.cfg.arch) {
            self.env.log("update refused: the signed manifest does not match its release or platform");
            calm(self, true);
            return;
        }
        let rejected = self.saved.rejected.as_deref().and_then(Version::parse).is_some_and(|r| r == m.version);
        if rejected {
            self.env.log("that version failed to start here and was rolled back: not offering it again");
        }
        if rejected || !m.version.is_newer_than(&self.cfg.current) {
            self.saved.etag = etag;
            self.save();
            self.pending = None;
            self.edit(|s| s.latest = None);
            calm(self, false);
            return;
        }
        // Newer. Do not store the ETag until it is installed or declined, so a 304 never hides a pending update from a restart.
        self.saved.etag = None;
        self.save();
        self.after_manifest(m);
    }

    fn after_manifest(&mut self, m: Manifest) {
        let v = m.version.to_string();
        self.pending = Some(m.clone());
        self.edit(|s| s.latest = Some(v.clone()));
        let layout = Layout::new(self.cfg.dir.clone());
        if install::read_staged(&layout).is_some_and(|s| s.version == v) {
            self.set_phase(Phase::Ready);
            return;
        }
        if self.cfg.auto || self.install_requested {
            self.install_requested = false;
            self.get_and_stage(&m);
        } else {
            self.set_phase(Phase::Available);
        }
    }

    fn get_and_stage(&mut self, m: &Manifest) {
        self.set_phase(Phase::Downloading);
        let pkg_dir = self.cfg.dir.join("download");
        let name = m.url.rsplit('/').next().unwrap_or("package").split('?').next().unwrap_or("package").to_string();
        let agent = github::agent(config::CHUNK_TIMEOUT);
        let mut last_pct = 255u8;
        let shared = self.shared.clone();
        let mut progress = |done: u64, total: u64| {
            let pct = (done.min(total) * 100).checked_div(total).unwrap_or(0) as u8;
            if pct != last_pct {
                last_pct = pct;
                let mut g = shared.lock().unwrap_or_else(|p| p.into_inner());
                g.percent = pct;
                g.rev += 1;
            }
        };
        let req = download::Request { url: &m.url, size: m.size, sha256: &m.sha256, dir: &pkg_dir, name: &name };
        let free = self.cfg.free_space.clone();
        let res = download::download(&agent, &req, &*free, &self.cfg.policy, &self.cancel, &|d| std::thread::sleep(d), &mut progress);
        match res {
            Ok(pkg) => {
                self.edit(|s| s.percent = 100);
                match install::stage(&pkg, &m.version, &Layout::new(self.cfg.dir.clone())) {
                    Ok(_) => {
                        let _ = std::fs::remove_dir_all(&pkg_dir);
                        self.env.log(&format!("update {} is ready", m.version));
                        self.set_phase(Phase::Ready);
                    }
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&pkg_dir);
                        self.env.log(&format!("install failed: {e}"));
                        self.set_phase(Phase::Failed(Fail::Install));
                    }
                }
            }
            Err(DownloadError::Cancelled) => self.set_phase(Phase::Available),
            Err(DownloadError::Disk) => {
                self.env.log("not enough free disk space");
                self.set_phase(Phase::Failed(Fail::Disk));
            }
            Err(DownloadError::Corrupt) => {
                self.env.log("the downloaded file does not match the signed manifest");
                self.set_phase(Phase::Failed(Fail::Corrupt));
            }
            Err(DownloadError::Offline(w)) | Err(DownloadError::Bad(w)) => {
                self.env.log(&format!("download failed: {w}"));
                self.set_phase(Phase::Failed(Fail::Offline));
            }
            Err(DownloadError::Io(w)) => {
                self.env.log(&format!("download io: {w}"));
                self.set_phase(Phase::Failed(Fail::Install));
            }
        }
    }
}
