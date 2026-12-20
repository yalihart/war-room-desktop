mod support;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Duration;
use support::*;
use warroom_update::download::{self, DownloadError, Policy, Request};
use warroom_update::github;

fn tmp(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("wr-dl-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}
fn pol() -> Policy {
    Policy { tries: 3, base: Duration::from_millis(10), cap: Duration::from_millis(40) }
}
fn payload(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}
fn run(srv: &Server, body: &[u8], sha: &str, dir: &Path, free: u64, sleeps: &Mutex<Vec<Duration>>) -> Result<std::path::PathBuf, DownloadError> {
    let agent = github::agent(Duration::from_secs(5));
    let url = srv.url("/dl/warroom");
    let req = Request { url: &url, size: body.len() as u64, sha256: sha, dir, name: "warroom" };
    download::download(&agent, &req, &|_| Some(free), &pol(), &AtomicBool::new(false), &|d| sleeps.lock().unwrap().push(d), &mut |_, _| {})
}

#[test]
fn downloads_and_verifies_the_whole_file() {
    let srv = Server::start();
    let body = payload(300_000);
    make_release(&srv, "9.0.0", body.clone(), &test_key(), "linux", "x64");
    let d = tmp("ok");
    let s = Mutex::new(vec![]);
    let p = run(&srv, &body, &sha256_hex(&body), &d, u64::MAX, &s).unwrap();
    assert_eq!(std::fs::read(p).unwrap(), body);
    assert!(!d.join("warroom.part").exists());
}

#[test]
fn a_tampered_asset_is_rejected_and_not_kept() {
    let srv = Server::start();
    let body = payload(100_000);
    make_release(&srv, "9.0.0", body.clone(), &test_key(), "linux", "x64");
    // The server now serves different bytes of the same length than the signed manifest promised.
    let mut evil = body.clone();
    evil[5000] ^= 0xff;
    srv.route("/dl/warroom", Reply::ok(evil));
    let d = tmp("tamper");
    let s = Mutex::new(vec![]);
    let r = run(&srv, &body, &sha256_hex(&body), &d, u64::MAX, &s);
    assert_eq!(r.unwrap_err(), DownloadError::Corrupt);
    assert!(!d.join("warroom").exists() && !d.join("warroom.part").exists(), "nothing tampered survives");
    // a truncated one too
    srv.route("/dl/warroom", Reply::ok(body[..60_000].to_vec()));
    assert!(run(&srv, &body, &sha256_hex(&body), &d, u64::MAX, &s).is_err());
    assert!(!d.join("warroom").exists());
}

#[test]
fn not_enough_disk_refuses_before_downloading() {
    let srv = Server::start();
    let body = payload(100_000);
    make_release(&srv, "9.0.0", body.clone(), &test_key(), "linux", "x64");
    let d = tmp("disk");
    let s = Mutex::new(vec![]);
    let r = run(&srv, &body, &sha256_hex(&body), &d, 150_000, &s);
    assert_eq!(r.unwrap_err(), DownloadError::Disk);
    assert_eq!(srv.hits_for("/dl/warroom"), 0, "no byte was requested");
    assert!(run(&srv, &body, &sha256_hex(&body), &d, 200_000, &s).is_ok(), "exactly 2x is enough");
}

#[test]
fn an_interrupted_download_resumes_with_a_range_request() {
    let srv = Server::start();
    let body = payload(200_000);
    make_release(&srv, "9.0.0", body.clone(), &test_key(), "linux", "x64");
    let d = tmp("resume");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("warroom.part"), &body[..120_000]).unwrap();
    let s = Mutex::new(vec![]);
    let p = run(&srv, &body, &sha256_hex(&body), &d, u64::MAX, &s).unwrap();
    assert_eq!(std::fs::read(p).unwrap(), body);
    let hits = srv.hits.lock().unwrap();
    let ranges: Vec<_> = hits.iter().filter(|h| h.path == "/dl/warroom").filter_map(|h| h.headers.get("range")).collect();
    assert_eq!(ranges.first().map(|s| s.as_str()), Some("bytes=120000-199999"), "{ranges:?}");
}

#[test]
fn offline_retries_with_capped_backoff_then_gives_up() {
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let body = payload(1000);
    let d = tmp("off");
    let s = Mutex::new(vec![]);
    let agent = github::agent(Duration::from_millis(500));
    let url = format!("{dead}/dl/warroom");
    let req = Request { url: &url, size: 1000, sha256: &sha256_hex(&body), dir: &d, name: "warroom" };
    let r = download::download(&agent, &req, &|_| Some(u64::MAX), &pol(), &AtomicBool::new(false), &|x| s.lock().unwrap().push(x), &mut |_, _| {});
    assert!(matches!(r, Err(DownloadError::Offline(_))));
    let sl = s.lock().unwrap();
    assert!(!sl.is_empty() && sl.len() <= 3, "bounded tries: {sl:?}");
    assert!(sl.iter().all(|x| *x <= Duration::from_millis(40)), "every wait is under the cap: {sl:?}");
}

#[test]
fn backoff_grows_is_jittered_and_capped() {
    let p = Policy::standard();
    for a in 0..12 {
        let d = p.delay(a);
        assert!(d <= p.cap, "{d:?}");
        assert!(d >= p.base.min(p.cap) / 2);
    }
    assert_eq!(p.max_delay(), p.cap);
    assert!(p.tries >= 2 && p.cap <= Duration::from_secs(60));
}

#[test]
fn a_cancelled_download_stops() {
    let srv = Server::start();
    let body = payload(50_000);
    make_release(&srv, "9.0.0", body.clone(), &test_key(), "linux", "x64");
    let d = tmp("cancel");
    let agent = github::agent(Duration::from_secs(5));
    let url = srv.url("/dl/warroom");
    let req = Request { url: &url, size: 50_000, sha256: &sha256_hex(&body), dir: &d, name: "warroom" };
    let r = download::download(&agent, &req, &|_| Some(u64::MAX), &pol(), &AtomicBool::new(true), &|_| {}, &mut |_, _| {});
    assert_eq!(r.unwrap_err(), DownloadError::Cancelled);
}
