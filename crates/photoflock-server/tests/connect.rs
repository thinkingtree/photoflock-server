//! Connecting devices: the enrolment key's schedule (made, published, rotated daily, the key before accepted for a
//! grace period), and the API end to end over TLS pinned to the published fingerprint, as the apps use it.

use flock_format::envelope::Envelope;
use flock_format::hashes::sha256_hex;
use flock_format::json::Json;
use flock_protocol::http1::Answer;
use flock_protocol::*;
use flock_store::{Clock, LocalStore, Store};
use photoflock_server::config::{Config, LibraryPhotos, LibrarySource};
use photoflock_server::keys::Keys;
use photoflock_server::Helper;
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

/// Raw requests to the API over HTTPS pinned to its certificate (`flock_client::PinnedHttps`), for checking the
/// server's answers to what a well-behaved client never sends.
struct Client(flock_client::PinnedHttps);

impl Client {
    fn new(address: std::net::SocketAddr, fingerprint: &str) -> Client {
        Client(flock_client::PinnedHttps::new(vec![address.to_string()], fingerprint, std::time::Duration::from_secs(10)))
    }

    fn send(&self, method: &str, target: &str, token: Option<&str>, headers: &[(&str, &str)], body: &[u8]) -> flock_client::Result<Answer> {
        use flock_client::Transport;
        let mut request = flock_client::Request::new(method, target);
        request.body = body.to_vec();
        if let Some(token) = token {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        for (name, value) in headers {
            request = request.header(name, value);
        }
        Ok(self.0.send(&request)?.answer)
    }

    fn get(&self, target: &str, token: Option<&str>) -> Answer {
        self.send("GET", target, token, &[], b"").unwrap()
    }
    fn post(&self, target: &str, token: Option<&str>, json: &Json) -> Answer {
        self.send("POST", target, token, &[("Content-Type", "application/json")], json.to_compact().as_bytes()).unwrap()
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
        inbox: photoflock_server::inboxes::InboxSetting::Auto,
        watch_inbox: false,
        dropbox_read_bytes: 0,
        ffmpeg: None,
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
    assert!(impostor.send("GET", paths::HELLO, None, &[], b"").is_err());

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

    // An enrolment naming a certificate is good only at the server that has it: one passed on from another is refused,
    // as is one whose certificate was changed or taken off on the way.
    let nonce = || {
        let hello = Hello::decode(&client.get(paths::HELLO, None).body).unwrap();
        assert!(hello.bound_enrolment);
        hello.nonce
    };
    let elsewhere = EnrolRequest::bound(&key, &nonce(), DEVICE, "Phone", &"e".repeat(64));
    assert_eq!(code(&client.post(paths::ENROL, None, &elsewhere.to_json())), ErrorCode::Proof);
    for certificate in [Some(running.fingerprint.clone()), None] {
        let changed = EnrolRequest { certificate, ..EnrolRequest::bound(&key, &nonce(), DEVICE, "Phone", &"e".repeat(64)) };
        assert_eq!(code(&client.post(paths::ENROL, None, &changed.to_json())), ErrorCode::Proof);
    }
    let bound = EnrolRequest::bound(&key, &nonce(), DEVICE, "Phone", &running.fingerprint);
    assert_eq!(client.post(paths::ENROL, None, &bound.to_json()).code, 200);

    let answer = enrol(&client, &key, DEVICE);
    assert_eq!(answer.code, 200, "{}", String::from_utf8_lossy(&answer.body));
    let token = Enrolled::decode(&answer.body).unwrap().token;
    // The status page shows the code for the certificate devices pin.
    let shown = helper.status.snapshot(0).get("securityCode").and_then(Json::as_str).map(str::to_string);
    assert_eq!(shown, flock_protocol::security_code(&running.fingerprint));
    assert!(shown.is_some());
    // No remote access here, so no endpoint to prove.
    let asked = flock_protocol::RemoteProofRequest { nonce: "a".repeat(64) }.to_json();
    assert_eq!(code(&client.post(paths::REMOTE_PROOF, Some(&token), &asked)), ErrorCode::NotFound);
    let asked = flock_protocol::DeviceProofRequest { nonce: "a".repeat(64), key: None }.to_json();
    assert_eq!(code(&client.post(paths::DEVICE_PROOF, Some(&token), &asked)), ErrorCode::NotFound);
    assert!(!Hello::decode(&client.get(paths::HELLO, None).body).unwrap().device_proof);
    assert!(!std::fs::read(temp.0.join("data/access.sqlite")).unwrap().windows(64).any(|w| w == token.as_bytes()), "kept hashed only");

    let info = Info::decode(&client.get(paths::INFO, Some(&token)).body).unwrap();
    assert_eq!((info.folder(Folder::Archive).unwrap().files, info.device.as_str(), info.name.as_str()), (2, DEVICE, "DiskStation"));
    assert!(info.folder(Folder::Archive).unwrap().ready && info.reading.is_none(), "read through, and between passes");

    // A link that opens the status page signed in, for an enrolled device only; its ticket works once.
    assert_eq!(client.post(paths::CONSOLE, None, &Json::parse(b"{}").unwrap()).code, 401);
    let link = ConsoleLink::decode(&client.post(paths::CONSOLE, Some(&token), &Json::parse(b"{}").unwrap()).body).unwrap();
    assert_eq!(link.port, 8787);
    let ticket = link.path.strip_prefix("/#signin=").unwrap();
    let session = owner.ticket_sign_in(ticket).unwrap().unwrap();
    assert!(owner.session(&session).is_some() && owner.ticket_sign_in(ticket).is_none());

    // The listing, in pages.
    let first = ListingPage::decode(&client.get(&format!("{}?limit=1", archive(paths::FolderRoute::Listing)), Some(&token)).body).unwrap();
    assert_eq!(first.entries.len(), 1);
    assert_eq!(first.entries[0].path, "2024/Summer/IMG 1+2.jpg");
    assert_eq!((first.entries[0].width, first.entries[0].kind), (Some(1200), FileKind::Image));
    assert_eq!(first.entries[0].sha256, sha256_hex(&big));
    let next = first.next.clone().unwrap();
    let second = ListingPage::decode(
        &client.get(&format!("{}?limit=1&after={}", archive(paths::FolderRoute::Listing), flock_format::percent::encode(&next)), Some(&token)).body,
    )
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
    let target = format!("{}?path={}", archive(paths::FolderRoute::Original), flock_format::percent::encode("2024/Summer/IMG 1+2.jpg"));
    let whole = client.get(&target, Some(&token));
    assert_eq!((whole.code, whole.body == big), (200, true));
    assert_eq!(whole.header("Content-Type"), Some("image/jpeg"));
    let part = client.send("GET", &target, Some(&token), &[("Range", "bytes=10-19")], b"").unwrap();
    assert_eq!((part.code, part.body.as_slice()), (206, &big[10..20]));
    assert_eq!(part.header("Content-Range"), Some(format!("bytes 10-19/{}", big.len()).as_str()));
    let tail = client.send("GET", &target, Some(&token), &[("Range", "bytes=-5")], b"").unwrap();
    assert_eq!(tail.body.as_slice(), &big[big.len() - 5..]);
    assert_eq!(client.send("GET", &target, Some(&token), &[("Range", "bytes=999999999-")], b"").unwrap().code, 416);
    // The entity tag is the content's digest, and a range is honoured only against it.
    let tag = format!("\"{}\"", sha256_hex(&big));
    assert_eq!(whole.header("ETag"), Some(tag.as_str()), "{:?}", whole.headers);
    let resumed = client.send("GET", &target, Some(&token), &[("Range", "bytes=10-19"), ("If-Range", &tag)], b"").unwrap();
    assert_eq!((resumed.code, resumed.body.as_slice()), (206, &big[10..20]));
    let other =
        client.send("GET", &target, Some(&token), &[("Range", "bytes=10-19"), ("If-Range", &format!("\"{}\"", "0".repeat(64)))], b"").unwrap();
    assert_eq!((other.code, other.body == big), (200, true), "another version's range gets the whole file");
    // A JPEG has no preview to give: the original is it.
    assert_eq!(
        client
            .get(&format!("{}?path={}", archive(paths::FolderRoute::Preview), flock_format::percent::encode("2024/Summer/IMG 1+2.jpg")), Some(&token))
            .code,
        404
    );

    // Only what the catalog lists: no other file, no link out, nothing outside the folder.
    for path in ["notes.txt", "link.jpg", "../secret.jpg", "2024/../2024/clip.mov", "/etc/passwd", "../data/access.sqlite", "2024", ""] {
        let answer = client.get(&format!("{}?path={}", archive(paths::FolderRoute::Original), flock_format::percent::encode(path)), Some(&token));
        assert_eq!(answer.code, 404, "{path}");
    }
    for (method, target) in [("DELETE", "/v1/original?path=2024/clip.mov"), ("PUT", "/v1/listing"), ("GET", "/v1/../data")] {
        assert_eq!(client.send(method, target, Some(&token), &[], b"").unwrap().code, 404, "{method} {target}");
    }

    // Removed: the token stops working at once, and enrolling again gets one that works no better until it's allowed.
    assert!(running.access.remove(DEVICE).unwrap());
    assert_eq!(code(&client.get(paths::INFO, Some(&token))), ErrorCode::Revoked);
    let again = enrol_as(&client, &key, DEVICE, "Sam's iPhone", Some(&token)).token;
    assert_eq!(code(&client.get(paths::INFO, Some(&again))), ErrorCode::Revoked);
    let asking = running.access.list(None).devices;
    assert!(asking.len() == 1 && asking[0].again && running.access.allow(&asking[0].id, AllowedHow::Page, None).unwrap());
    assert_eq!(client.get(paths::INFO, Some(&again)).code, 200);

    // Nothing the API did wrote among the photos.
    let mut names: Vec<String> = walk(&photos);
    names.sort();
    assert_eq!(names, vec!["2024/Summer/IMG 1+2.jpg", "2024/clip.mov", "link.jpg", "notes.txt"]);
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
            &client
                .get(&format!("{}?limit=2&after={}", archive(paths::FolderRoute::Listing), flock_format::percent::encode(&after)), Some(&token))
                .body,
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
        // The server proves the endpoint is its own, to a device it knows only.
        let nonce = "0123456789abcdef".repeat(4);
        let asked = flock_protocol::RemoteProofRequest { nonce: nonce.clone() }.to_json().to_compact();
        assert_eq!(exchange(&connection, "POST", paths::REMOTE_PROOF, None, asked.as_bytes(), 1 << 16).await.unwrap().code, 401);
        assert_eq!(exchange(&connection, "POST", paths::REMOTE_PROOF, Some(&token), b"{}", 1 << 16).await.unwrap().code, 400);
        let proof = exchange(&connection, "POST", paths::REMOTE_PROOF, Some(&token), asked.as_bytes(), 1 << 16).await.unwrap();
        let proof = flock_protocol::RemoteProof::decode(&proof.body).unwrap();
        assert_eq!(flock_remote::verify_proof(&proof, HELPER, &running.fingerprint, &nonce).unwrap(), remote.endpoint);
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
            others: Vec::new(),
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
    let rest = DataPage::decode(
        &client.get(&format!("{data_listing}?after={}", flock_format::percent::encode(first.next.as_deref().unwrap())), Some(&token)).body,
    )
    .unwrap();
    assert_eq!(first.entries.len() + rest.entries.len(), page.entries.len());
    let data = |path: &str| {
        client
            .get(&format!("{}?path={}", paths::folder(Folder::Library, paths::FolderRoute::Data), flock_format::percent::encode(path)), Some(&token))
    };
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
        others: Vec::new(),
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

/// `flock-reader`'s `ServerSource`: a library read through the server as a device that can't open its folder reads it,
/// the same `.photoflock` files and photos a `FolderSource` on the folder gives, and nothing written.
#[test]
fn a_library_read_through_the_server_reads_as_its_folder_does() {
    use flock_reader::{FolderSource, ListingHash, ServerSource, Source};
    let temp = temp("server-source");
    let library = temp.0.join("library");
    std::fs::create_dir_all(library.join("2023/Summer")).unwrap();
    std::fs::create_dir_all(library.join("2023s")).unwrap();
    let (beach, pier, other) = (jpeg(900, 600), jpeg(600, 900), jpeg(640, 480));
    std::fs::write(library.join("2023/beach.jpg"), &beach).unwrap();
    std::fs::write(library.join("2023/Summer/pier.jpg"), &pier).unwrap();
    std::fs::write(library.join("2023s/other.jpg"), &other).unwrap();
    std::fs::create_dir_all(library.join(".photoflock/settings")).unwrap();
    std::fs::write(library.join(".photoflock/settings/people.json"), b"{}").unwrap();
    std::fs::write(library.join(".photoflock/.tmp-xyz.photoflock-tmp"), b"half written").unwrap();
    let id = "9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d";
    let library_file = Json::parse(format!(r#"{{"libraryID":"{id}"}}"#).as_bytes()).unwrap();
    let library_file = Envelope::new("library", "library", 1, flock_format::time::now(), DEVICE, library_file).encode();
    std::fs::write(library.join(".photoflock/library.json"), library_file).unwrap();
    let mut config = config_with(&temp.0, photoflock_server::previews::Mode::Off);
    config.photos = None;
    config.library_photos_setting = LibraryPhotos::At(library.clone());
    let mut helper = Helper::open(config).unwrap();
    helper.pass().unwrap();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let store = helper.store.clone();
    let key = Arc::new(move || store.data(&connect_path(HELPER)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok()));
    let source_at = |address: String, fingerprint: &str| {
        let https = Arc::new(flock_client::PinnedHttps::new(vec![address], fingerprint, std::time::Duration::from_secs(10)));
        ServerSource::new(Arc::new(flock_client::Client::new(https, DEVICE, "Sam's PC", None, Some(key.clone()))))
    };
    let server = source_at(running.address.to_string(), &running.fingerprint);
    let folder = FolderSource::open(&library).unwrap();
    let never = std::sync::atomic::AtomicBool::new(false);

    // The .photoflock files: those the folder holds, but the enrolment key and hidden files.
    let (through_server, on_disk) = (server.store(), folder.store());
    assert_eq!(through_server.data("settings/people.json").unwrap().as_deref(), Some(&b"{}"[..]));
    assert_eq!(through_server.data("settings/nothing.json").unwrap(), None);
    assert_eq!(through_server.files("settings").unwrap(), on_disk.files("settings").unwrap());
    // `helpers/` holds only the enrolment key here, so it isn't served at all.
    assert_eq!(through_server.names("").unwrap(), on_disk.names("").unwrap().into_iter().filter(|n| n != "helpers").collect::<Vec<_>>());
    let device = format!("devices/{HELPER}.json");
    assert_eq!(through_server.data(&device).unwrap(), on_disk.data(&device).unwrap());
    assert!(through_server.changed_at(&device).unwrap().is_some());
    assert_eq!(through_server.changed_at("devices/nothing.json").unwrap(), None);
    assert!(through_server.data(&connect_path(HELPER)).unwrap().is_none(), "the enrolment key stays on the server");
    assert!(through_server.files("").unwrap().iter().all(|p| !p.contains(".tmp") && !p.contains("connect.json")));
    assert!(matches!(through_server.write("settings/people.json", b"[]"), Err(flock_store::StoreError::NotWritable(_))));
    assert!(through_server.data("../2023/beach.jpg").is_err());
    // A file new on the server shows up once the source lists again.
    std::fs::write(library.join(".photoflock/settings/places.json"), b"[]").unwrap();
    assert!(!through_server.files("settings").unwrap().contains(&"places.json".to_string()));
    server.refresh().unwrap();
    assert!(through_server.files("settings").unwrap().contains(&"places.json".to_string()));
    // The server has been through the library: it says so, and that nothing kept part of it out; a folder is all there.
    let readiness = server.readiness().unwrap();
    assert!(readiness.ready && readiness.problem.is_none() && readiness.reading.is_none(), "{readiness:?}");
    assert_eq!(folder.readiness(), None);

    // The photos: the folder's, each with its content's SHA-256; a folder lists what's under it, not its namesakes.
    let listed = server.list("", &never);
    assert!(listed.complete && listed.problems.is_empty(), "{:?}", listed.problems);
    let paths = |listing: &flock_reader::Listing| listing.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
    assert_eq!(paths(&listed), paths(&folder.list("", &never)));
    assert_eq!(paths(&server.list("2023", &never)), vec!["2023/Summer/pier.jpg", "2023/beach.jpg"]);
    assert_eq!(paths(&server.list("/2023/Summer/", &never)), vec!["2023/Summer/pier.jpg"]);
    assert!(server.list("1999", &never).files.is_empty());
    let beach_listed = listed.files.iter().find(|f| f.path == "2023/beach.jpg").unwrap();
    assert_eq!(beach_listed.content_hash.as_deref(), Some(sha256_hex(&beach).as_str()));
    assert_eq!(beach_listed.size, beach.len() as i64);
    assert_eq!(server.listing_hash(), Some(ListingHash::Sha256));

    // Reads by range, as the folder reads them; nothing for a photo that isn't there; an error for a path leaving it.
    assert_eq!(server.read("2023/beach.jpg", 0, 64).unwrap(), folder.read("2023/beach.jpg", 0, 64).unwrap());
    assert_eq!(server.read("2023/beach.jpg", 100, 1 << 20).unwrap().unwrap(), beach[100..]);
    assert_eq!(server.read("2023/missing.jpg", 0, 64).unwrap(), None);
    assert!(server.read("../outside.jpg", 0, 64).is_err());
    assert_eq!(server.read("2023/beach.jpg", 1 << 30, 64).unwrap(), Some(Vec::new()), "past its end, as a folder reads it");
    // A hidden folder isn't one of the library's: an incomplete listing, as from a folder.
    let hidden = server.list(".photoflock", &never);
    assert!(!hidden.complete && hidden.files.is_empty());
    assert_eq!(hidden.complete, folder.list(".photoflock", &never).complete);
    // A photo replaced after it was listed: a read of the listed content is refused, never bytes of the new one.
    std::fs::write(library.join("2023/beach.jpg"), &other).unwrap();
    assert!(matches!(server.read("2023/beach.jpg", 0, 64), Err(flock_reader::ReaderError::Store(flock_store::StoreError::Unavailable(_)))));
    assert_eq!(server.read("2023/beach.jpg", 0, 64).unwrap().unwrap(), other[..64], "then it's read as it is now");

    // The library and its index read through the server as from the folder: the server's base layer, synced into a
    // cache month by month.
    let read = flock_reader::Library::read(through_server.as_ref()).unwrap();
    assert_eq!(read, flock_reader::Library::read(on_disk.as_ref()).unwrap());
    assert_eq!(read.id.as_deref(), Some(id));
    let caches = [temp.0.join("cache-server"), temp.0.join("cache-folder")];
    let synced = caches.iter().zip([&through_server, &on_disk]).map(|(cache, store)| {
        std::fs::create_dir_all(cache).unwrap();
        let cache = LocalStore::open(cache).unwrap();
        let index = flock_reader::IndexCache { cache: &cache, id: flock_format::browse_index::base_layer_id(id) };
        index.sync(store.as_ref(), false).unwrap();
        index.cached()
    });
    let [(server_info, server_rows), (folder_info, folder_rows)] = synced.collect::<Vec<_>>().try_into().unwrap();
    assert!(server_info.is_some() && server_rows.values().map(Vec::len).sum::<usize>() == 3, "{server_rows:?}");
    assert_eq!((server_info, server_rows), (folder_info, folder_rows));
}

/// A `ServerSource` whose server can't be reached, or doesn't serve the library, fails: never an empty library.
#[test]
fn a_library_read_through_a_server_that_cant_serve_it_fails() {
    use flock_reader::{ServerSource, Source};
    use flock_store::StoreError;
    let never = std::sync::atomic::AtomicBool::new(false);
    let source = |address: String, fingerprint: &str, token: Option<&str>, key: Option<Arc<dyn flock_client::KeySource>>| {
        let https = Arc::new(flock_client::PinnedHttps::new(vec![address], fingerprint, std::time::Duration::from_secs(5)));
        ServerSource::new(Arc::new(flock_client::Client::new(https, DEVICE, "Sam's PC", token.map(String::from), key)))
    };

    // Nothing listening: out of reach, to try again later.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    let away = source(closed, &"0".repeat(64), Some("a token"), None);
    assert!(matches!(away.store().data("library.json"), Err(StoreError::Unavailable(_))));
    assert!(!away.list("", &never).complete);

    // A server of an Archive only: the library isn't served there.
    let temp = temp("server-source-archive");
    let mut helper = Helper::open(config_with(&temp.0, photoflock_server::previews::Mode::Off)).unwrap();
    helper.pass().unwrap();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let store = helper.store.clone();
    let key: Arc<dyn flock_client::KeySource> =
        Arc::new(move || store.data(&connect_path(HELPER)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok()));
    let archive_only = source(running.address.to_string(), &running.fingerprint, None, Some(key));
    assert!(matches!(archive_only.store().data("library.json"), Err(StoreError::Refused(_))));
    assert!(matches!(archive_only.store().files(""), Err(StoreError::Refused(_))));
    let listed = archive_only.list("", &never);
    assert!(!listed.complete && listed.problems.iter().any(|p| p.contains("doesn't serve the library")), "{:?}", listed.problems);
    assert!(archive_only.read("photo.jpg", 0, 64).is_err());

    // Without a token or a key: this device's access, not the server, is what's missing.
    let no_key = source(running.address.to_string(), &running.fingerprint, None, None);
    assert!(matches!(no_key.store().files(""), Err(StoreError::Unauthorized(_))));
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
    use flock_client::{ClientError, Exchanged, Original, PinnedHttps, Request, Transport};
    let temp = temp("client");
    let photos = temp.0.join("photos");
    std::fs::create_dir_all(photos.join("2024/Summer")).unwrap();
    let big = jpeg(2400, 1600);
    std::fs::write(photos.join("2024/Summer/IMG 1+2 é.jpg"), &big).unwrap();
    let clip: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(photos.join("2024/clip.mov"), &clip).unwrap();
    std::fs::write(photos.join("2024/empty.mov"), b"").unwrap();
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
    let second = std::time::Duration::from_secs(10);
    let https = |fingerprint: &str| Arc::new(PinnedHttps::new(vec![address.clone()], fingerprint, second));
    let store = helper.store.clone();
    let library_key = Arc::new(move || store.data(&connect_path(HELPER)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok()));

    // Another certificate at the address is told apart from no answer at all, and an address that answers right wins.
    let impostor = flock_client::Client::new(https(&"0".repeat(64)), DEVICE, "Sam's iPhone", None, None);
    assert_eq!(impostor.hello().unwrap_err(), ClientError::CertificateChanged);
    let nowhere = PinnedHttps::new(vec!["127.0.0.1:1".into()], &running.fingerprint, second);
    assert!(matches!(nowhere.send(&Request::new("GET", paths::HELLO)), Err(ClientError::Unreachable(_))));
    let second_address = PinnedHttps::new(vec!["127.0.0.1:1".into(), address.clone()], &running.fingerprint, second);
    assert_eq!(second_address.send(&Request::new("GET", paths::HELLO)).unwrap().answer.code, 200);

    // A key the server replaced is read again; a token it doesn't know is replaced by enrolling once more.
    let reads = AtomicI64::new(0);
    let key = library_key.clone();
    let keys = move || {
        let key = key()?;
        Some(if reads.fetch_add(1, Ordering::SeqCst) == 0 { ConnectKey { key_id: "rotated-away".into(), ..key } } else { key })
    };
    let client = flock_client::Client::new(https(&running.fingerprint), DEVICE, "Sam's iPhone", Some("f".repeat(64)), Some(Arc::new(keys)));
    let info = client.info().unwrap();
    assert_eq!(info.device, DEVICE);
    assert_eq!(info.folders.iter().map(|f| (f.folder, f.files)).collect::<Vec<_>>(), vec![(Folder::Archive, 3), (Folder::Library, 1)]);
    let token = client.token().unwrap();
    assert_ne!(token, "f".repeat(64));

    // Listings, thumbnails and previews by content.
    let listing = client.listing(&flock_client::Served::Archive).unwrap();
    assert_eq!(listing.generation, info.folders[0].generation);
    let paths: Vec<&str> = listing.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, vec!["2024/Summer/IMG 1+2 é.jpg", "2024/clip.mov", "2024/empty.mov"]);
    let digests = vec![sha256_hex(&big), sha256_hex(&clip), "c".repeat(64)];
    let thumbnails = client.thumbnails(&digests).unwrap();
    assert_eq!(thumbnails.keys().collect::<Vec<_>>(), vec![&sha256_hex(&big)]);
    let previews = client.previews(&digests).unwrap();
    assert_eq!(previews.keys().collect::<Vec<_>>(), vec![&sha256_hex(&big)]);
    assert_eq!(previews[&sha256_hex(&big)].header.preview.map(|p| p.width), Some(2048));

    // Originals whole and by range: fewer at the end, none past it or of an empty file, and only the content asked for.
    let original =
        |path: &str, range: Option<std::ops::Range<u64>>, sha256: Option<&str>| client.original(&flock_client::Served::Archive, path, range, sha256);
    let bytes = |data: &[u8], total: usize| Original { data: data.to_vec(), total: total as u64 };
    assert_eq!(original("2024/Summer/IMG 1+2 é.jpg", None, None).unwrap(), bytes(&big, big.len()));
    let clip_digest = sha256_hex(&clip);
    assert_eq!(original("2024/clip.mov", Some(10..20), Some(&clip_digest)).unwrap(), bytes(&clip[10..20], 5000));
    assert_eq!(original("2024/clip.mov", Some(4990..6000), None).unwrap(), bytes(&clip[4990..], 5000));
    assert_eq!(original("2024/clip.mov", Some(5000..6000), None).unwrap(), bytes(&[], 5000));
    assert_eq!(original("2024/clip.mov", Some(0..0), None).unwrap(), bytes(&[], 5000));
    assert_eq!(original("2024/empty.mov", Some(0..65536), None).unwrap(), bytes(&[], 0));
    assert_eq!(original("2024/clip.mov", Some(10..20), Some(&"0".repeat(64))).unwrap_err(), ClientError::Changed);
    assert_eq!(original("2024/Summer/IMG 1+2 é.jpg", Some(0..10), Some(&"0".repeat(64))).unwrap_err(), ClientError::Changed, "past the limit");
    for range in [None, Some(0..0), Some(0..10)] {
        let refused = original("missing.jpg", range.clone(), None).unwrap_err();
        assert!(matches!(&refused, ClientError::Refused(e) if e.code == ErrorCode::NotFound), "{range:?}: {refused:?}");
    }
    assert_eq!(client.raw_preview(&flock_client::Served::Archive, "2024/clip.mov").unwrap(), None);

    // The library's own photos and its .photoflock.
    let entries = client.listing(&flock_client::Served::Library).unwrap().entries;
    assert_eq!(entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), vec!["beach.jpg"]);
    let data = client.data_listing().unwrap();
    assert!(data.iter().any(|e| e.path == "settings/people.json"), "{data:?}");
    assert!(!data.iter().any(|e| e.path == connect_path(HELPER)), "never the enrolment key");
    assert_eq!(client.data("settings/people.json").unwrap().as_deref(), Some(&b"{}"[..]));
    assert_eq!(client.data("settings/nobody.json").unwrap(), None);

    // Away from home a device neither enrols with the library's key nor asks for pairing keys, and keeps a token the
    // server refuses. Here the server judges "away" by the address, so a transport only says it's remote.
    struct Away(PinnedHttps);
    impl Transport for Away {
        fn send(&self, request: &Request) -> flock_client::Result<Exchanged> {
            Ok(Exchanged { remote: true, ..self.0.send(request)? })
        }
    }
    let away = || Arc::new(Away(PinnedHttps::new(vec![address.clone()], &running.fingerprint, second)));
    let roaming = flock_client::Client::new(away(), DEVICE, "Sam's iPhone", Some("e".repeat(64)), Some(library_key.clone()));
    assert_eq!(roaming.info().unwrap_err(), ClientError::NotAtHome);
    assert_eq!(roaming.token(), Some("e".repeat(64)));

    // A device that can't read the library pairs with a code from one that can, from anywhere; once.
    let key = client.pairing_key().unwrap();
    let device_file = Envelope::decode(&helper.store.data(&format!("devices/{HELPER}.json")).unwrap().unwrap()).unwrap();
    let code = PairingCode {
        helper: HELPER.into(),
        name: "DiskStation".into(),
        connection: Connection::from_device(&device_file).unwrap(),
        key,
        others: Vec::new(),
    };
    let code = PairingCode::parse(&code.to_text()).unwrap();
    let phone = flock_client::Client::new(away(), "PHONE-1", "Sam's phone", None, None);
    assert_eq!(phone.info().unwrap_err(), ClientError::NoKey);
    phone.pair(&code).unwrap();
    assert_eq!(phone.info().unwrap().device, "PHONE-1");
    assert!(matches!(phone.pair(&code), Err(ClientError::Refused(e)) if e.code == ErrorCode::StaleKey), "good once");
    let refused_token = flock_client::Client::new(away(), "PHONE-2", "Sam's phone", Some("d".repeat(64)), None);
    assert_eq!(refused_token.info().unwrap_err(), ClientError::NoKey, "pair again, not 'connect at home'");
}

/// `flock-client` away from home: the token got at home works over remote access, pairing works from there, a refused
/// token waits for home, and a device that can't reach home goes the other way.
#[test]
fn flock_client_reaches_the_server_over_remote_access() {
    use flock_client::{ClientError, DeviceEndpoint, HomeOrAway, PinnedHttps, RemoteAccess, Route, Transport};
    use iroh::{EndpointAddr, TransportAddr};
    use photoflock_server::remote::RemoteConfig;
    let temp = temp("client-remote");
    let clip: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(temp.0.join("photos/clip.mov"), &clip).unwrap();
    let mut helper = helper(&temp.0);
    helper.config.remote = Some(RemoteConfig { relays: vec![], port: 0, portmap: false });
    helper.pass().unwrap();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let started = running.remote.as_ref().expect("remote access started");
    let device_file = Envelope::decode(&helper.store.data(&format!("devices/{HELPER}.json")).unwrap().unwrap()).unwrap();
    let connection = Connection::from_device(&device_file).unwrap();
    let remote = connection.remote.clone().unwrap();
    // No relay here: the device dials the server's port on this machine.
    let port = started.endpoint.bound_sockets().into_iter().find(|a| a.is_ipv4()).unwrap().port();
    let address = EndpointAddr::from_parts(remote.endpoint.parse().unwrap(), [TransportAddr::Ip(([127, 0, 0, 1], port).into())]);
    let stall = std::time::Duration::from_secs(10);
    // One endpoint per device, shared by every RemoteAccess it makes.
    let devices = [DeviceEndpoint::new([1; 32], vec![]).unwrap(), DeviceEndpoint::new([2; 32], vec![]).unwrap()];
    let away = |key: u8| RemoteAccess::dialling(devices[key as usize - 1].clone(), address.clone(), remote.alpn.as_bytes(), stall);
    let home = || PinnedHttps::new(vec![running.address.to_string()], &running.fingerprint, stall);
    let store = helper.store.clone();
    let library_key = Arc::new(move || store.data(&connect_path(HELPER)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok()));

    // Away before ever connecting at home: told to connect at home once, not a failure.
    let first = flock_client::Client::new(Arc::new(away(1)), DEVICE, "Sam's iPhone", None, Some(library_key.clone()));
    assert_eq!(first.info().unwrap_err(), ClientError::NotAtHome);
    // Its connection never showed a token the server knows: while it's open, the server takes no other connection from
    // the key until one does. (An app keeps one client per server, so it never holds two.)
    drop(first);

    // Enrolled at home, the same token works away.
    let at_home = flock_client::Client::new(Arc::new(home()), DEVICE, "Sam's iPhone", None, Some(library_key.clone()));
    let token = at_home.enrol().unwrap();
    let roaming = flock_client::Client::new(Arc::new(away(1)), DEVICE, "Sam's iPhone", Some(token.clone()), Some(library_key.clone()));
    assert_eq!(roaming.info().unwrap().device, DEVICE);
    assert_eq!(roaming.listing(&flock_client::Served::Archive).unwrap().entries.len(), 1);
    let part = roaming.original(&flock_client::Served::Archive, "clip.mov", Some(100..200), Some(&sha256_hex(&clip))).unwrap();
    assert_eq!((part.data.as_slice(), part.total), (&clip[100..200], 5000));
    assert_eq!(roaming.pairing_key().unwrap_err(), ClientError::NotAtHome);
    // More requests at once than a connection has streams: they wait their turn on the one connection.
    let roaming = Arc::new(roaming);
    let digests: Vec<String> = (0..40).map(|i| format!("{i:064x}")).collect();
    let threads: Vec<_> = (0..20)
        .map(|i| {
            let (roaming, digests) = (roaming.clone(), digests[i * 2..i * 2 + 2].to_vec());
            std::thread::spawn(move || roaming.thumbnails(&digests).map(|found| found.len()))
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap(), Ok(0));
    }
    // The device's two RemoteAccess (both its own, through its one endpoint) work side by side.
    let alongside = flock_client::Client::new(Arc::new(away(1)), DEVICE, "Sam's iPhone", Some(token.clone()), None);
    assert_eq!(alongside.info().unwrap().device, DEVICE);
    assert_eq!(roaming.info().unwrap().device, DEVICE);

    // A pairing code works from anywhere.
    let code = PairingCode {
        helper: HELPER.into(),
        name: "DiskStation".into(),
        connection: connection.clone(),
        key: at_home.pairing_key().unwrap(),
        others: Vec::new(),
    };
    let phone = flock_client::Client::new(Arc::new(away(2)), "PHONE-1", "Sam's phone", None, None);
    phone.pair(&code).unwrap();
    assert_eq!(phone.info().unwrap().device, "PHONE-1");

    // The server takes three connections from one key, and one before the key shows a token: an app keeps one client
    // per server, and these were the device's.
    drop((roaming, alongside, phone));

    // Home unreachable: the other way, and it's kept to.
    let nowhere = PinnedHttps::new(vec!["127.0.0.1:1".into()], &running.fingerprint, stall);
    let either = Arc::new(HomeOrAway::new(nowhere, Some(away(1))));
    let request = flock_client::Request::new("GET", paths::HELLO);
    assert!(either.send(&request).unwrap().remote);
    assert!(either.send(&request).unwrap().remote);
    let both = HomeOrAway::new(home(), Some(away(1)));
    assert!(!both.send(&request).unwrap().remote, "home first");
    drop(either);
    // Someone else's server at the home address: remote access is the server's, proved by its key.
    let impostor = || PinnedHttps::new(vec![running.address.to_string()], &"0".repeat(64), stall);
    assert!(HomeOrAway::new(impostor(), Some(away(1))).send(&request).unwrap().remote);
    let unreachable_away = RemoteAccess::dialling(
        DeviceEndpoint::new([3; 32], vec![]).unwrap(),
        EndpointAddr::from_parts(remote.endpoint.parse().unwrap(), []),
        remote.alpn.as_bytes(),
        std::time::Duration::from_secs(1),
    );
    assert!(unreachable_away.send(&request).is_err());
    assert_eq!(unreachable_away.route(), Route::Unknown, "nothing answered");
    let neither = HomeOrAway::new(impostor(), Some(unreachable_away));
    assert_eq!(neither.send(&request).unwrap_err(), ClientError::CertificateChanged);

    // How it's reached: known only while connected.
    let watched = away(1);
    assert_eq!(watched.route(), Route::Unknown, "asking connects nothing");
    watched.send(&request).unwrap();
    assert_eq!(watched.route(), Route::Direct);
    running.remote.as_ref().unwrap().close();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while watched.route() != Route::Unknown {
        assert!(std::time::Instant::now() < deadline, "a closed connection has no route");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The Archive a server serves beside the library, read as the library is: under the ID the server found for it, its rows from its own
/// base layer, and its photos from the Archive's folder though the library has one at the same path.
#[test]
fn the_archive_beside_a_library_reads_through_the_server() {
    use flock_reader::{browse, browse_archive, ServerSource, Source};
    let temp = temp("server-source-both");
    let library = temp.0.join("library");
    let mut config = config_with(&temp.0, photoflock_server::previews::Mode::Off);
    config.library_photos_setting = LibraryPhotos::At(library.clone());
    let archive = config.photos.clone().unwrap();
    let (filed, swept) = (jpeg(900, 600), jpeg(600, 900));
    std::fs::create_dir_all(library.join("2023")).unwrap();
    std::fs::create_dir_all(archive.join("2023")).unwrap();
    std::fs::write(library.join("2023/a.jpg"), &filed).unwrap();
    std::fs::write(archive.join("2023/a.jpg"), &swept).unwrap();
    // The Archive's sample: any file, not only a photo.
    std::fs::write(archive.join("2023/a.aae"), b"edits").unwrap();
    let data = LocalStore::open(&library.join(".photoflock")).unwrap();
    let now = flock_format::time::now();
    let write = |path: &str, kind: &str, id: &str, value: String| {
        let value = Json::parse(value.as_bytes()).unwrap();
        data.write(path, &Envelope::new(kind, id, 1, now, DEVICE, value).encode()).unwrap();
    };
    write("library.json", "library", "library", r#"{"libraryID":"9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d"}"#.into());
    let mut helper = Helper::open(config).unwrap();
    let store = helper.store.clone();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let key = Arc::new(move || store.data(&connect_path(HELPER)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok()));
    let https = Arc::new(flock_client::PinnedHttps::new(vec![running.address.to_string()], &running.fingerprint, std::time::Duration::from_secs(10)));
    let client = Arc::new(flock_client::Client::new(https, DEVICE, "Sam's PC", None, Some(key)));
    let source = ServerSource::new(client.clone());
    assert!(source.archive().unwrap().is_none(), "nothing asked yet");
    let cache = temp.0.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let cache = LocalStore::open(&cache).unwrap();
    let never = std::sync::atomic::AtomicBool::new(false);

    // An Archive no Mac recorded: nothing says what it is, and nothing dates its photos.
    helper.pass().unwrap();
    assert_eq!(browse(&source, &cache, &never).unwrap().photos(), 1);
    let unknown = browse_archive(&source.archive().unwrap().unwrap(), &cache, &never);
    assert!(unknown.unnamed && unknown.id.is_none() && unknown.photos() == 1 && unknown.indexed() == 0 && unknown.complete);

    let id = "01234567-89ab-cdef-0123-456789abcdef";
    write(
        &format!("devices/{DEVICE}.json"),
        "device",
        DEVICE,
        format!(
            r#"{{"name":"Mac","seenAt":"{}","archiveIDs":{{"archive":{{"id":"{id}","since":"2026-01-01T00:00:00Z"}}}},"folders":{{"archive":{{"kind":"network","path":"Archive","samples":[{{"path":"2023/a.aae","size":5}}]}}}}}}"#,
            flock_format::time::iso8601(now)
        ),
    );
    helper.pass().unwrap();
    let main = browse(&source, &cache, &never).unwrap();
    let beside = browse_archive(&source.archive().unwrap().unwrap(), &cache, &never);
    assert_eq!(beside.id.as_deref(), Some(id));
    assert_eq!((main.photos(), beside.photos(), beside.indexed()), (1, 1, 1), "{:?}", beside.index_problems);
    assert!(beside.readiness.as_ref().is_some_and(|readiness| readiness.ready));
    let archive = source.archive().unwrap().unwrap().source;
    assert_eq!(archive.read("2023/a.jpg", 0, 1 << 20).unwrap().unwrap(), swept);
    // Its own comes first: another server isn't asked.
    let nowhere = flock_client::PinnedHttps::new(vec!["127.0.0.1:1".into()], &running.fingerprint, std::time::Duration::from_secs(10));
    let nowhere = Arc::new(flock_client::Client::new(Arc::new(nowhere), DEVICE, "Sam's PC", None, None));
    let both = ServerSource::with_archive_on(client.clone(), nowhere);
    both.refresh().unwrap();
    assert_eq!(both.archive().unwrap().unwrap().id.as_deref(), Some(id));
    assert_eq!(source.read("2023/a.jpg", 0, 1 << 20).unwrap().unwrap(), filed);
    // The library's ID changes: its list from before isn't taken for the Archive's, though it sorts first.
    write("library.json", "library", "library", r#"{"libraryID":"00000000-5d6a-4e7b-8c9d-0e1f2a3b4c5d"}"#.into());
    helper.pass().unwrap();
    write("library.json", "library", "library", r#"{"libraryID":"9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d"}"#.into());
    for _ in 0..2 {
        assert_eq!(browse_archive(&source.archive().unwrap().unwrap(), &cache, &never).id.as_deref(), Some(id));
        helper.pass().unwrap();
        browse(&source, &cache, &never).unwrap();
    }
    // An unreadable library.json leaves both undated or dated as they can be, not gone.
    data.write("library.json", b"{").unwrap();
    assert!(browse(&source, &cache, &never).unwrap().unnamed);
    assert_eq!(browse_archive(&source.archive().unwrap().unwrap(), &cache, &never).id.as_deref(), Some(id));
    // Nor does a damaged layer of the library's, or an Archive's layer in a newer row format, hide which Archive it is.
    let library_id = "9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d";
    assert!(data.data(&format!("index/{library_id}.base/manifest.json")).unwrap().is_some());
    data.write(&format!("index/{library_id}.base/manifest.json"), b"{").unwrap();
    let layer = format!("index/{id}.base/manifest.json");
    let newer = String::from_utf8(data.data(&layer).unwrap().unwrap()).unwrap();
    let newer = newer.replace(r#""rowFormat" : "1""#, r#""rowFormat" : "99""#);
    assert!(newer.contains("99"), "{newer}");
    data.write(&layer, newer.as_bytes()).unwrap();
    let beside = browse_archive(&source.archive().unwrap().unwrap(), &cache, &never);
    assert_eq!((beside.id.as_deref(), beside.index_problems.len()), (Some(id), 1));
    // Which Archive it is can't be read: an error, not an Archive nobody knows.
    data.write(&format!("facts/{HELPER}/manifest.json"), b"{").unwrap();
    assert!(source.archive().is_err());
}

/// The library on one server and its Archive on another, as for a library on a Mac's disk and an Archive on a NAS: both
/// write to the one `.photoflock`, which the library's server serves.
#[test]
fn an_archive_on_another_server_reads_beside_the_library() {
    use flock_reader::{browse, browse_archive, ServerSource, Source};
    let temp = temp("server-source-elsewhere");
    let library = temp.0.join("library");
    // The Archive's server has the library's data, and no photos of the library's.
    let with_archive = config_with(&temp.0, photoflock_server::previews::Mode::Off);
    let archive = with_archive.photos.clone().unwrap();
    let other_temp = self::temp("server-source-elsewhere-library");
    let mut with_library = config_with(&other_temp.0, photoflock_server::previews::Mode::Off);
    with_library.photos = None;
    with_library.library_photos_setting = LibraryPhotos::At(library.clone());
    with_library.library = with_archive.library.clone();
    with_library.device_id = Some("9A8B7C6D-1111-4222-8333-444455556666".into());
    let (filed, swept) = (jpeg(900, 600), jpeg(600, 900));
    for (folder, photo) in [(&library, &filed), (&archive, &swept)] {
        std::fs::create_dir_all(folder.join("2023")).unwrap();
        std::fs::write(folder.join("2023/a.jpg"), photo).unwrap();
    }
    let id = "01234567-89ab-cdef-0123-456789abcdef";
    let now = flock_format::time::now();
    let data = LocalStore::open(&library.join(".photoflock")).unwrap();
    let write = |path: &str, kind: &str, id: &str, value: String| {
        let value = Json::parse(value.as_bytes()).unwrap();
        data.write(path, &Envelope::new(kind, id, 1, now, DEVICE, value).encode()).unwrap();
    };
    write("library.json", "library", "library", r#"{"libraryID":"9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d"}"#.into());
    write(
        &format!("devices/{DEVICE}.json"),
        "device",
        DEVICE,
        format!(
            r#"{{"name":"Mac","seenAt":"{}","archiveIDs":{{"archive":{{"id":"{id}","since":"2026-01-01T00:00:00Z"}}}},"folders":{{"archive":{{"kind":"network","path":"Archive","samples":[{{"path":"2023/a.jpg","size":{}}}]}}}}}}"#,
            flock_format::time::iso8601(now),
            swept.len()
        ),
    );
    let start = |config| {
        let mut helper = Helper::open(config).unwrap();
        let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
        helper.pass().unwrap();
        (helper, running)
    };
    let (library_helper, library_running) = start(with_library);
    let (mut archive_helper, archive_running) = start(with_archive);
    /// Counts what's asked of a server.
    struct Counting(flock_client::PinnedHttps, Arc<std::sync::atomic::AtomicUsize>);
    impl flock_client::Transport for Counting {
        fn send(&self, request: &flock_client::Request) -> flock_client::Result<flock_client::Exchanged> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.send(request)
        }
        fn certificate(&self) -> Option<&str> {
            self.0.certificate()
        }
    }
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Each is enrolled with by its own key.
    let client = |helper: String, address: String, fingerprint: &str| {
        let store = library_helper.store.clone();
        let helper_is_archives = helper == HELPER;
        let key = Arc::new(move || store.data(&connect_path(&helper)).ok().flatten().and_then(|d| ConnectKey::decode(&d).ok()));
        let count = if helper_is_archives { asked.clone() } else { Arc::default() };
        let https = flock_client::PinnedHttps::new(vec![address], fingerprint, std::time::Duration::from_secs(10));
        Arc::new(flock_client::Client::new(Arc::new(Counting(https, count)), DEVICE, "Sam's phone", None, Some(key)))
    };
    let of_library = client("9A8B7C6D-1111-4222-8333-444455556666".into(), library_running.address.to_string(), &library_running.fingerprint);
    let of_archive = client(HELPER.into(), archive_running.address.to_string(), &archive_running.fingerprint);
    let cache = temp.0.join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    let cache = LocalStore::open(&cache).unwrap();
    let never = std::sync::atomic::AtomicBool::new(false);

    let alone = ServerSource::new(of_library.clone());
    assert_eq!(browse(&alone, &cache, &never).unwrap().photos(), 1);
    assert!(alone.archive().unwrap().is_none(), "the library's server serves none");

    let both = ServerSource::with_archive_on(of_library.clone(), of_archive.clone());
    assert_eq!(browse(&both, &cache, &never).unwrap().photos(), 1);
    let beside = browse_archive(&both.archive().unwrap().unwrap(), &cache, &never);
    assert_eq!((beside.id.as_deref(), beside.photos(), beside.indexed()), (Some(id), 1, 1), "{:?}", beside.index_problems);
    assert!(beside.readiness.as_ref().is_some_and(|readiness| readiness.ready), "as its own server says");
    let source = both.archive().unwrap().unwrap().source;
    assert_eq!(source.read("2023/a.jpg", 0, 1 << 20).unwrap().unwrap(), swept);
    assert_eq!(both.read("2023/a.jpg", 0, 1 << 20).unwrap().unwrap(), filed);

    // One held while the library is read again is as ready as its server last said.
    browse(&both, &cache, &never).unwrap();
    assert!(source.readiness().is_some_and(|readiness| readiness.ready));
    // Its server is asked anew after that, once.
    let asks = || {
        let before = asked.load(std::sync::atomic::Ordering::SeqCst);
        both.archive().unwrap().unwrap();
        asked.load(std::sync::atomic::Ordering::SeqCst) - before
    };
    assert_eq!((asks(), asks()), (1, 0));
    std::fs::write(archive.join("2023/b.jpg"), jpeg(640, 480)).unwrap();
    archive_helper.pass().unwrap();
    assert_eq!(browse_archive(&both.archive().unwrap().unwrap(), &cache, &never).photos(), 2);

    // Out of reach, the Archive is an error and the library still reads.
    let nowhere = client(HELPER.into(), "127.0.0.1:1".into(), &archive_running.fingerprint);
    let away = ServerSource::with_archive_on(of_library, nowhere);
    assert_eq!(browse(&away, &cache, &never).unwrap().photos(), 1);
    assert!(away.archive().is_err());
}

/// Enrols, carrying `token` as the apps do when they hold one.
fn enrol_as(client: &Client, key: &ConnectKey, device: &str, name: &str, token: Option<&str>) -> Enrolled {
    let hello = Hello::decode(&client.get(paths::HELLO, None).body).unwrap();
    let answer = client.post(paths::ENROL, token, &EnrolRequest::new(key, &hello.nonce, device, name).to_json());
    Enrolled::decode(&answer.body).unwrap_or_else(|_| panic!("{} {}", answer.code, String::from_utf8_lossy(&answer.body)))
}

const MAC: &str = "11111111-E5F6-4711-8899-AABBCCDDEEFF";
const VISITOR: &str = "22222222-E5F6-4711-8899-AABBCCDDEEFF";

fn empty() -> Json {
    Json::parse(b"{}").unwrap()
}

/// A running server with its status page's owner, and the library's key.
fn approving(name: &str) -> (Temp, Helper, photoflock_server::api::Running, Arc<photoflock_server::owner::Owner>, ConnectKey) {
    let temp = temp(name);
    std::fs::write(temp.0.join("photos/a.jpg"), jpeg(600, 400)).unwrap();
    let mut helper = helper(&temp.0);
    helper.config.remote = Some(photoflock_server::remote::RemoteConfig { relays: vec![], port: 0, portmap: false });
    helper.pass().unwrap();
    let owner = Arc::new(photoflock_server::owner::Owner::open(&temp.0.join("data/owner.sqlite"), helper.clock(), |_| {}).unwrap());
    let console = photoflock_server::api::Console { owner: owner.clone(), port: 8787 };
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), Some(console), |_| {}).unwrap();
    let key = ConnectKey::decode(&helper.store.data(&connect_path(HELPER)).unwrap().unwrap()).unwrap();
    (temp, helper, running, owner, key)
}

fn devices(client: &Client, token: &str) -> DeviceList {
    DeviceList::decode(&client.get(paths::DEVICES, Some(token)).body).unwrap()
}

#[test]
fn a_new_device_reads_at_home_and_manages_nothing_until_it_is_allowed() {
    let (_temp, _helper, running, _, key) = approving("waiting");
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    assert_eq!(mac.approved, Some(true), "the first device");
    let visitor = enrol_as(&client, &key, VISITOR, "Kitchen phone", None);
    assert_eq!(visitor.approved, Some(false));

    // It reads as before.
    let info = Info::decode(&client.get(paths::INFO, Some(&visitor.token)).body).unwrap();
    assert_eq!((info.approved, info.waiting), (Some(false), 0), "and isn't told who else waits");
    assert_eq!(client.get(&archive(paths::FolderRoute::Listing), Some(&visitor.token)).code, 200);
    // Nothing that manages the server, itself or another device.
    let id = devices(&client, &mac.token).devices[0].id.clone();
    let itself = DeviceAction { id: id.clone() }.to_json();
    assert_eq!(code(&client.get(paths::DEVICES, Some(&visitor.token))), ErrorCode::NotApproved);
    for path in [paths::CONSOLE, paths::PAIRING, paths::DEVICES_ALLOW, paths::DEVICES_REMOVE, paths::DEVICES_REVIEWED] {
        assert_eq!(code(&client.post(path, Some(&visitor.token), &itself)), ErrorCode::NotApproved, "{path}");
        assert_eq!(client.post(path, None, &itself).code, 401, "{path}");
    }

    // An allowed device sees it and allows it; its token goes on working.
    let info = Info::decode(&client.get(paths::INFO, Some(&mac.token)).body).unwrap();
    assert_eq!((info.approved, info.waiting, info.review), (Some(true), 1, false));
    let list = DeviceList::decode(&client.post(paths::DEVICES_ALLOW, Some(&mac.token), &itself).body).unwrap();
    let allowed = list.devices.iter().find(|d| d.id == VISITOR).unwrap();
    assert_eq!((allowed.state, allowed.how, allowed.by.as_deref()), (DeviceState::Allowed, Some(AllowedHow::Device), Some("Sam's Mac")));
    assert_eq!(client.post(paths::CONSOLE, Some(&visitor.token), &empty()).code, 200);
    assert_eq!(code(&client.post(paths::DEVICES_ALLOW, Some(&mac.token), &itself)), ErrorCode::NotFound, "allowed once");
}

#[test]
fn enrolling_as_an_allowed_device_neither_takes_its_place_nor_shuts_it_out() {
    let (_temp, _helper, running, _, key) = approving("impostor");
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    assert_eq!(client.get(paths::INFO, Some(&mac.token)).code, 200);
    // By the library's key alone, as the Mac: it waits, and says so.
    let impostor = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    assert_eq!(impostor.approved, Some(false));
    let with_wrong_token = enrol_as(&client, &key, MAC, "Sam's Mac", Some(&"f".repeat(64)));
    assert_eq!(with_wrong_token.approved, Some(false));
    let list = devices(&client, &mac.token);
    assert_eq!(list.devices.len(), 3);
    assert!(list.devices[0].replaces && list.devices[0].same_name && list.devices[0].state == DeviceState::Waiting);
    // Another device's token doesn't make it the Mac.
    let visitor = enrol_as(&client, &key, VISITOR, "Kitchen phone", None);
    let borrowed = enrol_as(&client, &key, MAC, "Sam's Mac", Some(&visitor.token));
    assert_eq!(borrowed.approved, Some(false));

    // Removing the impostors leaves the Mac, which stays able to enrol.
    for id in devices(&client, &mac.token).devices.into_iter().filter(|d| d.replaces).map(|d| d.id) {
        assert_eq!(client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id }.to_json()).code, 200);
    }
    for removed in [&impostor, &with_wrong_token, &borrowed] {
        assert_eq!(code(&client.get(paths::INFO, Some(&removed.token))), ErrorCode::Revoked);
    }
    // The Mac itself, renamed: allowed as it was, with a new token.
    let renamed = enrol_as(&client, &key, MAC, "Studio Mac", Some(&mac.token));
    assert_eq!(renamed.approved, Some(true));
    assert_eq!(client.post(paths::CONSOLE, Some(&renamed.token), &empty()).code, 200);
    assert_eq!(client.get(paths::INFO, Some(&mac.token)).code, 401, "ended by the new one's use");

    // The Mac set up again without its token waits, and takes its old place once allowed.
    let again = enrol_as(&client, &key, MAC, "Studio Mac", None);
    let id = devices(&client, &renamed.token).devices.iter().find(|d| d.replaces).unwrap().id.clone();
    assert_eq!(client.post(paths::DEVICES_ALLOW, Some(&renamed.token), &DeviceAction { id }.to_json()).code, 200);
    assert_eq!(client.get(paths::INFO, Some(&renamed.token)).code, 401);
    assert_eq!(devices(&client, &again.token).devices.iter().filter(|d| d.id == MAC).count(), 1);
}

#[test]
fn what_was_looked_at_is_what_is_allowed() {
    let (_temp, _helper, running, _, key) = approving("swapped");
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    let shown = devices(&client, &mac.token).devices[0].id.clone();
    // Asking again as itself, unchanged, keeps the place; another in its place, or itself under another name, doesn't.
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", Some(&phone.token));
    assert_eq!(devices(&client, &mac.token).devices[0].id, shown);
    enrol_as(&client, &key, DEVICE, "Kitchen phone", Some(&phone.token));
    assert_eq!(code(&client.post(paths::DEVICES_ALLOW, Some(&mac.token), &DeviceAction { id: shown }.to_json())), ErrorCode::NotFound);
    assert_eq!(devices(&client, &mac.token).devices[0].state, DeviceState::Waiting);
}

#[test]
fn removing_a_device_ends_what_it_was_given() {
    let (_temp, _helper, running, owner, key) = approving("removed");
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let visitor = enrol_as(&client, &key, VISITOR, "Kitchen phone", None);
    let id = devices(&client, &mac.token).devices[0].id.clone();
    client.post(paths::DEVICES_ALLOW, Some(&mac.token), &DeviceAction { id }.to_json());
    // While allowed, it signs a browser in, which signs in another, and asks for a pairing code and one more link.
    let ticket = || {
        let link = ConsoleLink::decode(&client.post(paths::CONSOLE, Some(&visitor.token), &empty()).body).unwrap();
        link.path.rsplit_once('=').unwrap().1.to_string()
    };
    let browser = owner.ticket_sign_in(&ticket()).unwrap().unwrap();
    let (code_shown, _) = owner.new_pairing_code(owner.session(&browser).unwrap()).unwrap();
    let second = owner.code_sign_in(&code_shown, None).unwrap();
    let unused = ticket();
    let pairing = PairingKey::decode(&client.post(paths::PAIRING, Some(&visitor.token), &empty()).body).unwrap();
    let page = photoflock_server::server::Server {
        status: Arc::new(photoflock_server::status::Status::new(HELPER, "DiskStation", NOW)),
        owner: owner.clone(),
        hosts: vec![],
        clock: Arc::new(|| NOW),
        access: Some(running.access.clone()),
        keys: Some(running.keys.clone()),
        link: None,
        undecided: false,
        inboxes: None,
    };
    let acts = |session: &str| {
        use photoflock_server::http::{Handler, Request};
        let bearer = format!("Bearer {session}");
        let mut request = Request::new(
            "POST",
            "/api/devices/reviewed",
            &[("Host", "192.168.1.10:8787"), ("Content-Type", "application/json"), ("Authorization", &bearer)],
        );
        request.body = b"{}".to_vec();
        page.handle(&request).code
    };
    assert_eq!((acts(&browser), acts(&second)), (200, 200));

    assert_eq!(client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id: VISITOR.into() }.to_json()).code, 200);
    assert_eq!((acts(&browser), acts(&second)), (401, 401), "its browser, and the one that let in");
    assert_eq!(acts(&owner.ticket_sign_in(&unused).unwrap().unwrap()), 401, "a link not used yet");
    let handed_on = ConnectKey { helper: HELPER.into(), key_id: pairing.key_id, secret: pairing.secret, created_at: 0 };
    assert_eq!(code(&enrol(&client, &handed_on, "33333333")), ErrorCode::StaleKey, "a pairing code it showed");
    assert!(devices(&client, &mac.token).devices.iter().all(|d| d.name != "Kitchen phone"), "off the list");
    assert_eq!(code(&client.get(paths::INFO, Some(&visitor.token))), ErrorCode::Revoked);

    // Back under another ID it waits like any new one. As itself it's allowed by the token it had, and its old browser
    // stays signed out.
    assert_eq!(enrol_as(&client, &key, "44444444", "Hall phone", None).approved, Some(false));
    let again = devices(&client, &mac.token).devices.into_iter().find(|d| d.name == "Kitchen phone").unwrap();
    assert!(again.again && again.state == DeviceState::Waiting);
    client.post(paths::DEVICES_ALLOW, Some(&mac.token), &DeviceAction { id: again.id }.to_json());
    assert_eq!(client.get(paths::INFO, Some(&visitor.token)).code, 200);
    assert_eq!(acts(&browser), 401);
    // The log code signs the owner in whatever the devices are.
    assert_eq!(client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id: MAC.into() }.to_json()).code, 200, "even itself");
    assert_eq!(enrol_as(&client, &key, "55555555", "New Mac", None).approved, Some(false), "no second first device");
    assert_eq!(acts(&owner.code_sign_in(&owner.log_code_for_test(), None).unwrap()), 200);
}

#[test]
fn a_pairing_code_from_an_allowed_device_allows() {
    let (_temp, _helper, running, _, key) = approving("paired");
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let pairing = PairingKey::decode(&client.post(paths::PAIRING, Some(&mac.token), &empty()).body).unwrap();
    let handed_on = ConnectKey { helper: HELPER.into(), key_id: pairing.key_id, secret: pairing.secret, created_at: 0 };
    assert_eq!(enrol_as(&client, &handed_on, DEVICE, "Sam's iPhone", None).approved, Some(true));
    let phone = devices(&client, &mac.token).devices.into_iter().find(|d| d.id == DEVICE).unwrap();
    assert_eq!((phone.how, phone.by.as_deref()), (Some(AllowedHow::Paired), Some("Sam's Mac")));
}

/// Whoever has the server's own files allows a device with them.
#[test]
fn someone_with_the_servers_files_allows_a_device() {
    let (temp, _helper, running, _, key) = approving("machine");
    let client = Client::new(running.address, &running.fingerprint);
    enrol_as(&client, &key, VISITOR, "Kitchen phone", None);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    assert_eq!(mac.approved, Some(false), "someone else was first");
    let folder = temp.0.join("data/allow-devices");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(sha256_hex(mac.token.as_bytes())), b"").unwrap();
    let info = Info::decode(&client.get(paths::INFO, Some(&mac.token)).body).unwrap();
    assert_eq!(info.approved, Some(true));
    assert!(std::fs::read_dir(&folder).unwrap().next().is_none(), "used up");
    let list = devices(&client, &mac.token);
    assert_eq!(list.devices.iter().find(|d| d.id == MAC).unwrap().how, Some(AllowedHow::Machine));
}

