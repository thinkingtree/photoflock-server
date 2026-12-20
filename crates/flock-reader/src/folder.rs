//! A library in a folder this machine can open: a local disk, a NAS share (a UNC path or mapped drive), or a folder a
//! sync client keeps (Dropbox, OneDrive).

use crate::source::{ListedFile, Listing, Source};
use crate::Result;
use flock_format::media_kind::{kind_of_path, MediaKind};
use flock_store::paths::native_join;
use flock_store::walk::{modified_ns, walk, Problem, Visitor};
use flock_store::{LocalStore, ScopedStore, Store, StoreError};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub struct FolderSource {
    root: PathBuf,
    store: Arc<dyn Store>,
}

impl FolderSource {
    /// The library in the folder `root`, which holds its `.photoflock`.
    pub fn open(root: &Path) -> Result<FolderSource> {
        let store = LocalStore::open(&root.join(flock_format::library::SHARED_FOLDER))?;
        Ok(FolderSource { root: root.to_path_buf(), store: Arc::new(ScopedStore::read_only(Arc::new(store))) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Source for FolderSource {
    fn store(&self) -> Arc<dyn Store> {
        self.store.clone()
    }

    fn list(&self, folder: &str, stop: &AtomicBool) -> Listing {
        let mut lister = Lister { listing: Listing { complete: true, ..Listing::default() } };
        if !is_safe(folder) {
            lister.listing.complete = false;
            lister.listing.problems.push(format!("{folder}: not a folder of the library"));
            return lister.listing;
        }
        if !walk(&self.root, folder, &mut lister, stop) {
            lister.listing.complete = false;
        }
        lister.listing
    }

    fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        if !is_safe(path) || path.is_empty() {
            return Err(StoreError::UnsafePath(path.to_string()).into());
        }
        let full = native_join(&self.root, path);
        // A link is never followed: it could lead out of the library.
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mut file = File::open(&full)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut data = Vec::new();
        file.take(length).read_to_end(&mut data)?;
        Ok(Some(data))
    }
}

/// A `/`-separated path inside the library: no `.` or `..`, no name a system would read as more than a name.
fn is_safe(path: &str) -> bool {
    path.split('/').filter(|part| !part.is_empty()).all(|part| part != "." && part != ".." && !part.contains(['\\', ':', '\0']))
}

struct Lister {
    listing: Listing,
}

impl Visitor for Lister {
    fn file(&mut self, path: &str, _name: &str, metadata: fs::Metadata) {
        let kind = match kind_of_path(path) {
            Some(MediaKind::Sidecar) | None => return,
            Some(kind) => kind,
        };
        self.listing.files.push(ListedFile {
            path: path.to_string(),
            kind,
            size: metadata.len() as i64,
            modified_ns: modified_ns(&metadata),
            content_hash: None,
        });
    }

    fn problem(&mut self, path: &str, problem: Problem) {
        if !matches!(problem, Problem::NotUtf8) {
            self.listing.complete = false;
        }
        self.listing.problems.push(format!("{path}: {problem}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_photos_reads_ranges_and_changes_nothing() {
        let root = std::env::temp_dir().join(format!("flock-reader-folder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, data) in [("2024/a.jpg", "abcdef"), ("2024/a.xmp", "x"), ("2024/notes.txt", "n"), (".photoflock/library.json", "{}")] {
            let path = native_join(&root, path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        let source = FolderSource::open(&root).unwrap();
        let listing = source.list("", &AtomicBool::new(false));
        assert!(listing.complete);
        assert_eq!(listing.files.iter().map(|f| (f.path.as_str(), f.size)).collect::<Vec<_>>(), [("2024/a.jpg", 6)]);
        assert_eq!(source.list("2024", &AtomicBool::new(false)).files.len(), 1);
        assert_eq!(source.read("2024/a.jpg", 2, 3).unwrap().as_deref(), Some(&b"cde"[..]));
        assert_eq!(source.read("2024/a.jpg", 4, 100).unwrap().as_deref(), Some(&b"ef"[..]));
        assert_eq!(source.read("2024/b.jpg", 0, 1).unwrap(), None);
        for unsafe_path in ["../x.jpg", "2024/../../x.jpg", "C:\\x.jpg", ""] {
            assert!(source.read(unsafe_path, 0, 1).is_err(), "{unsafe_path}");
        }
        assert_eq!(source.store().data("library.json").unwrap().as_deref(), Some(&b"{}"[..]));
        assert!(matches!(source.store().write("library.json", b"[]"), Err(StoreError::NotWritable(_))));
        fs::remove_dir_all(&root).unwrap();
    }
}
