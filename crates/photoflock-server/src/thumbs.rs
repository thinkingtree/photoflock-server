//! Grid thumbnails, made during the pass and kept in `/data/thumbs.sqlite` by content (the file's SHA-256), so one is
//! never stale and a renamed or copied photo needs none made. The photos are only read.
//!
//! Where one comes from, first that works:
//! - **A JPEG or a TIFF-based RAW** (CR2, NEF, ARW, RW2, DNG…): an embedded preview of the right size, else the largest
//!   embedded JPEG or the JPEG itself decoded at a reduced DCT scale and made 384 px on its long edge.
//! - **Anything else** (HEIC, PNG, CR3, videos), and anything the above fails on: on a Mac, a picture made by its own
//!   frameworks (ImageIO, AVFoundation: `platform::picture`); elsewhere a video's frame by `ffmpeg` when there is one
//!   (`crate::ffmpeg`), and Synology Photos' own thumbnail in `@eaDir`, but only when it's newer than the file, so a
//!   replaced photo never shows its old picture.
//!
//! Every thumbnail is sent upright: one cut from the file is turned by the photo's orientation (a RAW's sidecar's when
//! it has one), and Synology's are made upright already. One is made again when the orientation it was turned by
//! changes (a sidecar turned the RAW). Thumbnails are kept by content, so copies of one RAW whose sidecars turn them
//! differently share one, turned as the first of them listed.
//!
//! A file none of these works for is noted (`missing`) and tried again a day later (Synology Photos may not have made
//! its thumbnail yet), not every pass.

use crate::photos::{self, Roots, WHOLE_READ_LIMIT};
use crate::status::{Phase, Status};
use flock_format::media_kind::MediaKind;
use flock_media::thumbnail::{self, GRID_EDGE, QUALITY};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Bump to make every thumbnail again (a better maker).
pub const MAKER_VERSION: i64 = 2;
const SCHEMA_VERSION: i64 = 2;
/// What a file with no thumbnail was last tried with: this maker, and whether videos could be made here (an `ffmpeg`
/// found since makes them at once, not a day later).
fn missing_maker() -> i64 {
    MAKER_VERSION * 2 + i64::from(crate::platform::makes_picture_of(MediaKind::Video))
}
/// How long a file with no thumbnail waits before it's tried again.
const RETRY_MISSING: i64 = 24 * 60 * 60;
/// Threads making thumbnails.
const WORKERS: usize = 2;

pub struct Thumbnails {
    db: Mutex<Connection>,
}

/// A file to have a thumbnail for.
#[derive(Clone, Debug)]
pub struct Wanted {
    /// The served folder it's in, and its path there.
    pub folder: flock_protocol::Folder,
    pub path: String,
    pub sha256: [u8; 32],
    pub kind: MediaKind,
    pub size: i64,
    pub modified_ns: i64,
    /// The photo's EXIF orientation (its sidecar's for a RAW that has one), 1 when it has none.
    pub orientation: u16,
    /// Whether `orientation` was read (from the file or its sidecar), rather than 1 for one that couldn't be (a CR3's or
    /// a PNG's own, which this crate doesn't read): then what the system's frameworks read stands.
    pub orientation_known: bool,
    /// Its pixel size as stored (before orientation), when read.
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl Wanted {
    /// Its pixel size upright (orientation applied), when read.
    pub fn upright_size(&self) -> Option<(u32, u32)> {
        Some(thumbnail::upright_size((self.width?, self.height?), self.orientation))
    }

    /// Where the file is, when its folder is one of `roots`.
    pub fn full_path(&self, roots: &Roots) -> Option<PathBuf> {
        Some(flock_store::paths::native_join(roots.get(self.folder)?, &self.path))
    }

    /// The file, opened read-only in its folder.
    pub fn open(&self, roots: &Roots) -> std::io::Result<std::fs::File> {
        let full = self.full_path(roots).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "a folder the helper doesn't serve"))?;
        photos::open(&full)
    }

    /// Whether the open file is still as the catalog read it: a picture of anything else is never kept under this
    /// content's digest.
    pub fn is_as_read(&self, file: &std::fs::File) -> bool {
        photos::stamp(file) == Some((self.size, self.modified_ns))
    }

    /// What a picture can be cut from the file itself as: a TIFF-based RAW's embedded JPEGs, or a JPEG; nil for
    /// anything else (HEIC, PNG, videos). A RAW whose embedded JPEGs aren't found here (CR3) still says `Raw`: the
    /// cut finds none, and the NAS's thumbnail is used.
    pub fn input(&self) -> Option<flock_media::preview::Input> {
        use flock_media::preview::Input;
        match (self.kind, flock_format::paths::extension(&self.path).to_ascii_lowercase().as_str()) {
            (MediaKind::Raw, _) => Some(Input::Raw),
            (MediaKind::Image, "jpg" | "jpeg") => Some(Input::Jpeg),
            _ => None,
        }
    }
}

