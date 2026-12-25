//! The server's API from away from home, over remote access (`flock-remote`: iroh, peer to peer or through a relay).
//! The connection's TLS proves the server's endpoint ID, so no certificate is pinned here; the server still wants the
//! device's token, and takes no enrolment with the library's key this way.

use crate::transport::{Exchanged, Request, Transport};
use crate::{ClientError, Result};
use flock_protocol::http1::ExchangeError;
use flock_protocol::{Remote, REMOTE_STREAMS};
use flock_remote::Route;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OnceCell, Semaphore};

/// How long closing the endpoint may hold up dropping it.
const CLOSE: Duration = Duration::from_secs(2);

/// This device's one remote-access endpoint, shared by every server it reaches: a relay keeps one home connection per
/// key, so two endpoints with the device's key would keep displacing each other. Make one per process and pass it to
/// each `RemoteAccess`. It's homed on the relays it's made with: a server reached through it must use one of them too
/// (they meet there). It's bound, and homed on a relay, only when first used: a device at home keeps no relay
/// connection up. Drop it off async threads (it closes the endpoint, briefly).
pub struct DeviceEndpoint {
    /// Its own, so a blocking `send` never runs inside the caller's (`Client` is called from threads of their own).
    runtime: Option<tokio::runtime::Runtime>,
    secret: [u8; 32],
    relays: Vec<String>,
    endpoint: OnceCell<Endpoint>,
}

impl DeviceEndpoint {
    /// `secret` is the device's key (kept by the device: relays that admit only registered keys know it), homed on
    /// `relays` (a server's, so the two meet on a relay both use; none: direct addresses only).
    pub fn new(secret: [u8; 32], relays: Vec<String>) -> Result<Arc<DeviceEndpoint>> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| ClientError::Unreachable(format!("remote access: {e}")))?;
        Ok(Arc::new(DeviceEndpoint { runtime: Some(runtime), secret, relays, endpoint: OnceCell::new() }))
    }

    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime.as_ref().expect("taken only when dropped")
    }

    async fn endpoint(&self) -> Result<&Endpoint> {
        self.endpoint
            .get_or_try_init(|| flock_remote::device_endpoint(SecretKey::from_bytes(&self.secret), &self.relays))
            .await
            .map_err(ClientError::Unreachable)
    }
}

impl Drop for DeviceEndpoint {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else { return };
        if tokio::runtime::Handle::try_current().is_ok() {
            // Inside an async runtime nothing may block: the endpoint goes without a goodbye.
            runtime.shutdown_background();
            return;
        }
        if let Some(endpoint) = self.endpoint.take() {
            runtime.block_on(async move {
                let _ = tokio::time::timeout(CLOSE, endpoint.close()).await;
            });
        }
    }
}

/// One server over remote access, through the device's endpoint: one connection, kept, with at most
/// `REMOTE_STREAMS` requests on it at once, dialled again once it closes. Keep one per server, as with `Client`: a
/// server takes only a few connections from one key, and only one until it has shown a token the server knows.
pub struct RemoteAccess {
    device: Arc<DeviceEndpoint>,
    address: EndpointAddr,
    alpn: Vec<u8>,
    stall: Duration,
    /// The last one made. Held only to read or replace it, never while dialling, so `route` waits for nothing.
    connection: std::sync::Mutex<Option<Connection>>,
    /// Held while dialling: the last dial that failed, and when, for the requests that waited on it.
    dialling: Mutex<Option<(Instant, String)>>,
    streams: Semaphore,
}

impl RemoteAccess {
    /// The server its device file's `connection.remote` names, dialled through its relays. `stall` is how long
    /// nothing may move, dialling included.
    pub fn new(device: Arc<DeviceEndpoint>, remote: &Remote, stall: Duration) -> Result<RemoteAccess> {
        let address = flock_remote::helper_address(remote).map_err(ClientError::Unreachable)?;
        Ok(RemoteAccess::dialling(device, address, remote.alpn.as_bytes(), stall))
    }

