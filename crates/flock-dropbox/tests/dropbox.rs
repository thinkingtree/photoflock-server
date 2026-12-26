//! The client and `DropboxStore` against an in-memory Dropbox (`mock`): the calls, their refusals, retries and token
//! refreshes, and the store's promises as `flock-store`'s writers rely on them (manifested folders, leases).

mod mock;

use flock_dropbox::client::{exchange_code, WriteMode};
use flock_dropbox::{DropboxStore, Error, Pkce};
use flock_format::lease::Lease;
use flock_store::folder::ManifestedFolder;
use flock_store::lease::{LeaseFile, Renewal, Taking};
use flock_store::{CloudFolder, Download, ScopedStore, Store, StoreError};
use mock::Mock;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const ROOT: &str = "/Photos/.photoflock";

fn store(mock: &Mock) -> DropboxStore {
    DropboxStore::new(mock.client(), ROOT).unwrap()
}

fn client_refused(store: &DropboxStore) -> bool {
    store.client().is_refused()
}

#[test]
fn reads_writes_and_lists() {
    let mock = Mock::start();
    mock.state.lock().unwrap().put("/Photos/.photoflock/library.json", b"{}");
    mock.state.lock().unwrap().put("/Photos/.photoflock/Devices/Mac-1.json", b"mac");
    let store = store(&mock);

    assert_eq!(store.data("library.json").unwrap(), Some(b"{}".to_vec()));
    assert_eq!(store.data("missing.json").unwrap(), None);
    // A folder isn't a file to read: an error, never "no file".
    assert!(store.data("Devices").is_err());
    assert!(store.names("library.json").is_err());

    store.write("devices/helper.json", b"one").unwrap();
    store.write("devices/helper.json", b"two").unwrap();
    assert_eq!(mock.state.lock().unwrap().data("/Photos/.photoflock/devices/helper.json"), Some(b"two".to_vec()));

    // Dropbox's case for what it already has.
    assert_eq!(store.names("devices").unwrap(), vec!["Mac-1.json", "helper.json"]);
    assert_eq!(store.names("nowhere").unwrap(), Vec::<String>::new());
    store.write("facts/h/a/b.bin", b"x").unwrap();
    mock.state.lock().unwrap().put("/Photos/.photoflock/facts/h/.tmp-1.photoflock-tmp", b"tmp");
    mock.state.lock().unwrap().put("/Photos/.photoflock/facts/h/.hidden/c", b"tmp");
    assert_eq!(store.files("facts/h").unwrap(), vec!["a/b.bin"]);
    assert_eq!(store.files("nowhere").unwrap(), Vec::<String>::new());
    assert!(store.changed_at("facts/h/a/b.bin").unwrap().is_some());
    assert_eq!(store.changed_at("facts/h/none").unwrap(), None);

    store.remove("facts/h/a/b.bin").unwrap();
    store.remove("facts/h/a/b.bin").unwrap();
    assert_eq!(store.data("facts/h/a/b.bin").unwrap(), None);
}

#[test]
fn listing_follows_the_cursor() {
    let mock = Mock::start();
    mock.state.lock().unwrap().page = 3;
    for i in 0..10 {
        mock.state.lock().unwrap().put(&format!("/Photos/.photoflock/facts/h/{i:02}.bin"), b"x");
    }
    let store = store(&mock);
    assert_eq!(store.files("facts/h").unwrap().len(), 10);
    assert!(mock.calls().iter().filter(|c| *c == "2/files/list_folder/continue").count() >= 3);
}

#[test]
fn creates_exclusively_and_retires_by_revision() {
    let mock = Mock::start();
    let store = store(&mock);
    assert!(store.create_exclusively("index/a.base/lease.json", b"mine").unwrap());
    assert!(!store.create_exclusively("index/a.base/lease.json", b"theirs").unwrap());
    assert_eq!(store.retire("index/a.base/lease.json").unwrap(), Some(b"mine".to_vec()));
    assert_eq!(store.data("index/a.base/lease.json").unwrap(), None);
    assert_eq!(store.retire("index/a.base/lease.json").unwrap(), None);
}

