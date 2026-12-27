//! A small HTTP/1.1 server on the standard library, shared by the status page (plain HTTP) and the API (inside TLS):
//! request heads read under a deadline and a size limit, bodies only with `Content-Length` and under a limit,
//! keep-alive, and answers that are bytes or a range of a file. Each connection gets a thread; past the limit, new
//! connections are closed at once.

use flock_format::percent::decode as percent_decode;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The longest request head read.
pub const HEAD_LIMIT: usize = 8 * 1024;

/// How much is taken in, and thrown away, of a body already refused.
const REFUSED_BODY: usize = 8 << 20;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Connections served at once.
    pub connections: usize,
    /// The longest a client has to send a request's head.
    pub head_deadline: Duration,
    /// How long a kept-alive connection may sit idle before its next request.
    pub idle: Duration,
    /// The largest request body read.
    pub body: usize,
    /// How long a body longer than that has to arrive, where the handler lets one be (`Handler::body_limit`).
    pub long_body: Duration,
    pub keep_alive: bool,
}

/// Who sent a request: an address on the network, or a public key, for transports whose addresses say nothing (a
/// relay's, a NAT's) while the key names the peer (`remote.rs`). Keys cost nothing to make, so a limit per key
/// limits nothing on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Peer {
    Ip(std::net::IpAddr),
    Key([u8; 32]),
}

/// A request as read.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    /// The path, still percent-encoded, without the query.
    pub path: String,
    /// The query's pairs, percent-decoded (`+` is a plus sign, not a space).
    pub query: Vec<(String, String)>,
    /// Header names lowercased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Who sent it.
    pub peer: Option<Peer>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
    pub fn query(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    /// The bearer token in `Authorization`, if any.
    pub fn bearer(&self) -> Option<&str> {
        self.header("authorization").and_then(|v| v.strip_prefix("Bearer ")).map(str::trim)
    }

    /// A request from its method, target (path and query) and headers, as tests build them.
    pub fn new(method: &str, target: &str, headers: &[(&str, &str)]) -> Request {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        Request {
            method: method.into(),
            path: path.into(),
            query: parse_query(query),
            headers: headers.iter().map(|(n, v)| (n.to_ascii_lowercase(), v.to_string())).collect(),
            body: Vec::new(),
            peer: None,
        }
    }
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            Some((percent_decode(k)?, percent_decode(v)?))
        })
        .collect()
}

pub enum Body {
    Bytes(Vec<u8>),
    /// `length` bytes of the file from `start`.
    File {
        file: File,
        start: u64,
        length: u64,
    },
    /// `length` bytes as they arrive from elsewhere (a file in the cloud), kept nowhere.
    Stream {
        reader: Box<dyn Read + Send>,
        length: u64,
    },
}

impl Body {
    fn len(&self) -> u64 {
        match self {
            Body::Bytes(bytes) => bytes.len() as u64,
            Body::File { length, .. } | Body::Stream { length, .. } => *length,
        }
    }
}

