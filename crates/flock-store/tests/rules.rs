//! The Mac's rules for writing `.photoflock`, each held by a test.

use flock_format::envelope::Envelope;
use flock_format::json::Json;
use flock_format::lease::{self, Lease, Timing};
use flock_format::library::HelperKind;
use flock_format::manifest::Manifest;
use flock_store::devices::{self, Recorded};
use flock_store::folder::ManifestedFolder;
use flock_store::{LeaseFile, LocalStore, Store, StoreError, Taking};
use std::fs;
use std::path::PathBuf;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Temp {
        let path = std::env::temp_dir().join(format!("flock-store-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Temp(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const NOW: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn store(temp: &Temp) -> LocalStore {
    LocalStore::open(&temp.0).unwrap()
}

fn hidden_files(temp: &Temp) -> Vec<String> {
    fs::read_dir(&temp.0).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.starts_with('.')).collect()
}

#[test]
fn writes_are_whole_and_leave_no_temporary_files() {
    let temp = Temp::new();
    let store = store(&temp);
    store.write("a/b.json", b"one").unwrap();
    store.write("a/b.json", b"two").unwrap();
    assert_eq!(fs::read(temp.0.join("a/b.json")).unwrap(), b"two");
    assert!(hidden_files(&temp).is_empty());
}

#[test]
fn paths_never_leave_the_store() {
    let temp = Temp::new();
    let outside = Temp::new();
    let store = store(&temp);
    for path in ["../escape.json", "/etc/passwd", "a/../../b", "", "./a"] {
        assert!(matches!(store.write(path, b"x"), Err(StoreError::UnsafePath(_))), "{path}");
    }
    // A link planted in the folder (pointing at the photos, say) is never followed.
    if !symlink_dir(&outside.0, &temp.0.join("index")) {
        return; // Windows without the right to make links.
    }
    assert!(matches!(store.write("index/x.rows", b"x"), Err(StoreError::UnsafePath(_))));
    assert!(matches!(store.remove("index/anything"), Err(StoreError::UnsafePath(_))));
    assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 0);
    // And a store that is itself a link isn't opened.
    let link = std::env::temp_dir().join(format!("flock-link-{}", uuid::Uuid::new_v4()));
    assert!(symlink_dir(&outside.0, &link));
    assert!(LocalStore::open(&link).is_err());
    let _ = fs::remove_file(&link).or_else(|_| fs::remove_dir(&link));
}

/// A symbolic link to a folder; false where the system won't make one (Windows without Developer Mode or an
/// administrator's rights).
fn symlink_dir(target: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
        true
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }
}

/// A junction (which any user may make, unlike a symbolic link) planted in the folder is never followed either.
#[cfg(windows)]
#[test]
fn junctions_are_never_followed() {
    let temp = Temp::new();
    let outside = Temp::new();
    let store = store(&temp);
    let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(temp.0.join("index")).arg(&outside.0).output().unwrap();
    assert!(made.status.success(), "{made:?}");
    assert!(matches!(store.write("index/x.rows", b"x"), Err(StoreError::UnsafePath(_))));
    assert!(matches!(store.remove("index/anything"), Err(StoreError::UnsafePath(_))));
    assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 0);
    let _ = fs::remove_dir(temp.0.join("index"));
}

/// On Windows a path from elsewhere never names a stream, a device or a name Win32 changes.
#[cfg(windows)]
#[test]
fn windows_names_are_refused() {
    let temp = Temp::new();
    let store = store(&temp);
    for path in ["a.json:stream", "NUL", "index/con.json", "a.", "a\\..\\..\\b", "C:/x"] {
        assert!(matches!(store.write(path, b"x"), Err(StoreError::UnsafePath(_))), "{path}");
    }
}

