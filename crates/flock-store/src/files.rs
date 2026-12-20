//! Opening a photo folder's files from outside it: read-only, never through a link, without updating access times
//! where the system allows, and (for a path that came from outside) only inside the folder.

use crate::paths::{is_native_relative, native_join};
use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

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
///
/// None when there's no such file: nothing there, a link, a folder, a path through a file or a system folder, or a
/// path from outside that isn't plain (`is_plain_relative`). An error when it's there but can't be opened.
pub fn open_inside(root: &Path, relative: &str) -> io::Result<Option<File>> {
    let parent = relative.rsplit_once('/').map_or("", |(parent, _)| parent);
    if !is_plain_relative(relative) || folder_inside(root, parent).is_none() {
        return Ok(None);
    }
    let root = root.canonicalize()?;
    let full = native_join(&root, relative);
    if crate::walk::is_system_item(&full) {
        return Ok(None);
    }
    let file = match open(&full) {
        Ok(file) => file,
        // A folder named like a photo: Windows refuses to open it as a file (access denied).
        Err(e) if is_absent(&e) || fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(path_of(&file).filter(|path| path.starts_with(&root)).map(|_| file))
}

/// An error that means there's no plain file there: missing, a path through a file, or refused as a link or not a
/// plain file (`open`).
fn is_absent(error: &io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return true;
    }
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput)
}

/// A path from outside that may name something inside a folder: relative, `/`-separated, no `..`, `.` or empty parts,
/// and on Windows no `\`, drive or stream (`:`) or a name Win32 reads as another (`paths::is_native_relative`).
pub fn is_plain_relative(relative: &str) -> bool {
    !relative.is_empty()
        && !relative.contains('\0')
        && relative.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
        && is_native_relative(relative)
}

/// The folder `relative` (`/`-separated, "" for `root` itself) under `root`, when every folder on the way is a real
/// folder, not a link (a symbolic link or junction could lead out of `root`) or the system's own (`$RECYCLE.BIN`);
/// None otherwise, or when it isn't there.
pub fn folder_inside(root: &Path, relative: &str) -> Option<PathBuf> {
    if !relative.is_empty() && !is_plain_relative(relative) {
        return None;
    }
    let mut path = root.to_path_buf();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        path.push(part);
        let meta = fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() || crate::walk::is_system_item(&path) {
            return None;
        }
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_relative_paths_only() {
        for good in ["a.jpg", "2024/a b.jpg"] {
            assert!(is_plain_relative(good), "{good}");
        }
        for bad in ["", "/a.jpg", "a//b.jpg", "a/", "../a.jpg", "a/./b.jpg", "a\0b"] {
            assert!(!is_plain_relative(bad), "{bad}");
        }
        #[cfg(windows)]
        for bad in ["C:\\a.jpg", "a.jpg:stream", "NUL", "con.jpg", "a.jpg.", "a<b.jpg"] {
            assert!(!is_plain_relative(bad), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn never_through_a_link() {
        let root = std::env::temp_dir().join(format!("flock-files-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("flock-files-outside-{}", std::process::id()));
        let _ = (fs::remove_dir_all(&root), fs::remove_dir_all(&outside));
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("real/a.jpg"), b"a").unwrap();
        fs::write(outside.join("b.jpg"), b"b").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        std::os::unix::fs::symlink(root.join("real/a.jpg"), root.join("real/link.jpg")).unwrap();
        assert!(open_inside(&root, "real/a.jpg").unwrap().is_some());
        for absent in ["linked/b.jpg", "real/link.jpg", "real", "real/a.jpg/x", "missing/a.jpg", "../a.jpg"] {
            assert!(open_inside(&root, absent).unwrap().is_none(), "{absent}");
        }
        assert!(folder_inside(&root, "real").is_some());
        assert!(folder_inside(&root, "linked").is_none());
        assert!(folder_inside(&root, "missing").is_none());
        assert_eq!(folder_inside(&root, ""), Some(root.clone()));
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn never_into_the_systems_folders() {
        let root = std::env::temp_dir().join(format!("flock-files-system-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("$RECYCLE.BIN")).unwrap();
        fs::write(root.join("$RECYCLE.BIN/a.jpg"), b"a").unwrap();
        assert!(open_inside(&root, "$RECYCLE.BIN/a.jpg").unwrap().is_none());
        assert!(folder_inside(&root, "$RECYCLE.BIN").is_none());
        fs::remove_dir_all(&root).unwrap();
    }
}
