//! Test-only helpers: a TEST signing seed (never a real key), a signer, and a tiny scriptable HTTP server on loopback.
#![allow(dead_code)]

use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The TEST seed. It signs nothing outside the tests and the `update-mock` example; the client never sees it.
pub const TEST_SEED: [u8; 32] = [
    0x57, 0x41, 0x52, 0x52, 0x4f, 0x4f, 0x4d, 0x2d, 0x54, 0x45, 0x53, 0x54, 0x2d, 0x4b, 0x45, 0x59, 0x2d, 0x4e, 0x4f, 0x54, 0x2d, 0x52, 0x45, 0x41, 0x4c, 0x2d,
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35,
];

pub fn test_key() -> SigningKey {
    SigningKey::from_bytes(&TEST_SEED)
}
pub fn test_public() -> [u8; 32] {
    test_key().verifying_key().to_bytes()
}
pub fn sign_hex(key: &SigningKey, bytes: &[u8]) -> String {
    hex::encode(key.sign(bytes).to_bytes())
}
pub fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

#[derive(Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Sleep this long before answering (for timeouts).
    pub delay_ms: u64,
    /// Close the connection without answering.
    pub drop_conn: bool,
    /// Send the body in pieces of (bytes, pause in ms): a slow link, for the end-to-end run.
    pub slow: Option<(usize, u64)>,
}
impl Reply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Reply {
        Reply { status: 200, headers: vec![], body: body.into(), delay_ms: 0, drop_conn: false, slow: None }
    }
    pub fn status(code: u16) -> Reply {
        Reply { status: code, headers: vec![], body: vec![], delay_ms: 0, drop_conn: false, slow: None }
    }
    pub fn header(mut self, k: &str, v: &str) -> Reply {
        self.headers.push((k.into(), v.into()));
        self
    }
    pub fn delayed(mut self, ms: u64) -> Reply {
        self.delay_ms = ms;
        self
    }
    pub fn throttled(mut self, chunk: usize, pause_ms: u64) -> Reply {
        self.slow = Some((chunk, pause_ms));
        self
    }
    pub fn dropped() -> Reply {
        Reply { status: 0, headers: vec![], body: vec![], delay_ms: 0, drop_conn: true, slow: None }
    }
}

/// path -> reply. A path may be served by a closure to vary per request (Range, If-None-Match).
type Handler = Arc<dyn Fn(&Request) -> Reply + Send + Sync>;

#[derive(Clone, Debug)]
pub struct Request {
    pub path: String,
    pub headers: HashMap<String, String>,
}

pub struct Server {
    pub base: String,
    routes: Arc<Mutex<HashMap<String, Handler>>>,
    pub hits: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    pub count: Arc<AtomicUsize>,
}

impl Server {
    pub fn start() -> Server {
        Server::start_on(0)
    }
    pub fn start_on(port: u16) -> Server {
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let routes: Arc<Mutex<HashMap<String, Handler>>> = Arc::new(Mutex::new(HashMap::new()));
        let hits = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let (r, h, s, c) = (routes.clone(), hits.clone(), stop.clone(), count.clone());
        std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let (r, h, c) = (r.clone(), h.clone(), c.clone());
                        std::thread::spawn(move || {
                            conn.set_nonblocking(false).ok();
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 2048];
                            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                match conn.read(&mut tmp) {
                                    Ok(0) | Err(_) => return,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            let text = String::from_utf8_lossy(&buf).to_string();
                            let mut lines = text.split("\r\n");
                            let first = lines.next().unwrap_or("");
                            let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                            let headers = lines
                                .filter_map(|l| l.split_once(':'))
                                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                                .collect();
                            let req = Request { path: path.clone(), headers };
                            c.fetch_add(1, Ordering::SeqCst);
                            h.lock().unwrap().push(req.clone());
                            let handler = r.lock().unwrap().get(&path).cloned();
                            let reply = match handler {
                                Some(f) => f(&req),
                                None => Reply::status(404),
                            };
                            if reply.drop_conn {
                                return;
                            }
                            if reply.delay_ms > 0 {
                                std::thread::sleep(std::time::Duration::from_millis(reply.delay_ms));
                            }
                            let mut head = format!("HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n", reply.status, reply.body.len());
                            for (k, v) in &reply.headers {
                                head.push_str(&format!("{k}: {v}\r\n"));
                            }
                            head.push_str("\r\n");
                            let _ = conn.write_all(head.as_bytes());
                            match reply.slow {
                                Some((chunk, pause)) => {
                                    for piece in reply.body.chunks(chunk.max(1)) {
                                        if conn.write_all(piece).is_err() {
                                            break;
                                        }
                                        std::thread::sleep(std::time::Duration::from_millis(pause));
                                    }
                                }
                                None => {
                                    let _ = conn.write_all(&reply.body);
                                }
                            }
                        });
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        Server { base, routes, hits, stop, count }
    }

