//! A device's end of the PhotoFlock server's API (docs/connecting-apps.md): enrolling with the library's connection
//! key or a pairing code, then reading what the server serves (listings, the library's `.photoflock`, thumbnails and
//! previews by content, originals by range). Requests go through a [`Transport`]: [`PinnedHttps`] at home, accepting
//! only the certificate the server's device file names, and [`RemoteAccess`] away from it.
//!
//! Every call blocks until its answer is in: call it from a thread of its own, never from inside an async runtime (a
//! remote-access transport runs one of its own).

pub mod client;
pub mod https;
#[cfg(feature = "remote")]
pub mod remote;
pub mod transport;

pub use client::{Client, KeySource, Listing, Original, Preview, Served};
pub use flock_protocol::http1::{Answer, ExchangeError};
#[cfg(feature = "remote")]
pub use flock_remote::Route;
pub use https::PinnedHttps;
#[cfg(feature = "remote")]
pub use remote::{DeviceEndpoint, RemoteAccess};
pub use transport::{Exchanged, HomeOrAway, Request, Transport};

use flock_protocol::messages::ApiError;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The server couldn't be reached at any of its addresses.
    Unreachable(String),
    /// Something answered at the server's address with a certificate other than the server's, and nothing answered
    /// with the right one: not taken for an outage.
    CertificateChanged,
    /// The exchange failed partway: lost, stalled, too long or not HTTP (`ExchangeError`). A lost one may be sent
    /// again.
    Exchange(ExchangeError),
    /// The server refused, saying why.
    Refused(ApiError),
    /// An answer this client can't read.
    Malformed(String),
    /// The server speaks only older protocols than this client: the server needs updating.
    ServerOutdated,
    /// The server speaks only newer protocols: this client needs updating.
    ClientOutdated,
    /// No token the server accepts, and no key to enrol with: the library has none to read (it hasn't synced, or this
    /// device can't read the library), so the device pairs again with a code from one that can.
    NoKey,
    /// Enrolling with the library's key, and asking for pairing keys, are done on the home network only: this device
    /// has no token the server accepts, and is away.
    NotAtHome,
    /// The file changed since the listing this device read it from: list again before reading more of it.
    Changed,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ClientError::Unreachable(why) => write!(f, "the server can't be reached: {why}"),
            ClientError::CertificateChanged => f.write_str("the server presented a certificate the library doesn't name"),
            ClientError::Exchange(e) => e.fmt(f),
            ClientError::Refused(e) => write!(f, "the server refused ({}): {}", e.code.as_str(), e.message),
            ClientError::Malformed(what) => write!(f, "the server sent an unexpected answer ({what})"),
            ClientError::ServerOutdated => f.write_str("the server is older than this client can talk to"),
            ClientError::ClientOutdated => f.write_str("the server is newer than this client can talk to"),
            ClientError::NoKey => f.write_str("no connection key to enrol with: pair again"),
            ClientError::NotAtHome => f.write_str("connect to the server once on the home network first"),
            ClientError::Changed => f.write_str("the file changed while it was read"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ExchangeError> for ClientError {
    fn from(error: ExchangeError) -> ClientError {
        ClientError::Exchange(error)
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;
