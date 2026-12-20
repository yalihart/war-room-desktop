//! Things an operations room asks of the program beyond the alerts themselves: moving the rules to another
//! computer, starting with the computer, a daily self-test, and a shift log of alerts and how fast they were
//! acknowledged. The deciding parts are pure and tested; nothing here is on the alert path.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use warroom_core::{tr, Lang, PriorityRule};

// ------------------------------------------------------------------ rules: export / import

/// The folder rules files are exported to and imported from (`<data>/transfer`).
pub fn transfer_dir(data: &Path) -> PathBuf {
    data.join("transfer")
}

/// Write the rules to `<data>/transfer/warroom-rules-<stamp>.json` and return the file.
pub fn export_rules(data: &Path, rules: &[PriorityRule], stamp: &str) -> std::io::Result<PathBuf> {
    let path = transfer_dir(data).join(format!("warroom-rules-{stamp}.json"));
    crate::safety::write_atomic(&path, &serde_json::to_vec_pretty(rules).unwrap_or_default())?;
    Ok(path)
}

/// The newest `.json` file in the transfer folder (what Import reads).
pub fn newest_import(data: &Path) -> Option<PathBuf> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(transfer_dir(data))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    files.sort();
    files.pop().map(|(_, p)| p)
}

/// The rules in a file, strictly: a list (or `{"rules": [...]}`) in which every entry is a rule. Anything else is
/// an error, so a wrong file never replaces the rules with the starter set.
pub fn read_rules_file(bytes: &[u8]) -> Result<Vec<PriorityRule>, String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "not a rules file".to_string())?;
    let list = v.as_array().or_else(|| v.get("rules").and_then(|r| r.as_array())).ok_or("not a rules file")?;
    let rules: Vec<PriorityRule> = list.iter().filter_map(PriorityRule::from_value).collect();
    if rules.is_empty() || rules.len() != list.len() {
        return Err("not a rules file".into());
    }
    let mut rules = rules;
    warroom_core::ensure_nationwide_first(&mut rules);
    Ok(rules)
}

// ------------------------------------------------------------------ start with the computer

/// What makes the program start when the user signs in, per system.
#[derive(Debug, PartialEq)]
pub enum Autostart {
    /// Windows: a value under HKCU\...\Run.
    RunKey { name: &'static str, command: String },
    /// macOS (a LaunchAgent) and Linux (an XDG autostart entry): a file.
    File { path: PathBuf, content: String },
}

/// `os` is `std::env::consts::OS`. The program is started with `--minimized` when `minimized`.
pub fn autostart_plan(os: &str, exe: &Path, home: &Path, minimized: bool) -> Option<Autostart> {
    let exe_s = exe.display().to_string();
    let arg = if minimized { " --minimized" } else { "" };
    match os {
        "windows" => Some(Autostart::RunKey { name: "WarRoom", command: format!("\"{exe_s}\"{arg}") }),
        "macos" => Some(Autostart::File {
            path: home.join("Library/LaunchAgents/com.warroom.desktop.plist"),
            content: format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>com.warroom.desktop</string>\n<key>ProgramArguments</key><array><string>{exe_s}</string>{}</array>\n<key>RunAtLoad</key><true/>\n</dict></plist>\n",
                if minimized { "<string>--minimized</string>" } else { "" }
            ),
        }),
        "linux" => Some(Autostart::File {
            path: home.join(".config/autostart/warroom.desktop"),
            content: format!("[Desktop Entry]\nType=Application\nName=War Room\nExec=\"{exe_s}\"{arg}\nX-GNOME-Autostart-enabled=true\n"),
        }),
        _ => None,
    }
}

/// Turn starting with the computer on or off. Errors are returned as text for Settings to show.
pub fn set_autostart(on: bool, minimized: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    match autostart_plan(std::env::consts::OS, &exe, &home, minimized) {
        Some(Autostart::RunKey { name, command }) => {
            let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
            let mut cmd = std::process::Command::new("reg");
            if on {
                cmd.args(["add", key, "/v", name, "/t", "REG_SZ", "/d", &command, "/f"]);
            } else {
                cmd.args(["delete", key, "/v", name, "/f"]);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // no console window
            }
            let out = cmd.output().map_err(|e| e.to_string())?;
            // deleting a value that is not there is fine
            if out.status.success() || !on { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_string()) }
        }
        Some(Autostart::File { path, content }) => {
            if on {
                crate::safety::write_atomic(&path, content.as_bytes()).map_err(|e| e.to_string())
            } else {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                    _ => Ok(()),
                }
            }
        }
        None => Err("not supported on this system".into()),
    }
}

