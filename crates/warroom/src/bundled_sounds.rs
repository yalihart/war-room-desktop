//! Sound clips built into the executable, so a new version works even when the `sounds/` folder next to it is old
//! (clients on the old updater, 0.1.0 and 0.1.1-emergency.1 to .4, only swap the binary) or cannot be written.
//!
//! Since v0.1.0 two clips were added: `event_ended.mp3` and `early_warning.mp3` (`git diff v0.1.0 -- assets/sounds`).
//! `threat0.mp3` (the default red-alert voice) and `redalert.wav` (the siren, the safe default) are built in as well,
//! so a red alert never plays silence.

use std::fs;
use std::path::{Path, PathBuf};

/// (file name, bytes) of every built-in clip.
pub const CLIPS: &[(&str, &[u8])] = &[
    ("early_warning.mp3", include_bytes!("../../../assets/sounds/early_warning.mp3")),
    ("event_ended.mp3", include_bytes!("../../../assets/sounds/event_ended.mp3")),
    ("threat0.mp3", include_bytes!("../../../assets/sounds/threat0.mp3")),
    ("redalert.wav", include_bytes!("../../../assets/sounds/redalert.wav")),
    ("threat1.mp3", include_bytes!("../../../assets/sounds/threat1.mp3")),
    ("threat2.mp3", include_bytes!("../../../assets/sounds/threat2.mp3")),
    ("threat3.mp3", include_bytes!("../../../assets/sounds/threat3.mp3")),
    ("threat4.mp3", include_bytes!("../../../assets/sounds/threat4.mp3")),
    ("threat5.mp3", include_bytes!("../../../assets/sounds/threat5.mp3")),
    ("threat6.mp3", include_bytes!("../../../assets/sounds/threat6.mp3")),
    ("threat7.mp3", include_bytes!("../../../assets/sounds/threat7.mp3")),
    ("threat9.mp3", include_bytes!("../../../assets/sounds/threat9.mp3")),
];

/// The built-in bytes of a sound id, if it is built in.
pub fn bytes_for(id: &str) -> Option<&'static [u8]> {
    let names: &[&str] = match id {
        "redalert" => &["redalert.wav"],
        _ => &[],
    };
    if let Some(n) = names.first() {
        return CLIPS.iter().find(|(name, _)| name == n).map(|(_, b)| *b);
    }
    CLIPS.iter().find(|(name, _)| name.strip_suffix(".mp3") == Some(id) || name.strip_suffix(".wav") == Some(id)).map(|(_, b)| *b)
}

/// What `heal` did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Healed {
    /// Clips written because they were missing or different.
    pub written: Vec<&'static str>,
    /// Clips that could not be written (the folder is read-only, for example). They play from memory instead.
    pub failed: Vec<&'static str>,
}

/// Write every built-in clip that is missing or outdated into `dir`. Never removes or changes other files.
pub fn heal(dir: &Path) -> Healed {
    let mut out = Healed::default();
    if !dir.is_dir() && fs::create_dir_all(dir).is_err() {
        out.failed.extend(CLIPS.iter().map(|(n, _)| *n));
        return out;
    }
    for (name, bytes) in CLIPS {
        let path = dir.join(name);
        if fs::read(&path).is_ok_and(|have| have == *bytes) {
            continue;
        }
        // Write beside it and rename, so a half-written clip is never left under the real name.
        let tmp: PathBuf = dir.join(format!(".{name}.heal"));
        let ok = fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, &path).is_ok();
        if ok {
            out.written.push(name);
        } else {
            let _ = fs::remove_file(&tmp);
            out.failed.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wr-heal-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn built_in_clips_are_the_shipped_files() {
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds");
        for (name, bytes) in CLIPS {
            assert_eq!(fs::read(assets.join(name)).unwrap(), *bytes, "{name}");
        }
        assert!(bytes_for("early_warning").is_some() && bytes_for("event_ended").is_some() && bytes_for("threat0").is_some());
        assert_eq!(bytes_for("redalert"), Some(&fs::read(assets.join("redalert.wav")).unwrap()[..]));
        assert!(bytes_for("message").is_none());
    }

    #[test]
    fn an_old_sounds_folder_gets_the_new_clips_and_keeps_the_rest() {
        let d = tmp("old");
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds");
        fs::copy(assets.join("threat0.mp3"), d.join("threat0.mp3")).unwrap();
        fs::write(d.join("event_ended.mp3"), b"outdated").unwrap();
        fs::write(d.join("custom.mp3"), b"mine").unwrap();
        let h = heal(&d);
        assert_eq!(h.written, vec!["early_warning.mp3", "event_ended.mp3", "redalert.wav", "threat1.mp3", "threat2.mp3", "threat3.mp3", "threat4.mp3", "threat5.mp3", "threat6.mp3", "threat7.mp3", "threat9.mp3"]);
        assert!(h.failed.is_empty());
        assert_eq!(fs::read(d.join("early_warning.mp3")).unwrap(), bytes_for("early_warning").unwrap());
        assert_eq!(fs::read(d.join("event_ended.mp3")).unwrap(), bytes_for("event_ended").unwrap());
        assert_eq!(fs::read(d.join("custom.mp3")).unwrap(), b"mine");
        assert!(heal(&d).written.is_empty(), "a second start writes nothing");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_sounds_folder_is_reported_and_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("ro");
        let probe = d.join(".probe");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        let root_like = fs::write(&probe, b"x").is_ok();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        if root_like {
            return; // running as root: permissions are not enforced
        }
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        let h = heal(&d);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(h.failed.len(), CLIPS.len());
        assert!(!d.join("early_warning.mp3").exists());
        let _ = fs::remove_dir_all(&d);
    }
}
