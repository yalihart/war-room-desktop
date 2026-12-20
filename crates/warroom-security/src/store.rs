//! Where War Room keeps its data, and the audit log of integrity events.
//!
//! The audit log is written with file mode 0600 where the platform has one.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where War Room keeps its data. Order: `WARROOM_DATA_DIR`, then the OS data
/// directory from the `directories` crate:
/// Windows `%APPDATA%\WarRoom` (same folder earlier builds used),
/// macOS `~/Library/Application Support/WarRoom`, Linux `$XDG_DATA_HOME/warroom`
/// (default `~/.local/share/warroom`). A folder an earlier build made at
/// `~/.local/share/warroom` is kept in use on macOS so nothing is orphaned.
pub fn data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("WARROOM_DATA_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    if let Some(base) = directories::BaseDirs::new() {
        let name = if cfg!(target_os = "linux") { "warroom" } else { "WarRoom" };
        let dir = base.data_dir().join(name);
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let legacy = base.home_dir().join(".local").join("share").join("warroom");
            if !dir.exists() && legacy.exists() {
                return legacy;
            }
        }
        return dir;
    }
    std::env::temp_dir().join("warroom")
}

pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    pub fn open() -> Self {
        let dir = data_dir();
        let _ = fs::create_dir_all(&dir);
        Self {
            path: dir.join("audit.log"),
        }
    }

    pub fn open_at(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self { path }
    }

    /// Append one line. `detail` must already be redacted.
    pub fn record(&self, event: &str, detail: &str) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let line = format!("{ts_ms}\t{event}\t{detail}\n");
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
            tighten(&self.path);
        }
    }
}

fn tighten(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_audit_log_appends_one_line_per_event() {
        let dir = std::env::temp_dir().join(format!(
            "warroom-sec-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let log = AuditLog::open_at(dir.join("audit.log"));
        log.record("integrity_fail", "embedded-catalog");
        log.record("signature", "authenticode-ok");
        let text = fs::read_to_string(dir.join("audit.log")).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("integrity_fail\tembedded-catalog"));
        let _ = fs::remove_dir_all(&dir);
    }
}
