//! Two things that keep the app standing: files that are never left half-written, and a crash that is logged and
//! followed by a fresh start instead of a silent exit.
//!
//! Saves (`write_atomic`): the new content goes to a temporary file, is flushed to the disk, and replaces the real
//! file in one rename; the file it replaces is kept as `<name>.bak`. A power cut or a crash in the middle of a save
//! leaves the old file or the new one, never an empty or cut one. `read_json` reads the file, or the `.bak` when
//! the file is missing or is not JSON any more.
//!
//! Crashes (`install`): a panic on any thread is written to `logs/crash.log`. A panic that would leave the app
//! not working (the window thread, the feed, the sound, the map) starts the app again and ends this one; the alert
//! thread catches its own panics and carries on, so it does not. A crash in the first `MIN_UPTIME` is not followed
//! by a restart, so a build that cannot start does not loop.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Write `bytes` to `path` so that the file is always whole: the old content or the new, never a part of either.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = with_suffix(path, ".tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    // keep the file being replaced, when it is a good one, as the fallback
    if std::fs::read(path).is_ok_and(|old| !old.is_empty()) {
        let _ = std::fs::copy(path, with_suffix(path, ".bak"));
    }
    std::fs::rename(&tmp, path)
}

/// The file's bytes when they are JSON; else the `.bak`'s when those are. None when neither is there or readable.
pub fn read_json(path: &Path) -> Option<Vec<u8>> {
    let good = |p: &Path| std::fs::read(p).ok().filter(|b| serde_json::from_slice::<serde_json::Value>(b).is_ok());
    good(path).or_else(|| good(&with_suffix(path, ".bak")))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

/// A crash sooner than this after the start is not followed by a restart.
pub const MIN_UPTIME: Duration = Duration::from_secs(30);

/// Whether a panic on `thread` after `uptime` should start the app again. The alert thread catches its own panics
/// (one bad frame never stops it); a panic anywhere else leaves a part of the app dead.
pub fn should_restart(thread: &str, uptime: Duration) -> bool {
    thread != "warroom-alert" && uptime >= MIN_UPTIME
}

/// One crash-log entry.
pub fn entry(when_unix_s: u64, thread: &str, message: &str, location: &str, restarting: bool) -> String {
    format!(
        "{when_unix_s} thread={thread} at={location} restart={} version={}\n  {}\n",
        if restarting { "yes" } else { "no" },
        env!("CARGO_PKG_VERSION"),
        message.replace('\n', "\n  ")
    )
}

static START: OnceLock<Instant> = OnceLock::new();

thread_local! {
    /// True while this thread runs a call it is prepared to see panic (`guarded`): the hook logs it and stands back.
    static GUARDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run something that may panic for reasons outside the program (the windowing library panics when the OS hands
/// it a monitor that has just gone: a display asleep, unplugged, a session locking). A panic in it is written to
/// the crash log, does NOT restart the program, and comes back as None.
pub fn guarded<T>(f: impl FnOnce() -> T) -> Option<T> {
    let before = GUARDED.with(|g| g.replace(true));
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
    GUARDED.with(|g| g.set(before));
    out
}

/// Install the panic hook. `log_dir` is `<data>/logs`.
pub fn install(log_dir: PathBuf) {
    let _ = START.set(Instant::now());
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        let location = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let uptime = START.get().map(|t| t.elapsed()).unwrap_or_default();
        let restart = should_restart(&thread, uptime) && !GUARDED.with(|g| g.get());
        eprintln!("panic: {message} at {location} (thread {thread})");
        let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = std::fs::create_dir_all(&log_dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_dir.join("crash.log")) {
            let _ = f.write_all(entry(when, &thread, &message, &location, restart).as_bytes());
            let _ = f.sync_all();
        }
        if restart {
            if let Ok(exe) = std::env::current_exe() {
                let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
                let _ = std::process::Command::new(exe).args(args).spawn();
            }
            std::process::exit(101);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("warroom-safety-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_save_replaces_the_file_whole_and_keeps_the_one_before_as_the_fallback() {
        let d = dir("save");
        let p = d.join("rules.json");
        write_atomic(&p, br#"{"v":1}"#).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), br#"{"v":1}"#);
        assert!(!with_suffix(&p, ".bak").exists(), "nothing to keep on the first save");
        write_atomic(&p, br#"{"v":2}"#).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), br#"{"v":2}"#);
        assert_eq!(std::fs::read(with_suffix(&p, ".bak")).unwrap(), br#"{"v":1}"#);
        assert!(!with_suffix(&p, ".tmp").exists(), "no temporary file is left");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cut_or_missing_file_reads_back_from_the_fallback() {
        let d = dir("read");
        let p = d.join("settings.json");
        assert_eq!(read_json(&p), None, "nothing there");
        write_atomic(&p, br#"{"lang":"he"}"#).unwrap();
        write_atomic(&p, br#"{"lang":"en"}"#).unwrap();
        assert_eq!(read_json(&p).unwrap(), br#"{"lang":"en"}"#);
        // the file is cut in the middle (what a plain write could leave after a power cut)
        std::fs::write(&p, br#"{"lang":"#).unwrap();
        assert_eq!(read_json(&p).unwrap(), br#"{"lang":"he"}"#, "the one before");
        std::fs::remove_file(&p).unwrap();
        assert_eq!(read_json(&p).unwrap(), br#"{"lang":"he"}"#);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_guarded_call_that_panics_comes_back_as_none_and_the_thread_carries_on() {
        assert_eq!(guarded(|| 7), Some(7));
        let gone: Option<i32> = guarded(|| panic!("Invalid monitor handle."));
        assert_eq!(gone, None);
        assert!(!GUARDED.with(|g| g.get()), "the guard is off again");
        assert_eq!(guarded(|| guarded(|| 1)), Some(Some(1)), "nested");
    }

    #[test]
    fn a_crash_restarts_the_app_unless_it_is_the_alert_thread_or_the_app_has_only_just_started() {
        let long = Duration::from_secs(600);
        for t in ["main", "warroom-ws", "warroom-audio", "warroom-map", "unnamed"] {
            assert!(should_restart(t, long), "{t}");
        }
        assert!(!should_restart("warroom-alert", long), "it catches its own panics and carries on");
        assert!(!should_restart("main", Duration::from_secs(5)), "a build that cannot start does not loop");
        let e = entry(1_800_000_000, "main", "already mutably borrowed\nmore", "src/x.rs:88", true);
        assert!(e.starts_with("1800000000 thread=main at=src/x.rs:88 restart=yes version="));
        assert!(e.ends_with("\n  already mutably borrowed\n  more\n"));
    }
}
