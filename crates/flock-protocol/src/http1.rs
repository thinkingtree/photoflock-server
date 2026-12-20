//! One HTTP/1.1 exchange as a device has it with the server, apart from how the bytes travel (TLS at home, a QUIC
//! stream away from it): the request's head, checked before anything is sent, and the answer read as it arrives, held
//! once in memory, never longer than the caller takes and never shorter than its `Content-Length`.

use std::time::Duration;

/// An HTTP answer, and how long its first byte took from the request being sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub code: u16,
    /// Header names as sent, in order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub first_byte: Duration,
}

impl Answer {
    /// A header's value, its name matched without regard to case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// Why an exchange failed: what a caller does next differs (send again on a new connection, wait, or give up on this
/// answer while the server is fine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeError {
    /// A request `check_request` refuses: nothing was sent.
    Refused(String),
    /// The connection or stream went before the answer was whole (the server restarted or reset the stream, or the
    /// network changed).
    Lost(String),
    /// Nothing moved for the stall limit.
    TimedOut,
    /// The answer isn't HTTP as the server writes it.
    Malformed(String),
    /// The answer is longer than the caller takes; with its status when its head said so (a whole file where a range
    /// was asked for is a 200).
    TooLong(Option<u16>),
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExchangeError::Refused(m) => write!(f, "not sent: {m}"),
            ExchangeError::Lost(m) => write!(f, "lost: {m}"),
            ExchangeError::TimedOut => f.write_str("the server stopped answering"),
            ExchangeError::Malformed(m) => write!(f, "malformed answer: {m}"),
            ExchangeError::TooLong(_) => f.write_str("answer too long"),
        }
    }
}

impl std::error::Error for ExchangeError {}

/// The headers `request_head` sets itself: any given are left out.
const RESERVED: [&str; 3] = ["host", "connection", "content-length"];

/// Whether a request can be sent: a method of capitals, a target of visible ASCII starting `/`, header names of
/// visible ASCII and values with no control characters but tab, so nothing given can break the head.
pub fn check_request(method: &str, target: &str, headers: &[(String, String)]) -> Result<(), ExchangeError> {
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(ExchangeError::Refused(format!("not a method: {method}")));
    }
    if !target.starts_with('/') || !target.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ExchangeError::Refused(format!("not a request target: {target}")));
    }
    for (name, value) in headers {
        let name_ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() && b != b':');
        let value_ok = value.bytes().all(|b| b == b'\t' || !b.is_ascii_control());
        if !name_ok || !value_ok {
            return Err(ExchangeError::Refused(format!("a header this can't send: {name}")));
        }
    }
    Ok(())
}

/// A checked request's head: `Host`, `Connection: close` and `Content-Length` set here, then `headers` as given.
pub fn request_head(method: &str, target: &str, headers: &[(String, String)], body_length: usize) -> Result<String, ExchangeError> {
    check_request(method, target, headers)?;
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: helper\r\nConnection: close\r\nContent-Length: {body_length}\r\n");
    for (name, value) in headers.iter().filter(|(name, _)| !RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r))) {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    Ok(head)
}

/// An answer read as its bytes arrive (`push`), however they're split, to `finish` when the stream ends, or as soon as
/// `is_whole`.
pub struct AnswerReader {
    head_only: bool,
    limit: usize,
    head: Vec<u8>,
    /// The head, once it's in, with the body's length.
    parsed: Option<Head>,
    body: Vec<u8>,
}