pub struct Response {
    pub code: u16,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

impl Response {
    pub fn new(code: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Response {
        Response { code, content_type, headers: Vec::new(), body: Body::Bytes(body.into()) }
    }
    pub fn text(code: u16, body: &str) -> Response {
        Response::new(code, "text/plain; charset=utf-8", body)
    }
    pub fn json(code: u16, json: &flock_format::json::Json) -> Response {
        Response::new(code, "application/json", json.to_compact())
    }
    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Response {
        self.headers.push((name, value.into()));
        self
    }
    /// The body's bytes (tests).
    pub fn bytes(&self) -> &[u8] {
        match &self.body {
            Body::Bytes(bytes) => bytes,
            Body::File { .. } | Body::Stream { .. } => &[],
        }
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        416 => "Range Not Satisfiable",
        421 => "Misdirected Request",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// What answers requests.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, request: &Request) -> Response;
    /// The longest body to read for a request with one longer than `most` (`Limits.body`), by its head: `most` for nearly
    /// all. A longer one gets `Limits.long_body` to arrive, so only for a request whose head says who sent it. Or the answer to give
    /// with none of it read.
    fn body_limit(&self, _request: &Request, most: usize) -> Result<usize, Response> {
        Ok(most)
    }
    /// Headers every answer carries.
    fn common_headers(&self) -> &'static str {
        ""
    }
}

/// When the reads under way must be done by, shared between a connection's socket and its server loop.
#[derive(Clone, Debug, Default)]
pub struct Deadline(Arc<Mutex<Option<Instant>>>);

impl Deadline {
    pub fn set(&self, at: Option<Instant>) {
        *crate::db::lock(&self.0) = at;
    }
    /// The time left: nil with no deadline set, an error once it's passed.
    pub fn left(&self) -> io::Result<Option<Duration>> {
        match *crate::db::lock(&self.0) {
            None => Ok(None),
            Some(at) => match at.saturating_duration_since(Instant::now()) {
                left if left.is_zero() => Err(io::Error::new(io::ErrorKind::TimedOut, "too slow")),
                left => Ok(Some(left)),
            },
        }
    }
}

/// A TCP connection whose every read must finish by its deadline: each read waits only for the time left, so a
/// client trickling bytes (to a request head, a body, or a TLS handshake under it) can't hold the connection.
pub struct Guarded {
    pub socket: TcpStream,
    pub deadline: Deadline,
}

impl Guarded {
    pub fn new(socket: TcpStream) -> Guarded {
        Guarded { socket, deadline: Deadline::default() }
    }
}

/// The longest a read waits with no deadline set: while a response is sent, TLS reads only when a write stalled, and
/// a client that stopped reading mustn't hold the connection for ever.
pub const STALL: Duration = Duration::from_secs(30);

impl Read for Guarded {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(Some(self.deadline.left()?.unwrap_or(STALL)))?;
        self.socket.read(buffer)
    }
}

impl Write for Guarded {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.socket.write(buffer)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// A connection served: plain TCP, or TLS over it, with the deadline its reads keep.
pub trait Connection: Read + Write {
    fn deadline(&self) -> &Deadline;
    fn peer(&self) -> Option<Peer>;
}

/// A connection served by reference, so its owner can still end it its own way once the server is done with it.
impl<C: Connection> Connection for &mut C {
    fn deadline(&self) -> &Deadline {
        (**self).deadline()
    }
    fn peer(&self) -> Option<Peer> {
        (**self).peer()
    }
}

impl Connection for Guarded {
    fn deadline(&self) -> &Deadline {
        &self.deadline
    }
    fn peer(&self) -> Option<Peer> {
        self.socket.peer_addr().ok().map(|a| Peer::Ip(a.ip()))
    }
}

enum Head {
    Request(Request, bool),
    /// The client closed the connection, or sat idle too long, between requests.
    Closed,
    Bad(u16),
    /// Answered by its head alone, with a body this long still to come.
    Refused(Response, usize),
}

/// Reads a request: waiting for it to start until `wait`, then its head and body within the head deadline.
fn read_head<S: Connection>(reader: &mut BufReader<S>, handler: &dyn Handler, limits: &Limits, wait: Duration) -> io::Result<Head> {
    let deadline = reader.get_ref().deadline().clone();
    deadline.set(Some(Instant::now() + wait));
    match reader.fill_buf() {
        Ok([]) => return Ok(Head::Closed),
        Ok(_) => {}
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::ConnectionReset) => {
            return Ok(Head::Closed)
        }
        Err(e) => return Err(e),
    }
    deadline.set(Some(Instant::now() + limits.head_deadline));
    let mut used = 0;
    let mut line = |reader: &mut BufReader<S>| -> io::Result<Option<String>> {
        let mut bytes = Vec::new();
        reader.by_ref().take((HEAD_LIMIT - used) as u64 + 1).read_until(b'\n', &mut bytes)?;
        used += bytes.len();
        if used > HEAD_LIMIT || !bytes.ends_with(b"\n") {
            return Ok(None);
        }
        Ok(String::from_utf8(bytes).ok())
    };
    let Some(request_line) = line(reader)? else { return Ok(Head::Bad(400)) };
    let mut headers = Vec::new();
    loop {
        let Some(text) = line(reader)? else { return Ok(Head::Bad(400)) };
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            break;
        }
        let Some((name, value)) = text.split_once(':') else { return Ok(Head::Bad(400)) };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next()) else { return Ok(Head::Bad(400)) };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let peer = reader.get_ref().peer();
    let mut request = Request { method: method.into(), path: path.into(), query: parse_query(query), headers, body: Vec::new(), peer };
    let header = |name: &str| request.header(name).map(str::to_ascii_lowercase);
    let keep_alive = limits.keep_alive
        && match header("connection").as_deref() {
            Some(v) if v.contains("close") => false,
            Some(v) if v.contains("keep-alive") => true,
            _ => version == "HTTP/1.1",
        };
    let expects_continue = header("expect").is_some_and(|v| v == "100-continue");
    if request.header("transfer-encoding").is_some() {
        return Ok(Head::Bad(411));
    }
    let length = match request.header("content-length") {
        None => 0,
        Some(text) => match text.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Ok(Head::Bad(400)),
        },
    };
    if length > limits.body {
        match handler.body_limit(&request, limits.body) {
            Ok(most) if length > most => return Ok(Head::Bad(413)),
            Ok(_) => {}
            Err(response) => return Ok(Head::Refused(response, if expects_continue { 0 } else { length })),
        }
        deadline.set(Some(Instant::now() + limits.long_body));
    }
    if length > 0 {
        if expects_continue {
            reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            reader.get_mut().flush()?;
        }
        request.body = vec![0; length];
        reader.read_exact(&mut request.body)?;
    }
    deadline.set(None);
    Ok(Head::Request(request, keep_alive))
}

