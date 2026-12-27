//! `DropboxStore`: a `.photoflock` folder in Dropbox as a `flock_store::Store`, so the helper's writers run on it
//! unchanged. How the store's promises map onto the API:
//!
//! - **`write`** is an upload in overwrite mode. Dropbox commits an upload whole, so a reader sees the old file or the
//!   new one, never part of one: the temporary-file-and-rename a folder needs has no place here, and nothing like
//!   `.tmp-*.photoflock-tmp` ever reaches the library.
//! - **`create_exclusively`** is an upload in add mode with no renaming: Dropbox refuses it when a file is there,
//!   which is the lease's "created only where none is".
//! - **`retire`** downloads the file, then deletes it only while it's still the revision read (`parent_rev`). If
//!   another device replaced it meanwhile, nothing is deleted and what's there now is returned, which the lease reads
//!   as "someone else's" and puts back (a no-op here) before reading again.
//! - **`replace_if`** (a lease's heartbeat and release) likewise uploads or deletes only at the revision read.
//! - **Listing** is `list_folder`, following its cursor; hidden names (and what's under them) are left out, as on a
//!   folder. Relative paths are built from each entry's `name` and its folders' names, matched by Dropbox's own
//!   lower-case paths: `path_display`'s folder components may keep any case they once had.
//! - **`changed_at`** is the file's `server_modified`, set by Dropbox when the bytes arrived: no client can backdate it.
//! - **`locked`** serialises this process only. Across devices, the format's own rules do the work, as they do over a
//!   synced folder: write-once names, manifests saved last, and leases.
//!
//! Every path is checked to stay inside the root before a call is made: no `..`, `.`, empty components, backslashes
//! or NULs. Every upload is checked against Dropbox's content hash. A failure is always an error: never "no file",
//! "empty" or "long ago".

use crate::client::{Client, WriteMode};
use crate::Error;
use flock_store::paths::is_hidden;
use flock_store::{keyed_lock, CloudFile, CloudFolder, Result, Store, StoreError};
use std::sync::Arc;

pub struct DropboxStore {
    client: Arc<Client>,
    /// The folder in Dropbox, e.g. `/Photos/.photoflock`: absolute, no trailing slash.
    root: String,
}

/// A Dropbox failure as the store's: what to do about it (wait, connect again, or nothing) kept apart.
fn remote(e: Error) -> StoreError {
    match e {
        Error::Unavailable(_) => StoreError::Unavailable(e.to_string()),
        Error::Unauthorized(_) => StoreError::Unauthorized(e.to_string()),
        _ => StoreError::Refused(e.to_string()),
    }
}

/// A folder's entries as Dropbox lists them, with the folder's own lower-case path.
struct Listing {
    base_lower: String,
    entries: Vec<crate::client::Metadata>,
}

impl Listing {
    /// Each file's path relative to the folder, from the names of it and its folders, with its entry.
    fn files(&self) -> Result<Vec<(String, &crate::client::Metadata)>> {
        let folders: std::collections::HashMap<&str, &str> =
            self.entries.iter().filter(|e| e.folder).map(|e| (e.path_lower.as_str(), e.name.as_str())).collect();
        let mut files = Vec::new();
        for entry in self.entries.iter().filter(|e| !e.folder) {
            let mut components = vec![entry.name.as_str()];
            let mut parent = entry.path_lower.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
            while parent != self.base_lower {
                let name =
                    folders.get(parent).ok_or_else(|| remote(Error::Malformed(format!("{}: listed outside its folders", entry.path_display))))?;
                components.push(name);
                parent = parent.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                if parent.len() < self.base_lower.len() {
                    return Err(remote(Error::Malformed(format!("{}: listed outside {}", entry.path_display, self.base_lower))));
                }
            }
            components.reverse();
            files.push((components.join("/"), entry));
        }
        Ok(files)
    }
}