/// What became of one file.
enum Outcome {
    /// The thumbnail, where it came from, and the orientation it was turned by (0: made upright by its source, so any).
    Made(Vec<u8>, &'static str, u16),
    /// Nothing to make one from: tried again a day later.
    None,
    /// The file isn't what the catalog read (it changed since): left for the pass that reads it again, so a
    /// thumbnail is never stored under another content's digest.
    Changed,
}

/// What a making phase did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Made {
    pub made: usize,
    pub missing: usize,
    pub forgotten: usize,
    pub stopped: bool,
}

impl Thumbnails {
    pub fn open(path: &Path) -> rusqlite::Result<Thumbnails> {
        let db = crate::db::open_versioned(
            path,
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS thumbs; DROP TABLE IF EXISTS missing;",
            "CREATE TABLE IF NOT EXISTS thumbs(sha256 BLOB PRIMARY KEY, jpeg BLOB NOT NULL, source TEXT NOT NULL, maker INTEGER NOT NULL,
                                               orientation INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS missing(sha256 BLOB PRIMARY KEY, maker INTEGER NOT NULL, tried_at INTEGER NOT NULL);",
        )?;
        Ok(Thumbnails { db: Mutex::new(db) })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        crate::db::lock(&self.db)
    }

    pub fn get(&self, sha256: &[u8; 32]) -> Option<Vec<u8>> {
        self.db().query_row("SELECT jpeg FROM thumbs WHERE sha256=?1", params![sha256.as_slice()], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn count(&self) -> i64 {
        self.db().query_row("SELECT COUNT(*) FROM thumbs", [], |r| r.get(0)).unwrap_or(0)
    }

    /// What needn't be made now: thumbnails made by this maker, with the orientation each was turned by (0 for any),
    /// and files tried lately with none found (any orientation).
    fn known(&self, now: i64) -> rusqlite::Result<HashMap<[u8; 32], u16>> {
        let db = self.db();
        let mut statement =
            db.prepare("SELECT sha256, orientation FROM thumbs WHERE maker=?1 UNION SELECT sha256, 0 FROM missing WHERE maker=?3 AND tried_at>?2")?;
        let rows = statement
            .query_map(params![MAKER_VERSION, now - RETRY_MISSING, missing_maker()], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.flatten().filter_map(|(b, o)| Some((b.try_into().ok()?, o as u16))).collect())
    }

    /// Those of `digests` there's neither a thumbnail of nor a note, lately, that none could be made.
    pub fn lacking(&self, digests: &[[u8; 32]], now: i64) -> rusqlite::Result<HashSet<[u8; 32]>> {
        // One look by key each: `known` reads everything kept.
        let db = self.db();
        let mut statement = db.prepare(
            "SELECT EXISTS(SELECT 1 FROM thumbs WHERE sha256=?1 AND maker=?2) \
             OR EXISTS(SELECT 1 FROM missing WHERE sha256=?1 AND maker=?4 AND tried_at>?3)",
        )?;
        let (since, missing) = (now - RETRY_MISSING, missing_maker());
        let mut lacking = HashSet::new();
        for digest in digests {
            if !statement.query_row(params![digest.as_slice(), MAKER_VERSION, since, missing], |r| r.get::<_, bool>(0))? {
                lacking.insert(*digest);
            }
        }
        Ok(lacking)
    }

    /// Keeps a thumbnail the cloud made (upright, as it makes them), or notes that it made none.
    pub fn keep_cloud(&self, sha256: &[u8; 32], picture: Option<&[u8]>, now: i64) -> rusqlite::Result<()> {
        let made = picture.and_then(|data| thumbnail::make(data, GRID_EDGE, QUALITY));
        let outcome = made.map_or(Outcome::None, |(jpeg, _, _)| Outcome::Made(jpeg, "cloud", 0));
        keep(&self.db(), sha256, outcome, now).map(|_| ())
    }

    /// Makes the thumbnail of a file downloaded to `full` to be read, while it's there, unless there is one: the cloud
    /// makes none of a video.
    pub fn make_downloaded(&self, full: &Path, wanted: &Wanted, now: i64, stop: &AtomicBool) -> rusqlite::Result<()> {
        if self.lacking(&[wanted.sha256], now)?.is_empty() {
            return Ok(());
        }
        // Left to the cloud, not noted, when nothing here makes one.
        match make_from(full, wanted, &|| stop.load(Ordering::SeqCst)) {
            Outcome::None => Ok(()),
            made => keep(&self.db(), &wanted.sha256, made, now).map(|_| ()),
        }
    }

    /// Forgets the thumbnails of these.
    pub fn forget(&self, digests: &HashSet<[u8; 32]>) -> rusqlite::Result<()> {
        let mut db = self.db();
        let transaction = db.transaction()?;
        for digest in digests {
            transaction.execute("DELETE FROM thumbs WHERE sha256=?1", params![digest.as_slice()])?;
            transaction.execute("DELETE FROM missing WHERE sha256=?1", params![digest.as_slice()])?;
        }
        transaction.commit()
    }

    /// Makes what `wanted` lacks (a photo in two folders once), then (when `complete`, so `wanted` is every file of
    /// every served folder read here) forgets thumbnails of content no longer in any of them, nor in `elsewhere` (what's
    /// served from the cloud).
    #[allow(clippy::too_many_arguments)]
    pub fn make(
        &self,
        roots: &Roots,
        wanted: &[Wanted],
        elsewhere: &HashSet<[u8; 32]>,
        complete: bool,
        now: i64,
        status: &Status,
        stop: &AtomicBool,
    ) -> rusqlite::Result<Made> {
        let mut made = Made::default();
        let known = self.known(now)?;
        let mut seen = HashSet::new();
        let current = |w: &Wanted| known.get(&w.sha256).is_some_and(|&o| o == 0 || o == w.orientation);
        let todo: Vec<&Wanted> = wanted.iter().filter(|w| seen.insert(w.sha256) && !current(w)).collect();
        status.phase(Phase::Thumbnails);
        status.progress(|p| p.thumbnails_to_make = todo.len());
        let next = AtomicUsize::new(0);
        let (send, receive) = mpsc::sync_channel::<(&Wanted, Outcome)>(64);
        std::thread::scope(|scope| -> rusqlite::Result<()> {
            for _ in 0..WORKERS {
                let send = send.clone();
                let (todo, next) = (&todo, &next);
                scope.spawn(move || loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let Some(wanted) = todo.get(next.fetch_add(1, Ordering::SeqCst)) else { return };
                    if send.send((wanted, make_one(roots, wanted, &|| stop.load(Ordering::SeqCst)))).is_err() {
                        return;
                    }
                });
            }
            drop(send);
            let db = self.db();
            db.execute_batch("BEGIN")?;
            let mut checkpoint = Instant::now();
            for (wanted, result) in receive {
                match keep(&db, &wanted.sha256, result, now)? {
                    Some(true) => made.made += 1,
                    Some(false) => made.missing += 1,
                    None => {}
                }
                status.progress(|p| p.thumbnails_made += 1);
                if checkpoint.elapsed() >= Duration::from_secs(5) {
                    db.execute_batch("COMMIT; BEGIN")?;
                    checkpoint = Instant::now();
                }
            }
            db.execute_batch("COMMIT")
        })?;
        made.stopped = stop.load(Ordering::SeqCst);
        if complete && !made.stopped {
            let keep: HashSet<[u8; 32]> = wanted.iter().map(|w| w.sha256).chain(elsewhere.iter().copied()).collect();
            let db = self.db();
            let all: Vec<Vec<u8>> = {
                let mut statement = db.prepare("SELECT sha256 FROM thumbs UNION SELECT sha256 FROM missing")?;
                let rows = statement.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
                rows.flatten().collect()
            };
            db.execute_batch("BEGIN")?;
            for digest in all.iter().filter(|d| <[u8; 32]>::try_from(d.as_slice()).map_or(true, |d| !keep.contains(&d))) {
                made.forgotten += db.execute("DELETE FROM thumbs WHERE sha256=?1", params![digest])?;
                db.execute("DELETE FROM missing WHERE sha256=?1", params![digest])?;
            }
            db.execute_batch("COMMIT")?;
        }
        Ok(made)
    }
}

/// Stores what became of one file: whether there's a thumbnail now, nil when it's left as it was.
fn keep(db: &Connection, sha256: &[u8; 32], outcome: Outcome, now: i64) -> rusqlite::Result<Option<bool>> {
    match outcome {
        Outcome::Made(jpeg, source, orientation) => {
            db.execute(
                "INSERT OR REPLACE INTO thumbs(sha256,jpeg,source,maker,orientation) VALUES(?1,?2,?3,?4,?5)",
                params![sha256.as_slice(), jpeg, source, MAKER_VERSION, orientation],
            )?;
            db.execute("DELETE FROM missing WHERE sha256=?1", params![sha256.as_slice()])?;
            Ok(Some(true))
        }
        Outcome::Changed => Ok(None),
        Outcome::None => {
            db.execute("INSERT OR REPLACE INTO missing(sha256,maker,tried_at) VALUES(?1,?2,?3)", params![sha256.as_slice(), missing_maker(), now])?;
            Ok(Some(false))
        }
    }
}

/// The thumbnail for one file, and where it came from: read only while the file is as the catalog read it.
fn make_one(roots: &Roots, wanted: &Wanted, stopped: &dyn Fn() -> bool) -> Outcome {
    match wanted.full_path(roots) {
        Some(full) => make_from(&full, wanted, stopped),
        None => Outcome::None,
    }
}

/// As `make_one`, for the file at `full`.
fn make_from(full: &Path, wanted: &Wanted, stopped: &dyn Fn() -> bool) -> Outcome {
    let Ok(file) = photos::open(full) else { return Outcome::None };
    if !wanted.is_as_read(&file) {
        return Outcome::Changed;
    }
    // Cut from the file: stored as the camera did, so turned upright here.
    let made = match wanted.input() {
        Some(input) => thumbnail::grid(&file, GRID_EDGE, QUALITY, WHOLE_READ_LIMIT)
            .and_then(|t| thumbnail::upright(&t, wanted.orientation, QUALITY))
            .map(|t| (t, if input == flock_media::preview::Input::Raw { "raw" } else { "jpeg" }, wanted.orientation)),
        None => None,
    };
    // On a Mac, its own frameworks: made upright, so turned by the photo's orientation. (Stored as turned by the
    // catalog's orientation even when the frameworks' stood: a sidecar read later differs, and makes it again.)
    // Elsewhere Synology Photos' (made upright) when it has one, else a video's frame by ffmpeg: the NAS's CPU spared.
    let system = || crate::platform::picture(&file, wanted, GRID_EDGE, QUALITY, stopped).map(|p| (p.jpeg, "system", wanted.orientation));
    let nas = || synology(full, wanted.modified_ns).map(|t| (t, "synology", 0));
    let made = match crate::platform::MAKES_PICTURES {
        true => made.or_else(system).or_else(nas),
        false => made.or_else(nas).or_else(system),
    };
    match made {
        // Stopped mid-way: nothing noted, so the next pass tries again.
        _ if !wanted.is_as_read(&file) || stopped() => Outcome::Changed,
        Some((jpeg, source, orientation)) => Outcome::Made(jpeg, source, orientation),
        None => Outcome::None,
    }
}

/// Synology Photos' thumbnail of a file, if it's newer than the file: its XL one made grid-sized, else its M one.
fn synology(full: &Path, modified_ns: i64) -> Option<Vec<u8>> {
    if let Some(data) = synology_thumbnail(full, modified_ns, SYNOLOGY_XL) {
        if let Some((thumb, _, _)) = thumbnail::make(&data, GRID_EDGE, QUALITY) {
            return Some(thumb);
        }
    }
    synology_thumbnail(full, modified_ns, SYNOLOGY_M).filter(|data| thumbnail::jpeg_size(data).is_some())
}

/// Synology Photos' largest thumbnail (1280 px on its long edge), made upright by the photo's own orientation.
pub const SYNOLOGY_XL: &str = "SYNOPHOTO_THUMB_XL.jpg";
/// Its 320 px one.
const SYNOLOGY_M: &str = "SYNOPHOTO_THUMB_M.jpg";
/// The largest Synology thumbnail read.
const SYNOLOGY_LIMIT: u64 = 16 << 20;

/// Where Synology Photos keeps a file's thumbnail `name`: `@eaDir/<file name>/` beside it.
fn synology_path(full: &Path, name: &str) -> Option<std::path::PathBuf> {
    Some(full.parent()?.join("@eaDir").join(full.file_name()?).join(name))
}

/// Synology Photos' thumbnail `name` of the file at `full`, only when it's newer than the file (whose modification
/// time is `modified_ns`), so a replaced photo never shows its old picture.
pub fn synology_thumbnail(full: &Path, modified_ns: i64, name: &str) -> Option<Vec<u8>> {
    let path = synology_path(full, name)?;
    // `@eaDir` and the file's folder in it must be folders, not links out of the photo folder (opening the thumbnail
    // refuses only a link in its last part).
    let folder = path.parent()?;
    if [folder, folder.parent()?].iter().any(|f| !std::fs::symlink_metadata(f).is_ok_and(|m| m.file_type().is_dir())) {
        return None;
    }
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || photos::modified_ns(&meta) < modified_ns || meta.len() > SYNOLOGY_LIMIT {
        return None;
    }
    photos::read_limited(&path, SYNOLOGY_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(w: u16, h: u16) -> Vec<u8> {
        let pixels = vec![100u8; w as usize * h as usize * 3];
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_makes_heic_and_video_thumbnails_with_its_own_frameworks() {
        let temp = std::env::temp_dir().join(format!("thumbs-system-{}", std::process::id()));
        let photos = temp.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format/photos");
        let mut wanted = Vec::new();
        for (index, (name, kind)) in [("offset.heic", MediaKind::Image), ("creationdate.mov", MediaKind::Video)].into_iter().enumerate() {
            std::fs::copy(fixtures.join(name), photos.join(name)).unwrap();
            let (size, modified_ns) = photos::stamp(&std::fs::File::open(photos.join(name)).unwrap()).unwrap();
            wanted.push(Wanted {
                folder: flock_protocol::Folder::Archive,
                path: name.into(),
                sha256: [index as u8 + 10; 32],
                kind,
                size,
                modified_ns,
                orientation: 1,
                orientation_known: true,
                width: None,
                height: None,
            });
        }
        let thumbs = Thumbnails::open(&temp.join("thumbs.sqlite")).unwrap();
        let made = thumbs
            .make(&Roots::archive(photos.clone()), &wanted, &HashSet::new(), true, 1000, &Status::new("h", "Mac", 0), &AtomicBool::new(false))
            .unwrap();
        assert_eq!((made.made, made.missing), (2, 0));
        for w in &wanted {
            let (width, height) = thumbnail::jpeg_size(&thumbs.get(&w.sha256).unwrap()).unwrap();
            assert!(width.max(height) <= GRID_EDGE && width > 0, "{}", w.path);
        }
        let _ = std::fs::remove_dir_all(temp);
    }

    /// Elsewhere than a Mac, a video's thumbnail is its frame by ffmpeg, upright by the video's rotation (the fixture
    /// is stored landscape and turned to portrait). Needs an `ffmpeg`: CI's Linux job installs one and sets
    /// `FLOCK_TEST_NEEDS_FFMPEG`, so there it can't be skipped.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn elsewhere_a_videos_thumbnail_is_its_frame_by_ffmpeg() {
        if crate::ffmpeg::program().is_none() {
            assert!(std::env::var_os("FLOCK_TEST_NEEDS_FFMPEG").is_none(), "no ffmpeg found");
            eprintln!("no ffmpeg: skipped");
            return;
        }
        let temp = std::env::temp_dir().join(format!("thumbs-ffmpeg-{}", std::process::id()));
        let photos = temp.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        let name = "rotated.mov";
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name), photos.join(name)).unwrap();
        let (size, modified_ns) = photos::stamp(&std::fs::File::open(photos.join(name)).unwrap()).unwrap();
        let wanted = Wanted {
            folder: flock_protocol::Folder::Archive,
            path: name.into(),
            sha256: [7; 32],
            kind: MediaKind::Video,
            size,
            modified_ns,
            orientation: 1,
            orientation_known: false,
            width: None,
            height: None,
        };
        let thumbs = Thumbnails::open(&temp.join("thumbs.sqlite")).unwrap();
        // Tried a moment ago with no ffmpeg: tried again at once now there is one, not a day later.
        thumbs
            .db()
            .execute("INSERT INTO missing(sha256,maker,tried_at) VALUES(?1,?2,999)", params![wanted.sha256.as_slice(), MAKER_VERSION * 2])
            .unwrap();
        let made = thumbs
            .make(
                &Roots::archive(photos.clone()),
                std::slice::from_ref(&wanted),
                &HashSet::new(),
                true,
                1000,
                &Status::new("h", "NAS", 0),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!((made.made, made.missing), (1, 0));
        let (width, height) = thumbnail::jpeg_size(&thumbs.get(&wanted.sha256).unwrap()).unwrap();
        assert!(height > width && height <= GRID_EDGE, "portrait, as the video plays: {width}x{height}");
        let _ = std::fs::remove_dir_all(temp);
    }

    #[test]
    fn makes_by_content_skips_what_it_has_and_forgets_whats_gone() {
        let temp = std::env::temp_dir().join(format!("thumbs-{}", std::process::id()));
        let photos = temp.join("photos");
        std::fs::create_dir_all(photos.join("@eaDir/clip.mov")).unwrap();
        std::fs::write(photos.join("a.jpg"), jpeg(800, 600)).unwrap();
        std::fs::write(photos.join("clip.mov"), b"not really a movie").unwrap();
        let thumbs = Thumbnails::open(&temp.join("thumbs.sqlite")).unwrap();
        let status = Status::new("h", "NAS", 0);
        let stop = AtomicBool::new(false);
        let stamp = |name: &str| photos::stamp(&std::fs::File::open(photos.join(name)).unwrap()).unwrap();
        let ((a_size, a_time), (clip_size, clip_time)) = (stamp("a.jpg"), stamp("clip.mov"));
        let a = Wanted {
            folder: flock_protocol::Folder::Archive,
            path: "a.jpg".into(),
            sha256: [1; 32],
            kind: MediaKind::Image,
            size: a_size,
            modified_ns: a_time,
            orientation: 1,
            orientation_known: true,
            width: None,
            height: None,
        };
        let clip = Wanted {
            folder: flock_protocol::Folder::Archive,
            path: "clip.mov".into(),
            sha256: [2; 32],
            kind: MediaKind::Video,
            size: clip_size,
            modified_ns: clip_time,
            orientation: 1,
            orientation_known: true,
            width: None,
            height: None,
        };
        // A file that changed since the catalog read it gets nothing, and isn't marked as having none.
        let changed = Wanted { size: a_size + 1, sha256: [3; 32], ..a.clone() };
        let made =
            thumbs.make(&Roots::archive(photos.clone()), std::slice::from_ref(&changed), &HashSet::new(), false, 1000, &status, &stop).unwrap();
        assert_eq!((made.made, made.missing), (0, 0));
        let made = thumbs.make(&Roots::archive(photos.clone()), &[a.clone(), clip.clone()], &HashSet::new(), true, 1000, &status, &stop).unwrap();
        assert_eq!((made.made, made.missing), (1, 1));
        assert_eq!(thumbnail::jpeg_size(&thumbs.get(&[1; 32]).unwrap()), Some((384, 288)));
        // Nothing is tried again the same day, even what had none.
        assert_eq!(
            thumbs.make(&Roots::archive(photos.clone()), &[a.clone(), clip.clone()], &HashSet::new(), true, 2000, &status, &stop).unwrap(),
            Made::default()
        );
        // A day later the one with none is tried again (Synology may have made its own by then).
        let made = thumbs
            .make(&Roots::archive(photos.clone()), &[a.clone(), clip.clone()], &HashSet::new(), true, 1001 + RETRY_MISSING, &status, &stop)
            .unwrap();
        assert_eq!((made.made, made.missing), (0, 1));
        // A file gone from a complete pass loses its thumbnail.
        let made = thumbs.make(&Roots::archive(photos.clone()), &[clip], &HashSet::new(), true, 3000, &status, &stop).unwrap();
        assert_eq!(made.forgotten, 1);
        assert!(thumbs.get(&[1; 32]).is_none());
        let _ = std::fs::remove_dir_all(temp);
    }

    #[test]
    fn a_turned_photos_thumbnail_comes_upright_and_is_made_again_when_its_turn_changes() {
        let temp = std::env::temp_dir().join(format!("thumbs-turn-{}", std::process::id()));
        let photos = temp.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::write(photos.join("p.jpg"), jpeg(800, 600)).unwrap();
        let thumbs = Thumbnails::open(&temp.join("thumbs.sqlite")).unwrap();
        let (status, stop) = (Status::new("h", "NAS", 0), AtomicBool::new(false));
        let (size, modified_ns) = photos::stamp(&std::fs::File::open(photos.join("p.jpg")).unwrap()).unwrap();
        let p = Wanted {
            folder: flock_protocol::Folder::Archive,
            path: "p.jpg".into(),
            sha256: [4; 32],
            kind: MediaKind::Image,
            size,
            modified_ns,
            orientation: 6,
            orientation_known: true,
            width: None,
            height: None,
        };
        assert_eq!(
            thumbs.make(&Roots::archive(photos.clone()), std::slice::from_ref(&p), &HashSet::new(), true, 1000, &status, &stop).unwrap().made,
            1
        );
        assert_eq!(thumbnail::jpeg_size(&thumbs.get(&[4; 32]).unwrap()), Some((288, 384)));
        assert_eq!(
            thumbs.make(&Roots::archive(photos.clone()), std::slice::from_ref(&p), &HashSet::new(), true, 1000, &status, &stop).unwrap().made,
            0
        );
        // A sidecar turned it back: made again, the same content.
        let flat = Wanted { orientation: 1, ..p };
        assert_eq!(
            thumbs.make(&Roots::archive(photos.clone()), std::slice::from_ref(&flat), &HashSet::new(), true, 1000, &status, &stop).unwrap().made,
            1
        );
        assert_eq!(thumbnail::jpeg_size(&thumbs.get(&[4; 32]).unwrap()), Some((384, 288)));
        let _ = std::fs::remove_dir_all(temp);
    }

    #[test]
    fn synologys_thumbnail_counts_only_when_newer_than_the_file() {
        let temp = std::env::temp_dir().join(format!("thumbs-syno-{}", std::process::id()));
        let photos = temp.join("photos");
        std::fs::create_dir_all(photos.join("@eaDir/x.heic")).unwrap();
        std::fs::write(photos.join("x.heic"), b"heic").unwrap();
        std::fs::write(photos.join("@eaDir/x.heic/SYNOPHOTO_THUMB_M.jpg"), jpeg(320, 240)).unwrap();
        let stamp = photos::modified_ns(&std::fs::metadata(photos.join("@eaDir/x.heic/SYNOPHOTO_THUMB_M.jpg")).unwrap());
        assert!(synology(&photos.join("x.heic"), stamp).is_some());
        assert!(synology(&photos.join("x.heic"), stamp + 1).is_none(), "a photo replaced after its thumbnail was made");
        let _ = std::fs::remove_dir_all(temp);
    }
}
