//! Connecting devices: the enrolment key's schedule (made, published, rotated daily, the key before accepted for a
//! grace period), and the API end to end over TLS pinned to the published fingerprint, as the apps use it.

use flock_format::envelope::Envelope;
use flock_format::hashes::sha256_hex;
use flock_format::json::Json;
use flock_protocol::*;
use flock_store::{Clock, LocalStore, Store};
use photoflock_server::config::{Config, LibraryPhotos, LibrarySource};
use photoflock_server::keys::Keys;
use photoflock_server::Helper;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

mod common;

const HELPER: &str = "6f1c2a4e-0d2b-4c39-9a51-3f7d0e8b1c22";
const DEVICE: &str = "A1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF";
const DAY: i64 = 86_400;
const NOW: i64 = 1_800_000_000;

/// The path of one of the Archive's routes.
fn archive(route: paths::FolderRoute) -> String {
    paths::folder(Folder::Archive, route)
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn temp(name: &str) -> Temp {
    let path = std::env::temp_dir().join(format!("photoflock-server-connect-{name}-{}-{}", std::process::id(), NOW));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(path.join("library/.photoflock")).unwrap();
    std::fs::create_dir_all(path.join("data")).unwrap();
    std::fs::create_dir_all(path.join("photos")).unwrap();
    Temp(path)
}

struct Fixture {
    _temp: Temp,
    data: PathBuf,
    store: Arc<dyn Store>,
    time: Arc<AtomicI64>,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let temp = temp(name);
        let store: Arc<dyn Store> = Arc::new(LocalStore::open(&temp.0.join("library/.photoflock")).unwrap());
        Fixture { data: temp.0.join("data"), _temp: temp, store, time: Arc::new(AtomicI64::new(NOW)) }
    }
    fn clock(&self) -> Clock {
        let time = self.time.clone();
        Arc::new(move || time.load(Ordering::SeqCst))
    }
    fn keys(&self, auto: bool) -> Keys {
        Keys::open(HELPER, self.store.clone(), &self.data, auto, DAY, 3600, self.clock()).unwrap()
    }
    fn published(&self) -> Option<ConnectKey> {
        self.store.data(&connect_path(HELPER)).unwrap().map(|d| ConnectKey::decode(&d).unwrap())
    }
    fn advance(&self, seconds: i64) {
        self.time.fetch_add(seconds, Ordering::SeqCst);
    }
}

#[test]
fn the_key_is_made_published_and_kept_private_in_data() {
    let f = Fixture::new("made");
    let keys = f.keys(true);
    assert_eq!(keys.tick().unwrap(), Some("made a connection key"));
    let published = f.published().unwrap();
    assert_eq!(published.helper, HELPER);
    assert_eq!(keys.secret(&published.key_id), Some(published.secret));
    assert_eq!(keys.tick().unwrap(), None, "nothing to do until it's due");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(f.data.join("connect-keys.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // A restart keeps the key: devices that haven't synced since aren't turned away.
    let reopened = f.keys(true);
    assert_eq!(reopened.tick().unwrap(), None);
    assert_eq!(reopened.secret(&published.key_id), Some(published.secret));
    // The status page's view of it names no secret.
    let state = format!("{:?}", keys.state());
    assert!(!state.contains(&flock_format::hashes::hex(&published.secret)));
}

#[test]
fn a_daily_rotation_keeps_the_key_before_for_the_grace_period() {
    let f = Fixture::new("rotate");
    let keys = f.keys(true);
    keys.tick().unwrap();
    let first = f.published().unwrap();
    f.advance(DAY - 1);
    assert_eq!(keys.tick().unwrap(), None);
    f.advance(1);
    assert_eq!(keys.tick().unwrap(), Some("rotated the connection key"));
    let second = f.published().unwrap();
    assert_ne!(first.key_id, second.key_id);
    assert_ne!(first.secret, second.secret);
    assert_eq!(Envelope::decode(&f.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap().revision, 2);
    // A device whose copy of connect.json is a sync behind still enrols, for the grace period.
    assert_eq!(keys.secret(&first.key_id), Some(first.secret));
    assert_eq!(keys.secret(&second.key_id), Some(second.secret));
    assert_eq!(keys.state().previous_accepted_until, Some(NOW + DAY + 3600));
    // The grace survives a restart.
    let reopened = f.keys(true);
    assert_eq!(reopened.secret(&first.key_id), Some(first.secret));
    f.advance(3599);
    assert!(keys.secret(&first.key_id).is_some());
    f.advance(1);
    assert!(keys.secret(&first.key_id).is_none(), "the grace is over");
    assert!(keys.secret(&second.key_id).is_some());
    keys.tick().unwrap();
    assert_eq!(keys.state().previous_accepted_until, None);
}

#[cfg(unix)]
#[test]
fn the_grace_starts_when_the_new_key_reaches_the_library() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new("unpublished");
    let keys = f.keys(true);
    keys.tick().unwrap();
    let first = f.published().unwrap();
    // The library's folder turns unwritable: rotations can't be published.
    let folder = f._temp.0.join("library/.photoflock").join(connect_path(HELPER)).parent().unwrap().to_path_buf();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
    f.advance(DAY);
    assert!(keys.tick().is_err());
    // The library still holds the first key, so it stays accepted, with no end yet, however long that lasts.
    f.advance(DAY);
    assert!(keys.tick().is_err());
    assert_eq!(keys.secret(&first.key_id), Some(first.secret));
    assert_eq!(keys.state().previous_accepted_until, None);
    assert!(!keys.state().published);
    // A restart in between changes nothing.
    assert_eq!(f.keys(true).secret(&first.key_id), Some(first.secret));
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    f.advance(600);
    assert_eq!(keys.tick().unwrap(), Some("published connect.json"));
    let current = f.published().unwrap();
    assert_ne!(current.key_id, first.key_id);
    // Now the grace runs, from the publication.
    assert_eq!(keys.state().previous_accepted_until, Some(NOW + 2 * DAY + 600 + 3600));
    assert!(keys.state().published);
    f.advance(3599);
    assert!(keys.secret(&first.key_id).is_some());
    f.advance(1);
    assert!(keys.secret(&first.key_id).is_none());
}

#[test]
fn rotating_now_accepts_the_old_key_no_longer() {
    let f = Fixture::new("now");
    let keys = f.keys(true);
    keys.tick().unwrap();
    let first = f.published().unwrap();
    keys.rotate_now().unwrap();
    assert!(keys.secret(&first.key_id).is_none());
    let second = f.published().unwrap();
    assert_eq!(keys.secret(&second.key_id), Some(second.secret));
}

#[test]
fn a_connect_file_that_went_missing_or_changed_is_published_again() {
    let f = Fixture::new("republish");
    let keys = f.keys(true);
    keys.tick().unwrap();
    let key = f.published().unwrap();
    f.store.remove(&connect_path(HELPER)).unwrap();
    assert_eq!(keys.tick().unwrap(), Some("published connect.json"));
    assert_eq!(f.published().unwrap(), key);
    // Something else written there (a sync conflict's copy, say) is replaced with the current key.
    let wrong = ConnectKey { secret: [9; 32], ..key.clone() };
    f.store.write(&connect_path(HELPER), &wrong.to_envelope(7).encode()).unwrap();
    keys.tick().unwrap();
    assert_eq!(f.published().unwrap(), key);
}

#[test]
fn with_automatic_connection_off_the_key_is_withdrawn() {
    let f = Fixture::new("off");
    let on = f.keys(true);
    on.tick().unwrap();
    let key = f.published().unwrap();
    let off = f.keys(false);
    assert!(!f.data.join("connect-keys.json").exists(), "the kept key is gone too");
    assert_eq!(off.tick().unwrap(), Some("automatic connection is off: removed connect.json"));
    assert!(f.published().is_none());
    assert!(off.secret(&key.key_id).is_none());
    assert!(off.rotate_now().is_err());
}

// ---- The API over TLS ----

/// Accepts exactly the certificate with this SHA-256, as the apps do.
#[derive(Debug)]
struct Pinned(String);

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if sha256_hex(end_entity) == self.0 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the pinned certificate".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

#[allow(deprecated)]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

struct Client {
    address: std::net::SocketAddr,
    config: Arc<rustls::ClientConfig>,
}

struct Answer {
    code: u16,
    headers: String,
    body: Vec<u8>,
}

impl Client {
    fn new(address: std::net::SocketAddr, fingerprint: &str) -> Client {
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(fingerprint.into())))
            .with_no_client_auth();
        Client { address, config: Arc::new(config) }
    }

    fn send(&self, method: &str, target: &str, token: Option<&str>, extra: &str, body: &[u8]) -> std::io::Result<Answer> {
        let socket = std::net::TcpStream::connect(self.address)?;
        socket.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        let connection =
            rustls::ClientConnection::new(self.config.clone(), "photoflock-helper".try_into().unwrap()).map_err(std::io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(connection, socket);
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        let head = format!("{method} {target} HTTP/1.1\r\nHost: helper\r\nConnection: close\r\n{auth}{extra}Content-Length: {}\r\n\r\n", body.len());
        tls.write_all(head.as_bytes())?;
        tls.write_all(body)?;
        tls.flush()?;
        let mut all = Vec::new();
        // The helper ends a closed connection without close_notify; what arrived before counts.
        let _ = tls.read_to_end(&mut all);
        let split = all.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| std::io::Error::other("no head"))?;
        let headers = String::from_utf8_lossy(&all[..split]).to_string();
        let code = headers[9..12].parse().unwrap();
        Ok(Answer { code, headers, body: all[split + 4..].to_vec() })
    }

    fn get(&self, target: &str, token: Option<&str>) -> Answer {
        self.send("GET", target, token, "", b"").unwrap()
    }
    fn post(&self, target: &str, token: Option<&str>, json: &Json) -> Answer {
        self.send("POST", target, token, "Content-Type: application/json\r\n", json.to_compact().as_bytes()).unwrap()
    }
}

