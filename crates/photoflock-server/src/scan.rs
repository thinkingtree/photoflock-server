//! A pass over the photo folder: every photo, RAW and video listed first, then read and hashed only when it changed.
//! The folder is only ever opened for reading; links are never followed, so nothing outside it is read either.
//!
//! A file that can't be read this pass (unreadable, mid-copy, or listed with an error) is never taken for deleted: what
//! the catalog read of it before is kept, and one never read before is left out until it can be. One that stays
//! unreadable keeps its last row for as long as it's listed.

use crate::catalog::{Catalog, Known};
use crate::photos::{modified_ns, open as open_read_only};
use crate::status::{Phase, Status};
use flock_format::hashes::{ContentHasher, ContentHashes};
use flock_format::media_kind::{is_ignored_name, kind_of_path, MediaKind};
use flock_media::sidecar;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What a pass found.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<(Known, MediaKind)>,
    /// Every folder was listed and the pass ran to its end: only then may what it found replace what was published (a
    /// folder that couldn't be listed, or an empty mount, must not read as its photos deleted).
    pub complete: bool,
    pub read: usize,
    pub reused: usize,
    pub bytes_hashed: u64,
    /// Files that changed while they were read (still being copied in): read again next pass.
    pub in_flux: usize,
    /// Files that couldn't be read: what was read of them before stands.
    pub unreadable: usize,
    /// The pass was asked to stop part way.
    pub stopped: bool,
    pub problems: Vec<String>,
}

impl Scan {
    /// After a complete scan, forgets what it didn't see; and when anything listed changed, moves the catalog's
    /// generation on (`Info` and the listing report it, and a device lists again when it moves). Returns how many were
    /// forgotten.
    pub fn settle(&self, catalog: &Catalog, pass: i64) -> usize {
        let forgotten = if self.complete { catalog.forget_unseen(pass).unwrap_or(0) } else { 0 };
        if self.read > 0 || forgotten > 0 {
            let _ = catalog.set_state("generation", Some(&pass.to_string()));
        }
        forgotten
    }

    /// What the served folder `folder` wants thumbnails and previews for: every file the scan found.
    pub fn wanted(&self, folder: flock_protocol::Folder) -> Vec<crate::thumbs::Wanted> {
        self.files
            .iter()
            .map(|(file, kind)| crate::thumbs::Wanted {
                folder,
                path: file.path.clone(),
                sha256: file.hashes.sha256,
                kind: *kind,
                size: file.size,
                modified_ns: file.modified_ns,
                orientation: file.facts.orientation.unwrap_or(1),
                orientation_known: file.facts.orientation.is_some(),
                width: file.facts.width,
                height: file.facts.height,
            })
            .collect()
    }
}

const CHUNK: usize = 1 << 20;
/// How often what's been read is committed to the catalog, so a stopped pass keeps it.
const CHECKPOINT: Duration = Duration::from_secs(5);

/// A file as listed: what it is now, before it's read.
struct Listed {
    path: String,
    kind: MediaKind,
    size: i64,
    modified_ns: i64,
    inode: i64,
    /// A RAW's sidecar: its name and stamp.
    sidecar: Option<(String, String)>,
}

/// Why a file wasn't read this pass.
enum Skipped {
    Unreadable(String),
    InFlux,
    Stopped,
}

/// Streams the file through SHA-256 and Dropbox's content hash, stopping early when asked.
fn hash(file: &mut File, stop: &AtomicBool) -> Result<(ContentHashes, u64), Skipped> {
    let mut hasher = ContentHasher::new();
    let mut buffer = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err(Skipped::Stopped);
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Skipped::Unreadable(e.to_string())),
        };
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((hasher.finalize(), total))
}

/// Reads and hashes a whole file that no folder lists (one downloaded from the cloud): its hashes, its facts (no
/// sidecar), and how many bytes it held.
pub fn read_whole(file: &mut File, stop: &AtomicBool) -> Result<(ContentHashes, flock_media::MediaFacts, u64), String> {
    use std::io::{Seek, SeekFrom};
    let facts = flock_media::read(&*file);
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    match hash(file, stop) {
        Ok((hashes, bytes)) => Ok((hashes, facts, bytes)),
        Err(Skipped::Stopped) => Err("stopped".into()),
        Err(Skipped::Unreadable(problem)) => Err(problem),
        Err(Skipped::InFlux) => Err("changed while it was read".into()),
    }
}

/// Whether a folder's entries include anything but hidden and system names (`is_ignored_name`).
pub fn holds_more_than_hidden(mut entries: fs::ReadDir) -> bool {
    entries.any(|e| e.is_ok_and(|e| !flock_format::media_kind::is_ignored_name(&e.file_name().to_string_lossy())))
}