impl DropboxStore {
    /// The store at `root`, a Dropbox path such as `/Photos/.photoflock`.
    pub fn new(client: Arc<Client>, root: &str) -> Result<DropboxStore> {
        let root = root.trim_end_matches('/');
        if !root.starts_with('/') || root.len() < 2 || root[1..].split('/').any(|c| !Self::safe_component(c)) {
            return Err(StoreError::UnsafePath(root.to_string()));
        }
        Ok(DropboxStore { client, root: root.to_string() })
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn client(&self) -> &Arc<Client> {
        &self.client
    }

    fn safe_component(component: &str) -> bool {
        !component.is_empty() && component != "." && component != ".." && !component.contains(['\\', '\0'])
    }

    /// The Dropbox path of `path`, once it's known to stay inside the root.
    fn resolve(&self, path: &str) -> Result<String> {
        Ok(format!("{}/{}", self.root, Self::relative(path)?))
    }

    /// A path relative to a folder, checked: no empty, `.` or `..` components, so it stays inside.
    fn relative(path: &str) -> Result<&str> {
        if path.is_empty() || path.starts_with('/') || !path.split('/').all(Self::safe_component) {
            return Err(StoreError::UnsafePath(path.to_string()));
        }
        Ok(path)
    }

    /// The folder's Dropbox path: the root itself for "".
    fn resolve_folder(&self, folder: &str) -> Result<String> {
        if folder.is_empty() {
            Ok(self.root.clone())
        } else {
            self.resolve(folder)
        }
    }

    /// The folder's entries (everything under it, when `recursive`); nil when there's no folder, an error when a
    /// file is there. The folder's lower-case path is Dropbox's own, never one worked out here.
    fn listing(&self, folder: &str, recursive: bool) -> Result<Option<Listing>> {
        self.listing_at(&self.resolve_folder(folder)?, recursive)
    }

    /// [`listing`](Self::listing) of a folder by its Dropbox path ("" for Dropbox's top level, which has no metadata).
    fn listing_at(&self, base: &str, recursive: bool) -> Result<Option<Listing>> {
        let base_lower = if base.is_empty() {
            String::new()
        } else {
            let Some(meta) = self.client.metadata(base).map_err(remote)? else { return Ok(None) };
            if !meta.folder {
                return Err(remote(Error::WrongKind(format!("{base} is a file"))));
            }
            meta.path_lower
        };
        let Some(entries) = self.client.list(base, recursive).map_err(remote)? else { return Ok(None) };
        let prefix = format!("{base_lower}/");
        let mut inside = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.path_lower == base_lower {
                continue;
            }
            if !entry.path_lower.starts_with(&prefix) {
                return Err(remote(Error::Malformed(format!("{} listed under {}", entry.path_display, if base.is_empty() { "/" } else { base }))));
            }
            inside.push(entry);
        }
        Ok(Some(Listing { base_lower, entries: inside }))
    }

    /// The library's own folder: the one holding the store's root (`/Photos` for `/Photos/.photoflock`), "" for
    /// Dropbox's top level.
    fn library_folder(&self) -> &str {
        self.root.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("")
    }

    /// `folder`'s Dropbox path ("" for the top level). Another folder's path is checked as any path is: from the top,
    /// no `.`, `..` or empty components.
    fn cloud_folder(&self, folder: CloudFolder) -> Result<String> {
        match folder {
            CloudFolder::Library => Ok(self.library_folder().to_string()),
            CloudFolder::Other(path) => {
                let trimmed = path.trim_end_matches('/');
                match trimmed.strip_prefix('/') {
                    Some(rest) if !rest.is_empty() && rest.split('/').all(Self::safe_component) => Ok(trimmed.to_string()),
                    _ => Err(StoreError::UnsafePath(path.to_string())),
                }
            }
        }
    }
}

