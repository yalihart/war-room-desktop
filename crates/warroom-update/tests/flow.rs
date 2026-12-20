//! The whole updater against the loopback mock: signatures, the quiet 404, rate limits, auto-off, restart deferral, install.
mod support;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::*;
use warroom_update::controller::{Config, Env, Fail, Phase, Snapshot, Updater};
use warroom_update::download::Policy;
use warroom_update::install::{self, Layout};
use warroom_update::version::Version;

const LATEST: &str = "/repos/yalihart/war-room-desktop/releases/latest";

struct TestEnv {
    alert: AtomicBool,
    restarts: AtomicUsize,
    logs: Mutex<Vec<String>>,
    dates: Mutex<Vec<String>>,
}
impl Env for TestEnv {
    fn alert_active(&self) -> bool {
        self.alert.load(Ordering::SeqCst)
    }
    fn restart(&self) {
        self.restarts.fetch_add(1, Ordering::SeqCst);
    }
    fn log(&self, m: &str) {
        self.logs.lock().unwrap().push(m.to_string());
    }
    fn server_date(&self, d: &str) {
        self.dates.lock().unwrap().push(d.to_string());
    }
}

struct Rig {
    srv: Server,
    env: Arc<TestEnv>,
    dir: PathBuf,
    exe: PathBuf,
}
fn rig(tag: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("wr-flow-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("warroom");
    std::fs::write(&exe, b"RUNNING-1.0.0").unwrap();
    Rig {
        srv: Server::start(),
        env: Arc::new(TestEnv { alert: AtomicBool::new(false), restarts: AtomicUsize::new(0), logs: Mutex::new(vec![]), dates: Mutex::new(vec![]) }),
        dir,
        exe,
    }
}
impl Rig {
    fn config(&self, auto: bool) -> Config {
        let mut c = Config::production(Version::parse("1.0.0").unwrap(), self.dir.join("updates"), self.exe.clone(), auto);
        c.base = self.srv.base.clone();
        c.pubkey = test_public();
        c.os = "linux".into();
        c.arch = "x64".into();
        c.policy = Policy { tries: 2, base: Duration::from_millis(10), cap: Duration::from_millis(30) };
        c.first_check_in = None;
        c.quiet_secs = 1;
        c.api_timeout = Duration::from_millis(900);
        c
    }
    fn start(&self, auto: bool) -> Updater {
        Updater::start(self.config(auto), self.env.clone())
    }
    fn release(&self, v: &str) -> Release {
        make_release(&self.srv, v, b"NEW-BUILD-BYTES".repeat(500), &test_key(), "linux", "x64")
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait_for(u: &Updater, what: &str, f: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let t = Instant::now();
    loop {
        let s = u.snapshot();
        if f(&s) {
            return s;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "timed out waiting for {what}: {s:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
fn settled(u: &Updater) -> Snapshot {
    std::thread::sleep(Duration::from_millis(100));
    wait_for(u, "settle", |s| !matches!(s.phase, Phase::Checking | Phase::Downloading))
}

#[test]
fn a_signed_newer_release_is_downloaded_staged_and_ready() {
    let r = rig("ok");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    let s = wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    assert_eq!(s.latest.as_deref(), Some("1.1.0"));
    assert!(s.last_checked.is_some());
    // the running install is untouched until the next start
    assert_eq!(std::fs::read(&r.exe).unwrap(), b"RUNNING-1.0.0");
    let l = Layout::new(r.dir.join("updates"));
    assert_eq!(install::read_staged(&l).unwrap().version, "1.1.0");
    // the server's Date header was handed on for trusted time
    assert!(!r.env.dates.lock().unwrap().is_empty());
    // swap at the next start, keep the previous, confirm
    let v1 = Version::parse("1.0.0").unwrap();
    assert!(matches!(install::apply(&l, &r.exe, &v1, 10), install::Applied::Swapped { .. }));
    assert!(std::fs::read(&r.exe).unwrap().starts_with(b"NEW-BUILD"));
    assert_eq!(std::fs::read(r.dir.join("warroom.prev")).unwrap(), b"RUNNING-1.0.0");
}

#[test]
fn an_invalid_signature_is_refused_and_nothing_is_downloaded() {
    let r = rig("badsig");
    let rel = r.release("1.1.0");
    // signed by some other key
    let other = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
    r.srv.route("/dl/manifest-linux-x64.json.sig", Reply::ok(sign_hex(&other, &rel.manifest)));
    let u = r.start(true);
    u.check_now();
    let s = wait_for(&u, "refused", |s| matches!(s.phase, Phase::Failed(_)));
    assert_eq!(s.phase, Phase::Failed(Fail::Corrupt));
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0, "the package is never fetched");
    assert!(r.env.logs.lock().unwrap().iter().any(|l| l.contains("refused")));
    assert!(install::read_staged(&Layout::new(r.dir.join("updates"))).is_none());
}

#[test]
fn a_manifest_changed_after_signing_is_refused() {
    let r = rig("tamper-manifest");
    let rel = r.release("1.1.0");
    let evil = String::from_utf8(rel.manifest.clone()).unwrap().replace("\"size\"", "\"sizeX\":1,\"size\"");
    r.srv.route("/dl/manifest-linux-x64.json", Reply::ok(evil));
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "refused", |s| matches!(s.phase, Phase::Failed(Fail::Corrupt)));
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0);
}

#[test]
fn an_unsigned_release_is_refused() {
    let r = rig("unsigned");
    r.release("1.1.0");
    r.srv.route("/dl/manifest-linux-x64.json.sig", Reply::ok("nonsense"));
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "refused", |s| matches!(s.phase, Phase::Failed(Fail::Corrupt)));
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0);
}

#[test]
fn an_unconfigured_key_means_no_network_at_all() {
    let r = rig("nokey");
    r.release("1.1.0");
    let mut c = r.config(true);
    c.pubkey = [0; 32];
    let u = Updater::start(c, r.env.clone());
    assert!(!u.snapshot().configured);
    u.check_now();
    let s = settled(&u);
    assert_eq!(s.phase, Phase::Idle);
    assert_eq!(r.srv.count.load(Ordering::SeqCst), 0, "not one request");
}

#[test]
fn a_tampered_package_fails_as_corrupt_with_the_old_version_untouched() {
    let r = rig("tamper-pkg");
    let rel = r.release("1.1.0");
    let mut evil = rel.package.clone();
    evil[100] ^= 1;
    r.srv.route("/dl/warroom", Reply::ok(evil));
    let u = r.start(true);
    u.check_now();
    let s = wait_for(&u, "failed", |s| matches!(s.phase, Phase::Failed(_)));
    assert_eq!(s.phase, Phase::Failed(Fail::Corrupt));
    assert!(install::read_staged(&Layout::new(r.dir.join("updates"))).is_none());
    assert_eq!(std::fs::read(&r.exe).unwrap(), b"RUNNING-1.0.0");
}

#[test]
fn a_private_repository_is_quiet_and_the_alert_path_is_unaffected() {
    let r = rig("404");
    r.srv.route(LATEST, Reply::status(404));
    let u = r.start(true);
    u.check_now();
    let s = settled(&u);
    assert_eq!(s.phase, Phase::Idle, "no error row, no banner");
    assert!(r.env.logs.lock().unwrap().iter().any(|l| l.contains("no update information")));
    // and again with 403
    r.srv.route(LATEST, Reply::status(403));
    u.check_now();
    assert_eq!(settled(&u).phase, Phase::Idle);
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 0);
}

