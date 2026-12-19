//! The only way the helper reads the photo folder: read-only, never through a link, without updating access times
//! where the system allows, and (for what the API serves) only inside the folder.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The largest file read whole: a JPEG a thumbnail is made from. Anything larger is read only in parts.
pub const WHOLE_READ_LIMIT: u64 = 64 << 20;
/// The largest embedded preview read.
pub const PREVIEW_LIMIT: u64 = 64 << 20;

#[cfg(target_os = "linux")]
const NOATIME: i32 = libc::O_NOATIME;
#[cfg(not(target_os = "linux"))]
const NOATIME: i32 = 0;

/// Opens a plain file read-only, never through a link (its last component), without updating its access time where
/// the system allows. Opened without blocking, so a pipe or device put where a photo was can't hang the reader; refused
/// unless it's a plain file, then read as usual.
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

pub fn modified_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec())
}

/// An open file's size and modification time, as the catalog records them.
pub fn stamp(file: &File) -> Option<(i64, i64)> {
    file.metadata().ok().filter(|m| m.is_file()).map(|m| (m.len() as i64, modified_ns(&m)))
}

/// Where an open file is, as the system resolved it.
pub fn path_of(file: &File) -> Option<PathBuf> {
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
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = file;
        None
    }
}

/// Whether `path` is now the file open as `file` (the same device and inode): a path read from an open file can be
/// swapped for another before it's opened again by name.
pub fn same_file(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::symlink_metadata(path)) {
        (Ok(open), Ok(named)) => named.is_file() && open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

/// Opens `relative` inside `root` for serving: a plain relative path (no `..`, `.` or empty parts), a plain file,
/// and, checked on the open file itself, inside the folder (so a folder on the way swapped for a link is refused).
pub fn open_inside(root: &Path, relative: &str) -> Option<File> {
    let plain = !relative.is_empty() && !relative.contains('\0') && relative.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    if !plain {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let file = open(&root.join(relative)).ok()?;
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
}
