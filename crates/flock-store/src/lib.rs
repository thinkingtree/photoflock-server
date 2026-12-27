//! Writes a library's `.photoflock` folder by the Mac's rules: every file made in a temporary file and renamed into
//! place whole, write-once files named by their hash, the manifest saved last, and a writer lease taken only where no
//! other device's is live.
//!
//! Only the parts the NAS helper uses are here: hashed files but not numbered ones (the helper writes no packs), and no
//! settings listing or trash.

pub mod devices;
pub mod files;
pub mod folder;
pub mod lease;
pub mod paths;
pub mod store;
pub mod walk;

pub use folder::{ManifestedFolder, Transaction, Update};
pub use lease::{Clock, Holding, LeaseFile, LeaseHolder, Renewal, Taking};
pub use store::{keyed_lock, CloudBody, CloudFile, CloudFolder, CloudPicture, Download, LocalStore, ScopedStore, Store, TEMPORARY_EXTENSION};

use flock_format::FormatError;
use std::fmt;
use std::io;

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    /// A file there that can't be read as what it should be (damaged, or a newer format): never taken for none.
    Format(String, FormatError),
    /// The folder holds files but no manifest, and some arrived recently: maybe still arriving with the manifest to
    /// follow. Nothing was changed.
    UnlistedFiles(Vec<String>),
    /// A path that would leave the store, or pass through a symbolic link.
    UnsafePath(String),
    /// A write outside the paths this store may change (`ScopedStore`): refused before it reached the storage.
    NotWritable(String),
    /// The storage behind the store (a cloud API) couldn't be reached, or kept asking to wait: try again later. Never
    /// read as a state of the library.
    Unavailable(String),
    /// The storage behind the store refused this device's access: connecting it again is the only way on.
    Unauthorized(String),
    /// The storage behind the store refused the call for good (full, a name it won't take…).
    Refused(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "{e}"),
            StoreError::Format(path, e) => write!(f, "{path}: {e}"),
            StoreError::UnlistedFiles(paths) => write!(f, "the folder holds {} files without a manifest", paths.len()),
            StoreError::UnsafePath(path) => write!(f, "refusing a path outside the store or through a link: {path}"),
            StoreError::NotWritable(path) => write!(f, "refusing to write {path}: not one of this device's own files"),
            StoreError::Unavailable(why) | StoreError::Unauthorized(why) | StoreError::Refused(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;
