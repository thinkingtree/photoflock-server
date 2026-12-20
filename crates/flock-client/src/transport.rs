//! One HTTP exchange with the server, however it's reached.

use crate::Result;
use flock_protocol::http1::Answer;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// The path and query (`/v1/info`).
    pub target: String,
    /// Sent after `Host`, `Connection` and `Content-Length`, which the transport sets; checked before anything is
    /// sent (`http1::check_request`).
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The longest answer taken, head included: a longer one is `ExchangeError::TooLong`.
    pub limit: usize,
}

/// The longest answer most requests take: a listing page, a batch of thumbnails or previews.
pub const SMALL: usize = 64 << 20;

impl Request {
    pub fn new(method: &str, target: &str) -> Request {
        Request { method: method.into(), target: target.into(), headers: Vec::new(), body: Vec::new(), limit: SMALL }
    }

    pub fn header(mut self, name: &str, value: &str) -> Request {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn json(mut self, body: &flock_format::json::Json) -> Request {
        self.body = body.to_compact().into_bytes();
        self.header("Content-Type", "application/json")
    }

    pub fn limit(mut self, limit: usize) -> Request {
        self.limit = limit;
        self
    }
}

/// An answer, and whether it came over remote access (away from home), where the server takes no enrolment with the
/// library's key and makes no pairing keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchanged {
    pub answer: Answer,
    pub remote: bool,
}

/// How requests reach the server: over HTTPS at home, or over remote access away from it.
pub trait Transport: Send + Sync {
    /// Sends `request` and returns the server's answer, whatever its status. An error only when no whole answer came.
    fn send(&self, request: &Request) -> Result<Exchanged>;
}
