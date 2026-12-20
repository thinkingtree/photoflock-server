//! The server's API over HTTPS on the home network, accepting exactly the certificate its device file names
//! (`Connection.fingerprint`): the certificate is self-signed, and pinning it is how a device knows it's the server.

use crate::transport::{Request, Response, Transport};
use crate::{ClientError, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The name the server's certificate is made for; with a pinned certificate it's only what TLS needs to be given.
const SERVER_NAME: &str = "photoflock-helper";

pub struct PinnedHttps {
    /// `host:port`, most likely first (`Connection.addresses`).
    addresses: Vec<String>,
    config: Arc<rustls::ClientConfig>,
    timeout: Duration,
    /// The address that answered last, tried first.
    preferred: AtomicUsize,
}

impl PinnedHttps {
    /// The server at `addresses` whose certificate's SHA-256 (lowercase hex, of its DER) is `fingerprint`.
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
        PinnedHttps { addresses, config: Arc::new(config), timeout, preferred: AtomicUsize::new(0) }
    }

    fn exchange(&self, address: &str, request: &Request) -> std::io::Result<Response> {
        let socket_address = address.to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("no such address"))?;
        let socket = TcpStream::connect_timeout(&socket_address, self.timeout)?;
        socket.set_read_timeout(Some(self.timeout))?;
        socket.set_write_timeout(Some(self.timeout))?;
        let name = ServerName::try_from(SERVER_NAME).map_err(std::io::Error::other)?;
        let connection = rustls::ClientConnection::new(self.config.clone(), name).map_err(std::io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(connection, socket);
        let mut head = format!("{} {} HTTP/1.1\r\nHost: {SERVER_NAME}\r\nConnection: close\r\n", request.method, request.target);
        for (name, value) in &request.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", request.body.len()));
        tls.write_all(head.as_bytes())?;
        tls.write_all(&request.body)?;
        tls.flush()?;
        let mut all = Vec::new();
        // The server may close without close_notify: what arrived counts, and a short body is caught below.
        if let Err(e) = tls.read_to_end(&mut all) {
            if all.is_empty() {
                return Err(e);
            }
        }
        parse(&request.method, &all).map_err(std::io::Error::other)
    }
}

impl Transport for PinnedHttps {
    fn send(&self, request: &Request) -> Result<Response> {
        let first = self.preferred.load(Ordering::Relaxed).min(self.addresses.len().saturating_sub(1));
        let order = (0..self.addresses.len()).map(|i| (first + i) % self.addresses.len());
        let mut problems = Vec::new();
        let mut wrong_certificate = false;
        for index in order {
            match self.exchange(&self.addresses[index], request) {
                Ok(response) => {
                    self.preferred.store(index, Ordering::Relaxed);
                    return Ok(response);
                }
                Err(e) if is_wrong_certificate(&e) => wrong_certificate = true,
                Err(e) => problems.push(format!("{}: {e}", self.addresses[index])),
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

/// An HTTP/1.1 answer read to the connection's end: its status, headers, and a body by `Content-Length` or chunks.
fn parse(method: &str, data: &[u8]) -> std::result::Result<Response, String> {
    let split = data.windows(4).position(|w| w == b"\r\n\r\n").ok_or("an answer without a head")?;
    let head = std::str::from_utf8(&data[..split]).map_err(|_| "a head that isn't text")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line.split(' ').nth(1).and_then(|code| code.parse().ok()).ok_or("no status")?;
    let headers: Vec<(String, String)> =
        lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_string(), value.trim().to_string())).collect();
    let mut response = Response { status, headers, body: Vec::new() };
    let rest = &data[split + 4..];
    if method == "HEAD" || status == 204 || status == 304 {
        return Ok(response);
    }
    response.body = if response.header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(rest)?
    } else if let Some(length) = response.header("Content-Length") {
        let length: usize = length.parse().map_err(|_| "a length that isn't a number")?;
        if rest.len() < length {
            return Err("an answer cut short".into());
        }
        rest[..length].to_vec()
    } else {
        rest.to_vec()
    };
    Ok(response)
}

fn dechunk(mut data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let end = data.windows(2).position(|w| w == b"\r\n").ok_or("a chunk cut short")?;
        let size = std::str::from_utf8(&data[..end]).ok().and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok());
        let size = size.ok_or("a chunk size that isn't a number")?;
        data = &data[end + 2..];
        if size == 0 {
            return Ok(body);
        }
        if data.len() < size + 2 {
            return Err("a chunk cut short".into());
        }
        body.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_by_length_or_chunks() {
        let plain = parse("GET", b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nX-A: b\r\n\r\nabcdef").unwrap();
        assert_eq!((plain.status, plain.body.as_slice(), plain.header("x-a")), (200, &b"abc"[..], Some("b")));
        let chunked = parse("GET", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n").unwrap();
        assert_eq!(chunked.body, b"abcde");
        assert_eq!(parse("HEAD", b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n").unwrap().body, b"");
        assert!(parse("GET", b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc").is_err());
        assert!(parse("GET", b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab").is_err());
    }
}