#[test]
fn the_manifest_is_saved_last_and_lists_what_was_added() {
    let temp = Temp::new();
    let store = store(&temp);
    let folder = ManifestedFolder::new(&store, "index/x.base", &["lease.json"]);
    let (update, entry) = folder
        .update(NOW, DAY, DAY, |t| {
            // Before the body's files, only the placeholder is there.
            let placeholder = Manifest::decode(&store.data("index/x.base/manifest.json").unwrap().unwrap()).unwrap();
            assert!(placeholder.is_placeholder());
            t.files.clear();
            t.add_hashed(b"rows", "rows/2024-07-", "rows", Some(1))
        })
        .unwrap();
    assert!(update.saved && update.started_fresh);
    assert_eq!(update.manifest.files, vec![flock_format::manifest::Entry { revision: Some(NOW), ..entry.clone() }]);
    assert_eq!(update.manifest.revision, Some(NOW));
    assert!(entry.path.starts_with("rows/2024-07-") && entry.path.len() == "rows/2024-07-".len() + 16 + 5);
    assert_eq!(folder.verified_data(&entry).unwrap().unwrap(), b"rows");
}

#[test]
fn a_failed_change_saves_no_manifest_and_its_files_are_swept_later() {
    let temp = Temp::new();
    let store = store(&temp);
    let folder = ManifestedFolder::new(&store, "f", &[]);
    folder.update(NOW, DAY, DAY, |t| t.add_hashed(b"good", "", "bin", None)).unwrap();
    let before = store.data("f/manifest.json").unwrap();
    let failed = folder.update(NOW + 10, DAY, DAY, |t| {
        t.add_hashed(b"half", "", "bin", None)?;
        Err::<(), _>(StoreError::Io(std::io::Error::other("crash")))
    });
    assert!(failed.is_err());
    assert_eq!(store.data("f/manifest.json").unwrap(), before);
    let (update, _) = folder.update(NOW + 20, DAY, DAY, |t| t.add_hashed(b"next", "", "bin", None)).unwrap();
    let files = store.files("f").unwrap();
    assert_eq!(files.len(), 3, "{files:?}"); // good, next, and the manifest; `half` swept
    assert!(update.manifest.files.iter().all(|e| e.path != flock_format::manifest::Entry::of("", b"half").sha256[..16].to_string() + ".bin"));
}

#[test]
fn an_unreadable_or_newer_manifest_stops_the_change() {
    for bytes in [b"{not json".as_slice(), br#"{"format":99,"writtenAt":"2026-01-01T00:00:00Z","files":[]}"#.as_slice()] {
        let temp = Temp::new();
        let store = store(&temp);
        store.write("f/manifest.json", bytes).unwrap();
        store.write("f/kept.bin", b"someone's").unwrap();
        let folder = ManifestedFolder::new(&store, "f", &[]);
        assert!(matches!(folder.update(NOW, DAY, DAY, |_| Ok(())), Err(StoreError::Format(..))));
        assert_eq!(store.data("f/manifest.json").unwrap().unwrap(), bytes);
        assert!(store.data("f/kept.bin").unwrap().is_some());
    }
}

#[test]
fn recent_files_without_a_manifest_are_left_alone() {
    let temp = Temp::new();
    let store = store(&temp);
    store.write("f/arriving.bin", b"x").unwrap();
    let folder = ManifestedFolder::new(&store, "f", &[]);
    let changed = store.changed_at("f/arriving.bin").unwrap().unwrap();
    assert!(matches!(folder.update(changed + 10, DAY, DAY, |_| Ok(())), Err(StoreError::UnlistedFiles(_))));
    assert!(store.data("f/manifest.json").unwrap().is_none());
    // Once they've sat a day, they're leftovers, swept by the first manifest.
    let (update, _) = folder.update(changed + DAY, DAY, DAY, |_| Ok(())).unwrap();
    assert!(update.started_fresh);
    assert!(store.data("f/arriving.bin").unwrap().is_none());
}

#[test]
fn a_recent_unlisted_file_is_kept_until_it_has_sat_the_retiring_delay() {
    // Another writer's shard on another copy of a synced folder, arriving ahead of its manifest: never swept at once.
    let temp = Temp::new();
    let store = store(&temp);
    let folder = ManifestedFolder::new(&store, "f", &[]);
    store.write("f/theirs.bin", b"theirs").unwrap();
    let changed = store.changed_at("f/theirs.bin").unwrap().unwrap();
    folder.update(changed + DAY, DAY, DAY, |t| t.add_hashed(b"mine", "", "bin", None)).unwrap();
    store.write("f/theirs2.bin", b"theirs").unwrap();
    let changed = store.changed_at("f/theirs2.bin").unwrap().unwrap();
    folder.update(changed + 10, DAY, 0, |t| t.add_hashed(b"mine", "", "bin", None)).unwrap();
    assert!(store.data("f/theirs2.bin").unwrap().is_some(), "recent: kept");
    folder.update(changed + DAY, DAY, 0, |t| t.add_hashed(b"mine", "", "bin", None)).unwrap();
    assert!(store.data("f/theirs2.bin").unwrap().is_none(), "a day old: swept");
}

