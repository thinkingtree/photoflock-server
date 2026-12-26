//! PhotoFlock's `.photoflock` data types and codecs, byte-compatible with the PhotoFlock apps'.
//! No I/O: `flock-store` reads and writes files, `flock-media` reads photos.
//!
//! The app is the reference. `conformance/format/` holds inputs, the golden files the app makes from them, and the
//! helper's output the app's tests (not in this repository) read back; `tests/conformance.rs` checks this crate
//! against the goldens.

pub mod base64url;
pub mod browse_index;
pub mod compression;
pub mod dates;
pub mod digest_list;
pub mod envelope;
pub mod hashes;
pub mod json;
pub mod lease;
pub mod library;
pub mod manifest;
pub mod media_kind;
pub mod paths;
pub mod percent;
pub mod phone_edits;
pub mod prints;
pub mod settings;
pub mod time;
pub mod vectors;

/// Bytes that aren't the format this crate reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    Malformed(&'static str),
    /// Written by a newer PhotoFlock: nothing is read from it, and it's never taken for a missing file.
    NewerFormat(i64),
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::Malformed(what) => write!(f, "malformed {what}"),
            FormatError::NewerFormat(format) => write!(f, "written by a newer PhotoFlock (format {format})"),
        }
    }
}

impl std::error::Error for FormatError {}
