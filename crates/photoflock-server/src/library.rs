//! Where the library's `.photoflock` is, for everything the helper reads and writes there: a folder (mounted into the
//! container, the library's own or a sync client's copy), or a folder in Dropbox reached through its API
//! (`dropbox.rs`), which can be connected, changed or disconnected while the helper runs.
//!
//! `Library` is the one `Store` the helper's writers hold. Behind it sits the storage in use, always wrapped in a
//! `ScopedStore` that lets the helper change only its own files ([`writable`]); with Dropbox not connected yet, every
//! call fails with a message that says so, and the pass reads the photos and makes thumbnails without writing.
//!
//! The storage can change while the helper runs (a folder chosen on the page), so a unit of work (a pass's writes, a
//! tick) takes it once with [`Library::pinned`] and keeps it: one manifest and its files, or a lease and its
//! heartbeats, never land in two libraries.

use flock_format::browse_index;
use flock_format::library::{DEVICES_FOLDER, FACTS_FOLDER, LIBRARY_PATH};
use flock_format::phone_edits::edits_device;
use flock_protocol::HELPERS_FOLDER;
use flock_store::{Result, ScopedStore, Store, StoreError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// What the helper may change in the library: its own device file, its own folders (`facts/<id>/`, `helpers/<id>/`),
/// and browse indexes' base layers (`index/<id>.base/`: an Archive's, the library's or another folder's). Never a Mac's files, another device's, or the library's
/// settings. Also a phone's list of changes (`edits/<device-id>.json`), which it files for that phone (`edits.rs`). A folder allowed is allowed with everything in it.
pub fn writable(helper: &str) -> flock_store::store::Writable {
    let device = format!("{DEVICES_FOLDER}/{helper}.json");
    let folders = [format!("{FACTS_FOLDER}/{helper}"), format!("{HELPERS_FOLDER}/{helper}")];
    Arc::new(move |path: &str| {
        let inside = |folder: &str| path == folder || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'));
        if path == device || edits_device(path).is_some() || folders.iter().any(|f| inside(f)) {
            return true;
        }
        // `index/<id>.base` and what's in it; never `index/<id>/` (a Mac's) or `index` itself.
        let Some(rest) = path.strip_prefix(&format!("{}/", browse_index::FOLDER)) else { return false };
        let folder = rest.split('/').next().unwrap_or("");
        let suffix = browse_index::base_layer_id("");
        folder.len() > suffix.len() && folder.ends_with(&suffix) && !folder.starts_with('.')
    })
}

/// The library's ID from its `library.json`. An error when it's missing or names no ID: the library's digest list and
/// browse index are named by it.
pub fn library_id(store: &dyn Store) -> std::result::Result<String, String> {
    let envelope =
        flock_store::devices::library_file(store).map_err(|e| format!("{LIBRARY_PATH}: {e}"))?.ok_or(format!("{LIBRARY_PATH} isn't there"))?;
    flock_format::library::library_id(&envelope).map(String::from).ok_or(format!("{LIBRARY_PATH} names no library ID"))
}

/// The library's storage, as it is now.
pub struct Library {
    helper: String,
    current: RwLock<Option<Arc<dyn Store>>>,
    /// Why there's none, for the errors calls get meanwhile.
    missing: String,
    /// Counts the changes to what's behind the library (a store or none), so a tick or a pass can tell a new one from
    /// the one it already worked with (`changed_since`).
    generation: AtomicU64,
}

impl Library {
    /// A library with nothing behind it yet: `missing` says why, for every call made meanwhile.
    pub fn empty(helper: &str, missing: &str) -> Library {
        Library { helper: helper.into(), current: RwLock::new(None), missing: missing.into(), generation: AtomicU64::new(0) }
    }

    /// A library always at `store`.
    pub fn at(helper: &str, store: Arc<dyn Store>) -> Library {
        let library = Library::empty(helper, "");
        library.install(Some(store));
        library
    }

    /// Puts `store` behind the library (scoped to the helper's own files), or nothing.
    pub fn install(&self, store: Option<Arc<dyn Store>>) {
        let scoped = store.map(|s| Arc::new(ScopedStore::new(s, writable(&self.helper))) as Arc<dyn Store>);
        let had = std::mem::replace(&mut *self.current.write().unwrap_or_else(|e| e.into_inner()), scoped.clone()).is_some();
        // None put where there was none changes nothing.
        if had || scoped.is_some() {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The storage behind the library now, kept for a unit of work whatever the library changes to meanwhile; nil
    /// when there's none.
    pub fn pinned(&self) -> Option<Arc<dyn Store>> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Which storage is behind the library: changes each time one, or none, is put there. Read it before `pinned`: a
    /// change between the two then only makes `changed_since` say so once more than needed, never miss one.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Whether what's behind the library changed since `generation` was read.
    pub fn changed_since(&self, generation: u64) -> bool {
        self.generation() != generation
    }

    /// Whether there's storage behind the library now.
    pub fn is_ready(&self) -> bool {
        self.current.read().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    fn store(&self) -> Result<Arc<dyn Store>> {
        self.pinned().ok_or_else(|| StoreError::Unavailable(self.missing.clone()))
    }
}

impl Store for Library {
    fn data(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.store()?.data(path)
    }
    fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        self.store()?.write(path, data)
    }
    fn create_exclusively(&self, path: &str, data: &[u8]) -> Result<bool> {
        self.store()?.create_exclusively(path, data)
    }
    fn retire(&self, path: &str) -> Result<Option<Vec<u8>>> {
        self.store()?.retire(path)
    }
    fn remove(&self, path: &str) -> Result<()> {
        self.store()?.remove(path)
    }
    fn files(&self, folder: &str) -> Result<Vec<String>> {
        self.store()?.files(folder)
    }
    fn names(&self, folder: &str) -> Result<Vec<String>> {
        self.store()?.names(folder)
    }
    fn changed_at(&self, path: &str) -> Result<Option<i64>> {
        self.store()?.changed_at(path)
    }
    fn remove_empty_folders(&self, folder: &str) {
        if let Ok(store) = self.store() {
            store.remove_empty_folders(folder);
        }
    }
    fn locked(&self, folder: &str, body: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        self.store()?.locked(folder, body)
    }
    fn replace_if(&self, path: &str, expected: &[u8], new: Option<&[u8]>) -> Result<bool> {
        self.store()?.replace_if(path, expected, new)
    }
    fn keeps_lease_files(&self) -> bool {
        self.pinned().is_some_and(|store| store.keeps_lease_files())
    }
    fn content_hashes(&self, folder: &str) -> Result<Option<std::collections::HashMap<String, String>>> {
        self.store()?.content_hashes(folder)
    }
    fn cloud_files(&self, folder: flock_store::CloudFolder) -> Result<Option<Vec<flock_store::CloudFile>>> {
        self.store()?.cloud_files(folder)
    }
    /// With nothing behind it yet (Dropbox not connected), as a cloud library: its other folders say why they weren't read.
    fn keeps_cloud_listing(&self) -> bool {
        self.pinned().is_none_or(|store| store.keeps_cloud_listing())
    }
    fn cloud_download(&self, folder: flock_store::CloudFolder, path: &str, to: flock_store::Download) -> Result<bool> {
        self.store()?.cloud_download(folder, path, to)
    }
    fn cloud_open(
        &self,
        folder: flock_store::CloudFolder,
        path: &str,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<Option<flock_store::CloudBody>> {
        self.store()?.cloud_open(folder, path, range)
    }
    fn cloud_pictures(&self, folder: flock_store::CloudFolder, paths: &[&str]) -> Result<Vec<Result<Option<flock_store::CloudPicture>>>> {
        self.store()?.cloud_pictures(folder, paths)
    }
    fn cloud_library_folder(&self) -> Option<String> {
        self.pinned()?.cloud_library_folder()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_writes_only_its_own_files() {
        let may = writable("abc");
        for ok in [
            "devices/abc.json",
            "facts/abc",
            "facts/abc/manifest.json",
            "facts/abc/digests/x.bin",
            "helpers/abc/connect.json",
            "index/ARCHIVE.base",
            "index/ARCHIVE.base/lease.json",
            "index/ARCHIVE.base/rows-1.bin",
            "edits/A1B2.json",
        ] {
            assert!(may(ok), "{ok}");
        }
        for refused in [
            "devices/abd.json",
            "devices/abc.json.bak",
            "devices",
            "facts/abcd/x",
            "facts/other/x",
            "facts",
            "helpers/other/connect.json",
            "index",
            "index/ARCHIVE/manifest.json",
            "index/ARCHIVE.based/x",
            "index/.base",
            "edits",
            "edits/a/b.json",
            "edits/a.json.bak",
            "edit-outcomes/abc.json",
            "index/..base/x",
            "library.json",
            "collection.json",
            "settings/x.json",
        ] {
            assert!(!may(refused), "{refused}");
        }
    }

    #[test]
    fn an_empty_library_says_why() {
        let library = Library::empty("abc", "Dropbox isn't connected");
        assert!(!library.is_ready());
        let error = library.data("library.json").unwrap_err().to_string();
        assert_eq!(error, "Dropbox isn't connected");
    }
}
