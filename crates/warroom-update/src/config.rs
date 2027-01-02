//! Where updates come from, and the key that must have signed them.
//!
//! GitHub Releases of `yalihart/war-room-desktop` (the app's own repository; release assets are read anonymously, so while the repository
//! is private every check answers 404; decided 7 Dec 2026).
//! A 404/403 is treated as "no update information" and the client says nothing.

use std::time::Duration;

/// Repository owner and name: the only two things to change if the source moves.
pub const UPDATE_OWNER: &str = "yalihart";
pub const UPDATE_REPO: &str = "war-room-desktop";

/// The update public key (ed25519, 32 bytes). All zeros would mean "updates are not configured" (the updater then never
/// contacts anyone). UPDATER-KEYS.md says how the key pair was made offline; the private half never enters this
/// repository or the app.
pub const UPDATE_PUBKEY: [u8; 32] = [
    11, 19, 128, 85, 182, 25, 196, 4, 144, 157, 80, 53, 179, 63, 247, 255, 125, 2, 95, 121, 13, 2, 213, 89, 0, 55, 127, 86, 59, 217, 163, 80,
];

/// The TEST public key (derived from the test-only seed in `tests/support`). Compiled only with `update-mock`.
#[cfg(feature = "update-mock")]
pub const TEST_PUBKEY: [u8; 32] = [
    113, 236, 99, 61, 31, 29, 121, 14, 144, 219, 117, 60, 42, 135, 3, 214, 160, 70, 125, 124, 221, 234, 51, 144, 115, 30, 89, 80, 39, 159, 113, 47,
];

/// The key a release build verifies with.
pub fn pubkey() -> [u8; 32] {
    #[cfg(feature = "update-mock")]
    {
        TEST_PUBKEY
    }
    #[cfg(not(feature = "update-mock"))]
    {
        UPDATE_PUBKEY
    }
}

/// True once a real key is embedded.
pub fn key_configured(key: &[u8; 32]) -> bool {
    key.iter().any(|b| *b != 0)
}

/// `https://api.github.com`, or (only in an `update-mock` build) a loopback `http://127.0.0.1:<port>` from `WARROOM_UPDATE_URL`.
pub fn api_base() -> String {
    #[cfg(feature = "update-mock")]
    {
        if let Ok(url) = std::env::var("WARROOM_UPDATE_URL") {
            if loopback_http(&url) {
                return url.trim_end_matches('/').to_string();
            }
        }
    }
    "https://api.github.com".to_string()
}

/// Only plain http to this machine is ever accepted as a test base: host exactly loopback, optional numeric port, then a path.
pub fn loopback_http(url: &str) -> bool {
    ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|p| {
        let Some(rest) = url.strip_prefix(p) else { return false };
        let after_port = match rest.strip_prefix(':') {
            Some(r) => {
                let digits = r.bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 {
                    return false;
                }
                &r[digits..]
            }
            None => rest,
        };
        after_port.is_empty() || after_port.starts_with('/')
    })
}

pub const USER_AGENT: &str = concat!("WarRoom/", env!("CARGO_PKG_VERSION"));

/// Timeouts: every network call has one.
pub const API_TIMEOUT: Duration = Duration::from_secs(20);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// One ranged piece of a package. A stalled connection costs at most this long.
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(90);
pub const CHUNK_BYTES: u64 = 2 * 1024 * 1024;
/// Manifests and signatures are tiny; anything bigger is refused.
pub const MAX_SMALL_BYTES: u64 = 64 * 1024;
pub const MAX_API_BYTES: u64 = 2 * 1024 * 1024;
/// A package larger than this is refused outright (the real one is about 200 MB).
pub const MAX_PACKAGE_BYTES: u64 = 1024 * 1024 * 1024;

/// OS and architecture names as the release assets spell them.
pub fn os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

pub fn arch_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "universal"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

/// The merged manifest for every platform, and its signature `manifest.json.sig`.
pub const MERGED_MANIFEST: &str = "manifest.json";

/// Legacy per-platform manifest, `manifest-<os>-<arch>.json` (v0.1.0 releases; fallback when there is no `manifest.json`).
pub fn manifest_asset(os: &str, arch: &str) -> String {
    format!("manifest-{os}-{arch}.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_loopback_urls_pass() {
        assert!(loopback_http("http://127.0.0.1:8080/x"));
        assert!(loopback_http("http://localhost/x"));
        assert!(loopback_http("http://[::1]:1"));
        assert!(!loopback_http("http://127.0.0.1.evil.com/x"));
        assert!(!loopback_http("http://localhost:80@evil.com/"));
        assert!(!loopback_http("http://localhost:@evil.com/"));
        assert!(!loopback_http("https://127.0.0.1/"));
        assert!(!loopback_http("http://evil.com/http://127.0.0.1"));
    }

    #[cfg(not(feature = "update-mock"))]
    #[test]
    fn a_real_build_has_no_test_seam() {
        assert_eq!(api_base(), "https://api.github.com");
        assert_eq!(pubkey(), UPDATE_PUBKEY);
    }

    #[test]
    fn the_release_key_is_a_valid_ed25519_point_and_not_the_test_key() {
        assert!(key_configured(&UPDATE_PUBKEY));
        assert!(ed25519_dalek::VerifyingKey::from_bytes(&UPDATE_PUBKEY).is_ok());
        assert_eq!((UPDATE_OWNER, UPDATE_REPO), ("yalihart", "war-room-desktop"));
        #[cfg(feature = "update-mock")]
        assert_ne!(UPDATE_PUBKEY, TEST_PUBKEY);
    }

    #[cfg(feature = "update-mock")]
    #[test]
    fn the_test_key_matches_the_test_seed_constant_length() {
        assert!(key_configured(&TEST_PUBKEY));
    }
}
