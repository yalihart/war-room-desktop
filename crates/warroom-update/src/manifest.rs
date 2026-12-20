//! The signed manifest: `{version, os, arch, url, size, sha256}` plus a detached ed25519 signature over its exact bytes.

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
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestError::NoKey => f.write_str("no update key is embedded"),
            ManifestError::BadSignature => f.write_str("the update signature is not valid"),
            ManifestError::Malformed(w) => write!(f, "the update manifest is malformed ({w})"),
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

/// Verify the signature over `manifest_bytes` first; only then look inside. Strict verification (no malleable signatures).
pub fn verify(manifest_bytes: &[u8], signature_file: &[u8], pubkey: &[u8; 32]) -> Result<Manifest, ManifestError> {
    if !config::key_configured(pubkey) {
        return Err(ManifestError::NoKey);
    }
    let key = VerifyingKey::from_bytes(pubkey).map_err(|_| ManifestError::NoKey)?;
    let sig_raw = signature_bytes(signature_file).ok_or(ManifestError::BadSignature)?;
    let sig = Signature::from_bytes(&sig_raw);
    key.verify_strict(manifest_bytes, &sig).map_err(|_| ManifestError::BadSignature)?;
    parse(manifest_bytes)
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

/// A manifest that belongs to this machine: right OS and architecture.
pub fn fits(m: &Manifest, os: &str, arch: &str) -> bool {
    m.os == os && m.arch == arch
}