impl AnswerReader {
    /// For an answer to `method`, at most `limit` bytes of it.
    pub fn new(method: &str, limit: usize) -> AnswerReader {
        AnswerReader { head_only: method == "HEAD", limit, head: Vec::new(), parsed: None, body: Vec::new() }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<(), ExchangeError> {
        if self.parsed.is_some() {
            self.body.extend_from_slice(bytes);
        } else {
            self.head.extend_from_slice(bytes);
            if let Some(split) = self.head.windows(4).position(|w| w == b"\r\n\r\n") {
                let mut head = parse_head(&self.head[..split])?;
                // A HEAD answer names the file's length and carries nothing.
                if self.head_only {
                    head.length = 0;
                }
                let expected = head.length;
                if (split + 4).checked_add(expected).is_none_or(|total| total > self.limit) {
                    return Err(ExchangeError::TooLong(Some(head.code)));
                }
                // Sized once to the length the head names: an original is held once, not grown by doubling.
                self.body.reserve_exact(expected);
                self.body.extend_from_slice(&self.head[split + 4..]);
                self.head.truncate(split);
                self.parsed = Some(head);
            }
        }
        if self.head.len() + self.body.len() > self.limit {
            return Err(ExchangeError::TooLong(self.parsed.as_ref().map(|head| head.code)));
        }
        match self.parsed {
            Some(Head { length, .. }) if self.body.len() > length => Err(ExchangeError::Malformed("an answer longer than its Content-Length".into())),
            _ => Ok(()),
        }
    }

    /// Whether the whole answer is in: nothing more is needed from the stream.
    pub fn is_whole(&self) -> bool {
        self.parsed.as_ref().is_some_and(|head| self.body.len() == head.length)
    }

    /// The answer, once it's whole: one cut short is an error, never a shorter body.
    pub fn finish(self, first_byte: Duration) -> Result<Answer, ExchangeError> {
        let Some(Head { code, headers, length: expected }) = self.parsed else {
            return Err(if self.head.is_empty() {
                ExchangeError::Lost("no answer".into())
            } else {
                ExchangeError::Lost("answer cut short in its head".into())
            });
        };
        if self.body.len() < expected {
            return Err(ExchangeError::Lost(format!("answer cut short: {} of {expected} bytes", self.body.len())));
        }
        Ok(Answer { code, headers, body: self.body, first_byte })
    }
}

struct Head {
    code: u16,
    headers: Vec<(String, String)>,
    /// The body's length: `Content-Length`, or nothing for a HEAD's answer.
    length: usize,
}

fn parse_head(head: &[u8]) -> Result<Head, ExchangeError> {
    let malformed = |m: &str| ExchangeError::Malformed(m.to_string());
    let head = String::from_utf8_lossy(head);
    let mut lines = head.split("\r\n");
    let code = lines.next().and_then(|line| line.split(' ').nth(1)).and_then(|code| code.parse().ok()).ok_or_else(|| malformed("no status"))?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_string(), value.trim().to_string())).collect();
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .ok_or_else(|| malformed("no Content-Length"))?;
    Ok(Head { code, headers, length })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(method: &str, limit: usize, pieces: &[&[u8]]) -> Result<Answer, ExchangeError> {
        let mut reader = AnswerReader::new(method, limit);
        for piece in pieces {
            reader.push(piece)?;
        }
        reader.finish(Duration::ZERO)
    }

    #[test]
    fn answers_are_read_whole_however_they_arrive() {
        let answer = read("GET", 1000, &[b"HTTP/1.1 200 OK\r\nContent-", b"Length: 3\r\nX-A: b\r", b"\n\r\nab", b"c"]).unwrap();
        assert_eq!((answer.code, answer.body.as_slice(), answer.header("x-a")), (200, &b"abc"[..], Some("b")));
        let mut reader = AnswerReader::new("GET", 1000);
        reader.push(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na").unwrap();
        assert!(!reader.is_whole());
        reader.push(b"b").unwrap();
        assert!(reader.is_whole());
        assert_eq!(read("HEAD", 100, &[b"HTTP/1.1 200 OK\r\nContent-Length: 2000000000\r\n\r\n"]).unwrap().body, b"");
    }

    #[test]
    fn an_answer_too_long_short_or_unframed_is_an_error() {
        assert_eq!(read("GET", 1 << 30, &[b"HTTP/1.1 200 OK\r\nContent-Length: 2000000000\r\n\r\n"]), Err(ExchangeError::TooLong(Some(200))));
        assert_eq!(read("GET", 60, &[b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n", &[0; 30]]), Err(ExchangeError::TooLong(Some(200))));
        let huge = format!("HTTP/1.1 206 Partial\r\nContent-Length: {}\r\n\r\n", usize::MAX);
        assert_eq!(read("GET", 100, &[huge.as_bytes()]), Err(ExchangeError::TooLong(Some(206))));
        assert_eq!(read("GET", 10, &[b"HTTP/1.1 200 OK, and on and on"]), Err(ExchangeError::TooLong(None)));
        assert!(matches!(read("GET", 100, &[b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc"]), Err(ExchangeError::Lost(_))));
        assert!(matches!(read("GET", 100, &[b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nabc"]), Err(ExchangeError::Malformed(_))));
        assert!(matches!(read("GET", 100, &[b"HTTP/1.1 200 OK\r\n\r\nabc"]), Err(ExchangeError::Malformed(_))));
        assert!(matches!(read("GET", 100, &[b"HTTP/1.1 200"]), Err(ExchangeError::Lost(_))));
    }

    #[test]
    fn a_request_that_would_break_its_head_is_refused() {
        let header = |n: &str, v: &str| vec![(n.to_string(), v.to_string())];
        assert!(check_request("GET", "/v1/info", &header("Authorization", "Bearer x")).is_ok());
        assert!(check_request("get", "/v1/info", &[]).is_err());
        assert!(check_request("GET", "/v1/info HTTP/1.1\r\nX: y", &[]).is_err());
        assert!(check_request("GET", "v1/info", &[]).is_err());
        assert!(check_request("GET", "/", &header("Bad Name", "x")).is_err());
        assert!(check_request("GET", "/", &header("X", "a\r\nInjected: 1")).is_err());
        assert!(check_request("GET", "/", &header("X", "a\0b")).is_err());
        assert!(check_request("GET", "/a\tb", &[]).is_err());
        assert!(check_request("GET", "/", &header("X", "a\tb")).is_ok());
        let head = request_head("GET", "/v1/info", &[header("Connection", "keep-alive"), header("X", "y")].concat(), 0).unwrap();
        assert_eq!(head, "GET /v1/info HTTP/1.1\r\nHost: helper\r\nConnection: close\r\nContent-Length: 0\r\nX: y\r\n\r\n");
    }
}