#[test]
fn retired_files_stay_a_day_and_foreign_names_are_never_swept() {
    let temp = Temp::new();
    let store = store(&temp);
    store.write("f/lease.json", b"lease").unwrap();
    let folder = ManifestedFolder::new(&store, "f", &["lease.json"]);
    let (first, old) = folder.update(NOW, DAY, DAY, |t| t.add_hashed(b"old", "rows/a-", "rows", None)).unwrap();
    assert!(first.saved);
    folder
        .update(NOW + 60, DAY, DAY, |t| {
            t.files.clear();
            t.add_hashed(b"new", "rows/a-", "rows", None)
        })
        .unwrap();
    assert!(store.data(&format!("f/{}", old.path)).unwrap().is_some(), "kept for readers of the older manifest");
    let (later, _) = folder.update(NOW + 60 + DAY, DAY, DAY, |_| Ok(())).unwrap();
    assert!(later.saved, "a day old: refreshed");
    assert!(later.manifest.retired.is_empty());
    assert!(store.data(&format!("f/{}", old.path)).unwrap().is_none());
    assert_eq!(store.data("f/lease.json").unwrap().unwrap(), b"lease");
}

#[test]
fn an_unchanged_folder_isnt_saved_until_its_refresh() {
    let temp = Temp::new();
    let store = store(&temp);
    let folder = ManifestedFolder::new(&store, "f", &[]);
    folder.update(NOW, DAY, DAY, |t| t.add_hashed(b"a", "", "bin", None)).unwrap();
    let (same, _) = folder.update(NOW + 100, DAY, DAY, |t| t.add_hashed(b"a", "", "bin", None)).unwrap();
    assert!(!same.saved);
    // Revisions only grow, from the clock's seconds, and a file keeps the revision that first listed it.
    let (next, _) = folder.update(NOW + 200, DAY, DAY, |t| t.add_hashed(b"b", "", "bin", None)).unwrap();
    assert_eq!(next.manifest.revision, Some(NOW + 200));
    assert_eq!(next.manifest.files.iter().map(|e| e.revision.unwrap()).collect::<Vec<_>>().iter().min(), Some(&NOW));
}

#[test]
fn a_folder_is_already_as_wanted_only_when_replacing_it_would_change_nothing() {
    let temp = Temp::new();
    let store = store(&temp);
    let folder = ManifestedFolder::new(&store, "f", &["lease.json"]);
    let files = |all: &[&str]| all.iter().map(|d| ("rows/a-".to_string(), "rows", d.as_bytes().to_vec(), 1)).collect::<Vec<_>>();
    let attributes = |writer: &str| std::collections::BTreeMap::from([("writer".to_string(), writer.to_string())]);
    let is = |now: i64, all: &[&str], writer: &str| folder.is_already(now, DAY, files(all), &attributes(writer)).unwrap();
    assert!(!is(NOW, &["one", "two"], "me"), "no manifest");
    assert!(store.files("f").unwrap().is_empty(), "asking writes nothing");
    folder.replace_with(NOW, DAY, DAY, files(&["one", "two"]), Some(attributes("me")), |_| false).unwrap();

    assert!(is(NOW + 1, &["one", "two"], "me"));
    assert!(!is(NOW + 1, &["one"], "me"), "one listed that isn't wanted");
    assert!(!is(NOW + 1, &["one", "two", "three"], "me"), "one wanted that isn't listed");
    assert!(!is(NOW + 1, &["one", "two"], "other"), "other attributes");
    assert!(!is(NOW + DAY, &["one", "two"], "me"), "due its refresh");
    let shard = folder.manifest().unwrap().unwrap().files[0].path.clone();
    store.write(&format!("f/{shard}"), b"damaged").unwrap();
    assert!(!is(NOW + 1, &["one", "two"], "me"), "a damaged file");
    store.remove(&format!("f/{shard}")).unwrap();
    assert!(!is(NOW + 1, &["one", "two"], "me"), "a missing file");
}