#[test]
fn away_from_home_only_an_allowed_device_is_answered() {
    use common::remote_client::exchange;
    use iroh::endpoint::presets;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    let (_temp, helper, running, _, key) = approving("away");
    a_library(&helper);
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let visitor = enrol_as(&client, &key, VISITOR, "Kitchen phone", None);
    let id = devices(&client, &mac.token).devices[0].id.clone();
    let started = running.remote.as_ref().unwrap();
    let port = started.endpoint.bound_sockets().into_iter().find(|a| a.is_ipv4()).unwrap().port();
    let address = EndpointAddr::from_parts(started.id.parse().unwrap(), [TransportAddr::Ip(std::net::SocketAddr::from(([127, 0, 0, 1], port)))]);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    // One connection: an unallowed device's holds a stranger's place, and there are two for one network.
    let device = runtime.block_on(async { Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap() });
    let connection = runtime.block_on(async { device.connect(address, REMOTE_ALPN.as_bytes()).await.unwrap() });
    let ask = |token: &str, method: &'static str, target: String, body: Json| {
        let (token, connection) = (token.to_string(), connection.clone());
        runtime.block_on(async move {
            let body = if method == "GET" { String::new() } else { body.to_compact() };
            exchange(&connection, method, &target, Some(&token), body.as_bytes(), 1 << 22).await.unwrap()
        })
    };
    let dialled = device.id().to_string();
    let device_proof = |key: Option<String>| DeviceProofRequest { nonce: "0".repeat(64), key }.to_json();
    let reads = || {
        let thumbnails = ThumbnailsRequest { digests: vec![] }.to_json();
        let previews = PreviewsRequest { digests: vec![] }.to_json();
        let proof = RemoteProofRequest { nonce: "0".repeat(64) }.to_json();
        [
            ("GET", paths::INFO.to_string(), empty()),
            ("GET", archive(paths::FolderRoute::Listing), empty()),
            ("GET", format!("{}?path=a.jpg", archive(paths::FolderRoute::Original)), empty()),
            ("GET", paths::folder(Folder::Library, paths::FolderRoute::DataListing), empty()),
            ("POST", paths::THUMBNAILS.to_string(), thumbnails),
            ("POST", paths::PREVIEWS.to_string(), previews),
            ("POST", paths::REMOTE_PROOF.to_string(), proof),
            ("POST", paths::DEVICE_PROOF.to_string(), device_proof(Some(dialled.clone()))),
            ("POST", paths::EDITS.to_string(), edits(0, vec![]).to_json()),
        ]
    };
    for (method, target, body) in reads() {
        let answer = ask(&visitor.token, method, target.clone(), body);
        assert_eq!((answer.code, code(&answer)), (403, ErrorCode::NotApproved), "{target}");
    }
    // An allowed device reads, and manages nothing from away.
    assert_eq!(ask(&mac.token, "GET", archive(paths::FolderRoute::Listing), empty()).code, 200);
    // Its proof is for the key it dialled with and says it was away; another key, or none, gets none from here.
    let proof = DeviceProof::decode(&ask(&mac.token, "POST", paths::DEVICE_PROOF.into(), device_proof(Some(dialled.clone()))).body).unwrap();
    assert_eq!((proof.device.as_str(), &proof.endpoint, proof.from), (MAC, &started.id, Some(AskedFrom::Away)));
    for key in [Some("a".repeat(64)), Some(started.id.clone()), None] {
        let answer = ask(&mac.token, "POST", paths::DEVICE_PROOF.into(), device_proof(key.clone()));
        assert_eq!(code(&answer), ErrorCode::BadRequest, "{key:?}");
    }
    // At home, for any key but the server's own, to an allowed device only.
    assert!(Hello::decode(&client.get(paths::HELLO, None).body).unwrap().device_proof);
    let at_home = |token: &str, key: Option<String>| client.post(paths::DEVICE_PROOF, Some(token), &device_proof(key));
    assert_eq!(DeviceProof::decode(&at_home(&mac.token, Some(dialled.clone())).body).unwrap().from, Some(AskedFrom::Home));
    assert_eq!(DeviceProof::decode(&at_home(&mac.token, None).body).unwrap().from, None);
    assert_eq!(code(&at_home(&mac.token, Some(started.id.clone()))), ErrorCode::BadRequest);
    assert_eq!(code(&at_home(&visitor.token, None)), ErrorCode::NotApproved);
    assert_eq!(code(&at_home(&visitor.token, Some(dialled.clone()))), ErrorCode::NotApproved);
    let action = DeviceAction { id: id.clone() }.to_json();
    for path in [paths::DEVICES_ALLOW, paths::DEVICES_REMOVE, paths::PAIRING] {
        assert_eq!(code(&ask(&mac.token, "POST", path.into(), action.clone())), ErrorCode::BadRequest, "{path}");
    }
    assert_eq!(devices(&client, &mac.token).devices[0].state, DeviceState::Waiting);
    // Allowed at home, the same token works away; removed, it stops.
    client.post(paths::DEVICES_ALLOW, Some(&mac.token), &action);
    // A list of changes too, however long.
    let long = edits(0, (0..MOST).map(|n| rating(n, 3)).collect());
    let answer = ask(&visitor.token, "POST", paths::EDITS.into(), long.to_json());
    assert!(EditsFiled::decode(&answer.body).unwrap().filed);
    let changes = helper.store.data(&format!("edits/{VISITOR}.json")).unwrap().unwrap();
    assert_eq!(Envelope::decode(&changes).unwrap().value.get("changes").unwrap().as_array().unwrap().len(), MOST as usize);
    assert_eq!(ask(&visitor.token, "GET", paths::INFO.into(), empty()).code, 200);
    client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id: VISITOR.into() }.to_json());
    // And what it asks for from away shows it as one that wants to connect again.
    for (method, target, body) in reads() {
        let answer = ask(&visitor.token, method, target.clone(), body);
        assert_eq!((answer.code, code(&answer)), (403, ErrorCode::Revoked), "{target}");
    }
    assert!(devices(&client, &mac.token).devices[0].again);
}

