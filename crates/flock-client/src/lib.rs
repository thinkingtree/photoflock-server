//! A device's end of the PhotoFlock server's API (docs/connecting-apps.md): enrolling with the library's connection
//! key or a pairing code, then reading what the server serves (listings, the library's `.photoflock`, thumbnails and
//! previews by content, originals by range). Requests go through a [`Transport`]: [`PinnedHttps`] at home, accepting
//! only the certificate the server's device file names.

pub mod client;
pub mod https;
pub mod transport;

pub use client::{Client, KeySource};
pub use https::PinnedHttps;
pub use transport::{Request, Response, Transport};

use flock_protocol::messages::ApiError;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The server couldn't be reached at any of its addresses.
    Unreachable(String),
    /// Something answered with a certificate other than the server's: not taken for an outage.
    CertificateChanged,
    /// The server refused, saying why.
    Refused(ApiError),
    /// An answer this client can't read.
    Malformed(String),
    /// The server speaks only older protocols than this client: the server needs updating.
    ServerOutdated,
    /// The server speaks only newer protocols: this client needs updating.
    ClientOutdated,
    /// No token, and no key to enrol with (none in the library, or automatic connection is off).
    NoKey,
    /// Enrolment is only taken on the home network: this device has no token the server accepts, and is away.
    EnrolAtHome,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ClientError::Unreachable(why) => write!(f, "the server can't be reached: {why}"),
            ClientError::CertificateChanged => f.write_str("the server presented a certificate the library doesn't name"),
            ClientError::Refused(e) => write!(f, "the server refused ({}): {}", e.code.as_str(), e.message),
            ClientError::Malformed(what) => write!(f, "the server sent an unexpected answer ({what})"),
            ClientError::ServerOutdated => f.write_str("the server is older than this client can talk to"),
            ClientError::ClientOutdated => f.write_str("the server is newer than this client can talk to"),
            ClientError::NoKey => f.write_str("no connection key to enrol with"),
            ClientError::EnrolAtHome => f.write_str("connect to the server once on the home network first"),
        }
    }
}

impl std::error::Error for ClientError {}

pub type Result<T> = std::result::Result<T, ClientError>;
