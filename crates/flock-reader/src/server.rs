//! A library read through a PhotoFlock server (`flock-client`), as a device that can't open the library's folder does:
//! its `.photoflock` files from the server's data routes, and its photos from the server's library listing and
//! originals (docs/connecting-apps.md), and those of the library's Archive when the server serves it too
//! (`Source::archive`), or when another server does (`ServerSource::with_archive_on`), and of the Inboxes it serves
//! (`Source::inboxes`). A server that doesn't serve the library answers with errors, never with an empty library.

use crate::source::{InboxPlace, InboxSource, ListedFile, Listing, ListingHash, Readiness, Reading, ServedArchive, Source};
use crate::Result;
use flock_client::{Client, ClientError, Served};
use flock_format::browse_index;
use flock_format::library::{is_valid_id, DIGESTS_FOLDER, FACTS_FOLDER};
use flock_format::media_kind::MediaKind;
use flock_protocol::messages::{DataEntry, FileKind, Info, ServedFolder, ServedInbox};
use flock_protocol::{ErrorCode, Folder};
use flock_store::paths::is_hidden;
use flock_store::{Download, ManifestedFolder, ScopedStore, Store, StoreError};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct ServerSource {
    /// Whose photos it lists: the library's, or for the library's `archive` or one of its `inboxes`, that one's.
    folder: Served,
    client: Arc<Client>,
    data: Arc<ServerData>,
    store: Arc<dyn Store>,
    photos: Mutex<Option<Arc<Photos>>>,
    /// What the server last said of itself, the same for the library and its Archive.
    info: Arc<Mutex<Option<Info>>>,
    /// The library's Archive, whether or not the server serves one; None for the Archive itself.
    archive: Option<Arc<ServerSource>>,
    /// The Archive on another server, for when this one serves none.
    elsewhere: Option<Elsewhere>,
    /// The Inboxes found so far, by ID, each with the listing it keeps.
    inboxes: Mutex<BTreeMap<String, Arc<ServerSource>>>,
}

/// An Archive on another server than the library.
struct Elsewhere {
    source: Arc<ServerSource>,
    /// Its server has said what it serves since the last `refresh` of the library. What it said before stays until it
    /// does again: an Archive someone still holds is as ready as it was.
    asked: AtomicBool,
}

