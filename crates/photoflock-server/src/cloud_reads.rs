//! Photos read through the library's cloud storage (Dropbox's API) rather than from a folder on the NAS: those the
//! library's mirror doesn't hold (not synced yet, or its copy differs) and those of folders with no copy on the NAS at
//! all (Camera Uploads). Each is downloaded once, read and hashed as a file on the NAS is, and what was read is kept
//! in `/data/cloud.sqlite` by the cloud's content hash: a photo moved or renamed in the cloud is never downloaded
//! again, and one the mirror catches up with is read from the mirror from then on.
//!
//! Downloads are limited per pass (`--dropbox-read-gb`), newest photos first, so a large backlog is worked through
//! over several passes without saturating the NAS's connection.

use crate::scan::read_whole;
use crate::status::{Phase, Status};
use flock_format::hashes::{hex, ContentHashes};
use flock_format::json::Json;
use flock_media::MediaFacts;
use flock_store::{CloudFile, CloudFolder, Download, Store};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const SCHEMA_VERSION: i64 = 1;
/// A read no listing has wanted for this long is forgotten.
const FORGET_AFTER: i64 = 30 * 24 * 60 * 60;
/// A file that couldn't be read waits this long before it's downloaded again.
const RETRY_FAILED_AFTER: i64 = 24 * 60 * 60;

pub struct CloudReads {
    db: Connection,
}

/// What was read of a file through the cloud.
#[derive(Debug, Clone)]
pub struct CloudRead {
    pub hashes: ContentHashes,
    pub facts: MediaFacts,
    /// Read by the current reader. An older reader's facts still stand until the file is read again (as the budget
    /// allows), so a new reader never empties a layer for passes on end.
    pub current: bool,
}

impl CloudReads {
    pub fn open(path: &Path) -> rusqlite::Result<CloudReads> {
        let db = crate::db::open_versioned(
            path,
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS reads; DROP TABLE IF EXISTS failed;",
            "CREATE TABLE IF NOT EXISTS reads(
                 content_hash TEXT PRIMARY KEY, sha256 BLOB NOT NULL, dropbox BLOB NOT NULL, facts TEXT NOT NULL,
                 reader INTEGER NOT NULL, used INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS failed(content_hash TEXT PRIMARY KEY, at INTEGER NOT NULL);",
        )?;
        Ok(CloudReads { db })
    }

    /// What was read of the file with this content hash; marks it wanted `now`.
    pub fn get(&self, content_hash: &str, now: i64) -> Option<CloudRead> {
        let row: Option<(Vec<u8>, Vec<u8>, String, i64)> = self
            .db
            .query_row("SELECT sha256, dropbox, facts, reader FROM reads WHERE content_hash = ?1", params![content_hash], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .ok()
            .flatten();
        let (sha256, dropbox, facts, reader) = row?;
        let _ = self.db.execute("UPDATE reads SET used = ?2 WHERE content_hash = ?1", params![content_hash, now]);
        Some(CloudRead {
            hashes: ContentHashes { sha256: sha256.try_into().ok()?, dropbox: dropbox.try_into().ok()? },
            facts: MediaFacts::from_json(&Json::parse(facts.as_bytes()).ok()?),
            current: reader == crate::catalog::READER_VERSION,
        })
    }

    fn record(&self, content_hash: &str, hashes: &ContentHashes, facts: &MediaFacts, now: i64) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO reads(content_hash, sha256, dropbox, facts, reader, used) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![content_hash, hashes.sha256.to_vec(), hashes.dropbox.to_vec(), facts.to_json().to_compact(), crate::catalog::READER_VERSION, now],
        )?;
        self.db.execute("DELETE FROM failed WHERE content_hash = ?1", params![content_hash])?;
        Ok(())
    }

    fn failed_recently(&self, content_hash: &str, now: i64) -> bool {
        self.db
            .query_row("SELECT at FROM failed WHERE content_hash = ?1", params![content_hash], |r| r.get::<_, i64>(0))
            .optional()
            .ok()
            .flatten()
            .is_some_and(|at| now - at < RETRY_FAILED_AFTER)
    }

    fn record_failure(&self, content_hash: &str, now: i64) {
        let _ = self.db.execute("INSERT OR REPLACE INTO failed(content_hash, at) VALUES (?1, ?2)", params![content_hash, now]);
    }

    /// Forgets reads nothing has wanted for a month.
    pub fn forget_unused(&self, now: i64) {
        let _ = self.db.execute("DELETE FROM reads WHERE used < ?1", params![now - FORGET_AFTER]);
        let _ = self.db.execute("DELETE FROM failed WHERE at < ?1", params![now - FORGET_AFTER]);
    }
}