// ------------------------------------------------------------------ the daily self-test

/// What the self-test looked at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SelfTest {
    pub feed_connected: bool,
    /// Something arrived from the feed in the last minute.
    pub feed_heard: bool,
    pub sound_device: bool,
    pub sound_file: bool,
    pub rules_on: usize,
    pub muted: bool,
}

impl SelfTest {
    /// The problems, as lines of plain text (none: everything works).
    pub fn problems(&self, lang: Lang) -> Vec<String> {
        let mut p = Vec::new();
        if !self.feed_connected {
            p.push(tr(lang, "selftest.no_feed"));
        } else if !self.feed_heard {
            p.push(tr(lang, "selftest.feed_quiet"));
        }
        if !self.sound_device {
            p.push(tr(lang, "selftest.no_device"));
        }
        if !self.sound_file {
            p.push(tr(lang, "selftest.no_sound_file"));
        }
        if self.rules_on == 0 {
            p.push(tr(lang, "selftest.no_rules"));
        }
        if self.muted {
            p.push(tr(lang, "selftest.muted"));
        }
        p
    }

    /// One line for Settings: "Self-test 08:00: all working" / "Self-test 08:00: 2 problems:...".
    pub fn line(&self, lang: Lang, hm: &str) -> String {
        let p = self.problems(lang);
        if p.is_empty() {
            tr(lang, "selftest.ok").replace("{t}", hm)
        } else {
            tr(lang, "selftest.bad").replace("{t}", hm).replace("{what}", &p.join(" \u{b7} "))
        }
    }
}

/// Whether the daily self-test runs now: at `hour` (0..=23; negative = off), once per day. `last_day` is the day
/// number (days since the epoch, local) it last ran on.
pub fn self_test_due(hour: i8, now_hour: u32, today: i64, last_day: i64) -> bool {
    hour >= 0 && now_hour == hour as u32 && today != last_day
}

// ------------------------------------------------------------------ the shift log

/// When each alert that is waiting for an acknowledgement arrived (id -> unix ms).
static WAITING: Mutex<Vec<(String, i64)>> = Mutex::new(Vec::new());

fn csv(s: &str) -> String {
    if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

/// One line of the shift log. `ack_s` is the seconds from the alert to its acknowledgement (ack rows only).
pub fn shift_row(time: &str, event: &str, id: &str, threat: &str, priority: &str, places: &str, ack_s: Option<i64>) -> String {
    format!("{},{},{},{},{},{},{}\n", csv(time), event, csv(id), csv(threat), priority, csv(places), ack_s.map(|s| s.to_string()).unwrap_or_default())
}

pub const SHIFT_HEADER: &str = "time,event,alert_id,threat,priority,places,seconds_to_acknowledge\n";

/// `<data>/logs/shift-YYYY-MM.csv` for the month of `ms`.
pub fn shift_file(log_dir: &Path, ms: i64) -> PathBuf {
    let month = chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m").to_string()).unwrap_or_default();
    log_dir.join(format!("shift-{month}.csv"))
}

fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

fn append(log_dir: &Path, ms: i64, row: &str) {
    let _ = std::fs::create_dir_all(log_dir);
    let path = shift_file(log_dir, ms);
    let new = !path.exists();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        if new {
            let _ = f.write_all(SHIFT_HEADER.as_bytes());
        }
        let _ = f.write_all(row.as_bytes());
    }
}

/// An alert that opened a card: written to the shift log, and remembered until it is acknowledged.
pub fn shift_alert(log_dir: &Path, id: &str, ms: i64, threat: &str, priority: &str, places: &str) {
    append(log_dir, ms, &shift_row(&stamp(ms), "alert", id, threat, priority, places, None));
    if let Ok(mut w) = WAITING.lock() {
        w.retain(|(_, t)| ms - *t < 6 * 3_600_000);
        w.push((id.to_string(), ms));
    }
}