// ---- Changes made on a phone ----

const LIBRARY: &str = "9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d";
const MOST: i64 = flock_format::phone_edits::MOST_CHANGES as i64;

/// Makes the helper's folder a library (`library.json`).
fn a_library(helper: &Helper) {
    let value = Json::parse(format!(r#"{{"libraryID":"{LIBRARY}"}}"#).as_bytes()).unwrap();
    let path = helper.config.library.join("library.json");
    std::fs::write(path, Envelope::new("library", "library", 1, NOW, "mac", value).encode()).unwrap();
}

fn rating(n: i64, stars: i64) -> Json {
    let text = format!(
        r#"{{"id":"00000000-0000-4000-8000-{n:012x}","root":"library","path":"2026/Lake Days/IMG_{n}.jpg","rating":{stars},"changedAt":"2026-01-02T03:04:05Z"}}"#
    );
    Json::parse(text.as_bytes()).unwrap()
}

fn edits(base: i64, changes: Vec<Json>) -> EditsRequest {
    EditsRequest { base, library: LIBRARY.into(), changes: Json::Array(changes) }
}

#[test]
fn a_devices_changes_are_filed_under_its_own_id_and_nowhere_else() {
    let (temp, helper, running, _, key) = approving("edits");
    a_library(&helper);
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    let send = |token: &str, request: &EditsRequest| client.post(paths::EDITS, Some(token), &request.to_json());
    let filed = |answer: Answer| EditsFiled::decode(&answer.body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&answer.body)));
    let list = || helper.store.data(&format!("edits/{DEVICE}.json")).unwrap().map(|d| Envelope::decode(&d).unwrap());
    let info = |token: &str| Info::decode(&client.get(paths::INFO, Some(token)).body).unwrap().edits;

    // Not without a token, nor while it waits to be allowed.
    let one = edits(0, vec![rating(1, 4)]);
    assert_eq!(client.post(paths::EDITS, None, &one.to_json()).code, 401);
    assert_eq!(code(&send(&phone.token, &one)), ErrorCode::NotApproved);
    assert_eq!((info(&phone.token), info(&mac.token)), (Some(false), Some(true)));
    assert!(list().is_none() && !temp.0.join("library/.photoflock/edits").exists());
    let id = devices(&client, &mac.token).devices[0].id.clone();
    client.post(paths::DEVICES_ALLOW, Some(&mac.token), &DeviceAction { id }.to_json());

    let before = walk(&temp.0.join("library"));
    assert_eq!(filed(send(&phone.token, &one)), EditsFiled { filed: true, revision: 1, dates: Default::default() });
    let written: Vec<String> = walk(&temp.0.join("library")).into_iter().filter(|p| !before.contains(p)).collect();
    assert_eq!(written.len(), 1, "one file, its own: {written:?}");
    let first = list().unwrap();
    assert_eq!((first.kind.as_str(), first.id.as_str(), first.revision, first.modified_by.as_str()), ("photoEdits", DEVICE, 1, HELPER));
    assert_eq!(first.value.get("name").and_then(Json::as_str), Some("Sam's iPhone"), "as the server knows it");
    assert_eq!(first.value.get("changes"), Some(&one.changes));

    // The same list sent again (its answer was lost) is the one there is; another made from an older one isn't filed.
    assert_eq!(filed(send(&phone.token, &one)).revision, 1);
    assert_eq!(filed(send(&phone.token, &edits(1, vec![rating(2, 5)]))).revision, 2);
    let late = filed(send(&phone.token, &one));
    assert_eq!((late.filed, late.revision), (false, 2), "delayed on its way: what was withdrawn stays so");
    assert_eq!(list().unwrap().value.get("changes"), Some(&Json::Array(vec![rating(2, 5)])));

    // What isn't a list, or is for another library, changes nothing.
    let elsewhere = EditsRequest { library: "0b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d".into(), ..edits(2, vec![]) };
    assert_eq!(code(&send(&phone.token, &elsewhere)), ErrorCode::NotFound);
    let outside = Json::parse(rating(3, 1).to_compact().replace("2026/Lake Days", "../..").as_bytes()).unwrap();
    assert_eq!(code(&send(&phone.token, &edits(2, vec![outside]))), ErrorCode::BadRequest);
    assert_eq!(code(&send(&phone.token, &edits(2, (0..=MOST).map(|n| rating(n, 1)).collect()))), ErrorCode::BadRequest);
    assert_eq!(client.get(paths::EDITS, Some(&phone.token)).code, 404, "only sent");
    assert_eq!(list().unwrap().revision, 2);

    // One a newer server wrote isn't written over; a damaged one is.
    let path = temp.0.join(format!("library/.photoflock/edits/{DEVICE}.json"));
    let mut newer = list().unwrap();
    newer.format = 3;
    std::fs::write(&path, newer.encode()).unwrap();
    assert_eq!(code(&send(&phone.token, &edits(2, vec![]))), ErrorCode::BadRequest);
    std::fs::write(&path, b"{\"half\":").unwrap();
    assert_eq!(filed(send(&phone.token, &edits(2, vec![]))).revision, 0);
    assert_eq!(filed(send(&phone.token, &edits(0, vec![]))).revision, 1);
}

