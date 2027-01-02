//! The signed manifests, each with a detached ed25519 signature over its exact bytes.
//!
//! * `manifest.json` (current): one merged manifest for every platform,
//!   `{version, platforms: {"<os>-<arch>": {os, arch, asset, url, size, sha256}, ...}}`.
//! * `manifest-<os>-<arch>.json` (legacy, read by v0.1.0 clients and kept as a fallback): `{version, os, arch, url, size, sha256}`.

use crate::config;
use crate::version::Version;
use ed25519_dalek::{Signature, VerifyingKey};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: Version,
    pub os: String,
    pub arch: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// No real public key is embedded yet, so nothing can be trusted.
    NoKey,
    BadSignature,
    Malformed(&'static str),
    /// A merged manifest that is valid but has no entry for this OS and architecture.
    NoPlatform { os: String, arch: String },
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::NoKey => f.write_str("no update key is embedded"),
            ManifestError::BadSignature => f.write_str("the update signature is not valid"),
            ManifestError::Malformed(w) => write!(f, "the update manifest is malformed ({w})"),
            ManifestError::NoPlatform { os, arch } => write!(f, "the update manifest has no package for {os}-{arch}"),
        }
    }
}

/// The signature file holds the 64 raw bytes, or the same as 128 hex characters (what a shell pipeline produces).
pub fn signature_bytes(file: &[u8]) -> Option<[u8; 64]> {
    if file.len() == 64 {
        return file.try_into().ok();
    }
    let text = std::str::from_utf8(file).ok()?.trim();
    if text.len() == 128 {
        let raw = hex::decode(text).ok()?;
        return raw.try_into().ok();
    }
    None
}

/// Check the signature over the exact bytes of a manifest. Strict verification (no malleable signatures).
/// Nothing in a manifest is read, parsed or trusted before this succeeds.
pub fn verify_signature(manifest_bytes: &[u8], signature_file: &[u8], pubkey: &[u8; 32]) -> Result<(), ManifestError> {
    if !config::key_configured(pubkey) {
        return Err(ManifestError::NoKey);
    }
    let key = VerifyingKey::from_bytes(pubkey).map_err(|_| ManifestError::NoKey)?;
    let sig_raw = signature_bytes(signature_file).ok_or(ManifestError::BadSignature)?;
    let sig = Signature::from_bytes(&sig_raw);
    key.verify_strict(manifest_bytes, &sig).map_err(|_| ManifestError::BadSignature)
}

/// Verify the signature over `manifest_bytes` first; only then look inside. Legacy single-platform manifest.
pub fn verify(manifest_bytes: &[u8], signature_file: &[u8], pubkey: &[u8; 32]) -> Result<Manifest, ManifestError> {
    verify_signature(manifest_bytes, signature_file, pubkey)?;
    parse(manifest_bytes)
}

/// Verify the signature over the exact bytes of a merged `manifest.json` first; only then pick this platform's entry.
pub fn verify_merged(manifest_bytes: &[u8], signature_file: &[u8], pubkey: &[u8; 32], os: &str, arch: &str) -> Result<Manifest, ManifestError> {
    verify_signature(manifest_bytes, signature_file, pubkey)?;
    select(manifest_bytes, os, arch)
}

pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| ManifestError::Malformed("json"))?;
    let s = |k: &'static str| -> Result<String, ManifestError> {
        v.get(k).and_then(|x| x.as_str()).map(str::to_string).ok_or(ManifestError::Malformed(k))
    };
    let version = Version::parse(&s("version")?).ok_or(ManifestError::Malformed("version"))?;
    let size = v.get("size").and_then(|x| x.as_u64()).ok_or(ManifestError::Malformed("size"))?;
    if size == 0 || size > config::MAX_PACKAGE_BYTES {
        return Err(ManifestError::Malformed("size"));
    }
    let sha256 = s("sha256")?.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ManifestError::Malformed("sha256"));
    }
    let url = s("url")?;
    if !(url.starts_with("https://") || (cfg!(feature = "update-mock") && config::loopback_http(&url))) {
        return Err(ManifestError::Malformed("url"));
    }
    Ok(Manifest { version, os: s("os")?, arch: s("arch")?, url, size, sha256 })
}

fn check_sha256(sha256: &str) -> Result<String, ManifestError> {
    let sha256 = sha256.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ManifestError::Malformed("sha256"));
    }
    Ok(sha256)
}

fn check_size(size: Option<u64>) -> Result<u64, ManifestError> {
    match size {
        Some(n) if n > 0 && n <= config::MAX_PACKAGE_BYTES => Ok(n),
        _ => Err(ManifestError::Malformed("size")),
    }
}

