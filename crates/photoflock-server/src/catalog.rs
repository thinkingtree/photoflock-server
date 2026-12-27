//! The helper's own catalog in `/data`: what it read of each file, so a rerun reads and hashes only files whose size,
//! modification time or inode changed.

use flock_format::hashes::ContentHashes;
use flock_media::MediaFacts;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

/// Bump to read every file again (a reader that learned a new field).
pub const READER_VERSION: i64 = 2;

/// The tables' layout; another drops the catalog.
const SCHEMA_VERSION: i64 = 2;

pub struct Catalog {
    db: Connection,
}

/// A file as the catalog last saw it.
#[derive(Clone, Debug)]
pub struct Known {
    pub path: String,
    pub size: i64,
    pub modified_ns: i64,
    pub inode: i64,
    /// A RAW's sidecar as it was read (`name|size|modified_ns`), empty without one: a change to it reads the RAW again.
    pub sidecar: String,
    pub hashes: ContentHashes,
    pub facts: MediaFacts,
}

/// The columns `raw` reads.
const COLUMNS: &str = "path, size, modified_ns, inode, sidecar, sha256, dropbox, facts";
/// The same, qualified, for a query joining `cloud_stamps`.
const FILES_COLUMNS: &str = "files.path, files.size, files.modified_ns, files.inode, files.sidecar, files.sha256, files.dropbox, files.facts";
/// A file's cloud stamp, when the last pairing found its bytes, as read here, in the cloud's listing.
const PAIRED_JOIN: &str = "LEFT JOIN cloud_stamps ON cloud_stamps.path=files.path AND cloud_stamps.sha256=files.sha256";

type Raw = (String, i64, i64, i64, String, Vec<u8>, Vec<u8>, String);

fn raw(row: &rusqlite::Row) -> rusqlite::Result<Raw> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?))
}

/// A row as a `Known`; nil for one that doesn't read (it's read again).
fn known((path, size, modified_ns, inode, sidecar, sha256, dropbox, facts): Raw) -> Option<Known> {
    Some(Known {
        path,
        size,
        modified_ns,
        inode,
        sidecar,
        hashes: ContentHashes { sha256: sha256.try_into().ok()?, dropbox: dropbox.try_into().ok()? },
        facts: MediaFacts::from_json(&flock_format::json::Json::parse(facts.as_bytes()).ok()?),
    })
}

/// `state` keys for `Catalog::ready`.
const TRIED_STATE: &str = "tried";
const PROBLEM_STATE: &str = "problem";

