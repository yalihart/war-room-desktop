//! Unpack, stage, swap at the next start, and roll back once if the new version never shows its window.
//!
//! Nothing here touches the running install until `apply`, which runs at the very start of the next launch and uses
//! renames only: `target -> target.prev`, `target.new -> target`. Any failure puts `target.prev` back.

use crate::version::Version;
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const WATCHDOG_S: u64 = 30;

#[derive(Debug)]
pub enum InstallError {
    Io(io::Error),
    Unpack(String),
    Integrity,
    Codesign(String),
    NoPrevious,
}
impl From<io::Error> for InstallError {
    fn from(e: io::Error) -> Self {
        InstallError::Io(e)
    }
}
impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub dir: PathBuf,
}
impl Layout {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Layout { dir: dir.into() }
    }
    pub fn staged_root(&self) -> PathBuf {
        self.dir.join("staged")
    }
    pub fn staged_json(&self) -> PathBuf {
        self.dir.join("staged.json")
    }
    pub fn boot_json(&self) -> PathBuf {
        self.dir.join("boot.json")
    }
}

/// The thing the swap replaces: the `.app` bundle on macOS, otherwise the executable itself.
pub fn install_target(exe: &Path) -> PathBuf {
    for a in exe.ancestors() {
        if a.extension().is_some_and(|e| e == "app") {
            return a.to_path_buf();
        }
    }
    exe.to_path_buf()
}

fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn remove_any(p: &Path) {
    if p.is_dir() {
        let _ = fs::remove_dir_all(p);
    } else {
        let _ = fs::remove_file(p);
    }
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for e in fs::read_dir(from)? {
            let e = e?;
            let (src, dst) = (e.path(), to.join(e.file_name()));
            let ty = e.file_type()?;
            if ty.is_symlink() {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?;
                }
            } else {
                copy_tree(&src, &dst)?;
            }
        }
        Ok(())
    } else {
        fs::copy(from, to).map(|_| ())
    }
}

fn find_file(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    for e in fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, names) {
                return Some(f);
            }
        } else if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| names.contains(&n)) {
            return Some(p);
        }
    }
    None
}

fn find_app(dir: &Path) -> Option<PathBuf> {
    for e in fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "app") && p.is_dir() {
            return Some(p);
        }
    }
    None
}

pub fn exe_name() -> &'static str {
    if cfg!(windows) { "warroom.exe" } else { "warroom" }
}

/// Unpack a downloaded package into `out`. Returns the new install target (exe or `.app`) and its executable.
pub fn unpack(pkg: &Path, out: &Path) -> Result<(PathBuf, PathBuf), InstallError> {
    let name = pkg.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    fs::create_dir_all(out)?;
    if name.ends_with(".tar.gz") {
        let st = Command::new("tar").arg("-xzf").arg(pkg).arg("-C").arg(out).status()?;
        if !st.success() {
            return Err(InstallError::Unpack("tar failed".into()));
        }
    } else if name.ends_with(".zip") {
        #[cfg(target_os = "macos")]
        let st = Command::new("/usr/bin/ditto").arg("-x").arg("-k").arg(pkg).arg(out).status()?;
        #[cfg(all(unix, not(target_os = "macos")))]
        let st = Command::new("unzip").arg("-q").arg("-o").arg(pkg).arg("-d").arg(out).status()?;
        // Windows 10 and later ship bsdtar as tar.exe, which unpacks zip files.
        #[cfg(not(unix))]
        let st = Command::new("tar").arg("-xf").arg(pkg).arg("-C").arg(out).status()?;
        if !st.success() {
            return Err(InstallError::Unpack("unzip failed".into()));
        }
    } else if name.ends_with(".dmg") {
        extract_dmg(pkg, out)?;
    } else if name.ends_with(".appimage") {
        // An AppImage is one executable file. It is staged as the executable and swapped in like a bare binary.
        #[cfg(target_os = "linux")]
        fs::copy(pkg, out.join(exe_name()))?;
        #[cfg(not(target_os = "linux"))]
        return Err(InstallError::Unpack("AppImage packages are only used on Linux".into()));
    } else if name.ends_with(".exe") || !name.contains('.') || name.ends_with("warroom") {
        // A bare executable (the Windows package).
        fs::copy(pkg, out.join(exe_name()))?;
    } else {
        // Never copy an unknown package type in as if it were the executable.
        return Err(InstallError::Unpack(format!("unknown package type: {name}")));
    }
    if let Some(app) = find_app(out) {
        let macos = app.join("Contents/MacOS");
        let exe = fs::read_dir(&macos)
            .map_err(|_| InstallError::Unpack("no Contents/MacOS".into()))?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file())
            .ok_or_else(|| InstallError::Unpack("no executable in the bundle".into()))?;
        return Ok((app, exe));
    }
    let exe = find_file(out, &[exe_name(), "warroom", "warroom.exe"]).ok_or_else(|| InstallError::Unpack("no executable in the package".into()))?;
    Ok((exe.clone(), exe))
}

