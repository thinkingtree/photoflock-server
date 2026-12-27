//! The storage a `.photoflock` folder lives on. `LocalStore` is a folder on a local or mounted file system (the NAS's
//! own volume, inside the container); another backend (a cloud API) would implement the same trait.

use crate::{Result, StoreError};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// The extension of every temporary file the store makes, for a sync client's filter.
pub const TEMPORARY_EXTENSION: &str = "photoflock-tmp";

/// A file in the library's own folder (the one holding `.photoflock`), as a cloud storage lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudFile {
    /// Relative to the library's folder, `/`-separated, built from the names as stored.
    pub path: String,
    /// Each nil when the storage listed the file without it (a cloud document that isn't a download, say): such a
    /// file can't be told the same as another, so nothing is taken from a copy of it.
    pub size: Option<i64>,
    /// The modification time the uploading client gave (seconds): what a synced copy's files carry.
    pub modified: Option<i64>,
    /// The storage's own content hash, lowercase hex (Dropbox's).
    pub content_hash: Option<String>,
}

/// Where a `cloud_download` goes: the file, the size the listing gave (how long it may take), and the flag that stops
/// it part way.
#[derive(Clone, Copy)]
pub struct Download<'a> {
    pub file: &'a std::fs::File,
    pub size: u64,
    pub stop: &'a std::sync::atomic::AtomicBool,
}

/// A folder of the cloud account the library is in, read beside the library: its own folder, or another the photos
/// arrive in (`/Camera Uploads`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudFolder<'a> {
    /// The folder holding this `.photoflock`, everything under it.
    Library,
    /// Another folder of the account, by its path from the account's top (`/Camera Uploads`).
    Other(&'a str),
}

/// A file of a cloud folder, opened (`Store::cloud_open`).
pub struct CloudBody {
    /// The storage's content hash of what's read, lowercase hex: which content this is, known before any of it is read.
    pub content_hash: Option<String>,
    pub reader: Box<dyn std::io::Read + Send>,
}

/// A small picture of a file of a cloud folder, as the storage made it: upright, a JPEG.
pub struct CloudPicture {
    /// The content it's a picture of, as `CloudFile::content_hash`.
    pub content_hash: Option<String>,
    pub jpeg: Vec<u8>,
}

