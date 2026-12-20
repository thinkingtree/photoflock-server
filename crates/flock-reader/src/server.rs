//! A library read through a PhotoFlock server (`flock-client`), as a device that can't open the library's folder does:
//! its `.photoflock` files from the server's data routes, and its photos from the server's library listing and
//! originals (docs/connecting-apps.md). Only for a server that serves the library (`Info`'s folders name it).

use crate::source::{ListedFile, Listing, ListingHash, Source};
use crate::Result;
use flock_client::{Client, ClientError};
use flock_format::media_kind::MediaKind;
use flock_protocol::messages::{DataEntry, FileKind};
use flock_protocol::Folder;
use flock_store::paths::is_hidden;
use flock_store::{Download, ScopedStore, Store, StoreError};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub struct ServerSource {
    client: Arc<Client>,
    data: Arc<ServerData>,
    store: Arc<dyn Store>,
}

impl ServerSource {
    /// The library `client`'s server serves. Nothing is asked until something is read.
    pub fn new(client: Arc<Client>) -> ServerSource {
        let data = Arc::new(ServerData { client: client.clone(), entries: Mutex::new(None) });
        let store = Arc::new(ScopedStore::read_only(data.clone()));
        ServerSource { client, data, store }
    }

    /// Lists the library's `.photoflock` files again: `store()` answers from the listing it took last (taking one the
    /// first time), so call this before reading the library anew (before each `IndexCache::sync`).
    pub fn refresh(&self) -> Result<()> {
        self.data.refresh().map(|_| ()).map_err(Into::into)
    }
}

impl Source for ServerSource {
    fn store(&self) -> Arc<dyn Store> {
        self.store.clone()
    }

    fn list(&self, folder: &str, _stop: &AtomicBool) -> Listing {
        let folder = folder.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/");
        let listing = match self.client.listing(Folder::Library) {
            Ok(listing) => listing,
            Err(e) => return Listing { files: Vec::new(), problems: vec![e.to_string()], complete: false },
        };
        let mut files: Vec<ListedFile> = listing
            .entries
            .into_iter()
            .filter(|entry| folder.is_empty() || entry.path.strip_prefix(&folder).is_some_and(|rest| rest.starts_with('/')))
            .map(|entry| ListedFile {
                kind: match entry.kind {
                    FileKind::Image => MediaKind::Image,
                    FileKind::Raw => MediaKind::Raw,
                    FileKind::Video => MediaKind::Video,
                },
                size: entry.size,
                modified_ns: entry.modified.saturating_mul(1_000_000_000),
                content_hash: Some(entry.sha256),
                path: entry.path,
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Listing { files, problems: Vec::new(), complete: true }
    }

    fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        if !flock_store::files::is_plain_relative(path) {
            return Err(StoreError::UnsafePath(path.to_string()).into());
        }
        let range = offset..offset.saturating_add(length);
        match self.client.original(Folder::Library, path, Some(range), None) {
            Ok(original) => Ok(Some(original.data)),
            Err(ClientError::Refused(e)) if e.code == flock_protocol::ErrorCode::NotFound => Ok(None),
            Err(e) => Err(unavailable(e).into()),
        }
    }

    /// The server lists every photo with its content's SHA-256, which index rows record too.
    fn listing_hash(&self) -> Option<ListingHash> {
        Some(ListingHash::Sha256)
    }
}

/// The library's `.photoflock` folder as the server serves it: read-only (wrapped in `ScopedStore::read_only`, and
/// refusing every change itself), answering listings from the last data listing taken.
struct ServerData {
    client: Arc<Client>,
    entries: Mutex<Option<Arc<Vec<DataEntry>>>>,
}

impl ServerData {
    fn refresh(&self) -> flock_store::Result<Arc<Vec<DataEntry>>> {
        let mut entries = self.client.data_listing().map_err(unavailable)?;
        entries.retain(|entry| !is_hidden(&entry.path));
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let entries = Arc::new(entries);
        *self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(entries.clone());
        Ok(entries)
    }

    fn entries(&self) -> flock_store::Result<Arc<Vec<DataEntry>>> {
        let kept = self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        match kept {
            Some(entries) => Ok(entries),
            None => self.refresh(),
        }
    }
}

/// `folder`'s prefix in a path from the store's top: "" for the top.
fn prefix(folder: &str) -> String {
    let folder = folder.trim_matches('/');
    if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}/")
    }
}

fn refused(path: &str) -> StoreError {
    StoreError::NotWritable(path.to_string())
}

/// A server that couldn't be reached, or refused: never read as a state of the library.
fn unavailable(error: ClientError) -> StoreError {
    match error {
        ClientError::NoKey | ClientError::Refused(_) => StoreError::Unauthorized(error.to_string()),
        other => StoreError::Unavailable(other.to_string()),
    }
}

impl Store for ServerData {
    fn data(&self, path: &str) -> flock_store::Result<Option<Vec<u8>>> {
        if !flock_store::files::is_plain_relative(path) {
            return Err(StoreError::UnsafePath(path.to_string()));
        }
        self.client.data(path).map_err(unavailable)
    }
    fn write(&self, path: &str, _data: &[u8]) -> flock_store::Result<()> {
        Err(refused(path))
    }
    fn create_exclusively(&self, path: &str, _data: &[u8]) -> flock_store::Result<bool> {
        Err(refused(path))
    }
    fn retire(&self, path: &str) -> flock_store::Result<Option<Vec<u8>>> {
        Err(refused(path))
    }
    fn remove(&self, path: &str) -> flock_store::Result<()> {
        Err(refused(path))
    }
    fn files(&self, folder: &str) -> flock_store::Result<Vec<String>> {
        let prefix = prefix(folder);
        Ok(self.entries()?.iter().filter_map(|entry| entry.path.strip_prefix(&prefix).map(str::to_string)).collect())
    }
    fn names(&self, folder: &str) -> flock_store::Result<Vec<String>> {
        let prefix = prefix(folder);
        let names: BTreeSet<String> = self
            .entries()?
            .iter()
            .filter_map(|entry| entry.path.strip_prefix(&prefix))
            .filter_map(|rest| rest.split('/').next())
            .map(str::to_string)
            .collect();
        Ok(names.into_iter().collect())
    }
    /// The server's modification time: it's the server's own copy, which no sync client backdates.
    fn changed_at(&self, path: &str) -> flock_store::Result<Option<i64>> {
        Ok(self.entries()?.iter().find(|entry| entry.path == path).map(|entry| entry.modified_ns.div_euclid(1_000_000_000)))
    }
    fn remove_empty_folders(&self, _folder: &str) {}
    fn locked(&self, folder: &str, _body: &mut dyn FnMut() -> flock_store::Result<()>) -> flock_store::Result<()> {
        Err(refused(folder))
    }
    fn cloud_download(&self, _folder: flock_store::CloudFolder, path: &str, _to: Download) -> flock_store::Result<bool> {
        Err(refused(path))
    }
}
