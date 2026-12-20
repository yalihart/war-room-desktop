//! Release gate: check a directory of release assets the way an installed client would.
//!
//!   cargo run -p warroom-update --example verify_release -- <dir> <tag> <owner/repo> [--pubkey-hex <64 hex>]
//!
//! For each platform it reads `manifest-<os>-<arch>.json` and its `.sig`, verifies the signature with the client's own
//! `manifest::verify` against `config::UPDATE_PUBKEY` (the key compiled into the app; `--pubkey-hex` replaces it and is only
//! for tests with a throwaway key), then checks the signed fields against the files: version equals the tag, os/arch fit
//! the platform, the url is the package's release-download url, and size and sha256 are the package's.
//! Exit code 1 on the first problem.

use sha2::{Digest, Sha256};
use warroom_update::{config, manifest, version::Version};

const PLATFORMS: [(&str, &str, &str); 3] = [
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
    for (os, arch, asset) in PLATFORMS {
        let name = config::manifest_asset(os, arch);
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap_or_else(|e| fail(format!("{n}: {e}")));
        let (mbytes, sig) = (read(&name), read(&format!("{name}.sig")));
        let m = manifest::verify(&mbytes, &sig, &key).unwrap_or_else(|e| fail(format!("{name}: {e}")));
        if m.version != want_version {
            fail(format!("{name}: version {} is not the tag {tag}", m.version));
        }
        if !manifest::fits(&m, os, arch) {
            fail(format!("{name}: os/arch {}/{} do not fit {os}/{arch}", m.os, m.arch));
        }
        let url = format!("https://github.com/{repo}/releases/download/{tag}/{asset}");
        if m.url != url {
            fail(format!("{name}: url {} is not {url}", m.url));
        }
        let pkg = read(asset);
        if m.size != pkg.len() as u64 || m.sha256 != hex::encode(Sha256::digest(&pkg)) {
            fail(format!("{name}: size or sha256 does not match {asset}"));
        }
        println!("ok  {name}  {asset}  {} bytes  sha256 {}", m.size, m.sha256);
    }
    println!("verify_release: all {} manifests verify against the {} key", PLATFORMS.len(), if key == config::UPDATE_PUBKEY { "embedded" } else { "override" });
}
