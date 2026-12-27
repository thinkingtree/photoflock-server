//! Where a library is read from.

use crate::Result;
use flock_format::browse_index::Row;
use flock_format::media_kind::MediaKind;
use flock_store::Store;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Which content hash a listing carries, lowercase hex (a service that gives another form, such as OneDrive's base64
/// QuickXorHash, converts it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListingHash {
    Dropbox,
    OneDrive,
    Sha256,
}

impl ListingHash {
    /// The row's hash of this kind, lowercase; None when it records none.
    pub fn of(self, row: &Row) -> Option<String> {
        match self {
            ListingHash::Dropbox => row.dropbox.as_deref(),
            // Rows keep fields the helper doesn't write among the others.
            ListingHash::OneDrive => row.other.get("onedrive").and_then(flock_format::json::Json::as_str),
            ListingHash::Sha256 => row.sha256.as_deref(),
        }
        .map(str::to_ascii_lowercase)
    }
}

/// A photo or video a source lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedFile {
    /// `/`-separated, from the top of the listed folder.
    pub path: String,
    pub kind: MediaKind,
    pub size: i64,
    /// Nanoseconds since 1970.
    pub modified_ns: i64,
    /// The content hash the source lists the file with (`Source::listing_hash`), lowercase hex; None from a source
    /// that lists none (a folder), or for a file it has none for.
    pub content_hash: Option<String>,
}

/// A folder's photos and videos (sidecars left out), sorted by path, and what couldn't be listed.
/// How much of the library a source that reads it through something else (a server) has yet
/// (`Source::readiness`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Readiness {
    /// The server has been through the library at least once. Until then what's listed is part of it, or none, and
    /// asking again later lists more: say it's still being read, not that it's empty.
    pub ready: bool,
    /// Why the server's last pass couldn't list the whole library (its Dropbox isn't connected, a folder it couldn't
    /// read): what's listed is all it serves, which may be none of it.
    pub problem: Option<String>,
    /// What the server is reading now, and how far.
    pub reading: Option<Reading>,
}

/// How far a server is through reading a folder (`Readiness::reading`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    /// The library (else the Archive, which a pass reads first).
    pub library: bool,
    /// Files found so far.
    pub listed: u64,
    /// Of those, the ones that changed since it last read them.
    pub to_read: u64,
    /// Of those, the ones read.
    pub read: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub files: Vec<ListedFile>,
    pub problems: Vec<String>,
    /// False when part of the folder couldn't be listed, or the listing was stopped: a file missing from it may still
    /// be there.
    pub complete: bool,
}

/// An Archive served beside a library (`Source::archive`).
#[derive(Clone)]
pub struct ServedArchive {
    /// The Archive the server last found its folder to be, by ID; None until it found one. A folder whose photos were
    /// replaced by others keeps its ID until the server finds it to be another Archive.
    pub id: Option<String>,
    /// Its photos, with paths from the Archive's top. Its `store` is the library's.
    pub source: Arc<dyn Source>,
}

/// Where an Inbox is in a cloud account, as the Macs record it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxPlace {
    pub provider: String,
    /// `/`-separated, with no leading `/`.
    pub path: String,
}

/// An Inbox served beside a library (`Source::inboxes`): a folder new photos arrive in, before a Mac sorts them.
#[derive(Clone)]
pub struct InboxSource {
    /// The same from one time to the next, and its browse index's base layer's.
    pub id: String,
    /// None for a folder no Mac records in a cloud account: a change made on a phone can't name its photos.
    pub place: Option<InboxPlace>,
    /// Photos there the server hasn't read yet, which its listing lacks.
    pub unread: u64,
    /// Its photos, with paths from its top. Its `store` is the library's. One the server can't reach lists nothing, and
    /// its `readiness` has the reason.
    pub source: Arc<dyn Source>,
}

/// A library to read, wherever it is: a folder (a local disk, a share, a synced cloud folder), a cloud service's API,
/// or a server. Nothing read through it changes the library.
pub trait Source: Send + Sync {
    /// The library's `.photoflock` folder. Reading it is the read half of a `flock_store::Store`; every change is
    /// refused (`flock_store::ScopedStore::read_only`).
    fn store(&self) -> Arc<dyn Store>;
    /// The photos and videos in `folder` (`/`-separated from the library's top, "" for all of it) and everything under
    /// it, with paths from the library's top. A folder that isn't there lists as empty and complete; one that can't be
    /// a folder of the library's photos (a link, a hidden folder) as incomplete.
    fn list(&self, folder: &str, stop: &AtomicBool) -> Listing;
    /// Up to `length` bytes of the photo (or a RAW's sidecar) at `path`, from `offset`: fewer at its end. None when
    /// there's no such photo: nothing there, a folder, a link, or a file that isn't a photo. An error for a path that
    /// isn't a plain relative one (`flock_store::files::is_plain_relative`), or when it can't be read.
    fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>>;
    /// Which content hash the listing carries, to pair files with index rows even after they moved; None for a source
    /// that lists none.
    fn listing_hash(&self) -> Option<ListingHash> {
        None
    }
    /// Lets go of what the source keeps from earlier reads, so what follows reads the library as it is now (a server's
    /// listing of `.photoflock`). Nothing for a source that keeps nothing.
    fn refresh(&self) -> Result<()> {
        Ok(())
    }
    /// The Archive a source (a server) serves beside the library, as of the last `refresh`; `browse_archive` reads it.
    /// None from a source that serves none, and from a folder: an Archive elsewhere is a source of its own. An error
    /// when which Archive it is can't be read, or when it's on a server of its own that doesn't answer. May wait for
    /// a server: the library's, for what says which Archive it is, and the Archive's own.
    fn archive(&self) -> Result<Option<ServedArchive>> {
        Ok(None)
    }
    /// The Inboxes a source (a server) serves beside the library, as of the last `refresh`; `browse_inbox` reads each.
    /// Macs can have different ones. None from a folder, and from a server older than serving them. Asks nothing.
    fn inboxes(&self) -> Vec<InboxSource> {
        Vec::new()
    }
    /// How much of the library the source has, as of the last `refresh`: None for one that always has all of it (a
    /// folder).
    fn readiness(&self) -> Option<Readiness> {
        None
    }
}
