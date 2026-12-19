//! The only way the helper reads the photo folder: read-only, never through a link, without updating access times
//! where the system allows, and (for what the API serves) only inside the folder.

use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The folders the helper serves, each with where it is: the Archive, the library's own photos, or both
/// (`Config::served`). Thumbnails, previews and the API find a photo's file by its folder and its path in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Roots(Vec<(flock_protocol::Folder, PathBuf)>);

impl Roots {
    /// The folders given a place, in `Folder` order.
    pub fn new(folders: impl IntoIterator<Item = (flock_protocol::Folder, Option<PathBuf>)>) -> Roots {
        let mut roots: Vec<_> = folders.into_iter().filter_map(|(folder, root)| Some((folder, root?))).collect();
        roots.sort_by_key(|(folder, _)| *folder);
        roots.dedup_by_key(|(folder, _)| *folder);
        Roots(roots)
    }

    /// The Archive alone, at `root`.
    pub fn archive(root: PathBuf) -> Roots {
        Roots::new([(flock_protocol::Folder::Archive, Some(root))])
    }

    pub fn get(&self, folder: flock_protocol::Folder) -> Option<&Path> {
        self.0.iter().find(|(f, _)| *f == folder).map(|(_, root)| root.as_path())
    }

    pub fn iter(&self) -> impl Iterator<Item = (flock_protocol::Folder, &Path)> {
        self.0.iter().map(|(folder, root)| (*folder, root.as_path()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The largest file read whole: a JPEG a thumbnail is made from. Anything larger is read only in parts.
pub const WHOLE_READ_LIMIT: u64 = 64 << 20;
/// The largest embedded preview read.
pub const PREVIEW_LIMIT: u64 = 64 << 20;

#[cfg(target_os = "linux")]
const NOATIME: i32 = libc::O_NOATIME;
#[cfg(all(unix, not(target_os = "linux")))]
const NOATIME: i32 = 0;

/// Opens a plain file read-only, never through a link (its last component), without updating its access time where
/// the system allows. Opened without blocking, so a pipe or device put where a photo was can't hang the reader; refused
/// unless it's a plain file, then read as usual.
#[cfg(unix)]
pub fn open(path: &Path) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags | NOATIME)
        .open(path)
        .or_else(|_| fs::OpenOptions::new().read(true).custom_flags(flags).open(path))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a plain file"));
    }
    // SAFETY: fcntl on a descriptor this function owns.
    let status = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if status < 0 || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, status & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// On Windows: opened sharing reading, writing and deletion with other programs (std's default), so the server never
/// holds up a copy or a delete. The file itself is opened, not what a link (symbolic link or junction) points to;
/// another kind of reparse point (a deduplicated file, a cloud file) is no link, and is opened through, then checked
/// to be the same file (so a link swapped in between the two opens is refused).
#[cfg(windows)]
pub fn open(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};
    let file = fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    let meta = file.metadata()?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a link"));
    }
    let file = if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let through = fs::OpenOptions::new().read(true).open(path)?;
        if file_id(&file).is_none() || file_id(&file) != file_id(&through) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "changed while it was opened"));
        }
        through
    } else {
        file
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a plain file"));
    }
    Ok(file)
}

/// The volume and file index of an open file: which file it is, whatever path reached it.
#[cfg(windows)]
fn file_id(file: &File) -> Option<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the structure is the one the call fills, for a handle the caller owns.
    (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0).then_some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// The modification time in nanoseconds since 1970, as the catalog records it.
#[cfg(unix)]
pub fn modified_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec())
}

/// The modification time in nanoseconds since 1970, as the catalog records it (NTFS keeps 100-nanosecond steps).
#[cfg(not(unix))]
pub fn modified_ns(meta: &fs::Metadata) -> i64 {
    let Ok(modified) = meta.modified() else { return 0 };
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

/// What tells two files of the same size and time apart where they're listed: the inode on Unix. Windows has no file
/// number without opening the file, so there it's the creation time (a file copied over another, keeping its time,
/// is a new file).
pub fn file_number(meta: &fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        meta.ino() as i64
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::MetadataExt::creation_time(meta) as i64
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = meta;
        0
    }
}

/// An open file's size and modification time, as the catalog records them.
pub fn stamp(file: &File) -> Option<(i64, i64)> {
    file.metadata().ok().filter(|m| m.is_file()).map(|m| (m.len() as i64, modified_ns(&m)))
}

