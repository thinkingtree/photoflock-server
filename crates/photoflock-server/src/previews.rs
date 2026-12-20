//! Previews: a picture of a photo larger than its grid thumbnail and much smaller than the original, upright, for a
//! device that needs more than the grid (the Mac's face detection, a phone looking at a photo away from home). Served
//! by content (SHA-256) like thumbnails (`POST /v1/previews`), and advertised in the listing (`preview`: its long edge).
//!
//! `PHOTOFLOCK_PREVIEWS` chooses where they come from:
//! - **`reuse`** (the default): the NAS's own larger thumbnail, Synology Photos' `@eaDir/<name>/SYNOPHOTO_THUMB_XL.jpg`
//!   (1280 px), only while it's newer than the photo (the rule grid thumbnails use). Nothing new is stored: a pass
//!   records which photos have one, with its size, in `/data/previews.sqlite`, and the API reads it from `@eaDir` when
//!   asked. Synology makes its thumbnails upright by the photo's own orientation; a RAW whose XMP sidecar turns it
//!   otherwise is turned by the difference when served.
//! - **`generate`**: the helper makes previews `PHOTOFLOCK_PREVIEW_SIZE` on the long edge (2048 by default, never
//!   larger than the photo) from JPEGs and TIFF-based RAWs (`flock_media::preview`) and keeps them in
//!   `/data/previews/<2 hex digits>/<sha256>.jpg`, indexed in `previews.sqlite`. What it can't make one from (HEIC,
//!   PNG, CR3, videos, a RAW with only a small embedded JPEG) is made by the Mac's own frameworks on a Mac
//!   (`platform::picture`), and elsewhere gets the NAS's thumbnail as in `reuse`. On a Mac `generate` is the
//!   default: there's no NAS thumbnail to reuse, and a photo held out by the limit gets no preview.
//!   `PHOTOFLOCK_PREVIEW_LIMIT_GB` caps what's kept: past it, the previews used least lately (served, or made before
//!   this pass) are removed for new ones; with nothing left to remove, the rest aren't made. Either way the photo is
//!   held out (the `evicted` table): it gets the NAS's thumbnail and isn't made again until the limit is raised. A
//!   lowered limit removes what's over it as the next phase starts.
//! - **`off`**: no previews; nothing in `/data` is read or changed.
//!
//! Switching from `generate` to `reuse` keeps the previews made and serves them (better than the NAS's), makes none
//! new, and still removes those whose photo left the folder. To remove them, delete `/data/previews/`: the next pass
//! forgets them, and the API forgets any it can't find. `off` leaves them as they are.
//!
//! Files, not one SQLite: a library's previews are tens of gigabytes (about 0.5 MB each). Read from a file, one is
//! served straight from disk; in SQLite each would be a chain of overflow pages, space freed by removing them is reused
//! only within the file (giving it back needs a VACUUM, which copies the whole file), and one damaged file would lose
//! them all. The index stays small (a row a photo) and is a cache like the catalog: dropped when its layout changes.
//!
//! The previews phase runs after the grid thumbnails, at a lower priority (two threads, niced on Linux), and gives way:
//! it stops for the pass to end after `PHASE_BUDGET`, or as soon as the Inbox has changed (its pass waits for this
//! one), and the next pass goes on where it stopped.

use crate::photos::{self, Roots, WHOLE_READ_LIMIT};
use crate::status::{Phase, Status};
use crate::thumbs::{self, Wanted};
use flock_format::hashes::hex;
use flock_format::json::{Json, ObjectBuilder};
use flock_format::media_kind::MediaKind;
use flock_media::preview::{self, Input, Skip, QUALITY};
use flock_media::thumbnail;
use flock_protocol::{PreviewFacts, PreviewSource};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// Bump to decide every preview again (a better maker).
pub const MAKER_VERSION: i64 = 1;
const SCHEMA_VERSION: i64 = 3;
/// How long a photo with no preview waits before it's tried again (Synology Photos may make its thumbnail later).
const RETRY_MISSING: i64 = 24 * 60 * 60;
/// Threads making previews.
const WORKERS: usize = 2;
/// The longest a pass spends on previews before it ends; the next goes on.
pub const PHASE_BUDGET: Duration = Duration::from_secs(30 * 60);
/// The long edges `PHOTOFLOCK_PREVIEW_SIZE` may ask for.
/// (4096 keeps a batch of `PreviewsRequest::MAX` under about 50 MB.)
const EDGES: std::ops::RangeInclusive<u32> = 512..=4096;

/// Where previews come from (`PHOTOFLOCK_PREVIEWS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// The NAS's own larger thumbnails; nothing stored.
    Reuse,
    /// Made `edge` on the long edge and kept, at most `limit` bytes of them (nil: no limit).
    Generate {
        edge: u32,
        limit: Option<u64>,
    },
}

impl Mode {
    /// The mode the settings ask for: `PHOTOFLOCK_PREVIEWS` (`reuse`, the default; `generate`; `off`),
    /// `PHOTOFLOCK_PREVIEW_SIZE` and `PHOTOFLOCK_PREVIEW_LIMIT_GB` (for `generate`).
    pub fn parse(mode: Option<&str>, size: Option<&str>, limit_gb: Option<&str>) -> Result<Mode, String> {
        match mode.map(str::to_ascii_lowercase).as_deref() {
            None | Some("reuse") => Ok(Mode::Reuse),
            Some("off") => Ok(Mode::Off),
            Some("generate") => {
                let edge = match size {
                    None => preview::EDGE,
                    Some(text) => text.trim().parse::<u32>().ok().filter(|e| EDGES.contains(e)).ok_or(format!(
                        "PHOTOFLOCK_PREVIEW_SIZE {text}: pixels from {} to {}",
                        EDGES.start(),
                        EDGES.end()
                    ))?,
                };
                let limit = limit_gb
                    .map(|text| text.trim().parse::<u64>().map_err(|_| format!("PHOTOFLOCK_PREVIEW_LIMIT_GB {text}: a whole number of gigabytes")))
                    .transpose()?
                    .filter(|gb| *gb > 0)
                    .map(|gb| gb.saturating_mul(1 << 30).min(i64::MAX as u64));
                Ok(Mode::Generate { edge, limit })
            }
            Some(other) => Err(format!("PHOTOFLOCK_PREVIEWS {other}: reuse, generate or off")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Reuse => "reuse",
            Mode::Generate { .. } => "generate",
        }
    }

    /// What a decision was made under: one made under another (another edge) is made again.
    fn key(self) -> String {
        match self {
            Mode::Generate { edge, .. } => format!("generate:{edge}"),
            other => other.as_str().into(),
        }
    }
}

/// Why a photo has no preview, as the status page counts them: `flock_media::preview::Skip`'s reasons (what a
/// preview couldn't be made from) when the NAS had no thumbnail either, or one of these.
pub mod reason {
    /// `reuse`: the NAS has no thumbnail for it newer than the photo.
    pub const NO_NAS_THUMBNAIL: &str = "no-nas-thumbnail";
    /// `generate`: evicted, or the limit reached, and the NAS had no thumbnail.
    pub const LIMIT: &str = "limit";
    /// `generate`: the preview couldn't be written to `/data/previews`.
    pub const UNWRITABLE: &str = "unwritable";
}

pub struct Previews {
    db: Mutex<Connection>,
    /// Where made previews are kept (`/data/previews`).
    folder: PathBuf,
    /// The served folders, for the NAS's thumbnails.
    roots: Roots,
    pub mode: Mode,
}

/// A preview ready to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Served {
    pub jpeg: Vec<u8>,
    pub facts: PreviewFacts,
}