/// What one folder's downloads did this pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub read: usize,
    pub bytes: u64,
    /// Wanted, and left for a later pass (the pass's budget spent, or a recent failure).
    pub left: usize,
    pub problems: Vec<String>,
}

/// What's told of each file read, with the file it was downloaded to, while that's there.
pub type Downloaded<'a> = &'a dyn Fn(&CloudFile, &Path, &ContentHashes, &MediaFacts);

/// Downloads and reads what's `wanted` of `folder` (files the cloud lists with no current read of their content),
/// newest first, each content once, while `budget` (bytes, shared by every folder this pass) lasts: a file larger than
/// what's left waits, unless nothing was downloaded yet this pass (so one larger than a whole pass's budget is read in
/// time). `scratch` is the file downloads go through; it's removed after.
#[allow(clippy::too_many_arguments)]
pub fn fetch(
    store: &dyn Store,
    folder: CloudFolder,
    name: &str,
    wanted: &[CloudFile],
    reads: &CloudReads,
    scratch: &Path,
    budget: &mut Budget,
    now: i64,
    status: &Status,
    stop: &AtomicBool,
    is_allowed: &dyn Fn() -> bool,
    downloaded: Option<Downloaded>,
) -> Fetched {
    let mut fetched = Fetched::default();
    let mut queue: Vec<(&CloudFile, &str, u64)> =
        wanted.iter().filter_map(|f| Some((f, f.content_hash.as_deref()?, f.size?.max(0) as u64))).collect();
    queue.sort_by(|a, b| b.0.modified.cmp(&a.0.modified).then_with(|| a.0.path.cmp(&b.0.path)));
    // Copies of one photo are downloaded once.
    let mut seen = HashSet::new();
    queue.retain(|(_, hash, _)| seen.insert(*hash));
    if queue.is_empty() {
        return fetched;
    }
    // What this pass will download, for the page: the queue as far as the budget goes.
    let mut planned = *budget;
    let plan: Vec<bool> =
        queue.iter().map(|(_, hash, size)| !reads.failed_recently(hash, now) && planned.allows(*size) && planned.spend(*size)).collect();
    if !plan.contains(&true) {
        // Nothing downloads this pass (no budget left, or every one waiting after a failure).
        fetched.left = queue.len();
        return fetched;
    }
    let served = match folder {
        CloudFolder::Library => Some(flock_protocol::Folder::Library),
        // Only what's served as an Inbox has its thumbnails made here.
        CloudFolder::Other(_) => downloaded.map(|_| flock_protocol::Folder::Inbox),
    };
    status.begin_folder(&format!("{name} from Dropbox"), served);
    status.phase(Phase::Reading);
    status.progress(|p| {
        p.listed = queue.len();
        p.to_read = plan.iter().filter(|&&p| p).count();
        p.to_read_bytes = queue.iter().zip(&plan).filter(|(_, &p)| p).map(|((_, _, size), _)| size).sum();
        p.reading_since = Some(Instant::now());
    });
    for ((file, hash, size), planned) in queue.into_iter().zip(plan) {
        // Asked each time: this can go on for hours.
        if !planned || stop.load(Ordering::SeqCst) || !is_allowed() {
            fetched.left += 1;
            continue;
        }
        budget.spend(size);
        match download_and_read(store, folder, &file.path, size, scratch, stop) {
            Ok(Some((hashes, facts, bytes))) if hex(&hashes.dropbox) == hash => {
                let _ = reads.record(hash, &hashes, &facts, now);
                if let Some(downloaded) = downloaded.filter(|_| is_allowed()) {
                    downloaded(file, scratch, &hashes, &facts);
                }
                fetched.read += 1;
                fetched.bytes += bytes;
                status.progress(|p| {
                    p.read += 1;
                    p.read_bytes += bytes;
                });
            }
            // Gone: the next listing says what's there.
            Ok(None) => fetched.left += 1,
            // Not the bytes listed (changed since, or still being written): waits like a failure. Changed, it's
            // listed with another hash next pass, which isn't waiting.
            Ok(Some(_)) => {
                reads.record_failure(hash, now);
                fetched.left += 1;
            }
            Err(_) if stop.load(Ordering::SeqCst) => fetched.left += 1,
            Err(problem) => {
                reads.record_failure(hash, now);
                fetched.problems.push(format!("{name}/{}: {problem}", file.path));
                fetched.left += 1;
            }
        }
    }
    let _ = std::fs::remove_file(scratch);
    fetched
}