/// Paths are relative to the store and `/`-separated.
pub trait Store: Send + Sync {
    /// The file's bytes; nil when there's no file.
    fn data(&self, path: &str) -> Result<Option<Vec<u8>>>;
    /// Writes `data` at `path` atomically: a reader sees the old file or the new one, never part of one.
    fn write(&self, path: &str, data: &[u8]) -> Result<()>;
    /// Creates `path` holding `data` only if nothing is there; false when something is.
    fn create_exclusively(&self, path: &str, data: &[u8]) -> Result<bool>;
    /// Moves the file at `path` aside and returns what it held; nil when it was already gone.
    fn retire(&self, path: &str) -> Result<Option<Vec<u8>>>;
    /// Removes a file, or a folder and everything in it; nothing when there's none.
    fn remove(&self, path: &str) -> Result<()>;
    /// The regular files under `folder`, relative to it, sorted, hidden names (and everything under them) left out.
    fn files(&self, folder: &str) -> Result<Vec<String>>;
    /// The names directly in `folder`, hidden ones left out; empty when there's no folder.
    fn names(&self, folder: &str) -> Result<Vec<String>>;
    /// When the file last changed where it's stored (a folder's `st_ctime`, Dropbox's `server_modified`), which a sync
    /// client can't backdate; nil when there's no file. An error is never taken for "no file" or "long ago".
    fn changed_at(&self, path: &str) -> Result<Option<i64>>;
    /// Removes empty folders under `folder` (one holding only `.DS_Store` counts), deepest first; not `folder` itself.
    fn remove_empty_folders(&self, folder: &str);
    /// Holds the folder's writer lock while `body` runs: other threads and other processes on this host wait.
    fn locked(&self, folder: &str, body: &mut dyn FnMut() -> Result<()>) -> Result<()>;
    /// Writes `new` at `path` (or removes the file, for nil) only while it still holds `expected`; false, changing
    /// nothing, when it doesn't. For a file other devices may replace meanwhile (a lease): a store that can make the
    /// change conditional on what was read (Dropbox's revisions) does; a folder checks just before.
    fn replace_if(&self, path: &str, expected: &[u8], new: Option<&[u8]>) -> Result<bool> {
        if self.data(path)?.as_deref() != Some(expected) {
            return Ok(false);
        }
        match new {
            Some(data) => self.write(path, data)?,
            None => self.remove(path)?,
        }
        Ok(true)
    }
    /// Whether a lease's file stays here when it's given back, marked as ended, and is taken again by replacing it: for
    /// storage that tells people about every file deleted (Dropbox, which has no way to mute that). Only for storage
    /// whose `replace_if` is one step, so two devices replacing an ended lease can't both succeed. Elsewhere the file is
    /// removed, and taking a lease creates it.
    fn keeps_lease_files(&self) -> bool {
        false
    }
    /// The files under `folder` (as `files`, keyed in lower case) with Dropbox's `content_hash` of each, from one
    /// listing: a writer checks the bytes it would write are there without downloading them. Nil for storage whose
    /// listing has no such hash (a folder on disk, which a writer reads back cheaply instead).
    fn content_hashes(&self, _folder: &str) -> Result<Option<std::collections::HashMap<String, String>>> {
        Ok(None)
    }
    /// Every file in `folder` and under it, hidden names and what's under them left out, as a cloud storage lists them
    /// with their content hashes: what a mirror of the library is checked against, and what's read of a folder with
    /// no copy on the NAS. Nil for storage that keeps no such listing (a folder on disk), and for a folder that isn't
    /// there. Read-only.
    fn cloud_files(&self, folder: CloudFolder) -> Result<Option<Vec<CloudFile>>> {
        let _ = folder;
        Ok(None)
    }
    /// Whether this storage is a cloud account that lists folders (`cloud_files`), so its other folders can be read
    /// through it: false for a folder on disk, whose `cloud_files` is always nil.
    fn keeps_cloud_listing(&self) -> bool {
        false
    }
    /// Downloads the file at `path` (as `cloud_files` lists it) in `folder` into `to`, from its start: false when it's
    /// gone. Read-only, and refused by storage that keeps no listing.
    fn cloud_download(&self, folder: CloudFolder, path: &str, to: Download) -> Result<bool> {
        let _ = (folder, path, to);
        Err(StoreError::Refused("this storage doesn't download files".into()))
    }
    /// Opens the file at `path` (as `cloud_files` lists it) in `folder`, or `range` of its bytes, to be read as it
    /// arrives and kept nowhere; nil when it's gone. Read-only, as `cloud_download`.
    fn cloud_open(&self, folder: CloudFolder, path: &str, range: Option<std::ops::Range<u64>>) -> Result<Option<CloudBody>> {
        let _ = (folder, path, range);
        Err(StoreError::Refused("this storage doesn't open files".into()))
    }
    /// The storage's own small pictures of the files at `paths` in `folder`, in order, without downloading the files:
    /// nil for one it makes none of, and an error for one it may have another time. As many as are asked for; the
    /// storage's calls are batched here.
    fn cloud_pictures(&self, folder: CloudFolder, paths: &[&str]) -> Result<Vec<Result<Option<CloudPicture>>>> {
        let _ = folder;
        Ok(paths.iter().map(|_| Ok(None)).collect())
    }
    /// The path of the folder holding this `.photoflock` from the cloud account's top ("" for the top itself); nil for
    /// storage that isn't a cloud account.
    fn cloud_library_folder(&self) -> Option<String> {
        None
    }
}