#[test]
fn only_a_device_that_may_send_changes_has_a_long_body_read() {
    let (_temp, helper, running, _, key) = approving("edits-long");
    a_library(&helper);
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    let long = edits(0, (0..MOST).map(|n| rating(n, 3)).collect()).to_json();
    assert!(long.to_compact().len() > 512 * 1024);
    assert_eq!(client.post(paths::EDITS, Some(&mac.token), &long).code, 200);
    // Refused by its head, with the reason a short one gets.
    assert_eq!(code(&client.post(paths::EDITS, None, &long)), ErrorCode::Token);
    assert_eq!(code(&client.post(paths::EDITS, Some(&phone.token), &long)), ErrorCode::NotApproved);
    client.post(paths::DEVICES_EDITS, Some(&mac.token), &DeviceEdits { id: MAC.into(), edits: false }.to_json());
    assert_eq!(code(&client.post(paths::EDITS, Some(&mac.token), &long)), ErrorCode::EditsOff);
    // No other request has a long one. The connection may close on what's still being sent.
    let sent = client.send("POST", paths::THUMBNAILS, Some(&mac.token), &[], long.to_compact().as_bytes());
    assert!(sent.as_ref().map_or(true, |answer| answer.code == 413), "{:?}", sent.map(|a| a.code));
    assert!(helper.store.data(&format!("edits/{DEVICE}.json")).unwrap().is_none());
}

