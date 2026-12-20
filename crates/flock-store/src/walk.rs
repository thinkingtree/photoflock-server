//! Walking a photo folder on a file system: what the helper scans and what a reader lists, one way. Names a scan never
//! takes (hidden and NAS system names, `flock_format::media_kind::is_ignored_name`), Windows' own system entries, links
//! and names that aren't UTF-8 are left out; folders are walked in name order.

use crate::paths::native_join;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a walk does with what it finds. `enter` and `leave` come in pairs while the walk runs to its end; a stopped
/// walk leaves the folders it was in without `leave`.
pub trait Visitor {
    /// A folder's names (everything but the system's own entries), before any of its entries is visited.
    fn enter(&mut self, folder: &str, names: &[String]) {
        let _ = (folder, names);
    }
    /// A folder `enter` announced has been walked, everything under it included.
    fn leave(&mut self, folder: &str) {
        let _ = folder;
    }
    /// Whether `file` is told about the regular file at `path`: only those it wants are looked at further.
    fn wants(&self, path: &str) -> bool {
        let _ = path;
        true
    }
    /// A regular file it wants: its `/`-separated path from the root, its name, and its metadata (not following a link).
    fn file(&mut self, path: &str, name: &str, metadata: fs::Metadata);
    /// Something the walk couldn't read, with what went wrong.
    fn problem(&mut self, path: &str, problem: Problem);
}

/// What a walk couldn't read.
#[derive(Debug)]
pub enum Problem {
    /// A folder, or one of its entries, couldn't be listed: what's under it is missing from the walk.
    Unlisted(std::io::Error),
    /// An entry was listed but its kind or metadata couldn't be read: it may be a file.
    Unknown(std::io::Error),
    /// A name that isn't UTF-8, which the format's paths can't hold: left out.
    NotUtf8,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Problem::Unlisted(e) | Problem::Unknown(e) => write!(f, "{e}"),
            Problem::NotUtf8 => f.write_str("a name that isn't UTF-8, left out"),
        }
    }
}

/// Walks `folder` (`/`-separated, "" for the top) under `root`, telling `visitor` what it finds. False when it stopped
/// part way because `stop` was set (checked as each folder is entered).
pub fn walk(root: &Path, folder: &str, visitor: &mut dyn Visitor, stop: &AtomicBool) -> bool {
    if stop.load(Ordering::SeqCst) {
        return false;
    }
    let entries = match fs::read_dir(native_join(root, folder)) {
        Ok(entries) => entries,
        Err(e) => {
            visitor.problem(folder, Problem::Unlisted(e));
            return true;
        }
    };
    let mut kept = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) if is_system_entry(&entry) => {}
            Ok(entry) => kept.push(entry),
            Err(e) => visitor.problem(folder, Problem::Unlisted(e)),
        }
    }
    kept.sort_by_key(|e| e.file_name());
    let names: Vec<String> = kept.iter().filter_map(|e| e.file_name().into_string().ok()).collect();
    visitor.enter(folder, &names);
    let join = |name: &str| if folder.is_empty() { name.to_string() } else { format!("{folder}/{name}") };
    for entry in kept {
        let Ok(name) = entry.file_name().into_string() else {
            visitor.problem(folder, Problem::NotUtf8);
            continue;
        };
        if flock_format::media_kind::is_ignored_name(&name) {
            continue;
        }
        let path = join(&name);
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) => {
                visitor.problem(&path, Problem::Unknown(e));
                continue;
            }
        };
        if kind.is_dir() {
            if !walk(root, &path, visitor, stop) {
                return false;
            }
            continue;
        }
        // Links are left alone: one could lead out of the folder, or around in it.
        if !kind.is_file() || !visitor.wants(&path) {
            continue;
        }
        match fs::symlink_metadata(native_join(root, &path)) {
            Ok(metadata) => visitor.file(&path, &name, metadata),
            Err(e) => visitor.problem(&path, Problem::Unknown(e)),
        }
    }
    visitor.leave(folder);
    true
}

/// On Windows, what the system keeps in a folder for itself, hidden and marked as the system's: a drive's
/// `$RECYCLE.BIN` (deleted photos) and `System Volume Information` (which only the system may list), `desktop.ini`.
/// Never photos, and never read. Nothing elsewhere.
fn is_system_entry(entry: &fs::DirEntry) -> bool {
    is_system(&entry.file_name(), || entry.metadata().ok())
}

/// The same for the item at `path` (`is_system_entry`), for a path given rather than walked to.
pub fn is_system_item(path: &Path) -> bool {
    path.file_name().is_some_and(|name| is_system(name, || fs::symlink_metadata(path).ok()))
}

fn is_system(name: &std::ffi::OsStr, metadata: impl FnOnce() -> Option<fs::Metadata>) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
        let both = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
        name.eq_ignore_ascii_case("$RECYCLE.BIN")
            || name.eq_ignore_ascii_case("System Volume Information")
            || metadata().is_some_and(|m| m.file_attributes() & both == both)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, metadata);
        false
    }
}

/// The modification time in nanoseconds since 1970.
#[cfg(unix)]
pub fn modified_ns(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec())
}

/// The modification time in nanoseconds since 1970 (NTFS keeps 100-nanosecond steps).
#[cfg(not(unix))]
pub fn modified_ns(meta: &fs::Metadata) -> i64 {
    let Ok(modified) = meta.modified() else { return 0 };
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Found {
        files: Vec<String>,
        folders: Vec<(String, Vec<String>)>,
        events: Vec<String>,
    }

    impl Visitor for Found {
        fn enter(&mut self, folder: &str, names: &[String]) {
            self.folders.push((folder.to_string(), names.to_vec()));
            self.events.push(format!("enter {folder}"));
        }
        fn leave(&mut self, folder: &str) {
            self.events.push(format!("leave {folder}"));
        }
        fn wants(&self, path: &str) -> bool {
            !path.ends_with(".txt")
        }
        fn file(&mut self, path: &str, _name: &str, _metadata: fs::Metadata) {
            self.files.push(path.to_string());
        }
        fn problem(&mut self, path: &str, problem: Problem) {
            panic!("{path}: {problem}");
        }
    }

    #[test]
    fn walks_in_name_order_leaving_out_hidden_names() {
        let root = std::env::temp_dir().join(format!("flock-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for path in ["b/2.jpg", "b/1.jpg", "a.jpg", "a.txt", ".photoflock/x.json", "@eaDir/t.jpg", "c/.hidden.jpg"] {
            let path = native_join(&root, path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"x").unwrap();
        }
        let mut found = Found::default();
        assert!(walk(&root, "", &mut found, &AtomicBool::new(false)));
        assert_eq!(found.files, ["a.jpg", "b/1.jpg", "b/2.jpg"]);
        assert_eq!(found.folders[0], (String::new(), [".photoflock", "@eaDir", "a.jpg", "a.txt", "b", "c"].map(String::from).to_vec()));
        assert_eq!(found.events, ["enter ", "enter b", "leave b", "enter c", "leave c", "leave "]);
        assert!(!walk(&root, "", &mut Found::default(), &AtomicBool::new(true)));
        fs::remove_dir_all(&root).unwrap();
    }
}