/// A `.photoflock` folder on a file system.
#[derive(Clone)]
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    /// The store at `root`, which must be a folder (not a link to one).
    pub fn open(root: &Path) -> Result<LocalStore> {
        let meta = fs::symlink_metadata(root)?;
        if !meta.is_dir() {
            return Err(StoreError::UnsafePath(root.display().to_string()));
        }
        Ok(LocalStore { root: root.to_path_buf() })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where `path` is, once it's known to stay inside the store: no `..`, no absolute path, and no symbolic link on the
    /// way (one planted in the folder must never lead a write into the photos or anywhere else).
    fn resolve(&self, path: &str) -> Result<PathBuf> {
        let relative = Path::new(path);
        let unsafe_path = || StoreError::UnsafePath(path.to_string());
        if path.is_empty() || path.contains('\0') || relative.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(unsafe_path());
        }
        // On Windows `\` separates too, and a name like `a.json:x` or `NUL` isn't a file of its own.
        if cfg!(windows) && !crate::paths::is_native_relative(path) {
            return Err(unsafe_path());
        }
        let mut full = self.root.clone();
        for component in relative.components() {
            full.push(component);
            match fs::symlink_metadata(&full) {
                Ok(meta) if meta.file_type().is_symlink() => return Err(unsafe_path()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(crate::paths::native_join(&self.root, path))
    }

    fn make_parent(&self, full: &Path) -> Result<()> {
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }

    /// A hidden temporary file at the store's top level: `.tmp-<UUID>.photoflock-tmp`. The `.tmp-` prefix is the Mac's,
    /// so the Mac's sweep of leftover temporary files removes one a crash left. The extension is the helper's own, so a sync client
    /// mirroring the folder (Synology Cloud Sync) can be told to skip these by extension and never upload one caught
    /// before its rename. Removed when dropped unless renamed away.
    fn temporary(&self, kind: &str) -> Temporary {
        Temporary(self.root.join(format!(".tmp-{kind}{}.{TEMPORARY_EXTENSION}", uuid::Uuid::new_v4().to_string().to_uppercase())))
    }
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Makes a rename in `folder` durable. Windows has no handle to a folder to sync: NTFS logs the rename itself.
fn sync_folder(folder: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = fs::File::open(folder) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = folder;
}

/// A new file only this system's user and its administrators can change (0644 on Unix); on Windows the folder's
/// permissions are inherited.
fn create_new(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o644);
    options.open(path)
}

/// `fs::rename` over an existing file. On Windows the replace fails while another program holds the file open
/// without sharing its deletion (a virus scanner, the search indexer, a sync client reading it): access denied, or a
/// sharing or lock violation. Retried for a few seconds.
pub fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut wait = std::time::Duration::from_millis(20);
        let mut waited = std::time::Duration::ZERO;
        loop {
            match fs::rename(from, to) {
                // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
                Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) && waited < std::time::Duration::from_secs(5) => {
                    std::thread::sleep(wait);
                    waited += wait;
                    wait = (wait * 2).min(std::time::Duration::from_millis(500));
                }
                other => return other,
            }
        }
    }
    #[cfg(not(windows))]
    fs::rename(from, to)
}

/// When `path` last changed where it's stored, in seconds: Unix's `st_ctime` (set by the system on any change, never
/// by a program copying a file in), or NTFS's change time, which the system sets the same way but a program with
/// the right to write a file's attributes could set too (no sync client does). A file system that keeps none (0) is
/// an error, never "long ago".
fn change_time(path: &Path) -> io::Result<i64> {
    #[cfg(unix)]
    {
        Ok(fs::symlink_metadata(path)?.ctime())
    }
    #[cfg(windows)]
    {
        windows::change_time(path)
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };

    /// 100-nanosecond intervals between 1601 and 1970.
    const UNIX_EPOCH: i64 = 116_444_736_000_000_000;

    pub fn change_time(path: &Path) -> io::Result<i64> {
        // Attributes only, of the file or folder itself (a link isn't followed), sharing everything.
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the buffer is a FILE_BASIC_INFO of the size given, for a handle this function owns.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut info as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.ChangeTime <= 0 {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "no change time kept here"));
        }
        Ok(info.ChangeTime.saturating_sub(UNIX_EPOCH).div_euclid(10_000_000))
    }
}

