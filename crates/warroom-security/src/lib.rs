//! Integrity helpers and the audit log. War Room has no license: every feature is always on.
//!
//! What stays here is unrelated to licensing: `sha256_hex` and `verify_hashes` compare files with expected digests
//! (no network), `data_dir` says where War Room keeps its data, and `AuditLog` records integrity events.

#![deny(unsafe_code)]

mod store;

use std::path::Path;

use sha2::{Digest, Sha256};

pub use store::{data_dir, AuditLog};

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[derive(Clone, Debug)]
pub struct IntegrityFailure {
    pub path: String,
    pub expected: String,
    pub actual: String,
}

/// Compare files to expected hex digests. A missing file is a failure.
/// This does not contact the network.
pub fn verify_hashes(items: &[(&Path, &str)]) -> Vec<IntegrityFailure> {
    let mut failures = Vec::new();
    for (path, expected) in items {
        let actual = match std::fs::read(path) {
            Ok(bytes) => sha256_hex(&bytes),
            Err(_) => String::new(),
        };
        if !actual.eq_ignore_ascii_case(expected) {
            failures.push(IntegrityFailure {
                path: path.display().to_string(),
                expected: (*expected).to_string(),
                actual,
            });
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_or_the_file_is_reported() {
        let dir = std::env::temp_dir().join(format!("warroom-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cities.json");
        std::fs::write(&path, b"{\"cities\":{}}").unwrap();
        let ok = sha256_hex(b"{\"cities\":{}}");
        assert!(verify_hashes(&[(&path, ok.as_str())]).is_empty());
        let bad = verify_hashes(&[(&path, "deadbeef")]);
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].expected, "deadbeef");
        let missing = verify_hashes(&[(&dir.join("nope"), ok.as_str())]);
        assert_eq!(missing.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