    /// The server at `address`.
    pub fn dialling(device: Arc<DeviceEndpoint>, address: EndpointAddr, alpn: &[u8], stall: Duration) -> RemoteAccess {
        RemoteAccess {
            device,
            address,
            alpn: alpn.to_vec(),
            stall,
            connection: std::sync::Mutex::default(),
            dialling: Mutex::default(),
            streams: Semaphore::new(REMOTE_STREAMS as usize),
        }
    }

    /// How the server is reached right now: through a relay, or straight to it. It can change at any time (a connection
    /// usually starts on a relay and moves to a direct path once one is found), so ask again rather than keep the answer.
    /// `Unknown` while nothing is connected: before the first request, while dialling, and once the connection closed; also
    /// for a moment while a live one changes paths. One that died without a word keeps its last answer until QUIC's idle
    /// timeout closes it. Connects nothing and waits for nothing.
    pub fn route(&self) -> Route {
        self.live().map_or(Route::Unknown, |connection| flock_remote::route(&connection))
    }

    /// The last connection made, unless it has closed: a closed one can still name the path it had.
    fn live(&self) -> Option<Connection> {
        self.last().clone().filter(|connection| connection.close_reason().is_none())
    }

    fn last(&self) -> std::sync::MutexGuard<'_, Option<Connection>> {
        self.connection.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The live connection, and whether it was made before (and may have closed unnoticed); or a new one. Requests
    /// asked for before a dial failed (`asked`, waiting on it or on a stream) share its failure rather than each
    /// dialling in turn.
    async fn connection(&self, asked: Instant) -> Result<(Connection, bool)> {
        let mut failed = self.dialling.lock().await;
        if let Some(connection) = self.live() {
            return Ok((connection, true));
        }
        if let Some((when, why)) = &*failed {
            if *when >= asked {
                return Err(ClientError::Unreachable(why.clone()));
            }
        }
        *self.last() = None;
        let endpoint = self.device.endpoint().await?;
        let result = match tokio::time::timeout(self.stall, endpoint.connect(self.address.clone(), &self.alpn)).await {
            Ok(Ok(connection)) => Ok(connection),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("no answer in time".to_string()),
        };
        match result {
            Ok(connection) => {
                *self.last() = Some(connection.clone());
                *failed = None;
                Ok((connection, false))
            }
            Err(why) => {
                *failed = Some((Instant::now(), why.clone()));
                Err(ClientError::Unreachable(why))
            }
        }
    }

    async fn exchange(&self, request: &Request) -> Result<Exchanged> {
        let asked = Instant::now();
        // Never more in flight than the server opens streams for: one past it would wait on another's stream.
        let _stream = self.streams.acquire().await.expect("never closed");
        let (connection, reused) = self.connection(asked).await?;
        match self.exchange_on(&connection, request).await {
            // A kept connection the server had already closed (idle, or across sleep or a network change) is dialled
            // again and the request sent once more: every route is safe to repeat (a second enrolment replaces the
            // token, a second pairing key the first). One that died without a word (asleep, or on another network
            // with no path left) is noticed only once QUIC's idle timeout closes it; until then a request times out.
            Err(ExchangeError::Lost(_)) if reused && connection.close_reason().is_some() => {
                let (connection, _) = self.connection(Instant::now()).await?;
                self.exchange_on(&connection, request).await.map_err(ClientError::from)
            }
            other => other.map_err(ClientError::from),
        }
        .map(|answer| Exchanged { answer, remote: true })
    }

    async fn exchange_on(&self, connection: &Connection, request: &Request) -> std::result::Result<flock_protocol::http1::Answer, ExchangeError> {
        flock_remote::exchange(connection, &request.method, &request.target, &request.headers, &request.body, request.limit, self.stall).await
    }
}

impl Transport for RemoteAccess {
    fn send(&self, request: &Request) -> Result<Exchanged> {
        self.device.runtime().block_on(self.exchange(request))
    }
}
