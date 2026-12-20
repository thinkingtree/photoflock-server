//! The only way the helper reads the photo folder: read-only, never through a link, without updating access times
//! where the system allows, and (for what the API serves) only inside the folder.

use std::fs::{self, File};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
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

/// The modification time in nanoseconds since 1970, as the catalog records it.
pub use flock_store::walk::modified_ns;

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

pub use flock_store::files::{open, open_inside, path_of, same_file};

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
        assert!(open_inside(&root, "a/x.jpg").unwrap().is_some());
        for bad in ["b/y.jpg", "c.jpg", "pipe.jpg", "../outside/y.jpg", "a/../a/x.jpg", "a", "", "/a/x.jpg", "a//x.jpg"] {
            assert!(open_inside(&root, bad).unwrap().is_none(), "{bad}");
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
        assert!(open_inside(&root, "2024/Trip/a.jpg").unwrap().is_some());
        let file = open_inside(&root, "2024/Trip/a.jpg").unwrap().unwrap();
        assert_eq!(path_of(&file).map(|p| p.ends_with(Path::new("2024").join("Trip").join("a.jpg"))), Some(true));
        assert!(open_inside(&root, "2024\\Trip\\a.jpg").unwrap().is_none());
        assert!(open_inside(&root, "2024/Trip/a.jpg:x").unwrap().is_none());
        let _ = fs::remove_dir_all(temp);
    }
}