#[test]
fn leases_and_manifested_folders_work_on_it() {
    let mock = Mock::start();
    let store = store(&mock);
    let lease = Lease {
        device: "helper".into(),
        device_name: "NAS".into(),
        operation: "browseIndex".into(),
        started_at: 1000,
        heartbeat_at: 1000,
        stale_after: 300,
    };
    assert_eq!(LeaseFile::new(&store, "index/a.base/lease.json").take(&lease, || {}).unwrap(), Taking::Taken);
    // Another device can't take it while it's live.
    let other = Lease { device: "mac".into(), started_at: 1010, heartbeat_at: 1010, ..lease.clone() };
    assert!(matches!(LeaseFile::new(&store, "index/a.base/lease.json").take(&other, || {}).unwrap(), Taking::Held(Some(_))));

    let folder = ManifestedFolder::new(&store, "facts/helper", &[]);
    // Uploads are stamped by the server's clock, which a sweep goes by.
    mock.state.lock().unwrap().clock = 2000;
    let files = vec![("digests-".to_string(), "bin", b"first".to_vec(), 1i64), ("digests-".to_string(), "bin", b"second".to_vec(), 1)];
    let (update, written) = folder.replace_with(2000, 3600, 86400, files, None, |_| false).unwrap();
    assert!(update.saved);
    assert_eq!(written, 2);
    assert_eq!(folder.manifest().unwrap().unwrap().files.len(), 2);
    // Replacing one file retires the other, then sweeps it once its delay has passed.
    let (update, _) = folder.replace_with(2100, 3600, 86400, vec![("digests-".to_string(), "bin", b"third".to_vec(), 1)], None, |_| false).unwrap();
    assert!(update.saved);
    assert_eq!(store.files("facts/helper").unwrap().len(), 4);
    // Saved again once the manifest is due a refresh (here: at once).
    folder.replace_with(9000, 3600, 0, vec![("digests-".to_string(), "bin", b"third".to_vec(), 1)], None, |_| false).unwrap();
    let left = store.files("facts/helper").unwrap();
    assert_eq!(left.len(), 2, "{left:?}");
}

#[test]
fn removes_empty_folders_only() {
    let mock = Mock::start();
    let store = store(&mock);
    store.write("facts/h/keep/a.bin", b"x").unwrap();
    store.write("facts/h/gone/deeper/b.bin", b"x").unwrap();
    store.write("facts/h/ds/.DS_Store", b"x").unwrap();
    store.remove("facts/h/gone/deeper/b.bin").unwrap();
    store.remove_empty_folders("facts/h");
    let state = mock.state.lock().unwrap();
    assert!(state.folders.contains_key("/photos/.photoflock/facts/h/keep"));
    assert!(state.folders.contains_key("/photos/.photoflock/facts/h"));
    assert!(!state.folders.contains_key("/photos/.photoflock/facts/h/gone"));
    assert!(!state.folders.contains_key("/photos/.photoflock/facts/h/gone/deeper"));
    assert!(!state.folders.contains_key("/photos/.photoflock/facts/h/ds"));
}

#[test]
fn retries_when_asked_and_refreshes_an_expired_token() {
    let mock = Mock::start();
    let client = mock.client();
    mock.state.lock().unwrap().put("/a.txt", b"x");
    mock.state.lock().unwrap().throttle = 2;
    assert!(client.download("/a.txt").unwrap().is_some());
    mock.state.lock().unwrap().expire = 1;
    assert!(client.download("/a.txt").unwrap().is_some());
    // Two tokens: the first, then the refresh after Dropbox called it expired.
    assert_eq!(mock.calls().iter().filter(|c| *c == "oauth2/token").count(), 2);
    // Throttled past every retry: unavailable, not a missing file.
    mock.state.lock().unwrap().throttle = 50;
    assert!(matches!(client.download("/a.txt"), Err(Error::Unavailable(_))));
}

