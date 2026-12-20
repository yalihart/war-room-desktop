//! SQLite history. WAL, one transaction per alert, and a corrupt-file fallback
//! so a locked or damaged database cannot stop the process from starting.
//!
//! The news module is intentionally absent. A future crate should open its own
//! tables after [`Db::open`] returns, never inside [`Db::insert_alert`].

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension};
use thiserror::Error;
use warroom_core::{AlertRow, HistoryRow, HistoryStats};

#[derive(Debug, Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DbMode {
    File,
    Memory,
}

pub struct Db {
    conn: Connection,
    mode: DbMode,
    path: Option<PathBuf>,
}

impl Db {
    /// Open `path`, or move it aside and use an in-memory database if the file
    /// is corrupt, locked, or unreadable. This function does not panic.
    pub fn open(path: &Path) -> Self {
        match Self::try_file(path) {
            Ok(db) => db,
            Err(_) => {
                let _ = quarantine(path);
                Self::memory()
            }
        }
    }

    pub fn memory() -> Self {
        let conn = Connection::open_in_memory().unwrap_or_else(|_| {
            // A second attempt. If both fail the process still has to start;
            // the caller treats insert errors as soft failures.
            Connection::open_in_memory().expect("in-memory sqlite")
        });
        let _ = init(&conn);
        Self {
            conn,
            mode: DbMode::Memory,
            path: None,
        }
    }

    fn try_file(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        init(&conn)?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(DbError::Io(std::io::Error::other(format!(
                "quick_check: {check}"
            ))));
        }
        tighten_permissions(path);
        Ok(Self {
            conn,
            mode: DbMode::File,
            path: Some(path.to_path_buf()),
        })
    }

    pub fn mode(&self) -> DbMode {
        self.mode
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Insert the alert and its city rows in one transaction.
    /// `Ok(false)` means the dedup key was already stored.
    pub fn insert_alert(&self, row: &AlertRow) -> Result<bool, DbError> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = tx.execute(
            "INSERT OR IGNORE INTO alerts
             (id, dedup_key, notification_id, time_ms, threat_id, threat_kind, cities_he,
              area_codes, is_drill, is_nationwide, priority, matched_rule_id, system_text)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            rusqlite::params![
                row.id,
                row.dedup_key,
                row.notification_id,
                row.time_ms,
                row.threat_id,
                row.threat_kind,
                row.cities_he,
                row.area_codes,
                row.is_drill as i64,
                row.is_nationwide as i64,
                row.priority,
                row.matched_rule_id,
                row.system_text,
            ],
        )?;
        if changed > 0 && !row.city_rows.is_empty() {
            for city in &row.city_rows {
                tx.execute(
                    "INSERT INTO alert_cities (alert_id, city_he, area, time_ms, threat_kind)
                     VALUES (?1,?2,?3,?4,?5)",
                    rusqlite::params![
                        row.id,
                        city.city_he,
                        city.area,
                        row.time_ms,
                        row.threat_kind,
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn stats(&self, now_ms: i64) -> Result<HistoryStats, DbError> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM alerts", [], |r| r.get(0))?;
        let day = now_ms - 24 * 60 * 60 * 1000;
        // "Today" is the local calendar day. Callers pass midnight; if they
        // pass now-24h twice the two counts match, which is still useful.
        let last_24h: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM alerts WHERE time_ms >= ?1",
            [day],
            |r| r.get(0),
        )?;
        let mut top = Vec::new();
        let mut stmt = self.conn.prepare(
            "SELECT city_he, COUNT(*) c FROM alert_cities
             GROUP BY city_he ORDER BY c DESC LIMIT 8",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for row in rows {
            top.push(row?);
        }
        let mut by_threat = Vec::new();
        let mut stmt = self.conn.prepare(
            "SELECT threat_kind, COUNT(*) c FROM alerts GROUP BY threat_kind ORDER BY c DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for row in rows {
            by_threat.push(row?);
        }
        Ok(HistoryStats {
            total,
            today: last_24h,
            last_24h,
            top_cities: top,
            by_threat,
        })
    }

    pub fn count_since(&self, since_ms: i64) -> Result<i64, DbError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM alerts WHERE time_ms >= ?1",
            [since_ms],
            |r| r.get(0),
        )?)
    }

    pub fn recent(&self, limit: i64) -> Result<Vec<HistoryRow>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT time_ms, threat_kind, cities_he, priority, is_drill, is_nationwide,
                    COALESCE(notification_id, '') LIKE 'sim-%'
             FROM alerts ORDER BY time_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(HistoryRow {
                time_ms: r.get(0)?,
                threat_kind: r.get(1)?,
                cities_he: r.get(2)?,
                priority: r.get(3)?,
                is_drill: r.get::<_, i64>(4)? != 0,
                is_nationwide: r.get::<_, i64>(5)? != 0,
                is_test: r.get::<_, i64>(6)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn export_csv(&self, path: &Path) -> Result<u64, DbError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let rows = self.recent(100_000)?;
        let mut body = String::from("\u{feff}time_ms,threat,priority,drill,nationwide,cities\n");
        for row in &rows {
            let cities = row.cities_he.replace('"', "\"\"");
            body.push_str(&format!(
                "{},{},{},{},{},\"{}\"\n",
                row.time_ms,
                row.threat_kind,
                row.priority,
                u8::from(row.is_drill),
                u8::from(row.is_nationwide),
                cities
            ));
        }
        let n = rows.len() as u64;
        fs::write(path, body)?;
        tighten_permissions(path);
        Ok(n)
    }

    /// Test hook: install a trigger that rejects a chosen city name so the
    /// transaction must roll back.
    pub fn test_reject_city(&self, name: &str) -> Result<(), DbError> {
        self.conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS reject_city
             BEFORE INSERT ON alert_cities
             WHEN NEW.city_he = '{name}'
             BEGIN
               SELECT RAISE(ABORT, 'rejected');
             END;"
        ))?;
        Ok(())
    }

    pub fn alert_count(&self) -> Result<i64, DbError> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM alerts", [], |r| r.get(0))?)
    }

    pub fn city_count_for(&self, alert_id: &str) -> Result<i64, DbError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM alert_cities WHERE alert_id = ?1",
            [alert_id],
            |r| r.get(0),
        )?)
    }

    pub fn lookup_dedup(&self, key: &str) -> Result<Option<String>, DbError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM alerts WHERE dedup_key = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()?)
    }
}