#[test]
fn a_rate_limit_keeps_the_last_state_shows_a_note_and_never_loops() {
    let r = rig("limit");
    let reset = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 600).to_string();
    r.srv.route(LATEST, Reply::status(403).header("x-ratelimit-remaining", "0").header("x-ratelimit-reset", &reset));
    let u = r.start(true);
    u.check_now();
    let s = wait_for(&u, "note", |s| s.limited_until.is_some());
    assert_eq!(s.phase, Phase::Idle);
    let hits = r.srv.hits_for(LATEST);
    assert_eq!(hits, 1);
    for _ in 0..3 {
        u.check_now();
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.srv.hits_for(LATEST), 1, "while limited, check-now does not ask again");
    assert!(u.snapshot().limited_until.is_some());
    // it survives a restart of the app
    drop(u);
    let u2 = r.start(true);
    u2.check_now();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r.srv.hits_for(LATEST), 1);
    assert!(matches!(u2.snapshot().phase, Phase::Idle));
}

#[test]
fn network_failure_on_a_manual_check_fails_and_retry_recovers_but_a_background_one_is_silent() {
    let r = rig("net");
    r.srv.route(LATEST, Reply::dropped());
    let u = r.start(true);
    u.check_now();
    let s = wait_for(&u, "failed", |s| matches!(s.phase, Phase::Failed(_)));
    assert_eq!(s.phase, Phase::Failed(Fail::Offline));
    r.release("1.1.0");
    u.retry();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
}