#[test]
fn a_revoked_token_says_connect_again() {
    let mock = Mock::start();
    let client = mock.client();
    mock.state.lock().unwrap().revoked = true;
    let error = client.download("/a.txt").unwrap_err();
    assert!(matches!(error, Error::Unauthorized(_)), "{error:?}");
    assert!(error.to_string().contains("connect Dropbox again"));
    assert!(!error.to_string().contains("refresh-1"), "the token never shows in an error");
    let store = DropboxStore::new(client, ROOT).unwrap();
    assert!(matches!(store.data("x"), Err(StoreError::Unauthorized(_))));
    assert!(client_refused(&store));
}

#[test]
fn updates_only_at_the_revision_read() {
    let mock = Mock::start();
    let client = mock.client();
    let first = client.upload("/f.json", b"1", &WriteMode::Add).unwrap();
    let second = client.upload("/f.json", b"2", &WriteMode::Update(first.rev.clone().unwrap())).unwrap();
    assert_ne!(first.rev, second.rev);
    assert!(matches!(client.upload("/f.json", b"3", &WriteMode::Update(first.rev.unwrap())), Err(Error::Conflict(_))));
    assert!(matches!(client.upload("/f.json", b"3", &WriteMode::Add), Err(Error::Conflict(_))));
    assert!(!client.delete("/none", None).unwrap());
    assert!(matches!(client.delete("/f.json", Some("000000000000999")), Err(Error::Conflict(_))));
}

#[test]
fn connects_with_a_pasted_code() {
    let mock = Mock::start();
    let pkce = Pkce::new([3; 32]);
    mock.allow(&pkce.authorize_url(&mock.endpoints, "test-app"), "THE-CODE");
    let agent = flock_dropbox::client::agent();
    // A wrong verifier is refused, so a stolen code alone is no use.
    let wrong = Pkce::new([4; 32]);
    assert!(matches!(exchange_code(&agent, &mock.endpoints, "test-app", "THE-CODE", &wrong.verifier), Err(Error::Unauthorized(_))));
    let (refresh, account) = exchange_code(&agent, &mock.endpoints, "test-app", "  THE-CODE\n", &pkce.verifier).unwrap();
    assert_eq!(refresh, "refresh-1");
    assert_eq!(account, "dbid:test");
    let client = mock.client();
    assert_eq!(client.account().unwrap(), ("Test Person".to_string(), Some("test@example.com".to_string())));
    client.revoke().unwrap();
    assert!(mock.state.lock().unwrap().revoked);
}

#[test]
fn a_scoped_store_writes_only_its_paths() {
    let mock = Mock::start();
    let inner: Arc<dyn Store> = Arc::new(store(&mock));
    let scoped = ScopedStore::new(inner, Arc::new(|path: &str| path == "devices/h.json" || path == "facts/h" || path.starts_with("facts/h/")));
    scoped.write("devices/h.json", b"x").unwrap();
    scoped.write("facts/h/a.bin", b"x").unwrap();
    for refused in ["devices/mac.json", "library.json", "facts/hx/a.bin", "facts"] {
        assert!(matches!(scoped.write(refused, b"x"), Err(StoreError::NotWritable(_))), "{refused}");
        assert!(matches!(scoped.remove(refused), Err(StoreError::NotWritable(_))), "{refused}");
        assert!(matches!(scoped.create_exclusively(refused, b"x"), Err(StoreError::NotWritable(_))), "{refused}");
        assert!(matches!(scoped.retire(refused), Err(StoreError::NotWritable(_))), "{refused}");
    }
    assert_eq!(mock.state.lock().unwrap().files.len(), 2);
    // Reads aren't limited.
    mock.state.lock().unwrap().put("/Photos/.photoflock/library.json", b"{}");
    assert!(scoped.data("library.json").unwrap().is_some());
    assert!(mock.requests() > 0);
}

