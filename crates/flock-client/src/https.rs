//! The server's API over HTTPS on the home network, accepting exactly the certificate its device file names
//! (`Connection.fingerprint`): the certificate is self-signed, and pinning it is how a device knows it's the server.

use crate::transport::{Exchanged, Request, Transport};
use crate::{ClientError, Result};
use flock_protocol::http1::{self, Answer, AnswerReader, ExchangeError};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long connecting to one address and the TLS handshake may take: a server at home answers in milliseconds, and
/// away from home a home address usually never answers, so each one tried costs this.
const CONNECT: Duration = Duration::from_secs(2);

/// The name the server's certificate is made for; with a pinned certificate it's only what TLS needs to be given.
const SERVER_NAME: &str = "photoflock-helper";

pub struct PinnedHttps {
    /// `host:port`, most likely first (`Connection.addresses`).
    addresses: Vec<String>,
    fingerprint: String,
    config: Arc<rustls::ClientConfig>,
    timeout: Duration,
    /// The address that answered last, tried first.
    preferred: AtomicUsize,
}

/// Why one address gave no connection.
enum Connect {
    WrongCertificate,
    Failed(String),
}

impl PinnedHttps {
    /// The server at `addresses` whose certificate's SHA-256 (lowercase hex, of its DER) is `fingerprint`. `timeout`
    /// is how long nothing may move in an exchange; connecting to an address takes at most `CONNECT` of it.
    pub fn new(addresses: Vec<String>, fingerprint: &str, timeout: Duration) -> PinnedHttps {
        // ring rather than aws-lc-rs, as for the server's own TLS: it builds everywhere with no C++ or cmake. Its
        // provider lacks only the post-quantum key exchange, which a pinned LAN connection doesn't need.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { fingerprint: fingerprint.to_ascii_lowercase(), provider }))
            .with_no_client_auth();
        PinnedHttps { addresses, fingerprint: fingerprint.to_ascii_lowercase(), config: Arc::new(config), timeout, preferred: AtomicUsize::new(0) }
    }

    /// A TLS connection to `address` (each address it resolves to in turn), its handshake done: the certificate checked.
    fn connect(&self, address: &str) -> std::result::Result<Stream, Connect> {
        let resolved = address.to_socket_addrs().map_err(|e| Connect::Failed(e.to_string()))?;
        let mut failure = Connect::Failed("no such address".into());
        for socket_address in resolved {
            match self.connect_to(socket_address) {
                Ok(stream) => return Ok(stream),
                Err(Connect::WrongCertificate) => return Err(Connect::WrongCertificate),
                Err(e) => failure = e,
            }
        }
        Err(failure)
    }

    fn connect_to(&self, address: SocketAddr) -> std::result::Result<Stream, Connect> {
        let failed = |e: std::io::Error| if is_wrong_certificate(&e) { Connect::WrongCertificate } else { Connect::Failed(e.to_string()) };
        let connect = CONNECT.min(self.timeout);
        let socket = TcpStream::connect_timeout(&address, connect).map_err(failed)?;
        socket.set_read_timeout(Some(connect)).map_err(failed)?;
        socket.set_write_timeout(Some(connect)).map_err(failed)?;
        let name = ServerName::try_from(SERVER_NAME).expect("a valid name");
        let connection = rustls::ClientConnection::new(self.config.clone(), name).map_err(|e| Connect::Failed(e.to_string()))?;
        let mut tls = rustls::StreamOwned::new(connection, socket);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).map_err(failed)?;
        }
        tls.sock.set_read_timeout(Some(self.timeout)).map_err(failed)?;
        tls.sock.set_write_timeout(Some(self.timeout)).map_err(failed)?;
        Ok(tls)
    }

    /// One exchange on a connection whose handshake is done: from here on, a failure is the exchange's.
    fn exchange(&self, tls: &mut Stream, request: &Request) -> std::result::Result<Answer, ExchangeError> {
        let head = http1::request_head(&request.method, &request.target, &request.headers, request.body.len())?;
        let started = Instant::now();
        let lost = |what: &str, e: std::io::Error| match e.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => ExchangeError::TimedOut,
            _ => ExchangeError::Lost(format!("{what}: {e}")),
        };
        tls.write_all(head.as_bytes()).and_then(|_| tls.write_all(&request.body)).and_then(|_| tls.flush()).map_err(|e| lost("write", e))?;
        let mut answer = AnswerReader::new(&request.method, request.limit);
        let mut first_byte = None;
        let mut buffer = vec![0u8; 64 * 1024];
        // Read until the answer is whole, not to the connection's end: a server that keeps it open costs nothing.
        while !answer.is_whole() {
            match tls.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    first_byte.get_or_insert_with(|| started.elapsed());
                    answer.push(&buffer[..n])?;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                // The server may close without close_notify; whatever is missing is caught by `finish`.
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(lost("read", e)),
            }
        }
        answer.finish(first_byte.unwrap_or_default())
    }
}

type Stream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

impl Transport for PinnedHttps {
    fn certificate(&self) -> Option<&str> {
        Some(&self.fingerprint)
    }

    fn send(&self, request: &Request) -> Result<Exchanged> {
        http1::check_request(&request.method, &request.target, &request.headers)?;
        let count = self.addresses.len();
        let first = self.preferred.load(Ordering::Relaxed).min(count.saturating_sub(1));
        let mut problems = Vec::new();
        let mut wrong_certificate = false;
        for index in (0..count).map(|i| (first + i) % count) {
            match self.connect(&self.addresses[index]) {
                Ok(mut tls) => {
                    self.preferred.store(index, Ordering::Relaxed);
                    // Sent once: a request that failed partway isn't sent again to another address.
                    let answer = self.exchange(&mut tls, request)?;
                    return Ok(Exchanged { answer, remote: false });
                }
                Err(Connect::WrongCertificate) => wrong_certificate = true,
                Err(Connect::Failed(why)) => problems.push(format!("{}: {why}", self.addresses[index])),
            }
        }
        if wrong_certificate {
            return Err(ClientError::CertificateChanged);
        }
        Err(ClientError::Unreachable(if problems.is_empty() { "no addresses".into() } else { problems.join("; ") }))
    }
}

fn is_wrong_certificate(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some_and(|e| matches!(e, rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)))
}

/// Accepts the one certificate whose SHA-256 is `fingerprint`, and checks the handshake is signed by its key.
#[derive(Debug)]
struct Pinned {
    fingerprint: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if flock_format::hashes::sha256_hex(end_entity.as_ref()) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}