/// Mount a .dmg read-only, copy the `.app` bundle out of it into `out`, and always detach it again.
#[cfg(target_os = "macos")]
fn extract_dmg(pkg: &Path, out: &Path) -> Result<(), InstallError> {
    let mnt = out.join(".dmg-mount");
    fs::create_dir_all(&mnt)?;
    let st = Command::new("/usr/bin/hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-noverify", "-noautoopen", "-mountpoint"])
        .arg(&mnt)
        .arg(pkg)
        .status()?;
    if !st.success() {
        let _ = fs::remove_dir(&mnt);
        return Err(InstallError::Unpack("hdiutil attach failed".into()));
    }
    let copied = match find_app(&mnt) {
        Some(app) => {
            let dest = out.join(app.file_name().unwrap_or_default());
            copy_tree(&app, &dest).map_err(|e| InstallError::Unpack(format!("copying the app from the dmg: {e}")))
        }
        None => Err(InstallError::Unpack("no .app in the dmg".into())),
    };
    let detached = Command::new("/usr/bin/hdiutil").arg("detach").arg(&mnt).status().map(|s| s.success()).unwrap_or(false);
    if !detached {
        let _ = Command::new("/usr/bin/hdiutil").args(["detach", "-force"]).arg(&mnt).status();
    }
    let _ = fs::remove_dir(&mnt);
    copied
}

#[cfg(not(target_os = "macos"))]
fn extract_dmg(_pkg: &Path, _out: &Path) -> Result<(), InstallError> {
    Err(InstallError::Unpack("dmg packages are only used on macOS".into()))
}

/// The file an update replaces and relaunches.
///
/// Inside a running AppImage, `current_exe` is the executable in the read-only mount (`$APPDIR`), which disappears
/// when the process exits. The AppImage runtime puts the path of the .AppImage file itself in `$APPIMAGE`; that is the
/// file to swap and to start again. Anywhere else this is `current_exe`.
pub fn install_exe(current_exe: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(p) = std::env::var_os("APPIMAGE") {
        let p = PathBuf::from(p);
        if p.is_absolute() && p.is_file() {
            return p;
        }
    }
    current_exe.to_path_buf()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `integrity.wr` is only checked when the package ships one (client copies do not have to). It holds the hex SHA-256 of the
/// binary.
fn check_integrity(exe: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let Some(dir) = exe.parent() else { return Ok(()) };
    let sidecar = dir.join("integrity.wr");
    let Ok(text) = fs::read_to_string(&sidecar) else { return Ok(()) };
    let want = text.trim().to_ascii_lowercase();
    let got = sha256_hex(bytes);
    if want == got { Ok(()) } else { Err(InstallError::Integrity) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Staged {
    pub version: String,
    /// Path of the staged install target relative to `staged/<version>/`.
    pub rel: String,
}

pub fn read_staged(l: &Layout) -> Option<Staged> {
    let v: serde_json::Value = serde_json::from_str(&fs::read_to_string(l.staged_json()).ok()?).ok()?;
    Some(Staged { version: v.get("version")?.as_str()?.to_string(), rel: v.get("rel")?.as_str()?.to_string() })
}

fn write_json(path: &Path, v: &serde_json::Value) -> io::Result<()> {
    let tmp = sibling(path, ".tmp");
    fs::write(&tmp, v.to_string())?;
    fs::rename(tmp, path)
}

/// Whether a macOS bundle must be ad-hoc signed before staging: only when its existing signature does not verify.
/// Re-signing a Developer ID signed and notarized bundle ad hoc would throw that signature away.
pub fn needs_adhoc_signature(existing_signature_verifies: bool) -> bool {
    !existing_signature_verifies
}

/// Build the staged copy: unpack, verify, codesign (macOS), then record it. The running install is not touched.
pub fn stage(pkg: &Path, version: &Version, l: &Layout) -> Result<Staged, InstallError> {
    let root = l.staged_root();
    let ver = version.to_string();
    let tmp = root.join(format!("{ver}.tmp"));
    remove_any(&tmp);
    let (target, exe) = unpack(pkg, &tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&exe, fs::Permissions::from_mode(0o755));
    }
    let new = fs::read(&exe)?;
    // integrity sidecar (codesign comes last on macOS because it seals the bundle).
    if let Err(e) = check_integrity(&exe, &new) {
        remove_any(&tmp);
        return Err(e);
    }
    #[cfg(target_os = "macos")]
    {
        // Keep a signature that already verifies (Developer ID, notarized). Ad-hoc sign only an unsigned or broken bundle.
        let verified = Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(&target).status()?.success();
        if needs_adhoc_signature(verified) {
            let st = Command::new("/usr/bin/codesign").args(["--force", "--deep", "-s", "-"]).arg(&target).status()?;
            if !st.success() {
                remove_any(&tmp);
                return Err(InstallError::Codesign("codesign failed".into()));
            }
        }
        let ok = Command::new("/usr/bin/codesign").args(["--verify", "--deep"]).arg(&target).status()?.success();
        if !ok {
            remove_any(&tmp);
            return Err(InstallError::Codesign("verify failed".into()));
        }
    }
    // 5: stage. Older staged versions go away; the package can be deleted by the caller.
    let final_dir = root.join(&ver);
    remove_any(&final_dir);
    if let Ok(rd) = fs::read_dir(&root) {
        for e in rd.flatten() {
            if e.path() != tmp {
                remove_any(&e.path());
            }
        }
    }
    fs::rename(&tmp, &final_dir)?;
    let rel = target.strip_prefix(&tmp).unwrap_or(&target).to_string_lossy().replace('\\', "/");
    let s = Staged { version: ver.clone(), rel };
    write_json(&l.staged_json(), &serde_json::json!({ "version": s.version, "rel": s.rel }))?;
    Ok(s)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    Nothing,
    Swapped { from: String, to: String },
    /// The swap failed and the old install is intact.
    Failed,
}

fn clear_staged(l: &Layout) {
    let _ = fs::remove_file(l.staged_json());
    remove_any(&l.staged_root());
}

/// The `sounds/` folder that belongs to an install target: next to the executable on Windows and Linux. A macOS
/// bundle carries its sounds inside itself (`Contents/MacOS/sounds`), so swapping the bundle swaps them too.
fn sounds_beside(target: &Path) -> Option<PathBuf> {
    if target
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("app") || e.eq_ignore_ascii_case("appimage"))
    {
        return None;
    }
    target.parent().map(|d| d.join("sounds"))
}

/// What happened to `sounds/` during a swap, so a rollback can put it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SoundsSwap {
    /// The package had no `sounds/`: the installed one was left alone.
    Untouched,
    /// The old `sounds/` is now `sounds.prev`.
    Replaced,
    /// There was no `sounds/` before; the new one is simply removed on rollback.
    Added,
}

