//! Remote access: the API (`api.rs`) over iroh, for devices away from home, with nothing for the user to set up (no
//! VPN, no port forwarding, no domain). Off unless `PHOTOFLOCK_REMOTE` is on.
//!
//! **How a device reaches it.** The helper's iroh endpoint ID (its Ed25519 public key, made once and kept in
//! `/data/iroh-secret-key`, so it never changes) and its relays go in its device file (`connection.remote`). A
//! device dials that ID through one of those relays; iroh then hole-punches and moves the connection to a direct UDP
//! path when it can, and stays on the relay when it can't. No address lookup service (n0's DNS and pkarr) is asked or
//! published to: the device file already says where.
//!
//! **What's served.** Each bidirectional QUIC stream is one HTTP/1.1 connection to the same `Api` handler the HTTPS
//! port serves (`http::serve_connection`), so every route, limit and token check is the same code. There is no TLS
//! inside: the QUIC connection is already TLS 1.3, to the helper's key.
//!
//! **Limits.** At most `CONNECTIONS` connections at once and `STREAMS` streams on each; each stream is served on a
//! blocking thread of its own, and every read keeps the HTTP server's deadlines (`http::Deadline`), so a client
//! trickling bytes can't hold a thread. A connection with no stream open is closed after the HTTP server's head
//! deadline (before its first request) or idle time (after), so no one holds a slot by just staying connected. There
//! is no per-peer share of the connections, as on the LAN: a key costs nothing to make, and through a relay every
//! peer has the relay's address. Instead, connections that haven't shown they're a device's (a request with a known
//! token, or an enrolment) get only `STRANGERS` of the slots, and `GRACE` to show it. A key that has shown it once is
//! remembered (`Known`), so its later connections skip the strangers' places and strangers filling them can't keep a
//! device out; but every connection, a known key's too, has to show it within `GRACE`, and a key may have only
//! `PER_KEY` open. Handshakes take places of their own (`HANDSHAKES`, `HANDSHAKES_BY_ADDRESS` from one address on a
//! direct path), not connection slots, and a client whose address QUIC hasn't validated is asked to retry first, so a
//! spoofed source holds nothing.

use crate::api::Api;
use crate::db::lock;
use crate::http::{self, Deadline, Handler, Peer, Tally};
use flock_format::hashes::{hex, unhex};
use flock_protocol::{Remote, REMOTE_ALPN};
use iroh::endpoint::{presets, BindOpts, PortmapperConfig, QuicTransportConfig, RecvStream, SendStream};
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Connections served at once.
const CONNECTIONS: usize = 16;
/// Of those, the most not yet shown to be a device's (no request with a token the helper knows, no enrolment): a
/// stranger's key is free, so strangers get a few slots, never all of them. As many again for each path (`Paths`): a
/// relay admits only keys registered with it, so strangers reaching the helper directly (a forwarded or mapped port,
/// inbound IPv6) can't take the places of devices coming through the relay.
const STRANGERS: usize = 4;
/// Of a path's strangers, the most from one network on a direct path (`network`): one host can't hold them all.
const STRANGERS_BY_NETWORK: usize = 2;
/// And from one key on either path: a key a relay admits (any customer's) can't hold them all either.
const STRANGERS_BY_KEY: usize = 1;
/// How long a connection has to show it's a device's before it's closed: a device sends its first request as soon
/// as it's connected.
const GRACE: Duration = Duration::from_secs(5);
/// Keys remembered as devices' (`Known`): far more than a library has devices.
const KNOWN: usize = 256;
/// Connections one key may have open at once: a device needs one, two while it moves to a new one. A key is free to
/// make, but this stops one that has been a device's (a phone whose token was revoked) taking every slot.
const PER_KEY: usize = 3;
/// Handshakes under way at once on each path (`Paths`), and the time each gets: before it's done the helper doesn't
/// know whose key it is, so devices and strangers share these. A handshake costs little, so there are plenty, and a
/// few relay round trips is ample time.
const HANDSHAKES: usize = 16;
const HANDSHAKE: Duration = Duration::from_secs(3);
/// Of those, the most from one sender (an IPv4 address, an IPv6 /64: `sender`) on a direct path (where QUIC's retry has shown the address is the
/// sender's). Through a relay the source is the key the peer claims, free to change, so only the total holds there.
const HANDSHAKES_BY_ADDRESS: usize = 2;
/// Streams open at once on one connection (`REMOTE_STREAMS`).
const STREAMS: u32 = flock_protocol::REMOTE_STREAMS;
/// The longest a write may wait for the device to read.
const WRITE_STALL: Duration = Duration::from_secs(30);