#[test]
fn changes_are_switched_off_for_one_device_and_stay_off() {
    let (_temp, helper, running, _, key) = approving("edits-off");
    a_library(&helper);
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    let switch = |token: &str, edits: bool| client.post(paths::DEVICES_EDITS, Some(token), &DeviceEdits { id: DEVICE.into(), edits }.to_json());
    let allow = || {
        let id = devices(&client, &mac.token).devices.into_iter().find(|d| d.state == DeviceState::Waiting).unwrap().id;
        client.post(paths::DEVICES_ALLOW, Some(&mac.token), &DeviceAction { id }.to_json());
    };
    let shown = || devices(&client, &mac.token).devices.into_iter().find(|d| d.id == DEVICE).unwrap().edits;
    let send = |base: i64, n: i64| client.post(paths::EDITS, Some(&phone.token), &edits(base, vec![rating(n, 4)]).to_json());
    assert_eq!(code(&switch(&phone.token, true)), ErrorCode::NotApproved);
    assert_eq!(code(&switch(&mac.token, false)), ErrorCode::NotFound, "only an allowed one has a switch");
    allow();
    assert_eq!(shown(), Some(true));
    assert_eq!(send(0, 1).code, 200);
    let list = DeviceList::decode(&switch(&mac.token, false).body).unwrap();
    assert_eq!(list.devices.iter().find(|d| d.id == DEVICE).unwrap().edits, Some(false));
    assert_eq!(code(&send(1, 2)), ErrorCode::EditsOff);
    let info = Info::decode(&client.get(paths::INFO, Some(&phone.token)).body).unwrap();
    assert_eq!((info.approved, info.edits), (Some(true), Some(false)), "it still reads");
    let kept = Envelope::decode(&helper.store.data(&format!("edits/{DEVICE}.json")).unwrap().unwrap()).unwrap();
    assert_eq!(kept.revision, 1, "what it sent stays");
    // Neither removing it and allowing it again, nor a pairing code, switches them on.
    client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id: DEVICE.into() }.to_json());
    client.get(paths::INFO, Some(&phone.token));
    allow();
    assert_eq!(shown(), Some(false));
    let pairing = PairingKey::decode(&client.post(paths::PAIRING, Some(&mac.token), &empty()).body).unwrap();
    let handed_on = ConnectKey { helper: HELPER.into(), key_id: pairing.key_id, secret: pairing.secret, created_at: 0 };
    enrol_as(&client, &handed_on, DEVICE, "Sam's iPhone", None);
    assert_eq!(shown(), Some(false));
    switch(&mac.token, true);
    assert_eq!(shown(), Some(true));
}

