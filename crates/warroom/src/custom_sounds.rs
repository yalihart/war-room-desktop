//! My sounds (spec 27.6): MP3/WAV files the user imports, kept in `<app data>/custom-sounds/`.

use std::path::{Path, PathBuf};


pub const MAX_BYTES: u64 = 12_000_000;
pub const MAX_MS: u64 = 60_000;
pub const MAX_NAME: usize = 80;

#[derive(Clone, Debug, PartialEq)]
pub struct CustomSound {
    pub id: String,
    pub name: String,
    pub file_name: String,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportError {
    Type,
    Corrupt,
    TooLong,
    TooLarge,
    Save,
}

impl ImportError {
    pub fn key(self) -> &'static str {
        match self {
            ImportError::Type => "mysounds.err.type",
            ImportError::Corrupt => "mysounds.err.corrupt",
            ImportError::TooLong => "mysounds.err.long",
            ImportError::TooLarge => "mysounds.err.size",
            ImportError::Save => "mysounds.err.save",
        }
    }
}


pub fn dir(data: &Path) -> PathBuf {
    data.join("custom-sounds")
}

fn index_path(data: &Path) -> PathBuf {
    dir(data).join("index.json")
}

/// Imported sounds in import order.
pub fn load(data: &Path) -> Vec<CustomSound> {
    let Some(v) = std::fs::read(index_path(data)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else {
        return Vec::new();
    };
    v.get("sounds")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    Some(CustomSound {
                        id: s.get("id")?.as_str()?.to_string(),
                        name: s.get("name")?.as_str()?.to_string(),
                        file_name: s.get("fileName")?.as_str()?.to_string(),
                        duration_ms: s.get("durationMs").and_then(|d| d.as_u64()).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn save_index(data: &Path, sounds: &[CustomSound]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir(data))?;
    let arr: Vec<serde_json::Value> = sounds
        .iter()
        .map(|s| serde_json::json!({ "id": s.id, "name": s.name, "fileName": s.file_name, "durationMs": s.duration_ms }))
        .collect();
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({ "sounds": arr })).map_err(std::io::Error::other)?;
    crate::safety::write_atomic(&index_path(data), &bytes)
}

pub fn is_custom(id: &str) -> bool {
    id.starts_with("custom-")
}

/// The file of a custom sound id, when it is listed and present.
pub fn path_for(data: &Path, id: &str) -> Option<PathBuf> {
    let s = load(data).into_iter().find(|s| s.id == id)?;
    let p = dir(data).join(&s.file_name);
    p.is_file().then_some(p)
}

pub fn name_of(data: &Path, id: &str) -> Option<String> {
    load(data).into_iter().find(|s| s.id == id).map(|s| s.name)
}

fn decode_ms(bytes: &[u8]) -> Option<u64> {
    use rodio::Source;
    let dec = rodio::Decoder::new(std::io::Cursor::new(bytes.to_vec())).ok()?;
    let d = dec.total_duration()?;
    (d.as_millis() > 0).then_some(d.as_millis() as u64)
}

fn norm(s: &str) -> String {
    s.trim().to_lowercase()
}

/// A display name that no other My sound and no built-in label (either language) already uses: " (2)", " (3)", ...
pub fn unique_name(base: &str, taken: &[String]) -> String {
    let mut base: String = base.trim().chars().take(MAX_NAME).collect();
    if base.is_empty() {
        base = "Sound".into();
    }
    let used = |n: &str| taken.iter().any(|t| norm(t) == norm(n));
    if !used(&base) {
        return base;
    }
    for n in 2.. {
        let suffix = format!(" ({n})");
        let keep = MAX_NAME.saturating_sub(suffix.chars().count());
        let stem: String = base.chars().take(keep).collect();
        let candidate = format!("{}{suffix}", stem.trim_end());
        if !used(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

pub fn builtin_labels() -> Vec<String> {
    warroom_core::sounds::CATALOG.iter().flat_map(|c| [c.en.to_string(), c.he.to_string()]).collect()
}

/// Validate and copy `src` into My sounds. Returns the new sound and whether its name got a " (n)" suffix.
pub fn import(data: &Path, src: &Path) -> Result<(CustomSound, bool), ImportError> {
    let ext = src.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if ext != "mp3" && ext != "wav" {
        return Err(ImportError::Type);
    }
    let meta = std::fs::metadata(src).map_err(|_| ImportError::Corrupt)?;
    if meta.len() > MAX_BYTES {
        return Err(ImportError::TooLarge);
    }
    let bytes = std::fs::read(src).map_err(|_| ImportError::Corrupt)?;
    // Content check: MP3 starts with an ID3 tag or a frame sync; WAV is RIFF....WAVE.
    let looks_mp3 = bytes.starts_with(b"ID3") || (bytes.len() > 1 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0);
    let looks_wav = bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE";
    if !(looks_mp3 || looks_wav) {
        return Err(ImportError::Type);
    }
    let duration_ms = decode_ms(&bytes).ok_or(ImportError::Corrupt)?;
    if duration_ms > MAX_MS {
        return Err(ImportError::TooLong);
    }
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("Sound");
    let mut sounds = load(data);
    let mut taken = builtin_labels();
    taken.extend(sounds.iter().map(|s| s.name.clone()));
    let name = unique_name(stem, &taken);
    let renamed = name != stem.trim();
    let uuid = uuid_v4();
    let file_name = format!("{uuid}.{ext}");
    std::fs::create_dir_all(dir(data)).map_err(|_| ImportError::Save)?;
    let dest = dir(data).join(&file_name);
    std::fs::write(&dest, &bytes).map_err(|_| ImportError::Save)?;
    let sound = CustomSound { id: format!("custom-{uuid}"), name, file_name, duration_ms };
    sounds.push(sound.clone());
    if save_index(data, &sounds).is_err() {
        let _ = std::fs::remove_file(&dest);
        return Err(ImportError::Save);
    }
    Ok((sound, renamed))
}

fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Rename a sound. Empty names are rejected. Returns the stored name (with a suffix when needed).
pub fn rename(data: &Path, id: &str, new_name: &str) -> Result<String, ()> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err(());
    }
    let mut sounds = load(data);
    let mut taken = builtin_labels();
    taken.extend(sounds.iter().filter(|s| s.id != id).map(|s| s.name.clone()));
    let name = unique_name(new_name, &taken);
    let Some(s) = sounds.iter_mut().find(|s| s.id == id) else { return Err(()) };
    s.name = name.clone();
    save_index(data, &sounds).map_err(|_| ())?;
    Ok(name)
}

/// Remove a sound from the index and delete its file. Call only after rules and settings were saved without it.
pub fn remove(data: &Path, id: &str) -> Result<(), ()> {
    let mut sounds = load(data);
    let Some(i) = sounds.iter().position(|s| s.id == id) else { return Err(()) };
    let gone = sounds.remove(i);
    save_index(data, &sounds).map_err(|_| ())?;
    let _ = std::fs::remove_file(dir(data).join(gone.file_name));
    Ok(())
}

pub fn duration_text(ms: u64) -> String {
    let s = (ms + 500) / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("wr-custom-{}-{}", std::process::id(), uuid_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn import_copies_into_app_data_and_numbers_duplicate_names() {
        let data = tmp();
        let src_dir = tmp();
        let bell = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/sounds/bell.mp3");
        let a = src_dir.join("Home alarm.mp3");
        std::fs::copy(&bell, &a).unwrap();
        let (s1, renamed1) = import(&data, &a).unwrap();
        assert!(!renamed1);
        assert_eq!(s1.name, "Home alarm");
        assert!(s1.id.starts_with("custom-"));
        assert!(dir(&data).join(&s1.file_name).is_file(), "copied into app data");
        let (s2, renamed2) = import(&data, &a).unwrap();
        assert!(renamed2);
        assert_eq!(s2.name, "Home alarm (2)");
        assert_eq!(load(&data).len(), 2);
        // Deleting the original does not affect the copy.
        std::fs::remove_file(&a).unwrap();
        assert!(path_for(&data, &s1.id).is_some());
        // Delete removes the entry and the file.
        remove(&data, &s1.id).unwrap();
        assert!(path_for(&data, &s1.id).is_none());
        assert_eq!(load(&data).len(), 1);
    }

    #[test]
    fn bad_files_are_rejected_with_the_right_error() {
        let data = tmp();
        let src = tmp();
        let txt = src.join("notes.txt");
        std::fs::write(&txt, b"hello").unwrap();
        assert_eq!(import(&data, &txt), Err(ImportError::Type));
        let fake = src.join("fake.mp3");
        std::fs::write(&fake, b"not audio at all").unwrap();
        assert_eq!(import(&data, &fake), Err(ImportError::Type));
        let broken = src.join("broken.mp3");
        let mut b = b"ID3".to_vec();
        b.extend(std::iter::repeat(0u8).take(200));
        std::fs::write(&broken, b).unwrap();
        assert_eq!(import(&data, &broken), Err(ImportError::Corrupt));
        let big = src.join("big.wav");
        std::fs::write(&big, vec![0u8; (MAX_BYTES + 1) as usize]).unwrap();
        assert_eq!(import(&data, &big), Err(ImportError::TooLarge));
        assert!(load(&data).is_empty());
    }

    #[test]
    fn names_avoid_built_in_labels_and_durations_format() {
        let taken = builtin_labels();
        assert_eq!(unique_name("Bell", &taken), "Bell (2)");
        assert_eq!(duration_text(3_672), "0:04");
        assert_eq!(duration_text(65_000), "1:05");
    }
}