/// What became of one photo.
enum Outcome {
    /// Made: the preview, and the original's upright size.
    Made(preview::Preview, Option<(u32, u32)>),
    /// The NAS's thumbnail: its size once turned by `turn`.
    Nas { width: u32, height: u32, turn: u16 },
    /// None, and why.
    None(&'static str),
    /// The file isn't what the catalog read: left for the pass that reads it again.
    Changed,
}

/// What was decided for a photo: the orientation, and for the NAS's thumbnail the photo's size and modification time.
type Decided = (u16, Option<(i64, i64)>);

/// What a previews phase did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Made {
    pub made: usize,
    pub nas: usize,
    pub missing: usize,
    pub evicted: usize,
    pub forgotten: usize,
    /// Photos left for the next pass: the phase gave way (its time, the Inbox) or was stopped.
    pub left: usize,
    pub stopped: bool,
}

/// What the store holds, for the status page.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub generated: i64,
    pub nas: i64,
    pub bytes: i64,
    pub missing: Vec<(String, i64)>,
    /// Photos held out by the size limit.
    pub held_out: i64,
}

impl Summary {
    pub fn to_json(&self, mode: Mode) -> Json {
        let (edge, limit) = match mode {
            Mode::Generate { edge, limit } => (Some(edge as i64), limit.map(|l| l as i64)),
            _ => (None, None),
        };
        ObjectBuilder::new()
            .set("mode", mode.as_str())
            .maybe("edge", edge)
            .maybe("limitBytes", limit)
            .set("generated", self.generated)
            .set("nas", self.nas)
            .set("bytes", self.bytes)
            .set("heldOut", self.held_out)
            .set("missing", Json::Object(self.missing.iter().map(|(reason, n)| (reason.clone(), Json::from(*n))).collect()))
            .build()
    }
}

/// Schema 2 to 3, in place: the NAS's thumbnails are found again by the served folder as well as the path, and every
/// row before was the Archive's. Kept as a step, not a drop, since a drop would make every preview again.
fn upgrade(path: &Path) -> rusqlite::Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let db = Connection::open(path)?;
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 2 {
        db.execute_batch("BEGIN; ALTER TABLE previews ADD COLUMN folder TEXT NOT NULL DEFAULT 'archive'; PRAGMA user_version=3; COMMIT;")?;
    }
    Ok(())
}

impl Previews {
    /// The previews of the photos in `roots` under `mode`, their index at `/data/previews.sqlite` and made ones in
    /// `/data/previews`.
    pub fn open(data: &Path, roots: &Roots, mode: Mode) -> rusqlite::Result<Previews> {
        upgrade(&data.join("previews.sqlite"))?;
        let db = crate::db::open_versioned(
            &data.join("previews.sqlite"),
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS previews; DROP TABLE IF EXISTS missing; DROP TABLE IF EXISTS evicted;",
            // previews: `turn` is the orientation applied when served (the NAS's, for a sidecar's), `orientation` the
            // photo's it was decided for, `path`, `photo_size` and `photo_modified_ns` (the NAS's) where the photo is and
            // its stamp as decided, `folder` the served folder `path` is in, `used_at` when last made or served. evicted: photos a made preview was removed for,
            // or none was kept for, under `PHOTOFLOCK_PREVIEW_LIMIT_GB` (`limit_bytes`).
            "CREATE TABLE IF NOT EXISTS previews(sha256 BLOB PRIMARY KEY, source TEXT NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL,
                 original_width INTEGER, original_height INTEGER, orientation INTEGER NOT NULL, turn INTEGER NOT NULL, decided TEXT NOT NULL,
                 maker INTEGER NOT NULL, bytes INTEGER NOT NULL, path TEXT NOT NULL, photo_size INTEGER NOT NULL,
                 photo_modified_ns INTEGER NOT NULL, used_at INTEGER NOT NULL, folder TEXT NOT NULL DEFAULT 'archive');
             CREATE INDEX IF NOT EXISTS previews_used ON previews(source, used_at);
             CREATE TABLE IF NOT EXISTS missing(sha256 BLOB PRIMARY KEY, reason TEXT NOT NULL, orientation INTEGER NOT NULL,
                 decided TEXT NOT NULL, maker INTEGER NOT NULL, tried_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS evicted(sha256 BLOB PRIMARY KEY, at INTEGER NOT NULL, bytes INTEGER NOT NULL, limit_bytes INTEGER NOT NULL);",
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Previews { db: Mutex::new(db), folder: data.join("previews"), roots: roots.clone(), mode })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        crate::db::lock(&self.db)
    }

    /// Where a made preview is kept.
    fn file(&self, sha256: &[u8; 32]) -> PathBuf {
        let name = hex(sha256);
        self.folder.join(&name[..2]).join(format!("{name}.jpg"))
    }

    /// The long edge of each of `digests`' previews, for the listing.
    pub fn edges(&self, digests: &[[u8; 32]]) -> HashMap<[u8; 32], u32> {
        let db = self.db();
        let Ok(mut statement) = db.prepare_cached("SELECT max(width, height) FROM previews WHERE sha256=?1") else { return HashMap::new() };
        digests
            .iter()
            .filter_map(|d| Some((*d, statement.query_row(params![d.as_slice()], |r| r.get::<_, i64>(0)).ok().and_then(|e| u32::try_from(e).ok())?)))
            .collect()
    }