/// These alerts were acknowledged at `ms`: one row each, with how long it took.
pub fn shift_ack(log_dir: &Path, ids: &[String], ms: i64) {
    let Ok(mut w) = WAITING.lock() else { return };
    for id in ids {
        if let Some(i) = w.iter().position(|(x, _)| x == id) {
            let (_, at) = w.remove(i);
            append(log_dir, ms, &shift_row(&stamp(ms), "acknowledged", id, "", "", "", Some((ms - at) / 1000)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("warroom-ops-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rules_go_to_a_file_and_come_back_and_a_wrong_file_is_refused() {
        let d = dir("rules");
        let mut rules = warroom_core::seed_rules();
        rules[1].name = "Control room".into();
        rules[1].city_ids = vec![5, 9];
        let path = export_rules(&d, &rules, "2026-11-30-0900").unwrap();
        assert_eq!(newest_import(&d), Some(path.clone()));
        let back = read_rules_file(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back.len(), rules.len());
        assert_eq!(back[0].id, warroom_core::NATIONWIDE_RULE_ID);
        assert!(back.iter().any(|r| r.name == "Control room" && r.city_ids == [5, 9]));
        // not rules: refused, never replaced by the starter rules
        for bad in [&b"not json"[..], b"{}", b"[]", br#"[{"name":"no id"}]"#, br#"{"lang":"he"}"#] {
            assert!(read_rules_file(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn starting_with_the_computer_is_a_run_key_a_launch_agent_or_an_autostart_entry() {
        let exe = Path::new("/opt/War Room/warroom");
        let home = Path::new("/home/op");
        assert_eq!(autostart_plan("windows", Path::new(r"C:\Apps\War Room\warroom.exe"), home, true), Some(Autostart::RunKey { name: "WarRoom", command: "\"C:\\Apps\\War Room\\warroom.exe\" --minimized".into() }));
        let Some(Autostart::File { path, content }) = autostart_plan("linux", exe, home, false) else { panic!() };
        assert_eq!(path, home.join(".config/autostart/warroom.desktop"));
        assert!(content.contains("Exec=\"/opt/War Room/warroom\"\n") && content.starts_with("[Desktop Entry]"));
        let Some(Autostart::File { path, content }) = autostart_plan("macos", exe, home, true) else { panic!() };
        assert!(path.ends_with("Library/LaunchAgents/com.warroom.desktop.plist"));
        assert!(content.contains("<string>/opt/War Room/warroom</string><string>--minimized</string>") && content.contains("RunAtLoad"));
        assert_eq!(autostart_plan("plan9", exe, home, false), None);
    }

    #[test]
    fn the_self_test_names_each_problem_and_runs_once_a_day_at_its_hour() {
        let good = SelfTest { feed_connected: true, feed_heard: true, sound_device: true, sound_file: true, rules_on: 2, muted: false };
        assert!(good.problems(Lang::En).is_empty());
        assert_eq!(good.line(Lang::En, "08:00"), "Self-test 08:00: everything works");
        let bad = SelfTest { feed_connected: false, sound_device: false, muted: true, ..good };
        assert_eq!(bad.problems(Lang::En).len(), 3);
        assert!(bad.line(Lang::En, "08:00").starts_with("Self-test 08:00: "));
        assert!(bad.line(Lang::En, "08:00").contains("no sound device"));
        let quiet = SelfTest { feed_heard: false, ..good };
        assert_eq!(quiet.problems(Lang::En).len(), 1);
        assert!(self_test_due(8, 8, 100, 99));
        assert!(!self_test_due(8, 8, 100, 100), "once a day");
        assert!(!self_test_due(8, 9, 100, 99));
        assert!(!self_test_due(-1, 8, 100, 99), "off");
    }

    #[test]
    fn the_shift_log_has_a_row_per_alert_and_per_acknowledgement_with_the_seconds_it_took() {
        let d = dir("shift");
        let t = 1_800_000_000_000;
        shift_alert(&d, "a-1", t, "Rockets and missiles", "critical", "Tel Aviv, \"Holon\"");
        shift_ack(&d, &["a-1".into(), "unknown".into()], t + 42_000);
        shift_ack(&d, &["a-1".into()], t + 50_000);
        let text = std::fs::read_to_string(shift_file(&d, t)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0], SHIFT_HEADER.trim_end());
        assert!(lines[1].ends_with(",alert,a-1,Rockets and missiles,critical,\"Tel Aviv, \"\"Holon\"\"\","), "{}", lines[1]);
        assert!(lines[2].ends_with(",acknowledged,a-1,,,,42"), "{}", lines[2]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
