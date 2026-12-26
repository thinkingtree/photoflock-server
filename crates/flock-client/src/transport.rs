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

    /// The certificate (`Connection.fingerprint`) of the one server this reaches at home, which an enrolment is made for
    /// (`EnrolRequest::bound`). None when it's known by something else.
    fn certificate(&self) -> Option<&str> {
        None
    }
}

/// The server at home when it answers there, and over remote access when it doesn't: the way that answered last is
/// tried first. Another way is tried only when nothing was sent (the server can't be reached, or someone else answered
/// at its home address: another server on a network like home's), so no request goes twice.
pub struct HomeOrAway<Home: Transport, Away: Transport> {
    home: Home,
    away: Option<Away>,
    away_first: std::sync::atomic::AtomicBool,
}

impl<Home: Transport, Away: Transport> HomeOrAway<Home, Away> {
    /// `away` is None for a server without remote access.
    pub fn new(home: Home, away: Option<Away>) -> Self {
        HomeOrAway { home, away, away_first: std::sync::atomic::AtomicBool::new(false) }
    }

    /// Tries home first again. Call it when the device joins a network, and when it's told `NotAtHome`: remote access
    /// keeps answering at home too, so nothing else moves a device back onto the faster way, or to where it can enrol
    /// again.
    pub fn look_again(&self) {
        self.away_first.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

impl<Home: Transport, Away: Transport> Transport for HomeOrAway<Home, Away> {
    fn send(&self, request: &Request) -> Result<Exchanged> {
        use std::sync::atomic::Ordering;
        let Some(away) = &self.away else { return self.home.send(request) };
        let away_first = self.away_first.load(Ordering::Relaxed);
        let (first, second): (&dyn Transport, &dyn Transport) = if away_first { (away, &self.home) } else { (&self.home, away) };
        use crate::ClientError::{CertificateChanged, Unreachable};
        let first_failure = match first.send(request) {
            Err(e @ (Unreachable(_) | CertificateChanged)) => e,
            other => return other,
        };
        match second.send(request) {
            Ok(exchanged) => {
                self.away_first.store(!away_first, Ordering::Relaxed);
                Ok(exchanged)
            }
            // Neither way: a wrong certificate is what to tell, else both reasons.
            Err(second_failure @ (Unreachable(_) | CertificateChanged)) => Err(match (first_failure, second_failure) {
                (Unreachable(first), Unreachable(second)) => Unreachable(format!("{first}; {second}")),
                _ => CertificateChanged,
            }),
            Err(e) => Err(e),
        }
    }

    fn certificate(&self) -> Option<&str> {
        self.home.certificate()
    }
}
