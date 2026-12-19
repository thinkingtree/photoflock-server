//! A device's end of remote access to PhotoFlock's helper (docs/remote-access.md):
//! an iroh endpoint that dials the helper its device file names (`flock_protocol::Remote`), and one HTTP/1.1 exchange
//! per QUIC stream, as the helper serves its API there. The PhotoFlock apps use it through their own bindings; the
//! helper's tests and `remote_probe` example use it directly.

use flock_protocol::Remote;
use iroh::endpoint::{presets, Connection};
use iroh::{Endpoint, EndpointAddr, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr};
use std::time::{Duration, Instant};

/// Relay URLs as a device file lists them; those that don't read as URLs are left out.
pub fn relay_urls(relays: &[String]) -> Vec<RelayUrl> {
    relays.iter().filter_map(|relay| relay.parse().ok()).collect()
}

/// Where to dial the helper: its endpoint ID, through each of its relays (iroh moves the connection to a direct path
/// when hole punching finds one, so no address lookup is needed).
pub fn helper_address(remote: &Remote) -> Result<EndpointAddr, String> {
    let id = remote.endpoint.parse().map_err(|e| format!("the helper's endpoint ID: {e}"))?;
    Ok(EndpointAddr::from_parts(id, relay_urls(&remote.relays).into_iter().map(TransportAddr::Relay)))
}

/// A device's endpoint: `secret` is its key (kept, so the relays that admit only registered keys know it), homed on
/// `relays` (the helper's, so the two meet on a relay both use). No address lookup service is asked or published to,
/// and (unless a build turns on iroh's `portmapper`) the router isn't asked for a port: a phone moves between networks,
/// and a direct path is found without one.
pub async fn device_endpoint(secret: SecretKey, relays: &[String]) -> Result<Endpoint, String> {
    let urls = relay_urls(relays);
    let mode = if urls.is_empty() { RelayMode::Disabled } else { RelayMode::Custom(urls.into_iter().collect::<RelayMap>()) };
    Endpoint::builder(presets::Minimal).secret_key(secret).relay_mode(mode).bind().await.map_err(|e| format!("iroh endpoint: {e}"))
}

/// How a connection reaches the helper right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Through a relay.
    Relay,
    /// Straight to the helper (hole punched, or a published port).
    Direct,
    /// No path chosen (closed, or not yet).
    Unknown,
}

pub fn route(connection: &Connection) -> Route {
    match connection.paths().iter().find(|path| path.is_selected()) {
        Some(path) if path.is_relay() => Route::Relay,
        Some(_) => Route::Direct,
        None => Route::Unknown,
    }
}

/// The key exchange the connection's handshake used (`X25519MLKEM768`, the post-quantum hybrid, between our builds).
pub fn key_exchange(connection: &Connection) -> Option<String> {
    let data = connection.handshake_data()?.downcast::<noq_proto::crypto::rustls::HandshakeData>().ok()?;
    data.negotiated_key_exchange_group.map(|group| format!("{group:?}"))
}

/// An HTTP answer, and how long its first byte took from the request being sent.
#[derive(Debug)]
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
/// answer while the helper is fine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeError {
    /// A request `check_request` refuses: nothing was sent.
    Refused(String),
    /// The connection or stream went before the answer was whole (the helper restarted or reset the stream, or the
    /// network changed).
    Lost(String),
    /// Nothing moved for the stall limit.
    TimedOut,
    /// The answer isn't HTTP as the helper writes it.
    Malformed(String),
    /// The answer is longer than the caller takes.
    TooLong,
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExchangeError::Refused(m) => write!(f, "not sent: {m}"),
            ExchangeError::Lost(m) => write!(f, "lost: {m}"),
            ExchangeError::TimedOut => f.write_str("the helper stopped answering"),
            ExchangeError::Malformed(m) => write!(f, "malformed answer: {m}"),
            ExchangeError::TooLong => f.write_str("answer too long"),
        }
    }
}

impl std::error::Error for ExchangeError {}

/// The headers `exchange` sets itself: any given are left out.
const RESERVED: [&str; 3] = ["host", "connection", "content-length"];

/// Whether `exchange` can send this request: a method of capitals, a target of visible ASCII starting `/`, header
/// names of visible ASCII and values with no control characters but tab. Checked before anything is sent.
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