fn walk(base: &Path, relative: &str, into: &mut Vec<String>) -> io::Result<()> {
    let folder = if relative.is_empty() { base.to_path_buf() } else { base.join(relative) };
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let path = if relative.is_empty() { name } else { format!("{relative}/{name}") };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(base, &path, into)?;
        } else if kind.is_file() {
            into.push(path);
        }
    }
    Ok(())
}

/// In-process locks by folder, beside `flock` (which a process holds once however many threads ask).
static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(Default::default);

/// The in-process lock for `key`, shared by every store and lease in this process that names the same key.
pub fn keyed_lock(key: PathBuf) -> Arc<Mutex<()>> {
    LOCKS.lock().unwrap().entry(key).or_default().clone()
}

impl Store for LocalStore {
    fn data(&self, path: &str) -> Result<Option<Vec<u8>>> {
        match fs::read(self.resolve(path)?) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        let destination = self.resolve(path)?;
        self.make_parent(&destination)?;
        let temporary = self.temporary("");
        let mut file = create_new(&temporary.0)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        rename_over(&temporary.0, &destination)?;
        if let Some(parent) = destination.parent() {
            sync_folder(parent);
        }
        Ok(())
    }

    fn create_exclusively(&self, path: &str, data: &[u8]) -> Result<bool> {
        let destination = self.resolve(path)?;
        self.make_parent(&destination)?;
        let mut file = match create_new(&destination) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        // One write of a small file, so a reader sees all of it or (for an instant) an empty file.
        if let Err(e) = file.write_all(data).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&destination);
            return Err(e.into());
        }
        Ok(true)
    }

    fn retire(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let source = self.resolve(path)?;
        // Named like a temporary write, so a crash before the unlink is cleaned up by the Mac's sweep of leftover temporary files.
        let retired = self.temporary("retired-");
        match rename_over(&source, &retired.0) {
            Ok(()) => Ok(Some(fs::read(&retired.0)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn remove(&self, path: &str) -> Result<()> {
        let full = self.resolve(path)?;
        let result = match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&full),
            Ok(_) => fs::remove_file(&full),
            Err(e) => Err(e),
        };
        match result {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    fn files(&self, folder: &str) -> Result<Vec<String>> {
        let full = self.resolve(folder)?;
        let mut found = Vec::new();
        match walk(&full, "", &mut found) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        found.sort();
        Ok(found)
    }

    fn names(&self, folder: &str) -> Result<Vec<String>> {
        let full = if folder.is_empty() { self.root.clone() } else { self.resolve(folder)? };
        let entries = match fs::read_dir(full) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut names: Vec<String> = entries.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| !n.starts_with('.')).collect();
        names.sort();
        Ok(names)
    }

    fn changed_at(&self, path: &str) -> Result<Option<i64>> {
        match change_time(&self.resolve(path)?) {
            Ok(changed) => Ok(Some(changed)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn remove_empty_folders(&self, folder: &str) {
        let Ok(base) = self.resolve(folder) else { return };
        let mut folders = Vec::new();
        fn collect(folder: &Path, into: &mut Vec<PathBuf>) {
            let Ok(entries) = fs::read_dir(folder) else { return };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    into.push(entry.path());
                    collect(&entry.path(), into);
                }
            }
        }
        collect(&base, &mut folders);
        folders.sort_by_key(|f| std::cmp::Reverse(f.as_os_str().len()));
        for folder in folders {
            let Ok(entries) = fs::read_dir(&folder) else { continue };
            let names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
            if names.iter().all(|n| n == ".DS_Store") {
                let _ = fs::remove_dir_all(&folder);
            }
        }
    }

    fn locked(&self, folder: &str, body: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        let full = self.resolve(folder)?;
        fs::create_dir_all(&full)?;
        let lock = keyed_lock(full.clone());
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        // Best effort, as on the Mac: a file system without `flock` still has the in-process lock. Windows locks no
        // folder, so there only the in-process lock is held (one server per library on a host).
        #[cfg(unix)]
        {
            let handle = fs::File::open(&full)?;
            let locked = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&handle), libc::LOCK_EX) } == 0;
            let result = body();
            if locked {
                unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&handle), libc::LOCK_UN) };
            }
            result
        }
        #[cfg(not(unix))]
        body()
    }
}