impl Elsewhere {
    fn info(&self) -> std::result::Result<Info, StoreError> {
        if let Some(info) = self.source.last_info().filter(|_| self.asked.load(Ordering::Relaxed)) {
            return Ok(info);
        }
        let info = self.source.info()?;
        self.asked.store(true, Ordering::Relaxed);
        Ok(info)
    }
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
        ServerSource::with(client, None)
    }

    /// The library `client`'s server serves, and beside it, when that server serves no Archive, the one `archive`'s
    /// server does. What says which Archive it is, and dates its photos, is read from the library.
    pub fn with_archive_on(client: Arc<Client>, archive: Arc<Client>) -> ServerSource {
        ServerSource::with(client, Some(archive))
    }

    fn with(client: Arc<Client>, elsewhere: Option<Arc<Client>>) -> ServerSource {
        let data = Arc::new(ServerData { client: client.clone(), entries: Mutex::new(None) });
        let store: Arc<dyn Store> = Arc::new(ScopedStore::read_only(data.clone()));
        let library = ServerSource {
            folder: Served::Library,
            client,
            data,
            store,
            photos: Mutex::new(None),
            info: Arc::default(),
            archive: None,
            elsewhere: None,
            inboxes: Mutex::default(),
        };
        let archive = library.beside(Served::Archive);
        let elsewhere = elsewhere.map(|client| Elsewhere {
            source: Arc::new(ServerSource { client, info: Arc::default(), ..library.beside(Served::Archive) }),
            asked: AtomicBool::new(false),
        });
        ServerSource { archive: Some(Arc::new(archive)), elsewhere, ..library }
    }

    /// Another folder of the same server, whose dates the library's files have.
    fn beside(&self, folder: Served) -> ServerSource {
        ServerSource {
            folder,
            client: self.client.clone(),
            data: self.data.clone(),
            store: self.store.clone(),
            photos: Mutex::new(None),
            info: self.info.clone(),
            archive: None,
            elsewhere: None,
            inboxes: Mutex::default(),
        }
    }

    /// The server's `Info`, kept for `readiness` and `archive`.
    fn info(&self) -> std::result::Result<Info, StoreError> {
        let info = self.client.info().map_err(store_error)?;
        *self.info.lock().unwrap_or_else(|p| p.into_inner()) = Some(info.clone());
        Ok(info)
    }

    /// What the server said of itself last. Asks nothing.
    fn last_info(&self) -> Option<Info> {
        self.info.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The folder's photos: the listing kept, unless the server's generation moved on.
    fn photos(&self) -> std::result::Result<Arc<Photos>, StoreError> {
        let info = self.info()?;
        let served = self.folder.found(&info).ok_or_else(|| not_served(self.folder.folder()))?;
        let kept = self.photos.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(kept) = kept.filter(|kept| kept.generation == served.generation) {
            return Ok(kept);
        }
        let listing = self.client.listing(&self.folder).map_err(store_error)?;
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
        match self.client.original(&self.folder, path, Some(range), sha256.map(String::as_str)) {
            Ok(original) => Ok(Some(original.data)),
            // A photo that isn't there, of a folder this server served when it was listed (one that stopped serving it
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
        // Asked when the Archive is: a server that doesn't answer mustn't keep the library waiting.
        if let Some(elsewhere) = &self.elsewhere {
            elsewhere.asked.store(false, Ordering::Relaxed);
        }
        self.data.refresh().map(|_| ()).map_err(Into::into)
    }

    /// The Archive, when the server said at the last `refresh` (or listing) that it serves one. Its ID is the one the
    /// server publishes that folder's digest list (docs/format/facts.md) and base layer under: it found it by the
    /// Archive's samples on disk, which a listing of photos couldn't tell as well (a sample may be any file). When it's
    /// another server's, that server is asked here, and again by each call until it has answered since the last `refresh`:
    /// one that was asleep is found once it's up. An error is that server's, or the library's when what says which
    /// Archive it is can't be read.
    fn archive(&self) -> Result<Option<ServedArchive>> {
        let serves = |info: &Info| info.folder(Folder::Archive).is_some();
        let (Some(mut info), Some(mut archive)) = (self.last_info(), self.archive.clone()) else { return Ok(None) };
        if !serves(&info) {
            let Some(elsewhere) = &self.elsewhere else { return Ok(None) };
            info = elsewhere.info()?;
            if !serves(&info) {
                return Ok(None);
            }
            archive = elsewhere.source.clone();
        }
        let facts = ManifestedFolder::new(self.store.as_ref(), &format!("{FACTS_FOLDER}/{}", info.helper), &[]).manifest()?;
        let lists: BTreeSet<&str> = facts
            .iter()
            .flat_map(|manifest| &manifest.files)
            .filter_map(|entry| entry.path.strip_prefix(DIGESTS_FOLDER)?.strip_prefix('/')?.split('/').next())
            .filter(|id| is_valid_id(id))
            .collect();
        // The library's list is among them, and one from before its ID changed can be: the base layer says which is which.
        let mut archives = Vec::new();
        for id in lists {
            let layer = ManifestedFolder::new(self.store.as_ref(), &browse_index::path(&browse_index::base_layer_id(id)), &[]);
            let manifest = match layer.manifest() {
                Err(StoreError::Format(..)) => None,
                read => read?,
            };
            // Only what says whose layer it is: rows in a format newer than this build reads don't change that.
            let attributes = manifest.and_then(|manifest| manifest.attributes).unwrap_or_default();
            let is = |key: &str, value: &str| attributes.get(key).is_some_and(|v| v == value);
            if is("role", browse_index::Role::Archive.as_str()) && is("id", id) {
                archives.push(id.to_string());
            }
        }
        // More than one is a server between two answers: none is sure yet.
        let id = if archives.len() == 1 { archives.pop() } else { None };
        Ok(Some(ServedArchive { id, source: archive }))
    }

    fn inboxes(&self) -> Vec<InboxSource> {
        // Only the library's own source has any beside it.
        let Some(info) = self.last_info().filter(|_| self.folder == Served::Library) else { return Vec::new() };
        let mut kept = self.inboxes.lock().unwrap_or_else(|p| p.into_inner());
        kept.retain(|id, _| info.inboxes().any(|(_, inbox)| inbox.id == *id));
        let source = |(_, inbox): (&ServedFolder, &ServedInbox)| InboxSource {
            id: inbox.id.clone(),
            place: inbox.place.as_ref().map(|p| InboxPlace { provider: p.provider.clone(), path: p.path.clone() }),
            unread: inbox.unread.max(0) as u64,
            source: kept.entry(inbox.id.clone()).or_insert_with(|| Arc::new(self.beside(Served::Inbox(inbox.id.clone())))).clone(),
        };
        info.inboxes().map(source).collect()
    }

    /// What the server said of the folder at the last `refresh` (or listing).
    fn readiness(&self) -> Option<Readiness> {
        let info = self.last_info()?;
        self.folder.found(&info).map(|served| Readiness {
            ready: served.ready,
            problem: served.problem.clone(),
            reading: info.reading.as_ref().map(|r| Reading {
                library: r.folder == Folder::Library,
                listed: r.listed.max(0) as u64,
                to_read: r.to_read.max(0) as u64,
                read: r.read.max(0) as u64,
            }),
        })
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
            ClientError::Refused(e) if e.code == ErrorCode::NotFound => not_served(Folder::Library),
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

fn not_served(folder: Folder) -> StoreError {
    let name = match folder {
        Folder::Library => "the library",
        Folder::Archive => "an Archive",
        Folder::Inbox => "an Inbox",
    };
    StoreError::Refused(format!("this server doesn't serve {name}"))
}

/// What a server's answer means for the store: this device's access refused (enrol again), the server out of reach or
/// busy (try later), or a call refused for good. Never a state of the library.
fn store_error(error: ClientError) -> StoreError {
    match error {
        // A server whose certificate changed is trusted again only by connecting it again.
        ClientError::NoKey | ClientError::NotAtHome | ClientError::CertificateChanged => StoreError::Unauthorized(error.to_string()),
        ClientError::Refused(ref e) => match e.code {
            ErrorCode::StaleKey
            | ErrorCode::Nonce
            | ErrorCode::Proof
            | ErrorCode::AutoConnectOff
            | ErrorCode::Revoked
            | ErrorCode::Token
            | ErrorCode::NotApproved
            | ErrorCode::EditsOff => StoreError::Unauthorized(error.to_string()),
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
