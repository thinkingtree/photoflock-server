//! The helper's own SQLite files in `/data` (catalog, thumbnails, access list): each made readable by the helper only,
//! and each a cache of a versioned layout, dropped and made again when its layout changes.

use rusqlite::Connection;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Opens the database at `path` (made with mode 0600, which SQLite gives its `-wal` and `-shm` files too). When its
/// `user_version` isn't `version`, `drop` runs first; then `schema` (`CREATE … IF NOT EXISTS`), in WAL mode.
pub fn open_versioned(path: &Path, version: i64, drop: &str, schema: &str) -> rusqlite::Result<Connection> {
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
    }
    let db = Connection::open(path)?;
    let found: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if found != version {
        db.execute_batch(drop)?;
        db.execute_batch(&format!("PRAGMA user_version={version}"))?;
    }
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    db.execute_batch(schema)?;
    Ok(db)
}

/// Removes a database and its `-wal` and `-shm` files, whichever exist (tests start from none).
pub fn remove(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

/// A lock that a thread which panicked holding it doesn't poison for everyone else.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