pub fn scan(root: &Path, catalog: &Catalog, pass: i64, status: &Status, stop: &AtomicBool) -> Scan {
    let mut scan = Scan { complete: true, ..Default::default() };
    // Hidden and system names don't count: a library's mirror always holds its `.photoflock`.
    match fs::read_dir(root).map(|entries| !holds_more_than_hidden(entries)) {
        Ok(true) => {
            scan.complete = false;
            scan.problems.push(format!("{} is empty: is the photo folder mounted?", root.display()));
            return scan;
        }
        Err(e) => {
            scan.complete = false;
            scan.problems.push(format!("{}: {e}", root.display()));
            return scan;
        }
        Ok(false) => {}
    }
    status.phase(Phase::Listing);
    let mut listed = Vec::new();
    let mut unknown = Vec::new();
    walk(root, "", &mut listed, &mut unknown, &mut scan, status, stop);

    let _ = catalog.begin();
    // Listed with an error: what was read before stands.
    for path in unknown {
        scan.unreadable += 1;
        keep_previous(&path, catalog, pass, &mut scan);
    }
    let mut changed = Vec::new();
    for file in listed {
        let stamp = file.sidecar.as_ref().map(|s| s.1.as_str()).unwrap_or("");
        match catalog.current(&file.path, file.size, file.modified_ns, file.inode, stamp) {
            Ok(Some(known)) => {
                let _ = catalog.touch(&file.path, pass);
                scan.reused += 1;
                scan.files.push((known, file.kind));
            }
            _ => changed.push(file),
        }
    }
    status.progress(|p| {
        p.reused = scan.reused;
        p.unreadable = scan.unreadable;
        p.to_read = changed.len();
        p.to_read_bytes = changed.iter().map(|f| f.size.max(0) as u64).sum();
        p.reading_since = Some(Instant::now());
    });

    status.phase(Phase::Reading);
    let mut checkpoint = Instant::now();
    for file in changed {
        if stop.load(Ordering::SeqCst) {
            scan.stopped = true;
            break;
        }
        let size = file.size.max(0) as u64;
        match read(root, &file, &mut scan, stop) {
            Ok((known, bytes)) => {
                let _ = catalog.record(&known, pass);
                scan.read += 1;
                scan.files.push((known, file.kind));
                status.progress(|p| {
                    p.read += 1;
                    p.read_bytes += bytes;
                });
            }
            Err(skipped) => {
                match skipped {
                    Skipped::Unreadable(problem) => {
                        scan.problems.push(format!("{}: {problem}", file.path));
                        scan.unreadable += 1;
                    }
                    Skipped::InFlux => scan.in_flux += 1,
                    Skipped::Stopped => scan.stopped = true,
                }
                keep_previous(&file.path, catalog, pass, &mut scan);
                status.progress(|p| {
                    p.unreadable = scan.unreadable;
                    p.in_flux = scan.in_flux;
                    p.to_read = p.to_read.saturating_sub(1);
                    p.to_read_bytes = p.to_read_bytes.saturating_sub(size);
                });
            }
        }
        if checkpoint.elapsed() >= CHECKPOINT {
            let _ = catalog.checkpoint();
            checkpoint = Instant::now();
        }
    }
    let _ = catalog.commit();
    if scan.stopped || stop.load(Ordering::SeqCst) {
        scan.stopped = true;
        scan.complete = false;
    }
    scan.files.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    scan
}

/// Keeps what the catalog read of `path` before, if anything, as this pass's.
fn keep_previous(path: &str, catalog: &Catalog, pass: i64, scan: &mut Scan) {
    if let (Ok(Some(known)), Some(kind)) = (catalog.previous(path), kind_of_path(path)) {
        let _ = catalog.touch(path, pass);
        scan.files.push((known, kind));
    }
}