/// Put the staged `sounds/` (if the package has one) next to the install target, keeping the old one as `sounds.prev`.
fn swap_sounds(staged_target: &Path, target: &Path) -> io::Result<SoundsSwap> {
    let (Some(src), Some(dst)) = (sounds_beside(staged_target), sounds_beside(target)) else { return Ok(SoundsSwap::Untouched) };
    if !src.is_dir() {
        return Ok(SoundsSwap::Untouched);
    }
    let (new, prev) = (sibling(&dst, ".new"), sibling(&dst, ".prev"));
    remove_any(&new);
    copy_tree(&src, &new)?;
    remove_any(&prev);
    let had_old = dst.exists();
    if had_old {
        if let Err(e) = fs::rename(&dst, &prev) {
            remove_any(&new);
            return Err(e);
        }
    }
    if let Err(e) = fs::rename(&new, &dst) {
        if had_old {
            let _ = fs::rename(&prev, &dst);
        }
        remove_any(&new);
        return Err(e);
    }
    Ok(if had_old { SoundsSwap::Replaced } else { SoundsSwap::Added })
}

/// Undo `swap_sounds`.
fn restore_sounds(target: &Path, how: SoundsSwap) {
    let Some(dst) = sounds_beside(target) else { return };
    let prev = sibling(&dst, ".prev");
    match how {
        SoundsSwap::Untouched => {}
        SoundsSwap::Added => remove_any(&dst),
        SoundsSwap::Replaced => {
            if prev.exists() {
                remove_any(&dst);
                let _ = fs::rename(&prev, &dst);
            }
        }
    }
}

fn sounds_state_path(l: &Layout) -> PathBuf {
    l.dir.join("sounds-swap.json")
}

fn record_sounds_swap(l: &Layout, how: SoundsSwap) {
    let text = match how {
        SoundsSwap::Untouched => "untouched",
        SoundsSwap::Replaced => "replaced",
        SoundsSwap::Added => "added",
    };
    let _ = write_json(&sounds_state_path(l), &serde_json::json!({ "sounds": text }));
}

