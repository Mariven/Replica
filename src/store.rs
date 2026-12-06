//! State database. It holds:
//! - the record of each key at each location
//! - unresolved marks
//! - the journal of plans in progress
//! - archive rows
//! - settings
//! - the fingerprint of each job
//! - the pattern behind each location id
//!
//! SQLite runs in write-ahead mode. In that mode, the dashboard can read while the engine writes. Database tables follow schema version 3.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::observe::{Recorded, Hash, Snapshot};
use crate::side::Key;

/// Schema version written to the `setting` table when a database is created.
pub const SCHEMA_VERSION: u32 = 3;

/// SQL for a database at schema version 2:
/// - rename tables and columns to their current names
/// - drop the `archive_rel_at_id` index (`open` creates `archive_job_at_id` afterward)
/// - rename the `gate` settings to `read_only` settings
/// - set the schema version to 3
const UPGRADE_FROM_2: &str = "
    ALTER TABLE relation RENAME TO job;
    ALTER TABLE replica RENAME TO location;
    ALTER TABLE location RENAME COLUMN rel TO job;
    ALTER TABLE record RENAME COLUMN rel TO job;
    ALTER TABLE record RENAME COLUMN replica TO location;
    ALTER TABLE unresolved RENAME COLUMN rel TO job;
    ALTER TABLE unresolved RENAME COLUMN replica TO location;
    ALTER TABLE intent RENAME COLUMN rel TO job;
    ALTER TABLE archive RENAME COLUMN rel TO job;
    ALTER TABLE archive RENAME COLUMN replica TO location;
    DROP INDEX IF EXISTS archive_rel_at_id;
    UPDATE setting SET key = 'read_only' WHERE key = 'gate';
    UPDATE setting SET key = 'read_only.' || substr(key, 6) WHERE key LIKE 'gate.%';
    UPDATE setting SET value = '3' WHERE key = 'schema_version';
";

/// Records of a job, indexed by canonical key text and then by location id.
pub type RecordMap = BTreeMap<String, BTreeMap<String, Recorded>>;

/// Connection to the state database.
pub struct Store {
    conn: Connection,
}

/// Convert a time to milliseconds since the Unix epoch, for storage in the database.
pub fn to_epoch_ms(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// Convert stored milliseconds back to a time.
pub fn from_epoch_ms(ms: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64)
}

/// Current time in epoch milliseconds, for the `seen` and `started` columns.
fn now_ms() -> i64 {
    to_epoch_ms(SystemTime::now())
}

/// Archived revision, as listed on the history page.
pub struct ArchiveEntry {
    pub key: String,
    pub location: String,
    pub path: String,
    pub hash: Hash,
    pub size: u64,
    pub reason: String,
    pub at: SystemTime,
}

/// Result of `note_location`: a new location, an unchanged pattern, or a moved pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Noted {
    New,
    Same,
    /// Pattern stored before the move.
    Moved(String),
}

/// Journal row for a plan in progress: the job, the key, and a description of the plan.
pub struct Intent {
    pub job: String,
    pub key: Key,
    pub detail: String,
}