/// On Windows, what the system keeps in a folder for itself, hidden and marked as the system's: a drive's
/// `$RECYCLE.BIN` (deleted photos) and `System Volume Information` (which only the system may list), `desktop.ini`.
/// Never photos, and never read. Nothing elsewhere.
fn is_system_entry(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
        let both = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
        let name = entry.file_name();
        name.eq_ignore_ascii_case("$RECYCLE.BIN")
            || name.eq_ignore_ascii_case("System Volume Information")
            || entry.metadata().is_ok_and(|m| m.file_attributes() & both == both)
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

fn walk(root: &Path, relative: &str, listed: &mut Vec<Listed>, unknown: &mut Vec<String>, scan: &mut Scan, status: &Status, stop: &AtomicBool) {
    if stop.load(Ordering::SeqCst) {
        scan.stopped = true;
        scan.complete = false;
        return;
    }
    let folder = flock_store::paths::native_join(root, relative);
    let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(e) => {
            scan.complete = false;
            scan.problems.push(format!("{relative}: {e}"));
            return;
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) if is_system_entry(&entry) => {}
            Ok(entry) => names.push(entry),
            Err(e) => {
                scan.complete = false;
                scan.problems.push(format!("{relative}: {e}"));
            }
        }
    }
    names.sort_by_key(|e| e.file_name());
    // Names by their lowercase form, for sidecars: the Mac finds `img_1.Xmp` through a case-insensitive file system.
    let mut present: HashMap<String, String> = HashMap::new();
    for name in names.iter().filter_map(|e| e.file_name().into_string().ok()) {
        present.entry(name.to_lowercase()).or_insert(name);
    }
    let join = |name: &str| if relative.is_empty() { name.to_string() } else { format!("{relative}/{name}") };
    for entry in names {
        let Ok(name) = entry.file_name().into_string() else {
            // Never publishable (the format's paths are UTF-8), so never published before either.
            scan.problems.push(format!("{relative}: a name that isn't UTF-8, left out"));
            continue;
        };
        if is_ignored_name(&name) {
            continue;
        }
        let path = join(&name);
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) => {
                scan.problems.push(format!("{path}: {e}"));
                unknown.push(path);
                continue;
            }
        };
        if kind.is_dir() {
            walk(root, &path, listed, unknown, scan, status, stop);
            continue;
        }
        // Links are left alone: one could lead out of the folder, or around in it.
        if !kind.is_file() {
            continue;
        }
        let media = match kind_of_path(&path) {
            Some(MediaKind::Sidecar) | None => continue,
            Some(media) => media,
        };
        let meta = match fs::symlink_metadata(flock_store::paths::native_join(root, &path)) {
            Ok(meta) => meta,
            Err(e) => {
                scan.problems.push(format!("{path}: {e}"));
                unknown.push(path);
                continue;
            }
        };
        let sidecar = (media == MediaKind::Raw)
            .then(|| sidecar::names(&name).into_iter().find_map(|candidate| present.get(&candidate.to_lowercase()).cloned()))
            .flatten()
            .and_then(|candidate| {
                let meta = fs::symlink_metadata(flock_store::paths::native_join(root, &join(&candidate))).ok().filter(|m| m.is_file())?;
                let stamp = format!("{candidate}|{}|{}", meta.len(), modified_ns(&meta));
                Some((candidate, stamp))
            });
        let file =
            Listed { path, kind: media, size: meta.len() as i64, modified_ns: modified_ns(&meta), inode: crate::photos::file_number(&meta), sidecar };
        status.progress(|p| {
            p.listed += 1;
            p.listed_bytes += file.size.max(0) as u64;
        });
        listed.push(file);
    }
}

/// Reads and hashes one changed file, with its sidecar applied: what the catalog keeps, and the bytes hashed.
fn read(root: &Path, file: &Listed, scan: &mut Scan, stop: &AtomicBool) -> Result<(Known, u64), Skipped> {
    let full = flock_store::paths::native_join(root, &file.path);
    let mut handle = open_read_only(&full).map_err(|e| Skipped::Unreadable(e.to_string()))?;
    let mut facts = flock_media::read(&handle);
    if let Some((name, _)) = &file.sidecar {
        let path = full.parent().unwrap_or(root).join(name);
        let mut data = Vec::new();
        open_read_only(&path)
            .and_then(|f| f.take(sidecar::MAX_SIZE + 1).read_to_end(&mut data))
            .map_err(|e| Skipped::Unreadable(format!("sidecar {name}: {e}")))?;
        if data.len() as u64 <= sidecar::MAX_SIZE {
            facts.apply(&sidecar::read(&data));
        }
    }
    let hashed = hash(&mut handle, stop);
    let after = handle.metadata();
    let (hashes, bytes) = hashed?;
    scan.bytes_hashed += bytes;
    if after.map(|m| (m.len() as i64, modified_ns(&m))).ok() != Some((file.size, file.modified_ns)) || bytes as i64 != file.size {
        return Err(Skipped::InFlux);
    }
    let sidecar = file.sidecar.as_ref().map(|s| s.1.clone()).unwrap_or_default();
    Ok((Known { path: file.path.clone(), size: file.size, modified_ns: file.modified_ns, inode: file.inode, sidecar, hashes, facts }, bytes))
}