fn check_url(url: &str) -> Result<(), ManifestError> {
    if url.starts_with("https://") || (cfg!(feature = "update-mock") && config::loopback_http(url)) {
        Ok(())
    } else {
        Err(ManifestError::Malformed("url"))
    }
}

/// An asset name is a plain file name: no directories, no traversal, no query or fragment.
fn plain_asset_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Parse a merged `manifest.json` and return the entry for `os`/`arch`.
///
/// Call this only on bytes whose signature has been verified (`verify_merged` does both, in that order).
/// Every entry is validated, so a broken entry for another platform also makes the manifest malformed.
/// A valid manifest without an entry for this platform is `NoPlatform`.
pub fn select(bytes: &[u8], os: &str, arch: &str) -> Result<Manifest, ManifestError> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| ManifestError::Malformed("json"))?;
    let version_text = v.get("version").and_then(|x| x.as_str()).ok_or(ManifestError::Malformed("version"))?;
    let version = Version::parse(version_text).ok_or(ManifestError::Malformed("version"))?;
    let platforms = v.get("platforms").and_then(|x| x.as_object()).ok_or(ManifestError::Malformed("platforms"))?;
    if platforms.is_empty() {
        return Err(ManifestError::Malformed("platforms"));
    }
    let mut chosen = None;
    for (key, entry) in platforms {
        let s = |k: &'static str| -> Result<String, ManifestError> {
            entry.get(k).and_then(|x| x.as_str()).map(str::to_string).ok_or(ManifestError::Malformed(k))
        };
        let (e_os, e_arch) = (s("os")?, s("arch")?);
        if *key != format!("{e_os}-{e_arch}") {
            return Err(ManifestError::Malformed("platform key"));
        }
        let asset = s("asset")?;
        if !plain_asset_name(&asset) {
            return Err(ManifestError::Malformed("asset"));
        }
        let url = s("url")?;
        check_url(&url)?;
        if url.rsplit('/').next() != Some(asset.as_str()) {
            return Err(ManifestError::Malformed("url does not name the asset"));
        }
        let size = check_size(entry.get("size").and_then(|x| x.as_u64()))?;
        let sha256 = check_sha256(&s("sha256")?)?;
        if e_os == os && e_arch == arch {
            chosen = Some(Manifest { version: version.clone(), os: e_os, arch: e_arch, url, size, sha256 });
        }
    }
    chosen.ok_or_else(|| ManifestError::NoPlatform { os: os.to_string(), arch: arch.to_string() })
}

