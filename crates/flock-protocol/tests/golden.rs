//! The protocol's golden files (`conformance/protocol/`): fixed messages in their exact bytes, which the Swift client
//! tests read too. Every message encodes to its golden and decodes back to the same value, and the enrolment proof
//! for the fixed key and nonce is the one recorded. `UPDATE_GOLDENS=1 cargo test -p flock-protocol` rewrites them
//! after a deliberate change (a change to an existing message is a protocol change: bump `PROTOCOL`).

use flock_protocol::hmac::enrol_proof;
use flock_protocol::*;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/protocol")
}

fn check(name: &str, bytes: &[u8]) {
    let path = root().join(name);
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(root()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    }
    let golden = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e} (UPDATE_GOLDENS=1 writes it)"));
    assert_eq!(String::from_utf8_lossy(&golden), String::from_utf8_lossy(bytes), "{name} differs from its golden");
}

const HELPER: &str = "6f1c2a4e-0d2b-4c39-9a51-3f7d0e8b1c22";
const DEVICE: &str = "A1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF";
const NONCE: &str = "4f2d9c0b7a6e5d4c3b2a19087f6e5d4c";

fn key() -> ConnectKey {
    let mut secret = [0u8; 32];
    for (i, b) in secret.iter_mut().enumerate() {
        *b = i as u8;
    }
    ConnectKey { helper: HELPER.into(), key_id: "k-20261214".into(), secret, created_at: 1_797_206_400 }
}

#[test]
fn connect_key() {
    let bytes = key().to_envelope(3).encode();
    check("connect.json", &bytes);
    assert_eq!(ConnectKey::decode(&bytes).unwrap(), key());
}

#[test]
fn connection() {
    let connection = Connection {
        addresses: vec!["192.168.1.20:8788".into(), "[fd00::2]:8788".into()],
        bonjour: Some("DiskStation".into()),
        fingerprint: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
        protocol: PROTOCOL,
        remote: None,
    };
    let bytes = connection.to_json().to_compact().into_bytes();
    check("connection.json", &bytes);
    assert_eq!(Connection::from_json(&flock_format::json::Json::parse(&bytes).unwrap()).unwrap(), connection);

    // With remote access on: the same, plus how to reach it over iroh.
    let remote = Connection {
        remote: Some(Remote {
            endpoint: "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(),
            relays: vec!["https://relay.photoflock.example/".into()],
            alpn: REMOTE_ALPN.into(),
        }),
        ..connection
    };
    let bytes = remote.to_json().to_compact().into_bytes();
    check("connection-remote.json", &bytes);
    assert_eq!(Connection::from_json(&flock_format::json::Json::parse(&bytes).unwrap()).unwrap(), remote);
}

#[test]
fn hello() {
    let hello = Hello {
        helper: HELPER.into(),
        name: "DiskStation".into(),
        version: "0.2.0".into(),
        protocol: PROTOCOL,
        nonce: NONCE.into(),
        auto_connect: true,
    };
    let bytes = hello.to_json().to_compact().into_bytes();
    check("hello.json", &bytes);
    assert_eq!(Hello::decode(&bytes).unwrap(), hello);
}

#[test]
fn enrolment() {
    let request = EnrolRequest::new(&key(), NONCE, DEVICE, "Sam's iPhone");
    // The proof a client must compute for these inputs, whatever language it's in.
    assert_eq!(request.proof, enrol_proof(&key().secret, HELPER, "k-20261214", NONCE, DEVICE));
    let bytes = request.to_json().to_compact().into_bytes();
    check("enrol-request.json", &bytes);
    assert_eq!(EnrolRequest::decode(&bytes).unwrap(), request);

    let enrolled = Enrolled { device: DEVICE.into(), token: "c0ffee".repeat(8) };
    let bytes = enrolled.to_json().to_compact().into_bytes();
    check("enrolled.json", &bytes);
    assert_eq!(Enrolled::decode(&bytes).unwrap(), enrolled);
}

#[test]
fn console_link() {
    let link = ConsoleLink::new(8787, &"5eed".repeat(16));
    let bytes = link.to_json().to_compact().into_bytes();
    check("console-link.json", &bytes);
    assert_eq!(ConsoleLink::decode(&bytes).unwrap(), link);
}

#[test]
fn errors() {
    let error = ApiError::new(ErrorCode::StaleKey, "that key was rotated away: read connect.json again");
    let bytes = error.to_json().to_compact().into_bytes();
    check("error.json", &bytes);
    assert_eq!(ApiError::decode(&bytes).unwrap(), error);
}

#[test]
fn info() {
    let info = Info {
        helper: HELPER.into(),
        name: "DiskStation".into(),
        version: "0.2.0".into(),
        indexed_at: Some(1_797_200_000),
        files: 74_187,
        generation: 42,
        device: DEVICE.into(),
    };
    let bytes = info.to_json().to_compact().into_bytes();
    check("info.json", &bytes);
    assert_eq!(Info::decode(&bytes).unwrap(), info);
}

#[test]
fn listing() {
    let page = ListingPage {
        generation: 42,
        entries: vec![
            ListingEntry {
                path: "2024/Summer/IMG_0001.JPG".into(),
                size: 3_141_592,
                modified: 1_718_000_000,
                sha256: "a".repeat(64),
                kind: FileKind::Image,
                width: Some(4032),
                height: Some(3024),
                orientation: Some(6),
            },
            ListingEntry {
                path: "2024/Summer/clip.mov".into(),
                size: 99_000_000,
                modified: 1_718_000_100,
                sha256: "b".repeat(64),
                kind: FileKind::Video,
                width: None,
                height: None,
                orientation: None,
            },
        ],
        next: Some("2024/Summer/clip.mov".into()),
    };
    let bytes = page.to_json().to_compact().into_bytes();
    check("listing-page.json", &bytes);
    assert_eq!(ListingPage::decode(&bytes).unwrap(), page);
}

#[test]
fn thumbnails() {
    let request = ThumbnailsRequest { digests: vec!["a".repeat(64), "b".repeat(64)] };
    let bytes = request.to_json().to_compact().into_bytes();
    check("thumbnails-request.json", &bytes);
    assert_eq!(ThumbnailsRequest::decode(&bytes).unwrap(), request);

    let items = vec![Some(vec![0xff, 0xd8, 0xff, 0xd9]), None];
    let bytes = frame::encode(&items);
    check("thumbnails-response.bin", &bytes);
    assert_eq!(frame::decode(&bytes).unwrap(), items);
}