    pub fn route(&self, path: &str, reply: Reply) {
        self.routes.lock().unwrap().insert(path.to_string(), Arc::new(move |_| reply.clone()));
    }
    pub fn route_fn(&self, path: &str, f: impl Fn(&Request) -> Reply + Send + Sync + 'static) {
        self.routes.lock().unwrap().insert(path.to_string(), Arc::new(f));
    }
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
    pub fn hits_for(&self, path: &str) -> usize {
        self.hits.lock().unwrap().iter().filter(|h| h.path == path).count()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Serves a signed release for `version` on `/repos/yalihart/war-room-desktop/latest`, with the package for this OS/arch.
pub struct Release {
    pub package: Vec<u8>,
    pub manifest: Vec<u8>,
    pub sig: String,
}
pub fn make_release(srv: &Server, version: &str, package: Vec<u8>, key: &SigningKey, os: &str, arch: &str) -> Release {
    let pkg_name = if os == "windows" { "warroom.exe" } else { "warroom" };
    let manifest = serde_json::json!({
        "version": version, "os": os, "arch": arch,
        "url": srv.url(&format!("/dl/{pkg_name}")),
        "size": package.len(), "sha256": sha256_hex(&package),
    })
    .to_string()
    .into_bytes();
    let sig = sign_hex(key, &manifest);
    let mname = format!("manifest-{os}-{arch}.json");
    srv.route(&format!("/dl/{mname}"), Reply::ok(manifest.clone()));
    srv.route(&format!("/dl/{mname}.sig"), Reply::ok(sig.clone().into_bytes()));
    let release = serde_json::json!({
        "tag_name": format!("v{version}"), "draft": false, "prerelease": false,
        "assets": [
            {"name": mname, "size": manifest.len(), "browser_download_url": srv.url(&format!("/dl/{mname}"))},
            {"name": format!("{mname}.sig"), "size": sig.len(), "browser_download_url": srv.url(&format!("/dl/{mname}.sig"))},
        ]
    });
    srv.route("/repos/yalihart/war-room-desktop/releases/latest", Reply::ok(release.to_string()).header("etag", "\"r1\"").header("date", "Mon, 30 Nov 2026 03:00:00 GMT"));
    serve_package(srv, &format!("/dl/{pkg_name}"), package.clone(), None);
    Release { package, manifest, sig }
}

/// Serve `package` at `path` with Range support, optionally throttled (chunk bytes, pause ms).
pub fn serve_package(srv: &Server, path: &str, package: Vec<u8>, slow: Option<(usize, u64)>) {
    srv.route_fn(path, move |req| {
        let mut reply = Reply::ok(package.clone());
        if let Some(r) = req.headers.get("range") {
            if let Some(spec) = r.strip_prefix("bytes=") {
                let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
                let start: usize = a.parse().unwrap_or(0);
                let end: usize = b.parse::<usize>().map(|e| e + 1).unwrap_or(package.len()).min(package.len());
                if start >= package.len() {
                    return Reply::status(416);
                }
                reply = Reply { status: 206, headers: vec![("content-range".into(), format!("bytes {start}-{}/{}", end - 1, package.len()))], body: package[start..end].to_vec(), delay_ms: 0, drop_conn: false, slow: None };
            }
        }
        reply.slow = slow;
        reply
    });
}