/// Which paths a [`ScopedStore`] may change. A folder it allows, it allows with everything in it: a rule is a path or
/// a folder, never a pattern inside one.
pub type Writable = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A store that reads everything but changes only the paths `writable` allows: what a device may write in a shared
/// library (its own device file and folders) is enforced here, beneath every writer, whatever the storage. A refused
/// change is [`StoreError::NotWritable`] and never reaches the storage.
pub struct ScopedStore {
    inner: Arc<dyn Store>,
    writable: Writable,
}

impl ScopedStore {
    pub fn new(inner: Arc<dyn Store>, writable: Writable) -> ScopedStore {
        ScopedStore { inner, writable }
    }

    /// A store that changes nothing: what a reader holds.
    pub fn read_only(inner: Arc<dyn Store>) -> ScopedStore {
        ScopedStore::new(inner, Arc::new(|_: &str| false))
    }

    fn check(&self, path: &str) -> Result<()> {
        if (self.writable)(path) {
            Ok(())
        } else {
            Err(StoreError::NotWritable(path.to_string()))
        }
    }
}

impl Store for ScopedStore {
    fn data(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.inner.data(path)
    }
    fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        self.check(path)?;
        self.inner.write(path, data)
    }
    fn create_exclusively(&self, path: &str, data: &[u8]) -> Result<bool> {
        self.check(path)?;
        self.inner.create_exclusively(path, data)
    }
    fn retire(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.check(path)?;
        self.inner.retire(path)
    }
    fn remove(&self, path: &str) -> Result<()> {
        self.check(path)?;
        self.inner.remove(path)
    }
    fn files(&self, folder: &str) -> Result<Vec<String>> {
        self.inner.files(folder)
    }
    fn names(&self, folder: &str) -> Result<Vec<String>> {
        self.inner.names(folder)
    }
    fn changed_at(&self, path: &str) -> Result<Option<i64>> {
        self.inner.changed_at(path)
    }
    fn remove_empty_folders(&self, folder: &str) {
        if (self.writable)(folder) {
            self.inner.remove_empty_folders(folder);
        }
    }
    /// Only for a folder this store may write: a folder's lock can make the folder.
    fn locked(&self, folder: &str, body: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        self.check(folder)?;
        self.inner.locked(folder, body)
    }
    fn replace_if(&self, path: &str, expected: &[u8], new: Option<&[u8]>) -> Result<bool> {
        self.check(path)?;
        self.inner.replace_if(path, expected, new)
    }
    fn content_hashes(&self, folder: &str) -> Result<Option<std::collections::HashMap<String, String>>> {
        self.check(folder)?;
        self.inner.content_hashes(folder)
    }
    fn cloud_files(&self, folder: CloudFolder) -> Result<Option<Vec<CloudFile>>> {
        self.inner.cloud_files(folder)
    }
    fn keeps_lease_files(&self) -> bool {
        self.inner.keeps_lease_files()
    }
    fn keeps_cloud_listing(&self) -> bool {
        self.inner.keeps_cloud_listing()
    }
    fn cloud_download(&self, folder: CloudFolder, path: &str, to: Download) -> Result<bool> {
        self.inner.cloud_download(folder, path, to)
    }
    fn cloud_open(&self, folder: CloudFolder, path: &str, range: Option<std::ops::Range<u64>>) -> Result<Option<CloudBody>> {
        self.inner.cloud_open(folder, path, range)
    }
    fn cloud_pictures(&self, folder: CloudFolder, paths: &[&str]) -> Result<Vec<Result<Option<CloudPicture>>>> {
        self.inner.cloud_pictures(folder, paths)
    }
    fn cloud_library_folder(&self) -> Option<String> {
        self.inner.cloud_library_folder()
    }
}