fn lease(device: &str, at: i64) -> Lease {
    Lease {
        device: device.into(),
        device_name: device.into(),
        operation: "browseIndex".into(),
        started_at: at,
        heartbeat_at: at,
        stale_after: Timing::BROWSE_INDEX.stale_after,
    }
}

#[test]
fn a_live_lease_of_another_device_is_never_taken() {
    let temp = Temp::new();
    let store = store(&temp);
    let file = LeaseFile::new(&store, "index/x/lease.json");
    store.write(&file.path, &lease("mac", NOW).envelope(1, NOW).encode()).unwrap();
    let stale = Timing::BROWSE_INDEX.stale_after;
    assert_eq!(file.take(&lease("nas", NOW + stale - 1), || {}).unwrap(), Taking::Held(Some(lease("mac", NOW))));
    // Stale once its own window has passed: taken over.
    assert_eq!(file.take(&lease("nas", NOW + stale), || {}).unwrap(), Taking::Taken);
    assert_eq!(file.current(NOW + stale).unwrap().device, "nas");
}

#[test]
fn a_lease_is_judged_by_the_window_its_holder_wrote() {
    let temp = Temp::new();
    let store = store(&temp);
    let file = LeaseFile::new(&store, "lease.json");
    let short = Lease { stale_after: 60, ..lease("mac", NOW) };
    store.write(&file.path, &short.envelope(1, NOW).encode()).unwrap();
    assert_eq!(file.current(NOW + 59).map(|l| l.device), Some("mac".into()));
    assert_eq!(file.current(NOW + 60), None, "not this build's own window");
    // A window past a day is honored only for a day.
    let endless = Lease { stale_after: 1_000_000_000, ..lease("mac", NOW) };
    store.write(&file.path, &endless.envelope(1, NOW).encode()).unwrap();
    assert_eq!(file.current(NOW + lease::MAX_STALE_AFTER - 1).map(|l| l.device), Some("mac".into()));
    assert_eq!(file.current(NOW + lease::MAX_STALE_AFTER), None);
    // A lease without a window isn't a lease: taking moves it aside.
    let mut json = short.to_json();
    if let Json::Object(map) = &mut json {
        map.remove("staleAfter");
    }
    store.write(&file.path, &Envelope::new("lease", "mac", 1, NOW, "mac", json).encode()).unwrap();
    assert_eq!(file.take(&lease("nas", NOW + 1), || {}).unwrap(), Taking::Taken);
}

#[test]
fn a_lease_another_device_takes_during_the_race_wins() {
    let temp = Temp::new();
    let store = store(&temp);
    let file = LeaseFile::new(&store, "lease.json");
    let taking = file
        .take(&lease("nas", NOW), || {
            let _ = store.create_exclusively("lease.json", &lease("mac", NOW).envelope(1, NOW).encode());
        })
        .unwrap();
    assert_eq!(taking, Taking::Held(Some(lease("mac", NOW))));
    assert_eq!(file.current(NOW).unwrap().device, "mac");
    // A stale lease replaced by another device between the read and the retire goes back.
    store.write("lease.json", &lease("old", NOW - 10_000).envelope(1, NOW).encode()).unwrap();
    let taking = file
        .take(&lease("nas", NOW), || {
            store.write("lease.json", &lease("mac2", NOW).envelope(1, NOW).encode()).unwrap();
        })
        .unwrap();
    assert_eq!(taking, Taking::Held(Some(lease("mac2", NOW))));
    assert_eq!(file.current(NOW).unwrap().device, "mac2");
}