/// Where an open file is, as the system resolved it. On Windows in the `\\?\` form `canonicalize` gives too.
pub fn path_of(file: &File) -> Option<PathBuf> {
    #[cfg(unix)]
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    {
        fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
    }
    #[cfg(target_os = "macos")]
    {
        let mut buffer = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes into the buffer.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } != 0 {
            return None;
        }
        let end = buffer.iter().position(|b| *b == 0)?;
        buffer.truncate(end);
        Some(PathBuf::from(String::from_utf8(buffer).ok()?))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
        let mut buffer = vec![0u16; 1024];
        loop {
            // SAFETY: the buffer's length is passed; the handle is the open file's.
            let length = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), buffer.len() as u32, 0) } as usize;
            match length {
                0 => return None,
                n if n < buffer.len() => return Some(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..n]))),
                // Too small: the length needed, with its terminating NUL.
                n => buffer.resize(n, 0),
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = file;
        None
    }
}

/// Whether `path` is now the file open as `file` (the same device and inode): a path read from an open file can be
/// swapped for another before it's opened again by name.
#[cfg(unix)]
pub fn same_file(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::symlink_metadata(path)) {
        (Ok(open), Ok(named)) => named.is_file() && open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

/// Whether `path` is now the file open as `file` (the same volume and file index), never through a link. Unused
/// until Windows reads videos by path, as the Mac does (`platform::picture`).
#[cfg(windows)]
#[allow(dead_code)]
pub fn same_file(file: &File, path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
    let Ok(named) =
        fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(path)
    else {
        return false;
    };
    named.metadata().is_ok_and(|m| m.is_file()) && file_id(file).is_some() && file_id(file) == file_id(&named)
}

/// Opens `relative` inside `root` for serving: a plain relative path (no `..`, `.` or empty parts), a plain file,
/// and, checked on the open file itself, inside the folder (so a folder on the way swapped for a link is refused).
pub fn open_inside(root: &Path, relative: &str) -> Option<File> {
    let plain = !relative.is_empty() && !relative.contains('\0') && relative.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    // On Windows also no `\`, drive or stream (`:`) or a name Win32 reads as another.
    if !plain || !flock_store::paths::is_native_relative(relative) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let file = open(&flock_store::paths::native_join(&root, relative)).ok()?;
    stamp(&file)?;
    path_of(&file).filter(|path| path.starts_with(&root)).map(|_| file)
}

/// Reads at most `limit` bytes of a file: nil when it's longer.
pub fn read_limited(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    open(path).ok()?.take(limit + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= limit).then_some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_plain_files_inside_the_folder_open() {
        let temp = std::env::temp_dir().join(format!("photos-inside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(temp.join("photos/a")).unwrap();
        fs::create_dir_all(temp.join("outside")).unwrap();
        fs::write(temp.join("photos/a/x.jpg"), b"x").unwrap();
        fs::write(temp.join("outside/y.jpg"), b"y").unwrap();
        std::os::unix::fs::symlink(temp.join("outside"), temp.join("photos/b")).unwrap();
        std::os::unix::fs::symlink(temp.join("outside/y.jpg"), temp.join("photos/c.jpg")).unwrap();
        // A pipe where a photo was: refused at once, never waited on.
        let fifo = std::ffi::CString::new(temp.join("photos/pipe.jpg").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(open(&temp.join("photos/pipe.jpg")).is_err());
        let root = temp.join("photos");
        assert!(open_inside(&root, "a/x.jpg").is_some());
        for bad in ["b/y.jpg", "c.jpg", "pipe.jpg", "../outside/y.jpg", "a/../a/x.jpg", "a", "", "/a/x.jpg", "a//x.jpg"] {
            assert!(open_inside(&root, bad).is_none(), "{bad}");
        }
        let _ = fs::remove_dir_all(temp);
    }

    /// Paths of every system: nested folders open by their `/`-separated path, which never takes `\\` or a stream.
    #[test]
    fn nested_paths_open_by_their_format_path() {
        let temp = std::env::temp_dir().join(format!("photos-nested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(temp.join("photos").join("2024").join("Trip")).unwrap();
        fs::write(temp.join("photos").join("2024").join("Trip").join("a.jpg"), b"a").unwrap();
        let root = temp.join("photos");
        assert!(open_inside(&root, "2024/Trip/a.jpg").is_some());
        let file = open_inside(&root, "2024/Trip/a.jpg").unwrap();
        assert_eq!(path_of(&file).map(|p| p.ends_with(Path::new("2024").join("Trip").join("a.jpg"))), Some(true));
        assert!(open_inside(&root, "2024\\Trip\\a.jpg").is_none());
        assert!(open_inside(&root, "2024/Trip/a.jpg:x").is_none());
        let _ = fs::remove_dir_all(temp);
    }
}
