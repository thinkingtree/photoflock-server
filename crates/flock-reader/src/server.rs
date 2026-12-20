//! A library read through a PhotoFlock server (`flock-client`), as a device that can't open the library's folder does:
//! its `.photoflock` files from the server's data routes, and its photos from the server's library listing and
//! originals (docs/connecting-apps.md). A server that doesn't serve the library answers with errors, never with an
//! empty library.

use crate::source::{ListedFile, Listing, ListingHash, Readiness, Reading, Source};
use crate::Result;
use flock_client::{Client, ClientError};
use flock_format::media_kind::MediaKind;
use flock_protocol::messages::{DataEntry, FileKind, Info};
use flock_protocol::{ErrorCode, Folder};
use flock_store::paths::is_hidden;
use flock_store::{Download, ScopedStore, Store, StoreError};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct ServerSource {
    client: Arc<Client>,
    data: Arc<ServerData>,
    store: Arc<dyn Store>,
    photos: Mutex<Option<Arc<Photos>>>,
    /// As the server last said.
    readiness: Mutex<Option<Readiness>>,
}

/// The library's listing as the server last gave it, kept by its generation: listed again only once it changed.
struct Photos {
    generation: i64,
    files: Vec<ListedFile>,
    /// Each photo's SHA-256 by path, so a ranged read is of the content listed (`If-Range`).
    sha256: HashMap<String, String>,
}

impl ServerSource {
    /// The library `client`'s server serves. Nothing is asked until something is read.
    pub fn new(client: Arc<Client>) -> ServerSource {
        let data = Arc::new(ServerData { client: client.clone(), entries: Mutex::new(None) });
        let store = Arc::new(ScopedStore::read_only(data.clone()));
        ServerSource { client, data, store, photos: Mutex::new(None), readiness: Mutex::new(None) }
    }

    /// The server's `Info`, keeping what it says of the library (`readiness`).
    fn info(&self) -> std::result::Result<Info, StoreError> {
        let info = self.client.info().map_err(store_error)?;
        let readiness = info.folder(Folder::Library).map(|served| Readiness {
            ready: served.ready,
            problem: served.problem.clone(),
            reading: info.reading.as_ref().map(|r| Reading {
                library: r.folder == Folder::Library,
                listed: r.listed.max(0) as u64,
                to_read: r.to_read.max(0) as u64,
                read: r.read.max(0) as u64,
            }),
        });
        *self.readiness.lock().unwrap_or_else(|p| p.into_inner()) = readiness;
        Ok(info)
    }

