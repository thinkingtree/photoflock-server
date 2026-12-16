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

impl Catalog {
    /// The catalog for reading only, from another thread (the API): it never changes the file, even one of another
    /// layout (which reads as empty until the helper has made it its own).
    pub fn open_reader(path: &Path) -> rusqlite::Result<Catalog> {
        let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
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
             CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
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
    pub fn page(&self, after: &str, limit: usize) -> rusqlite::Result<Vec<(String, Option<Known>)>> {
        let mut statement = self.db.prepare_cached(&format!("SELECT {COLUMNS} FROM files WHERE path>?1 AND reader=?2 ORDER BY path LIMIT ?3"))?;
        let rows = statement.query_map(params![after, READER_VERSION, limit as i64], raw)?;
        rows.map(|row| row.map(|raw| (raw.0.clone(), known(raw)))).collect()
    }

    /// Changes when a pass changes what's listed (the pass that last did).
    pub fn generation(&self) -> i64 {
        self.state("generation").ok().flatten().and_then(|g| g.parse().ok()).unwrap_or(0)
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

    pub fn count(&self) -> rusqlite::Result<i64> {
        self.db.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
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