impl Store for DropboxStore {
    fn data(&self, path: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.client.download(&self.resolve(path)?).map_err(remote)?.map(|(data, _)| data))
    }

    fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        self.client.upload(&self.resolve(path)?, data, &WriteMode::Overwrite).map(|_| ()).map_err(remote)
    }

    /// Dropbox takes an upload in add mode of the very bytes already there as made, not refused: the same file
    /// either way, which the lease (whose bytes name its device and time) reads as its own.
    fn create_exclusively(&self, path: &str, data: &[u8]) -> Result<bool> {
        match self.client.upload(&self.resolve(path)?, data, &WriteMode::Add) {
            Ok(_) => Ok(true),
            Err(Error::Conflict(_)) => Ok(false),
            Err(e) => Err(remote(e)),
        }
    }

    fn retire(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let full = self.resolve(path)?;
        let Some((data, meta)) = self.client.download(&full).map_err(remote)? else { return Ok(None) };
        let rev = meta.rev.ok_or_else(|| remote(Error::Malformed(format!("{full}: no revision"))))?;
        match self.client.delete(&full, Some(&rev)) {
            Ok(true) => Ok(Some(data)),
            Ok(false) => Ok(None),
            // Replaced since it was read: nothing deleted, and what's there now is what the caller gets.
            Err(Error::Conflict(_)) => Ok(self.client.download(&full).map_err(remote)?.map(|(data, _)| data)),
            Err(e) => Err(remote(e)),
        }
    }

    fn remove(&self, path: &str) -> Result<()> {
        self.client.delete(&self.resolve(path)?, None).map(|_| ()).map_err(remote)
    }

    fn files(&self, folder: &str) -> Result<Vec<String>> {
        let Some(listing) = self.listing(folder, true)? else { return Ok(vec![]) };
        let mut files: Vec<String> = listing.files()?.into_iter().map(|(path, _)| path).filter(|r| !is_hidden(r)).collect();
        files.sort();
        Ok(files)
    }

    fn content_hashes(&self, folder: &str) -> Result<Option<std::collections::HashMap<String, String>>> {
        let Some(listing) = self.listing(folder, true)? else { return Ok(Some(Default::default())) };
        Ok(Some(
            listing
                .files()?
                .into_iter()
                .filter(|(path, _)| !is_hidden(path))
                .filter_map(|(path, meta)| Some((path.to_lowercase(), meta.content_hash.as_deref()?.to_lowercase())))
                .collect(),
        ))
    }

    fn names(&self, folder: &str) -> Result<Vec<String>> {
        let Some(listing) = self.listing(folder, false)? else { return Ok(vec![]) };
        let mut names: Vec<String> = listing.entries.into_iter().map(|e| e.name).filter(|n| !n.starts_with('.')).collect();
        names.sort();
        Ok(names)
    }

    fn changed_at(&self, path: &str) -> Result<Option<i64>> {
        match self.client.metadata(&self.resolve(path)?).map_err(remote)? {
            None => Ok(None),
            Some(meta) if meta.folder => Err(remote(Error::WrongKind(format!("{path} is a folder")))),
            Some(meta) => meta.server_modified.map(Some).ok_or_else(|| remote(Error::Malformed(format!("{path}: no server_modified")))),
        }
    }

    /// Best effort, as on a folder: a folder that can't be listed or deleted now is left for next time.
    fn remove_empty_folders(&self, folder: &str) {
        let Ok(Some(listing)) = self.listing(folder, true) else { return };
        let base_lower = listing.base_lower.as_str();
        // Every folder that holds a file (other than `.DS_Store`) somewhere beneath it stays.
        let mut kept = std::collections::HashSet::new();
        for entry in listing.entries.iter().filter(|e| !e.folder && e.name != ".DS_Store") {
            let mut path = entry.path_lower.as_str();
            while let Some((parent, _)) = path.rsplit_once('/') {
                if parent.len() <= base_lower.len() {
                    break;
                }
                kept.insert(parent.to_string());
                path = parent;
            }
        }
        let mut empty: Vec<&str> =
            listing.entries.iter().filter(|e| e.folder && !kept.contains(&e.path_lower)).map(|e| e.path_lower.as_str()).collect();
        // Shallowest first, and only folders whose parent isn't going too: one delete takes the folders under it.
        empty.sort_by_key(|p| p.len());
        let mut removed: Vec<String> = Vec::new();
        for path in empty {
            if removed.iter().any(|r| path.starts_with(&format!("{r}/"))) {
                continue;
            }
            if self.client.delete(path, None).is_ok() {
                removed.push(path.to_string());
            }
        }
    }

    fn replace_if(&self, path: &str, expected: &[u8], new: Option<&[u8]>) -> Result<bool> {
        let full = self.resolve(path)?;
        let Some((data, meta)) = self.client.download(&full).map_err(remote)? else { return Ok(false) };
        if data != expected {
            return Ok(false);
        }
        let rev = meta.rev.ok_or_else(|| remote(Error::Malformed(format!("{full}: no revision"))))?;
        let done = match new {
            Some(data) => self.client.upload(&full, data, &WriteMode::Update(rev)).map(|_| true),
            None => self.client.delete(&full, Some(&rev)),
        };
        match done {
            Ok(done) => Ok(done),
            // Replaced (or removed) since it was read: changed by someone else, so left alone.
            Err(Error::Conflict(_)) => Ok(false),
            Err(e) => Err(remote(e)),
        }
    }

    fn locked(&self, folder: &str, body: &mut dyn FnMut() -> Result<()>) -> Result<()> {
        let full = self.resolve_folder(folder)?;
        // In-process only, so a key that over-matches (a different folder whose lower case is the same) costs a wait.
        let lock = keyed_lock(std::path::PathBuf::from(format!("dropbox:{}", full.to_lowercase())));
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        body()
    }

    /// One recursive `list_folder` of the library's folder (paged by its cursor). A file Dropbox lists without a
    /// size, a client modification time or a content hash makes the listing an error: an incomplete listing must
    /// never read as files gone.
    fn cloud_files(&self, folder: CloudFolder) -> Result<Option<Vec<CloudFile>>> {
        let Some(listing) = self.listing_at(&self.cloud_folder(folder)?, true)? else { return Ok(None) };
        let mut files = Vec::new();
        for (path, entry) in listing.files()? {
            if is_hidden(&path) {
                continue;
            }
            files.push(CloudFile {
                path,
                size: entry.size.and_then(|s| i64::try_from(s).ok()),
                modified: entry.client_modified,
                content_hash: entry.content_hash.as_deref().map(str::to_ascii_lowercase),
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Some(files))
    }

    /// Dropbox notifies people of each file deleted, and only uploads can be muted. `replace_if` acts at a revision.
    fn keeps_lease_files(&self) -> bool {
        true
    }

    fn keeps_cloud_listing(&self) -> bool {
        true
    }
    fn cloud_download(&self, folder: CloudFolder, path: &str, to: flock_store::Download) -> Result<bool> {
        let full = format!("{}/{}", self.cloud_folder(folder)?, Self::relative(path)?);
        let sink = crate::client::Sink { file: to.file, size: to.size, stop: to.stop };
        Ok(self.client.download_to(&full, sink).map_err(remote)?.is_some())
    }

    fn cloud_open(&self, folder: CloudFolder, path: &str, range: Option<std::ops::Range<u64>>) -> Result<Option<flock_store::CloudBody>> {
        let full = format!("{}/{}", self.cloud_folder(folder)?, Self::relative(path)?);
        let opened = self.client.open(&full, range).map_err(remote)?;
        Ok(opened.map(|(meta, reader)| flock_store::CloudBody { content_hash: meta.content_hash.map(|h| h.to_ascii_lowercase()), reader }))
    }

    fn cloud_pictures(&self, folder: CloudFolder, paths: &[&str]) -> Result<Vec<Result<Option<flock_store::CloudPicture>>>> {
        let folder = self.cloud_folder(folder)?;
        let full: Vec<String> = paths.iter().map(|path| Ok(format!("{folder}/{}", Self::relative(path)?))).collect::<Result<_>>()?;
        let mut pictures = Vec::with_capacity(full.len());
        for batch in full.chunks(crate::client::PICTURES_AT_ONCE) {
            pictures.extend(self.client.pictures(batch).map_err(remote)?.into_iter().map(|made| {
                let picture = made.map_err(remote)?;
                Ok(picture.map(|(meta, jpeg)| flock_store::CloudPicture { content_hash: meta.content_hash.map(|h| h.to_ascii_lowercase()), jpeg }))
            }));
        }
        Ok(pictures)
    }

    fn cloud_library_folder(&self) -> Option<String> {
        Some(self.library_folder().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Endpoints;

    fn store() -> DropboxStore {
        DropboxStore::new(Arc::new(Client::new(Endpoints::default(), "key", "token")), "/Photos/.photoflock/").unwrap()
    }

    #[test]
    fn paths_stay_inside_the_root() {
        let store = store();
        assert_eq!(store.root(), "/Photos/.photoflock");
        assert_eq!(store.resolve("devices/a.json").unwrap(), "/Photos/.photoflock/devices/a.json");
        for bad in ["", "/etc/passwd", "../x", "a/../b", "a//b", "./a", "a/.", "a\\b", "a\0b", "a/"] {
            assert!(store.resolve(bad).is_err(), "{bad:?}");
        }
        assert!(DropboxStore::new(Arc::new(Client::new(Endpoints::default(), "k", "t")), "Photos").is_err());
        assert!(DropboxStore::new(Arc::new(Client::new(Endpoints::default(), "k", "t")), "/").is_err());
        assert!(DropboxStore::new(Arc::new(Client::new(Endpoints::default(), "k", "t")), "/a/../b").is_err());
    }

    fn entry(folder: bool, name: &str, display: &str, lower: &str) -> crate::client::Metadata {
        crate::client::Metadata {
            folder,
            name: name.into(),
            path_display: display.into(),
            path_lower: lower.into(),
            rev: None,
            size: None,
            server_modified: None,
            client_modified: None,
            content_hash: None,
        }
    }

    #[test]
    fn relative_paths_come_from_names_not_display_paths() {
        // The folder was made as `rows`; `path_display` still says `Rows` for the file inside, and `İ` folds to a
        // longer lower case.
        let listing = Listing {
            base_lower: "/photos/.photoflock/index/x.base".into(),
            entries: vec![
                entry(true, "rows", "/Photos/.photoflock/index/X.base/rows", "/photos/.photoflock/index/x.base/rows"),
                entry(false, "1.bin", "/Photos/.photoflock/index/X.base/Rows/1.bin", "/photos/.photoflock/index/x.base/rows/1.bin"),
                entry(true, "İ", "/Photos/.photoflock/index/X.base/İ", "/photos/.photoflock/index/x.base/i\u{307}"),
                entry(false, "Ab.bin", "/Photos/.photoflock/index/X.base/İ/Ab.bin", "/photos/.photoflock/index/x.base/i\u{307}/ab.bin"),
            ],
        };
        assert_eq!(listing.files().unwrap().into_iter().map(|(p, _)| p).collect::<Vec<_>>(), vec!["rows/1.bin", "İ/Ab.bin"]);
        // A file whose folder wasn't listed is an error, not a path made up.
        let listing = Listing { base_lower: "/a".into(), entries: vec![entry(false, "x", "/A/B/x", "/a/b/x")] };
        assert!(listing.files().is_err());
        assert!(is_hidden(".tmp-x"));
        assert!(is_hidden("a/.b/c"));
        assert!(!is_hidden("a/b.c"));
    }
}