#[test]
fn heartbeats_and_release_touch_only_the_devices_own_lease() {
    let temp = Temp::new();
    let store = store(&temp);
    let file = LeaseFile::new(&store, "lease.json");
    assert_eq!(file.take(&lease("nas", NOW), || {}).unwrap(), Taking::Taken);
    assert_eq!(file.renew("nas", NOW, NOW + 30), flock_store::Renewal::Renewed);
    // A lease file still arriving through a sync client doesn't decode: unknown, and the lease isn't given up.
    let good = store.data("lease.json").unwrap().unwrap();
    store.write("lease.json", &good[..good.len() / 2]).unwrap();
    assert_eq!(file.renew("nas", NOW, NOW + 60), flock_store::Renewal::Unknown);
    store.write("lease.json", &good).unwrap();
    assert_eq!(file.renew("nas", NOW, NOW + 60), flock_store::Renewal::Renewed);
    // Taken over while the helper was away.
    store.write("lease.json", &lease("mac", NOW + 400).envelope(1, NOW + 400).encode()).unwrap();
    assert!(matches!(file.renew("nas", NOW, NOW + 400), flock_store::Renewal::Lost(Some(_))));
    file.release("nas", NOW, NOW + 400);
    assert_eq!(file.current(NOW + 400).unwrap().device, "mac");
    file.release("mac", NOW + 400, NOW + 400);
    assert!(store.data("lease.json").unwrap().is_none());
}

#[test]
fn the_helpers_device_file_never_takes_over_anothers() {
    let temp = Temp::new();
    let store = store(&temp);
    let mac = Envelope::new("device", "abc", 3, NOW, "abc", Json::parse(br#"{"name":"Mac","archiveIDs":{}}"#).unwrap());
    store.write("devices/abc.json", &mac.encode()).unwrap();
    assert!(devices::record_self(&store, "abc", "NAS", HelperKind::Nas, "0.1", None, NOW).is_err());
    assert_eq!(store.data("devices/abc.json").unwrap().unwrap(), mac.encode());

    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Nas, "0.1", None, NOW).unwrap(), Recorded::Written);
    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Nas, "0.1", None, NOW + 60).unwrap(), Recorded::Unchanged);
    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Nas, "0.2", None, NOW + 120).unwrap(), Recorded::Written);
    // A new address or certificate is written at once, so devices find the helper.
    let connection = Json::parse(br#"{"addresses":["192.168.1.20:8788"],"fingerprint":"ab","protocol":1}"#).unwrap();
    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Nas, "0.2", Some(&connection), NOW + 180).unwrap(), Recorded::Written);
    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Nas, "0.2", Some(&connection), NOW + 240).unwrap(), Recorded::Unchanged);
    let mine = Envelope::decode(&store.data("devices/nas.json").unwrap().unwrap()).unwrap();
    assert_eq!(mine.revision, 3);
    assert_eq!(HelperKind::of_device(&mine), Some(HelperKind::Nas));
    assert_eq!(mine.value.get("helper").unwrap().get("connection"), Some(&connection));
    assert!(mine.value.get("archiveIDs").is_none() && mine.value.get("folders").is_none());
    assert_eq!(devices::others(&store, "nas").unwrap().len(), 1);
    // A kind it didn't write is written at once.
    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Mac, "0.2", Some(&connection), NOW + 300).unwrap(), Recorded::Written);
    let mine = Envelope::decode(&store.data("devices/nas.json").unwrap().unwrap()).unwrap();
    assert_eq!(HelperKind::of_device(&mine), Some(HelperKind::Mac));
    assert_eq!(devices::record_self(&store, "nas", "NAS", HelperKind::Windows, "0.2", Some(&connection), NOW + 360).unwrap(), Recorded::Written);
    let mine = Envelope::decode(&store.data("devices/nas.json").unwrap().unwrap()).unwrap();
    assert_eq!(mine.value.get("helper").unwrap().get("kind").and_then(Json::as_str), Some("windows"));
    assert_eq!(HelperKind::of_device(&mine), Some(HelperKind::Windows));
}