#[test]
fn only_a_conflict_is_a_conflict() {
    let mock = Mock::start();
    let store = store(&mock);
    // A full Dropbox is a refusal, never "a lease is there".
    mock.state.lock().unwrap().refuse = Some(("2/files/upload".into(), 409, "path/insufficient_space/".into(), 1));
    assert!(matches!(store.create_exclusively("index/a.base/lease.json", b"x"), Err(StoreError::Refused(_))));
    // Too many writes at once is waited out, like a 429.
    mock.state.lock().unwrap().refuse = Some(("2/files/upload".into(), 409, "path/too_many_write_operations/".into(), 2));
    assert!(store.create_exclusively("index/a.base/lease.json", b"x").unwrap());
    mock.state.lock().unwrap().refuse = Some(("2/files/upload".into(), 409, "path/too_many_write_operations/".into(), 50));
    assert!(matches!(store.write("index/a.base/x", b"x"), Err(StoreError::Unavailable(_))));
    // A delete refused for another reason doesn't read as "replaced since".
    mock.state.lock().unwrap().refuse = Some(("2/files/delete_v2".into(), 409, "path_write/disallowed_name/".into(), 1));
    assert!(matches!(store.retire("index/a.base/lease.json"), Err(StoreError::Refused(_))));
    assert!(store.data("index/a.base/lease.json").unwrap().is_some());
}

#[test]
fn a_change_time_that_cant_be_read_is_an_error() {
    let mock = Mock::start();
    let store = store(&mock);
    store.write("facts/h/a.bin", b"x").unwrap();
    mock.state.lock().unwrap().throttle = 50;
    assert!(matches!(store.changed_at("facts/h/a.bin"), Err(StoreError::Unavailable(_))));
    // So a folder with files and no manifest isn't swept for them.
    let folder = ManifestedFolder::new(&store, "facts/h", &[]);
    assert!(folder.replace_with(1_900_000_000, 3600, 86400, vec![], None, |_| false).is_err());
    mock.state.lock().unwrap().throttle = 0;
    assert!(store.data("facts/h/a.bin").unwrap().is_some());
}

#[test]
fn paths_follow_names_not_display_case() {
    let mock = Mock::start();
    let store = store(&mock);
    // The folder was made as `rows`; a later upload spelled it `Rows`, which Dropbox keeps in that file's display
    // path only.
    store.write("index/a.base/rows/0.bin", b"x").unwrap();
    store.write("index/a.base/Rows/1.bin", b"y").unwrap();
    // As the writer named them, so a manifest listing `rows/1.bin` never takes the file for a stray to sweep.
    assert_eq!(store.files("index/a.base").unwrap(), vec!["rows/0.bin", "rows/1.bin"]);
}

#[test]
fn a_lease_is_given_back_or_renewed_only_while_it_is_still_ours() {
    let mock = Mock::start();
    let store = store(&mock);
    store.write("index/a.base/lease.json", b"mine").unwrap();
    // Another device's took its place meanwhile: left alone.
    mock.state.lock().unwrap().put("/Photos/.photoflock/index/a.base/lease.json", b"theirs");
    assert!(!store.replace_if("index/a.base/lease.json", b"mine", None).unwrap());
    assert!(!store.replace_if("index/a.base/lease.json", b"mine", Some(b"mine again")).unwrap());
    assert_eq!(store.data("index/a.base/lease.json").unwrap(), Some(b"theirs".to_vec()));
    assert!(store.replace_if("index/a.base/lease.json", b"theirs", Some(b"next")).unwrap());
    assert!(store.replace_if("index/a.base/lease.json", b"next", None).unwrap());
    assert_eq!(store.data("index/a.base/lease.json").unwrap(), None);
}