fn jpeg(w: u16, h: u16) -> Vec<u8> {
    let pixels: Vec<u8> = (0..w as usize * h as usize).flat_map(|i| [(i % 200) as u8, 90, 30]).collect();
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
    out
}

fn helper(root: &Path) -> Helper {
    helper_with(root, photoflock_server::previews::Mode::Off)
}

fn helper_with(root: &Path, previews: photoflock_server::previews::Mode) -> Helper {
    Helper::open(config_with(root, previews)).unwrap()
}

fn config_with(root: &Path, previews: photoflock_server::previews::Mode) -> Config {
    Config {
        photos: Some(root.join("photos")),
        library: root.join("library/.photoflock"),
        data: root.join("data"),
        name: "DiskStation".into(),
        device_kind: flock_format::library::HelperKind::Nas,
        interval: None,
        now: None,
        device_id: Some(HELPER.into()),
        default_time_zone: "UTC".into(),
        status: None,
        status_hosts: vec![],
        api: None,
        addresses: vec!["192.168.1.20:8788".into()],
        auto_connect: true,
        key_rotation: DAY,
        key_grace: 3600,
        bonjour: false,
        thumbnails: true,
        previews,
        library_source: LibrarySource::Folder,
        dropbox_app_key: "test-app".into(),
        dropbox_library: None,
        dropbox_endpoints: Default::default(),
        remote: None,
        library_photos: None,
        library_photos_setting: LibraryPhotos::Off,
        other_folders: vec![],
        watch_inbox: false,
        dropbox_read_bytes: 0,
    }
}

fn enrol(client: &Client, key: &ConnectKey, device: &str) -> Answer {
    let hello = Hello::decode(&client.get(paths::HELLO, None).body).unwrap();
    client.post(paths::ENROL, None, &EnrolRequest::new(key, &hello.nonce, device, "Sam's iPhone").to_json())
}

fn code(answer: &Answer) -> ErrorCode {
    ApiError::decode(&answer.body).unwrap_or_else(|_| panic!("{} {}", answer.code, String::from_utf8_lossy(&answer.body))).code
}