impl Catalog {
    /// The catalog for reading only, from another thread (the API): it never changes the file, even one of another
    /// layout (which reads as empty until the helper has made it its own).
    pub fn open_reader(path: &Path) -> rusqlite::Result<Catalog> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(crate::db::TEMP_IN_MEMORY)?;
        Ok(Catalog { db })
    }

    pub fn open(path: &Path) -> rusqlite::Result<Catalog> {
        // The catalog is the helper's own cache: one from an older build is dropped and the files read again.
        let db = crate::db::open_versioned(
            path,
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS files; DROP TABLE IF EXISTS state;",
            "CREATE TABLE IF NOT EXISTS files(
                 path TEXT PRIMARY KEY, size INTEGER NOT NULL, modified_ns INTEGER NOT NULL, inode INTEGER NOT NULL,
                 sidecar TEXT NOT NULL, sha256 BLOB NOT NULL, dropbox BLOB NOT NULL, facts TEXT NOT NULL, reader INTEGER NOT NULL,
                 pass INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS cloud_stamps(path TEXT PRIMARY KEY, sha256 BLOB NOT NULL, modified INTEGER NOT NULL);",
        )?;
        // A mirror's catalog from before `ready` was kept: stamps are only ever kept by a pass that paired it through.
        db.execute(&format!("INSERT OR IGNORE INTO state(key,value) SELECT '{TRIED_STATE}','1' WHERE EXISTS(SELECT 1 FROM cloud_stamps)"), [])?;
        Ok(Catalog { db })
    }

    /// The file's entry when the catalog's still describes it.
    pub fn current(&self, path: &str, size: i64, modified_ns: i64, inode: i64, sidecar: &str) -> rusqlite::Result<Option<Known>> {
        Ok(self.previous(path)?.filter(|k| k.size == size && k.modified_ns == modified_ns && k.inode == inode && k.sidecar == sidecar))
    }

    /// What was last read of the file, whatever it is now: kept for a file that can't be read this pass, so a read
    /// failure never reads as the photo deleted.
    pub fn previous(&self, path: &str) -> rusqlite::Result<Option<Known>> {
        self.db
            .query_row(&format!("SELECT {COLUMNS} FROM files WHERE path=?1 AND reader=?2"), params![path, READER_VERSION], raw)
            .optional()
            .map(|found| found.and_then(known))
    }

    /// Up to `limit` files after `after` in path order (by UTF-8 bytes), for the API's listing: each path, and what
    /// was read of it (nil for a row that doesn't read, which the next pass reads again).
    ///
    /// With `paired_only` (a mirror of a cloud library), only the files the last pass paired with the cloud's listing,
    /// each with the cloud's modification time (`set_cloud_stamps`): the mirror's other files aren't the library's.
    pub fn page(&self, after: &str, limit: usize, paired_only: bool) -> rusqlite::Result<Vec<(String, Option<Known>)>> {
        let mut statement = self.db.prepare_cached(&format!(
            "SELECT {FILES_COLUMNS}, cloud_stamps.modified FROM files {PAIRED_JOIN}
             WHERE files.path>?1 AND reader=?2 AND (?4=0 OR cloud_stamps.modified IS NOT NULL) ORDER BY files.path LIMIT ?3"
        ))?;
        let rows =
            statement.query_map(params![after, READER_VERSION, limit as i64, paired_only], |row| Ok((raw(row)?, row.get::<_, Option<i64>>(8)?)))?;
        rows.map(|row| {
            row.map(|(raw, stamp)| {
                let path = raw.0.clone();
                let known = known(raw).map(|mut known| {
                    if let Some(stamp) = stamp.filter(|_| paired_only) {
                        known.modified_ns = stamp.saturating_mul(1_000_000_000);
                    }
                    known
                });
                (path, known)
            })
        })
        .collect()
    }

    /// Whether the last pass paired `path`, as the catalog holds it, with the cloud's listing (`set_cloud_stamps`).
    pub fn is_paired(&self, path: &str) -> rusqlite::Result<bool> {
        self.db
            .query_row("SELECT 1 FROM files JOIN cloud_stamps USING(path, sha256) WHERE path=?1", params![path], |_| Ok(()))
            .optional()
            .map(|found| found.is_some())
    }

    /// Records what a pass paired with the cloud's listing: each path, the SHA-256 of the bytes paired (a file here
    /// holding other bytes isn't the library's), and the cloud's modification time (seconds), in place of the last
    /// pass's; moves the generation on to `pass` when that changed what's listed.
    pub fn set_cloud_stamps(&self, stamps: &[(String, [u8; 32], i64)], pass: i64) -> rusqlite::Result<()> {
        self.db.execute_batch(
            "BEGIN; CREATE TEMP TABLE IF NOT EXISTS new_stamps(path TEXT PRIMARY KEY, sha256 BLOB NOT NULL, modified INTEGER NOT NULL);
             DELETE FROM new_stamps;",
        )?;
        let outcome = (|| {
            {
                let mut insert = self.db.prepare_cached("INSERT OR REPLACE INTO new_stamps(path, sha256, modified) VALUES(?1, ?2, ?3)")?;
                for (path, sha256, modified) in stamps {
                    insert.execute(params![path, sha256.as_slice(), modified])?;
                }
            }
            let changed: i64 = self.db.query_row(
                "SELECT (SELECT COUNT(*) FROM (SELECT * FROM new_stamps EXCEPT SELECT * FROM cloud_stamps))
                      + (SELECT COUNT(*) FROM (SELECT * FROM cloud_stamps EXCEPT SELECT * FROM new_stamps))",
                [],
                |r| r.get(0),
            )?;
            if changed > 0 {
                self.db.execute_batch("DELETE FROM cloud_stamps; INSERT INTO cloud_stamps SELECT path, sha256, modified FROM new_stamps;")?;
                self.set_state("generation", Some(&pass.to_string()))?;
            }
            self.db.execute_batch("DELETE FROM new_stamps")
        })();
        match outcome {
            Ok(()) => self.db.execute_batch("COMMIT"),
            Err(e) => {
                let _ = self.db.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Whether `found` holds for the path, size, modification time and inode of any file the last pass paired with the
    /// cloud's listing, read by any build.
    pub fn any_paired(&self, found: impl Fn(&str, i64, i64, i64) -> bool) -> rusqlite::Result<bool> {
        let mut statement = self.db.prepare("SELECT path, size, modified_ns, inode FROM files JOIN cloud_stamps USING(path, sha256)")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if found(&row.get::<_, String>(0)?, row.get(1)?, row.get(2)?, row.get(3)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Changes when a pass changes what's listed (the pass that last did).
    pub fn generation(&self) -> i64 {
        self.state("generation").ok().flatten().and_then(|g| g.parse().ok()).unwrap_or(0)
    }

    /// The SHA-256 of every file listed.
    pub fn digests(&self) -> rusqlite::Result<Vec<[u8; 32]>> {
        let mut statement = self.db.prepare_cached("SELECT DISTINCT sha256 FROM files")?;
        let rows = statement.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.into_iter().filter_map(|b| b.try_into().ok()).collect())
    }

    pub fn begin(&self) -> rusqlite::Result<()> {
        self.db.execute_batch("BEGIN")
    }
    pub fn commit(&self) -> rusqlite::Result<()> {
        self.db.execute_batch("COMMIT")
    }
    /// Commits what's been recorded and goes on in a new transaction, so a pass stopped part way keeps what it read.
    pub fn checkpoint(&self) -> rusqlite::Result<()> {
        self.db.execute_batch("COMMIT; BEGIN")
    }

    /// The files listed (with `paired_only`, those paired with the cloud's listing, as `page` lists them).
    pub fn count(&self, paired_only: bool) -> rusqlite::Result<i64> {
        let sql = if paired_only { "SELECT COUNT(*) FROM files JOIN cloud_stamps USING(path, sha256)" } else { "SELECT COUNT(*) FROM files" };
        self.db.query_row(sql, [], |r| r.get(0))
    }

    pub fn record(&self, file: &Known, pass: i64) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO files(path,size,modified_ns,inode,sidecar,sha256,dropbox,facts,reader,pass) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                file.path,
                file.size,
                file.modified_ns,
                file.inode,
                file.sidecar,
                file.hashes.sha256.as_slice(),
                file.hashes.dropbox.as_slice(),
                file.facts.to_json().to_compact(),
                READER_VERSION,
                pass
            ],
        )?;
        Ok(())
    }

    pub fn touch(&self, path: &str, pass: i64) -> rusqlite::Result<()> {
        self.db.execute("UPDATE files SET pass=?2 WHERE path=?1", params![path, pass])?;
        Ok(())
    }

    /// Forgets files a complete pass didn't see.
    pub fn forget_unseen(&self, pass: i64) -> rusqlite::Result<usize> {
        self.db.execute("DELETE FROM files WHERE pass<>?1", params![pass])
    }

    /// Whether a pass has been through the folder since the helper started keeping it (`ServedFolder.ready`): until
    /// then its listing may be empty or partial because the helper hasn't got to it yet.
    pub fn ready(&self) -> bool {
        self.state(TRIED_STATE).ok().flatten().is_some()
    }

    /// Why the last pass through the folder couldn't make its listing whole (`ServedFolder.problem`).
    pub fn problem(&self) -> Option<String> {
        self.state(PROBLEM_STATE).ok().flatten()
    }

    /// Lists nothing, as a catalog no pass has been through.
    pub fn start_over(&self) -> rusqlite::Result<()> {
        let pass = self.next_pass()?;
        self.forget_unseen(pass)?;
        self.set_state("generation", Some(&pass.to_string()))?;
        self.set_state(TRIED_STATE, None)
    }

    /// A pass got through the folder, with what kept its listing from being whole, if anything (`ready`, `problem`).
    /// Not for a pass that was stopped: it didn't get through.
    pub fn finish_pass(&self, problem: Option<&str>) -> rusqlite::Result<()> {
        self.set_state(TRIED_STATE, Some("1"))?;
        self.set_state(PROBLEM_STATE, problem)
    }

    pub fn state(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.db.query_row("SELECT value FROM state WHERE key=?1", params![key], |r| r.get(0)).optional()
    }
    pub fn set_state(&self, key: &str, value: Option<&str>) -> rusqlite::Result<()> {
        match value {
            Some(value) => self.db.execute("INSERT OR REPLACE INTO state(key,value) VALUES(?1,?2)", params![key, value])?,
            None => self.db.execute("DELETE FROM state WHERE key=?1", params![key])?,
        };
        Ok(())
    }

    pub fn next_pass(&self) -> rusqlite::Result<i64> {
        let pass = self.state("pass")?.and_then(|p| p.parse::<i64>().ok()).unwrap_or(0) + 1;
        self.set_state("pass", Some(&pass.to_string()))?;
        Ok(pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_tables_stay_in_memory() {
        let folder = std::env::temp_dir().join(format!("flock-catalog-temp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("catalog.sqlite");
        let memory = |catalog: &Catalog| catalog.db.query_row("PRAGMA temp_store", [], |r| r.get::<_, i64>(0)).unwrap() == 2;
        let catalog = Catalog::open(&path).unwrap();
        assert!(memory(&catalog));
        // A large library's stamps: more than SQLite's cache, so a file-backed temporary table would spill to disk.
        let stamps: Vec<(String, [u8; 32], i64)> = (0..50_000).map(|i| (format!("Photos/{i:06}.jpg"), [i as u8; 32], i)).collect();
        catalog.set_cloud_stamps(&stamps, 1).unwrap();
        assert!(memory(&Catalog::open_reader(&path).unwrap()));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_folder_is_ready_once_a_pass_got_through_it() {
        let folder = std::env::temp_dir().join(format!("flock-catalog-ready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("catalog.sqlite");
        let catalog = Catalog::open(&path).unwrap();
        assert!(!catalog.ready() && catalog.problem().is_none(), "no pass yet");
        catalog.finish_pass(Some("not connected to Dropbox")).unwrap();
        assert!(catalog.ready() && catalog.problem().as_deref() == Some("not connected to Dropbox"), "tried, and said why not");
        catalog.finish_pass(None).unwrap();
        assert!(catalog.ready() && catalog.problem().is_none());

        // A pass part way through when the helper stopped settles what it read: that's not a pass got through.
        catalog.set_state(TRIED_STATE, None).unwrap();
        catalog.set_state("generation", Some("3")).unwrap();
        drop(catalog);
        assert!(!Catalog::open(&path).unwrap().ready());
        // A mirror's catalog kept from before `ready`: its stamps say a pass paired it through.
        Catalog::open(&path).unwrap().set_cloud_stamps(&[("a.jpg".into(), [1; 32], 5)], 3).unwrap();
        assert!(Catalog::open(&path).unwrap().ready());
        let _ = std::fs::remove_dir_all(&folder);
    }
}