    /// The library's photos: the listing kept, unless the server's generation moved on.
    fn photos(&self) -> std::result::Result<Arc<Photos>, StoreError> {
        let info = self.info()?;
        let served = info.folders.iter().find(|f| f.folder == Folder::Library).ok_or_else(not_served)?;
        let kept = self.photos.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(kept) = kept.filter(|kept| kept.generation == served.generation) {
            return Ok(kept);
        }
        let listing = self.client.listing(Folder::Library).map_err(store_error)?;
        let mut files: Vec<ListedFile> = listing
            .entries
            .into_iter()
            .map(|entry| ListedFile {
                kind: match entry.kind {
                    FileKind::Image => MediaKind::Image,
                    FileKind::Raw => MediaKind::Raw,
                    FileKind::Video => MediaKind::Video,
                },
                size: entry.size,
                // The server lists whole seconds.
                modified_ns: entry.modified.saturating_mul(1_000_000_000),
                content_hash: Some(entry.sha256),
                path: entry.path,
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let sha256 = files.iter().filter_map(|f| Some((f.path.clone(), f.content_hash.clone()?))).collect();
        let photos = Arc::new(Photos { generation: listing.generation, files, sha256 });
        *self.photos.lock().unwrap_or_else(|p| p.into_inner()) = Some(photos.clone());
        Ok(photos)
    }
}

impl Source for ServerSource {
    fn store(&self) -> Arc<dyn Store> {
        self.store.clone()
    }

    /// The server pages its whole listing in one go, so `stop` is looked at only before it's asked for.
    fn list(&self, folder: &str, stop: &AtomicBool) -> Listing {
        let folder = folder.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("/");
        let incomplete = |problem: String| Listing { files: Vec::new(), problems: vec![problem], complete: false };
        if is_hidden(&folder) {
            return incomplete(format!("{folder}: not a folder of the library"));
        }
        if stop.load(Ordering::Relaxed) {
            return Listing { complete: false, ..Listing::default() };
        }
        let photos = match self.photos() {
            Ok(photos) => photos,
            Err(e) => return incomplete(e.to_string()),
        };
        let files = photos
            .files
            .iter()
            .filter(|file| folder.is_empty() || file.path.strip_prefix(&folder).is_some_and(|rest| rest.starts_with('/')))
            .cloned()
            .collect();
        Listing { files, problems: Vec::new(), complete: true }
    }

    /// Reads the content the last listing named (an error once the photo changed since), or the file as it is now
    /// when nothing was listed yet.
    fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>> {
        if !flock_store::files::is_plain_relative(path) {
            return Err(StoreError::UnsafePath(path.to_string()).into());
        }
        let listed = self.photos.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let sha256 = listed.as_ref().and_then(|photos| photos.sha256.get(path));
        let range = offset..offset.saturating_add(length);
        match self.client.original(Folder::Library, path, Some(range), sha256.map(String::as_str)) {
            Ok(original) => Ok(Some(original.data)),
            // A photo that isn't there, of a library this server served when it was listed (one that stopped serving it
            // since says so at the next list).
            Err(ClientError::Refused(e)) if e.code == ErrorCode::NotFound && listed.is_some() => Ok(None),
            Err(ClientError::Refused(e)) if e.code == ErrorCode::NotFound => {
                self.photos()?;
                Ok(None)
            }
            // Changed since it was listed: the listing kept is stale, so the next read or list takes the photo as it is now.
            Err(ClientError::Changed) => {
                self.photos.lock().unwrap_or_else(|p| p.into_inner()).take();
                Err(store_error(ClientError::Changed).into())
            }
            Err(e) => Err(store_error(e).into()),
        }
    }

    /// Lists the library's `.photoflock` files again. `store()` answers `files`, `names` and `changed_at` from the
    /// listing it took last (taking one the first time) and reads each file afresh, so call this before reading the
    /// library anew (before `Library::read` and `IndexCache::sync`): a device file new since then isn't seen until then.
    fn refresh(&self) -> Result<()> {
        self.info()?;
        self.data.refresh().map(|_| ()).map_err(Into::into)
    }

    /// What the server said of the library at the last `refresh` (or listing).
    fn readiness(&self) -> Option<Readiness> {
        self.readiness.lock().unwrap_or_else(|p| p.into_inner()).clone()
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
        let mut entries = self.client.data_listing().map_err(|e| match e {
            // The data listing is there for every library a server serves.
            ClientError::Refused(e) if e.code == ErrorCode::NotFound => not_served(),
            other => store_error(other),
        })?;
        entries.retain(|entry| !is_hidden(&entry.path));
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let entries = Arc::new(entries);
        *self.entries.lock().unwrap_or_else(|p| p.into_inner()) = Some(entries.clone());
        Ok(entries)
    }

    fn entries(&self) -> flock_store::Result<Arc<Vec<DataEntry>>> {
        let kept = self.entries.lock().unwrap_or_else(|p| p.into_inner()).clone();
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

fn not_served() -> StoreError {
    StoreError::Refused("this server doesn't serve the library".into())
}

/// What a server's answer means for the store: this device's access refused (enrol again), the server out of reach or
/// busy (try later), or a call refused for good. Never a state of the library.
fn store_error(error: ClientError) -> StoreError {
    match error {
        // A server whose certificate changed is trusted again only by connecting it again.
        ClientError::NoKey | ClientError::NotAtHome | ClientError::CertificateChanged => StoreError::Unauthorized(error.to_string()),
        ClientError::Refused(ref e) => match e.code {
            ErrorCode::StaleKey | ErrorCode::Nonce | ErrorCode::Proof | ErrorCode::AutoConnectOff | ErrorCode::Revoked | ErrorCode::Token => {
                StoreError::Unauthorized(error.to_string())
            }
            ErrorCode::Busy => StoreError::Unavailable(error.to_string()),
            ErrorCode::BadRequest | ErrorCode::NotFound => StoreError::Refused(error.to_string()),
        },
        ClientError::Unreachable(_) | ClientError::Exchange(_) | ClientError::Changed => StoreError::Unavailable(error.to_string()),
        ClientError::ServerOutdated | ClientError::ClientOutdated | ClientError::Malformed(_) => StoreError::Refused(error.to_string()),
    }
}

impl Store for ServerData {
    fn data(&self, path: &str) -> flock_store::Result<Option<Vec<u8>>> {
        if !flock_store::files::is_plain_relative(path) {
            return Err(StoreError::UnsafePath(path.to_string()));
        }
        // A server that doesn't serve the library answers every file "not found": its data listing says which.
        self.entries()?;
        self.client.data(path).map_err(store_error)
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
    /// The file's modification time on the server, the nearest it lists. Only a writer's sweeps read this, and this
    /// store never writes.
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
