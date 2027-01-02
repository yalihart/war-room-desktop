//! Release gate: check a directory of release assets the way an installed client would.
//!
//!   cargo run -p warroom-update --example verify_release -- <dir> <tag> <owner/repo> [--pubkey-hex <64 hex>]
//!
//! Reads `manifest.json` and `manifest.json.sig`, verifies the signature over the exact bytes with the client's own
//! verifier against `config::UPDATE_PUBKEY` (the key compiled into the app; `--pubkey-hex` replaces it and is only for
//! tests with a throwaway key), then for each platform selects that platform's entry and checks it against the files:
//! version equals the tag, the url is the package's release-download url, and size and sha256 are the package's.
//!
//! TRANSITIONAL: if legacy `manifest-<os>-<arch>.json` files are present, they are verified the way a v0.1.0 client does
//! (legacy signature, legacy fields, legacy payload). TODO: remove the legacy part after the transition release.
//!
//! Exit code 1 on the first problem.

use sha2::{Digest, Sha256};
use warroom_update::{config, manifest, version::Version};

const PLATFORMS: [(&str, &str, &str); 3] = [
    ("windows", "x64", "warroom-windows-x64.exe"),
    ("macos", "universal", "warroom-macos-universal.dmg"),
    ("linux", "x64", "warroom-linux-x64.AppImage"),
];

/// TRANSITIONAL: payloads v0.1.0 clients install. TODO: remove after the transition release.
const LEGACY_PAYLOADS: [(&str, &str, &str); 3] = [
    ("windows", "x64", "warroom-windows-x64.exe"),
    ("macos", "universal", "warroom-macos-universal.zip"),
    ("linux", "x64", "warroom-linux-x64.tar.gz"),
];

fn fail(msg: String) -> ! {
    eprintln!("verify_release: {msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        fail("usage: verify_release <dir> <tag> <owner/repo> [--pubkey-hex HEX]".into());
    }
    let (dir, tag, repo) = (std::path::Path::new(&args[0]), &args[1], &args[2]);
    let mut key = config::UPDATE_PUBKEY;
    if args.len() == 5 && args[3] == "--pubkey-hex" {
        let raw = hex::decode(&args[4]).unwrap_or_else(|_| fail("bad --pubkey-hex".into()));
        key = raw.try_into().unwrap_or_else(|_| fail("--pubkey-hex must be 32 bytes".into()));
        eprintln!("verify_release: using an OVERRIDE public key (test only)");
    }
    let want_version = Version::parse(tag).unwrap_or_else(|| fail(format!("tag {tag} is not a version")));
    let read = |n: &str| std::fs::read(dir.join(n)).unwrap_or_else(|e| fail(format!("{n}: {e}")));
    let check_pkg = |label: &str, m: &manifest::Manifest, asset: &str| {
        let url = format!("https://github.com/{repo}/releases/download/{tag}/{asset}");
        if m.url != url {
            fail(format!("{label}: url {} is not {url}", m.url));
        }
        let pkg = read(asset);
        if m.size != pkg.len() as u64 || m.sha256 != hex::encode(Sha256::digest(&pkg)) {
            fail(format!("{label}: size or sha256 does not match {asset}"));
        }
    };

    let (mbytes, sig) = (read(config::MERGED_MANIFEST), read(&format!("{}.sig", config::MERGED_MANIFEST)));
    for (os, arch, asset) in PLATFORMS {
        let m = manifest::verify_merged(&mbytes, &sig, &key, os, arch).unwrap_or_else(|e| fail(format!("manifest.json [{os}-{arch}]: {e}")));
        if m.version != want_version {
            fail(format!("manifest.json: version {} is not the tag {tag}", m.version));
        }
        check_pkg(&format!("manifest.json [{os}-{arch}]"), &m, asset);
        println!("ok  manifest.json  {os}-{arch}  {asset}  {} bytes  sha256 {}", m.size, m.sha256);
    }
    // A platform this release does not ship must be a clean error, not another platform's package.
    if manifest::verify_merged(&mbytes, &sig, &key, "linux", "arm64").is_ok() {
        fail("manifest.json: an unknown platform was accepted".into());
    }

    // TRANSITIONAL legacy manifests, only checked when present.
    let mut legacy = 0;
    for (os, arch, asset) in LEGACY_PAYLOADS {
        let name = config::manifest_asset(os, arch);
        if !dir.join(&name).exists() {
            continue;
        }
        let (lb, ls) = (read(&name), read(&format!("{name}.sig")));
        let m = manifest::verify(&lb, &ls, &key).unwrap_or_else(|e| fail(format!("{name}: {e}")));
        if m.version != want_version {
            fail(format!("{name}: version {} is not the tag {tag}", m.version));
        }
        if !manifest::fits(&m, os, arch) {
            fail(format!("{name}: os/arch {}/{} do not fit {os}/{arch}", m.os, m.arch));
        }
        check_pkg(&name, &m, asset);
        legacy += 1;
        println!("ok  {name}  {asset}  {} bytes  sha256 {}  (legacy, transitional)", m.size, m.sha256);
    }
    if legacy != 0 && legacy != LEGACY_PAYLOADS.len() {
        fail(format!("found {legacy} legacy manifests, expected 0 or {}", LEGACY_PAYLOADS.len()));
    }
    println!(
        "verify_release: manifest.json verifies for all {} platforms against the {} key{}",
        PLATFORMS.len(),
        if key == config::UPDATE_PUBKEY { "embedded" } else { "override" },
        if legacy > 0 { " (plus the transitional legacy manifests)" } else { "" }
    );
}