/// One file through `scratch` (made afresh, readable only by the helper): what was read of it, or nil when it's gone.
fn download_and_read(
    store: &dyn Store,
    folder: CloudFolder,
    path: &str,
    size: u64,
    scratch: &Path,
    stop: &AtomicBool,
) -> Result<Option<(ContentHashes, MediaFacts, u64)>, String> {
    let _ = std::fs::remove_file(scratch);
    let mut file = crate::private_options().read(true).write(true).create_new(true).open(scratch).map_err(|e| e.to_string())?;
    if !store.cloud_download(folder, path, Download { file: &file, size, stop }).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    read_whole(&mut file, stop).map(Some)
}

/// How many bytes a pass may still download.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    total: u64,
    left: u64,
}

impl Budget {
    pub fn new(bytes: u64) -> Budget {
        Budget { total: bytes, left: bytes }
    }

    /// A file of `size` fits what's left, or nothing was spent yet (so a file larger than a pass's budget is read).
    fn allows(&self, size: u64) -> bool {
        self.total > 0 && (size <= self.left || self.left == self.total)
    }

    /// Takes `size` from what's left; true, for chaining.
    fn spend(&mut self, size: u64) -> bool {
        self.left = self.left.saturating_sub(size);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_kept_by_content_hash_and_failures_wait_a_day() {
        let path = std::env::temp_dir().join(format!("cloud-reads-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let reads = CloudReads::open(&path).unwrap();
        let hashes = flock_format::hashes::ContentHasher::of(b"photo");
        let hash = hex(&hashes.dropbox);
        assert!(reads.get(&hash, 100).is_none());
        reads.record(&hash, &hashes, &MediaFacts::default(), 100).unwrap();
        let read = reads.get(&hash, 200).unwrap();
        assert!(read.current && read.hashes == hashes);
        // An older reader's read still stands, marked for reading again.
        reads.db.execute("UPDATE reads SET reader = reader - 1", []).unwrap();
        assert!(!reads.get(&hash, 300).unwrap().current);

        reads.record_failure("other", 1_000);
        assert!(reads.failed_recently("other", 1_000 + RETRY_FAILED_AFTER - 1));
        assert!(!reads.failed_recently("other", 1_000 + RETRY_FAILED_AFTER));
        // Unwanted for a month: forgotten.
        reads.forget_unused(300 + FORGET_AFTER + 1);
        assert!(reads.get(&hash, 0).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_budget_lets_one_large_file_through_and_then_only_what_fits() {
        let mut budget = Budget::new(100);
        assert!(budget.allows(500), "nothing spent yet");
        budget.spend(500);
        assert!(!budget.allows(1));
        let mut budget = Budget::new(100);
        budget.spend(60);
        assert!(budget.allows(40) && !budget.allows(41));
        assert!(!Budget::new(0).allows(0), "no budget: no downloads");
    }
}