fn write_response<S: Write>(stream: &mut S, response: Response, head_only: bool, keep_alive: bool, common: &str) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: {}\r\n{common}",
        response.code,
        reason(response.code),
        response.content_type,
        response.body.len(),
        if keep_alive { "keep-alive" } else { "close" },
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !head_only {
        match response.body {
            Body::Bytes(bytes) => stream.write_all(&bytes)?,
            Body::File { file, start, length } => {
                use std::io::{Seek, SeekFrom};
                let mut file = file;
                file.seek(SeekFrom::Start(start))?;
                let copied = io::copy(&mut file.take(length), stream)?;
                if copied != length {
                    // The file shrank while it was sent: the length promised can't be kept, so the connection ends.
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file shorter than announced"));
                }
            }
            Body::Stream { reader, length } => {
                if io::copy(&mut reader.take(length), stream)? != length {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream shorter than announced"));
                }
            }
        }
    }
    stream.flush()
}

/// Serves requests on one connection until it closes, idles out, or asks to close. The first request (and a TLS
/// handshake before it) must arrive within the head deadline; later ones may wait the idle time to start.
pub fn serve_connection<S: Connection>(stream: S, handler: &dyn Handler, limits: &Limits) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    let mut wait = limits.head_deadline;
    loop {
        match read_head(&mut reader, handler, limits, wait)? {
            Head::Closed => return Ok(()),
            Head::Bad(code) => {
                let response = Response::text(code, "bad request\n");
                return write_response(reader.get_mut(), response, false, false, handler.common_headers());
            }
            Head::Refused(response, coming) => {
                write_response(reader.get_mut(), response, false, false, handler.common_headers())?;
                // Thrown away as it comes, until the head's deadline: closed on, a client still sending might never read why.
                let _ = io::copy(&mut reader.take(coming.min(REFUSED_BODY) as u64), &mut io::sink());
                return Ok(());
            }
            Head::Request(request, keep_alive) => {
                let response = handler.handle(&request);
                write_response(reader.get_mut(), response, request.method == "HEAD", keep_alive, handler.common_headers())?;
                if !keep_alive {
                    return Ok(());
                }
            }
        }
        wait = limits.idle;
    }
}

/// At most so many of something at once (previews being made, say), each given back however its holder ends.
#[derive(Debug)]
pub struct Gate {
    taken: AtomicUsize,
    most: usize,
}

/// One place through a `Gate`, given back when dropped.
pub struct Pass<'a>(&'a Gate);

impl Gate {
    pub const fn new(most: usize) -> Gate {
        Gate { taken: AtomicUsize::new(0), most }
    }
    pub fn enter(&self) -> Option<Pass<'_>> {
        if self.taken.fetch_add(1, Ordering::SeqCst) >= self.most {
            self.taken.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Pass(self))
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        self.0.taken.fetch_sub(1, Ordering::SeqCst);
    }
}

/// At most so many of something at once for each key (connections per peer, say), each given back however its
/// holder ends. Keys with none held aren't kept.
#[derive(Debug)]
pub struct Tally<K: std::hash::Hash + Eq + Clone> {
    held: Mutex<HashMap<K, usize>>,
    most: usize,
}

/// One of a key's places in a `Tally`, given back when dropped.
pub struct Held<K: std::hash::Hash + Eq + Clone> {
    tally: Arc<Tally<K>>,
    key: K,
}

