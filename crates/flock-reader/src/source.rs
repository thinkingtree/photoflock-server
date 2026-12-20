//! Where a library is read from.

use crate::Result;
use flock_format::media_kind::MediaKind;
use flock_store::Store;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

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
    /// that lists none (a folder).
    pub content_hash: Option<String>,
}

/// A folder's photos and videos (sidecars left out), sorted by path, and what couldn't be listed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub files: Vec<ListedFile>,
    pub problems: Vec<String>,
    /// False when part of the folder couldn't be listed, or the listing was stopped: a file missing from it may still
    /// be there.
    pub complete: bool,
}

/// A library to read, wherever it is: a folder (a local disk, a share, a synced cloud folder), a cloud service's API,
/// or a server. Nothing read through it changes the library.
pub trait Source: Send + Sync {
    /// The library's `.photoflock` folder. Reading it is the read half of a `flock_store::Store`; every change is
    /// refused (`flock_store::ScopedStore::read_only`).
    fn store(&self) -> Arc<dyn Store>;
    /// The photos and videos in `folder` (`/`-separated from the library's top, "" for all of it) and everything under
    /// it, with paths from the library's top.
    fn list(&self, folder: &str, stop: &AtomicBool) -> Listing;
    /// Up to `length` bytes of the photo at `path`, from `offset`: fewer at its end. None when there's no such file.
    fn read(&self, path: &str, offset: u64, length: u64) -> Result<Option<Vec<u8>>>;
    /// Which content hash the listing carries, to pair files with index rows even after they moved; None for a source
    /// that lists none.
    fn listing_hash(&self) -> Option<crate::matching::ListingHash> {
        None
    }
}
