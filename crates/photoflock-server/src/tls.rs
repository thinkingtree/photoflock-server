//! The API's TLS identity: a self-signed certificate made on first run and kept in `/data`. Devices don't check it
//! against any authority: they accept exactly the certificate whose SHA-256 the helper's device file names (pinning),
//! which reaches them through the library they already trust.

use crate::http::{Connection, Deadline, Guarded};
use flock_format::hashes::sha256_hex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io;
use std::path::Path;
use std::sync::Arc;

pub struct Identity {
    pub config: Arc<ServerConfig>,
    /// Lowercase hex SHA-256 of the certificate's DER.
    pub fingerprint: String,
}

/// The identity kept in `data`, made there first if there's none.
pub fn load_or_create(data: &Path) -> Result<Identity, String> {
    let (cert_path, key_path) = (data.join("tls-cert.pem"), data.join("tls-key.pem"));
    if !cert_path.exists() || !key_path.exists() {
        let made = rcgen::generate_simple_self_signed(vec!["photoflock-helper".to_string()]).map_err(|e| format!("certificate: {e}"))?;
        crate::write_private(&key_path, made.signing_key.serialize_pem().as_bytes()).map_err(|e| format!("{}: {e}", key_path.display()))?;
        crate::write_private(&cert_path, made.cert.pem().as_bytes()).map_err(|e| format!("{}: {e}", cert_path.display()))?;
    }
    let cert = CertificateDer::from_pem_file(&cert_path).map_err(|e| format!("{}: {e}", cert_path.display()))?;
    let key = PrivateKeyDer::from_pem_file(&key_path).map_err(|e| format!("{}: {e}", key_path.display()))?;
    let fingerprint = sha256_hex(&cert);
    // ring rather than aws-lc-rs: it builds for a static musl binary with no C++ or cmake. Its provider lacks only the
    // post-quantum key exchange, which no pinned LAN connection here needs.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| format!("certificate: {e}"))?;
    Ok(Identity { config: Arc::new(config), fingerprint })
}

pub type TlsStream = StreamOwned<ServerConnection, Guarded>;

impl Connection for TlsStream {
    fn deadline(&self) -> &Deadline {
        &self.sock.deadline
    }
    fn peer(&self) -> Option<crate::http::Peer> {
        self.sock.peer()
    }
}

/// TLS over an accepted connection; the handshake happens at the first read, under the connection's deadline (each
/// socket read gets only the time left), so a stalled handshake can't hold the connection.
pub fn wrap(config: &Arc<ServerConfig>, stream: Guarded) -> io::Result<TlsStream> {
    let connection = ServerConnection::new(config.clone()).map_err(io::Error::other)?;
    Ok(StreamOwned::new(connection, stream))
}
