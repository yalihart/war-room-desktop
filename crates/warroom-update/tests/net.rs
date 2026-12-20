mod support;
use std::time::Duration;
use support::*;
use warroom_update::github::{self, Checked, NetError};

const LATEST: &str = "/repos/yalihart/war-room-desktop/releases/latest";

fn agent() -> ureq::Agent {
    github::agent(Duration::from_millis(800))
}
fn check(srv: &Server, etag: Option<&str>) -> Result<Checked, NetError> {
    github::check_latest(&agent(), &srv.base, "yalihart", "war-room-desktop", etag)
}

#[test]
fn a_private_or_missing_repository_is_no_information_not_an_error() {
    let srv = Server::start();
    // 404: what an anonymous read of a private repository gets.
    srv.route(LATEST, Reply::status(404));
    assert_eq!(check(&srv, None).unwrap(), Checked::NoInfo { status: 404 });
    // 403 without rate-limit headers: also "no information".
    srv.route(LATEST, Reply::status(403));
    assert_eq!(check(&srv, None).unwrap(), Checked::NoInfo { status: 403 });
    srv.route(LATEST, Reply::status(403).header("x-ratelimit-remaining", "12"));
    assert_eq!(check(&srv, None).unwrap(), Checked::NoInfo { status: 403 });
}

#[test]
fn rate_limit_is_recognised_by_its_headers() {
    let srv = Server::start();
    srv.route(LATEST, Reply::status(403).header("x-ratelimit-remaining", "0").header("x-ratelimit-reset", "1900000000"));
    assert_eq!(check(&srv, None).unwrap(), Checked::RateLimited { reset_epoch: Some(1_900_000_000), retry_after_s: None });
    srv.route(LATEST, Reply::status(429).header("retry-after", "90"));
    assert_eq!(check(&srv, None).unwrap(), Checked::RateLimited { reset_epoch: None, retry_after_s: Some(90) });
    srv.route(LATEST, Reply::status(429));
    assert!(matches!(check(&srv, None).unwrap(), Checked::RateLimited { .. }));
}

#[test]
fn the_check_is_one_plain_get_with_an_etag_and_nothing_identifying() {
    let srv = Server::start();
    srv.route_fn(LATEST, |r| {
        if r.headers.get("if-none-match").map(String::as_str) == Some("\"r1\"") {
            Reply::status(304).header("date", "Mon, 30 Nov 2026 03:00:00 GMT")
        } else {
            Reply::ok(r#"{"tag_name":"v9.9.9","assets":[]}"#).header("etag", "\"r1\"")
        }
    });
    let Checked::Found { release, etag, .. } = check(&srv, None).unwrap() else { panic!() };
    assert_eq!(release.tag, "v9.9.9");
    assert_eq!(etag.as_deref(), Some("\"r1\""));
    assert!(matches!(check(&srv, etag.as_deref()).unwrap(), Checked::NotModified { date: Some(_) }));
    let hits = srv.hits.lock().unwrap();
    assert_eq!(hits.len(), 2, "one request per check");
    for h in hits.iter() {
        for k in h.headers.keys() {
            assert!(
                ["host", "user-agent", "accept", "if-none-match", "accept-encoding"].contains(&k.as_str()),
                "unexpected header {k}: no cookies, ids or tokens"
            );
        }
        assert!(h.headers["user-agent"].starts_with("WarRoom/"));
        assert!(!h.headers.contains_key("authorization") && !h.headers.contains_key("cookie"));
    }
}

#[test]
fn drafts_and_prereleases_are_ignored() {
    let srv = Server::start();
    srv.route(LATEST, Reply::ok(r#"{"tag_name":"v2.0.0","draft":false,"prerelease":true,"assets":[]}"#));
    assert!(matches!(check(&srv, None), Err(NetError::Bad(_))));
}

#[test]
fn server_errors_and_garbage_are_bad_answers() {
    let srv = Server::start();
    srv.route(LATEST, Reply::status(500));
    assert!(matches!(check(&srv, None), Err(NetError::Bad(_))));
    srv.route(LATEST, Reply::ok("<html>not json"));
    assert!(matches!(check(&srv, None), Err(NetError::Bad(_))));
}

#[test]
fn a_dead_port_a_dropped_connection_and_a_stalled_server_are_offline_and_bounded() {
    // nothing listening
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let t = std::time::Instant::now();
    assert!(matches!(github::check_latest(&agent(), &dead, "a", "b", None), Err(NetError::Offline(_))));
    assert!(t.elapsed() < Duration::from_secs(3));

    let srv = Server::start();
    srv.route(LATEST, Reply::dropped());
    assert!(matches!(check(&srv, None), Err(NetError::Offline(_)) | Err(NetError::Bad(_))));

    // a server that accepts and then says nothing for longer than the timeout
    srv.route(LATEST, Reply::ok("{}").delayed(5000));
    let t = std::time::Instant::now();
    assert!(matches!(check(&srv, None), Err(NetError::Offline(_))));
    assert!(t.elapsed() < Duration::from_secs(3), "the timeout, not the server, ends the call: {:?}", t.elapsed());
}

#[test]
fn an_oversized_answer_is_refused() {
    let srv = Server::start();
    srv.route("/big", Reply::ok(vec![b'x'; 200 * 1024]));
    let r = github::fetch_small(&agent(), &srv.url("/big"));
    assert!(r.is_err());
}