impl Store {
    /// Open the database at `path` and create the file, its parent directories, and the tables as needed. At schema version 2, run `UPGRADE_FROM_2` first. Other schema versions, apart from the current one, cause an error.
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let existing: Option<String> = conn.query_row("SELECT value FROM setting WHERE key='schema_version'", [], |r| r.get(0)).optional().unwrap_or(None);
        if let Some(v) = existing {
            let found: u32 = v.parse().unwrap_or(0);
            if found == 2 {
                conn.execute_batch(&format!("BEGIN IMMEDIATE; {UPGRADE_FROM_2} COMMIT;"))?;
            } else if found != SCHEMA_VERSION {
                bail!("{} uses schema version {found}. This build of replica reads schema version {SCHEMA_VERSION}. To start over, point `state` at an empty folder.", path.display());
            }
        }
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS setting (
                key     TEXT PRIMARY KEY,
                value   TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS job (
                name        TEXT PRIMARY KEY,
                fingerprint TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS location (
                job     TEXT NOT NULL,
                id      TEXT NOT NULL,
                path    TEXT NOT NULL,
                seen    INTEGER NOT NULL,
                PRIMARY KEY (job, id)
            );
            CREATE TABLE IF NOT EXISTS record (
                job     TEXT NOT NULL,
                key     TEXT NOT NULL,
                location TEXT NOT NULL,
                present INTEGER NOT NULL,
                mtime   INTEGER,
                size    INTEGER,
                hash    BLOB,
                PRIMARY KEY (job, key, location)
            );
            CREATE TABLE IF NOT EXISTS unresolved (
                job     TEXT NOT NULL,
                key     TEXT NOT NULL,
                location TEXT NOT NULL,
                reason  TEXT NOT NULL,
                PRIMARY KEY (job, key, location)
            );
            CREATE TABLE IF NOT EXISTS intent (
                job     TEXT NOT NULL,
                key     TEXT NOT NULL,
                detail  TEXT NOT NULL,
                started INTEGER NOT NULL,
                PRIMARY KEY (job, key)
            );
            CREATE TABLE IF NOT EXISTS archive (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                job     TEXT NOT NULL,
                key     TEXT NOT NULL,
                location TEXT NOT NULL,
                path    TEXT NOT NULL,
                hash    BLOB NOT NULL,
                size    INTEGER NOT NULL,
                reason  TEXT NOT NULL,
                at      INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS archive_hash ON archive (hash);
            CREATE INDEX IF NOT EXISTS archive_job_at_id ON archive (job, at, id);",
        )?;
        conn.execute("INSERT OR IGNORE INTO setting (key, value) VALUES ('schema_version', ?1)", params![SCHEMA_VERSION.to_string()])?;
        Ok(Store { conn })
    }

    /// Run `f` inside a transaction, committing on success and rolling back on error.
    pub fn transaction<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let outcome = f(self).and_then(|v| self.conn.execute_batch("COMMIT").map(|_| v).map_err(Into::into));
        if outcome.is_err() {
            // After a failed commit, the transaction is still open. Roll it back to keep later statements out of it.
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        outcome
    }

    // Settings hold small persisted values, such as the schema version and the read-only mode flags.

    /// Stored value of a setting, or None for a setting with no stored value.
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.prepare_cached("SELECT value FROM setting WHERE key=?1")?.query_row(params![key], |r| r.get(0)).optional()?)
    }

    /// Store a setting, replacing any earlier value.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.prepare_cached("INSERT INTO setting (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value=?2")?.execute(params![key, value])?;
        Ok(())
    }

    /// Setting value as a boolean, or None for a setting with no stored value.
    pub fn flag(&self, key: &str) -> Result<Option<bool>> {
        Ok(self.setting(key)?.map(|v| v == "true"))
    }

    /// Store a boolean setting as `true` or `false`.
    pub fn set_flag(&self, key: &str, value: bool) -> Result<()> {
        self.set_setting(key, if value { "true" } else { "false" })
    }

    // Jobs and locations.

    /// Stored policy fingerprint of a job.
    pub fn fingerprint(&self, job: &str) -> Result<Option<String>> {
        Ok(self.conn.prepare_cached("SELECT fingerprint FROM job WHERE name=?1")?.query_row(params![job], |r| r.get(0)).optional()?)
    }

    /// Store the policy fingerprint of a job.
    pub fn set_fingerprint(&self, job: &str, fingerprint: &str) -> Result<()> {
        self.conn.prepare_cached("INSERT INTO job (name, fingerprint) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET fingerprint=?2")?.execute(params![job, fingerprint])?;
        Ok(())
    }

    /// Store the pattern behind a location id and report whether the location is new, unchanged, or moved.
    pub fn note_location(&self, job: &str, id: &str, path: &Path) -> Result<Noted> {
        let text = path.display().to_string();
        let previous: Option<String> = self.conn.prepare_cached("SELECT path FROM location WHERE job=?1 AND id=?2")?.query_row(params![job, id], |r| r.get(0)).optional()?;
        self.conn.prepare_cached("INSERT INTO location (job, id, path, seen) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (job, id) DO UPDATE SET path=?3, seen=?4")?
            .execute(params![job, id, text, now_ms()])?;
        Ok(match previous {
            None => Noted::New,
            Some(p) if p == text => Noted::Same,
            Some(p) => Noted::Moved(p),
        })
    }

    /// True if the database already holds a pattern for this location of the job.
    pub fn location_known(&self, job: &str, id: &str) -> Result<bool> {
        let n: i64 = self.conn.prepare_cached("SELECT COUNT(*) FROM location WHERE job=?1 AND id=?2")?.query_row(params![job, id], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// Ids of the locations with records in a job.
    pub fn locations_with_records(&self, job: &str) -> Result<BTreeSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT DISTINCT location FROM record WHERE job=?1")?;
        let rows = stmt.query_map(params![job], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Drop the records, unresolved marks, and stored pattern of a location, and return the number of records dropped.
    pub fn forget_location(&self, job: &str, id: &str) -> Result<usize> {
        let n = self.conn.prepare_cached("DELETE FROM record WHERE job=?1 AND location=?2")?.execute(params![job, id])?;
        self.conn.prepare_cached("DELETE FROM unresolved WHERE job=?1 AND location=?2")?.execute(params![job, id])?;
        self.conn.prepare_cached("DELETE FROM location WHERE job=?1 AND id=?2")?.execute(params![job, id])?;
        Ok(n)
    }

    // Records.

    /// Load all the records of a job in a single query.
    pub fn records_for(&self, job: &str) -> Result<RecordMap> {
        let mut stmt = self.conn.prepare_cached("SELECT key, location, present, mtime, size, hash FROM record WHERE job=?1")?;
        let rows = stmt.query_map(params![job], |r| {
            let key: String = r.get(0)?;
            let location: String = r.get(1)?;
            let present: i64 = r.get(2)?;
            let recorded = if present == 0 {
                Recorded::Deleted
            } else {
                let hash: Vec<u8> = r.get(5)?;
                Recorded::Snapshot(Snapshot {
                    mtime: from_epoch_ms(r.get(3)?),
                    size: r.get::<_, i64>(4)? as u64,
                    hash: hash.try_into().unwrap_or([0; 32]),
                })
            };
            Ok((key, location, recorded))
        })?;
        let mut out: RecordMap = BTreeMap::new();
        for row in rows {
            let (key, location, recorded) = row?;
            out.entry(key).or_default().insert(location, recorded);
        }
        Ok(out)
    }

    /// Write the record of a key at a location. For `Recorded::None`, delete the row.
    pub fn commit_record(&self, job: &str, key: &Key, location: &str, recorded: &Recorded) -> Result<()> {
        let key = key.canonical();
        match recorded {
            Recorded::None => {
                self.conn.prepare_cached("DELETE FROM record WHERE job=?1 AND key=?2 AND location=?3")?.execute(params![job, key, location])?;
            }
            Recorded::Deleted => {
                self.conn.prepare_cached(
                    "INSERT INTO record (job, key, location, present, mtime, size, hash) VALUES (?1,?2,?3,0,NULL,NULL,NULL)
                     ON CONFLICT (job, key, location) DO UPDATE SET present=0, mtime=NULL, size=NULL, hash=NULL",
                )?.execute(params![job, key, location])?;
            }
            Recorded::Snapshot(s) => {
                self.conn.prepare_cached(
                    "INSERT INTO record (job, key, location, present, mtime, size, hash) VALUES (?1,?2,?3,1,?4,?5,?6)
                     ON CONFLICT (job, key, location) DO UPDATE SET present=1, mtime=?4, size=?5, hash=?6",
                )?.execute(params![job, key, location, to_epoch_ms(s.mtime), s.size as i64, s.hash.to_vec()])?;
            }
        }
        Ok(())
    }

    /// Drop the records and unresolved marks of a key at all locations.
    pub fn forget(&self, job: &str, key: &Key) -> Result<()> {
        let key = key.canonical();
        self.conn.prepare_cached("DELETE FROM record WHERE job=?1 AND key=?2")?.execute(params![job, key])?;
        self.conn.prepare_cached("DELETE FROM unresolved WHERE job=?1 AND key=?2")?.execute(params![job, key])?;
        Ok(())
    }

    // Unresolved marks.

    /// Keys of a job with an unresolved mark on any location.
    pub fn unresolved_for(&self, job: &str) -> Result<BTreeSet<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT DISTINCT key FROM unresolved WHERE job=?1")?;
        let rows = stmt.query_map(params![job], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Mark a key unresolved at a location, with the reason for skipping it.
    pub fn mark_unresolved(&self, job: &str, key: &Key, location: &str, reason: &str) -> Result<()> {
        self.conn.prepare_cached(
            "INSERT INTO unresolved (job, key, location, reason) VALUES (?1,?2,?3,?4) ON CONFLICT (job, key, location) DO UPDATE SET reason=?4",
        )?.execute(params![job, key.canonical(), location, reason])?;
        Ok(())
    }

    /// Remove the unresolved mark of a key at a location.
    pub fn clear_unresolved(&self, job: &str, key: &Key, location: &str) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM unresolved WHERE job=?1 AND key=?2 AND location=?3")?.execute(params![job, key.canonical(), location])?;
        Ok(())
    }

    // Journal of plans in progress, kept in the `intent` table.

    /// Record the plan for a key before the executor applies it.
    pub fn write_intent(&self, job: &str, key: &Key, detail: &str) -> Result<()> {
        self.conn.prepare_cached(
            "INSERT INTO intent (job, key, detail, started) VALUES (?1,?2,?3,?4) ON CONFLICT (job, key) DO UPDATE SET detail=?3, started=?4",
        )?.execute(params![job, key.canonical(), detail, now_ms()])?;
        Ok(())
    }

    /// Remove the journal row of a key.
    pub fn clear_intent(&self, job: &str, key: &Key) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM intent WHERE job=?1 AND key=?2")?.execute(params![job, key.canonical()])?;
        Ok(())
    }

    /// Journal rows of interrupted plans, oldest first.
    pub fn unfinished_intents(&self) -> Result<Vec<Intent>> {
        let mut stmt = self.conn.prepare("SELECT job, key, detail FROM intent ORDER BY started")?;
        let rows = stmt.query_map([], |r| Ok(Intent { job: r.get(0)?, key: Key::parse(&r.get::<_, String>(1)?), detail: r.get(2)? }))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Row counts of records and journal rows, for the dashboard.
    pub fn stats(&self) -> Result<(u64, u64)> {
        let records: i64 = self.conn.query_row("SELECT COUNT(*) FROM record", [], |r| r.get(0))?;
        let intents: i64 = self.conn.query_row("SELECT COUNT(*) FROM intent", [], |r| r.get(0))?;
        Ok((records as u64, intents as u64))
    }

    // Archive rows. Each row records the origin of an archived blob: the key, location, path, and reason. Blob contents stay in the blob store.

    /// Insert an archive row and return its id. Callers pass the id to `Blobs::evict` to exempt the row.
    pub fn archive_insert(&self, job: &str, key: &Key, location: &str, path: &Path, hash: &Hash, size: u64, reason: &str) -> Result<i64> {
        self.conn.prepare_cached(
            "INSERT INTO archive (job, key, location, path, hash, size, reason, at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        )?.execute(params![job, key.canonical(), location, path.display().to_string(), hash.to_vec(), size as i64, reason, now_ms()])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Total size of the archived blobs, counting each hash once.
    pub fn archive_unique_bytes(&self) -> Result<u64> {
        let n: i64 = self.conn.query_row("SELECT COALESCE(SUM(size),0) FROM (SELECT DISTINCT hash, size FROM archive)", [], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// Number of archive rows and the total size of their blobs, for the dashboard.
    pub fn archive_stats(&self) -> Result<(u64, u64)> {
        let rows: i64 = self.conn.query_row("SELECT COUNT(*) FROM archive", [], |r| r.get(0))?;
        Ok((rows as u64, self.archive_unique_bytes()?))
    }

    /// Job with the most archived bytes, leaving row `keep` out of the count.
    pub fn archive_largest_job(&self, keep: i64) -> Result<Option<String>> {
        Ok(self.conn.prepare_cached("SELECT job FROM archive WHERE id<>?1 GROUP BY job ORDER BY SUM(size) DESC LIMIT 1")?.query_row(params![keep], |r| r.get(0)).optional()?)
    }

    /// Id and hash of the oldest archive row of a job, skipping row `keep`.
    pub fn archive_oldest_row(&self, job: &str, keep: i64) -> Result<Option<(i64, Hash)>> {
        let row: Option<(i64, Vec<u8>)> = self.conn.prepare_cached("SELECT id, hash FROM archive WHERE job=?1 AND id<>?2 ORDER BY at ASC, id ASC LIMIT 1")?
            .query_row(params![job, keep], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(row.map(|(id, h)| (id, h.try_into().unwrap_or([0; 32]))))
    }

    /// Delete an archive row by id.
    pub fn archive_delete_row(&self, id: i64) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM archive WHERE id=?1")?.execute(params![id])?;
        Ok(())
    }

    /// Number of archive rows referring to a hash.
    pub fn archive_refcount(&self, hash: &Hash) -> Result<u64> {
        let n: i64 = self.conn.prepare_cached("SELECT COUNT(*) FROM archive WHERE hash=?1")?.query_row(params![hash.to_vec()], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// Archive rows of a job, newest first.
    pub fn archive_entries(&self, job: &str) -> Result<Vec<ArchiveEntry>> {
        let mut stmt = self.conn.prepare_cached("SELECT key, location, path, hash, size, reason, at FROM archive WHERE job=?1 ORDER BY at DESC, id DESC")?;
        let rows = stmt.query_map(params![job], |r| Ok(ArchiveEntry {
            key: Key::parse(&r.get::<_, String>(0)?).to_string(),
            location: r.get(1)?,
            path: r.get(2)?,
            hash: r.get::<_, Vec<u8>>(3)?.try_into().unwrap_or([0; 32]),
            size: r.get::<_, i64>(4)? as u64,
            reason: r.get(5)?,
            at: from_epoch_ms(r.get::<_, i64>(6)?),
        }))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Test snapshot with each byte of its hash set to `hash`.
    fn snap(hash: u8) -> Snapshot {
        Snapshot { mtime: from_epoch_ms(1_700_000_000_000), size: 3, hash: [hash; 32] }
    }

    #[test]
    fn records_round_trip_for_each_recorded_variant() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(&tmp.path().join("state.db")).unwrap();
        let key = Key::parse("path=f.txt");
        store.commit_record("r", &key, "a", &Recorded::Snapshot(snap(1))).unwrap();
        store.commit_record("r", &key, "b", &Recorded::Deleted).unwrap();
        store.commit_record("r", &key, "c", &Recorded::None).unwrap();
        let records = store.records_for("r").unwrap();
        let row = &records[&key.canonical()];
        assert_eq!(row["a"], Recorded::Snapshot(snap(1)));
        assert_eq!(row["b"], Recorded::Deleted);
        assert!(!row.contains_key("c"));
        assert_eq!(store.locations_with_records("r").unwrap(), BTreeSet::from(["a".to_string(), "b".to_string()]));
        store.forget("r", &key).unwrap();
        assert!(store.records_for("r").unwrap().is_empty());
    }

    #[test]
    fn settings_fingerprints_location_paths_and_intents() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(&tmp.path().join("state.db")).unwrap();
        assert_eq!(store.flag("read_only").unwrap(), None);
        store.set_flag("read_only", true).unwrap();
        assert_eq!(store.flag("read_only").unwrap(), Some(true));
        assert_eq!(store.fingerprint("r").unwrap(), None);
        store.set_fingerprint("r", "abc").unwrap();
        assert_eq!(store.fingerprint("r").unwrap().as_deref(), Some("abc"));
        assert_eq!(store.note_location("r", "dest", Path::new("/a")).unwrap(), Noted::New);
        assert_eq!(store.note_location("r", "dest", Path::new("/a")).unwrap(), Noted::Same);
        assert_eq!(store.note_location("r", "dest", Path::new("/b")).unwrap(), Noted::Moved("/a".into()));
        let key = Key::parse("path=f.txt");
        store.write_intent("r", &key, "write dest").unwrap();
        let stale = store.unfinished_intents().unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!((stale[0].job.as_str(), stale[0].key.clone(), stale[0].detail.as_str()), ("r", key.clone(), "write dest"));
        store.clear_intent("r", &key).unwrap();
        assert!(store.unfinished_intents().unwrap().is_empty());
        store.mark_unresolved("r", &key, "dest", "conflict").unwrap();
        assert_eq!(store.unresolved_for("r").unwrap(), BTreeSet::from([key.canonical()]));
        store.clear_unresolved("r", &key, "dest").unwrap();
        assert!(store.unresolved_for("r").unwrap().is_empty());
    }

    #[test]
    fn a_foreign_schema_version_is_refused() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL); INSERT INTO setting VALUES ('schema_version', '1');").unwrap();
        }
        let err = match Store::open(&path) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("Store::open accepted an unknown schema version"),
        };
        assert!(err.contains("schema version 1") && err.contains("version 3"), "{err}");
    }

    #[test]
    fn a_schema_2_database_opens_at_the_current_version() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE relation (name TEXT PRIMARY KEY, fingerprint TEXT NOT NULL);
                CREATE TABLE replica (rel TEXT NOT NULL, id TEXT NOT NULL, path TEXT NOT NULL, seen INTEGER NOT NULL, PRIMARY KEY (rel, id));
                CREATE TABLE record (rel TEXT NOT NULL, key TEXT NOT NULL, replica TEXT NOT NULL, present INTEGER NOT NULL, mtime INTEGER, size INTEGER, hash BLOB, PRIMARY KEY (rel, key, replica));
                CREATE TABLE unresolved (rel TEXT NOT NULL, key TEXT NOT NULL, replica TEXT NOT NULL, reason TEXT NOT NULL, PRIMARY KEY (rel, key, replica));
                CREATE TABLE intent (rel TEXT NOT NULL, key TEXT NOT NULL, detail TEXT NOT NULL, started INTEGER NOT NULL, PRIMARY KEY (rel, key));
                CREATE TABLE archive (id INTEGER PRIMARY KEY AUTOINCREMENT, rel TEXT NOT NULL, key TEXT NOT NULL, replica TEXT NOT NULL, path TEXT NOT NULL, hash BLOB NOT NULL, size INTEGER NOT NULL, reason TEXT NOT NULL, at INTEGER NOT NULL);
                CREATE INDEX archive_hash ON archive (hash);
                CREATE INDEX archive_rel_at_id ON archive (rel, at, id);
                INSERT INTO setting VALUES ('schema_version', '2'), ('gate', 'false'), ('gate.notes', 'true');
                INSERT INTO relation VALUES ('notes', 'abc');
                INSERT INTO replica VALUES ('notes', 'dest', '/d/{path...}', 1);
                INSERT INTO record VALUES ('notes', 'path=a.md', 'dest', 1, 5, 1, x'00');",
            ).unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.setting("schema_version").unwrap().as_deref(), Some("3"));
        assert_eq!(store.flag("read_only").unwrap(), Some(false));
        assert_eq!(store.flag("read_only.notes").unwrap(), Some(true));
        assert_eq!(store.flag("gate").unwrap(), None);
        assert_eq!(store.fingerprint("notes").unwrap().as_deref(), Some("abc"));
        assert!(store.location_known("notes", "dest").unwrap());
        assert_eq!(store.records_for("notes").unwrap().len(), 1);
        drop(store);
        // Store::open succeeds again on the database at version 3.
        assert!(Store::open(&path).is_ok());
    }
}
