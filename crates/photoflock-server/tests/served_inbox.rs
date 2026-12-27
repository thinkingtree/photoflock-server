//! The Inbox through the API: one in the library's Dropbox account (an in-memory one, `mock`) and one on this machine's
//! disks, listed, opened and pictured for enrolled devices alone, each by its own ID, and nothing outside them.

#[allow(dead_code)]
#[path = "../../flock-dropbox/tests/mock/mod.rs"]
mod mock;

use flock_client::Transport;
use flock_format::browse_index::folder_layer_id;
use flock_format::envelope::Envelope;
use flock_format::hashes::{digest, sha256_hex};
use flock_format::json::Json;
use flock_protocol::http1::Answer;
use flock_protocol::*;
use photoflock_server::api::Running;
use photoflock_server::config::{Config, LibraryPhotos};
use photoflock_server::Helper;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MAC: &str = "0123456789abcdef0123456789abcdef";
const OTHER_MAC: &str = "fedcba9876543210fedcba9876543210";
const DEVICE: &str = "A1B2C3D4-E5F6-4711-8899-AABBCCDDEEFF";
const INBOX: &str = "/Camera Uploads";

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A photo with a capture date, different for each `n`.
fn photo(n: u8) -> Vec<u8> {
    let mut photo = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format/photos/clock.jpg")).unwrap();
    photo.extend_from_slice(&[n; 8]);
    photo
}