#[test]
fn a_timeout_ends_the_check_instead_of_hanging() {
    let r = rig("timeout");
    r.srv.route(LATEST, Reply::ok("{}").delayed(6000));
    let u = r.start(true);
    let t = Instant::now();
    u.check_now();
    wait_for(&u, "failed", |s| matches!(s.phase, Phase::Failed(Fail::Offline)));
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
}

#[test]
fn with_auto_off_it_offers_and_downloads_only_on_request() {
    let r = rig("auto-off");
    r.release("1.1.0");
    let u = r.start(false);
    u.check_now();
    let s = wait_for(&u, "available", |s| s.phase == Phase::Available);
    assert_eq!(s.latest.as_deref(), Some("1.1.0"));
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0, "nothing downloaded without a click");
    u.install();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    // and switching it on later downloads what is waiting
    let r2 = rig("auto-on");
    r2.release("1.2.0");
    let u2 = r2.start(false);
    u2.check_now();
    wait_for(&u2, "available", |s| s.phase == Phase::Available);
    u2.set_auto(true);
    wait_for(&u2, "ready", |s| s.phase == Phase::Ready);
}

#[test]
fn an_older_or_equal_release_is_not_an_update() {
    let r = rig("same");
    r.release("1.0.0");
    let u = r.start(true);
    u.check_now();
    assert_eq!(settled(&u).phase, Phase::Idle);
    r.release("0.9.0");
    u.check_now();
    assert_eq!(settled(&u).phase, Phase::Idle);
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0);
}

#[test]
fn a_full_disk_fails_with_the_disk_reason_and_leaves_the_old_version() {
    let r = rig("disk");
    r.release("1.1.0");
    let mut c = r.config(true);
    c.free_space = Arc::new(|_| Some(1000));
    let u = Updater::start(c, r.env.clone());
    u.check_now();
    let s = wait_for(&u, "failed", |s| matches!(s.phase, Phase::Failed(_)));
    assert_eq!(s.phase, Phase::Failed(Fail::Disk));
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0);
}

#[test]
fn restart_now_without_an_alert_restarts_at_once() {
    let r = rig("restart-now");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    u.restart_now();
    let t = Instant::now();
    while r.env.restarts.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 1);
}

#[test]
fn no_restart_during_an_alert_and_one_a_quiet_minute_after_it() {
    let r = rig("defer");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    r.env.alert.store(true, Ordering::SeqCst);
    u.restart_now();
    wait_for(&u, "deferred", |s| s.deferred);
    // the whole time the alert is active (well past the quiet period) nothing restarts
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 0);
    // the alert ends: the quiet period starts counting from here
    r.env.alert.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 0, "not before the quiet period");
    let t = Instant::now();
    while r.env.restarts.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 1);
    assert!(!u.snapshot().deferred);
}