/// A lease's file is never deleted here (Dropbox tells people of each deletion): given back it stays, ended, which every
/// reader takes as abandoned, and the next lease replaces it at its revision.
#[test]
fn a_lease_given_back_stays_ended_and_is_taken_again_in_place() {
    let mock = Mock::start();
    let store = store(&mock);
    let path = "index/a.base/lease.json";
    let file = LeaseFile::new(&store, path);
    let lease = |device: &str, at: i64| Lease {
        device: device.into(),
        device_name: device.into(),
        operation: "browseIndex".into(),
        started_at: at,
        heartbeat_at: at,
        stale_after: 2700,
    };
    assert_eq!(file.take(&lease("one", 10_000_000), || {}).unwrap(), Taking::Taken);
    file.release("two", 10_000_000, 10_000_005);
    assert!(file.current(10_000_005).is_some(), "another device's lease isn't given back");
    file.release("one", 10_000_000, 10_000_010);
    // Free at once, to a device whose clock is behind as well.
    assert!(store.data(path).unwrap().is_some());
    assert_eq!(file.current(10_000_010), None);
    assert_eq!(file.current(9_000_000), None);
    assert!(matches!(file.renew("one", 10_000_000, 10_000_020), Renewal::Lost(_)), "a late heartbeat never revives it");

    // Two devices after the same ended lease: the one that replaces it first has it.
    let taking = file.take(&lease("two", 10_000_030), || {
        let other = LeaseFile::new(&store, path);
        if other.current(10_000_030).is_none() {
            assert_eq!(other.take(&lease("three", 10_000_030), || {}).unwrap(), Taking::Taken);
        }
    });
    assert!(matches!(taking.unwrap(), Taking::Held(Some(held)) if held.device == "three"));
    // An abandoned one is replaced too.
    assert_eq!(file.take(&lease("two", 10_000_030 + 2700), || {}).unwrap(), Taking::Taken);
    assert_eq!(file.current(10_000_030 + 2700).unwrap().device, "two");
    assert!(!mock.calls().iter().any(|c| c == "2/files/delete_v2"));
    // Removed by an older helper: made again.
    store.remove(path).unwrap();
    assert_eq!(file.take(&lease("one", 10_010_000), || {}).unwrap(), Taking::Taken);
    file.release("one", 10_010_000, 10_010_010);

    // An older helper takes the ended lease by deleting and creating, between this one's read and its replace: the
    // older helper has it, whether or not its new file is there yet.
    let older = lease("older", 10_010_020).envelope(1, 10_010_020).encode();
    let taking = file.take(&lease("one", 10_010_020), || {
        if other_holder(&store, path).as_deref() != Some("older") {
            store.retire(path).unwrap();
            assert!(store.create_exclusively(path, &older).unwrap());
        }
    });
    assert!(matches!(taking.unwrap(), Taking::Held(Some(held)) if held.device == "older"));
    // The replace landed but its answer was lost, so the retry met a conflict: its own lease, taken again.
    let mine = lease("one", 10_020_000);
    let mut landed = false;
    let taking = file.take(&mine, || {
        if !std::mem::replace(&mut landed, true) {
            store.write(path, &mine.envelope(1, 10_020_000).encode()).unwrap();
        }
    });
    assert_eq!(taking.unwrap(), Taking::Taken);
}

/// The device named in the lease file, live or not.
fn other_holder(store: &DropboxStore, path: &str) -> Option<String> {
    let envelope = flock_format::envelope::Envelope::decode(&store.data(path).unwrap()?).ok()?;
    Lease::from_envelope(&envelope).map(|l| l.device)
}

