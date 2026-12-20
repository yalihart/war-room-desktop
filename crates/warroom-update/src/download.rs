//! Resumable, bounded package download: ranged pieces with a timeout each, capped backoff, free-space check first,
//! whole-file SHA-256 against the signed manifest before the file is kept.

use crate::{config, github};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Capped exponential backoff with jitter. `tries` is the number of consecutive failures tolerated per attempt.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub tries: u32,
    pub base: Duration,
    pub cap: Duration,
}

impl Policy {
    pub fn standard() -> Policy {
        Policy { tries: 3, base: Duration::from_secs(1), cap: Duration::from_secs(30) }
    }

    /// Delay before retry number `attempt` (0-based): base * 2^attempt, never above `cap`, then 50-100 % of that.
    pub fn delay(&self, attempt: u32) -> Duration {
        let exp = self.base.saturating_mul(1u32.checked_shl(attempt.min(20)).unwrap_or(u32::MAX));
        let capped = exp.min(self.cap);
        capped.mul_f64(0.5 + fastrand::f64() * 0.5)
    }

    /// The largest delay this policy can ever give.
    pub fn max_delay(&self) -> Duration {
        self.cap
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DownloadError {
    Offline(String),
    /// Not enough free space (needs 2 x the package).
    Disk,
    /// Size or SHA-256 differs from the signed manifest.
    Corrupt,
    Cancelled,
    Io(String),
    Bad(String),
}

pub struct Request<'a> {
    pub url: &'a str,
    pub size: u64,
    pub sha256: &'a str,
    pub dir: &'a Path,
    pub name: &'a str,
}

/// Free bytes on the volume holding `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut avail = 0u64;
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut avail), None, None).ok()? };
        Some(avail)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

enum Piece {
    Got(u64),
    Restart,
}

fn fetch_piece(agent: &ureq::Agent, url: &str, part: &Path, have: u64, size: u64) -> Result<Piece, DownloadError> {
    let end = (have + config::CHUNK_BYTES).min(size) - 1;
    let mut resp = agent.get(url).header("Range", &format!("bytes={have}-{end}")).call().map_err(|e| match github::classify(e) {
        github::NetError::Offline(s) => DownloadError::Offline(s),
        github::NetError::Bad(s) => DownloadError::Bad(s),
    })?;
    let status = resp.status().as_u16();
    match status {
        206 => {
            let want = end - have + 1;
            let mut f = OpenOptions::new().append(true).open(part).map_err(|e| DownloadError::Io(e.to_string()))?;
            let mut body = resp.body_mut().as_reader();
            let n = github::copy_capped(&mut body, &mut f, want).map_err(|e| DownloadError::Offline(e.to_string()))?;
            f.flush().map_err(|e| DownloadError::Io(e.to_string()))?;
            if n == 0 {
                return Err(DownloadError::Offline("empty piece".into()));
            }
            Ok(Piece::Got(n))
        }
        200 => {
            // The server ignored the range: take the whole file in one stream, with a long but finite timeout.
            drop(resp);
            let whole = github::agent(Duration::from_secs(20 * 60));
            let mut resp = whole.get(url).call().map_err(|e| match github::classify(e) {
                github::NetError::Offline(s) => DownloadError::Offline(s),
                github::NetError::Bad(s) => DownloadError::Bad(s),
            })?;
            if resp.status().as_u16() != 200 {
                return Err(DownloadError::Bad(format!("http {}", resp.status())));
            }
            let mut f = File::create(part).map_err(|e| DownloadError::Io(e.to_string()))?;
            let mut body = resp.body_mut().as_reader();
            let n = github::copy_capped(&mut body, &mut f, size).map_err(|e| DownloadError::Offline(e.to_string()))?;
            f.flush().map_err(|e| DownloadError::Io(e.to_string()))?;
            if n < size {
                // A short whole-file body: a broken or truncated stream. Never loop on it.
                return Err(DownloadError::Offline("short body".into()));
            }
            Ok(Piece::Got(n))
        }
        416 => Ok(Piece::Restart),
        s => Err(DownloadError::Bad(format!("http {s}"))),
    }
}

/// Download to `<dir>/<name>`; returns that path once its size and SHA-256 match. `progress(done, total)`.
/// `sleep` is injectable so tests do not wait.
pub fn download(
    agent: &ureq::Agent,
    req: &Request<'_>,
    free: &dyn Fn(&Path) -> Option<u64>,
    policy: &Policy,
    cancel: &AtomicBool,
    sleep: &dyn Fn(Duration),
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, DownloadError> {
    if req.size == 0 || req.size > config::MAX_PACKAGE_BYTES {
        return Err(DownloadError::Bad("size".into()));
    }
    fs::create_dir_all(req.dir).map_err(|e| DownloadError::Io(e.to_string()))?;
    let final_path = req.dir.join(req.name);
    let part = req.dir.join(format!("{}.part", req.name));
    if final_path.exists() {
        if sha256_file(&final_path).map(|h| h == req.sha256.to_ascii_lowercase()).unwrap_or(false) && final_path.metadata().map(|m| m.len()).unwrap_or(0) == req.size {
            progress(req.size, req.size);
            return Ok(final_path);
        }
        let _ = fs::remove_file(&final_path);
    }
    let mut have = part.metadata().map(|m| m.len()).unwrap_or(0);
    if have > req.size {
        let _ = fs::remove_file(&part);
        have = 0;
    }
    // Room for the package and for unpacking it: at least twice its size, counting what is already here.
    if let Some(free_bytes) = free(req.dir) {
        if free_bytes.saturating_add(have) < req.size.saturating_mul(2) {
            return Err(DownloadError::Disk);
        }
    }
    if have == 0 {
        File::create(&part).map_err(|e| DownloadError::Io(e.to_string()))?;
    }
    let mut failures = 0u32;
    let mut restarts = 0u32;
    while have < req.size {
        if cancel.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }
        match fetch_piece(agent, req.url, &part, have, req.size) {
            Ok(Piece::Got(n)) => {
                failures = 0;
                let before = have;
                have = part.metadata().map(|m| m.len()).unwrap_or(have + n);
                if have <= before {
                    // No progress: stop rather than ask again forever.
                    let _ = fs::remove_file(&part);
                    return Err(DownloadError::Corrupt);
                }
                if have > req.size {
                    let _ = fs::remove_file(&part);
                    return Err(DownloadError::Corrupt);
                }
                progress(have, req.size);
            }
            Ok(Piece::Restart) => {
                restarts += 1;
                if restarts > 1 {
                    let _ = fs::remove_file(&part);
                    return Err(DownloadError::Corrupt);
                }
                File::create(&part).map_err(|e| DownloadError::Io(e.to_string()))?;
                have = 0;
            }
            Err(DownloadError::Offline(why)) => {
                // A broken piece may have left part of itself in the file; keep only what the file really holds.
                have = part.metadata().map(|m| m.len()).unwrap_or(have);
                failures += 1;
                if failures >= policy.tries {
                    return Err(DownloadError::Offline(why));
                }
                sleep(policy.delay(failures - 1));
            }
            Err(other) => return Err(other),
        }
    }
    let got = sha256_file(&part).map_err(|e| DownloadError::Io(e.to_string()))?;
    if got != req.sha256.to_ascii_lowercase() {
        let _ = fs::remove_file(&part);
        return Err(DownloadError::Corrupt);
    }
    fs::rename(&part, &final_path).map_err(|e| DownloadError::Io(e.to_string()))?;
    Ok(final_path)
}