#[test]
fn a_held_lease_heartbeats_at_the_clocks_time_and_is_given_back_on_drop() {
    use flock_store::{Holding, LeaseHolder};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;
    let temp = Temp::new();
    let store: Arc<dyn Store> = Arc::new(store(&temp));
    let clock_time = Arc::new(AtomicI64::new(NOW));
    let clock: flock_store::Clock = {
        let time = clock_time.clone();
        Arc::new(move || time.load(Ordering::SeqCst))
    };
    let file = LeaseFile::new(store.as_ref(), "lease.json");
    let Holding::Taken(holder) =
        LeaseHolder::hold(store.clone(), "lease.json", "nas", "NAS", "browseIndex", Timing::BROWSE_INDEX, clock.clone()).unwrap()
    else {
        panic!("not taken")
    };
    // A long pass later, the write is confirmed with a heartbeat written now, not at the pass's start.
    clock_time.store(NOW + 7200, Ordering::SeqCst);
    assert!(holder.confirm());
    assert_eq!(file.current(NOW + 7200).unwrap().heartbeat_at, NOW + 7200);
    // Another device can't take it while it's live.
    assert!(matches!(
        LeaseHolder::hold(store.clone(), "lease.json", "mac", "Mac", "browseIndex", Timing::BROWSE_INDEX, clock.clone()).unwrap(),
        Holding::Held(Some(_))
    ));
    drop(holder);
    assert!(store.data("lease.json").unwrap().is_none(), "given back when dropped");

    // Taken over: confirm says so, and dropping leaves the other device's lease alone.
    let Holding::Taken(holder) =
        LeaseHolder::hold(store.clone(), "lease.json", "nas", "NAS", "browseIndex", Timing::BROWSE_INDEX, clock.clone()).unwrap()
    else {
        panic!("not taken")
    };
    store.write("lease.json", &lease("mac", NOW + 7200).envelope(1, NOW + 7200).encode()).unwrap();
    assert!(!holder.confirm());
    drop(holder);
    assert_eq!(file.current(NOW + 7200).unwrap().device, "mac");
}

#[test]
fn temporary_files_have_the_prefix_the_mac_prunes_and_an_extension_a_sync_filter_can_skip() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let temp = Temp::new();
    let store = store(&temp);
    // Catch the temporary files of writes and retires while they're under way.
    let seen = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (root, seen, done) = (temp.0.clone(), seen.clone(), done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                for entry in fs::read_dir(&root).unwrap().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        seen.lock().unwrap().insert(name);
                    }
                }
                std::thread::yield_now();
            }
        })
    };
    let caught = |prefix: &str| seen.lock().unwrap().iter().any(|n: &String| n.starts_with(prefix));
    for i in 0..2000 {
        if caught(".tmp-retired-") && seen.lock().unwrap().iter().any(|n| !n.starts_with(".tmp-retired-")) {
            break;
        }
        store.write("a/b.json", &vec![i as u8; 256 * 1024]).unwrap();
        let _ = store.retire("a/b.json");
    }
    done.store(true, Ordering::SeqCst);
    watcher.join().unwrap();
    assert!(caught(".tmp-retired-") && caught(".tmp-"), "the test caught too little to check: {:?}", seen.lock().unwrap());
    let suffix = format!(".{}", flock_store::TEMPORARY_EXTENSION);
    for name in seen.lock().unwrap().iter() {
        assert!(name.starts_with(".tmp-") && name.ends_with(&suffix), "{name}");
    }
    assert!(hidden_files(&temp).is_empty());
}

#[test]
fn a_damaged_or_missing_file_is_written_again() {
    let temp = Temp::new();
    let store = store(&temp);
    let folder = ManifestedFolder::new(&store, "f", &[]);
    let (first, _) = folder.update(NOW, DAY, DAY, |t| t.add_hashed(b"rows", "rows/2024-07-", "rows", Some(1))).unwrap();
    let stored = temp.0.join("f").join(&first.manifest.files[0].path);
    // Damaged from outside: written again.
    fs::write(&stored, b"row").unwrap();
    folder.update(NOW + 100, DAY, 0, |t| t.add_hashed(b"rows", "rows/2024-07-", "rows", Some(1))).unwrap();
    assert_eq!(fs::read(&stored).unwrap(), b"rows");
    // Gone (someone removed it): written again.
    fs::remove_file(&stored).unwrap();
    folder.update(NOW + 200, DAY, 0, |t| t.add_hashed(b"rows", "rows/2024-07-", "rows", Some(1))).unwrap();
    assert_eq!(fs::read(&stored).unwrap(), b"rows");
}