fn read_sounds_swap(l: &Layout) -> SoundsSwap {
    let text = fs::read_to_string(sounds_state_path(l)).ok();
    match text.as_deref().and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok()).and_then(|v| v.get("sounds")?.as_str().map(str::to_string)).as_deref() {
        Some("replaced") => SoundsSwap::Replaced,
        Some("added") => SoundsSwap::Added,
        _ => SoundsSwap::Untouched,
    }
}

/// At the very start of a launch: swap in a staged newer version. `now` is epoch seconds.
pub fn apply(l: &Layout, running_exe: &Path, current: &Version, now: i64) -> Applied {
    let Some(s) = read_staged(l) else { return Applied::Nothing };
    let Some(staged_v) = Version::parse(&s.version) else {
        clear_staged(l);
        return Applied::Nothing;
    };
    if !staged_v.is_newer_than(current) {
        clear_staged(l);
        return Applied::Nothing;
    }
    let src = l.staged_root().join(&s.version).join(&s.rel);
    if !src.exists() {
        clear_staged(l);
        return Applied::Nothing;
    }
    let target = install_target(running_exe);
    let (new, prev) = (sibling(&target, ".new"), sibling(&target, ".prev"));
    remove_any(&new);
    if copy_tree(&src, &new).is_err() {
        remove_any(&new);
        return Applied::Failed;
    }
    remove_any(&prev);
    if fs::rename(&target, &prev).is_err() {
        remove_any(&new);
        return Applied::Failed;
    }
    if fs::rename(&new, &target).is_err() {
        let _ = fs::rename(&prev, &target);
        remove_any(&new);
        return Applied::Failed;
    }
    // The package's sounds/ (with cities/) goes next to the new binary; the old folder stays as sounds.prev until the
    // new version has started, so a rollback puts both back.
    let sounds = match swap_sounds(&src, &target) {
        Ok(how) => how,
        Err(e) => {
            eprintln!("[update] could not replace sounds/: {e}; restoring the previous version");
            let bad = sibling(&target, ".bad");
            remove_any(&bad);
            if fs::rename(&target, &bad).is_ok() && fs::rename(&prev, &target).is_ok() {
                remove_any(&bad);
            } else {
                let _ = fs::rename(&bad, &target);
            }
            clear_staged(l);
            return Applied::Failed;
        }
    };
    record_sounds_swap(l, sounds);
    let from = current.to_string();
    // Without boot.json the new version would count as confirmed and never be watched, so a failed write undoes the swap.
    if let Err(e) = write_json(
        &l.boot_json(),
        &serde_json::json!({ "from": from, "to": s.version, "attempts": 0, "started": now }),
    ) {
        eprintln!("[update] could not write {}: {e}; restoring the previous version", l.boot_json().display());
        let bad = sibling(&target, ".bad");
        remove_any(&bad);
        if fs::rename(&target, &bad).is_ok() {
            if fs::rename(&prev, &target).is_err() {
                let _ = fs::rename(&bad, &target);
            } else {
                remove_any(&bad);
            }
        }
        restore_sounds(&target, sounds);
        let _ = fs::remove_file(l.boot_json());
        clear_staged(l);
        return Applied::Failed;
    }
    clear_staged(l);
    Applied::Swapped { from, to: s.version }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Boot {
    Normal,
    /// First start of a freshly swapped version: confirm within `WATCHDOG_S` or the next start rolls back.
    Watch,
    /// The previous start never confirmed; the old version is back in place and must be re-launched.
    RolledBack,
    /// A rollback was needed and impossible.
    Stuck,
}

fn read_boot(l: &Layout) -> Option<serde_json::Value> {
    serde_json::from_str(&fs::read_to_string(l.boot_json()).ok()?).ok()
}

/// Call right after `apply`, before opening the window.
pub fn boot_check(l: &Layout, running_exe: &Path, current: &Version) -> Boot {
    let target = install_target(running_exe);
    remove_any(&sibling(&target, ".bad"));
    let Some(b) = read_boot(l) else { return Boot::Normal };
    let to = b.get("to").and_then(|x| x.as_str()).unwrap_or("");
    if to != current.to_string() {
        // We are the old version (after a rollback, or a stale file).
        let _ = fs::remove_file(l.boot_json());
        return Boot::Normal;
    }
    let attempts = b.get("attempts").and_then(|x| x.as_i64()).unwrap_or(0);
    if attempts >= 1 {
        return match rollback(l, running_exe) {
            Ok(()) => Boot::RolledBack,
            Err(_) => {
                let _ = fs::remove_file(l.boot_json());
                Boot::Stuck
            }
        };
    }
    let mut b = b;
    b["attempts"] = serde_json::json!(attempts + 1);
    let _ = write_json(&l.boot_json(), &b);
    Boot::Watch
}

/// The version a fresh swap is waiting to confirm, if any.
pub fn unconfirmed_version(l: &Layout) -> Option<String> {
    read_boot(l)?.get("to")?.as_str().map(str::to_string)
}

/// Start the freshly swapped version and watch it from here (the old code, still known good). It must remove `boot.json`
/// (the main window is up) within `WATCHDOG_S`. If it exits or hangs before that, the previous version is put back and
/// started instead. Returns the version that was rolled back, or `None` if the new one confirmed.
pub fn supervise(
    l: &Layout,
    exe: &Path,
    args: &[std::ffi::OsString],
    env: &[(&str, String)],
    window: std::time::Duration,
) -> io::Result<Option<String>> {
    let to = unconfirmed_version(l);
    let mut c = Command::new(exe);
    c.args(args).env("WARROOM_SUPERVISED", "1");
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.spawn()?;
    let t0 = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(150));
        let confirmed = !l.boot_json().exists();
        let exited = child.try_wait().ok().flatten().is_some();
        if confirmed {
            return Ok(None);
        }
        if exited || t0.elapsed() >= window {
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
            return match rollback(l, exe) {
                Ok(()) => Ok(to),
                Err(_) => Ok(None),
            };
        }
    }
}