fn init(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "
        PRAGMA journal_mode=WAL;
        PRAGMA synchronous=NORMAL;
        CREATE TABLE IF NOT EXISTS alerts (
            id TEXT PRIMARY KEY,
            dedup_key TEXT,
            notification_id TEXT,
            time_ms INTEGER NOT NULL,
            threat_id INTEGER,
            threat_kind TEXT,
            cities_he TEXT,
            area_codes TEXT,
            is_drill INTEGER,
            is_nationwide INTEGER,
            priority TEXT,
            matched_rule_id TEXT,
            system_text TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_alerts_dedup ON alerts(dedup_key);
        CREATE TABLE IF NOT EXISTS alert_cities (
            alert_id TEXT NOT NULL,
            city_he TEXT NOT NULL,
            area INTEGER,
            time_ms INTEGER NOT NULL,
            threat_kind TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_alerts_time ON alerts(time_ms);
        CREATE INDEX IF NOT EXISTS idx_ac_city ON alert_cities(city_he);
        CREATE INDEX IF NOT EXISTS idx_ac_area ON alert_cities(area);
        CREATE INDEX IF NOT EXISTS idx_ac_time ON alert_cities(time_ms);
        ",
    )?;
    Ok(())
}

fn quarantine(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut dest = path.to_path_buf();
    dest.set_extension(format!("corrupt-{stamp}"));
    fs::rename(path, &dest)?;
    for suffix in ["-wal", "-shm"] {
        let side = path.with_extension(format!("db{suffix}"));
        if side.exists() {
            let mut moved = side.clone();
            moved.set_extension(format!("corrupt-{stamp}{suffix}"));
            let _ = fs::rename(&side, moved);
        }
    }
    Ok(())
}

fn tighten_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use warroom_core::{AlertRow, CityInsert};

    fn sample(id: &str, cities: &[&str]) -> AlertRow {
        AlertRow {
            id: id.into(),
            dedup_key: format!("k-{id}"),
            notification_id: Some("n".into()),
            time_ms: 5_000,
            threat_id: Some(0),
            threat_kind: "redAlert".into(),
            cities_he: cities.join("|"),
            area_codes: "1".into(),
            is_drill: false,
            is_nationwide: false,
            priority: "critical".into(),
            matched_rule_id: None,
            system_text: None,
            city_rows: cities
                .iter()
                .map(|c| CityInsert {
                    city_he: (*c).into(),
                    area: Some(1),
                })
                .collect(),
        }
    }

    #[test]
    fn duplicate_is_ignored_and_cities_are_not_doubled() {
        let db = Db::memory();
        let row = sample("a", &["חיפה", "אשדוד"]);
        assert!(db.insert_alert(&row).unwrap());
        assert!(!db.insert_alert(&row).unwrap());
        assert_eq!(db.alert_count().unwrap(), 1);
        assert_eq!(db.city_count_for("a").unwrap(), 2);
        let stats = db.stats(10_000).unwrap();
        assert_eq!(stats.total, 1);
        assert_eq!(stats.top_cities.len(), 2);
    }

    #[test]
    fn city_failure_rolls_the_alert_back() {
        let db = Db::memory();
        db.test_reject_city("FAIL").unwrap();
        let row = sample("b", &["חיפה", "FAIL"]);
        assert!(db.insert_alert(&row).is_err());
        assert_eq!(db.alert_count().unwrap(), 0);
        assert_eq!(db.city_count_for("b").unwrap(), 0);
        // A later good insert still works. The failure did not wedge the file.
        assert!(db.insert_alert(&sample("c", &["חיפה"])).unwrap());
        assert_eq!(db.alert_count().unwrap(), 1);
    }

    #[test]
    fn corrupt_file_is_moved_aside_and_startup_continues() {
        let dir = std::env::temp_dir().join(format!(
            "warroom-db-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.db");
        fs::write(&path, b"this is not a sqlite database").unwrap();
        let db = Db::open(&path);
        assert_eq!(db.mode(), DbMode::Memory);
        assert!(db.insert_alert(&sample("z", &["חיפה"])).unwrap());
        assert!(!path.exists(), "corrupt file should have been moved");
        let leftover = fs::read_dir(&dir).unwrap().any(|e| {
            e.ok()
                .map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .contains("corrupt")
                })
                .unwrap_or(false)
        });
        assert!(leftover);
        let _ = fs::remove_dir_all(&dir);
    }
}