impl<K: std::hash::Hash + Eq + Clone> Tally<K> {
    pub fn new(most: usize) -> Tally<K> {
        Tally { held: Mutex::new(HashMap::new()), most }
    }
    pub fn enter(self: &Arc<Self>, key: K) -> Option<Held<K>> {
        let mut held = crate::db::lock(&self.held);
        let count = held.entry(key.clone()).or_default();
        if *count >= self.most {
            if *count == 0 {
                held.remove(&key);
            }
            return None;
        }
        *count += 1;
        Some(Held { tally: self.clone(), key })
    }
}

impl<K: std::hash::Hash + Eq + Clone> Drop for Held<K> {
    fn drop(&mut self) {
        let mut held = crate::db::lock(&self.tally.held);
        if let Some(count) = held.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.key);
            }
        }
    }
}

/// Gives a connection slot back however its thread ends, a panic included.
struct Slot {
    open: Arc<Mutex<(usize, HashMap<std::net::IpAddr, usize>)>>,
    peer: std::net::IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = crate::db::lock(&self.open);
        open.0 -= 1;
        if let Some(count) = open.1.get_mut(&self.peer) {
            *count -= 1;
            if *count == 0 {
                open.1.remove(&self.peer);
            }
        }
    }
}

/// Accepts connections on `listener` on a thread of its own, giving each to `serve` on a thread of its own: at most
/// `limits.connections` at once, and at most a quarter of them (six at least) from
/// any one address, so one host can't take them all.
pub fn accept<F>(listener: TcpListener, limits: &Limits, serve: F) -> io::Result<SocketAddr>
where
    F: Fn(Guarded) + Send + Sync + 'static,
{
    let bound = listener.local_addr()?;
    let serve = Arc::new(serve);
    let open = Arc::new(Mutex::new((0usize, HashMap::new())));
    let (total, per_peer) = (limits.connections, (limits.connections / 4).max(6));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let Ok(peer) = stream.peer_addr().map(|a| a.ip()) else { continue };
            {
                let mut counts = crate::db::lock(&open);
                let from_peer = counts.1.get(&peer).copied().unwrap_or(0);
                if counts.0 >= total || from_peer >= per_peer {
                    continue;
                }
                counts.0 += 1;
                counts.1.insert(peer, from_peer + 1);
            }
            let (serve, slot) = (serve.clone(), Slot { open: open.clone(), peer });
            std::thread::spawn(move || {
                let _slot = slot;
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                let _ = stream.set_nodelay(true);
                serve(Guarded::new(stream));
            });
        }
    });
    Ok(bound)
}

