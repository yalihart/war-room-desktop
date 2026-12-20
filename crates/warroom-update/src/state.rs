//! What survives a restart, in `<data>/updates/state.json`: the ETag, when we last checked, a rate-limit hold, and a
//! failure the next start should show. Plain JSON, written atomically; a missing or broken file is just "nothing yet".

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Saved {
    pub etag: Option<String>,
    pub last_checked: Option<i64>,
    pub limited_until: Option<i64>,
    /// "install" after a failed swap or an automatic rollback; shown once, cleared by the next check.
    pub failure: Option<String>,
    /// A version that failed to start and was rolled back: never offered again (a newer one is).
    pub rejected: Option<String>,
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

pub fn load(dir: &Path) -> Saved {
    let Ok(text) = fs::read_to_string(path(dir)) else { return Saved::default() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return Saved::default() };
    Saved {
        etag: v.get("etag").and_then(|x| x.as_str()).map(str::to_string),
        last_checked: v.get("last_checked").and_then(|x| x.as_i64()),
        limited_until: v.get("limited_until").and_then(|x| x.as_i64()),
        failure: v.get("failure").and_then(|x| x.as_str()).map(str::to_string),
        rejected: v.get("rejected").and_then(|x| x.as_str()).map(str::to_string),
    }
}

pub fn save(dir: &Path, s: &Saved) {
    let v = serde_json::json!({
        "etag": s.etag, "last_checked": s.last_checked, "limited_until": s.limited_until, "failure": s.failure, "rejected": s.rejected,
    });
    let _ = fs::create_dir_all(dir);
    let tmp = dir.join("state.json.tmp");
    if fs::write(&tmp, v.to_string()).is_ok() {
        let _ = fs::rename(&tmp, path(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_junk() {
        let d = std::env::temp_dir().join(format!("wr-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert_eq!(load(&d), Saved::default());
        let s = Saved { etag: Some("\"abc\"".into()), last_checked: Some(5), limited_until: Some(9), failure: Some("install".into()), rejected: Some("2.0.0".into()) };
        save(&d, &s);
        assert_eq!(load(&d), s);
        fs::write(path(&d), "{not json").unwrap();
        assert_eq!(load(&d), Saved::default());
        let _ = fs::remove_dir_all(&d);
    }
}