#[test]
fn a_removed_devices_changes_are_withdrawn_and_its_list_deleted_later() {
    let (temp, helper, running, _, key) = approving("edits-removed");
    a_library(&helper);
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    let id = devices(&client, &mac.token).devices[0].id.clone();
    client.post(paths::DEVICES_ALLOW, Some(&mac.token), &DeviceAction { id }.to_json());
    for token in [&mac.token, &phone.token] {
        assert_eq!(client.post(paths::EDITS, Some(token), &edits(0, vec![rating(1, 4)]).to_json()).code, 200);
    }
    // A list of a device this server never knew is another server's business.
    let folder = temp.0.join("library/.photoflock/edits");
    std::fs::copy(folder.join(format!("{DEVICE}.json")), folder.join("UNKNOWN.json")).unwrap();
    let time = Arc::new(AtomicI64::new(flock_format::time::now()));
    let ticking = time.clone();
    let edits_of = photoflock_server::edits::Edits::new(
        HELPER,
        helper.library.clone(),
        running.access.clone(),
        Arc::new(move || ticking.load(Ordering::SeqCst)),
    );
    let list = |device: &str| {
        let data = helper.store.data(&format!("edits/{device}.json")).unwrap()?;
        let list = Envelope::decode(&data).unwrap();
        Some((list.revision, list.value.get("changes").unwrap().as_array().unwrap().len()))
    };
    assert_eq!(edits_of.retire(), Ok(0));
    client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id: DEVICE.into() }.to_json());
    assert_eq!(edits_of.retire(), Ok(1));
    assert_eq!((list(DEVICE), list(MAC), list("UNKNOWN")), (Some((2, 0)), Some((1, 1)), Some((1, 1))));
    assert_eq!(edits_of.retire(), Ok(0));
    time.fetch_add(29 * DAY, Ordering::SeqCst);
    assert_eq!((edits_of.retire(), list(DEVICE)), (Ok(0), Some((2, 0))));
    time.fetch_add(DAY, Ordering::SeqCst);
    assert_eq!((edits_of.retire(), list(DEVICE)), (Ok(1), None));
    assert_eq!(list(MAC), Some((1, 1)));
}