#[test]
fn lists_the_librarys_own_folder_with_content_hashes() {
    let mock = Mock::start();
    {
        let mut state = mock.state.lock().unwrap();
        state.page = 2;
        state.put("/Photos/.photoflock/library.json", b"{}");
        state.put("/Photos/2024/Trip/IMG_1.jpg", b"one");
        state.put("/Photos/2024/Trip/.hidden.jpg", b"h");
        state.put("/Photos/.Trash/IMG_9.jpg", b"t");
        state.put("/Other/IMG_2.jpg", b"elsewhere");
        state.clock = 2_000_000;
        state.put("/Photos/IMG_3.HEIC", b"three");
        state.files.get_mut("/photos/img_3.heic").unwrap().client_modified = Some(1_000_000);
        // A cloud document: listed, with no content hash, and the listing still stands.
        state.put("/Photos/Notes.paper", b"doc");
        state.files.get_mut("/photos/notes.paper").unwrap().no_hash = true;
    }
    let files = store(&mock).cloud_files(CloudFolder::Library).unwrap().unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["2024/Trip/IMG_1.jpg", "IMG_3.HEIC", "Notes.paper"]);
    assert_eq!(files[1].size, Some(5));
    assert_eq!(files[1].modified, Some(1_000_000));
    assert_eq!(files[1].content_hash, Some(flock_format::hashes::hex(&flock_format::hashes::ContentHasher::of(b"three").dropbox)));
    assert_eq!(files[2].content_hash, None);
    // Through the scope that limits writes, still the same listing.
    let scoped = ScopedStore::new(Arc::new(store(&mock)), Arc::new(|_: &str| false));
    assert_eq!(scoped.cloud_files(CloudFolder::Library).unwrap().unwrap(), files);

    // A library at Dropbox's top level lists the top level.
    mock.state.lock().unwrap().put("/.photoflock/library.json", b"{}");
    let top = DropboxStore::new(mock.client(), "/.photoflock").unwrap().cloud_files(CloudFolder::Library).unwrap().unwrap();
    let paths: Vec<&str> = top.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["Other/IMG_2.jpg", "Photos/2024/Trip/IMG_1.jpg", "Photos/IMG_3.HEIC", "Photos/Notes.paper"]);
}

#[test]
fn another_folder_of_the_account_is_listed_and_its_files_downloaded() {
    let mock = Mock::start();
    {
        let mut state = mock.state.lock().unwrap();
        state.put("/Photos/.photoflock/library.json", b"{}");
        state.put("/Camera Uploads/2026-12-14 10.00.00.jpg", b"uploaded");
        state.put("/Camera Uploads/Sub/clip.mov", b"a clip");
        state.put("/Camera Uploads/.dropbox.device", b"x");
    }
    let dropbox = store(&mock);
    let files = dropbox.cloud_files(CloudFolder::Other("/Camera Uploads")).unwrap().unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["2026-12-14 10.00.00.jpg", "Sub/clip.mov"]);
    // Through the scope that limits writes too.
    let scoped = ScopedStore::new(Arc::new(store(&mock)), Arc::new(|_: &str| false));
    assert_eq!(scoped.cloud_files(CloudFolder::Other("/Camera Uploads/")).unwrap().unwrap(), files);
    assert_eq!(dropbox.cloud_files(CloudFolder::Other("/Nowhere")).unwrap(), None);

    // Downloaded into a file, replacing what it held.
    let path = std::env::temp_dir().join(format!("dropbox-download-{}", std::process::id()));
    std::fs::write(&path, b"something longer than the clip").unwrap();
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let go = AtomicBool::new(false);
    let to = Download { file: &file, size: 6, stop: &go };
    assert!(scoped.cloud_download(CloudFolder::Other("/Camera Uploads"), "Sub/clip.mov", to).unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"a clip");
    assert!(dropbox.cloud_download(CloudFolder::Library, "Camera Uploads/2026-12-14 10.00.00.jpg", to).is_ok_and(|found| !found));
    assert!(!dropbox.cloud_download(CloudFolder::Other("/Camera Uploads"), "gone.jpg", to).unwrap());
    // Asked to stop, it asks Dropbox for nothing more.
    let stop = AtomicBool::new(true);
    let before = mock.requests();
    let stopped = dropbox.cloud_download(CloudFolder::Other("/Camera Uploads"), "Sub/clip.mov", Download { stop: &stop, ..to });
    assert!(stopped.is_err_and(|e| e.to_string().contains("stopped")));
    assert_eq!(mock.requests(), before, "nothing asked of Dropbox");
    std::fs::remove_file(&path).unwrap();

    // Paths that would leave the folder, or aren't one.
    for bad in ["../Photos/x.jpg", "a//b", "", "./a"] {
        let to = Download { file: &tempfile(), size: 0, stop: &go };
        assert!(matches!(dropbox.cloud_download(CloudFolder::Other("/Camera Uploads"), bad, to), Err(StoreError::UnsafePath(_))), "{bad:?}");
    }
    for bad in ["Camera Uploads", "/", "/a/../b", ""] {
        assert!(matches!(dropbox.cloud_files(CloudFolder::Other(bad)), Err(StoreError::UnsafePath(_))), "{bad:?}");
    }
}