/// A manifest that belongs to this machine: right OS and architecture.
pub fn fits(m: &Manifest, os: &str, arch: &str) -> bool {
    m.os == os && m.arch == arch
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }
    fn pubkey() -> [u8; 32] {
        key().verifying_key().to_bytes()
    }
    fn sign(bytes: &[u8]) -> Vec<u8> {
        key().sign(bytes).to_bytes().to_vec()
    }
    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn merged() -> Vec<u8> {
        format!(
            concat!(
                r#"{{"version":"0.2.0","platforms":{{"#,
                r#""linux-x64":{{"os":"linux","arch":"x64","asset":"warroom-linux-x64.AppImage","url":"https://github.com/yalihart/war-room-desktop/releases/download/v0.2.0/warroom-linux-x64.AppImage","size":30,"sha256":"{a}"}},"#,
                r#""macos-universal":{{"os":"macos","arch":"universal","asset":"warroom-macos-universal.dmg","url":"https://github.com/yalihart/war-room-desktop/releases/download/v0.2.0/warroom-macos-universal.dmg","size":20,"sha256":"{b}"}},"#,
                r#""windows-x64":{{"os":"windows","arch":"x64","asset":"warroom-windows-x64.exe","url":"https://github.com/yalihart/war-room-desktop/releases/download/v0.2.0/warroom-windows-x64.exe","size":10,"sha256":"{c}"}}"#,
                r#"}}}}"#
            ),
            a = SHA_A,
            b = SHA_B,
            c = SHA_C
        )
        .into_bytes()
    }

    #[test]
    fn merged_manifest_selects_each_platform() {
        let m = merged();
        let sig = sign(&m);
        let linux = verify_merged(&m, &sig, &pubkey(), "linux", "x64").unwrap();
        assert_eq!(linux.url, "https://github.com/yalihart/war-room-desktop/releases/download/v0.2.0/warroom-linux-x64.AppImage");
        assert_eq!((linux.size, linux.sha256.as_str()), (30, SHA_A));
        assert_eq!(linux.version, Version::parse("0.2.0").unwrap());
        let mac = verify_merged(&m, &sig, &pubkey(), "macos", "universal").unwrap();
        assert!(mac.url.ends_with("/warroom-macos-universal.dmg"));
        assert_eq!((mac.size, mac.sha256.as_str()), (20, SHA_B));
        let win = verify_merged(&m, &sig, &pubkey(), "windows", "x64").unwrap();
        assert!(win.url.ends_with("/warroom-windows-x64.exe"));
        assert_eq!((win.size, win.sha256.as_str()), (10, SHA_C));
    }

    #[test]
    fn merged_manifest_without_this_platform_is_a_clean_error() {
        let m = merged();
        let err = verify_merged(&m, &sign(&m), &pubkey(), "linux", "arm64").unwrap_err();
        assert_eq!(err, ManifestError::NoPlatform { os: "linux".into(), arch: "arm64".into() });
        assert_eq!(err.to_string(), "the update manifest has no package for linux-arm64");
        // same arch name on another OS is not a match either
        assert!(matches!(verify_merged(&m, &sign(&m), &pubkey(), "freebsd", "x64"), Err(ManifestError::NoPlatform { .. })));
    }

    #[test]
    fn merged_manifest_with_a_bad_signature_is_rejected_before_parsing() {
        let m = merged();
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let wrong = other.sign(&m).to_bytes().to_vec();
        assert_eq!(verify_merged(&m, &wrong, &pubkey(), "linux", "x64").unwrap_err(), ManifestError::BadSignature);
        let mut changed = m.clone();
        let i = changed.iter().position(|b| *b == b'3').unwrap();
        changed[i] = b'4';
        assert_eq!(verify_merged(&changed, &sign(&m), &pubkey(), "linux", "x64").unwrap_err(), ManifestError::BadSignature);
        assert_eq!(verify_merged(&m, b"nonsense", &pubkey(), "linux", "x64").unwrap_err(), ManifestError::BadSignature);
        // Even unparsable bytes report the signature failure, not a parse failure: nothing is parsed before verification.
        let garbage = b"not json".to_vec();
        assert_eq!(verify_merged(&garbage, &wrong, &pubkey(), "linux", "x64").unwrap_err(), ManifestError::BadSignature);
        assert_eq!(verify_merged(&garbage, &sign(&garbage), &pubkey(), "linux", "x64").unwrap_err(), ManifestError::Malformed("json"));
    }

    #[test]
    fn malformed_merged_entries_are_rejected() {
        let text = String::from_utf8(merged()).unwrap();
        let bad = |t: String, why: &'static str| {
            assert_eq!(select(t.as_bytes(), "linux", "x64").unwrap_err(), ManifestError::Malformed(why), "{t}");
        };
        bad(text.replace(SHA_A, "xyz"), "sha256");
        bad(text.replace(r#""size":30"#, r#""size":0"#), "size");
        bad(text.replace("https://github.com/yalihart/war-room-desktop/releases/download/v0.2.0/warroom-linux-x64.AppImage", "http://example.com/warroom-linux-x64.AppImage"), "url");
        bad(text.replace(r#""asset":"warroom-linux-x64.AppImage""#, r#""asset":"../warroom""#), "asset");
        bad(text.replace(r#""asset":"warroom-linux-x64.AppImage""#, r#""asset":"other.AppImage""#), "url does not name the asset");
        bad(text.replace(r#""linux-x64":{"os":"linux""#, r#""linux-x64":{"os":"windows""#), "platform key");
        bad(r#"{"version":"0.2.0","platforms":{}}"#.into(), "platforms");
        bad(r#"{"version":"0.2.0","os":"linux","arch":"x64"}"#.into(), "platforms");
    }

    #[test]
    fn legacy_single_platform_manifest_still_verifies() {
        let legacy = format!(
            r#"{{"version":"0.1.0","os":"linux","arch":"x64","url":"https://github.com/yalihart/war-room-desktop/releases/download/v0.1.0/warroom-linux-x64.tar.gz","size":5,"sha256":"{SHA_A}"}}"#
        )
        .into_bytes();
        let m = verify(&legacy, &sign(&legacy), &pubkey()).unwrap();
        assert!(fits(&m, "linux", "x64"));
        assert!(!fits(&m, "windows", "x64"));
        // A merged manifest is not a legacy one, and vice versa.
        assert!(verify(&merged(), &sign(&merged()), &pubkey()).is_err());
    }
}