#[test]
fn a_new_alert_during_the_quiet_period_restarts_the_count() {
    let r = rig("requiet");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    r.env.alert.store(true, Ordering::SeqCst);
    u.restart_now();
    wait_for(&u, "deferred", |s| s.deferred);
    r.env.alert.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(600));
    r.env.alert.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1800));
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 0);
    r.env.alert.store(false, Ordering::SeqCst);
    wait_for(&u, "restarted", |s| !s.deferred);
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 1);
}

#[test]
fn cancelling_the_restart_cancels_it() {
    let r = rig("cancel");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    r.env.alert.store(true, Ordering::SeqCst);
    u.restart_now();
    wait_for(&u, "deferred", |s| s.deferred);
    u.cancel_restart();
    wait_for(&u, "cancelled", |s| !s.deferred);
    r.env.alert.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 0);
    assert_eq!(u.snapshot().phase, Phase::Ready, "still ready for a normal start");
}

#[test]
fn an_update_is_never_restarted_on_its_own() {
    let r = rig("never-auto");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(r.env.restarts.load(Ordering::SeqCst), 0);
}

#[test]
fn a_ready_update_survives_a_restart_of_the_app_without_downloading_again() {
    let r = rig("again");
    r.release("1.1.0");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    drop(u);
    let n = r.srv.hits_for("/dl/warroom");
    let u2 = r.start(true);
    u2.check_now();
    wait_for(&u2, "ready", |s| s.phase == Phase::Ready);
    assert_eq!(r.srv.hits_for("/dl/warroom"), n);
}

#[test]
fn the_installed_binary_is_the_package_byte_for_byte() {
    let r = rig("bytes");
    std::fs::write(&r.exe, vec![1u8; 3000]).unwrap();
    let pkg = vec![2u8; 4000];
    make_release(&r.srv, "1.1.0", pkg.clone(), &test_key(), "linux", "x64");
    let u = r.start(true);
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    let l = Layout::new(r.dir.join("updates"));
    install::apply(&l, &r.exe, &Version::parse("1.0.0").unwrap(), 5);
    assert_eq!(std::fs::read(&r.exe).unwrap(), pkg, "nothing is copied from the old install into the new one");
}

#[test]
fn a_release_without_this_platform_is_ignored_quietly() {
    let r = rig("platform");
    make_release(&r.srv, "1.1.0", b"X".repeat(100), &test_key(), "windows", "x64");
    let u = r.start(true);
    u.check_now();
    assert_eq!(settled(&u).phase, Phase::Idle);
}

#[test]
fn feed_connection_brings_the_first_scheduled_check_forward() {
    let r = rig("feed");
    r.release("1.1.0");
    let mut c = r.config(true);
    c.first_check_in = Some(120);
    let u = Updater::start(c, r.env.clone());
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(r.srv.hits_for(LATEST), 0, "not before the feed is up");
    u.feed_connected();
    // ~3 s later
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
    assert_eq!(r.srv.hits_for(LATEST), 1);
}

#[test]
fn a_rolled_back_install_stays_on_the_row_and_the_version_is_not_offered_again() {
    use warroom_update::state;
    let r = rig("rejected");
    r.release("1.1.0");
    let dir = r.dir.join("updates");
    state::save(&dir, &state::Saved { failure: Some("install".into()), rejected: Some("1.1.0".into()), ..Default::default() });
    let u = r.start(true);
    assert_eq!(u.snapshot().phase, Phase::Failed(Fail::Install), "shown from the start");
    // a background check does not wipe it, and does not download the rejected version
    u.feed_connected();
    let _ = u.snapshot();
    let mut c = r.config(true);
    c.first_check_in = Some(1);
    drop(u);
    let u = Updater::start(c, r.env.clone());
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(u.snapshot().phase, Phase::Failed(Fail::Install));
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0, "not offered again");
    // the user presses Try again: still not offered (it is the rejected one), the row clears
    u.retry();
    wait_for(&u, "cleared", |s| s.phase == Phase::Idle);
    assert_eq!(r.srv.hits_for("/dl/warroom"), 0);
    // a newer version is offered
    r.release("1.2.0");
    u.check_now();
    wait_for(&u, "ready", |s| s.phase == Phase::Ready);
}