fn tempfile() -> std::fs::File {
    let path = std::env::temp_dir().join(format!("dropbox-unused-{}", std::process::id()));
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path).unwrap()
}

/// Watching a folder: a cursor for it as it is, a long poll (sent with no token, its wait kept within what Dropbox
/// takes) that answers when something inside changes and not for changes elsewhere, the changes since the cursor,
/// Dropbox's backoff passed on, and a reset cursor reported as such.
#[test]
fn a_folder_is_watched_through_a_cursor_and_a_long_poll() {
    use flock_dropbox::Poll;
    use std::time::Duration;
    let mock = Mock::start();
    mock.state.lock().unwrap().put("/Camera Uploads/old.jpg", b"old");
    let client = mock.client();
    assert_eq!(client.latest_cursor("/Nowhere", true), Err(Error::NotFound));
    let cursor = client.latest_cursor("/Camera Uploads", true).unwrap();
    // Nothing changed: the poll waits, then says so.
    assert_eq!(client.longpoll(&cursor, Duration::from_secs(1)).unwrap(), Poll { changes: false, backoff: None });
    mock.state.lock().unwrap().put("/Photos/elsewhere.jpg", b"x");
    assert!(!client.longpoll(&cursor, Duration::from_secs(30)).unwrap().changes, "a change outside the folder");
    {
        let state = mock.state.lock().unwrap();
        // Asked for 1 second: Dropbox's shortest is 30.
        assert_eq!(state.longpolls.iter().map(|(_, t)| *t).collect::<Vec<_>>(), vec![30, 30]);
    }
    mock.state.lock().unwrap().put("/Camera Uploads/Sub/new.jpg", b"new");
    mock.state.lock().unwrap().backoff = Some(2);
    assert_eq!(client.longpoll(&cursor, Duration::from_secs(600)).unwrap(), Poll { changes: true, backoff: Some(Duration::from_secs(2)) });
    assert_eq!(mock.state.lock().unwrap().longpolls.last().unwrap().1, 480);
    let (changed, next) = client.changes(&cursor).unwrap();
    assert_eq!(changed, vec!["/Camera Uploads/Sub/new.jpg"]);
    assert!(!client.longpoll(&next, Duration::from_secs(30)).unwrap().changes, "nothing since the new cursor");
    client.delete("/Camera Uploads/old.jpg", None).unwrap();
    let (changed, next) = client.changes(&next).unwrap();
    assert_eq!(changed, vec!["/camera uploads/old.jpg"], "a deleted file");

    mock.state.lock().unwrap().reset_cursors();
    assert_eq!(client.longpoll(&next, Duration::from_secs(30)), Err(Error::Reset));
    assert_eq!(client.changes(&next), Err(Error::Reset));
    let fresh = client.latest_cursor("/Camera Uploads", true).unwrap();
    assert!(!client.longpoll(&fresh, Duration::from_secs(30)).unwrap().changes);
}