/// Waits for `step`, at most `stall`: how long nothing may move, as the apps' request timeout means.
async fn within<T, E: std::fmt::Display>(
    stall: Duration,
    what: &str,
    step: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, ExchangeError> {
    match tokio::time::timeout(stall, step).await {
        Err(_) => Err(ExchangeError::TimedOut),
        Ok(result) => result.map_err(|e| ExchangeError::Lost(format!("{what}: {e}"))),
    }
}

/// Sends one request on a stream of its own and reads the whole answer, at most `limit` bytes of it, failing when
/// nothing moves for `stall`. `target` is the path and query (`/v1/original?path=a.jpg`); `headers` are sent as given,
/// after `Host`, `Connection` and `Content-Length`, which this sets. An answer cut short (the helper resets a stream it
/// can't finish, and a lost connection ends one too) is an error, never a shorter body. A request `check_request`
/// refuses is never sent.
pub async fn exchange(
    connection: &Connection,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
    limit: usize,
    stall: Duration,
) -> Result<Answer, ExchangeError> {
    check_request(method, target, headers)?;
    let (mut send, mut recv) = within(stall, "open", connection.open_bi()).await?;
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: helper\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers.iter().filter(|(name, _)| !RESERVED.iter().any(|r| name.eq_ignore_ascii_case(r))) {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let started = Instant::now();
    within(stall, "write", send.write_all(head.as_bytes())).await?;
    for chunk in body.chunks(64 * 1024) {
        within(stall, "write", send.write_all(chunk)).await?;
    }
    send.finish().map_err(|e| ExchangeError::Lost(format!("finish: {e}")))?;
    // The head, then the body in a buffer of its own, sized once to the length the head names: an original is held
    // once in memory here, not twice (or grown by doubling).
    let mut bytes = Vec::new();
    let mut body = Vec::new();
    let mut first_byte = None;
    let mut buffer = vec![0u8; 64 * 1024];
    // Where the body starts, once the head is in; and its length, which fails a too-long answer before it's read.
    let mut body_at = None;
    while let Some(n) = within(stall, "read", recv.read(&mut buffer)).await? {
        first_byte.get_or_insert_with(|| started.elapsed());
        if body_at.is_some() {
            body.extend_from_slice(&buffer[..n]);
        } else {
            bytes.extend_from_slice(&buffer[..n]);
            if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                body_at = Some(split);
                if announced_too_long(method, &bytes[..split], limit) {
                    return Err(ExchangeError::TooLong);
                }
                // A HEAD answer names the file's length and carries nothing.
                if method != "HEAD" {
                    body.reserve_exact(content_length(&bytes[..split]).unwrap_or(0).min(limit));
                }
                body.extend_from_slice(&bytes[split + 4..]);
                bytes.truncate(split);
            }
        }
        if bytes.len() + body.len() > limit {
            return Err(ExchangeError::TooLong);
        }
    }
    let malformed = |m: &str| ExchangeError::Malformed(m.to_string());
    let split = body_at.ok_or_else(|| malformed("no head"))?;
    let head = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let code = lines.next().and_then(|line| line.split(' ').nth(1)).and_then(|code| code.parse().ok()).ok_or_else(|| malformed("no status"))?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_string(), value.trim().to_string())).collect();
    let length = content_length(&bytes[..split]).ok_or_else(|| malformed("no Content-Length"))?;
    let expected = if method == "HEAD" { 0 } else { length };
    if body.len() > expected {
        return Err(malformed("an answer longer than its Content-Length"));
    }
    if body.len() < expected {
        return Err(ExchangeError::Lost(format!("answer cut short: {} of {expected} bytes", body.len())));
    }
    Ok(Answer { code, headers, body, first_byte: first_byte.unwrap_or_default() })
}

/// Whether an answer's head announces more than `limit` bytes to come. A `HEAD` answer names the file's length but
/// carries no body.
fn announced_too_long(method: &str, head: &[u8], limit: usize) -> bool {
    method != "HEAD" && content_length(head).is_some_and(|length| head.len() + 4 + length > limit)
}

/// The `Content-Length` a head names.
fn content_length(head: &[u8]) -> Option<usize> {
    String::from_utf8_lossy(head).split("\r\n").skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok()).flatten()
    })
}

/// A new device key.
pub fn new_secret_key() -> SecretKey {
    SecretKey::generate()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_is_dialled_through_each_of_its_relays() {
        let remote = Remote {
            endpoint: "c2ec3dd07744df33141573eabca823bf21c40572c1195ebe0b7cb467bdb3f080".into(),
            relays: vec!["https://relay.photoflock.app".into(), "not a url".into()],
            alpn: flock_protocol::REMOTE_ALPN.into(),
        };
        let address = helper_address(&remote).unwrap();
        assert_eq!(address.id.to_string(), remote.endpoint);
        assert_eq!(address.relay_urls().count(), 1);
        assert!(helper_address(&Remote { endpoint: "x".into(), ..remote }).is_err());
    }

    #[test]
    fn only_an_answer_with_a_body_is_too_long_by_its_length() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 2000000000";
        assert!(announced_too_long("GET", head, 1 << 30));
        assert!(!announced_too_long("HEAD", head, 1 << 30), "a HEAD's length is the file's, with no body");
        assert!(!announced_too_long("GET", b"HTTP/1.1 200 OK\r\nContent-Length: 10", 1 << 30));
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
    }
}
