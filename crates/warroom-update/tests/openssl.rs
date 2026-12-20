//! The documented release recipe (UPDATER-KEYS.md) works with the client's verifier: a key made and a manifest signed with the
//! `openssl` command line verify; the same manifest with one byte changed does not. Skipped where OpenSSL 3 is absent.
use std::process::Command;
use warroom_update::manifest::{self, ManifestError};

fn have_openssl3() -> bool {
    Command::new("openssl").arg("version").output().map(|o| String::from_utf8_lossy(&o.stdout).contains("OpenSSL 3") || String::from_utf8_lossy(&o.stdout).contains("OpenSSL 4")).unwrap_or(false)
}

#[test]
fn an_openssl_signed_manifest_verifies_and_a_changed_one_does_not() {
    if !have_openssl3() {
        eprintln!("skipped: no OpenSSL 3");
        return;
    }
    let d = std::env::temp_dir().join(format!("wr-openssl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let run = |args: &[&str]| assert!(Command::new("openssl").args(args).current_dir(&d).status().unwrap().success(), "{args:?}");
    run(&["genpkey", "-algorithm", "ed25519", "-out", "test-key.pem"]);
    run(&["pkey", "-in", "test-key.pem", "-pubout", "-outform", "DER", "-out", "test-pub.der"]);
    let der = std::fs::read(d.join("test-pub.der")).unwrap();
    let pubkey: [u8; 32] = der[der.len() - 32..].try_into().unwrap();
    let manifest = br#"{"version":"1.1.0","os":"linux","arch":"x64","url":"https://example.invalid/warroom","size":10,"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}"#;
    std::fs::write(d.join("manifest.json"), manifest).unwrap();
    run(&["pkeyutl", "-sign", "-inkey", "test-key.pem", "-rawin", "-in", "manifest.json", "-out", "manifest.sig"]);
    let sig = std::fs::read(d.join("manifest.sig")).unwrap();
    assert_eq!(sig.len(), 64);
    assert!(manifest::verify(manifest, &sig, &pubkey).is_ok());
    // hex form works too
    assert!(manifest::verify(manifest, hex::encode(&sig).as_bytes(), &pubkey).is_ok());
    let mut changed = manifest.to_vec();
    changed[20] ^= 1;
    assert_eq!(manifest::verify(&changed, &sig, &pubkey).unwrap_err(), ManifestError::BadSignature);
    let _ = std::fs::remove_dir_all(&d);
}
