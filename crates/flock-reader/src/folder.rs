//! A library in a folder this machine can open: a local disk, a NAS share (a UNC path or mapped drive), or a folder a
//! sync client keeps (Dropbox, OneDrive).

use crate::source::{ListedFile, Listing, Source};
use crate::Result;
use flock_format::media_kind::{kind_of_path, path_is_ignored, photo_kind_of_path};
use flock_store::files::{folder_inside, is_plain_relative, open_inside};
use flock_store::paths::native_join;
use flock_store::walk::{modified_ns, walk, Problem, Visitor};
use flock_store::{LocalStore, ScopedStore, Store, StoreError};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub struct FolderSource {
    root: PathBuf,
    store: Arc<dyn Store>,
}

impl FolderSource {
    /// The library in the folder `root`, which holds its `.photoflock`: an error when it has none.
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
        let folder = folder.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/");
        let mut listing = Listing { complete: true, ..Listing::default() };
        if path_is_ignored(&folder) || folder_inside(&self.root, &folder).is_none() {
            // Not there (an empty listing), or not a folder of the library's photos (a link, a file, a hidden or
            // system folder), or one that can't be reached.
            match fs::symlink_metadata(native_join(&self.root, &folder)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    listing.complete = false;
                    listing.problems.push(format!("{folder}: {e}"));
                }
                Ok(_) => {
                    listing.complete = false;
                    listing.problems.push(format!("{folder}: not a folder of the library"));
                }
            }
            return listing;
        }
        let mut lister = Lister { listing };
        if !walk(&self.root, &folder, &mut lister, stop) {
            lister.listing.complete = false;
        }
        lister.listing.files.sort_by(|a, b| a.path.cmp(&b.path));
        lister.listing
    }

    fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        if !is_plain_relative(path) {
            return Err(StoreError::UnsafePath(path.to_string()).into());
        }
        // Only what a listing could name, and a RAW's sidecar: never the library's own folder or a system's.
        if path_is_ignored(path) || kind_of_path(path).is_none() {
            return Ok(None);
        }
        let Some(mut file) = open_inside(&self.root, path)? else { return Ok(None) };
        file.seek(SeekFrom::Start(offset))?;
        let mut data = Vec::new();
        file.take(length).read_to_end(&mut data)?;
        Ok(Some(data))
    }
}

struct Lister {
    listing: Listing,
}

impl Visitor for Lister {
    fn wants(&self, path: &str) -> bool {
        photo_kind_of_path(path).is_some()
    }

    fn file(&mut self, path: &str, _name: &str, metadata: fs::Metadata) {
        let Some(kind) = photo_kind_of_path(path) else { return };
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
        for unsafe_path in ["../x.jpg", "2024/../../x.jpg", "/2024/a.jpg", ""] {
            assert!(source.read(unsafe_path, 0, 1).is_err(), "{unsafe_path}");
        }
        // Only photos and sidecars, never the library's own folder.
        assert_eq!(source.read("2024/a.xmp", 0, 1).unwrap().as_deref(), Some(&b"x"[..]));
        assert_eq!(source.read("2024/notes.txt", 0, 1).unwrap(), None);
        assert_eq!(source.read(".photoflock/library.json", 0, 1).unwrap(), None);
        assert_eq!(source.read("2024/a.jpg/x.jpg", 0, 1).unwrap(), None);
        // A folder is named however it's spelled; one that isn't there is listed as empty.
        assert_eq!(source.list("/2024/", &AtomicBool::new(false)).files[0].path, "2024/a.jpg");
        let missing = source.list("2025", &AtomicBool::new(false));
        assert!(missing.complete && missing.files.is_empty());
        assert!(!source.list(".photoflock", &AtomicBool::new(false)).complete);
        assert_eq!(source.store().data("library.json").unwrap().as_deref(), Some(&b"{}"[..]));
        assert!(matches!(source.store().write("library.json", b"[]"), Err(StoreError::NotWritable(_))));
        #[cfg(unix)]
        {
            let outside = std::env::temp_dir().join(format!("flock-reader-outside-{}", std::process::id()));
            let _ = fs::remove_dir_all(&outside);
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("b.jpg"), b"b").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
            assert_eq!(source.read("linked/b.jpg", 0, 1).unwrap(), None);
            let linked = source.list("linked", &AtomicBool::new(false));
            assert!(!linked.complete && linked.files.is_empty());
            assert_eq!(source.list("", &AtomicBool::new(false)).files.len(), 1);
            fs::remove_dir_all(&outside).unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