/// The new version reached its main window: keep it.
pub fn confirm(l: &Layout) {
    let _ = fs::remove_file(l.boot_json());
}

/// Put `.prev` back. The new install is kept as `.bad` until the next start, then deleted.
pub fn rollback(l: &Layout, running_exe: &Path) -> Result<(), InstallError> {
    let target = install_target(running_exe);
    let (prev, bad) = (sibling(&target, ".prev"), sibling(&target, ".bad"));
    if !prev.exists() {
        return Err(InstallError::NoPrevious);
    }
    remove_any(&bad);
    fs::rename(&target, &bad)?;
    if let Err(e) = fs::rename(&prev, &target) {
        let _ = fs::rename(&bad, &target);
        return Err(e.into());
    }
    restore_sounds(&target, read_sounds_swap(l));
    let _ = fs::remove_file(sounds_state_path(l));
    let _ = fs::remove_file(l.boot_json());
    Ok(())
}

/// Start the (possibly new) executable again with the same arguments. The caller then exits.
pub fn relaunch(exe: &Path, args: &[std::ffi::OsString], env: &[(&str, String)]) -> io::Result<()> {
    let mut c = Command::new(exe);
    c.args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wr-inst-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }
    fn stage_fake(l: &Layout, ver: &str, body: &[u8]) {
        let dir = l.staged_root().join(ver);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("warroom"), body).unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version": ver, "rel": "warroom"})).unwrap();
    }

    #[test]
    fn swap_keeps_the_previous_and_watches_the_first_start() {
        let d = tmp("swap");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        let l = Layout::new(d.join("updates"));
        stage_fake(&l, "1.2.0", b"new");
        assert_eq!(apply(&l, &exe, &v("1.1.0"), 100), Applied::Swapped { from: "1.1.0".into(), to: "1.2.0".into() });
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(d.join("warroom.prev")).unwrap(), b"old");
        assert!(read_staged(&l).is_none());
        assert_eq!(boot_check(&l, &exe, &v("1.2.0")), Boot::Watch);
        confirm(&l);
        assert_eq!(boot_check(&l, &exe, &v("1.2.0")), Boot::Normal);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rollback_when_the_new_version_never_confirms() {
        let d = tmp("rb");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        let l = Layout::new(d.join("updates"));
        stage_fake(&l, "1.2.0", b"new-broken");
        apply(&l, &exe, &v("1.1.0"), 100);
        assert_eq!(boot_check(&l, &exe, &v("1.2.0")), Boot::Watch);
        // killed before the window: the next start of the new version rolls back
        assert_eq!(boot_check(&l, &exe, &v("1.2.0")), Boot::RolledBack);
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert_eq!(boot_check(&l, &exe, &v("1.1.0")), Boot::Normal);
        assert!(!d.join("warroom.bad").exists());
        assert!(fs::read_to_string(l.boot_json()).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_dies_on_start_is_rolled_back_by_the_supervisor() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("sup");
        let exe = d.join("warroom");
        let l = Layout::new(d.join("updates"));
        // the previous version: any file
        fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
        // the staged one dies at once, before confirming
        let dir = l.staged_root().join("1.2.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("warroom"), b"#!/bin/sh\nexit 3\n").unwrap();
        fs::set_permissions(dir.join("warroom"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version": "1.2.0", "rel": "warroom"})).unwrap();
        assert!(matches!(apply(&l, &exe, &v("1.1.0"), 1), Applied::Swapped { .. }));
        let r = supervise(&l, &exe, &[], &[], std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(r.as_deref(), Some("1.2.0"));
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\nexit 0\n", "the previous version is back");
        assert!(!l.boot_json().exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_hangs_without_a_window_is_killed_and_rolled_back() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("sup-hang");
        let exe = d.join("warroom");
        let l = Layout::new(d.join("updates"));
        fs::write(&exe, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let dir = l.staged_root().join("1.2.0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("warroom"), b"#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(dir.join("warroom"), fs::Permissions::from_mode(0o755)).unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version": "1.2.0", "rel": "warroom"})).unwrap();
        apply(&l, &exe, &v("1.1.0"), 1);
        let t = std::time::Instant::now();
        let r = supervise(&l, &exe, &[], &[], std::time::Duration::from_millis(700)).unwrap();
        assert_eq!(r.as_deref(), Some("1.2.0"));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\nexit 0\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_confirms_is_left_running() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("sup-ok");
        let exe = d.join("warroom");
        let l = Layout::new(d.join("updates"));
        fs::write(&exe, b"old").unwrap();
        let dir = l.staged_root().join("1.2.0");
        fs::create_dir_all(&dir).unwrap();
        // the new version "shows its window" by removing the marker, then keeps running
        let script = format!("#!/bin/sh\nrm -f '{}'\nsleep 2\n", l.boot_json().display());
        fs::write(dir.join("warroom"), script).unwrap();
        fs::set_permissions(dir.join("warroom"), fs::Permissions::from_mode(0o755)).unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version": "1.2.0", "rel": "warroom"})).unwrap();
        apply(&l, &exe, &v("1.1.0"), 1);
        assert_eq!(supervise(&l, &exe, &[], &[], std::time::Duration::from_secs(5)).unwrap(), None);
        assert!(fs::read_to_string(&exe).unwrap().contains("sleep 2"), "the new one stays");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn nothing_staged_or_not_newer_changes_nothing() {
        let d = tmp("none");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        let l = Layout::new(d.join("updates"));
        assert_eq!(apply(&l, &exe, &v("1.1.0"), 1), Applied::Nothing);
        stage_fake(&l, "1.1.0", b"same");
        assert_eq!(apply(&l, &exe, &v("1.1.0"), 1), Applied::Nothing);
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert!(read_staged(&l).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_bundle_that_already_verifies_is_not_resigned() {
        assert!(!needs_adhoc_signature(true), "a verified Developer ID signature is kept");
        assert!(needs_adhoc_signature(false), "an unsigned or broken bundle is signed ad hoc");
    }

    #[test]
    fn a_failed_boot_json_write_restores_the_previous_version() {
        let d = tmp("bootfail");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        let l = Layout::new(d.join("updates"));
        stage_fake(&l, "1.2.0", b"new");
        // boot.json cannot be replaced by a file while a directory sits at its path.
        fs::create_dir_all(l.boot_json()).unwrap();
        assert_eq!(apply(&l, &exe, &v("1.1.0"), 100), Applied::Failed);
        assert_eq!(fs::read(&exe).unwrap(), b"old", "the previous version is back");
        assert!(!d.join("warroom.prev").exists());
        assert!(!d.join("warroom.bad").exists());
        assert!(read_staged(&l).is_none());
        assert!(!l.boot_json().is_file());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rollback_without_a_previous_is_reported() {
        let d = tmp("noprev");
        let exe = d.join("warroom");
        fs::write(&exe, b"x").unwrap();
        assert!(matches!(rollback(&Layout::new(d.join("u")), &exe), Err(InstallError::NoPrevious)));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mac_bundles_swap_as_a_whole() {
        let d = tmp("app");
        let exe = d.join("War Room.app/Contents/MacOS/warroom");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"old").unwrap();
        assert_eq!(install_target(&exe), d.join("War Room.app"));
        let l = Layout::new(d.join("updates"));
        let dir = l.staged_root().join("2.0.0/War Room.app/Contents/MacOS");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("warroom"), b"new").unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version":"2.0.0","rel":"War Room.app"})).unwrap();
        assert!(matches!(apply(&l, &exe, &v("1.0.0"), 1), Applied::Swapped { .. }));
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(d.join("War Room.app.prev/Contents/MacOS/warroom")).unwrap(), b"old");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_appimage_is_staged_as_the_executable_and_swapped_in() {
        let d = tmp("appimage");
        let exe = d.join("WarRoom.AppImage");
        fs::write(&exe, b"old-appimage").unwrap();
        let l = Layout::new(d.join("updates"));
        let pkg = d.join("warroom-linux-x64.AppImage");
        fs::write(&pkg, b"new-appimage").unwrap();
        if cfg!(target_os = "linux") {
            let staged = stage(&pkg, &v("2.0.0"), &l).unwrap();
            assert_eq!(staged.rel, "warroom");
            assert!(matches!(apply(&l, &exe, &v("1.0.0"), 1), Applied::Swapped { .. }));
            assert_eq!(fs::read(&exe).unwrap(), b"new-appimage");
            assert_eq!(fs::read(d.join("WarRoom.AppImage.prev")).unwrap(), b"old-appimage");
        } else {
            assert!(matches!(stage(&pkg, &v("2.0.0"), &l), Err(InstallError::Unpack(_))));
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dmg_is_not_copied_in_as_an_executable_off_macos() {
        if cfg!(target_os = "macos") {
            return;
        }
        let d = tmp("dmg");
        let l = Layout::new(d.join("updates"));
        let pkg = d.join("warroom-macos-universal.dmg");
        fs::write(&pkg, b"dmg-bytes").unwrap();
        assert!(matches!(stage(&pkg, &v("2.0.0"), &l), Err(InstallError::Unpack(_))));
        assert!(read_staged(&l).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unknown_package_type_is_refused_instead_of_installed() {
        let d = tmp("unknown");
        let l = Layout::new(d.join("updates"));
        for name in ["warroom-windows-x64-portable.zip", "package.7z", "setup.msi"] {
            let pkg = d.join(name);
            fs::write(&pkg, b"whatever").unwrap();
            // .zip on Unix is unpacked by unzip/ditto and fails there; on Windows it is refused outright.
            assert!(matches!(stage(&pkg, &v("2.0.0"), &l), Err(InstallError::Unpack(_) | InstallError::Io(_))), "{name}");
        }
        assert!(read_staged(&l).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn install_exe_is_current_exe_outside_an_appimage() {
        let exe = PathBuf::from("/opt/warroom/warroom");
        if std::env::var_os("APPIMAGE").is_none() {
            assert_eq!(install_exe(&exe), exe);
        }
    }

    #[test]
    fn a_wrong_integrity_sidecar_is_refused() {
        let d = tmp("integ");
        let exe = d.join("warroom");
        fs::write(&exe, b"binary").unwrap();
        fs::write(d.join("integrity.wr"), "00").unwrap();
        assert!(matches!(check_integrity(&exe, b"binary"), Err(InstallError::Integrity)));
        fs::write(d.join("integrity.wr"), sha256_hex(b"binary")).unwrap();
        assert!(check_integrity(&exe, b"binary").is_ok());
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_without_write_permission_leaves_the_current_install_working() {
        let d = tmp("noperm");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        let l = Layout::new(d.join("updates"));
        let staged = l.staged_root().join("2.0.0");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("warroom"), b"new").unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version":"2.0.0","rel":"warroom"})).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        let r = apply(&l, &exe, &v("1.0.0"), 1);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r, Applied::Failed);
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        let _ = fs::remove_dir_all(&d);
    }

    fn stage_with_sounds(l: &Layout, ver: &str, body: &[u8], sound: &[u8]) {
        let dir = l.staged_root().join(ver);
        fs::create_dir_all(dir.join("sounds/cities")).unwrap();
        fs::write(dir.join("warroom"), body).unwrap();
        fs::write(dir.join("sounds/early_warning.mp3"), sound).unwrap();
        fs::write(dir.join("sounds/cities/1.mp3"), b"city").unwrap();
        write_json(&l.staged_json(), &serde_json::json!({"version": ver, "rel": "warroom"})).unwrap();
    }

    #[test]
    fn a_package_with_sounds_replaces_the_sounds_folder_and_keeps_the_old_one() {
        let d = tmp("sounds");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        fs::create_dir_all(d.join("sounds")).unwrap();
        fs::write(d.join("sounds/threat0.mp3"), b"old-threat").unwrap();
        let l = Layout::new(d.join("updates"));
        stage_with_sounds(&l, "2.0.0", b"new", b"early");
        assert!(matches!(apply(&l, &exe, &v("1.0.0"), 1), Applied::Swapped { .. }));
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(d.join("sounds/early_warning.mp3")).unwrap(), b"early");
        assert_eq!(fs::read(d.join("sounds/cities/1.mp3")).unwrap(), b"city");
        assert!(!d.join("sounds/threat0.mp3").exists(), "the old folder is replaced as a whole");
        assert_eq!(fs::read(d.join("sounds.prev/threat0.mp3")).unwrap(), b"old-threat", "kept until the new version starts");
        // The new version fails to start: both the binary and sounds/ go back.
        rollback(&l, &exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert_eq!(fs::read(d.join("sounds/threat0.mp3")).unwrap(), b"old-threat");
        assert!(!d.join("sounds/early_warning.mp3").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_package_without_sounds_leaves_the_installed_sounds_alone() {
        let d = tmp("nosounds");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        fs::create_dir_all(d.join("sounds")).unwrap();
        fs::write(d.join("sounds/threat0.mp3"), b"keep").unwrap();
        let l = Layout::new(d.join("updates"));
        stage_fake(&l, "2.0.0", b"new");
        assert!(matches!(apply(&l, &exe, &v("1.0.0"), 1), Applied::Swapped { .. }));
        assert_eq!(fs::read(d.join("sounds/threat0.mp3")).unwrap(), b"keep");
        rollback(&l, &exe).unwrap();
        assert_eq!(fs::read(d.join("sounds/threat0.mp3")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn sounds_are_added_when_there_were_none_and_removed_again_on_rollback() {
        let d = tmp("addsounds");
        let exe = d.join("warroom");
        fs::write(&exe, b"old").unwrap();
        let l = Layout::new(d.join("updates"));
        stage_with_sounds(&l, "2.0.0", b"new", b"early");
        assert!(matches!(apply(&l, &exe, &v("1.0.0"), 1), Applied::Swapped { .. }));
        assert!(d.join("sounds/early_warning.mp3").exists());
        rollback(&l, &exe).unwrap();
        assert!(!d.join("sounds").exists());
        let _ = fs::remove_dir_all(&d);
    }
    #[test]
    fn appimage_replaces_whole_file_without_touching_sibling_sounds() {
        let d = tmp("appimage-no-sounds-swap");
        let l = Layout::new(d.join("updates"));
        let appimage = d.join("warroom-linux-x64.AppImage");
        let sibling_sounds = d.join("sounds");
        fs::create_dir_all(&sibling_sounds).unwrap();
        fs::write(sibling_sounds.join("keep.txt"), b"untouched").unwrap();
        fs::write(&appimage, b"OLD-APPIMAGE").unwrap();
        assert_eq!(sounds_beside(&appimage), None);

        fs::create_dir_all(d.join("dl")).unwrap();
        let pkg = d.join("dl").join("warroom-linux-x64.AppImage");
        fs::write(&pkg, b"NEW-APPIMAGE-WITH-SOUNDS-INSIDE").unwrap();
        stage(&pkg, &Version::parse("1.1.0").unwrap(), &l).unwrap();

        let applied = apply(&l, &appimage, &Version::parse("1.0.0").unwrap(), 1_700_000_000);
        assert!(matches!(applied, Applied::Swapped { .. }), "got {applied:?}");
        assert_eq!(fs::read(&appimage).unwrap(), b"NEW-APPIMAGE-WITH-SOUNDS-INSIDE");
        assert_eq!(fs::read(d.join("warroom-linux-x64.AppImage.prev")).unwrap(), b"OLD-APPIMAGE");
        assert_eq!(fs::read(sibling_sounds.join("keep.txt")).unwrap(), b"untouched");
    }

    #[test]
    fn inno_install_dir_keeps_sounds_on_bare_exe_update_and_resolves_sounds_beside() {
        let d = tmp("inno-sounds-beside");
        let l = Layout::new(d.join("updates"));
        let install_dir = d.join("Programs").join("War Room");
        let sounds_dir = install_dir.join("sounds");
        fs::create_dir_all(&sounds_dir).unwrap();
        let exe = install_dir.join("warroom.exe");
        fs::write(&exe, b"OLD-WIN-EXE").unwrap();
        fs::write(sounds_dir.join("redalert3.mp3"), b"existing-clip").unwrap();
        assert_eq!(sounds_beside(&exe), Some(sounds_dir.clone()));

        let pkg = d.join("warroom-windows-x64.exe");
        fs::write(&pkg, b"NEW-WIN-EXE").unwrap();
        stage(&pkg, &Version::parse("1.1.0").unwrap(), &l).unwrap();

        let applied = apply(&l, &exe, &Version::parse("1.0.0").unwrap(), 1_700_000_000);
        assert!(matches!(applied, Applied::Swapped { .. }), "got {applied:?}");
        assert_eq!(fs::read(&exe).unwrap(), b"NEW-WIN-EXE");
        assert_eq!(fs::read(sounds_dir.join("redalert3.mp3")).unwrap(), b"existing-clip");
    }
}