fn device(name: &str, inbox: &str) -> Json {
    Json::parse(format!(r#"{{"name":"{name}","folders":{{"unsorted":{inbox}}}}}"#).as_bytes()).unwrap()
}
fn dropbox_place(path: &str) -> String {
    format!(r#"{{"kind":"cloud","provider":"Dropbox","path":"{path}"}}"#)
}

/// A helper serving its API, with one device enrolled.
struct Setup {
    dropbox: mock::Mock,
    helper: Helper,
    running: Running,
    client: flock_client::PinnedHttps,
    token: String,
    temp: Temp,
}

/// With the library in the mock's `/Photos`, and one Mac whose Inbox is Camera Uploads, holding one photo.
fn setup(name: &str, change: impl FnOnce(&mut Config, &Path)) -> Setup {
    let temp = Temp(std::env::temp_dir().join(format!("photoflock-served-inbox-{name}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&temp.0);
    for folder in ["photos", "data", "inbox"] {
        std::fs::create_dir_all(temp.0.join(folder)).unwrap();
    }
    let dropbox = mock::Mock::start();
    let now = flock_format::time::now();
    {
        let mut state = dropbox.state.lock().unwrap();
        let library = Json::parse(br#"{"libraryID":"9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d"}"#).unwrap();
        state.put("/Photos/.photoflock/library.json", &Envelope::new("library", "library", 1, now, MAC, library).encode());
        state.put(&format!("{INBOX}/one.jpg"), &photo(1));
    }
    let settings = temp.0.join("settings.conf");
    std::fs::write(&settings, "").unwrap();
    let path = |folder: &str| temp.0.join(folder).display().to_string();
    let args = ["--photos", &path("photos"), "--data", &path("data"), "--config", &settings.display().to_string()].map(String::from);
    let mut config = Config::from_args(args.into_iter().chain(["--dropbox", "--no-status", "--no-api", "--once"].map(String::from))).unwrap();
    config.dropbox_endpoints = dropbox.endpoints.clone();
    config.dropbox_app_key = "test-app".into();
    config.library_photos_setting = LibraryPhotos::Off;
    config.other_folders = vec![INBOX.into()];
    config.bonjour = false;
    config.watch_inbox = false;
    config.dropbox_read_bytes = 1 << 30;
    change(&mut config, &temp.0);
    let mut helper = Helper::open(config).unwrap();
    let link = helper.link.clone().unwrap();
    let url = link.begin().unwrap();
    dropbox.allow(&url, "PASTED");
    link.finish("PASTED").unwrap();
    link.choose("/Photos").unwrap();
    let running = photoflock_server::api::start_for(&mut helper, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    let client = flock_client::PinnedHttps::new(vec![running.address.to_string()], &running.fingerprint, Duration::from_secs(10));
    let mut setup = Setup { dropbox, helper, running, client, token: String::new(), temp };
    setup.records(MAC, &dropbox_place("Camera Uploads"));
    setup.pass();
    let key = ConnectKey::decode(&setup.helper.store.data(&connect_path(&setup.helper.id)).unwrap().unwrap()).unwrap();
    let hello = Hello::decode(&setup.get(paths::HELLO).body).unwrap();
    let asked = EnrolRequest::new(&key, &hello.nonce, DEVICE, "Phone").to_json().to_compact();
    let mut request = flock_client::Request::new("POST", paths::ENROL).header("Content-Type", "application/json");
    request.body = asked.into_bytes();
    setup.token = Enrolled::decode(&setup.client.send(&request).unwrap().answer.body).unwrap().token;
    setup
}

impl Setup {
    fn pass(&mut self) -> photoflock_server::Report {
        self.helper.pass().unwrap()
    }
    fn has_layer(&self, id: &str) -> bool {
        !self.helper.store.names(&format!("index/{id}.base")).unwrap_or_default().is_empty()
    }
    /// A Mac records its Inbox.
    fn records(&self, mac: &str, inbox: &str) {
        let file = Envelope::new("device", mac, 1, flock_format::time::now(), mac, device("Mac", inbox)).encode();
        self.put(&format!("/Photos/.photoflock/devices/{mac}.json"), &file);
    }
    fn put(&self, path: &str, data: &[u8]) {
        self.dropbox.state.lock().unwrap().put(path, data);
    }
    fn ask(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> Answer {
        let mut request = flock_client::Request::new(method, target);
        if !self.token.is_empty() {
            request = request.header("Authorization", &format!("Bearer {}", self.token));
        }
        for (name, value) in headers {
            request = request.header(name, value);
        }
        self.client.send(&request).unwrap().answer
    }
    fn get(&self, target: &str) -> Answer {
        self.ask("GET", target, &[])
    }
    fn info(&self) -> Info {
        Info::decode(&self.get(paths::INFO).body).unwrap()
    }
    fn listing(&self, id: &str) -> Vec<ListingEntry> {
        let answer = self.get(&format!("{}?inbox={id}", route(paths::FolderRoute::Listing)));
        ListingPage::decode(&answer.body).unwrap_or_else(|_| panic!("{} {}", answer.code, String::from_utf8_lossy(&answer.body))).entries
    }
    fn names(&self, id: &str) -> Vec<String> {
        self.listing(id).into_iter().map(|e| e.path).collect()
    }
    fn original(&self, id: &str, path: &str) -> Answer {
        self.get(&original(id, path))
    }
    fn sent(&self) -> usize {
        self.dropbox.state.lock().unwrap().sent
    }
}

fn route(route: paths::FolderRoute) -> String {
    paths::folder(Folder::Inbox, route)
}
fn original(id: &str, path: &str) -> String {
    let path: String = path.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("{}?inbox={id}&path={path}", route(paths::FolderRoute::Original))
}
fn header<'a>(answer: &'a Answer, name: &str) -> Option<&'a str> {
    answer.header(name)
}
fn code(answer: &Answer) -> ErrorCode {
    ApiError::decode(&answer.body).unwrap_or_else(|_| panic!("{} {}", answer.code, String::from_utf8_lossy(&answer.body))).code
}

#[test]
fn an_inbox_in_dropbox_is_listed_opened_and_pictured() {
    let mut setup = setup("cloud", |_, _| {});
    let id = folder_layer_id(INBOX);
    let info = setup.info();
    let (folder, inbox) = info.inboxes().next().expect("found from the Mac's record, with no setting");
    assert_eq!((folder.files, folder.ready, folder.problem.as_deref(), inbox.id.as_str(), inbox.unread), (1, true, None, id.as_str(), 0));
    assert_eq!(inbox.place, Some(InboxPlace { provider: "Dropbox".into(), path: "Camera Uploads".into() }));

    let listed = setup.listing(&id);
    let bytes = photo(1);
    assert_eq!((listed.len(), listed[0].path.as_str(), listed[0].size), (1, "one.jpg", bytes.len() as i64));
    assert_eq!(listed[0].sha256, sha256_hex(&bytes));

    // Whole, in part, and only described.
    let whole = setup.original(&id, "one.jpg");
    let tag = format!("\"{}\"", sha256_hex(&bytes));
    assert_eq!((whole.code, &whole.body, header(&whole, "etag")), (200, &bytes, Some(tag.as_str())));
    let before = setup.sent();
    let part = setup.ask("GET", &original(&id, "one.jpg"), &[("Range", "bytes=10-19"), ("If-Range", &tag)]);
    assert_eq!((part.code, &part.body[..], setup.sent() - before), (206, &bytes[10..20], 10), "only the range is downloaded");
    assert_eq!(header(&part, "content-range"), Some(format!("bytes 10-19/{}", bytes.len()).as_str()));
    let other = setup.ask("GET", &original(&id, "one.jpg"), &[("Range", "bytes=10-19"), ("If-Range", "\"other\"")]);
    assert_eq!((other.code, other.body.len()), (200, bytes.len()), "never part of another version");
    let before = setup.sent();
    let head = setup.ask("HEAD", &original(&id, "one.jpg"), &[]);
    assert_eq!((head.code, header(&head, "content-length"), setup.sent()), (200, Some(bytes.len().to_string().as_str()), before));

    // Its thumbnail is there, and outlasts the passes that forget those no folder has any more.
    let sha256 = digest(&listed[0].sha256).unwrap();
    assert!(setup.helper.thumbnails.as_ref().unwrap().get(&sha256).is_some());
    let downloaded = setup.sent();
    setup.pass();
    setup.pass();
    assert!(setup.helper.thumbnails.as_ref().unwrap().get(&sha256).is_some());
    assert_eq!(setup.sent() - downloaded, 0, "no photo is downloaded again");
}

#[test]
fn photos_come_and_go_with_the_folder() {
    let mut setup = setup("changes", |_, _| {});
    let id = folder_layer_id(INBOX);
    let generation = setup.info().inboxes().next().unwrap().0.generation;
    setup.put(&format!("{INBOX}/two.jpg"), &photo(2));
    setup.helper.pass_folders(&[INBOX.to_string()]);
    assert_eq!(setup.names(&id), ["one.jpg", "two.jpg"]);
    assert!(setup.info().inboxes().next().unwrap().0.generation > generation);

    // Another photo by the name, not read yet: never handed on as the one listed.
    setup.put(&format!("{INBOX}/two.jpg"), &photo(3));
    let changed = setup.original(&id, "two.jpg");
    assert_eq!((changed.code, code(&changed)), (404, ErrorCode::NotFound));
    setup.dropbox.state.lock().unwrap().files.remove(&format!("{INBOX}/one.jpg").to_lowercase());
    assert_eq!(setup.original(&id, "one.jpg").code, 404);
    setup.helper.pass_folders(&[INBOX.to_string()]);
    assert_eq!(setup.names(&id), ["two.jpg"]);
    assert_eq!(setup.original(&id, "two.jpg").body, photo(3));
}

/// A request reaches only what the Inbox it names lists.
#[test]
fn nothing_outside_the_inbox_is_served() {
    let mut setup = setup("outside", |_, _| {});
    let id = folder_layer_id(INBOX);
    setup.put("/Private/secret.jpg", &photo(9));
    setup.put("/Camera Uploads Old/old.jpg", &photo(8));
    setup.put(&format!("{INBOX}/notes.txt"), b"not a photo");
    setup.pass();
    assert_eq!(setup.names(&id), ["one.jpg"]);
    let sent = setup.sent();
    for path in [
        "../Private/secret.jpg",
        "/Private/secret.jpg",
        "x/../../Private/secret.jpg",
        "../Camera Uploads Old/old.jpg",
        "ONE.JPG/..",
        "notes.txt",
        "",
        "/Camera Uploads/one.jpg",
    ] {
        let answer = setup.original(&id, path);
        assert!(matches!(answer.code, 400 | 404), "{path}: {}", answer.code);
    }
    // The Inbox is named, and is one served.
    for target in [route(paths::FolderRoute::Listing), format!("{}?path=one.jpg", route(paths::FolderRoute::Original))] {
        assert_eq!(code(&setup.get(&target)), ErrorCode::BadRequest);
    }
    for other in ["folder-0000000000000000", "../data", "", "/Private", "archive"] {
        assert_eq!(setup.original(other, "one.jpg").code, 404, "{other}");
    }
    // The library's own files aren't its.
    for data in ["data", "data-listing"] {
        assert_eq!(setup.get(&format!("/v1/inbox/{data}?inbox={id}&path=library.json")).code, 404);
    }
    assert_eq!(setup.sent(), sent, "Dropbox wasn't asked for any of it");

    // Only an enrolled device, and nothing written.
    let token = std::mem::take(&mut setup.token);
    assert_eq!((setup.original(&id, "one.jpg").code, setup.get(&format!("{}?inbox={id}", route(paths::FolderRoute::Listing))).code), (401, 401));
    setup.token = token;
    for method in ["PUT", "DELETE", "POST"] {
        assert_eq!(setup.ask(method, &original(&id, "one.jpg"), &[]).code, 404, "{method}");
    }
    assert!(setup.dropbox.calls().iter().all(|call| !call.contains("delete") && !call.contains("move")));
}

#[test]
fn several_inboxes_are_each_their_own() {
    let mut setup = setup("several", |_, _| {});
    setup.put(&format!("{INBOX}/iPhone/three.jpg"), &photo(3));
    setup.records(OTHER_MAC, &dropbox_place("Camera Uploads/iPhone"));
    setup.pass();
    let (outer, inner) = (folder_layer_id(INBOX), folder_layer_id("/Camera Uploads/iPhone"));
    assert_eq!(setup.info().inboxes().count(), 2);
    assert_eq!((setup.names(&outer), setup.names(&inner)), (vec!["one.jpg".into()], vec!["three.jpg".into()]), "each photo once");
    assert_eq!(setup.original(&outer, "iPhone/three.jpg").code, 404);

    // That Mac's moves: the photo is the outer one's again.
    setup.records(OTHER_MAC, &dropbox_place("Camera Uploads"));
    setup.pass();
    assert_eq!(setup.info().inboxes().count(), 1);
    assert_eq!(setup.names(&outer), ["iPhone/three.jpg", "one.jpg"]);
    assert_eq!(setup.original(&inner, "three.jpg").code, 404);
}

#[test]
fn an_inbox_that_cant_be_read_says_so_rather_than_nothing() {
    let mut setup = setup("unread", |config, _| config.dropbox_read_bytes = 1);
    let id = folder_layer_id(INBOX);
    // Within a download limit: how many aren't read yet is told.
    for n in 2..5 {
        setup.put(&format!("{INBOX}/{n}.jpg"), &photo(n));
    }
    setup.helper.pass_folders(&[INBOX.to_string()]);
    let info = setup.info();
    let (folder, inbox) = info.inboxes().next().unwrap();
    assert_eq!(folder.files + inbox.unread, 4);
    assert!(inbox.unread > 0);

    // One in an account it can't read.
    setup.records(OTHER_MAC, r#"{"kind":"cloud","provider":"OneDrive","path":"Pictures"}"#);
    setup.pass();
    let info = setup.info();
    let (folder, inbox) = info.inboxes().find(|(_, inbox)| inbox.id != id).expect("listed all the same");
    assert!(folder.problem.as_deref().is_some_and(|p| p.contains("OneDrive")), "{:?}", folder.problem);
    assert!(setup.listing(&inbox.id).is_empty());

    // Dropbox disconnected: what was listed stays, with the reason.
    let before = setup.names(&id);
    setup.dropbox.state.lock().unwrap().revoked = true;
    setup.dropbox.state.lock().unwrap().expire = 100;
    let _ = setup.helper.pass();
    let info = setup.info();
    let (folder, _) = info.inboxes().find(|(_, inbox)| inbox.id == id).unwrap();
    assert!(folder.problem.is_some());
    assert_eq!(setup.names(&id), before);
    assert_eq!(setup.original(&id, "one.jpg").code, 503);
}

#[test]
fn whats_served_outlasts_a_restart() {
    let mut setup = setup("restart", |_, _| {});
    let id = folder_layer_id(INBOX);
    let config = setup.helper.config.clone();
    let mut again = Helper::open(config).unwrap();
    let running = photoflock_server::api::start_for(&mut again, "127.0.0.1:0".parse().unwrap(), None, |_| {}).unwrap();
    setup.client = flock_client::PinnedHttps::new(vec![running.address.to_string()], &running.fingerprint, Duration::from_secs(10));
    assert_eq!(setup.names(&id), ["one.jpg"], "before a pass");
    // A pass starts by connecting Dropbox.
    assert_eq!(setup.original(&id, "one.jpg").code, 503);
    again.pass().unwrap();
    assert_eq!(setup.original(&id, "one.jpg").body, photo(1));
    drop(std::mem::replace(&mut setup.running, running));
}

#[test]
fn an_inbox_on_this_machines_disks_is_served_from_there() {
    use photoflock_server::inboxes::InboxSetting;
    let mut setup = setup("disk", |config, temp| {
        std::fs::write(temp.join("inbox/new.jpg"), photo(5)).unwrap();
        std::fs::write(temp.join("secret.jpg"), photo(6)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(temp.join("secret.jpg"), temp.join("inbox/link.jpg")).unwrap();
        config.inbox = InboxSetting::At(temp.join("inbox"));
    });
    let info = setup.info();
    let ids: Vec<(String, Option<InboxPlace>)> = info.inboxes().map(|(_, i)| (i.id.clone(), i.place.clone())).collect();
    assert_eq!(ids.len(), 2, "the Mac's in Dropbox is another");
    let (id, _) = ids.iter().find(|(_, place)| place.is_none()).unwrap();
    assert_eq!(setup.names(id), ["new.jpg"]);
    assert_eq!(setup.original(id, "new.jpg").body, photo(5));
    for path in ["../secret.jpg", "link.jpg", "../data/access.sqlite"] {
        assert_eq!(setup.original(id, path).code, 404, "{path}");
    }
    let sha256 = digest(&sha256_hex(&photo(5))).unwrap();
    assert!(setup.helper.thumbnails.as_ref().unwrap().get(&sha256).is_some());
    // Its photos' dates are in a layer of its own.
    assert!(setup.helper.store.names(&format!("index/{id}.base")).is_ok_and(|files| !files.is_empty()));

    // Everything sorted out of it: an empty Inbox is no problem.
    std::fs::remove_file(setup.temp.0.join("inbox/new.jpg")).unwrap();
    setup.pass();
    let info = setup.info();
    let (folder, _) = info.inboxes().find(|(_, inbox)| inbox.id == *id).unwrap();
    assert_eq!((folder.files, folder.problem.clone()), (0, None));
    // The folder itself gone is one, and stops nothing else.
    std::fs::rename(setup.temp.0.join("inbox"), setup.temp.0.join("away")).unwrap();
    setup.pass();
    let info = setup.info();
    assert!(info.inboxes().find(|(_, inbox)| inbox.id == *id).unwrap().0.problem.is_some());
    assert_eq!(setup.names(&folder_layer_id(INBOX)), ["one.jpg"]);
}

/// A folder the helper keeps its keys in, or serves as another, is never an Inbox.
#[test]
fn an_inbox_overlapping_the_helpers_own_folders_is_refused() {
    use photoflock_server::inboxes::InboxSetting;
    for (name, folder) in [("data", "data"), ("photos", "photos"), ("above", ".")] {
        let setup = setup(&format!("overlap-{name}"), |config, temp| {
            std::fs::write(temp.join("data/x.jpg"), photo(5)).unwrap();
            config.inbox = InboxSetting::At(temp.join(folder));
        });
        let info = setup.info();
        let (folder, inbox) = info.inboxes().find(|(_, inbox)| inbox.place.is_none()).unwrap();
        assert!(folder.problem.as_deref().is_some_and(|p| p.contains("overlap")), "{name}: {:?}", folder.problem);
        assert_eq!((folder.files, setup.original(&inbox.id, "x.jpg").code), (0, 404), "{name}");
    }
}

#[test]
fn switched_off_none_is_served() {
    use photoflock_server::inboxes::InboxSetting;
    let setup = setup("off", |config, _| config.inbox = InboxSetting::Off);
    assert_eq!(setup.info().inboxes().count(), 0);
    assert_eq!(setup.info().serves_inboxes, Some(false));
    assert_eq!(setup.original(&folder_layer_id(INBOX), "one.jpg").code, 404);
}

/// Whoever can write in the library's folder can name any folder of the account: that alone serves and publishes nothing.
#[test]
fn a_folder_nobody_allowed_is_not_read() {
    let mut setup = setup("asking", |_, _| {});
    let id = folder_layer_id("/Private");
    let layer = format!("index/{id}.base");
    setup.put("/Private/secret.jpg", &photo(9));
    let sent = setup.sent();
    setup.records(OTHER_MAC, &dropbox_place("Private"));
    setup.pass();
    let info = setup.info();
    let (folder, _) = info.inboxes().find(|(_, inbox)| inbox.id == id).expect("listed, saying what it waits for");
    assert!(folder.files == 0 && folder.problem.as_deref().is_some_and(|p| p.contains("allow")), "{folder:?}");
    assert_eq!((setup.names(&id).len(), setup.original(&id, "secret.jpg").code, setup.sent() - sent), (0, 404, 0));
    assert!(setup.helper.store.names(&layer).unwrap_or_default().is_empty());

    // Allowed: the next pass comes at once, and serves it.
    assert!(setup.helper.inboxes.allow("/Private", true).unwrap());
    let later = std::time::Instant::now() + Duration::from_secs(600);
    assert_eq!(setup.helper.wait(later), photoflock_server::Next::Pass);
    setup.pass();
    assert_eq!(setup.original(&id, "secret.jpg").body, photo(9));
    assert!(!setup.helper.store.names(&layer).unwrap().is_empty());

    // Taken back: gone at once, and what was published of it with the next pass.
    assert!(setup.helper.inboxes.allow("/Private", false).unwrap());
    assert_eq!((setup.names(&id).len(), setup.original(&id, "secret.jpg").code), (0, 404));
    setup.pass();
    assert!(setup.helper.store.names(&layer).unwrap_or_default().is_empty());
}

/// Two folders a Mac names, one in the other, both read through permission for the outer one.
fn allowed_private(name: &str) -> (Setup, String, String) {
    let mut setup = setup(name, |_, _| {});
    setup.put("/Private/secret.jpg", &photo(9));
    setup.put("/Private/Sub/inner.jpg", &photo(8));
    setup.records(MAC, &dropbox_place("Private"));
    setup.records(OTHER_MAC, &dropbox_place("Private/Sub"));
    setup.pass();
    assert!(setup.helper.inboxes.allow("/Private", true).unwrap());
    setup.pass();
    let (outer, inner) = (folder_layer_id("/Private"), folder_layer_id("/Private/Sub"));
    assert_eq!((setup.original(&outer, "secret.jpg").code, setup.original(&inner, "inner.jpg").code), (200, 200));
    assert!(setup.has_layer(&outer) && setup.has_layer(&inner));
    (setup, outer, inner)
}

#[test]
fn taking_permission_back_takes_back_what_was_allowed_through_it() {
    let (mut setup, outer, inner) = allowed_private("inner");
    assert!(setup.helper.inboxes.allow("/Private", false).unwrap());
    assert_eq!((setup.original(&outer, "secret.jpg").code, setup.original(&inner, "inner.jpg").code), (404, 404));
    setup.pass();
    assert!(!setup.has_layer(&outer) && !setup.has_layer(&inner));
    assert_eq!(setup.helper.inboxes.outdated(), Vec::<String>::new());
}

/// Also while the catalog can't be written, as during a long pass.
#[test]
fn taking_permission_back_waits_for_nothing() {
    let (setup, outer, _) = allowed_private("locked");
    let before = setup.info();
    let generation = |info: &Info| info.inboxes().find(|(_, inbox)| inbox.id == outer).map(|(folder, _)| folder.generation).unwrap();
    let writer = setup.helper.inboxes.catalog(&outer).unwrap();
    writer.begin().unwrap();
    writer.set_state("held", Some("1")).unwrap();
    assert!(setup.helper.inboxes.allow("/Private", false).unwrap() && setup.helper.inboxes.is_asked());
    assert_eq!((setup.names(&outer).len(), setup.original(&outer, "secret.jpg").code), (0, 404));
    let info = setup.info();
    let (folder, _) = info.inboxes().find(|(_, inbox)| inbox.id == outer).unwrap();
    assert!(folder.files == 0 && folder.problem.is_some());
    assert_ne!(generation(&info), generation(&before), "a device asks for the listing again");
}

/// A Mac that stops naming a folder ends its being read, not the permission, which can still be seen and taken back.
#[test]
fn permission_for_a_folder_no_mac_names_can_be_taken_back() {
    let (mut setup, outer, inner) = allowed_private("unnamed");
    setup.records(MAC, &dropbox_place("Camera Uploads"));
    setup.records(OTHER_MAC, &dropbox_place("Camera Uploads"));
    setup.pass();
    assert!(!setup.has_layer(&outer) && !setup.has_layer(&inner));
    assert!(setup.has_layer(&folder_layer_id(INBOX)), "the one the configuration names stays");
    assert_eq!(setup.helper.inboxes.choices().to_compact(), r#"[{"allowed":true,"folder":"/Private"}]"#);
    assert!(setup.helper.inboxes.allow("/Private", false).unwrap());
    setup.records(MAC, &dropbox_place("Private"));
    setup.pass();
    assert_eq!(setup.original(&outer, "secret.jpg").code, 404);
}

/// Permission taken back while a pass downloads the folder: it stops there, and publishes nothing of it.
#[test]
fn a_pass_stops_reading_a_folder_once_its_not_allowed() {
    let mut setup = setup("midway", |_, _| {});
    for n in 0..250u8 {
        setup.put(&format!("/Private/{n}.jpg"), &photo(n));
    }
    setup.records(OTHER_MAC, &dropbox_place("Private"));
    setup.pass();
    let id = folder_layer_id("/Private");
    setup.helper.inboxes.allow("/Private", true).unwrap();
    let (inboxes, before) = (setup.helper.inboxes.clone(), setup.sent());
    let helper = &mut setup.helper;
    let state = &setup.dropbox.state;
    std::thread::scope(|scope| {
        let pass = scope.spawn(|| helper.pass().unwrap());
        while state.lock().unwrap().sent == before && !pass.is_finished() {
            std::thread::yield_now();
        }
        assert!(inboxes.allow("/Private", false).unwrap());
        pass.join().unwrap();
    });
    let read = (setup.sent() - before) / photo(0).len();
    assert!((1..250).contains(&read), "{read} read");
    assert!(!setup.has_layer(&id) && setup.names(&id).is_empty());
    setup.pass();
    assert!(!setup.has_layer(&id));
}

/// A Mac's file that can't be read for a moment (half synced) says nothing of its Inbox.
#[test]
fn an_unreadable_device_file_ends_nothing() {
    let (mut setup, outer, inner) = allowed_private("unreadable");
    setup
        .dropbox
        .state
        .lock()
        .unwrap()
        .files
        .values_mut()
        .filter(|f| f.display.ends_with(&format!("devices/{MAC}.json")))
        .for_each(|f| f.data.clear());
    setup.pass();
    assert_eq!((setup.original(&outer, "secret.jpg").code, setup.original(&inner, "inner.jpg").code), (200, 200));
    assert!(setup.has_layer(&outer) && setup.has_layer(&inner));
    // Taking permission back still counts.
    assert!(setup.helper.inboxes.allow("/Private", false).unwrap());
    setup.pass();
    assert!(setup.original(&outer, "secret.jpg").code == 404 && !setup.has_layer(&outer));
}

/// Allowed again, it isn't said to be empty before it's read.
#[test]
fn an_inbox_allowed_again_is_not_ready_until_its_read() {
    let (setup, outer, _) = allowed_private("again");
    setup.helper.inboxes.allow("/Private", false).unwrap();
    assert!(!setup.helper.inboxes.catalog(&outer).unwrap().ready());
    // The same asked again, as after a failure to save it.
    assert!(setup.helper.inboxes.allow("/Private", false).unwrap());
}

/// Dropbox asking to wait doesn't end a long photo part way.
#[test]
fn a_long_original_outlasts_a_refusal() {
    let mut setup = setup("throttled", |_, _| {});
    let mut long = photo(7);
    long.extend((0..6_000_000u32).map(|n| (n % 251) as u8));
    setup.put(&format!("{INBOX}/long.jpg"), &long);
    setup.pass();
    let client = setup.helper.link.as_ref().unwrap().watch_client().unwrap().0;
    let (_, mut reader) = client.open(&format!("{INBOX}/long.jpg"), None).unwrap().unwrap();
    setup.dropbox.state.lock().unwrap().throttle = 3;
    let mut whole = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut whole).unwrap();
    assert!(whole == long);
}

#[test]
fn a_folder_thats_gone_lists_nothing() {
    let mut setup = setup("gone", |_, _| {});
    let id = folder_layer_id(INBOX);
    {
        let mut state = setup.dropbox.state.lock().unwrap();
        state.files.retain(|path, _| !path.starts_with("/camera uploads"));
        state.folders.retain(|path, _| !path.starts_with("/camera uploads"));
    }
    setup.pass();
    assert!(setup.names(&id).is_empty());
    assert!(setup.info().inboxes().next().unwrap().0.problem.is_some());
}

/// Photos in an Inbox inside another count as unread there alone.
#[test]
fn unread_photos_are_counted_once() {
    let mut setup = setup("unread-inside", |config, _| config.dropbox_read_bytes = 0);
    setup.put(&format!("{INBOX}/iPhone/three.jpg"), &photo(3));
    setup.records(OTHER_MAC, &dropbox_place("Camera Uploads/iPhone"));
    setup.pass();
    let unread: Vec<i64> = setup.info().inboxes().map(|(_, inbox)| inbox.unread).collect();
    assert_eq!(unread, [1, 1]);
}

/// Longer than one piece, whole and in part.
#[test]
fn a_long_original_arrives_whole() {
    let mut setup = setup("long", |_, _| {});
    let id = folder_layer_id(INBOX);
    let mut long = photo(7);
    long.extend((0..6_000_000u32).map(|n| (n % 251) as u8));
    setup.put(&format!("{INBOX}/long.jpg"), &long);
    setup.pass();
    assert!(setup.original(&id, "long.jpg").body == long);
    let part = setup.ask("GET", &original(&id, "long.jpg"), &[("Range", "bytes=100-5500000")]);
    assert!(part.code == 206 && part.body == long[100..=5_500_000]);
}

/// `flock-reader` as a phone uses it: the Inbox beside its library, dated from the base layer, and read a range at a time.
#[test]
fn a_reader_finds_the_inboxes_beside_the_library() {
    use flock_reader::{browse, browse_inbox, Source};
    let mut setup = setup("reader", |config, temp| {
        std::fs::create_dir_all(temp.join("mirror")).unwrap();
        std::fs::write(temp.join("mirror/sorted.jpg"), photo(9)).unwrap();
        config.library_photos_setting = LibraryPhotos::At(temp.join("mirror"));
        config.library = temp.join("mirror/.photoflock");
    });
    // What keeps the mirror brings the library's own files too.
    let mirrored = |setup: &Setup| {
        for file in setup.dropbox.state.lock().unwrap().files.values() {
            if let Some(path) = file.display.strip_prefix("/Photos/") {
                let path = setup.temp.0.join("mirror").join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, &file.data).unwrap();
            }
        }
    };
    setup.put("/Photos/sorted.jpg", &photo(9));
    setup.records(OTHER_MAC, r#"{"kind":"cloud","provider":"OneDrive","path":"Pictures"}"#);
    setup.pass();
    mirrored(&setup);
    let https =
        Arc::new(flock_client::PinnedHttps::new(vec![setup.running.address.to_string()], &setup.running.fingerprint, Duration::from_secs(10)));
    let client = flock_client::Client::new(https, DEVICE, "Phone", Some(setup.token.clone()), None);
    let source = flock_reader::ServerSource::new(Arc::new(client));
    std::fs::create_dir_all(setup.temp.0.join("cache")).unwrap();
    let cache = flock_store::LocalStore::open(&setup.temp.0.join("cache")).unwrap();
    let never = std::sync::atomic::AtomicBool::new(false);
    assert!(source.inboxes().is_empty(), "nothing was asked yet");
    let library = browse(&source, &cache, &never).unwrap();
    assert_eq!(library.photos(), 1);

    let inboxes = source.inboxes();
    assert_eq!(inboxes.len(), 2);
    let inbox = inboxes.iter().find(|i| i.id == folder_layer_id(INBOX)).unwrap();
    assert_eq!(inbox.place.as_ref().map(|p| (p.provider.as_str(), p.path.as_str())), Some(("Dropbox", "Camera Uploads")));
    let browsed = browse_inbox(inbox, &cache, &never);
    assert!(browsed.complete && browsed.index_problems.is_empty(), "{:?}", browsed.index_problems);
    let entries: Vec<_> = browsed.months.values().flatten().collect();
    assert_eq!(entries.iter().map(|e| e.file.path.as_str()).collect::<Vec<_>>(), ["one.jpg"]);
    assert!(entries[0].row.as_ref().is_some_and(|row| row.date.is_some()), "dated from its base layer");
    assert_eq!(inbox.source.read("one.jpg", 2, 5).unwrap().unwrap(), &photo(1)[2..7]);
    assert_eq!(inbox.source.read("gone.jpg", 0, 5).unwrap(), None);
    assert!(inbox.source.read("../Photos/sorted.jpg", 0, 5).is_err());
    assert!(inbox.source.inboxes().is_empty());

    // The one out of reach has nothing, and the reason.
    let other = inboxes.iter().find(|i| i.id != inbox.id).unwrap();
    assert_eq!(browse_inbox(other, &cache, &never).photos(), 0);
    assert!(other.source.readiness().unwrap().problem.is_some());

    // A photo that arrives is there after the next pass, and an Inbox no Mac has any more is gone.
    setup.put(&format!("{INBOX}/two.jpg"), &photo(2));
    setup.records(OTHER_MAC, &dropbox_place("Camera Uploads"));
    setup.pass();
    mirrored(&setup);
    browse(&source, &cache, &never).unwrap();
    let inboxes = source.inboxes();
    assert_eq!(inboxes.len(), 1);
    assert_eq!(browse_inbox(&inboxes[0], &cache, &never).photos(), 2);
}
