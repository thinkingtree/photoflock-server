//! Reads a PhotoFlock library without changing it: the reference reader for anyone showing a library
//! (docs/format/devices.md, browse-index.md).
//!
//! A [`Source`] is where the library is: its `.photoflock` folder, read through a store that refuses every change,
//! and the photos beside it. [`Library`] reads what the devices record (the library's ID, its Archives), an
//! [`IndexCache`] keeps a local copy of a browse index current by fetching only the months that changed, and
//! [`matching`] pairs listed files with index rows. With the `server` feature, `ServerSource` reads a library through a
//! PhotoFlock server.

pub mod browse;
pub mod folder;
pub mod index_cache;
pub mod library;
pub mod matching;
#[cfg(feature = "server")]
pub mod server;
pub mod source;

pub use browse::{browse, browse_archive, browse_inbox, Browsed, Entry};
pub use folder::FolderSource;
pub use index_cache::{IndexCache, Synced};
pub use library::{archives, Archive, Library};
#[cfg(feature = "server")]
pub use server::ServerSource;
pub use source::{InboxPlace, InboxSource, ListedFile, Listing, ListingHash, Readiness, Reading, ServedArchive, Source};

use flock_format::browse_index::NotAnIndex;
use flock_store::StoreError;
use std::fmt;

#[derive(Debug)]
pub enum ReaderError {
    /// Reading the library or the local cache failed.
    Store(StoreError),
    /// A browse index's manifest isn't an index's, or is in a newer row format.
    Index(String, NotAnIndex),
}

impl fmt::Display for ReaderError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ReaderError::Store(e) => write!(f, "{e}"),
            ReaderError::Index(id, e) => write!(f, "index {id}: {e}"),
        }
    }
}

impl std::error::Error for ReaderError {}

impl From<StoreError> for ReaderError {
    fn from(e: StoreError) -> Self {
        ReaderError::Store(e)
    }
}

impl From<std::io::Error> for ReaderError {
    fn from(e: std::io::Error) -> Self {
        ReaderError::Store(StoreError::Io(e))
    }
}

pub type Result<T> = std::result::Result<T, ReaderError>;
