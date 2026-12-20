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

/// The server at home when it answers there, and over remote access when it doesn't: the way that answered last is
/// tried first. A wrong certificate at home isn't taken for being away (someone else answered at the address), and
/// only a server that can't be reached at all is tried the other way.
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

    /// Tries home first again (the device joined a network, and may be back home): remote access keeps answering
    /// there too, so nothing else moves a device back onto the faster way.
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
        match first.send(request) {
            Err(crate::ClientError::Unreachable(first_why)) => match second.send(request) {
                Ok(exchanged) => {
                    self.away_first.store(!away_first, Ordering::Relaxed);
                    Ok(exchanged)
                }
                Err(crate::ClientError::Unreachable(second_why)) => Err(crate::ClientError::Unreachable(format!("{first_why}; {second_why}"))),
                Err(e) => Err(e),
            },
            other => other,
        }
    }
}
