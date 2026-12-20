//! One HTTP exchange with the server, however it's reached.

use crate::Result;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// The path and query (`/v1/info`).
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn new(method: &str, target: &str) -> Request {
        Request { method: method.into(), target: target.into(), headers: Vec::new(), body: Vec::new() }
    }

    pub fn header(mut self, name: &str, value: &str) -> Request {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn json(mut self, body: &flock_format::json::Json) -> Request {
        self.body = body.to_compact().into_bytes();
        self.header("Content-Type", "application/json")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Names as sent, in order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// A header's value, its name matched without regard to case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// How requests reach the server: over HTTPS at home, or over remote access away from it.
pub trait Transport: Send + Sync {
    /// Sends `request` and returns the server's answer, whatever its status. An error only when no answer came
    /// (`Unreachable`, `CertificateChanged`).
    fn send(&self, request: &Request) -> Result<Response>;

    /// Whether requests go over remote access (away from home), where the server refuses enrolment and pairing keys.
    fn is_remote(&self) -> bool {
        false
    }
}
