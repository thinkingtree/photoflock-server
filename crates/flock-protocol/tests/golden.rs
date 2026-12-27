//! The protocol's golden files (`conformance/protocol/`): fixed messages in their exact bytes, which the Swift client
//! tests read too. Every message encodes to its golden and decodes back to the same value, and the enrolment proof
//! for the fixed key and nonce is the one recorded. `UPDATE_GOLDENS=1 cargo test -p flock-protocol` rewrites them
//! after a deliberate change (a change to an existing message is a protocol change: bump `PROTOCOL`).

use flock_format::json::Json;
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
        protocols: PROTOCOLS.to_vec(),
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
fn a_security_code_is_the_fingerprints_start() {
    // 80 bits set and clear, and each digit once in order: the bits of 0, 1, 2 … 15.
    let of = |start: &str| security_code(&format!("{start}{}", "a".repeat(64 - start.len())));
    assert_eq!(of("00000000000000000000").as_deref(), Some("0000-0000-0000-0000"));
    assert_eq!(of("ffffffffffffffffffff").as_deref(), Some("ZZZZ-ZZZZ-ZZZZ-ZZZZ"));
    assert_eq!(of("00443214c74254b635cf").as_deref(), Some("0123-4567-89AB-CDEF"));
    assert_eq!(security_code("9f86d081"), None);
    assert_eq!(security_code(&"é".repeat(32)), None);

    let fingerprint = format!("00443214c74254b635cf{}", "a".repeat(44));
    for typed in ["0123-4567-89AB-CDEF", "o1234567 89ab cdef", " Ol23-4567-89ab-cdef\n"] {
        assert!(is_security_code(typed, &fingerprint), "{typed}");
    }
    for typed in ["", "0123", "0123-4567-89AB-CDEG", "0123-4567-89AB-CDEF-0"] {
        assert!(!is_security_code(typed, &fingerprint), "{typed}");
    }
    assert!(!is_security_code("", "not a fingerprint"));
}