#[test]
fn a_device_that_reads_the_library_enrols_and_reads_the_archive_and_nothing_else() {
    let temp = temp("api");
    let photos = temp.0.join("photos");
    std::fs::create_dir_all(photos.join("2024/Summer")).unwrap();
    let big = jpeg(1200, 800);
    std::fs::write(photos.join("2024/Summer/IMG 1+2.jpg"), &big).unwrap();
    std::fs::write(photos.join("2024/clip.mov"), vec![7u8; 5000]).unwrap();
    std::fs::write(photos.join("notes.txt"), b"not a photo").unwrap();
    std::fs::write(temp.0.join("secret.jpg"), jpeg(10, 10)).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(temp.0.join("secret.jpg"), photos.join("link.jpg")).unwrap();
    // Windows makes links only with Developer Mode or an administrator's rights.
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(temp.0.join("secret.jpg"), photos.join("link.jpg")).is_err() {
        return;
    }

    let mut helper = helper(&temp.0);
    let report = helper.pass().unwrap();
    assert_eq!(report.files, 2);
    assert_eq!(report.thumbnails.as_ref().map(|t| (t.made, t.missing)), Some((1, 1)));
    let owner = Arc::new(photoflock_server::owner::Owner::open(&temp.0.join("data/owner.sqlite"), helper.clock(), |_| {}).unwrap());
    let console = photoflock_server::api::Console { owner: owner.clone(), port: 8787 };
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), Some(console), |_| {}).unwrap();

    // What a device learns from the library: where, which certificate, and the key.
    let device_file = Envelope::decode(&helper.store.data(&format!("devices/{HELPER}.json")).unwrap().unwrap()).unwrap();
    let connection = Connection::from_device(&device_file).unwrap();
    assert_eq!(connection.addresses, vec!["192.168.1.20:8788".to_string()]);
    assert_eq!(connection.fingerprint, running.fingerprint);
    let key = ConnectKey::decode(&helper.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap();
    assert!(!device_file.encode().windows(64).any(|w| w == flock_format::hashes::hex(&key.secret).as_bytes()), "no secret in the device file");

    // A client pinned to another certificate never gets as far as HTTP.
    let impostor = Client::new(running.address, &"0".repeat(64));
    assert!(impostor.send("GET", paths::HELLO, None, "", b"").is_err());

    let client = Client::new(running.address, &connection.fingerprint);
    // Nothing but hello and enrolment without a token.
    for target in [paths::INFO.to_string(), archive(paths::FolderRoute::Listing), "/v1/archive/original?path=2024/clip.mov".to_string()] {
        let answer = client.get(&target, None);
        assert_eq!((answer.code, code(&answer)), (401, ErrorCode::Token), "{target}");
    }
    assert_eq!(client.get(&format!("{}?path=2024/clip.mov", archive(paths::FolderRoute::Original)), Some(&"f".repeat(64))).code, 401);

    // Enrolment: wrong proofs, reused and unknown nonces and unknown keys are refused, each with its own code.
    let hello = Hello::decode(&client.get(paths::HELLO, None).body).unwrap();
    assert_eq!((hello.helper.as_str(), hello.protocols.as_slice(), hello.auto_connect), (HELPER, PROTOCOLS, true));
    let mut wrong = EnrolRequest::new(&key, &hello.nonce, DEVICE, "Phone");
    wrong.proof = "0".repeat(64);
    assert_eq!(code(&client.post(paths::ENROL, None, &wrong.to_json())), ErrorCode::Proof);
    let reused = EnrolRequest::new(&key, &hello.nonce, DEVICE, "Phone");
    assert_eq!(code(&client.post(paths::ENROL, None, &reused.to_json())), ErrorCode::Nonce, "a nonce is good for one try");
    let stale = ConnectKey { key_id: "rotated-away".into(), ..key.clone() };
    assert_eq!(code(&enrol(&client, &stale, DEVICE)), ErrorCode::StaleKey);
    let guessed = ConnectKey { secret: [1; 32], ..key.clone() };
    assert_eq!(code(&enrol(&client, &guessed, DEVICE)), ErrorCode::Proof);

    let answer = enrol(&client, &key, DEVICE);
    assert_eq!(answer.code, 200, "{}", String::from_utf8_lossy(&answer.body));
    let token = Enrolled::decode(&answer.body).unwrap().token;
    assert!(!std::fs::read(temp.0.join("data/access.sqlite")).unwrap().windows(64).any(|w| w == token.as_bytes()), "kept hashed only");

    let info = Info::decode(&client.get(paths::INFO, Some(&token)).body).unwrap();
    assert_eq!((info.folder(Folder::Archive).unwrap().files, info.device.as_str(), info.name.as_str()), (2, DEVICE, "DiskStation"));

    // A link that opens the status page signed in, for an enrolled device only; its ticket works once.
    assert_eq!(client.post(paths::CONSOLE, None, &Json::parse(b"{}").unwrap()).code, 401);
    let link = ConsoleLink::decode(&client.post(paths::CONSOLE, Some(&token), &Json::parse(b"{}").unwrap()).body).unwrap();
    assert_eq!(link.port, 8787);
    let ticket = link.path.strip_prefix("/#signin=").unwrap();
    let session = owner.ticket_sign_in(ticket).unwrap().unwrap();
    assert!(owner.session(&session) && owner.ticket_sign_in(ticket).is_none());

    // The listing, in pages.
    let first = ListingPage::decode(&client.get(&format!("{}?limit=1", archive(paths::FolderRoute::Listing)), Some(&token)).body).unwrap();
    assert_eq!(first.entries.len(), 1);
    assert_eq!(first.entries[0].path, "2024/Summer/IMG 1+2.jpg");
    assert_eq!((first.entries[0].width, first.entries[0].kind), (Some(1200), FileKind::Image));
    assert_eq!(first.entries[0].sha256, sha256_hex(&big));
    let next = first.next.clone().unwrap();
    let second =
        ListingPage::decode(&client.get(&format!("{}?limit=1&after={}", archive(paths::FolderRoute::Listing), encode(&next)), Some(&token)).body)
            .unwrap();
    assert_eq!(second.entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["2024/clip.mov"]);
    assert_eq!(second.next, None);
    assert_eq!(second.generation, first.generation);
    assert!(first.generation > 0);

    // Thumbnails by content: one for the photo, none for the video (no Synology thumbnail), nothing for junk.
    let asked = ThumbnailsRequest { digests: vec![sha256_hex(&big), second.entries[0].sha256.clone(), "c".repeat(64)] };
    let answer = client.post(paths::THUMBNAILS, Some(&token), &asked.to_json());
    let items = frame::decode(&answer.body).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(flock_media::thumbnail::jpeg_size(items[0].as_ref().unwrap()), Some((384, 256)));
    assert_eq!((items[1].is_none(), items[2].is_none()), (true, true));
    assert_eq!(client.post(paths::THUMBNAILS, Some(&token), &Json::parse(br#"{"digests":["../x"]}"#).unwrap()).code, 400);
    // Previews are off on this helper: the listing says nothing of them, and every one asked for is missing.
    assert_eq!(first.entries[0].preview, None);
    let asked = PreviewsRequest { digests: vec![sha256_hex(&big)] };
    let answer = client.post(paths::PREVIEWS, Some(&token), &asked.to_json());
    assert_eq!(answer.code, 200);
    assert_eq!(decode_previews(&answer.body).unwrap(), vec![(PreviewHeader { sha256: sha256_hex(&big), preview: None }, None)]);

    // Originals, whole and in ranges.
    let target = format!("{}?path={}", archive(paths::FolderRoute::Original), encode("2024/Summer/IMG 1+2.jpg"));
    let whole = client.get(&target, Some(&token));
    assert_eq!((whole.code, whole.body == big), (200, true));
    assert!(whole.headers.contains("Content-Type: image/jpeg"));
    let part = client.send("GET", &target, Some(&token), "Range: bytes=10-19\r\n", b"").unwrap();
    assert_eq!((part.code, part.body.as_slice()), (206, &big[10..20]));
    assert!(part.headers.contains(&format!("Content-Range: bytes 10-19/{}", big.len())));
    let tail = client.send("GET", &target, Some(&token), "Range: bytes=-5\r\n", b"").unwrap();
    assert_eq!(tail.body.as_slice(), &big[big.len() - 5..]);
    assert_eq!(client.send("GET", &target, Some(&token), "Range: bytes=999999999-\r\n", b"").unwrap().code, 416);
    // The entity tag is the content's digest, and a range is honoured only against it.
    let tag = format!("\"{}\"", sha256_hex(&big));
    assert!(whole.headers.contains(&format!("ETag: {tag}")), "{}", whole.headers);
    let resumed = client.send("GET", &target, Some(&token), &format!("Range: bytes=10-19\r\nIf-Range: {tag}\r\n"), b"").unwrap();
    assert_eq!((resumed.code, resumed.body.as_slice()), (206, &big[10..20]));
    let other = client.send("GET", &target, Some(&token), &format!("Range: bytes=10-19\r\nIf-Range: \"{}\"\r\n", "0".repeat(64)), b"").unwrap();
    assert_eq!((other.code, other.body == big), (200, true), "another version's range gets the whole file");
    // A JPEG has no preview to give: the original is it.
    assert_eq!(client.get(&format!("{}?path={}", archive(paths::FolderRoute::Preview), encode("2024/Summer/IMG 1+2.jpg")), Some(&token)).code, 404);

    // Only what the catalog lists: no other file, no link out, nothing outside the folder.
    for path in ["notes.txt", "link.jpg", "../secret.jpg", "2024/../2024/clip.mov", "/etc/passwd", "../data/access.sqlite", "2024", ""] {
        let answer = client.get(&format!("{}?path={}", archive(paths::FolderRoute::Original), encode(path)), Some(&token));
        assert_eq!(answer.code, 404, "{path}");
    }
    for (method, target) in [("DELETE", "/v1/original?path=2024/clip.mov"), ("PUT", "/v1/listing"), ("GET", "/v1/../data")] {
        assert_eq!(client.send(method, target, Some(&token), "", b"").unwrap().code, 404, "{method} {target}");
    }

    // Revoked: the token stops working at once, and the device can't enrol again until it's allowed.
    assert!(running.access.revoke(DEVICE).unwrap());
    assert_eq!(client.get(paths::INFO, Some(&token)).code, 401);
    assert_eq!(code(&enrol(&client, &key, DEVICE)), ErrorCode::Revoked);
    assert!(running.access.forget(DEVICE).unwrap());
    assert_eq!(enrol(&client, &key, DEVICE).code, 200);

    // Enrolling again replaces the device's token.
    let again = Enrolled::decode(&enrol(&client, &key, DEVICE).body).unwrap().token;
    assert_eq!(client.get(paths::INFO, Some(&again)).code, 200);

    // Nothing the API did wrote among the photos.
    let mut names: Vec<String> = walk(&photos);
    names.sort();
    assert_eq!(names, vec!["2024/Summer/IMG 1+2.jpg", "2024/clip.mov", "link.jpg", "notes.txt"]);
}

/// Percent-encodes everything but unreserved characters and `/`, as the apps encode a path.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn walk(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root).unwrap().flatten() {
        let name = entry.file_name().into_string().unwrap();
        if entry.file_type().unwrap().is_dir() {
            found.extend(walk(&entry.path()).into_iter().map(|n| format!("{name}/{n}")));
        } else {
            found.push(name);
        }
    }
    found
}

#[test]
fn previews_are_listed_and_served_by_content_to_enrolled_devices() {
    let temp = temp("previews");
    let photos = temp.0.join("photos");
    let big = jpeg(2400, 1600);
    std::fs::write(photos.join("big.jpg"), &big).unwrap();
    std::fs::write(photos.join("clip.mov"), vec![7u8; 5000]).unwrap();
    let mut helper = helper_with(&temp.0, photoflock_server::previews::Mode::Generate { edge: 2048, limit: None });
    let report = helper.pass().unwrap();
    let made = report.previews.unwrap();
    assert_eq!((made.made, made.nas, made.missing), (1, 0, 1));
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let client = Client::new(running.address, &running.fingerprint);
    // Only for a device holding a token.
    let asked = PreviewsRequest { digests: vec![sha256_hex(&big), sha256_hex(&vec![7u8; 5000]), "c".repeat(64)] };
    let answer = client.post(paths::PREVIEWS, None, &asked.to_json());
    assert_eq!((answer.code, code(&answer)), (401, ErrorCode::Token));
    let key = ConnectKey::decode(&helper.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap();
    let token = Enrolled::decode(&enrol(&client, &key, DEVICE).body).unwrap().token;

    // The listing says which photos have one, and its long edge.
    let page = ListingPage::decode(&client.get(&archive(paths::FolderRoute::Listing), Some(&token)).body).unwrap();
    let edges: Vec<(&str, Option<u32>)> = page.entries.iter().map(|e| (e.path.as_str(), e.preview)).collect();
    assert_eq!(edges, vec![("big.jpg", Some(2048)), ("clip.mov", None)]);

    // A header and a JPEG for each digest, in order: the photo's with its size and the original's, none for the rest.
    let answer = client.post(paths::PREVIEWS, Some(&token), &asked.to_json());
    assert_eq!(answer.code, 200);
    let previews = decode_previews(&answer.body).unwrap();
    assert_eq!(previews.len(), 3);
    let (header, jpeg) = &previews[0];
    assert_eq!(header.sha256, sha256_hex(&big));
    assert_eq!(
        header.preview,
        Some(PreviewFacts { width: 2048, height: 1365, original_width: Some(2400), original_height: Some(1600), source: PreviewSource::Generated })
    );
    assert_eq!(flock_media::thumbnail::jpeg_size(jpeg.as_ref().unwrap()), Some((2048, 1365)));
    for (header, jpeg) in &previews[1..] {
        assert_eq!((header.preview, jpeg.is_none()), (None, true), "{}", header.sha256);
    }
    let too_many = PreviewsRequest { digests: vec!["a".repeat(64); PreviewsRequest::MAX + 1] };
    assert_eq!(code(&client.post(paths::PREVIEWS, Some(&token), &too_many.to_json())), ErrorCode::BadRequest);
    // Nothing was written among the photos: the previews are in /data.
    let mut names = walk(&photos);
    names.sort();
    assert_eq!(names, vec!["big.jpg", "clip.mov"]);
    assert!(walk(&temp.0.join("data/previews")).iter().any(|n| n.ends_with(&format!("{}.jpg", sha256_hex(&big)))));
}

#[test]
fn a_row_that_does_not_read_at_a_page_boundary_neither_ends_the_listing_nor_repeats() {
    let temp = temp("boundary");
    let photos = temp.0.join("photos");
    std::fs::create_dir_all(&photos).unwrap();
    for (i, name) in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"].into_iter().enumerate() {
        std::fs::write(photos.join(name), jpeg(20 + i as u16, 10)).unwrap();
    }
    let mut helper = helper(&temp.0);
    helper.pass().unwrap();
    // b.jpg's row is one this build can't read (it'd be read again at the next pass).
    let db = rusqlite::Connection::open(temp.0.join("data/catalog.sqlite")).unwrap();
    assert_eq!(db.execute("UPDATE files SET facts='not json' WHERE path='b.jpg'", []).unwrap(), 1);
    drop(db);
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let client = Client::new(running.address, &running.fingerprint);
    let key = ConnectKey::decode(&helper.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap();
    let token = Enrolled::decode(&enrol(&client, &key, DEVICE).body).unwrap().token;
    let (mut listed, mut pages, mut after) = (Vec::new(), 0, String::new());
    loop {
        let page = ListingPage::decode(
            &client.get(&format!("{}?limit=2&after={}", archive(paths::FolderRoute::Listing), encode(&after)), Some(&token)).body,
        )
        .unwrap();
        pages += 1;
        listed.extend(page.entries.into_iter().map(|e| e.path));
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(listed, vec!["a.jpg", "c.jpg", "d.jpg"]);
    assert_eq!(pages, 2);
}

#[test]
fn a_device_away_from_home_reaches_the_same_api_over_iroh_with_the_same_token_checks() {
    use common::remote_client::exchange;
    use iroh::endpoint::presets;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    use photoflock_server::remote::RemoteConfig;

    let temp = temp("remote");
    let big = jpeg(600, 400);
    std::fs::write(temp.0.join("photos/a.jpg"), &big).unwrap();
    let mut helper = helper(&temp.0);
    // No relay: the test dials the helper's address on this machine directly.
    helper.config.remote = Some(RemoteConfig { relays: vec![], port: 0, portmap: false });
    helper.pass().unwrap();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let started = running.remote.as_ref().expect("remote access started");

    // The device file says how to reach it, beside the LAN addresses; nothing else is needed.
    let device_file = Envelope::decode(&helper.store.data(&format!("devices/{HELPER}.json")).unwrap().unwrap()).unwrap();
    let remote = Connection::from_device(&device_file).unwrap().remote.expect("connection.remote");
    assert_eq!((remote.endpoint.as_str(), remote.alpn.as_str()), (started.id.as_str(), REMOTE_ALPN));
    assert!(remote.relays.is_empty());
    // The key is kept, so the endpoint ID stays the same across restarts.
    let kept = photoflock_server::remote::secret_key(&temp.0.join("data")).unwrap();
    assert_eq!(kept.public().to_string(), remote.endpoint);

    let port = started.endpoint.bound_sockets().into_iter().find(|a| a.is_ipv4()).unwrap().port();
    let key = ConnectKey::decode(&helper.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap();
    let (address, fingerprint) = (running.address, running.fingerprint.clone());
    let enrol_at_home = {
        let fingerprint = fingerprint.clone();
        move |key: &ConnectKey| enrol(&Client::new(address, &fingerprint), key, DEVICE)
    };
    let pairing_at_home = move |token: &str| {
        PairingKey::decode(&Client::new(address, &fingerprint).post(paths::PAIRING, Some(token), &Json::parse(b"{}").unwrap()).body).unwrap()
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let device = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap();
        let address =
            EndpointAddr::from_parts(remote.endpoint.parse().unwrap(), [TransportAddr::Ip(std::net::SocketAddr::from(([127, 0, 0, 1], port)))]);
        let connection = device.connect(address.clone(), REMOTE_ALPN.as_bytes()).await.unwrap();
        // End to end, the handshake is the post-quantum hybrid (and authenticated by the helper's Ed25519 key).
        assert_eq!(flock_remote::key_exchange(&connection).as_deref(), Some("X25519MLKEM768"));
        let get = |target: String, token: Option<String>| {
            let connection = connection.clone();
            async move { exchange(&connection, "GET", &target, token.as_deref(), b"", 1 << 22).await.unwrap() }
        };

        // Nothing but hello and enrolment without a token, as over HTTPS.
        let refused = get(paths::INFO.into(), None).await;
        assert_eq!(refused.code, 401);
        assert_eq!(get(paths::INFO.into(), Some("f".repeat(64))).await.code, 401);

        // Enrolment with the library's key is for the home network: away, a device needs the token it got there,
        // which then works on as many streams as the device opens.
        let hello = Hello::decode(&get(paths::HELLO.into(), None).await.body).unwrap();
        let enrol = EnrolRequest::new(&key, &hello.nonce, DEVICE, "Phone, away").to_json().to_compact();
        let refused = exchange(&connection, "POST", paths::ENROL, None, enrol.as_bytes(), 1 << 16).await.unwrap();
        assert_eq!(refused.code, 400, "{}", String::from_utf8_lossy(&refused.body));
        let at_home = tokio::task::spawn_blocking({
            let key = key.clone();
            move || enrol_at_home(&key)
        })
        .await
        .unwrap();
        assert_eq!(at_home.code, 200, "{}", String::from_utf8_lossy(&at_home.body));
        let token = Enrolled::decode(&at_home.body).unwrap().token;
        let info = Info::decode(&get(paths::INFO.into(), Some(token.clone())).await.body).unwrap();
        assert_eq!((info.folder(Folder::Archive).unwrap().files, info.device.as_str()), (1, DEVICE));
        // Two at once, on streams of their own.
        let together = tokio::join!(
            get(format!("{}?path=a.jpg", archive(paths::FolderRoute::Original)), Some(token.clone())),
            get(archive(paths::FolderRoute::Listing), Some(token.clone()))
        );
        assert_eq!((together.0.code, together.0.body == big), (200, true));
        let listing = ListingPage::decode(&together.1.body).unwrap();
        assert_eq!(listing.entries[0].sha256, sha256_hex(&big));
        let asked = ThumbnailsRequest { digests: vec![sha256_hex(&big)] }.to_json().to_compact();
        let thumbnails = exchange(&connection, "POST", paths::THUMBNAILS, Some(&token), asked.as_bytes(), 1 << 22).await.unwrap();
        assert!(frame::decode(&thumbnails.body).unwrap()[0].is_some());

        // A pairing key is asked for at home only, even with a token; it enrols another device from away, once.
        let refused = exchange(&connection, "POST", paths::PAIRING, Some(&token), b"{}", 1 << 16).await.unwrap();
        assert_eq!(refused.code, 400, "{}", String::from_utf8_lossy(&refused.body));
        let pairing = tokio::task::spawn_blocking({
            let token = token.clone();
            move || pairing_at_home(&token)
        })
        .await
        .unwrap();
        let paired = PairingCode {
            helper: HELPER.into(),
            name: "DiskStation".into(),
            connection: Connection::from_device(&device_file).unwrap(),
            key: pairing,
        };
        let enrol_away = |nonce: &str| {
            EnrolRequest::new(&paired.connect_key(), nonce, "B1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF", "Paired phone").to_json().to_compact()
        };
        let hello = Hello::decode(&get(paths::HELLO.into(), None).await.body).unwrap();
        let enrolled = exchange(&connection, "POST", paths::ENROL, None, enrol_away(&hello.nonce).as_bytes(), 1 << 16).await.unwrap();
        assert_eq!(enrolled.code, 200, "{}", String::from_utf8_lossy(&enrolled.body));
        let hello = Hello::decode(&get(paths::HELLO.into(), None).await.body).unwrap();
        let again = exchange(&connection, "POST", paths::ENROL, None, enrol_away(&hello.nonce).as_bytes(), 1 << 16).await.unwrap();
        assert_eq!(ApiError::decode(&again.body).unwrap().code, ErrorCode::StaleKey, "used up");

        // Another protocol is refused at the handshake.
        assert!(device.connect(address.clone(), b"something-else").await.is_err());

        // Strangers (keys that haven't shown a token the helper knows) get four places on each path, two from one
        // network on a direct path, and a bearer that isn't a device's doesn't make one a device, even on hello,
        // which answers whatever it carries.
        let bogus = "f".repeat(64);
        // Each a key of its own: one key gets only three connections.
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push(Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap());
        }
        let mut strangers = Vec::new();
        for other in &others[..2] {
            let stranger = other.connect(address.clone(), REMOTE_ALPN.as_bytes()).await.unwrap();
            assert_eq!(exchange(&stranger, "GET", paths::HELLO, Some(&bogus), b"", 1 << 16).await.unwrap().code, 200);
            strangers.push(stranger);
        }
        let chatting = strangers[0].clone();
        let pretending = bogus.clone();
        tokio::spawn(async move {
            while exchange(&chatting, "GET", paths::HELLO, Some(&pretending), b"", 1 << 16).await.is_ok() {
                let _ = exchange(&chatting, "GET", paths::INFO, Some(&pretending), b"", 1 << 16).await;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
        // The device's first connection was a stranger's until it enrolled, and gave its place back then: the two
        // above both got one, and a third from this machine is turned away.
        let third = match others[2].connect(address.clone(), REMOTE_ALPN.as_bytes()).await {
            Ok(third) => format!("{:?}", third.closed().await),
            Err(e) => format!("{e:?}"),
        };
        assert!(third.contains("busy"), "{third}");
        // With this network's strangers' places taken, the device still connects again: its key is known now.
        let again = device.connect(address.clone(), REMOTE_ALPN.as_bytes()).await.unwrap();
        assert_eq!(exchange(&again, "GET", paths::INFO, Some(&token), b"", 1 << 16).await.unwrap().code, 200);

        // A key may have three connections open, and the device has: a fourth is turned away.
        let silent = device.connect(address.clone(), REMOTE_ALPN.as_bytes()).await.unwrap();
        let fourth = match device.connect(address.clone(), REMOTE_ALPN.as_bytes()).await {
            Ok(fourth) => format!("{:?}", fourth.closed().await),
            Err(e) => format!("{e:?}"),
        };
        assert!(fourth.contains("busy"), "{fourth}");
        // Strangers are closed after their grace, the one that keeps asking with a bogus token too; and so is a
        // connection of the device's that never shows its token (a revoked phone's key mustn't hold slots).
        let wait = std::time::Duration::from_secs(20);
        for stranger in strangers.iter().chain([&silent]) {
            let closed = format!("{:?}", tokio::time::timeout(wait, stranger.closed()).await.expect("stranger closed"));
            assert!(closed.contains("unknown"), "{closed}");
        }
        assert!(again.close_reason().is_none(), "a connection that showed its token outlives the grace");
        // The first connection, long past the grace, still serves.
        assert_eq!(get(paths::INFO.into(), Some(token.clone())).await.code, 200);
        for other in others {
            other.close().await;
        }
        device.close().await;
    });
    started.close();
}

/// A helper with no Archive serving a library on its own disks (a Mac's, or a NAS's library share): the library's photos
/// are listed, served and given thumbnails under `library`, and its `.photoflock` is read through the API, all but the
/// enrolment key. A device that can't read the library enrols with a pairing key another device asked for.
#[test]
fn a_library_on_the_servers_own_disks_is_served_with_its_photoflock() {
    let temp = temp("library");
    let library = temp.0.join("library");
    std::fs::create_dir_all(library.join("2023")).unwrap();
    let photo = jpeg(900, 600);
    std::fs::write(library.join("2023/beach.jpg"), &photo).unwrap();
    std::fs::write(library.join(".photoflock/.tmp-xyz.photoflock-tmp"), b"half written").unwrap();
    std::fs::create_dir_all(library.join(".photoflock/settings")).unwrap();
    std::fs::write(library.join(".photoflock/settings/people.json"), b"{}").unwrap();
    let mut config = config_with(&temp.0, photoflock_server::previews::Mode::Off);
    config.photos = None;
    config.library_photos_setting = LibraryPhotos::At(library.clone());
    let mut helper = Helper::open(config).unwrap();
    let report = helper.pass().unwrap();
    assert_eq!(report.thumbnails.as_ref().map(|t| t.made), Some(1), "{report:?}");
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let client = Client::new(running.address, &running.fingerprint);
    let key = ConnectKey::decode(&helper.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap();
    let token = Enrolled::decode(&enrol(&client, &key, DEVICE).body).unwrap().token;

    let info = Info::decode(&client.get(paths::INFO, Some(&token)).body).unwrap();
    assert_eq!(info.folders.iter().map(|f| (f.folder, f.files)).collect::<Vec<_>>(), vec![(Folder::Library, 1)]);
    assert!(info.folder(Folder::Library).unwrap().generation > 0);
    let listing = |folder: Folder| client.get(&paths::folder(folder, paths::FolderRoute::Listing), Some(&token));
    assert_eq!(code(&listing(Folder::Archive)), ErrorCode::NotFound, "no Archive here");
    let page = ListingPage::decode(&listing(Folder::Library).body).unwrap();
    assert_eq!(page.entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["2023/beach.jpg"]);
    let original = format!("{}?path=2023/beach.jpg", paths::folder(Folder::Library, paths::FolderRoute::Original));
    assert_eq!(client.get(&original, Some(&token)).body, photo);
    let asked = ThumbnailsRequest { digests: vec![sha256_hex(&photo)] };
    assert!(frame::decode(&client.post(paths::THUMBNAILS, Some(&token), &asked.to_json()).body).unwrap()[0].is_some());
    // The Archive's routes don't reach the library's files, nor the library's its .photoflock.
    let through_archive = format!("{}?path=2023/beach.jpg", paths::folder(Folder::Archive, paths::FolderRoute::Original));
    assert_eq!(client.get(&through_archive, Some(&token)).code, 404);
    let through_listing = format!("{}?path=.photoflock/library.json", paths::folder(Folder::Library, paths::FolderRoute::Original));
    assert_eq!(client.get(&through_listing, Some(&token)).code, 404);

    // .photoflock, as it is now: no hidden files and no enrolment key, listed in pages.
    let data_listing = paths::folder(Folder::Library, paths::FolderRoute::DataListing);
    let page = DataPage::decode(&client.get(&data_listing, Some(&token)).body).unwrap();
    let listed: Vec<&str> = page.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(listed.contains(&"settings/people.json") && listed.contains(&format!("devices/{HELPER}.json").as_str()), "{listed:?}");
    assert!(listed.iter().all(|p| !p.contains("connect.json") && !p.contains(".tmp")), "{listed:?}");
    assert!(listed.windows(2).all(|w| w[0] < w[1]));
    let first = DataPage::decode(&client.get(&format!("{data_listing}?limit=1"), Some(&token)).body).unwrap();
    let rest = DataPage::decode(&client.get(&format!("{data_listing}?after={}", encode(first.next.as_deref().unwrap())), Some(&token)).body).unwrap();
    assert_eq!(first.entries.len() + rest.entries.len(), page.entries.len());
    let data = |path: &str| client.get(&format!("{}?path={}", paths::folder(Folder::Library, paths::FolderRoute::Data), encode(path)), Some(&token));
    assert_eq!(data("settings/people.json").body, b"{}");
    // The enrolment key under another spelling too: macOS and Windows open names ignoring case.
    let shouted = connect_path(HELPER).to_uppercase();
    let mixed = connect_path(HELPER).replace("connect.json", "Connect.JSON");
    for refused in [connect_path(HELPER), shouted, mixed, ".tmp-xyz.photoflock-tmp".into(), "../2023/beach.jpg".into(), "/etc/hosts".into()] {
        assert_eq!(data(&refused).code, 404, "{refused}");
    }
    // Only for a device holding a token.
    assert_eq!(client.get(&data_listing, None).code, 401);

    // Pairing: an enrolled device asks for a key; another device enrols with it once; a key the helper never made, or
    // one used, is refused.
    let pairing = PairingKey::decode(&client.post(paths::PAIRING, Some(&token), &Json::parse(b"{}").unwrap()).body).unwrap();
    assert!(pairing.key_id.starts_with(PAIRING_PREFIX));
    assert_eq!(client.post(paths::PAIRING, None, &Json::parse(b"{}").unwrap()).code, 401);
    let code_for = |key: PairingKey| PairingCode {
        helper: HELPER.into(),
        name: "Mac".into(),
        connection: Connection::from_device(&Envelope::decode(&helper.store.data(&format!("devices/{HELPER}.json")).unwrap().unwrap()).unwrap())
            .unwrap(),
        key,
    };
    let phone = "C1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF";
    let forged = code_for(PairingKey { key_id: "pair-0000000000000000".into(), secret: [1; 32], expires_at: i64::MAX });
    assert_eq!(code(&enrol(&client, &forged.connect_key(), phone)), ErrorCode::StaleKey);
    let paired = code_for(pairing);
    let answer = enrol(&client, &PairingCode::parse(&paired.to_text()).unwrap().connect_key(), phone);
    assert_eq!(answer.code, 200, "{}", String::from_utf8_lossy(&answer.body));
    let phone_token = Enrolled::decode(&answer.body).unwrap().token;
    assert_eq!(DataPage::decode(&client.get(&data_listing, Some(&phone_token)).body).unwrap(), page);
    assert_eq!(code(&enrol(&client, &paired.connect_key(), phone)), ErrorCode::StaleKey, "used once");
}

/// Thumbnails for the Archive and the library together: a photo in both is made once, and a complete pass over both
/// forgets none of either's.
#[test]
fn thumbnails_cover_every_served_folder_once() {
    let temp = temp("both");
    let library = temp.0.join("library");
    let (shared, own) = (jpeg(640, 480), jpeg(480, 640));
    std::fs::write(temp.0.join("photos/shared.jpg"), &shared).unwrap();
    std::fs::write(library.join("shared.jpg"), &shared).unwrap();
    std::fs::write(library.join("own.jpg"), &own).unwrap();
    let mut config = config_with(&temp.0, photoflock_server::previews::Mode::Off);
    config.library_photos_setting = LibraryPhotos::At(library);
    let mut helper = Helper::open(config).unwrap();
    let made = helper.pass().unwrap().thumbnails.unwrap();
    assert_eq!((made.made, made.forgotten), (2, 0));
    let made = helper.pass().unwrap().thumbnails.unwrap();
    assert_eq!((made.made, made.forgotten), (0, 0), "the library's stay");
}

/// The device's end in `flock-client`, against the server: what a device reading the library does from enrolment on.
#[test]
fn flock_client_enrols_and_reads_what_a_device_reads() {
    use flock_client::{ClientError, PinnedHttps, Transport};
    let temp = temp("client");
    let photos = temp.0.join("photos");
    std::fs::create_dir_all(photos.join("2024/Summer")).unwrap();
    let big = jpeg(2400, 1600);
    std::fs::write(photos.join("2024/Summer/IMG 1+2 é.jpg"), &big).unwrap();
    let clip: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(photos.join("2024/clip.mov"), &clip).unwrap();
    let library = temp.0.join("library");
    let beach = jpeg(900, 600);
    std::fs::write(library.join("beach.jpg"), &beach).unwrap();
    std::fs::create_dir_all(library.join(".photoflock/settings")).unwrap();
    std::fs::write(library.join(".photoflock/settings/people.json"), b"{}").unwrap();
    let mut config = config_with(&temp.0, photoflock_server::previews::Mode::Generate { edge: 2048, limit: None });
    config.library_photos_setting = LibraryPhotos::At(library.clone());
    let mut helper = Helper::open(config).unwrap();
    helper.pass().unwrap();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let address = running.address.to_string();
    let https = |fingerprint: &str| Box::new(PinnedHttps::new(vec![address.clone()], fingerprint, std::time::Duration::from_secs(10)));
    let store = helper.store.clone();
    let library_key = move || store.data(&connect_path(HELPER)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok());

    // Another certificate at the address is told apart from no answer at all.
    let impostor = flock_client::Client::new(https(&"0".repeat(64)), DEVICE, "Sam's PC", None, None);
    assert_eq!(impostor.hello().unwrap_err(), ClientError::CertificateChanged);
    let nowhere = PinnedHttps::new(vec!["127.0.0.1:1".into()], &running.fingerprint, std::time::Duration::from_secs(2));
    assert!(matches!(nowhere.send(&flock_client::Request::new("GET", paths::HELLO)), Err(ClientError::Unreachable(_))));

    // A key the server replaced is read again; a token it doesn't know is replaced by enrolling once more.
    let reads = AtomicI64::new(0);
    let key = library_key.clone();
    let keys = move || {
        let key = key()?;
        Some(if reads.fetch_add(1, Ordering::SeqCst) == 0 { ConnectKey { key_id: "rotated-away".into(), ..key } } else { key })
    };
    let client = flock_client::Client::new(https(&running.fingerprint), DEVICE, "Sam's PC", Some("f".repeat(64)), Some(Box::new(keys)));
    let info = client.info().unwrap();
    assert_eq!(info.device, DEVICE);
    assert_eq!(info.folders.iter().map(|f| (f.folder, f.files)).collect::<Vec<_>>(), vec![(Folder::Archive, 2), (Folder::Library, 1)]);
    let token = client.token().unwrap();
    assert_ne!(token, "f".repeat(64));

    // Listings, thumbnails and previews by content, originals whole and by range.
    let (generation, entries) = client.listing(Folder::Archive).unwrap();
    assert_eq!(generation, info.folders[0].generation);
    assert_eq!(entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["2024/Summer/IMG 1+2 é.jpg", "2024/clip.mov"]);
    let digests = vec![sha256_hex(&big), sha256_hex(&clip), "c".repeat(64)];
    let thumbnails = client.thumbnails(&digests).unwrap();
    assert_eq!(thumbnails.keys().collect::<Vec<_>>(), vec![&sha256_hex(&big)]);
    let previews = client.previews(&digests).unwrap();
    assert_eq!(previews.keys().collect::<Vec<_>>(), vec![&sha256_hex(&big)]);
    assert_eq!(previews[&sha256_hex(&big)].0.preview.map(|p| p.width), Some(2048));
    assert_eq!(client.original(Folder::Archive, "2024/Summer/IMG 1+2 é.jpg", None).unwrap(), (big.clone(), big.len() as u64));
    assert_eq!(client.original(Folder::Archive, "2024/clip.mov", Some(10..20)).unwrap(), (clip[10..20].to_vec(), 5000));
    assert_eq!(client.original(Folder::Archive, "2024/clip.mov", Some(4990..6000)).unwrap(), (clip[4990..].to_vec(), 5000));
    assert_eq!(client.original(Folder::Archive, "2024/clip.mov", Some(0..0)).unwrap(), (vec![], 5000));
    assert!(matches!(client.original(Folder::Archive, "missing.jpg", None), Err(ClientError::Refused(e)) if e.code == ErrorCode::NotFound));
    assert_eq!(client.raw_preview(Folder::Archive, "2024/clip.mov").unwrap(), None);

    // The library's own photos and its .photoflock.
    let (_, entries) = client.listing(Folder::Library).unwrap();
    assert_eq!(entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["beach.jpg"]);
    let data = client.data_listing().unwrap();
    assert!(data.iter().any(|e| e.path == "settings/people.json"), "{data:?}");
    assert!(!data.iter().any(|e| e.path == connect_path(HELPER)), "never the enrolment key");
    assert_eq!(client.data("settings/people.json").unwrap().as_deref(), Some(&b"{}"[..]));
    assert_eq!(client.data("settings/nobody.json").unwrap(), None);

    // Away from home a device neither enrols nor asks for pairing keys, and keeps a token the server refuses.
    struct Away(PinnedHttps);
    impl Transport for Away {
        fn send(&self, request: &flock_client::Request) -> flock_client::Result<flock_client::Response> {
            self.0.send(request)
        }
        fn is_remote(&self) -> bool {
            true
        }
    }
    let away_https = PinnedHttps::new(vec![address.clone()], &running.fingerprint, std::time::Duration::from_secs(10));
    let away = flock_client::Client::new(Box::new(Away(away_https)), DEVICE, "Sam's PC", Some("e".repeat(64)), Some(Box::new(library_key.clone())));
    assert_eq!(away.info().unwrap_err(), ClientError::EnrolAtHome);
    assert_eq!(away.token(), Some("e".repeat(64)));
    assert_eq!(away.pairing_key().unwrap_err(), ClientError::EnrolAtHome);

    // A device that can't read the library pairs with a code from one that can.
    let key = client.pairing_key().unwrap();
    let device_file = Envelope::decode(&helper.store.data(&format!("devices/{HELPER}.json")).unwrap().unwrap()).unwrap();
    let code = PairingCode { helper: HELPER.into(), name: "DiskStation".into(), connection: Connection::from_device(&device_file).unwrap(), key };
    let code = PairingCode::parse(&code.to_text()).unwrap();
    let phone = flock_client::Client::new(https(&code.connection.fingerprint), "PHONE-1", "Sam's PC", None, None);
    assert_eq!(phone.info().unwrap_err(), ClientError::NoKey);
    phone.pair(&code).unwrap();
    assert_eq!(phone.info().unwrap().device, "PHONE-1");
    assert!(matches!(phone.pair(&code), Err(ClientError::Refused(e)) if e.code == ErrorCode::StaleKey), "good once");
}