/// The folder watch: a change inside reports once seen, hidden files and folders beside it don't, a reset counts as a
/// change, and a folder that's gone is a problem until it's back.
#[test]
fn the_folder_watch_reports_changes_resets_and_a_missing_folder() {
    use flock_dropbox::watch::{watch_folder, Watcher};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    #[derive(Default)]
    struct Seen {
        changes: Mutex<usize>,
        problems: Mutex<Vec<Option<String>>>,
    }
    impl Watcher for Seen {
        fn changed(&self) {
            *self.changes.lock().unwrap() += 1;
        }
        fn problem(&self, problem: Option<String>) {
            self.problems.lock().unwrap().push(problem);
        }
    }
    let eventually = |what: &str, test: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_secs(10);
        while !test() {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mock = Mock::start();
    mock.state.lock().unwrap().put("/Inbox/old.jpg", b"old");
    let seen = Arc::new(Seen::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (client, watcher, stopping) = (mock.client(), seen.clone(), stop.clone());
    let thread = std::thread::spawn(move || watch_folder(&client, "/Inbox", Duration::from_secs(30), &stopping, watcher.as_ref()));
    let polls = |n: usize| mock.state.lock().unwrap().longpolls.len() >= n;
    eventually("polling", &|| polls(1));

    {
        let mut state = mock.state.lock().unwrap();
        state.put("/Inbox/.dropbox.device", b"x");
        state.put("/Inbox Old/x.jpg", b"x");
    }
    let before = mock.state.lock().unwrap().longpolls.len();
    eventually("two more polls", &|| polls(before + 2));
    assert_eq!(*seen.changes.lock().unwrap(), 0, "hidden, or beside the folder");

    mock.state.lock().unwrap().put("/Inbox/new.jpg", b"new");
    eventually("the change", &|| *seen.changes.lock().unwrap() == 1);
    mock.state.lock().unwrap().reset_cursors();
    eventually("the reset", &|| *seen.changes.lock().unwrap() == 2);

    mock.state.lock().unwrap().refuse = Some(("2/files/list_folder/get_latest_cursor".into(), 409, "path/not_found/".into(), 1));
    mock.state.lock().unwrap().reset_cursors();
    eventually("missing", &|| seen.problems.lock().unwrap().iter().any(|p| p.as_deref() == Some("not in Dropbox")));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    thread.join().unwrap();
}

#[test]
fn an_unchanged_file_is_checked_from_the_listing_and_a_damaged_one_written_again() {
    let mock = Mock::start();
    let store = store(&mock);
    // Its rows folder made by another client in other letter case, which Dropbox keeps and lists.
    mock.state.lock().unwrap().put("/Photos/.photoflock/index/a.base/Rows/.keep", b"");
    mock.state.lock().unwrap().clock = 2000;
    let folder = ManifestedFolder::new(&store, "index/a.base", &[]);
    let files = || vec![("rows/2024-07-".to_string(), "rows", b"july".to_vec(), 1i64), ("rows/2024-08-".to_string(), "rows", b"august".to_vec(), 1)];
    folder.replace_with(2000, 3600, 86400, files(), None, |_| false).unwrap();
    let listed = folder.manifest().unwrap().unwrap().files;
    mock.state.lock().unwrap().calls.clear();
    // Only the manifest downloaded and uploaded: the listing's content hashes match.
    folder.replace_with(2100, 3600, 0, files(), None, |_| false).unwrap();
    let calls = mock.state.lock().unwrap().calls.clone();
    assert_eq!(calls.iter().filter(|c| c.contains("download")).count(), 1, "only the manifest: {calls:?}");
    assert_eq!(calls.iter().filter(|c| c.contains("upload")).count(), 1, "only the manifest: {calls:?}");
    // Damaged from outside (a sync client, a hand edit): written again. Long after, nothing listed is swept for its case.
    let july = listed.iter().find(|e| e.path.starts_with("rows/2024-07-")).unwrap().path.clone();
    mock.state.lock().unwrap().put(&format!("/Photos/.photoflock/index/a.base/{july}"), b"jul");
    folder.replace_with(9000, 3600, 0, files(), None, |_| false).unwrap();
    let state = mock.state.lock().unwrap();
    assert_eq!(state.data(&format!("/photos/.photoflock/index/a.base/{july}")).unwrap(), b"july");
    assert!(listed.iter().all(|e| state.data(&format!("/photos/.photoflock/index/a.base/{}", e.path)).is_some()));
}