/// Away from home a connection has five seconds to show it's a device's: the head of a list does, however long the list
/// then takes to arrive.
#[test]
fn a_long_list_may_take_its_time_as_a_connections_first_request() {
    use iroh::endpoint::presets;
    use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
    let (_temp, helper, running, _, key) = approving("edits-slow");
    a_library(&helper);
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let started = running.remote.as_ref().unwrap();
    let port = started.endpoint.bound_sockets().into_iter().find(|a| a.is_ipv4()).unwrap().port();
    let address = EndpointAddr::from_parts(started.id.parse().unwrap(), [TransportAddr::Ip(std::net::SocketAddr::from(([127, 0, 0, 1], port)))]);
    let body = edits(0, (0..MOST).map(|n| rating(n, 3)).collect()).to_json().to_compact();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let answer = runtime.block_on(async {
        let device = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap();
        let connection = device.connect(address, REMOTE_ALPN.as_bytes()).await.unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let head = format!("POST {} HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n", paths::EDITS, mac.token, body.len());
        send.write_all(head.as_bytes()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5_500)).await;
        send.write_all(body.as_bytes()).await.unwrap();
        send.finish().unwrap();
        String::from_utf8(recv.read_to_end(1 << 16).await.unwrap()).unwrap()
    });
    assert!(answer.starts_with("HTTP/1.1 200") && answer.contains(r#""filed":true"#), "{answer}");
}

/// A removed device reads nothing, at home either, until someone allows it again: whatever it asks for, and however it
/// comes back. A code from an allowed device lets it in as it does a new one.
#[test]
fn a_removed_device_reads_nothing_until_it_is_allowed_again() {
    let (_temp, _helper, running, _, key) = approving("again");
    let client = Client::new(running.address, &running.fingerprint);
    let mac = enrol_as(&client, &key, MAC, "Sam's Mac", None);
    let phone = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    assert_eq!(client.get(&archive(paths::FolderRoute::Listing), Some(&phone.token)).code, 200);
    let id = devices(&client, &mac.token).devices[0].id.clone();
    client.post(paths::DEVICES_REMOVE, Some(&mac.token), &DeviceAction { id }.to_json());
    let back = enrol_as(&client, &key, DEVICE, "Sam's iPhone", None);
    assert_eq!(back.approved, Some(false));
    let action = DeviceAction { id: DEVICE.into() }.to_json();
    for token in [&phone.token, &back.token] {
        for target in [
            paths::INFO.to_string(),
            paths::DEVICES.into(),
            archive(paths::FolderRoute::Listing),
            format!("{}?path=a.jpg", archive(paths::FolderRoute::Original)),
            paths::folder(Folder::Library, paths::FolderRoute::DataListing),
        ] {
            assert_eq!(code(&client.get(&target, Some(token))), ErrorCode::Revoked, "{target}");
        }
        for path in
            [paths::THUMBNAILS, paths::PREVIEWS, paths::REMOTE_PROOF, paths::DEVICE_PROOF, paths::CONSOLE, paths::PAIRING, paths::DEVICES_ALLOW]
        {
            assert_eq!(code(&client.post(path, Some(token), &action)), ErrorCode::Revoked, "{path}");
        }
    }
    let pairing = PairingKey::decode(&client.post(paths::PAIRING, Some(&mac.token), &empty()).body).unwrap();
    let handed_on = ConnectKey { helper: HELPER.into(), key_id: pairing.key_id, secret: pairing.secret, created_at: 0 };
    let paired = enrol_as(&client, &handed_on, DEVICE, "Sam's iPhone", None);
    assert_eq!(paired.approved, Some(true));
    assert_eq!(client.get(&archive(paths::FolderRoute::Listing), Some(&paired.token)).code, 200);
    assert_eq!(client.get(paths::INFO, Some(&phone.token)).code, 401, "its old tokens are nobody's");
    let info = Info::decode(&client.get(paths::INFO, Some(&mac.token)).body).unwrap();
    assert_eq!((devices(&client, &mac.token).devices.len(), info.waiting), (2, 0));
}