/// How the helper offers itself away from home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteConfig {
    /// The relays it keeps a home connection on, most preferred first. Empty only in tests (direct paths only): a
    /// device dials the helper through its relays, so the setting always names one.
    pub relays: Vec<RelayUrl>,
    /// The UDP port to bind (0: any free one). A fixed port can be forwarded or published from a container.
    pub port: u16,
    /// Whether to ask the router for a port mapping (UPnP, NAT-PMP, PCP), which makes direct paths likelier. Off
    /// unless asked for: it opens a port on the user's router, and from a container on a bridge network it reaches
    /// Docker's gateway, not the router.
    pub portmap: bool,
}

/// The UDP port unless one is given.
pub const REMOTE_PORT: u16 = 8789;

/// PhotoFlock's relays, when `PHOTOFLOCK_REMOTE_RELAYS` names none (docs/remote-access.md).
pub const PHOTOFLOCK_RELAYS: &[&str] = &["https://relay.photoflock.app"];

impl RemoteConfig {
    /// `PHOTOFLOCK_REMOTE_RELAYS`: a comma separated list of relay URLs, PhotoFlock's when unset. Never none: devices
    /// dial the helper through its relays (the device file names no direct addresses).
    pub fn parse_relays(text: Option<&str>) -> Result<Vec<RelayUrl>, String> {
        let relays = text
            .unwrap_or(&PHOTOFLOCK_RELAYS.join(","))
            .split(',')
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(|u| u.parse::<RelayUrl>().map_err(|e| format!("PHOTOFLOCK_REMOTE_RELAYS {u}: {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        if relays.is_empty() {
            return Err("PHOTOFLOCK_REMOTE_RELAYS: no relay URL (devices reach the helper through a relay)".into());
        }
        Ok(relays)
    }
}

/// The helper's iroh key: made once and kept in `/data`, so its endpoint ID (what devices dial) never changes.
pub fn secret_key(data: &Path) -> Result<SecretKey, String> {
    let path = data.join("iroh-secret-key");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let bytes: [u8; 32] = unhex(text.trim()).and_then(|b| b.try_into().ok()).ok_or(format!("{}: not a key", path.display()))?;
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let key = SecretKey::from_bytes(&crate::random_bytes()?);
            crate::write_private(&path, format!("{}\n", hex(&key.to_bytes())).as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(key)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// What the device file says about reaching the helper with `key` under `config`.
pub fn describe(key: &SecretKey, config: &RemoteConfig) -> Remote {
    Remote { endpoint: key.public().to_string(), relays: config.relays.iter().map(|r| r.to_string()).collect(), alpn: REMOTE_ALPN.into() }
}

/// One stream, as the HTTP server reads and writes it: each read and write waits on the runtime for its turn, within
/// the deadline the server set (or the stall limit, with none set). Ended with `end`: finished when the exchange went
/// through, reset when it didn't, so a device never takes a cut-short answer for a whole one.
struct Stream {
    send: SendStream,
    recv: RecvStream,
    runtime: tokio::runtime::Handle,
    deadline: Deadline,
    peer: Peer,
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "too slow")
}

/// A stream being served, accounted for however its serving ends (a panic included): the connection's count of open
/// streams goes down and its loop hears of it, and the stream is finished if the exchange went through, reset if not,
/// so a device never takes a cut-short answer for a whole one. One exchange per stream (`LIMITS`), so a reset can't
/// take an earlier, complete answer with it.
struct Serving {
    stream: Stream,
    served: bool,
    open: Arc<std::sync::atomic::AtomicUsize>,
    ended: Arc<tokio::sync::Notify>,
}

impl Serving {
    fn serve(&mut self, handler: &dyn Handler) {
        self.served = http::serve_connection(&mut self.stream, handler, &LIMITS).is_ok();
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = if self.served { self.stream.send.finish() } else { self.stream.send.reset(1u32.into()) };
        self.open.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.ended.notify_one();
    }
}

/// The HTTP server's limits for the API, but one exchange per stream: streams are cheap to open, and an exchange
/// that fails then fails alone.
const LIMITS: http::Limits = http::Limits { keep_alive: false, ..crate::api::LIMITS };

/// The keys that have shown they're a device's, most recently shown last, so a device that dials again doesn't wait
/// for a stranger's place. Only in memory: after a restart each device shows it once more with its first request.
#[derive(Default)]
struct Known(std::sync::Mutex<std::collections::VecDeque<[u8; 32]>>);

impl Known {
    fn contains(&self, key: &[u8; 32]) -> bool {
        lock(&self.0).contains(key)
    }

    fn add(&self, key: [u8; 32]) {
        let mut keys = lock(&self.0);
        keys.retain(|known| *known != key);
        if keys.len() == KNOWN {
            keys.pop_front();
        }
        keys.push_back(key);
    }
}

/// The API, noting when a connection shows it's a device's: a request with a token the helper knows, or an
/// enrolment that went through.
struct Vouching {
    api: Arc<Api>,
    vouched: Arc<std::sync::atomic::AtomicBool>,
}

impl Vouching {
    fn vouch(&self) {
        self.vouched.store(true, std::sync::atomic::Ordering::SeqCst)
    }
}

impl Handler for Vouching {
    fn handle(&self, request: &http::Request) -> http::Response {
        self.api.answer(request, &|| self.vouch())
    }
    fn body_limit(&self, request: &http::Request, most: usize) -> Result<usize, http::Response> {
        self.api.longest_body(request, most, &|| self.vouch())
    }
    fn common_headers(&self) -> &'static str {
        self.api.common_headers()
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let wait = self.deadline.left()?.unwrap_or(http::STALL);
        match self.runtime.block_on(tokio::time::timeout(wait, self.recv.read(buffer))) {
            Err(_) => Err(timed_out()),
            Ok(Err(e)) => Err(io::Error::new(io::ErrorKind::ConnectionReset, e)),
            Ok(Ok(None)) => Ok(0),
            Ok(Ok(Some(n))) => Ok(n),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self.runtime.block_on(tokio::time::timeout(WRITE_STALL, self.send.write(buffer))) {
            Err(_) => Err(timed_out()),
            Ok(Err(e)) => Err(io::Error::new(io::ErrorKind::BrokenPipe, e)),
            Ok(Ok(n)) => Ok(n),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl http::Connection for Stream {
    fn deadline(&self) -> &Deadline {
        &self.deadline
    }
    fn peer(&self) -> Option<Peer> {
        Some(self.peer)
    }
}

/// The endpoint, running on a runtime of its own until `close` (or the process ends).
pub struct Running {
    pub endpoint: Endpoint,
    /// The endpoint ID devices dial.
    pub id: String,
    runtime: tokio::runtime::Handle,
}

impl Running {
    /// Closes the endpoint: connections end, the serving thread stops its runtime. Call it from a plain thread, not
    /// from inside an async runtime.
    pub fn close(&self) {
        if !self.endpoint.is_closed() {
            self.runtime.block_on(self.endpoint.close());
        }
    }
}

/// Starts the endpoint and serves `api` on it. Returns once the endpoint is bound; reaching a relay goes on in the
/// background, and `log` hears how it went.
pub fn start(api: Arc<Api>, key: SecretKey, config: &RemoteConfig, log: fn(&str)) -> Result<Running, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        // A thread for every stream that can be open, and some to spare for the runtime's own blocking work.
        .max_blocking_threads(CONNECTIONS * STREAMS as usize + 8)
        .thread_name("remote")
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let endpoint = runtime.block_on(bind(key, config))?;
    let id = endpoint.id().to_string();
    let relayed = !config.relays.is_empty();
    let (serving, handle) = (endpoint.clone(), runtime.handle().clone());
    std::thread::Builder::new()
        .name("remote".into())
        .spawn(move || {
            runtime.block_on(serve(serving, api, relayed, log));
            // Streams still being served end at their next read or write, the connection being gone.
            runtime.shutdown_timeout(Duration::from_secs(5));
        })
        .map_err(|e| format!("thread: {e}"))?;
    Ok(Running { endpoint, id, runtime: handle })
}

/// An endpoint for `config`: the relays given (and no others), no address lookup, the API's ALPN only, and receive
/// buffers sized for a server whose requests are small (64 KB at most) and that reads no datagrams.
pub async fn bind(key: SecretKey, config: &RemoteConfig) -> Result<Endpoint, String> {
    let relays = match config.relays.is_empty() {
        true => RelayMode::Disabled,
        false => {
            let map: RelayMap = config.relays.iter().cloned().collect();
            RelayMode::Custom(map)
        }
    };
    let transport = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(STREAMS.into())
        .max_concurrent_uni_streams(0u32.into())
        .stream_receive_window((256u32 * 1024).into())
        .receive_window((2u32 * 1024 * 1024).into())
        .datagram_receive_buffer_size(None)
        .build();
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![REMOTE_ALPN.as_bytes().to_vec()])
        .relay_mode(relays)
        .transport_config(transport)
        .portmapper_config(if config.portmap { PortmapperConfig::default() } else { PortmapperConfig::Disabled });
    if config.port != 0 {
        let port = config.port;
        builder = builder.bind_addr(std::net::SocketAddr::from(([0, 0, 0, 0], port))).map_err(|e| format!("port {port}: {e}"))?;
        // IPv6 on the same port, when the system has it.
        builder = builder
            .bind_addr_with_opts(std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)), BindOpts::default().set_is_required(false))
            .map_err(|e| format!("port {port}: {e}"))?;
    }
    builder.bind().await.map_err(|e| format!("iroh endpoint: {e}"))
}

/// Accepts connections until the endpoint closes. With relays, says once how reaching them went.
async fn serve(endpoint: Endpoint, api: Arc<Api>, relayed: bool, log: fn(&str)) {
    let watching = endpoint.clone();
    tokio::spawn(async move {
        if !relayed {
            return;
        }
        let online = tokio::time::timeout(Duration::from_secs(30), watching.online()).await.is_ok();
        for relay in watching.home_relay_status().get() {
            let state = match (relay.is_connected(), relay.auth_denied_reason(), relay.last_error()) {
                (true, _, _) => "connected".to_string(),
                (false, Some(reason), _) => format!("refused us: {reason}"),
                (false, None, Some(e)) => format!("not reached: {e}"),
                (false, None, None) => "not reached yet".to_string(),
            };
            log(&format!("remote access: relay {} {state}", relay.url()));
        }
        if !online {
            log("remote access: no relay reached in 30 s; devices away from home can't connect until one is");
        }
    });
    let slots = Arc::new(tokio::sync::Semaphore::new(CONNECTIONS));
    let (relay, direct) = (Arc::new(Places::new()), Arc::new(Places::new()));
    let by_address = Arc::new(Tally::<std::net::IpAddr>::new(HANDSHAKES_BY_ADDRESS));
    let strangers_by_network = Arc::new(Tally::<std::net::IpAddr>::new(STRANGERS_BY_NETWORK));
    let strangers_by_key = Arc::new(Tally::<[u8; 32]>::new(STRANGERS_BY_KEY));
    let by_key = Arc::new(Tally::<[u8; 32]>::new(PER_KEY));
    let known = Arc::new(Known::default());
    while let Some(incoming) = endpoint.accept().await {
        // A source address that QUIC hasn't validated could be spoofed: it gets a retry, and holds nothing.
        if !incoming.remote_addr_validated() {
            let _ = incoming.retry();
            continue;
        }
        let (path, ip, address) = match incoming.remote_addr() {
            iroh::endpoint::IncomingAddr::Ip(address) => match by_address.enter(sender(address.ip())) {
                Some(held) => (direct.clone(), Some(address.ip()), Some(held)),
                None => {
                    incoming.refuse();
                    continue;
                }
            },
            _ => (relay.clone(), None, None),
        };
        let Ok(handshake) = path.handshakes.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let (api, slots, strangers_by_network, strangers_by_key, by_key, known) =
            (api.clone(), slots.clone(), strangers_by_network.clone(), strangers_by_key.clone(), by_key.clone(), known.clone());
        tokio::spawn(async move {
            let Ok(accepting) = incoming.accept() else { return };
            let Ok(Ok(connection)) = tokio::time::timeout(HANDSHAKE, accepting).await else { return };
            drop((handshake, address));
            // Whose key it is is known only now.
            let key = *connection.remote_id().as_bytes();
            let Some(opened) = by_key.enter(key) else {
                connection.close(0u32.into(), b"busy");
                return;
            };
            let Ok(slot) = slots.try_acquire_owned() else {
                connection.close(0u32.into(), b"busy");
                return;
            };
            let stranger = if known.contains(&key) {
                None
            } else {
                let network = match ip.map(network) {
                    Some(network) => match strangers_by_network.enter(network) {
                        Some(held) => Some(held),
                        None => {
                            connection.close(0u32.into(), b"busy");
                            return;
                        }
                    },
                    None => None,
                };
                let Some(as_key) = strangers_by_key.enter(key) else {
                    connection.close(0u32.into(), b"busy");
                    return;
                };
                let Ok(place) = path.strangers.clone().try_acquire_owned() else {
                    connection.close(0u32.into(), b"busy");
                    return;
                };
                Some(Stranger { _place: place, _network: network, _key: as_key })
            };
            serve_connection(connection, api, stranger, &known).await;
            drop((slot, opened));
        });
    }
}

/// Each path's own places: strangers on one can't take those of devices on the other.
struct Places {
    handshakes: Arc<tokio::sync::Semaphore>,
    strangers: Arc<tokio::sync::Semaphore>,
}

impl Places {
    fn new() -> Places {
        Places { handshakes: Arc::new(tokio::sync::Semaphore::new(HANDSHAKES)), strangers: Arc::new(tokio::sync::Semaphore::new(STRANGERS)) }
    }
}

/// A stranger's place, and its network's share of them on a direct path, held until it shows it's a device's.
struct Stranger {
    _place: tokio::sync::OwnedSemaphorePermit,
    _network: Option<http::Held<std::net::IpAddr>>,
    _key: http::Held<[u8; 32]>,
}

/// A direct-path sender's network, for sharing out strangers' places: an IPv4 address, or an IPv6 /48, what one home
/// or office is usually given.
fn network(address: std::net::IpAddr) -> std::net::IpAddr {
    use std::net::{IpAddr, Ipv6Addr};
    match sender(address) {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !((1u128 << 80) - 1))),
        v4 => v4,
    }
}

