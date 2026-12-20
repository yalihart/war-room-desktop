//! One plain GET to the GitHub Releases API, plus small signed-asset fetches. Never a token, never an ID.

use crate::config;
use std::io::Read;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub assets: Vec<Asset>,
}

impl Release {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// What one check learned. Everything but `Found` and `NotModified` leaves the row as it was.
#[derive(Debug, PartialEq, Eq)]
pub enum Checked {
    Found { release: Release, etag: Option<String>, date: Option<String> },
    /// 304: nothing changed since the stored ETag (does not count against the rate limit).
    NotModified { date: Option<String> },
    /// 404, or a 403 without rate-limit headers (a private or missing repository): no update information, quietly.
    NoInfo { status: u16 },
    /// 403/429 with `x-ratelimit-remaining: 0` or `retry-after`: seconds since the epoch when to try again, if known.
    RateLimited { reset_epoch: Option<i64>, retry_after_s: Option<i64> },
}

#[derive(Debug)]
pub enum NetError {
    /// Could not reach the server, timed out, or the connection broke: "no internet".
    Offline(String),
    /// Reached it, but the answer was unusable (5xx, bad JSON, too big).
    Bad(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Offline(s) => write!(f, "offline: {s}"),
            NetError::Bad(s) => write!(f, "bad answer: {s}"),
        }
    }
}

/// An agent with a connect timeout and an overall timeout, HTTPS only (except the loopback mock in `update-mock`).
pub fn agent(global: Duration) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build();
    let cfg = ureq::Agent::config_builder()
        .timeout_global(Some(global))
        .timeout_connect(Some(config::CONNECT_TIMEOUT))
        .http_status_as_error(false)
        .https_only(!cfg!(feature = "update-mock"))
        .max_redirects(5)
        .user_agent(config::USER_AGENT)
        .tls_config(tls)
        .build();
    cfg.into()
}

pub fn classify(e: ureq::Error) -> NetError {
    match e {
        ureq::Error::Timeout(_) | ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::Tls(_) => {
            NetError::Offline(e.to_string())
        }
        other => NetError::Bad(other.to_string()),
    }
}

fn header(resp: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    resp.headers().get(name).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string())
}

/// `GET {base}/repos/{owner}/{repo}/releases/latest` with `If-None-Match` when an ETag is known.
pub fn check_latest(agent: &ureq::Agent, base: &str, owner: &str, repo: &str, etag: Option<&str>) -> Result<Checked, NetError> {
    let url = format!("{base}/repos/{owner}/{repo}/releases/latest");
    let mut req = agent.get(&url).header("Accept", "application/vnd.github+json");
    if let Some(t) = etag {
        req = req.header("If-None-Match", t);
    }
    let mut resp = req.call().map_err(classify)?;
    let status = resp.status().as_u16();
    let date = header(&resp, "date");
    match status {
        200 => {
            let new_etag = header(&resp, "etag");
            let body = resp.body_mut().with_config().limit(config::MAX_API_BYTES).read_to_vec().map_err(|e| NetError::Bad(e.to_string()))?;
            let release = parse_release(&body).ok_or_else(|| NetError::Bad("release json".into()))?;
            Ok(Checked::Found { release, etag: new_etag, date })
        }
        304 => Ok(Checked::NotModified { date }),
        403 | 429 => {
            let remaining = header(&resp, "x-ratelimit-remaining");
            let retry_after = header(&resp, "retry-after").and_then(|s| s.parse::<i64>().ok());
            let limited = remaining.as_deref() == Some("0") || retry_after.is_some() || status == 429;
            if limited {
                let reset_epoch = header(&resp, "x-ratelimit-reset").and_then(|s| s.parse::<i64>().ok());
                Ok(Checked::RateLimited { reset_epoch, retry_after_s: retry_after })
            } else {
                Ok(Checked::NoInfo { status })
            }
        }
        404 | 410 => Ok(Checked::NoInfo { status }),
        s => Err(NetError::Bad(format!("http {s}"))),
    }
}

pub fn parse_release(body: &[u8]) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    if v.get("draft").and_then(|d| d.as_bool()).unwrap_or(false) || v.get("prerelease").and_then(|d| d.as_bool()).unwrap_or(false) {
        return None;
    }
    let tag = v.get("tag_name")?.as_str()?.to_string();
    let assets = v
        .get("assets")?
        .as_array()?
        .iter()
        .filter_map(|a| {
            Some(Asset {
                name: a.get("name")?.as_str()?.to_string(),
                url: a.get("browser_download_url")?.as_str()?.to_string(),
                size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
            })
        })
        .collect();
    Some(Release { tag, assets })
}

/// A small asset (manifest, signature) in memory, capped at `MAX_SMALL_BYTES`.
pub fn fetch_small(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, NetError> {
    let mut resp = agent.get(url).call().map_err(classify)?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(NetError::Bad(format!("http {status}")));
    }
    resp.body_mut().with_config().limit(config::MAX_SMALL_BYTES).read_to_vec().map_err(|e| NetError::Bad(e.to_string()))
}

/// Read at most `cap` bytes from a body into a writer; returns the count. (Used by the downloader.)
pub fn copy_capped(r: &mut dyn Read, w: &mut dyn std::io::Write, cap: u64) -> std::io::Result<u64> {
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        total += n as u64;
        if total > cap {
            return Err(std::io::Error::other("body larger than allowed"));
        }
        w.write_all(&buf[..n])?;
    }
}
