//! Filing devices' lists of changes and withdrawing removed devices', against the stores they go to: a folder, one that
//! fails or takes its time, and Dropbox (an in-memory one, `mock`). `connect.rs` has the requests.

use flock_format::envelope::Envelope;
use flock_format::json::Json;
use flock_protocol::{AllowedHow, ConnectKey, DeviceState, EditsFiled, EditsRequest, EnrolRequest, ErrorCode};
use flock_store::{Clock, LocalStore, Store, StoreError};
use photoflock_server::access::{Access, Bearer, Known, Source};
use photoflock_server::edits::Edits;
use photoflock_server::library::Library;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Barrier};

#[allow(dead_code)]
#[path = "../../flock-dropbox/tests/mock/mod.rs"]
mod mock;

const HELPER: &str = "6f1c2a4e-0d2b-4c39-9a51-3f7d0e8b1c22";
const LIBRARY: &str = "9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d";
const NOW: i64 = 1_800_000_000;

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Setup {
    temp: Temp,
    access: Arc<Access>,
    library: Arc<Library>,
    edits: Edits,
    time: Arc<AtomicI64>,
}

fn library_file() -> Vec<u8> {
    let value = Json::parse(format!(r#"{{"libraryID":"{LIBRARY}"}}"#).as_bytes()).unwrap();
    Envelope::new("library", "library", 1, NOW, "mac", value).encode()
}

/// With the library in a folder, as `wrap` makes it.
fn setup(name: &str, wrap: impl Fn(LocalStore) -> Arc<dyn Store>) -> Setup {
    let temp = Temp(std::env::temp_dir().join(format!("photoflock-edits-{name}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&temp.0);
    std::fs::create_dir_all(temp.0.join(".photoflock/edits")).unwrap();
    std::fs::write(temp.0.join(".photoflock/library.json"), library_file()).unwrap();
    let store = wrap(LocalStore::open(&temp.0.join(".photoflock")).unwrap());
    let time = Arc::new(AtomicI64::new(NOW));
    let ticking = time.clone();
    let clock: Clock = Arc::new(move || ticking.load(Ordering::SeqCst));
    let access = Arc::new(Access::open(&temp.0.join("access.sqlite"), clock.clone()).unwrap());
    let library = Arc::new(Library::at(HELPER, store));
    let edits = Edits::new(HELPER, library.clone(), access.clone(), clock);
    Setup { temp, access, library, edits, time }
}

impl Setup {
    /// A device connected and allowed.
    fn device(&self, id: &str) -> Known {
        let key = ConnectKey { helper: HELPER.into(), key_id: "k".into(), secret: [7; 32], created_at: NOW };
        let request = EnrolRequest::new(&key, &self.access.nonce(None).unwrap(), id, "Kitchen phone");
        let token = self.access.enrol(HELPER, "certificate", &request, None, |_| Some(([7; 32], Source::Library))).unwrap().token;
        for waiting in self.access.list(None).devices.iter().filter(|d| d.state == DeviceState::Waiting) {
            assert!(self.access.allow(&waiting.id, AllowedHow::Page, None).unwrap());
        }
        match self.access.bearer(&token).unwrap() {
            Bearer::Known(known) => known,
            _ => panic!("{id} isn't known"),
        }
    }
    fn send(&self, known: &Known, base: i64, stars: i64) -> Result<EditsFiled, ErrorCode> {
        let changes = format!(
            r#"[{{"id":"0b0f6f0e-6f0a-4a53-9a55-0f8c8f3f2b11","root":"library","path":"a.jpg","rating":{stars},"changedAt":"2026-01-02T03:04:05Z"}}]"#
        );
        let request = EditsRequest { base, library: LIBRARY.into(), changes: Json::parse(changes.as_bytes()).unwrap() };
        self.edits.file(known, request.to_json().to_compact().as_bytes()).map_err(|e| e.code)
    }
    /// The revision of a device's list and how many changes it has.
    fn list(&self, device: &str) -> Option<(i64, usize)> {
        let list = Envelope::decode(&self.library.pinned().unwrap().data(&format!("edits/{device}.json")).unwrap()?).unwrap();
        Some((list.revision, list.value.get("changes").unwrap().as_array().unwrap().len()))
    }
}

/// A folder where a write waits for the test twice (as it starts, and before it's made), while `slow`, and one name can't
/// be read.
struct Awkward {
    inner: LocalStore,
    slow: Arc<AtomicBool>,
    waits: Arc<Barrier>,
    unreadable: Option<&'static str>,
}

impl Store for Awkward {
    fn data(&self, path: &str) -> flock_store::Result<Option<Vec<u8>>> {
        match self.unreadable {
            Some(name) if path == name => Err(StoreError::Io(std::io::Error::other("unreadable"))),
            _ => self.inner.data(path),
        }
    }
    fn write(&self, path: &str, data: &[u8]) -> flock_store::Result<()> {
        if self.slow.swap(false, Ordering::SeqCst) {
            self.waits.wait();
            self.waits.wait();
        }
        self.inner.write(path, data)
    }
    fn create_exclusively(&self, path: &str, data: &[u8]) -> flock_store::Result<bool> {
        self.inner.create_exclusively(path, data)
    }
    fn retire(&self, path: &str) -> flock_store::Result<Option<Vec<u8>>> {
        self.inner.retire(path)
    }
    fn remove(&self, path: &str) -> flock_store::Result<()> {
        self.inner.remove(path)
    }
    fn files(&self, folder: &str) -> flock_store::Result<Vec<String>> {
        self.inner.files(folder)
    }
    fn names(&self, folder: &str) -> flock_store::Result<Vec<String>> {
        self.inner.names(folder)
    }
    fn changed_at(&self, path: &str) -> flock_store::Result<Option<i64>> {
        self.inner.changed_at(path)
    }
    fn remove_empty_folders(&self, folder: &str) {
        self.inner.remove_empty_folders(folder)
    }
    fn locked(&self, folder: &str, body: &mut dyn FnMut() -> flock_store::Result<()>) -> flock_store::Result<()> {
        self.inner.locked(folder, body)
    }
}

#[test]
fn a_list_on_its_way_while_its_device_is_removed_is_withdrawn_once_there() {
    let (slow, waits) = (Arc::new(AtomicBool::new(false)), Arc::new(Barrier::new(2)));
    let s = setup("crossing", |inner| Arc::new(Awkward { inner, slow: slow.clone(), waits: waits.clone(), unreadable: None }));
    let (phone, other) = (s.device("PHONE-1"), s.device("PHONE-2"));
    slow.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let sending = scope.spawn(|| s.send(&phone, 0, 3));
        waits.wait();
        // Its second request isn't kept waiting, another device's is filed, and withdrawing waits for neither.
        assert_eq!(s.send(&phone, 0, 4), Err(ErrorCode::Busy));
        assert!(s.send(&other, 0, 5).unwrap().filed);
        assert!(s.access.remove("PHONE-1").unwrap());
        assert_eq!(s.edits.retire(), Ok(0));
        waits.wait();
        assert!(sending.join().unwrap().unwrap().filed);
    });
    assert_eq!(s.list("PHONE-1"), Some((1, 1)));
    assert_eq!((s.edits.retire(), s.list("PHONE-1"), s.list("PHONE-2")), (Ok(1), Some((2, 0)), Some((1, 1))));
    assert_eq!(s.send(&phone, 2, 3), Err(ErrorCode::NotApproved));
}

#[test]
fn a_list_that_cant_be_read_keeps_no_other_from_being_withdrawn() {
    let awkward = |inner| -> Arc<dyn Store> {
        Arc::new(Awkward { inner, slow: Arc::default(), waits: Arc::new(Barrier::new(2)), unreadable: Some("edits/A.json") })
    };
    let s = setup("unreadable", awkward);
    let (a, b) = (s.device("A"), s.device("B"));
    std::fs::write(s.temp.0.join(".photoflock/edits/A.json"), b"{}").unwrap();
    assert_eq!(s.send(&a, 0, 1), Err(ErrorCode::Busy));
    assert!(s.send(&b, 0, 1).unwrap().filed);
    assert!(s.access.remove("A").unwrap() && s.access.remove("B").unwrap());
    let failed = s.edits.retire().unwrap_err();
    assert!(failed.contains("A.json"), "{failed}");
    assert_eq!(s.list("B"), Some((2, 0)));
    assert_eq!(s.edits.retire(), Ok(0), "not every minute");
    s.time.fetch_add(10 * 60, Ordering::SeqCst);
    assert!(s.edits.retire().is_err(), "tried again");
}

#[test]
fn ids_that_differ_in_letter_case_alone_dont_share_a_list() {
    let s = setup("case", |inner| Arc::new(inner));
    let (upper, lower) = (s.device("PHONE-1"), s.device("phone-1"));
    assert!(s.send(&upper, 0, 3).unwrap().filed);
    // Whether the disk tells the two names apart or not.
    assert_eq!(s.send(&lower, 0, 5), Err(ErrorCode::BadRequest));
    assert_eq!(s.library.pinned().unwrap().names("edits").unwrap(), ["PHONE-1.json"]);
    assert_eq!(s.list("PHONE-1"), Some((1, 1)));
}

#[test]
fn another_library_put_in_place_is_gone_through_too() {
    let s = setup("switched", |inner| Arc::new(inner));
    let phone = s.device("PHONE-1");
    assert!(s.send(&phone, 0, 3).unwrap().filed);
    let list = std::fs::read(s.temp.0.join(".photoflock/edits/PHONE-1.json")).unwrap();
    s.access.remove("PHONE-1").unwrap();
    assert_eq!((s.edits.retire(), s.edits.retire()), (Ok(1), Ok(0)));
    let second = s.temp.0.join("second");
    std::fs::create_dir_all(second.join("edits")).unwrap();
    std::fs::write(second.join("edits/PHONE-1.json"), list).unwrap();
    s.library.install(Some(Arc::new(LocalStore::open(&second).unwrap())));
    assert_eq!((s.edits.retire(), s.list("PHONE-1")), (Ok(1), Some((2, 0))));
}

/// An older server keeps no switch, and replaces a device's row when it allows it again.
#[test]
fn off_stays_off_through_an_older_server() {
    let s = setup("older", |inner| Arc::new(inner));
    let phone = s.device("PHONE-1");
    assert!(s.access.set_edits("PHONE-1", false).unwrap());
    let db = rusqlite::Connection::open(s.temp.0.join("access.sqlite")).unwrap();
    let columns = "device,name,token_sha256,enrolled_at,seen_at,revoked_at,how,grant_id,granted_sha256";
    db.execute_batch(&format!(
        "CREATE TEMP TABLE was AS SELECT * FROM devices; INSERT OR REPLACE INTO devices({columns}) SELECT {columns} FROM was;"
    ))
    .unwrap();
    assert_eq!(s.send(&phone, 0, 3), Err(ErrorCode::EditsOff));
    assert_eq!(s.access.list(None).devices[0].edits, Some(false));
}

#[test]
fn a_library_in_dropbox_has_the_lists_too() {
    let dropbox = mock::Mock::start();
    dropbox.state.lock().unwrap().put("/Photos/.photoflock/library.json", &library_file());
    let s = setup("dropbox", |_| Arc::new(flock_dropbox::DropboxStore::new(dropbox.client(), "/Photos/.photoflock").unwrap()));
    let phone = s.device("PHONE-1");
    assert_eq!(s.send(&phone, 0, 3).unwrap().revision, 1);
    assert_eq!(s.send(&phone, 1, 4).unwrap().revision, 2);
    let late = s.send(&phone, 0, 3).unwrap();
    assert_eq!((late.filed, late.revision), (false, 2));
    assert!(dropbox.state.lock().unwrap().data("/Photos/.photoflock/edits/PHONE-1.json").is_some());
    s.access.remove("PHONE-1").unwrap();
    assert_eq!((s.edits.retire(), s.list("PHONE-1")), (Ok(1), Some((3, 0))));
    let asked = dropbox.requests();
    assert_eq!((s.edits.retire(), dropbox.requests()), (Ok(0), asked), "nothing asked of Dropbox with nothing to do");
}