/// Who an address is, for sharing out handshakes: an IPv4 address, or an IPv6 address's /64, since one host is
/// given a whole /64 and can send from any address in it.
fn sender(address: std::net::IpAddr) -> std::net::IpAddr {
    use std::net::{IpAddr, Ipv6Addr};
    match address {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !(u128::from(u64::MAX)))),
        },
        v4 => v4,
    }
}

/// Serves one connection's streams. Every connection is closed if it hasn't shown it's a device's within `GRACE`; a
/// stranger's (a key not yet known) holds one of the strangers' places (`stranger`) until it has, when its key joins
/// the known ones. After that it's closed once no stream has been open for as long as the HTTP server lets a
/// connection sit between requests (`LIMITS.idle`), so a device that keeps a connection up without using it gives its
/// slot back: iroh's keep-alives would otherwise keep it up for ever. A device whose connection was closed (`idle`, `unknown`) dials again.
async fn serve_connection(connection: iroh::endpoint::Connection, api: Arc<Api>, mut stranger: Option<Stranger>, known: &Known) {
    let key = *connection.remote_id().as_bytes();
    let peer = Peer::Key(key);
    let runtime = tokio::runtime::Handle::current();
    let open = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ended = Arc::new(tokio::sync::Notify::new());
    let vouched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut remembered = false;
    let grace = tokio::time::sleep(GRACE);
    tokio::pin!(grace);
    loop {
        let shown = vouched.load(std::sync::atomic::Ordering::SeqCst);
        if shown && !remembered {
            remembered = true;
            drop(stranger.take());
            known.add(key);
        }
        let quiet = open.load(std::sync::atomic::Ordering::SeqCst) == 0;
        tokio::select! {
            accepted = connection.accept_bi() => {
                let Ok((send, recv)) = accepted else { return };
                open.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let stream = Stream { send, recv, runtime: runtime.clone(), deadline: Deadline::default(), peer };
                let mut serving = Serving { stream, served: false, open: open.clone(), ended: ended.clone() };
                let handler = Vouching { api: api.clone(), vouched: vouched.clone() };
                tokio::task::spawn_blocking(move || serving.serve(&handler));
            }
            // A stream ended: the idle wait starts again from now, and the connection may have shown whose it is.
            _ = ended.notified() => {}
            _ = &mut grace, if !shown => {
                if !vouched.load(std::sync::atomic::Ordering::SeqCst) {
                    connection.close(0u32.into(), b"unknown");
                    return;
                }
            }
            _ = tokio::time::sleep(LIMITS.idle), if quiet => {
                connection.close(0u32.into(), b"idle");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ipv6_sender_is_its_slash_64() {
        let a: std::net::IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: std::net::IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        let elsewhere: std::net::IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(sender(a), sender(b));
        assert_ne!(sender(a), sender(elsewhere));
        let v4: std::net::IpAddr = "192.0.2.7".parse().unwrap();
        assert_eq!(sender(v4), v4);
        // Strangers' places by network: an IPv6 /48, an IPv4 address (mapped or not).
        let (home, same, other): (std::net::IpAddr, std::net::IpAddr, std::net::IpAddr) =
            ("2001:db8:1:2::5".parse().unwrap(), "2001:db8:1:ff00::9".parse().unwrap(), "2001:db8:2::5".parse().unwrap());
        assert_eq!(network(home), network(same));
        assert_ne!(network(home), network(other));
        assert_eq!(network("::ffff:192.0.2.7".parse().unwrap()), v4);
        assert_eq!(sender("::ffff:192.0.2.7".parse().unwrap()), v4);
    }

    #[test]
    fn relays_parse() {
        assert!(RemoteConfig::parse_relays(Some("none")).is_err(), "devices dial through a relay");
        let photoflock: RelayUrl = "https://relay.photoflock.app".parse().unwrap();
        assert_eq!(RemoteConfig::parse_relays(None).unwrap(), vec![photoflock]);
        let ours = RemoteConfig::parse_relays(Some("https://relay.example.com, http://localhost:3340")).unwrap();
        assert_eq!(ours.len(), 2);
        assert!(RemoteConfig::parse_relays(Some("n0")).is_err(), "n0's public relays aren't offered");
        assert!(RemoteConfig::parse_relays(Some("not a url")).is_err());
        assert!(RemoteConfig::parse_relays(Some(" , ")).is_err());
    }

    #[test]
    fn the_key_is_made_once_and_kept() {
        let folder = std::env::temp_dir().join(format!("photoflock-server-remote-key-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let first = secret_key(&folder).unwrap();
        let again = secret_key(&folder).unwrap();
        assert_eq!(first.public(), again.public());
        let described = describe(&first, &RemoteConfig { relays: vec![], port: 0, portmap: false });
        assert!(flock_protocol::is_digest(&described.endpoint), "{}", described.endpoint);
        let _ = std::fs::remove_dir_all(&folder);
    }
}
