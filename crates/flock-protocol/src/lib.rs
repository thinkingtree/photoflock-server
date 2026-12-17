//! The helper's connection protocol: what the helper publishes in the library for devices to find and enrol with,
//! and the messages of its HTTPS API. Shared by the helper and (through UniFFI) the PhotoFlock apps, so both ends
//! encode and check every message the same way. `conformance/protocol/` holds golden files both sides test against.
//!
//! JSON uses `flock_format::json`: sorted keys, compact, integers as integers.
//!
//! **Enrolment.** The helper keeps a random secret in `helpers/<helper-id>/connect.json` (`ConnectKey`), which every
//! device that reads the library gets through its sync. A device asks the helper for a nonce (`Hello`), answers with
//! an HMAC-SHA256 of the nonce and its own ID under that secret (`enrol_proof`), and gets a token of its own back
//! (`Enrolled`). The secret itself never crosses the network. The helper replaces the secret daily and accepts the
//! one before for a grace period, so a device whose copy of `connect.json` is a sync behind still enrols.

pub mod frame;
pub mod hmac;
pub mod messages;

pub use messages::*;

/// The protocol version both ends speak. A helper answers `Hello` with its own; a device that doesn't know it stops.
/// What's added without changing a message a device already reads is named in `Hello.features` instead.
pub const PROTOCOL: i64 = 1;

/// The folder under `.photoflock` the helper writes its connection files to.
pub const HELPERS_FOLDER: &str = "helpers";

/// `helpers/<id>/connect.json`: the enrolment key, present only while automatic connection is on.
pub fn connect_path(helper: &str) -> String {
    format!("{HELPERS_FOLDER}/{helper}/connect.json")
}

/// API paths.
pub mod paths {
    pub const HELLO: &str = "/v1/hello";
    pub const ENROL: &str = "/v1/enrol";
    pub const INFO: &str = "/v1/info";
    pub const LISTING: &str = "/v1/listing";
    pub const THUMBNAILS: &str = "/v1/thumbnails";
    /// `POST /v1/previews`: previews by content (`PreviewsRequest`), from a helper whose `Hello` lists
    /// `FEATURE_PREVIEWS`. An older helper answers `not-found`.
    pub const PREVIEWS: &str = "/v1/previews";
    /// `GET /v1/preview?path=<percent-encoded relative path>`: a RAW's largest embedded JPEG.
    pub const PREVIEW: &str = "/v1/preview";
    /// `GET /v1/original?path=<percent-encoded relative path>`, with `Range` honoured.
    pub const ORIGINAL: &str = "/v1/original";
    /// `POST /v1/console`: a one-time link that opens the helper's status page signed in (`ConsoleLink`).
    pub const CONSOLE: &str = "/v1/console";
}

/// Why a message couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

pub type Result<T> = std::result::Result<T, ProtocolError>;