#[test]
fn hello() {
    let hello = Hello {
        helper: HELPER.into(),
        name: "DiskStation".into(),
        version: "0.2.0".into(),
        protocols: PROTOCOLS.to_vec(),
        nonce: NONCE.into(),
        auto_connect: true,
        bound_enrolment: true,
        device_proof: true,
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

    // Naming the certificate the device is connected to: another proof, and good for no other server.
    let certificate = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let bound = EnrolRequest::bound(&key(), NONCE, DEVICE, "Sam's iPhone", &certificate.to_uppercase());
    assert_ne!(bound.proof, request.proof);
    assert_ne!(bound.proof, EnrolRequest::bound(&key(), NONCE, DEVICE, "Sam's iPhone", &"0".repeat(64)).proof);
    let bytes = bound.to_json().to_compact().into_bytes();
    check("enrol-request-bound.json", &bytes);
    assert_eq!(EnrolRequest::decode(&bytes).unwrap(), bound);
    // A certificate that isn't text is refused, not taken for none.
    let odd = String::from_utf8(bytes).unwrap().replace(&format!("\"{certificate}\""), "null");
    assert!(EnrolRequest::decode(odd.as_bytes()).is_err());

    let enrolled = Enrolled { device: DEVICE.into(), token: "c0ffee".repeat(8), approved: None };
    let bytes = enrolled.to_json().to_compact().into_bytes();
    check("enrolled.json", &bytes);
    assert_eq!(Enrolled::decode(&bytes).unwrap(), enrolled);

    // A device that says what it is, and one that waits to be allowed.
    let kind = EnrolRequest::bound(&key(), NONCE, DEVICE, "Sam's iPhone", certificate).of_kind(Some("iphone"));
    let bytes = kind.to_json().to_compact().into_bytes();
    check("enrol-request-kind.json", &bytes);
    assert_eq!(EnrolRequest::decode(&bytes).unwrap(), kind);
    let waiting = Enrolled { approved: Some(false), ..enrolled };
    let bytes = waiting.to_json().to_compact().into_bytes();
    check("enrolled-waiting.json", &bytes);
    assert_eq!(Enrolled::decode(&bytes).unwrap(), waiting);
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

    // One an app may not know: it reads the error it does know, with the message to show.
    let error = ApiError::new(ErrorCode::NotApproved, "allow this device first");
    let bytes = error.to_json().to_compact().into_bytes();
    check("error-not-approved.json", &bytes);
    assert_eq!(ApiError::decode(&bytes).unwrap(), error);
    let older = flock_format::json::Json::parse(&bytes).unwrap();
    assert_eq!(older.get("error").and_then(flock_format::json::Json::as_str), Some("bad-request"));
}

#[test]
fn devices() {
    let entry = |id: &str, name: &str, state| DeviceEntry {
        id: id.into(),
        name: name.into(),
        kind: None,
        joined_at: 1_797_200_000,
        seen_at: 1_797_200_060,
        state,
        how: None,
        by: None,
        same_name: false,
        replaces: false,
        again: false,
        contested: false,
        edits: None,
    };
    let list = DeviceList {
        devices: vec![
            DeviceEntry {
                kind: Some("android".into()),
                again: true,
                replaces: true,
                contested: true,
                ..entry("r-1", "Old phone", DeviceState::Waiting)
            },
            DeviceEntry { kind: Some("iphone".into()), same_name: true, replaces: true, ..entry("w-1", "Sam's iPhone", DeviceState::Waiting) },
            DeviceEntry {
                how: Some(AllowedHow::Device),
                by: Some("Sam's Mac".into()),
                same_name: true,
                ..entry(DEVICE, "Sam's iPhone", DeviceState::Allowed)
            },
            DeviceEntry { how: Some(AllowedHow::Before), ..entry("mac", "Sam's Mac", DeviceState::Allowed) },
        ],
        review: true,
        asks_again: true,
        holds_removed: false,
    };
    let bytes = list.to_json().to_compact().into_bytes();
    check("devices.json", &bytes);
    assert_eq!(DeviceList::decode(&bytes).unwrap(), list);
    // One an older server lists as removed isn't shown, but that it holds one is known.
    let older = br#"{"devices":[{"id":"old","joinedAt":1,"name":"Old phone","seenAt":2,"state":"removed"}]}"#;
    assert_eq!(DeviceList::decode(older).unwrap(), DeviceList { devices: vec![], review: false, asks_again: false, holds_removed: true });
    let action = DeviceAction { id: "w-1".into() };
    let bytes = action.to_json().to_compact().into_bytes();
    check("device-action.json", &bytes);
    assert_eq!(DeviceAction::decode(&bytes).unwrap(), action);
}

/// The messages a device sends its changes with. The apps' own files for them come with the next set.
#[test]
fn edits() {
    let changes = r#"[{"changedAt":"2026-12-26T21:39:12Z","id":"0b0f6f0e-6f0a-4a53-9a55-0f8c8f3f2b11","path":"a.jpg","rating":4,"root":"library"}]"#;
    let changes = flock_format::json::Json::parse(changes.as_bytes()).unwrap();
    let request = EditsRequest { base: 3, changes: changes.clone(), library: "9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d".into() };
    let text = request.to_json().to_compact();
    assert!(
        text.starts_with(r#"{"base":3,"changes":[{"#) && text.ends_with(r#""library":"9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d","version":1}"#),
        "{text}"
    );
    assert_eq!(EditsRequest::decode(text.as_bytes()).unwrap(), request);
    assert!(EditsRequest::decode(text.replace(r#""version":1"#, r#""version":2"#).as_bytes()).is_err());

    let written = changes.to_compact().replace("21:39:12", "21:30:00");
    let written = flock_format::json::Json::parse(written.as_bytes()).unwrap();
    let filed = EditsFiled::new(true, 4, &changes, written.as_array().unwrap());
    let text = filed.to_json().to_compact();
    assert_eq!(text, r#"{"dates":{"0b0f6f0e-6f0a-4a53-9a55-0f8c8f3f2b11":"2026-12-26T21:30:00Z"},"filed":true,"revision":4}"#);
    assert_eq!(EditsFiled::decode(text.as_bytes()).unwrap(), filed);
    assert_eq!(EditsFiled::new(false, 4, &changes, &[]).to_json().to_compact(), r#"{"filed":false,"revision":4}"#);

    let switch = DeviceEdits { id: DEVICE.into(), edits: false };
    assert_eq!(DeviceEdits::decode(switch.to_json().to_compact().as_bytes()).unwrap(), switch);
    let off = ApiError::new(ErrorCode::EditsOff, "off");
    assert_eq!(ApiError::decode(off.to_json().to_compact().as_bytes()).unwrap(), off);
}

#[test]
fn info() {
    let info = Info {
        helper: HELPER.into(),
        name: "DiskStation".into(),
        version: "0.2.0".into(),
        indexed_at: Some(1_797_200_000),
        folders: vec![
            ServedFolder { folder: Folder::Archive, files: 74_187, generation: 42, ready: true, problem: None, inbox: None },
            ServedFolder { folder: Folder::Library, files: 12_345, generation: 7, ready: true, problem: None, inbox: None },
        ],
        device: DEVICE.into(),
        protocols: PROTOCOLS.to_vec(),
        reading: None,
        approved: None,
        waiting: 0,
        review: false,
        edits: None,
        serves_inboxes: None,
    };
    let bytes = info.to_json().to_compact().into_bytes();
    check("info.json", &bytes);
    assert_eq!(Info::decode(&bytes).unwrap(), info);

    // To an allowed device: what there is to decide.
    let deciding = Info { approved: Some(true), waiting: 2, review: true, ..info.clone() };
    let deciding_bytes = deciding.to_json().to_compact().into_bytes();
    check("info-devices.json", &deciding_bytes);
    assert_eq!(Info::decode(&deciding_bytes).unwrap(), deciding);
    assert_eq!(info.folder(Folder::Library).map(|f| f.files), Some(12_345));

    // A folder this reader doesn't know (a later helper's) is left out, not the whole answer.
    let later = String::from_utf8(bytes).unwrap().replace(r#""folder":"library""#, r#""folder":"inbox""#);
    assert_eq!(Info::decode(later.as_bytes()).unwrap().folders, info.folders[..1]);

    // A folder not read through yet, while the helper reads it: both said, and read back.
    let mut reading = info.clone();
    reading.folders[1].ready = false;
    reading.folders[0].problem = Some("part of it couldn't be read: 2019 (permission denied)".into());
    reading.reading = Some(Reading { folder: Folder::Library, listed: 9_000, to_read: 4_000, read: 1_500 });
    let json = reading.to_json().to_compact();
    assert!(json.contains(r#""ready":false"#) && json.contains(r#""toRead":4000"#) && json.contains(r#""problem":"#), "{json}");
    assert_eq!(Info::decode(json.as_bytes()).unwrap(), reading);
}

#[test]
fn data_listing() {
    let page = DataPage {
        entries: vec![
            DataEntry { path: "devices/A1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF.json".into(), size: 812, modified_ns: 1_797_200_000_123_456_789 },
            DataEntry { path: "library.json".into(), size: 431, modified_ns: 1_797_100_000_000_000_000 },
        ],
        next: Some("library.json".into()),
    };
    let bytes = page.to_json().to_compact().into_bytes();
    check("data-page.json", &bytes);
    assert_eq!(DataPage::decode(&bytes).unwrap(), page);
}

#[test]
fn pairing() {
    let key = PairingKey { key_id: "pair-5b1d0c7e9a3f2468".into(), secret: key().secret, expires_at: 1_797_200_600 };
    let bytes = key.to_json().to_compact().into_bytes();
    check("pairing-key.json", &bytes);
    assert_eq!(PairingKey::decode(&bytes).unwrap(), key);
    let library_key = br#"{"expiresAt":1,"keyID":"k-20261214","secret":"00"}"#;
    assert!(PairingKey::decode(library_key).is_err(), "a pairing key's ID starts with pair-");

    let code = PairingCode {
        helper: HELPER.into(),
        name: "Studio Mac".into(),
        connection: Connection {
            addresses: vec!["192.0.2.30:8788".into()],
            bonjour: None,
            fingerprint: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".into(),
            protocols: PROTOCOLS.to_vec(),
            remote: None,
        },
        key,
        others: Vec::new(),
    };
    let text = code.to_text();
    check("pairing-code.txt", text.as_bytes());
    assert_eq!(PairingCode::parse(&text).unwrap(), code);
    // Wrapped across lines in a message, it still reads; cut short or from something else, it doesn't.
    let wrapped: String = text.chars().collect::<Vec<_>>().chunks(40).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join("\n ");
    assert_eq!(PairingCode::parse(&format!("  {wrapped}\n")).unwrap(), code);
    assert!(PairingCode::parse(&text[..text.len() - 3]).is_err());
    assert!(PairingCode::parse("https://example.com").is_err());
    // With the Archive's helper too, each with its own key.
    let archive = PairingCode {
        helper: "b7c1f0de-3a52-4c8e-9d11-0e6f5a7b2c34".into(),
        name: "DiskStation".into(),
        connection: Connection { addresses: vec!["192.0.2.20:8788".into()], ..code.connection.clone() },
        key: PairingKey { key_id: "pair-0a1b2c3d4e5f6071".into(), secret: [7; 32], expires_at: 1_797_200_600 },
        others: Vec::new(),
    };
    let both = PairingCode { others: vec![archive.clone()], ..code.clone() };
    let text_of_both = both.to_text();
    check("pairing-code-others.txt", text_of_both.as_bytes());
    assert_eq!(PairingCode::parse(&text_of_both).unwrap(), both);
    // Read back, each helper is there once, however many times it's named, and none is read from inside another.
    let entry = |code: &PairingCode| PairingCode { others: Vec::new(), ..code.clone() }.to_json();
    let naming = |others: Vec<Json>| {
        let list = Json::Array(others);
        let own = String::from_utf8(entry(&code).to_compact().into_bytes()).unwrap();
        let text = format!("{},\"others\":{}}}", &own[..own.len() - 1], list.to_compact());
        PairingCode::from_json(&Json::parse(text.as_bytes()).unwrap()).unwrap()
    };
    let nested = PairingCode { others: vec![code.clone()], ..archive.clone() };
    assert_eq!(naming(vec![entry(&code), nested.to_json(), entry(&archive)]), both);
    // An entry that can't be read is left out, and so is one past the most a code carries, read or written.
    let library_key = PairingCode { key: PairingKey { key_id: "k-20261214".into(), ..archive.key.clone() }, ..archive.clone() };
    let third = PairingCode { helper: "third".into(), ..archive.clone() };
    assert_eq!(naming(vec![entry(&library_key), entry(&archive), entry(&third)]), both);
    assert_eq!(PairingCode { others: vec![archive.clone(), third], ..code.clone() }.to_text(), text_of_both);
    // A code with as many as it carries, each reached every way, fits a QR code.
    let reached = Connection {
        addresses: vec!["192.0.2.20:8788".into(), "198.51.100.20:8788".into(), "[2001:db8:1234:5678:9abc:def0:1234:5678]:8788".into()],
        bonjour: Some("photoflock-b7c1f0de-3a52-4c8e-9d11-0e6f5a7b2c34._photoflock._tcp.local".into()),
        remote: Some(Remote {
            endpoint: "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(),
            relays: vec!["https://relay-1.photoflock.example/".into(), "https://relay-2.photoflock.example/".into()],
            alpn: REMOTE_ALPN.into(),
        }),
        ..code.connection.clone()
    };
    let largest = |code: &PairingCode| PairingCode { connection: reached.clone(), ..code.clone() };
    let others = (0..PAIRING_CODE_OTHERS).map(|_| largest(&archive)).collect();
    assert!(PairingCode { others, ..largest(&code) }.to_text().len() < 2_331);
    // The enrolment proof under it is the one a library key's would be.
    let request = EnrolRequest::new(&code.connect_key(), NONCE, DEVICE, "Sam's iPhone");
    assert_eq!(request.proof, enrol_proof(&code.key.secret, HELPER, &code.key.key_id, NONCE, DEVICE));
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
                preview: None,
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
                preview: None,
            },
        ],
        next: Some("2024/Summer/clip.mov".into()),
    };
    let bytes = page.to_json().to_compact().into_bytes();
    check("listing-page.json", &bytes);
    assert_eq!(ListingPage::decode(&bytes).unwrap(), page);

    // The photo has a preview 2048 px on its long edge, the video none.
    let mut with = page.clone();
    with.entries[0].preview = Some(2048);
    let bytes = with.to_json().to_compact().into_bytes();
    check("listing-page-previews.json", &bytes);
    assert_eq!(ListingPage::decode(&bytes).unwrap(), with);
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

#[test]
fn previews() {
    let request = PreviewsRequest { digests: vec!["a".repeat(64), "b".repeat(64), "c".repeat(64)] };
    let bytes = request.to_json().to_compact().into_bytes();
    check("previews-request.json", &bytes);
    assert_eq!(PreviewsRequest::decode(&bytes).unwrap(), request);
    let too_many = PreviewsRequest { digests: vec!["a".repeat(64); PreviewsRequest::MAX + 1] };
    assert!(PreviewsRequest::decode(&too_many.to_json().to_compact().into_bytes()).is_err());

    // A made preview of a photo turned 90°, the NAS's own of another, and none for the third.
    let answer = vec![
        (
            PreviewHeader {
                sha256: "a".repeat(64),
                preview: Some(PreviewFacts {
                    width: 1536,
                    height: 2048,
                    original_width: Some(3024),
                    original_height: Some(4032),
                    source: PreviewSource::Generated,
                }),
            },
            Some(vec![0xff, 0xd8, 0xff, 0xd9]),
        ),
        (
            PreviewHeader {
                sha256: "b".repeat(64),
                preview: Some(PreviewFacts { width: 1280, height: 853, original_width: None, original_height: None, source: PreviewSource::Nas }),
            },
            Some(vec![0xff, 0xd8, 0x00, 0xff, 0xd9]),
        ),
        (PreviewHeader { sha256: "c".repeat(64), preview: None }, None),
    ];
    let header = answer[0].0.to_json().to_compact().into_bytes();
    check("preview-header.json", &header);
    check("preview-header-missing.json", &answer[2].0.to_json().to_compact().into_bytes());
    let bytes = encode_previews(&answer);
    check("previews-response.bin", &bytes);
    assert_eq!(decode_previews(&bytes).unwrap(), answer);
    // An answer cut after a header, or whose header and item disagree, doesn't read.
    assert!(decode_previews(&frame::encode(&[Some(header.clone())])).is_err());
    assert!(decode_previews(&frame::encode(&[Some(header), None])).is_err());
}

/// A message from a writer that predates `protocols` names one protocol. A `protocols` list wins over the single field,
/// which a newer writer sets to its oldest for readers that know only it.
#[test]
fn messages_without_a_protocol_list() {
    let hello = br#"{"autoConnect":true,"helper":"h","name":"n","nonce":"x","protocol":1,"version":"0.1.0"}"#;
    assert_eq!(Hello::decode(hello).unwrap().protocols, vec![1]);
    let connection = br#"{"addresses":[],"fingerprint":"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08","protocol":1}"#;
    let json = flock_format::json::Json::parse(connection).unwrap();
    assert_eq!(Connection::from_json(&json).unwrap().protocols, vec![1]);

    let ranged = br#"{"autoConnect":true,"helper":"h","name":"n","nonce":"x","protocol":2,"protocols":[3,2,3],"version":"0.1.0"}"#;
    assert_eq!(Hello::decode(ranged).unwrap().protocols, vec![2, 3], "sorted, without repeats");
    let encoded = Hello { protocols: vec![2, 3], ..Hello::decode(ranged).unwrap() }.to_json().to_compact();
    assert!(encoded.contains(r#""protocol":2,"protocols":[2,3]"#), "{encoded}");
}

/// Several Inboxes, each its own folder; a reader that knows none of them, or one it can't name, skips it.
#[test]
fn inboxes_are_told_apart_by_their_ids() {
    let place = InboxPlace { provider: "Dropbox".into(), path: "Camera Uploads".into() };
    let inbox = |id: &str, place, unread, problem: Option<&str>| ServedFolder {
        folder: Folder::Inbox,
        files: 3,
        generation: 7,
        ready: true,
        problem: problem.map(String::from),
        inbox: Some(ServedInbox { id: id.into(), place, unread }),
    };
    let folders = vec![inbox("folder-0123456789abcdef", Some(place), 2, None), inbox("folder-fedcba9876543210", None, 0, Some("it's gone"))];
    let json = format!(
        r#"{{"folders":[{}],"helper":"h","name":"NAS","version":"0.18.0","device":"d","protocol":1,"protocols":[1],"servesInboxes":true}}"#,
        folders
            .iter()
            .map(|f| f.to_json().to_compact())
            .chain([r#"{"folder":"inbox","files":1,"generation":1}"#.to_string()])
            .chain(["", "a/b", "../x", "a:b", "é"].map(|id| format!(r#"{{"folder":"inbox","files":1,"generation":1,"inbox":{{"id":"{id}"}}}}"#)))
            .collect::<Vec<_>>()
            .join(",")
    );
    let info = Info::decode(json.as_bytes()).unwrap();
    assert_eq!(info.folders, folders);
    assert_eq!(info.serves_inboxes, Some(true));
    assert_eq!(info.inboxes().map(|(_, inbox)| inbox.id.as_str()).collect::<Vec<_>>(), ["folder-0123456789abcdef", "folder-fedcba9876543210"]);
}
