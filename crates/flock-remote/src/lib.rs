//! A device's end of remote access to PhotoFlock's helper (docs/remote-access.md):
//! an iroh endpoint that dials the helper its device file names (`flock_protocol::Remote`), and one HTTP/1.1 exchange
//! per QUIC stream, as the helper serves its API there. The PhotoFlock apps use it through their own bindings; the
//! helper's tests and `remote_probe` example use it directly.

use flock_protocol::http1::AnswerReader;
use flock_protocol::{AskedFrom, DeviceProof, Remote, RemoteProof};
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

/// The server's proof that `secret`'s endpoint is its own (`RemoteProof`), for a device's nonce. `certificate`: its
/// certificate's fingerprint.
pub fn prove(secret: &SecretKey, helper: &str, certificate: &str, nonce: &str) -> RemoteProof {
    RemoteProof { endpoint: secret.public().to_string(), signature: signed(secret, &RemoteProof::message(helper, certificate, nonce)) }
}

/// The server's proof that `device` is allowed, for whoever chose `nonce`. `asked`: the key it named and where it asked
/// from; None for a request without a key, made at home.
pub fn prove_device(secret: &SecretKey, device: &str, asked: Option<(&str, AskedFrom)>, nonce: &str) -> DeviceProof {
    let message = match asked {
        Some((key, from)) => DeviceProof::key_message(device, key, from, nonce),
        None => DeviceProof::home_message(device, nonce),
    };
    DeviceProof {
        device: device.into(),
        endpoint: secret.public().to_string(),
        from: asked.map(|(_, from)| from),
        signature: signed(secret, &message),
    }
}

fn signed(secret: &SecretKey, message: &[u8]) -> String {
    flock_format::hashes::hex(&secret.sign(message).to_bytes())
}

/// The endpoint ID `proof` proves for `helper` with the `certificate` the device reached it by, and the nonce the device
/// made; or why it proves none.
pub fn verify_proof(proof: &RemoteProof, helper: &str, certificate: &str, nonce: &str) -> Result<String, String> {
    let endpoint: iroh::PublicKey = proof.endpoint.parse().map_err(|e| format!("the endpoint ID: {e}"))?;
    let bytes: [u8; 64] =
        flock_format::hashes::unhex(&proof.signature).and_then(|b| b.try_into().ok()).ok_or("the signature isn't 64 bytes of hex")?;
    endpoint
        .verify(&RemoteProof::message(helper, certificate, nonce), &iroh::Signature::from_bytes(&bytes))
        .map_err(|_| "the signature isn't that endpoint's".to_string())?;
    Ok(endpoint.to_string())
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

pub use flock_protocol::http1::{check_request, Answer, ExchangeError};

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
    let head = flock_protocol::http1::request_head(method, target, headers, body.len())?;
    let (mut send, mut recv) = within(stall, "open", connection.open_bi()).await?;
    let started = Instant::now();
    within(stall, "write", send.write_all(head.as_bytes())).await?;
    for chunk in body.chunks(64 * 1024) {
        within(stall, "write", send.write_all(chunk)).await?;
    }
    send.finish().map_err(|e| ExchangeError::Lost(format!("finish: {e}")))?;
    let mut answer = AnswerReader::new(method, limit);
    let mut first_byte = None;
    let mut buffer = vec![0u8; 64 * 1024];
    while let Some(n) = within(stall, "read", recv.read(&mut buffer)).await? {
        first_byte.get_or_insert_with(|| started.elapsed());
        answer.push(&buffer[..n])?;
    }
    answer.finish(first_byte.unwrap_or_default())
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
}
