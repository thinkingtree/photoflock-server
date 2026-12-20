//! The server's API from away from home, over remote access (`flock-remote`: iroh, peer to peer or through a relay).
//! The connection's TLS proves the server's endpoint ID, so no certificate is pinned here; the server still wants the
//! device's token, and takes no enrolment with the library's key this way.

use crate::transport::{Exchanged, Request, Transport};
use crate::{ClientError, Result};
use flock_protocol::http1::ExchangeError;
use flock_protocol::Remote;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use std::time::Duration;

pub struct RemoteAccess {
    /// Its own, so a blocking `send` never runs inside the caller's (`Client` is called from threads of their own).
    runtime: tokio::runtime::Runtime,
    endpoint: Endpoint,
    address: EndpointAddr,
    alpn: Vec<u8>,
    /// Kept between requests, each on a stream of its own; made again once it closes.
    connection: tokio::sync::Mutex<Option<Connection>>,
    stall: Duration,
}

impl RemoteAccess {
    /// The server its device file's `connection.remote` names, dialled through its relays with this device's key
    /// (`secret`, kept by the device: relays that admit only registered keys know it). `stall` is how long nothing
    /// may move, dialling included.
    pub fn new(secret: [u8; 32], remote: &Remote, stall: Duration) -> Result<RemoteAccess> {
        let address = flock_remote::helper_address(remote).map_err(ClientError::Unreachable)?;
        RemoteAccess::dialling(secret, address, &remote.relays, remote.alpn.as_bytes(), stall)
    }

    /// The server at `address`, the device's endpoint homed on `relays` (none: direct addresses only).
    pub fn dialling(secret: [u8; 32], address: EndpointAddr, relays: &[String], alpn: &[u8], stall: Duration) -> Result<RemoteAccess> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| ClientError::Unreachable(format!("remote access: {e}")))?;
        let endpoint = runtime.block_on(flock_remote::device_endpoint(SecretKey::from_bytes(&secret), relays)).map_err(ClientError::Unreachable)?;
        Ok(RemoteAccess { runtime, endpoint, address, alpn: alpn.to_vec(), connection: tokio::sync::Mutex::new(None), stall })
    }

    /// The live connection, or a new one.
    async fn connection(&self) -> Result<Connection> {
        let mut kept = self.connection.lock().await;
        if let Some(connection) = kept.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok(connection.clone());
        }
        *kept = None;
        let dialled = tokio::time::timeout(self.stall, self.endpoint.connect(self.address.clone(), &self.alpn)).await;
        match dialled {
            Ok(Ok(connection)) => {
                *kept = Some(connection.clone());
                Ok(connection)
            }
            Ok(Err(e)) => Err(ClientError::Unreachable(e.to_string())),
            Err(_) => Err(ClientError::Unreachable("no answer in time".into())),
        }
    }

    async fn exchange(&self, request: &Request) -> Result<Exchanged> {
        let connection = self.connection().await?;
        let answer =
            flock_remote::exchange(&connection, &request.method, &request.target, &request.headers, &request.body, request.limit, self.stall).await;
        match answer {
            Ok(answer) => Ok(Exchanged { answer, remote: true }),
            Err(e) => {
                // A lost connection is dialled again by the next request; a stalled one too.
                if matches!(e, ExchangeError::Lost(_) | ExchangeError::TimedOut) {
                    let mut kept = self.connection.lock().await;
                    if kept.as_ref().is_some_and(|c| c.stable_id() == connection.stable_id()) {
                        *kept = None;
                    }
                }
                Err(e.into())
            }
        }
    }
}

impl Transport for RemoteAccess {
    fn send(&self, request: &Request) -> Result<Exchanged> {
        self.runtime.block_on(self.exchange(request))
    }
}

impl Drop for RemoteAccess {
    fn drop(&mut self) {
        let endpoint = self.endpoint.clone();
        self.runtime.block_on(async move { endpoint.close().await });
    }
}