/// What a `Range` header asks of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    /// No single range to honour: the whole file is sent.
    Whole,
    /// (start, length).
    Part(u64, u64),
    Unsatisfiable,
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n` of a file `size` long.
pub fn parse_range(header: Option<&str>, size: u64) -> Range {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else { return Range::Whole };
    if spec.contains(',') {
        return Range::Whole;
    }
    let parsed = (|| {
        let (a, b) = spec.split_once('-')?;
        if a.is_empty() {
            let n: u64 = b.parse().ok().filter(|n| *n > 0)?;
            Some((size.saturating_sub(n), size.checked_sub(1)?))
        } else {
            let start: u64 = a.parse().ok()?;
            let last = size.checked_sub(1)?;
            Some((start, if b.is_empty() { last } else { b.parse::<u64>().ok()?.min(last) }))
        }
    })();
    match parsed {
        Some((start, end)) if start < size && end >= start => Range::Part(start, end - start + 1),
        _ => Range::Unsatisfiable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tally_holds_at_most_so_many_for_each_key_and_forgets_keys_none_hold() {
        let tally = Arc::new(Tally::new(2));
        let (a, b) = (tally.enter("a").unwrap(), tally.enter("a").unwrap());
        assert!(tally.enter("a").is_none());
        let other = tally.enter("b").unwrap();
        drop(a);
        let again = tally.enter("a").unwrap();
        drop((b, again, other));
        assert!(crate::db::lock(&tally.held).is_empty());
        assert!(Arc::new(Tally::<u8>::new(0)).enter(1).is_none());
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 100), Range::Whole);
        assert_eq!(parse_range(Some("bytes=0-9"), 100), Range::Part(0, 10));
        assert_eq!(parse_range(Some("bytes=90-"), 100), Range::Part(90, 10));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Range::Part(90, 10));
        assert_eq!(parse_range(Some("bytes=-500"), 100), Range::Part(0, 100));
        assert_eq!(parse_range(Some("bytes=50-500"), 100), Range::Part(50, 50));
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), Range::Whole);
        assert_eq!(parse_range(Some("bytes=100-"), 100), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=5-1"), 100), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 100), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=x-"), 100), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-"), 0), Range::Unsatisfiable);
    }

    #[test]
    fn queries_decode_strictly() {
        let r = Request::new("GET", "/v1/original?path=2024%2FA+B%20c.jpg&x", &[]);
        assert_eq!(r.query("path"), Some("2024/A+B c.jpg"));
        assert_eq!(r.query("x"), Some(""));
    }

    struct Hello;
    impl Handler for Hello {
        fn handle(&self, _: &Request) -> Response {
            Response::text(200, "hi\n")
        }
        fn body_limit(&self, request: &Request, most: usize) -> Result<usize, Response> {
            match request.path.as_str() {
                "/long" => Ok(4096),
                "/refused" => Err(Response::text(403, "not you\n")),
                _ => Ok(most),
            }
        }
    }

    const QUICK: Limits = Limits {
        connections: 8,
        head_deadline: Duration::from_millis(300),
        idle: Duration::from_millis(600),
        body: 1024,
        long_body: Duration::from_millis(600),
        keep_alive: true,
    };

    fn serve() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        accept(listener, &QUICK, |stream| {
            let _ = serve_connection(stream, &Hello, &QUICK);
        })
        .unwrap()
    }

    /// How long the server keeps a connection that sends `bytes`, one every `every`.
    fn held(address: SocketAddr, bytes: &[u8], every: Duration) -> Duration {
        let started = Instant::now();
        let mut socket = TcpStream::connect(address).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for byte in bytes {
            if socket.write_all(&[*byte]).is_err() {
                break;
            }
            std::thread::sleep(every);
        }
        let mut rest = Vec::new();
        let _ = socket.read_to_end(&mut rest);
        started.elapsed()
    }

    #[test]
    fn a_client_trickling_its_request_is_cut_off_at_the_deadline() {
        let address = serve();
        // A byte every 50 ms would keep a per-read timeout of 300 ms happy for ever; the deadline is for the head.
        let trickle = held(address, &[b'G'; 40], Duration::from_millis(50));
        assert!(trickle < Duration::from_millis(1500), "{trickle:?}");
        // Nothing at all: the first request gets the head deadline, not the idle time.
        let silent = held(address, b"", Duration::ZERO);
        assert!(silent < Duration::from_millis(550), "{silent:?}");
    }

    #[test]
    fn a_long_body_is_the_handlers_to_allow_and_has_a_deadline_of_its_own() {
        let address = serve();
        let ask = |path: &str, length: usize, sent: usize| {
            let mut socket = TcpStream::connect(address).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let started = Instant::now();
            socket.write_all(format!("POST {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n").as_bytes()).unwrap();
            let _ = socket.write_all(&vec![b'x'; sent]);
            let mut answer = Vec::new();
            let _ = socket.read_to_end(&mut answer);
            (String::from_utf8_lossy(&answer).split(' ').nth(1).unwrap_or("").to_string(), started.elapsed())
        };
        assert_eq!(ask("/long", 4096, 4096).0, "200");
        assert_eq!(ask("/", 4096, 0).0, "413");
        assert_eq!(ask("/long", 4097, 0).0, "413");
        // Told why, though it sends all of its body first.
        assert_eq!(ask("/refused", 4 << 20, 4 << 20).0, "403");
        let (answer, held) = ask("/long", 4096, 100);
        assert!(answer.is_empty() && held > Duration::from_millis(450) && held < Duration::from_secs(3), "{answer} {held:?}");
    }

    #[test]
    fn one_address_gets_a_share_of_the_connections() {
        let address = serve();
        let held: Vec<TcpStream> = (0..6).map(|_| TcpStream::connect(address).unwrap()).collect();
        std::thread::sleep(Duration::from_millis(50));
        // The seventh from the same address is closed at once, unanswered.
        let mut third = TcpStream::connect(address).unwrap();
        third.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = third.write_all(b"GET / HTTP/1.1\r\n\r\n");
        let mut answer = Vec::new();
        let _ = third.read_to_end(&mut answer);
        assert!(answer.is_empty());
        drop(held);
        std::thread::sleep(Duration::from_millis(50));
        // Slots come back when connections end.
        let mut again = TcpStream::connect(address).unwrap();
        again.write_all(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").unwrap();
        let mut answer = String::new();
        again.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }
}