    /// The preview of `sha256`, read now: a made one from `/data/previews`, the NAS's from `@eaDir` (only while it's
    /// still newer than the photo), turned as recorded. One that's gone is forgotten (the next pass decides again).
    pub fn get(&self, sha256: &[u8; 32], now: i64) -> Option<Served> {
        type Row = (i64, String, u32, u32, Option<u32>, Option<u32>, u16, String, String, (i64, i64));
        let row: Row = self
            .db()
            .query_row(
                "SELECT rowid, source, width, height, original_width, original_height, turn, folder, path, photo_size, photo_modified_ns
                 FROM previews WHERE sha256=?1",
                params![sha256.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, (r.get(9)?, r.get(10)?))),
            )
            .optional()
            .ok()
            .flatten()?;
        let (rowid, source, width, height, original_width, original_height, turn, folder, path, stamp) = row;
        let found = match PreviewSource::parse(&source)? {
            PreviewSource::Generated => photos::read_limited(&self.file(sha256), WHOLE_READ_LIMIT).map(|jpeg| (jpeg, width, height)),
            PreviewSource::Nas => flock_protocol::Folder::parse(&folder).and_then(|folder| self.nas(folder, &path, stamp, turn)),
        };
        let db = self.db();
        let Some((jpeg, width, height)) = found else {
            // Only this row: one the pass wrote meanwhile (a replace gets a new rowid) stands.
            let _ = db.execute("DELETE FROM previews WHERE rowid=?1 AND sha256=?2", params![rowid, sha256.as_slice()]);
            return None;
        };
        let _ = db.execute("UPDATE previews SET used_at=?2 WHERE sha256=?1", params![sha256.as_slice(), now]);
        let source = PreviewSource::parse(&source)?;
        Some(Served { jpeg, facts: PreviewFacts { width, height, original_width, original_height, source } })
    }

    /// The NAS's thumbnail of the photo at `path`, turned by `turn`, with its size: none unless the photo is still as
    /// decided (`stamp`: its size and modification time then, so another picture at the same path never answers for
    /// this content) and the thumbnail is newer than it.
    fn nas(&self, folder: flock_protocol::Folder, path: &str, stamp: (i64, i64), turn: u16) -> Option<(Vec<u8>, u32, u32)> {
        let root = self.roots.get(folder)?;
        let file = photos::open_inside(root, path).ok().flatten()?;
        let (_, modified_ns) = photos::stamp(&file).filter(|now| *now == stamp)?;
        let data = thumbs::synology_thumbnail(&flock_store::paths::native_join(root, path), modified_ns, thumbs::SYNOLOGY_XL)?;
        let data = thumbnail::upright(&data, turn, QUALITY)?;
        let (width, height) = thumbnail::jpeg_size(&data)?;
        Some((data, width, height))
    }

    pub fn summary(&self) -> Summary {
        let db = self.db();
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
        let missing = db
            .prepare("SELECT reason, COUNT(*) FROM missing GROUP BY reason ORDER BY reason")
            .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>())
            .unwrap_or_default();
        Summary {
            generated: count("SELECT COUNT(*) FROM previews WHERE source='generated'"),
            nas: count("SELECT COUNT(*) FROM previews WHERE source='nas'"),
            bytes: count("SELECT COALESCE(SUM(bytes), 0) FROM previews WHERE source='generated'"),
            missing,
            held_out: count("SELECT COUNT(*) FROM evicted"),
        }
    }

    /// The photos decided under this mode, by digest, with the orientation each was decided for: rows of this maker
    /// decided under this mode (made ones under any, in `reuse`), and photos lately found to have none.
    /// The NAS's are current only while the photo has the size and modification time they were decided for (a touched
    /// photo may have a new thumbnail, or none newer than it).
    fn known(&self, now: i64) -> rusqlite::Result<HashMap<[u8; 32], Decided>> {
        let db = self.db();
        let reuse = self.mode == Mode::Reuse;
        let mut statement = db.prepare(
            "SELECT sha256, orientation, source='nas', photo_size, photo_modified_ns FROM previews
                 WHERE maker=?1 AND (decided=?2 OR (?3 AND source='generated'))
             UNION SELECT sha256, orientation, 0, 0, 0 FROM missing WHERE maker=?1 AND decided=?2 AND tried_at>?4",
        )?;
        let rows = statement.query_map(params![MAKER_VERSION, self.mode.key(), reuse, now - RETRY_MISSING], |r| {
            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?))
        })?;
        Ok(rows.flatten().filter_map(|(b, o, nas, size, modified)| Some((b.try_into().ok()?, (o as u16, nas.then_some((size, modified)))))).collect())
    }

    /// The digests evicted under the limit in place (or a lower one); marks under a higher limit are cleared, with
    /// what was decided for them, so they're made again.
    fn evicted(&self) -> rusqlite::Result<HashSet<[u8; 32]>> {
        let db = self.db();
        let limit = match self.mode {
            Mode::Generate { limit: Some(limit), .. } => limit as i64,
            _ => i64::MAX,
        };
        // Rolled back unless committed, so a failure never leaves the connection the API shares inside a transaction.
        let transaction = db.unchecked_transaction()?;
        transaction
            .execute("DELETE FROM previews WHERE source='nas' AND sha256 IN (SELECT sha256 FROM evicted WHERE limit_bytes<?1)", params![limit])?;
        transaction.execute("DELETE FROM missing WHERE sha256 IN (SELECT sha256 FROM evicted WHERE limit_bytes<?1)", params![limit])?;
        transaction.execute("DELETE FROM evicted WHERE limit_bytes<?1", params![limit])?;
        transaction.commit()?;
        let mut statement = db.prepare("SELECT sha256 FROM evicted")?;
        let rows = statement.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        Ok(rows.flatten().filter_map(|b| b.try_into().ok()).collect())
    }

    /// Decides the previews `wanted` lacks (makes them, or finds the NAS's), then, when `complete` (so `wanted` is
    /// every file), forgets those of content no longer in the folder. Gives way when `give_way` says so (the Inbox
    /// changed) or after `budget`.
    #[allow(clippy::too_many_arguments)]
    pub fn make(
        &self,
        wanted: &[Wanted],
        complete: bool,
        now: i64,
        status: &Status,
        stop: &AtomicBool,
        budget: Duration,
        give_way: &(dyn Fn() -> bool + Sync),
    ) -> rusqlite::Result<Made> {
        let mut made = Made::default();
        if self.mode == Mode::Off {
            return Ok(made);
        }
        // `/data/previews` deleted: the made previews are gone, and forgotten.
        if !self.folder.is_dir() {
            self.db().execute("DELETE FROM previews WHERE source='generated'", [])?;
        }
        // Down to a lowered limit (marking what's removed); then the marks a raised limit clears, whose photos are
        // decided again.
        self.room_for(0, None, i64::MAX, now, &mut made)?;
        let evicted = self.evicted()?;
        let known = self.known(now)?;
        let mut seen = HashSet::new();
        let current =
            |w: &Wanted| known.get(&w.sha256).is_some_and(|&(o, stamp)| o == w.orientation && stamp.is_none_or(|s| s == (w.size, w.modified_ns)));
        let todo: Vec<&Wanted> = wanted.iter().filter(|w| seen.insert(w.sha256) && !current(w)).collect();
        status.phase(Phase::Previews);
        status.progress(|p| {
            p.previews_to_make = todo.len();
            p.previews_made = 0;
        });
        let started = Instant::now();
        let give_up = AtomicBool::new(false);
        // Set once the limit leaves nothing to remove: the rest get the NAS's thumbnails.
        let full = AtomicBool::new(false);
        let next = AtomicUsize::new(0);
        let mut processed = 0;
        let (send, receive) = mpsc::sync_channel::<(&Wanted, Outcome, bool)>(WORKERS);
        std::thread::scope(|scope| -> rusqlite::Result<()> {
            for _ in 0..WORKERS {
                let send = send.clone();
                let (todo, next, give_up, full, evicted) = (&todo, &next, &give_up, &full, &evicted);
                scope.spawn(move || {
                    lower_priority();
                    loop {
                        if stop.load(Ordering::SeqCst) || give_up.load(Ordering::SeqCst) {
                            return;
                        }
                        let Some(wanted) = todo.get(next.fetch_add(1, Ordering::SeqCst)) else { return };
                        let generate = !full.load(Ordering::SeqCst) && !evicted.contains(&wanted.sha256);
                        // Held out: one would have been made but for the limit.
                        let (outcome, held) = self.decide(wanted, generate, &|| stop.load(Ordering::SeqCst) || give_up.load(Ordering::SeqCst));
                        if send.send((wanted, outcome, held)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(send);
            let pass_started = now;
            for (wanted, outcome, mut held) in receive {
                processed += 1;
                let outcome = match outcome {
                    Outcome::Made(preview, original) => {
                        match self.room_for(preview.jpeg.len() as u64, Some(&wanted.sha256), pass_started, now, &mut made)? {
                            true => Outcome::Made(preview, original),
                            false => {
                                full.store(true, Ordering::SeqCst);
                                held = true;
                                self.nas_outcome(wanted).unwrap_or(Outcome::None(reason::LIMIT))
                            }
                        }
                    }
                    other => other,
                };
                if held && !matches!(outcome, Outcome::Changed) {
                    self.hold_out(wanted, now)?;
                }
                self.record(wanted, outcome, now, &mut made)?;
                status.progress(|p| p.previews_made += 1);
                if started.elapsed() >= budget || give_way() {
                    give_up.store(true, Ordering::SeqCst);
                }
            }
            Ok(())
        })?;
        made.stopped = stop.load(Ordering::SeqCst);
        made.left = todo.len() - processed;
        if complete && !made.stopped {
            made.forgotten = self.forget_others(wanted)?;
        }
        Ok(made)
    }

    /// Room for `bytes` more under the limit, for the preview of `replacing` (whose own earlier one doesn't count and
    /// isn't removed): what's needed is removed, least lately used first, of what wasn't made or served since
    /// `pass_started`. False when there's nothing left to remove.
    fn room_for(&self, bytes: u64, replacing: Option<&[u8; 32]>, pass_started: i64, now: i64, made: &mut Made) -> rusqlite::Result<bool> {
        let Mode::Generate { limit: Some(limit), .. } = self.mode else { return Ok(true) };
        let replacing = replacing.map(|d| d.to_vec()).unwrap_or_default();
        loop {
            let db = self.db();
            let total: i64 =
                db.query_row("SELECT COALESCE(SUM(bytes), 0) FROM previews WHERE source='generated' AND sha256!=?1", params![replacing], |r| {
                    r.get(0)
                })?;
            if total as u64 + bytes <= limit {
                return Ok(true);
            }
            let victim: Option<(Vec<u8>, i64)> = db
                .query_row(
                    "SELECT sha256, bytes FROM previews WHERE source='generated' AND used_at<?1 AND sha256!=?2 ORDER BY used_at LIMIT 1",
                    params![pass_started, replacing],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((digest, size)) = victim else { return Ok(false) };
            db.execute("DELETE FROM previews WHERE sha256=?1", params![digest])?;
            db.execute(
                "INSERT OR REPLACE INTO evicted(sha256, at, bytes, limit_bytes) VALUES(?1, ?2, ?3, ?4)",
                params![digest, now, size, limit as i64],
            )?;
            drop(db);
            if let Ok(digest) = <[u8; 32]>::try_from(digest.as_slice()) {
                let _ = std::fs::remove_file(self.file(&digest));
            }
            made.evicted += 1;
        }
    }

    /// Marks `wanted` as held out by the limit, so it isn't made until the limit is raised.
    fn hold_out(&self, wanted: &Wanted, now: i64) -> rusqlite::Result<()> {
        let Mode::Generate { limit: Some(limit), .. } = self.mode else { return Ok(()) };
        self.db().execute(
            "INSERT OR IGNORE INTO evicted(sha256, at, bytes, limit_bytes) VALUES(?1, ?2, 0, ?3)",
            params![wanted.sha256.as_slice(), now, limit as i64],
        )?;
        Ok(())
    }

    /// One photo's outcome: made (when `generate` and the mode makes them), else the NAS's thumbnail, else none; and
    /// whether it's held out by the limit (`generate` false for one that would otherwise have been made). Read only
    /// while the file is as the catalog read it.
    fn decide(&self, wanted: &Wanted, generate: bool, stopped: &dyn Fn() -> bool) -> (Outcome, bool) {
        // Gone since the catalog read it: the pass that reads the folder again decides.
        let Ok(file) = wanted.open(&self.roots) else { return (Outcome::Changed, false) };
        let as_read = |file: &std::fs::File| wanted.is_as_read(file);
        if !as_read(&file) {
            return (Outcome::Changed, false);
        }
        let mut skipped = None;
        if let Mode::Generate { edge, .. } = self.mode {
            let input = wanted.input();
            let made = match (input, generate) {
                (None, _) => Err(Skip::Format.as_str()),
                // A RAW none could be made from (a CR3, a small preview) isn't held out: it'd never get one.
                (Some(Input::Raw), false) => preview::raw_preview(&file, edge).map_or(Err(Skip::SmallPreview.as_str()), |_| Err(reason::LIMIT)),
                (Some(_), false) => Err(reason::LIMIT),
                (Some(input), true) => preview::make(&file, input, edge, QUALITY, wanted.orientation, WHOLE_READ_LIMIT)
                    .map(|preview| (preview, wanted.orientation))
                    .map_err(Skip::as_str),
            };
            // What the above can't make one from (HEIC, PNG, CR3, videos, a RAW with a small preview), on a Mac: its
            // own frameworks; on Linux a video's frame by ffmpeg; held out by the limit like the rest.
            let made = match made {
                Err(reason) if crate::platform::makes_picture_of(wanted.kind) && reason != reason::LIMIT && reason != Skip::TooLarge.as_str() => {
                    match generate {
                        false => Err(reason::LIMIT),
                        true => crate::platform::picture(&file, wanted, edge, QUALITY, stopped)
                            .map(|picture| {
                                // What it was made from as stored: as the catalog read it, else as the frameworks read it,
                                // else (a video's frame) the frame's own.
                                let (source_width, source_height) =
                                    wanted.width.zip(wanted.height).or(picture.source).unwrap_or((picture.width, picture.height));
                                let preview = preview::Preview {
                                    jpeg: picture.jpeg,
                                    width: picture.width,
                                    height: picture.height,
                                    source_width,
                                    source_height,
                                };
                                (preview, picture.orientation)
                            })
                            .ok_or(reason),
                    }
                }
                other => other,
            };
            // Stopped mid-way: nothing noted, so the next pass decides.
            if stopped() {
                return (Outcome::Changed, false);
            }
            match made {
                Ok((preview, upright_by)) => {
                    if !as_read(&file) {
                        return (Outcome::Changed, false);
                    }
                    // The original's upright size: as the catalog read it, else what it was made from when that's the
                    // photo itself (a JPEG, or a picture the system's frameworks read; never a RAW's embedded JPEG or a
                    // video's frame).
                    let original = wanted.upright_size().or_else(|| {
                        (input != Some(Input::Raw) && wanted.kind != MediaKind::Video)
                            // Upright by the orientation the preview was made upright by.
                            .then(|| thumbnail::upright_size((preview.source_width, preview.source_height), upright_by))
                    });
                    return (Outcome::Made(preview, original), false);
                }
                Err(reason) => skipped = Some(reason),
            }
        }
        let outcome = match self.nas_from(wanted, &file) {
            _ if !as_read(&file) => return (Outcome::Changed, false),
            Some(outcome) => outcome,
            None => Outcome::None(skipped.unwrap_or(reason::NO_NAS_THUMBNAIL)),
        };
        (outcome, skipped == Some(reason::LIMIT))
    }

    /// The NAS's thumbnail for `wanted`, opening the photo again (the writer's fallback when the limit is reached).
    fn nas_outcome(&self, wanted: &Wanted) -> Option<Outcome> {
        let file = wanted.open(&self.roots).ok()?;
        wanted.is_as_read(&file).then(|| self.nas_from(wanted, &file)).flatten()
    }

    /// The NAS's thumbnail for `wanted` (open as `file`), if it has one newer than the photo: its size, and the turn
    /// it needs. Synology makes it upright by the photo's own orientation; a RAW's sidecar may say otherwise. A RAW
    /// whose own orientation can't be read here (CR3, RAF) is taken as Synology made it.
    fn nas_from(&self, wanted: &Wanted, file: &std::fs::File) -> Option<Outcome> {
        let data = thumbs::synology_thumbnail(&wanted.full_path(&self.roots)?, wanted.modified_ns, thumbs::SYNOLOGY_XL)?;
        let size = thumbnail::jpeg_size(&data)?;
        let turn = match wanted.kind {
            MediaKind::Raw => flock_media::read(file).orientation.map_or(1, |own| thumbnail::relative_orientation(own, wanted.orientation)),
            _ => 1,
        };
        let (width, height) = thumbnail::upright_size(size, turn);
        Some(Outcome::Nas { width, height, turn })
    }

    /// Records one photo's outcome: a made preview written (whole, then renamed into place) before its row.
    fn record(&self, wanted: &Wanted, outcome: Outcome, now: i64, made: &mut Made) -> rusqlite::Result<()> {
        let digest = wanted.sha256.as_slice();
        let original = wanted.upright_size();
        let decided = self.mode.key();
        let row = |db: &Connection, source: PreviewSource, (width, height): (u32, u32), original: Option<(u32, u32)>, turn: u16, bytes: usize| {
            db.execute(
                "INSERT OR REPLACE INTO previews(sha256, source, width, height, original_width, original_height, orientation, turn, decided, maker,
                     bytes, path, photo_size, photo_modified_ns, used_at, folder)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    digest,
                    source.as_str(),
                    width,
                    height,
                    original.map(|o| o.0),
                    original.map(|o| o.1),
                    wanted.orientation,
                    turn,
                    decided,
                    MAKER_VERSION,
                    bytes as i64,
                    if source == PreviewSource::Nas { wanted.path.as_str() } else { "" },
                    wanted.size,
                    wanted.modified_ns,
                    now,
                    wanted.folder.as_str()
                ],
            )?;
            db.execute("DELETE FROM missing WHERE sha256=?1", params![digest])
        };
        match outcome {
            Outcome::Changed => Ok(()),
            Outcome::Made(preview, original) => {
                if self.write(&wanted.sha256, &preview.jpeg).is_err() {
                    // The disk is full or unwritable: noted as none, tried again a day later.
                    made.missing += 1;
                    return self.missing(wanted, reason::UNWRITABLE, now);
                }
                made.made += 1;
                let db = self.db();
                row(&db, PreviewSource::Generated, (preview.width, preview.height), original, 1, preview.jpeg.len())?;
                Ok(())
            }
            Outcome::Nas { width, height, turn } => {
                made.nas += 1;
                let db = self.db();
                // A made preview this replaces (evicted, or the mode changed) is removed.
                let _ = std::fs::remove_file(self.file(&wanted.sha256));
                row(&db, PreviewSource::Nas, (width, height), original, turn, 0)?;
                Ok(())
            }
            Outcome::None(reason) => {
                made.missing += 1;
                let db = self.db();
                db.execute("DELETE FROM previews WHERE sha256=?1", params![digest])?;
                drop(db);
                let _ = std::fs::remove_file(self.file(&wanted.sha256));
                self.missing(wanted, reason, now)
            }
        }
    }

    fn missing(&self, wanted: &Wanted, reason: &str, now: i64) -> rusqlite::Result<()> {
        self.db().execute(
            "INSERT OR REPLACE INTO missing(sha256, reason, orientation, decided, maker, tried_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![wanted.sha256.as_slice(), reason, wanted.orientation, self.mode.key(), MAKER_VERSION, now],
        )?;
        Ok(())
    }

    /// Writes a made preview, whole or not at all (`write_private`), so a reader or a crash never leaves half of one.
    fn write(&self, sha256: &[u8; 32], jpeg: &[u8]) -> std::io::Result<()> {
        let path = self.file(sha256);
        std::fs::create_dir_all(path.parent().expect("in a folder"))?;
        crate::write_private(&path, jpeg)
    }

    /// Forgets the previews (and their files, and notes) of content not in `wanted`, and files in `/data/previews`
    /// no row names (a write cut short).
    fn forget_others(&self, wanted: &[Wanted]) -> rusqlite::Result<usize> {
        let keep: HashSet<[u8; 32]> = wanted.iter().map(|w| w.sha256).collect();
        let db = self.db();
        let mut forgotten = 0;
        let all: Vec<(Vec<u8>, String)> = {
            let mut statement =
                db.prepare("SELECT sha256, source FROM previews UNION SELECT sha256, '' FROM missing UNION SELECT sha256, '' FROM evicted")?;
            let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.flatten().collect()
        };
        let transaction = db.unchecked_transaction()?;
        for (digest, source) in &all {
            let Ok(sha) = <[u8; 32]>::try_from(digest.as_slice()) else { continue };
            if keep.contains(&sha) {
                continue;
            }
            forgotten += transaction.execute("DELETE FROM previews WHERE sha256=?1", params![digest])?;
            transaction.execute("DELETE FROM missing WHERE sha256=?1", params![digest])?;
            transaction.execute("DELETE FROM evicted WHERE sha256=?1", params![digest])?;
            if source == PreviewSource::Generated.as_str() {
                let _ = std::fs::remove_file(self.file(&sha));
            }
        }
        transaction.commit()?;
        // Files no row names.
        let named: HashSet<String> = {
            let mut statement = db.prepare("SELECT sha256 FROM previews WHERE source='generated'")?;
            let rows = statement.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            rows.flatten().map(|d| format!("{}.jpg", hex(&d))).collect()
        };
        drop(db);
        for folder in std::fs::read_dir(&self.folder).into_iter().flatten().flatten() {
            for file in std::fs::read_dir(folder.path()).into_iter().flatten().flatten() {
                if !file.file_name().to_str().is_some_and(|name| named.contains(name)) {
                    let _ = std::fs::remove_file(file.path());
                }
            }
        }
        Ok(forgotten)
    }
}

/// Makes this thread run behind the helper's others (and DSM's): niced on Linux, below normal on Windows.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: setpriority on this thread's own ID.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 10);
    }
    #[cfg(windows)]
    // SAFETY: the pseudo-handle of this thread.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(w: u16, h: u16) -> Vec<u8> {
        let pixels: Vec<u8> = (0..w as usize * h as usize).flat_map(|i| [(i % 251) as u8, 100, 50]).collect();
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    struct Fixture {
        root: PathBuf,
        status: Status,
        stop: AtomicBool,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Fixture {
        fn new(name: &str) -> Fixture {
            let root = std::env::temp_dir().join(format!("previews-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("photos")).unwrap();
            std::fs::create_dir_all(root.join("data")).unwrap();
            Fixture { root, status: Status::new("h", "NAS", 0), stop: AtomicBool::new(false) }
        }
        fn photos(&self) -> PathBuf {
            self.root.join("photos")
        }
        fn open(&self, mode: Mode) -> Previews {
            Previews::open(&self.root.join("data"), &Roots::archive(self.photos()), mode).unwrap()
        }
        /// Writes a photo, and what the catalog would want of it.
        fn photo(&self, name: &str, bytes: &[u8], kind: MediaKind, digest: u8, size: Option<(u32, u32)>, orientation: u16) -> Wanted {
            std::fs::write(self.photos().join(name), bytes).unwrap();
            let (size_bytes, modified_ns) = photos::stamp(&std::fs::File::open(self.photos().join(name)).unwrap()).unwrap();
            Wanted {
                folder: flock_protocol::Folder::Archive,
                path: name.into(),
                sha256: [digest; 32],
                kind,
                size: size_bytes,
                modified_ns,
                orientation,
                orientation_known: true,
                width: size.map(|s| s.0),
                height: size.map(|s| s.1),
            }
        }
        /// Synology Photos' XL thumbnail of `name`, written after the photo (so newer), or with its time set before.
        fn synology(&self, name: &str, thumb: &[u8], older: bool) {
            let folder = self.photos().join("@eaDir").join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let path = folder.join(thumbs::SYNOLOGY_XL);
            std::fs::write(&path, thumb).unwrap();
            let photo = std::fs::metadata(self.photos().join(name)).unwrap().modified().unwrap();
            let when = if older { photo - Duration::from_secs(60) } else { photo + Duration::from_secs(60) };
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
        }
        fn make(&self, previews: &Previews, wanted: &[Wanted], now: i64) -> Made {
            previews.make(wanted, true, now, &self.status, &self.stop, PHASE_BUDGET, &|| false).unwrap()
        }
    }

    const GENERATE: Mode = Mode::Generate { edge: 2048, limit: None };

    #[test]
    fn schema_2_keeps_its_rows_as_the_archives() {
        let f = Fixture::new("upgrade");
        let path = f.root.join("data/previews.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE previews(sha256 BLOB PRIMARY KEY, source TEXT NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL,
                 original_width INTEGER, original_height INTEGER, orientation INTEGER NOT NULL, turn INTEGER NOT NULL, decided TEXT NOT NULL,
                 maker INTEGER NOT NULL, bytes INTEGER NOT NULL, path TEXT NOT NULL, photo_size INTEGER NOT NULL,
                 photo_modified_ns INTEGER NOT NULL, used_at INTEGER NOT NULL);
             INSERT INTO previews VALUES(x'01', 'nas', 1280, 853, NULL, NULL, 1, 1, 'reuse', 1, 0, 'a.jpg', 10, 20, 30);
             PRAGMA user_version=2;",
        )
        .unwrap();
        drop(db);
        let previews = f.open(Mode::Reuse);
        let row: (String, String) =
            previews.db().query_row("SELECT path, folder FROM previews WHERE sha256=x'01'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, ("a.jpg".to_string(), "archive".to_string()));
        assert_eq!(previews.db().query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), SCHEMA_VERSION);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_makes_previews_of_what_the_helper_cant_decode() {
        let f = Fixture::new("system");
        let previews = f.open(GENERATE);
        let heic = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format/photos/offset.heic")).unwrap();
        let real = f.photo("real.heic", &heic, MediaKind::Image, 1, None, 1);
        let fake = f.photo("fake.heic", b"not a picture", MediaKind::Image, 2, None, 1);
        let made = f.make(&previews, &[real, fake], 1000);
        assert_eq!(made.made, 1);
        let served = previews.get(&[1; 32], 1000).expect("the HEIC's preview");
        assert_eq!(served.facts.source, PreviewSource::Generated);
        assert_eq!(thumbnail::jpeg_size(&served.jpeg), Some((served.facts.width, served.facts.height)));
        assert!(served.facts.original_width.is_some(), "the original's size, as ImageIO read it");
        assert!(previews.get(&[2; 32], 1000).is_none(), "nothing the frameworks can't read");
    }

    #[test]
    fn settings_read() {
        assert_eq!(Mode::parse(None, None, None), Ok(Mode::Reuse));
        assert_eq!(Mode::parse(Some("OFF"), None, None), Ok(Mode::Off));
        assert_eq!(Mode::parse(Some("generate"), None, None), Ok(GENERATE));
        assert_eq!(Mode::parse(Some("generate"), Some("1024"), Some("50")), Ok(Mode::Generate { edge: 1024, limit: Some(50 << 30) }));
        assert_eq!(Mode::parse(Some("generate"), None, Some("0")), Ok(GENERATE), "0: no limit");
        assert!(Mode::parse(Some("generate"), Some("100"), None).is_err());
        assert!(Mode::parse(Some("generate"), None, Some("lots")).is_err());
        assert!(Mode::parse(Some("always"), None, None).is_err());
    }

    #[test]
    fn reuse_serves_the_nas_thumbnail_only_while_newer_than_the_photo() {
        let f = Fixture::new("reuse");
        let previews = f.open(Mode::Reuse);
        let a = f.photo("a.jpg", &jpeg(3000, 2000), MediaKind::Image, 1, Some((3000, 2000)), 1);
        let b = f.photo("b.heic", b"heic", MediaKind::Image, 2, Some((4032, 3024)), 6);
        let c = f.photo("c.jpg", &jpeg(300, 200), MediaKind::Image, 3, None, 1);
        f.synology("a.jpg", &jpeg(1280, 853), false);
        // Synology makes its thumbnails upright: the HEIC turned 90° has a portrait one.
        f.synology("b.heic", &jpeg(960, 1280), false);
        f.synology("c.jpg", &jpeg(300, 200), true);
        let made = f.make(&previews, &[a.clone(), b.clone(), c.clone()], 1000);
        assert_eq!((made.made, made.nas, made.missing), (0, 3 - 1, 1));
        assert!(!f.root.join("data/previews").exists(), "reuse stores nothing");
        let served = previews.get(&[1; 32], 1000).unwrap();
        assert_eq!(thumbnail::jpeg_size(&served.jpeg), Some((1280, 853)));
        assert_eq!(
            served.facts,
            PreviewFacts { width: 1280, height: 853, original_width: Some(3000), original_height: Some(2000), source: PreviewSource::Nas }
        );
        let served = previews.get(&[2; 32], 1000).unwrap();
        assert_eq!(
            (served.facts.width, served.facts.height, served.facts.original_width, served.facts.original_height),
            (960, 1280, Some(3024), Some(4032))
        );
        assert!(previews.get(&[3; 32], 1000).is_none(), "an older thumbnail than the photo is none");
        assert_eq!(previews.edges(&[[1; 32], [2; 32], [3; 32]]), HashMap::from([([1; 32], 1280), ([2; 32], 1280)]));
        let summary = previews.summary();
        assert_eq!((summary.nas, summary.generated, summary.missing.clone()), (2, 0, vec![(reason::NO_NAS_THUMBNAIL.to_string(), 1)]));
        // Nothing is decided again the same day.
        assert_eq!(f.make(&previews, &[a.clone(), b.clone(), c.clone()], 2000), Made::default());
        // A photo replaced after its thumbnail was made: the thumbnail is no longer served, and forgotten.
        std::fs::File::options()
            .write(true)
            .open(f.photos().join("a.jpg"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        assert!(previews.get(&[1; 32], 3000).is_none());
        assert_eq!(previews.edges(&[[1; 32]]), HashMap::new());
        // A photo touched without asking for its preview: the pass decides it again (its thumbnail is older now).
        let b_touched = {
            std::fs::File::options()
                .write(true)
                .open(f.photos().join("b.heic"))
                .unwrap()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
                .unwrap();
            let (size, modified_ns) = photos::stamp(&std::fs::File::open(f.photos().join("b.heic")).unwrap()).unwrap();
            Wanted { size, modified_ns, ..b }
        };
        assert_eq!(f.make(&previews, std::slice::from_ref(&b_touched), 4000).missing, 1);
    }

    #[test]
    fn a_raw_whose_sidecar_turns_it_gets_the_nas_thumbnail_turned_by_the_difference() {
        let f = Fixture::new("sidecar");
        let previews = f.open(Mode::Reuse);
        // The RAW's own orientation is 1 (IFD0's 0x0112); its sidecar says 6. Synology's thumbnail is upright by the RAW's.
        let tiff = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x01\0\0\0\0\0\0\0";
        let raw = f.photo("r.rw2", tiff, MediaKind::Raw, 4, Some((4000, 3000)), 6);
        f.synology("r.rw2", &jpeg(1280, 960), false);
        assert_eq!(f.make(&previews, std::slice::from_ref(&raw), 1000).nas, 1);
        let served = previews.get(&[4; 32], 1000).unwrap();
        assert_eq!((served.facts.width, served.facts.height), (960, 1280));
        assert_eq!(thumbnail::jpeg_size(&served.jpeg), Some((960, 1280)));
        assert_eq!((served.facts.original_width, served.facts.original_height), (Some(3000), Some(4000)));
        // The sidecar turned back: decided again, served as Synology made it.
        let flat = Wanted { orientation: 1, ..raw };
        assert_eq!(f.make(&previews, std::slice::from_ref(&flat), 1000).nas, 1);
        assert_eq!(thumbnail::jpeg_size(&previews.get(&[4; 32], 1000).unwrap().jpeg), Some((1280, 960)));
        // A RAW whose own orientation can't be read here (a CR3): taken as Synology made it, never turned twice.
        let cr3 = f.photo("c.cr3", b"\0\0\0\x18ftypcrx \0\0\0\x01", MediaKind::Raw, 6, Some((6000, 4000)), 6);
        f.synology("c.cr3", &jpeg(853, 1280), false);
        assert_eq!(f.make(&previews, std::slice::from_ref(&cr3), 1000).nas, 1);
        assert_eq!(thumbnail::jpeg_size(&previews.get(&[6; 32], 1000).unwrap().jpeg), Some((853, 1280)));
    }

    #[test]
    fn generate_makes_upright_previews_never_larger_and_falls_back_to_the_nas() {
        let f = Fixture::new("generate");
        let previews = f.open(GENERATE);
        let big = f.photo("big.jpg", &jpeg(3000, 2000), MediaKind::Image, 1, Some((3000, 2000)), 6);
        let small = f.photo("small.jpg", &jpeg(800, 600), MediaKind::Image, 2, None, 1);
        let heic = f.photo("h.heic", b"heic", MediaKind::Image, 3, Some((4032, 3024)), 1);
        let movie = f.photo("m.mov", b"movie", MediaKind::Video, 5, None, 1);
        f.synology("h.heic", &jpeg(1280, 960), false);
        let made = f.make(&previews, &[big.clone(), small.clone(), heic.clone(), movie.clone()], 1000);
        assert_eq!((made.made, made.nas, made.missing), (2, 1, 1));
        let served = previews.get(&[1; 32], 1000).unwrap();
        assert_eq!(
            served.facts,
            PreviewFacts { width: 1365, height: 2048, original_width: Some(2000), original_height: Some(3000), source: PreviewSource::Generated }
        );
        assert_eq!(thumbnail::jpeg_size(&served.jpeg), Some((1365, 2048)));
        assert!(f.root.join(format!("data/previews/01/{}.jpg", hex(&[1; 32]))).is_file());
        // Never made larger; the original's size read from the JPEG when the catalog has none.
        let served = previews.get(&[2; 32], 1000).unwrap();
        assert_eq!((served.facts.width, served.facts.height, served.facts.original_width), (800, 600, Some(800)));
        assert_eq!(previews.get(&[3; 32], 1000).unwrap().facts.source, PreviewSource::Nas);
        assert!(previews.get(&[5; 32], 1000).is_none());
        let summary = previews.summary();
        assert_eq!((summary.generated, summary.nas, summary.missing), (2, 1, vec![("format".to_string(), 1)]));
        assert!(summary.bytes > 0);
        // The sidecar's turn changed: made again.
        let turned = Wanted { orientation: 1, ..big.clone() };
        assert_eq!(f.make(&previews, std::slice::from_ref(&turned), 1000).made, 1);
        assert_eq!(previews.get(&[1; 32], 1000).unwrap().facts.width, 2048);
        // Another edge: made again at it; switching to reuse keeps what was made and makes nothing.
        let other = f.open(Mode::Generate { edge: 1024, limit: None });
        assert_eq!(f.make(&other, &[turned.clone(), small.clone()], 1000).made, 2);
        assert_eq!(previews.get(&[1; 32], 1000).unwrap().facts.width, 1024);
        let reuse = f.open(Mode::Reuse);
        let made = f.make(&reuse, &[turned.clone(), small.clone(), heic.clone(), movie.clone()], 1000);
        assert_eq!((made.made, made.nas), (0, 1), "the HEIC decided again under reuse; the made ones kept");
        assert_eq!(reuse.get(&[1; 32], 1000).unwrap().facts.source, PreviewSource::Generated);
        // Deleting /data/previews forgets them.
        std::fs::remove_dir_all(f.root.join("data/previews")).unwrap();
        f.make(&reuse, &[turned, small, heic, movie], 1000);
        assert_eq!(reuse.summary().generated, 0);
    }

    #[test]
    fn a_changed_file_gets_nothing_and_a_complete_pass_forgets_whats_gone() {
        let f = Fixture::new("forget");
        let previews = f.open(GENERATE);
        let a = f.photo("a.jpg", &jpeg(1000, 800), MediaKind::Image, 1, None, 1);
        let changed = Wanted { size: a.size + 1, sha256: [9; 32], ..a.clone() };
        assert_eq!(f.make(&previews, std::slice::from_ref(&changed), 1000), Made::default());
        assert!(previews.get(&[9; 32], 1000).is_none());
        assert_eq!(f.make(&previews, std::slice::from_ref(&a), 1000).made, 1);
        // A file no row names (a write cut short) is removed too.
        let stray = f.root.join("data/previews/01/stray.part");
        std::fs::write(&stray, b"x").unwrap();
        let made = f.make(&previews, &[], 1000);
        assert_eq!(made.forgotten, 1);
        assert!(previews.get(&[1; 32], 1000).is_none());
        assert!(!stray.exists());
        assert!(std::fs::read_dir(f.root.join("data/previews/01")).unwrap().next().is_none());
    }

    #[test]
    fn past_the_limit_the_least_used_are_evicted_and_held_out_until_it_is_raised() {
        let f = Fixture::new("limit");
        let photo = |name: &str, digest: u8| f.photo(name, &jpeg(1500, 1000), MediaKind::Image, digest, None, 1);
        let (a, b, c) = (photo("a.jpg", 1), photo("b.jpg", 2), photo("c.jpg", 3));
        let size = f.open(GENERATE).decide_size(&a);
        let previews = f.open(Mode::Generate { edge: 2048, limit: Some(size + size / 2) });
        f.synology("b.jpg", &jpeg(1280, 853), false);
        // Room for one. a first, then b (the workers' order isn't fixed within a pass): nothing made before this pass
        // to remove, so b is held out and gets the NAS's thumbnail.
        assert_eq!(f.make(&previews, std::slice::from_ref(&a), 1000).made, 1);
        let made = f.make(&previews, &[a.clone(), b.clone()], 1000);
        assert_eq!((made.made, made.nas, made.evicted), (0, 1, 0));
        assert_eq!(previews.get(&[2; 32], 1000).unwrap().facts.source, PreviewSource::Nas);
        // A photo added later: a, not used since, is evicted for it.
        let made = f.make(&previews, &[a.clone(), b.clone(), c.clone()], 2000);
        assert_eq!((made.made, made.evicted), (1, 1));
        assert_eq!(previews.get(&[3; 32], 2000).unwrap().facts.source, PreviewSource::Generated);
        assert!(!f.root.join(format!("data/previews/01/{}.jpg", hex(&[1; 32]))).exists());
        // a isn't made again; with no NAS thumbnail it has none, for the limit. b stays held out, even a day on.
        let made = f.make(&previews, &[a.clone(), b.clone(), c.clone()], 3000 + RETRY_MISSING);
        assert_eq!((made.made, made.missing), (0, 1));
        let summary = previews.summary();
        assert_eq!((summary.held_out, summary.generated, summary.nas, summary.missing), (2, 1, 1, vec![(reason::LIMIT.to_string(), 1)]));
        // A higher limit makes both.
        let raised = f.open(Mode::Generate { edge: 2048, limit: Some(size * 4) });
        let made = f.make(&raised, &[a.clone(), b.clone(), c.clone()], 4000 + RETRY_MISSING);
        assert_eq!((made.made, made.evicted), (2, 0));
        assert_eq!(raised.summary().held_out, 0);
        // A lower one removes what's over it, least used first, before anything else.
        assert!(raised.get(&[1; 32], 5000 + RETRY_MISSING).is_some());
        let lowered = f.open(Mode::Generate { edge: 2048, limit: Some(size + size / 2) });
        let made = f.make(&lowered, &[a, b, c], 6000 + RETRY_MISSING);
        assert_eq!((made.made, made.evicted), (0, 2));
        let summary = lowered.summary();
        assert_eq!((summary.generated, summary.held_out), (1, 2));
        assert_eq!(lowered.get(&[1; 32], 7000 + RETRY_MISSING).unwrap().facts.source, PreviewSource::Generated, "the one used last is kept");
    }

    #[test]
    fn only_what_could_be_made_is_held_out_by_the_limit() {
        let f = Fixture::new("held");
        let photo = f.photo("a.jpg", &jpeg(1500, 1000), MediaKind::Image, 1, None, 1);
        // A CR3 (no embedded JPEG found here) never gets a preview of its own, limit or not.
        let cr3 = f.photo("c.cr3", b"\0\0\0\x18ftypcrx \0\0\0\x01", MediaKind::Raw, 2, None, 1);
        let previews = f.open(Mode::Generate { edge: 2048, limit: Some(1) });
        let made = f.make(&previews, &[photo, cr3], 1000);
        assert_eq!((made.made, made.missing), (0, 2));
        let summary = previews.summary();
        assert_eq!(summary.held_out, 1);
        assert_eq!(summary.missing, vec![(reason::LIMIT.to_string(), 1), ("small-preview".to_string(), 1)]);
    }

    impl Previews {
        /// The size of the preview `wanted` makes.
        fn decide_size(&self, wanted: &Wanted) -> u64 {
            match self.decide(wanted, true, &|| false).0 {
                Outcome::Made(preview, _) => preview.jpeg.len() as u64,
                _ => panic!("made none"),
            }
        }
    }
}
