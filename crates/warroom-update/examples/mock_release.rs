//! A local stand-in for GitHub Releases, for the end-to-end run of an `update-mock` build.
//!
//!   mock_release <port> <mode> <package-file> <version>
//!
//! modes: ok · slow (about 1 MB/s) · tamper (package differs from the signed hash) · badsig · limit (403 + reset) ·
//!        notfound (404, a private repository) · offline (drops every connection) · hang (answers the check after 16 s)
//!
//! It signs with the TEST seed from tests/support. That seed exists only for tests and this example; the real update key
//! never touches this repository.
#[path = "../tests/support/mod.rs"]
mod support;

use support::*;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (port, mode, pkg, version) = (a[1].clone(), a[2].clone(), a[3].clone(), a[4].clone());
    let mut package = std::fs::read(&pkg).expect("package file");
    package.extend_from_slice(format!("\0update-test-{version}").as_bytes());
    let srv = Server::start_on(port.parse().unwrap());
    let key = test_key();
    let rel = make_release(&srv, &version, package.clone(), &key, "linux", "x64");
    let latest = "/repos/yalihart/war-room-desktop/releases/latest";
    match mode.as_str() {
        "ok" => {}
        "slow" => serve_package(&srv, "/dl/warroom", package.clone(), Some((128 * 1024, 120))),
        "tamper" => {
            let mut evil = package.clone();
            let n = evil.len() / 2;
            evil[n] ^= 0xff;
            serve_package(&srv, "/dl/warroom", evil, None);
        }
        "badsig" => {
            let other = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
            srv.route("/dl/manifest-linux-x64.json.sig", Reply::ok(sign_hex(&other, &rel.manifest)));
        }
        "limit" => {
            let reset = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 17 * 60;
            srv.route(latest, Reply::status(403).header("x-ratelimit-remaining", "0").header("x-ratelimit-reset", &reset.to_string()));
        }
        "notfound" => srv.route(latest, Reply::status(404)),
        "hang" => srv.route(latest, Reply::ok("{}").delayed(16000)),
        "offline" => srv.route(latest, Reply::dropped()),
        m => panic!("unknown mode {m}"),
    }
    eprintln!("mock release server on {} mode {mode} version {version}", srv.base);
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
