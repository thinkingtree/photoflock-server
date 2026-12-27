//! The helper on the sample photos and library, end to end: what it writes, and what it never touches. The output is
//! kept in `conformance/format/rust-output/`, which the app's conformance tests (not in this repository)
//! read through the Mac's own readers. Set `FORMAT_CONFORMANCE_REGENERATE=1` to write it again.

#[allow(dead_code)]
#[path = "../../flock-dropbox/tests/mock/mod.rs"]
mod mock;

use flock_format::time::parse_iso8601;
use photoflock_server::config::{Config, LibraryPhotos, LibrarySource};
use photoflock_server::publish::Outcome;
use photoflock_server::Helper;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const ARCHIVE: &str = "0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c";
const HELPER: &str = "6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f";
const MODIFIED: u64 = 1_700_000_000;

fn conformance() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format")
}
fn now() -> i64 {
    parse_iso8601("2026-12-13T23:56:32Z").unwrap()
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = make_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[cfg(not(unix))]
fn make_writable(_: &Path) -> std::io::Result<()> {
    Ok(())
}
#[cfg(unix)]
fn make_writable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o755))?;
            make_writable(&entry.path())?;
        }
    }
    Ok(())
}

fn copy(from: &Path, to: &Path, modified: Option<u64>) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target, modified);
        } else {
            fs::copy(entry.path(), &target).unwrap();
            if let Some(modified) = modified {
                fs::File::options().write(true).open(&target).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(modified)).unwrap();
            }
        }
    }
}

/// Fails unless every path is a format path: `/`-separated (one leading `/` allowed, as Dropbox paths have), no empty
/// name, never a `\`. Given the paths the helper sent Dropbox, as they were sent, this shows a path built with the
/// system's separator on Windows. On a mounted library `tree()` rebuilds the paths from the files' names, so there it
/// shows only a `\` written into a file's name.
fn assert_format_paths<'a>(paths: impl IntoIterator<Item = &'a String>) {
    for path in paths {
        let names = path.strip_prefix('/').unwrap_or(path);
        assert!(!names.contains('\\') && !names.split('/').any(str::is_empty), "not a format path: {path:?}");
    }
}

/// Every file under `folder` (hidden ones too) with its bytes, by its format path (`/`-separated on every system).
fn tree(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, folder: &Path, into: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(folder) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(base, &path, into);
            } else {
                into.insert(flock_store::paths::format_relative(base, &path).unwrap(), fs::read(&path).unwrap());
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(folder, folder, &mut found);
    found
}

/// The photo folder as a list of names, sizes, modification times and SHA-256s, to show nothing changed.
fn photo_snapshot(folder: &Path) -> Vec<(String, u64, std::time::SystemTime, String)> {
    tree(folder)
        .into_iter()
        .map(|(path, data)| {
            let meta = fs::metadata(folder.join(&path)).unwrap();
            (path, meta.len(), meta.modified().unwrap(), flock_format::hashes::sha256_hex(&data))
        })
        .collect()
}

struct Sample {
    _temp: Temp,
    photos: PathBuf,
    library: PathBuf,
    data: PathBuf,
}

fn sample() -> Sample {
    let root = std::env::temp_dir().join(format!("photoflock-server-{}", uuid::Uuid::new_v4()));
    let photos = root.join("photo");
    let library = root.join("library/.photoflock");
    let data = root.join("data");
    copy(&conformance().join("photos"), &photos, Some(MODIFIED));
    copy(&conformance().join("golden/library-seed"), &library, None);
    fs::create_dir_all(&data).unwrap();
    Sample { _temp: Temp(root), photos, library, data }
}

fn config(sample: &Sample, id: &str, now: i64) -> Config {
    Config {
        photos: Some(sample.photos.clone()),
        library: sample.library.clone(),
        data: sample.data.clone(),
        name: "DiskStation".into(),
        device_kind: flock_format::library::HelperKind::Nas,
        interval: None,
        now: Some(now),
        device_id: Some(id.into()),
        default_time_zone: "UTC".into(),
        status: None,
        status_hosts: vec![],
        api: None,
        addresses: vec![],
        auto_connect: true,
        key_rotation: 86_400,
        key_grace: 3600,
        bonjour: false,
        thumbnails: false,
        previews: photoflock_server::previews::Mode::Off,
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

#[test]
fn the_helper_writes_what_the_mac_reads_and_nothing_else() {
    let sample = sample();
    let photos_before = photo_snapshot(&sample.photos);
    // A Mac's own index for the Archive, which the helper must never touch.
    let mac_index = sample.library.join(format!("index/{ARCHIVE}"));
    fs::create_dir_all(&mac_index).unwrap();
    fs::write(mac_index.join("manifest.json"), b"{\"the Mac's\":true}").unwrap();
    let library_before = tree(&sample.library);

    let mut helper = Helper::open(config(&sample, HELPER, now())).unwrap();
    let report = helper.pass().unwrap();
    assert!(report.complete, "{:?}", report.problems);
    assert_eq!(report.archive.as_deref(), Some(ARCHIVE));
    assert_eq!(report.read, 13);
    assert!(matches!(report.facts, Some(Outcome::Saved { .. })), "{report:?}");
    assert!(matches!(report.base, Some(Outcome::Saved { .. })), "{report:?}");

    // Never a write among the photos.
    assert_eq!(photo_snapshot(&sample.photos), photos_before);
    // Only its own files: the library's are as they were, and it adds only under its own names.
    let after = tree(&sample.library);
    assert_format_paths(after.keys());
    for (path, data) in &library_before {
        assert_eq!(after.get(path), Some(data), "{path} changed");
    }
    for path in after.keys().filter(|p| !library_before.contains_key(*p)) {
        assert!(
            path == &format!("devices/{HELPER}.json")
                || path.starts_with(&format!("facts/{HELPER}/"))
                || path.starts_with(&format!("index/{ARCHIVE}.base/")),
            "wrote {path}"
        );
    }

    // A second pass reads nothing again and changes nothing.
    let report = helper.pass().unwrap();
    assert_eq!((report.read, report.reused), (0, 13));
    assert_eq!(report.facts, Some(Outcome::Unchanged));
    assert_eq!(report.base, Some(Outcome::Unchanged));
    // Nothing is written again, and the lease taken for the first write was given back after it.
    assert_eq!(tree(&sample.library), after);
    assert!(!sample.library.join(format!("index/{ARCHIVE}.base/lease.json")).exists());

    // The output the Mac's test reads.
    fs::remove_dir_all(&mac_index).unwrap();
    let output = conformance().join("rust-output/.photoflock");
    let made = tree(&sample.library);
    if std::env::var("FORMAT_CONFORMANCE_REGENERATE").as_deref() == Ok("1") {
        let _ = fs::remove_dir_all(&output);
        for (path, data) in &made {
            let target = output.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, data).unwrap();
        }
    }
    let stored = tree(&output);
    assert_eq!(stored.keys().collect::<Vec<_>>(), made.keys().collect::<Vec<_>>(), "set FORMAT_CONFORMANCE_REGENERATE=1 to write rust-output again");
    for (path, data) in &made {
        assert!(stored.get(path) == Some(data), "{path} differs from rust-output");
    }
}

#[test]
fn a_library_in_a_folder_has_no_other_folders_to_read() {
    let sample = sample();
    let mut config = config(&sample, HELPER, now());
    // The default, read through the library's cloud account: a folder on disk has none, so there's nothing to report.
    config.other_folders = vec!["/Camera Uploads".into()];
    let mut helper = Helper::open(config).unwrap();
    let report = helper.pass().unwrap();
    assert!(report.complete, "{:?}", report.problems);
    assert!(report.folders.is_empty(), "{:?}", report.folders);
}

#[test]
fn a_fuller_index_from_another_writer_is_never_replaced() {
    let sample = sample();
    let mut fuller = Helper::open(config(&sample, HELPER, now())).unwrap();
    assert!(matches!(fuller.pass().unwrap().base, Some(Outcome::Saved { .. })));
    let published = tree(&sample.library.join(format!("index/{ARCHIVE}.base")));

    // Another helper whose mount holds fewer photos, long after the first one's lease went stale.
    fs::remove_dir_all(sample.photos.join("Screens")).unwrap();
    let other_data = sample.data.join("other");
    fs::create_dir_all(&other_data).unwrap();
    let mut config = config(&sample, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", now() + 3600);
    config.data = other_data;
    let mut lesser = Helper::open(config).unwrap();
    let report = lesser.pass().unwrap();
    assert!(matches!(report.base, Some(Outcome::FullerElsewhere { listed: 13, now: 10, .. })), "{report:?}");
    assert_eq!(tree(&sample.library.join(format!("index/{ARCHIVE}.base"))), published, "the fuller writer's layer stands");
}

#[test]
fn a_fuller_index_from_a_writer_that_has_gone_away_is_replaced() {
    let sample = sample();
    let mut gone = Helper::open(config(&sample, HELPER, now())).unwrap();
    assert!(matches!(gone.pass().unwrap().base, Some(Outcome::Saved { .. })));
    // A helper whose /data was lost comes back with a new ID. The old ID's device file is still active (that lasts 90
    // days), but it hasn't saved its layer for days, so it's no longer writing.
    fs::remove_dir_all(sample.photos.join("Screens")).unwrap();
    let other_data = sample.data.join("other");
    fs::create_dir_all(&other_data).unwrap();
    let later = now() + 3 * 24 * 3600;
    let mut config = config(&sample, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", later);
    config.data = other_data;
    // The Mac that records the Archive is still about.
    let mac = sample.library.join("devices/0123456789abcdef0123456789abcdef.json");
    let text = fs::read_to_string(&mac).unwrap();
    let seen = flock_format::time::iso8601(later);
    let text = with_seen(&text, &seen);
    fs::write(&mac, text).unwrap();
    let report = Helper::open(config).unwrap().pass().unwrap();
    assert!(matches!(report.base, Some(Outcome::Saved { .. })), "{report:?}");
}

/// The device file with its `seenAt` and `modifiedAt` set to `seen`.
fn with_seen(text: &str, seen: &str) -> String {
    let mut json = flock_format::json::Json::parse(text.as_bytes()).unwrap();
    if let flock_format::json::Json::Object(top) = &mut json {
        top.insert("modifiedAt".into(), seen.into());
        if let Some(flock_format::json::Json::Object(value)) = top.get_mut("value") {
            value.insert("seenAt".into(), seen.into());
        }
    }
    json.to_pretty()
}

#[test]
fn a_live_lease_holds_the_layer_for_its_writer() {
    let sample = sample();
    let folder = sample.library.join(format!("index/{ARCHIVE}.base"));
    fs::create_dir_all(&folder).unwrap();
    let lease = flock_format::lease::Lease {
        device: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        device_name: "Other NAS".into(),
        operation: "browseIndex".into(),
        started_at: now() - 10,
        heartbeat_at: now() - 10,
        stale_after: flock_format::lease::Timing::BROWSE_INDEX.stale_after,
    };
    fs::write(folder.join("lease.json"), lease.envelope(1, now() - 10).encode()).unwrap();
    let report = Helper::open(config(&sample, HELPER, now())).unwrap().pass().unwrap();
    assert_eq!(report.base, Some(Outcome::Held("Other NAS".into())));
    assert!(!folder.join("manifest.json").exists());
    assert_eq!(fs::read(folder.join("lease.json")).unwrap(), lease.envelope(1, now() - 10).encode(), "the other device's lease is left alone");
}

#[test]
fn a_layer_a_newer_app_wrote_in_a_newer_row_format_is_left_alone() {
    let sample = sample();
    let folder = sample.library.join(format!("index/{ARCHIVE}.base"));
    fs::create_dir_all(&folder).unwrap();
    let manifest = format!(
        r#"{{"attributes":{{"id":"{ARCHIVE}","kind":"browseIndex","layer":"base","people":"0","role":"archive","rowFormat":"2","writer":"newer-nas"}},"files":[],"format":1,"retired":[],"writtenAt":"2026-12-01T00:00:00Z"}}"#
    );
    fs::write(folder.join("manifest.json"), &manifest).unwrap();
    let report = Helper::open(config(&sample, HELPER, now())).unwrap().pass().unwrap();
    assert_eq!(report.base, Some(Outcome::NewerFormat { writer: "newer-nas".into(), format: 2 }));
    assert_eq!(fs::read_to_string(folder.join("manifest.json")).unwrap(), manifest);
}

#[cfg(unix)]
#[test]
fn a_file_that_cant_be_read_keeps_what_was_read_of_it() {
    use std::os::unix::fs::PermissionsExt;
    let sample = sample();
    let mut helper = Helper::open(config(&sample, HELPER, now())).unwrap();
    helper.pass().unwrap();
    let published = tree(&sample.library);
    // Changed (so it must be read again), and unreadable.
    let file = sample.photos.join("clock.jpg");
    fs::File::options().write(true).open(&file).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(MODIFIED + 5)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&file).is_ok() {
        return; // Running as root: permissions don't stop the read.
    }
    let report = helper.pass().unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(report.complete, "{report:?}");
    assert_eq!((report.unreadable, report.files), (1, 13));
    assert_eq!(report.facts, Some(Outcome::Unchanged));
    assert_eq!(report.base, Some(Outcome::Unchanged));
    assert_eq!(tree(&sample.library), published, "not published as deleted");
}

#[test]
fn a_stopped_pass_keeps_what_it_read_and_publishes_nothing() {
    let sample = sample();
    let mut helper = Helper::open(config(&sample, HELPER, now())).unwrap();
    helper.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let report = helper.pass().unwrap();
    assert!(!report.complete);
    assert!(report.facts.is_none() && report.base.is_none());
    assert!(!sample.library.join("facts").exists() && !sample.library.join("index").exists());
}

#[test]
fn a_raws_sidecar_dates_it_and_a_change_to_the_sidecar_reads_it_again() {
    let sample = sample();
    fs::write(sample.photos.join("DSC_0001.NEF"), b"not really a raw").unwrap();
    let sidecar = sample.photos.join("DSC_0001.xmp");
    fs::write(&sidecar, br#"<x:xmpmeta><rdf:Description exif:DateTimeOriginal="2023-06-07T08:09:10+02:00" exif:GPSLatitude="48,51.5N" exif:GPSLongitude="2,21E"/></x:xmpmeta>"#).unwrap();
    let mut helper = Helper::open(config(&sample, HELPER, now())).unwrap();
    let report = helper.pass().unwrap();
    assert_eq!(report.files, 14);
    let row = base_row(&sample, "DSC_0001.NEF");
    assert_eq!(row.date, Some(1_686_118_150.0));
    assert_eq!(row.offset, Some(7200));
    assert_eq!(row.location, Some(vec![48.858333, 2.35]));

    fs::write(&sidecar, br#"<x:xmpmeta><rdf:Description exif:DateTimeOriginal="2023-06-07T09:09:10+02:00"/></x:xmpmeta>"#).unwrap();
    fs::File::options().write(true).open(&sidecar).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(MODIFIED + 9)).unwrap();
    let report = helper.pass().unwrap();
    assert_eq!(report.read, 1, "only the RAW whose sidecar changed");
    assert_eq!(base_row(&sample, "DSC_0001.NEF").date, Some(1_686_121_750.0));
}

#[test]
fn each_raw_takes_its_own_folders_sidecar_in_any_case() {
    let sample = sample();
    let xmp = |hour: u32| format!(r#"<x:xmpmeta><rdf:Description exif:DateTimeOriginal="2023-06-07T{hour:02}:00:00+00:00"/></x:xmpmeta>"#);
    fs::create_dir_all(sample.photos.join("x/sub")).unwrap();
    for (path, data) in [
        ("x/a.NEF", "raw".to_string()),
        ("x/sub/a.xmp", xmp(1)),
        ("x/sub/b.NEF", "raw".to_string()),
        ("x/sub/b.xmp", xmp(2)),
        // After the subfolder, so its folder's names must be the ones looked in again.
        ("x/z.NEF", "raw".to_string()),
        ("x/Z.XMP", xmp(3)),
    ] {
        fs::write(sample.photos.join(path), data).unwrap();
    }
    let mut helper = Helper::open(config(&sample, HELPER, now())).unwrap();
    helper.pass().unwrap();
    assert_eq!(base_row(&sample, "x/a.NEF").date, None, "another folder's sidecar");
    assert_eq!(base_row(&sample, "x/sub/b.NEF").date, Some(1_686_103_200.0));
    assert_eq!(base_row(&sample, "x/z.NEF").date, Some(1_686_106_800.0));
}

/// A row as the base layer publishes it.
fn base_row(sample: &Sample, path: &str) -> flock_format::browse_index::Row {
    let folder = sample.library.join(format!("index/{ARCHIVE}.base"));
    let manifest = flock_format::manifest::Manifest::decode(&fs::read(folder.join("manifest.json")).unwrap()).unwrap();
    manifest
        .files
        .iter()
        .filter(|e| e.path.starts_with("rows/"))
        .flat_map(|e| flock_format::browse_index::decode_shard(&fs::read(folder.join(&e.path)).unwrap()).unwrap())
        .find(|r| r.path == path)
        .unwrap()
}

#[cfg(unix)]
#[test]
fn an_incomplete_scan_publishes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let sample = sample();
    fs::set_permissions(sample.photos.join("Camera"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(sample.photos.join("Camera")).is_ok() {
        return; // Running as root: permissions don't stop the read.
    }
    let report = Helper::open(config(&sample, HELPER, now())).unwrap().pass().unwrap();
    assert!(!report.complete);
    assert!(report.base.is_none() && report.facts.is_none());
    assert!(!sample.library.join("facts").exists() && !sample.library.join("index").exists());
}

#[test]
fn without_a_mac_recording_this_archive_nothing_is_published_under_an_archive_id() {
    let sample = sample();
    // Samples that don't match: another folder.
    let device = sample.library.join("devices/0123456789abcdef0123456789abcdef.json");
    let text = fs::read_to_string(&device).unwrap().replace("\"size\" : 1040", "\"size\" : 1041").replace("\"size\" : 1026", "\"size\" : 1");
    fs::write(&device, text).unwrap();
    let report = Helper::open(config(&sample, HELPER, now())).unwrap().pass().unwrap();
    assert!(report.archive.is_none());
    assert!(!sample.library.join("facts").exists() && !sample.library.join("index").exists());
    assert!(sample.library.join(format!("devices/{HELPER}.json")).exists());
}

#[test]
fn overlapping_folders_are_refused() {
    let sample = sample();
    let inside = sample.photos.join("Camera/.photoflock");
    fs::create_dir_all(&inside).unwrap();
    let mut config = config(&sample, HELPER, now());
    config.library = inside;
    assert!(Helper::open(config).is_err());
}

/// The library through Dropbox's API, with no library mount: nothing is written until Dropbox is connected on the
/// page, and then the same files as from a mounted folder, byte for byte (the Mac's `rust-output`), and nothing else.
#[test]
fn through_dropbox_the_helper_writes_the_same_files_and_nothing_else() {
    let sample = sample();
    let dropbox = mock::Mock::start();
    for (path, data) in tree(&sample.library) {
        dropbox.state.lock().unwrap().put(&format!("/Photos/.photoflock/{path}"), &data);
    }
    let before = dropbox.state.lock().unwrap().files.clone();
    let mut config = config(&sample, HELPER, now());
    config.library = sample.library.join("../absent/.photoflock");
    config.library_source = LibrarySource::Auto;
    config.dropbox_endpoints = dropbox.endpoints.clone();

    // Not connected: the photos are read, nothing's published, and the pass says why.
    let mut helper = Helper::open(config.clone()).unwrap();
    let link = helper.link.clone().expect("the library is in Dropbox");
    let report = helper.pass().unwrap();
    assert!(report.complete && report.base.is_none() && report.facts.is_none(), "{report:?}");
    assert!(report.note.as_deref().is_some_and(|n| n.contains("Dropbox isn't connected")), "{report:?}");
    assert_eq!(dropbox.state.lock().unwrap().files.len(), before.len());
    assert!(!helper.library_changed(), "nothing to pass again for yet");

    // Connected on the page: begin, Dropbox shows a code, it's pasted back; then the library's folder is chosen.
    let url = link.begin().unwrap();
    dropbox.allow(&url, "PASTED");
    assert!(link.finish("wrong").is_err());
    link.finish(" PASTED ").unwrap();
    assert!(link.choose("/Nowhere").unwrap_err().contains("no PhotoFlock library"));
    link.choose("/Photos/").unwrap();
    let status = link.snapshot();
    assert_eq!(status.get("folder").and_then(flock_format::json::Json::as_str), Some("/Photos"));
    assert_eq!(status.get("account").and_then(flock_format::json::Json::as_str), Some("Test Person"));
    let saved = fs::read_to_string(sample.data.join("dropbox.json")).unwrap();
    assert!(saved.contains("refresh-1"));
    assert!(!status.to_compact().contains("refresh-1"), "never the token on the page");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(sample.data.join("dropbox.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // The pass that ran unconnected wrote nothing: the next doesn't wait for the interval.
    assert!(helper.library_changed());
    let report = helper.pass().unwrap();
    assert!(!helper.library_changed());
    assert!(report.complete, "{:?}", report.problems);
    assert!(matches!(report.base, Some(Outcome::Saved { .. })), "{report:?}");
    let mut made: BTreeMap<String, Vec<u8>> = dropbox
        .state
        .lock()
        .unwrap()
        .files
        .values()
        .filter_map(|f| Some((f.display.strip_prefix("/Photos/.photoflock/")?.to_string(), f.data.clone())))
        .collect();
    assert_format_paths(dropbox.state.lock().unwrap().files.values().map(|f| &f.display));
    let stored = tree(&conformance().join("rust-output/.photoflock"));
    // In Dropbox the lease's file stays, ended; nothing was deleted.
    let lease = made.remove(&format!("index/{ARCHIVE}.base/lease.json")).expect("left in place");
    let lease = flock_format::lease::Lease::from_envelope(&flock_format::envelope::Envelope::decode(&lease).unwrap()).unwrap();
    assert!(lease.device == HELPER && lease.is_ended() && !lease.is_live(now()));
    assert!(!dropbox.calls().iter().any(|c| c == "2/files/delete_v2"));
    assert_eq!(made.keys().collect::<Vec<_>>(), stored.keys().collect::<Vec<_>>());
    for (path, data) in &made {
        assert!(stored.get(path) == Some(data), "{path} differs from rust-output");
    }
    // A second pass changes nothing: no upload, and no delete, which Dropbox would tell the person about (a lease
    // taken and given back for nothing is both).
    let changes = dropbox.state.lock().unwrap().changes.clone();
    let report = helper.pass().unwrap();
    assert_eq!(report.base, Some(Outcome::Unchanged));
    assert_eq!(dropbox.state.lock().unwrap().changes, changes);
    // A file gone from the layer is written again, though the manifest lists it.
    let rows = format!("/photos/.photoflock/index/{}.base/rows/", ARCHIVE.to_lowercase());
    let (gone, file) = {
        let mut state = dropbox.state.lock().unwrap();
        let gone = state.files.keys().find(|p| p.starts_with(&rows)).cloned().expect("a row shard");
        let file = state.files.remove(&gone).unwrap();
        (gone, file)
    };
    helper.pass().unwrap();
    assert_eq!(dropbox.state.lock().unwrap().files.get(&gone).map(|f| f.data.clone()), Some(file.data));

    // Opened again with Dropbox down: it starts at once, asks nothing of Dropbox, and has no library until Dropbox
    // answers; then the next retry (each minute, and before each pass) puts it back.
    drop(helper);
    dropbox.state.lock().unwrap().throttle = 1000;
    let started = std::time::Instant::now();
    let helper = Helper::open(config.clone()).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let link = helper.link.clone().unwrap();
    assert!(!helper.library.is_ready());
    link.retry();
    assert!(!helper.library.is_ready());
    assert!(link.snapshot().get("problem").is_some());
    dropbox.state.lock().unwrap().throttle = 0;
    link.retry();
    assert!(helper.library.is_ready());
    assert!(link.snapshot().get("problem").is_none());

    // The token revoked on Dropbox's side: the next call that needs a refresh fails, and the retry takes the library
    // away and says to connect again.
    dropbox.state.lock().unwrap().revoked = true;
    dropbox.state.lock().unwrap().expire = 1;
    assert!(helper.store.data("library.json").is_err());
    link.retry();
    assert!(!helper.library.is_ready());
    let status = link.snapshot();
    assert_eq!(status.get("connected").and_then(flock_format::json::Json::as_bool), Some(false));
    assert!(status.get("problem").and_then(flock_format::json::Json::as_str).is_some_and(|p| p.contains("connect Dropbox again")));
    dropbox.state.lock().unwrap().revoked = false;

    // Disconnected, it writes nothing more and forgets the token.
    let helper = Helper::open(config).unwrap();
    helper.link.as_ref().unwrap().retry();
    assert!(helper.library.is_ready());
    helper.link.as_ref().unwrap().disconnect().unwrap();
    assert!(!helper.library.is_ready());
    assert!(!sample.data.join("dropbox.json").exists());
    assert!(dropbox.state.lock().unwrap().revoked);
}

#[test]
fn unset_the_library_is_the_mounted_folder_and_only_an_empty_unmounted_one_means_dropbox() {
    let sample = sample();
    let mut with_library = config(&sample, HELPER, now());
    with_library.library_source = LibrarySource::Auto;
    with_library.resolve_source();
    assert_eq!(with_library.library_source, LibrarySource::Folder);

    // The image's own empty /library/.photoflock: no mount, no library.
    let empty = sample.data.join("empty/.photoflock");
    fs::create_dir_all(&empty).unwrap();
    let mut unmounted = config(&sample, HELPER, now());
    unmounted.library = empty;
    unmounted.library_source = LibrarySource::Auto;
    unmounted.resolve_source();
    assert_eq!(unmounted.library_source, LibrarySource::Dropbox);
}

const LIBRARY: &str = "11111111-2222-4333-8444-555555555555";
/// When the files reached the library's cloud folder, as its clients said: not the mirror's times.
const CLOUD_MODIFIED: i64 = 1_650_000_000;

/// The library's own photos from a read-only mirror of its Dropbox folder: Dropbox's listing is the truth, the mirror
/// gives the bytes where it agrees, and the helper writes the library's digest list and base layer beside the
/// Archive's, through Dropbox's API, never into the mirror.
#[test]
fn the_librarys_photos_are_indexed_from_a_mirror_with_the_cloud_listing_as_the_truth() {
    let sample = sample();
    let dropbox = mock::Mock::start();
    for (path, data) in tree(&sample.library) {
        dropbox.state.lock().unwrap().put(&format!("/Photos/.photoflock/{path}"), &data);
    }
    // The mirror: the sample photos, plus one Dropbox no longer has. Dropbox: the same photos, one of them changed
    // since the mirror's copy, and one the mirror hasn't caught up with.
    let mirror = sample.data.join("../mirror");
    copy(&conformance().join("photos"), &mirror, Some(MODIFIED));
    fs::create_dir_all(mirror.join("Gone")).unwrap();
    fs::write(mirror.join("Gone/old.jpg"), fs::read(mirror.join("clock.jpg")).unwrap()).unwrap();
    {
        let mut state = dropbox.state.lock().unwrap();
        for (path, data) in tree(&conformance().join("photos")) {
            let data = if path == "Camera/gps.jpg" { b"edited since".to_vec() } else { data };
            state.put(&format!("/Photos/{path}"), &data);
            state.files.get_mut(&format!("/photos/{path}").to_lowercase()).unwrap().client_modified = Some(CLOUD_MODIFIED);
        }
        state.put("/Photos/New/IMG_20240101_101010.jpg", b"not mirrored yet");
        // A cloud document Dropbox lists with no content hash: the listing still stands.
        state.put("/Photos/Notes.paper", b"doc");
        state.files.get_mut("/photos/notes.paper").unwrap().no_hash = true;
    }
    let mirror_before = photo_snapshot(&mirror);

    let mut config = config(&sample, HELPER, now());
    config.library = mirror.join(".photoflock");
    config.library_source = LibrarySource::Auto;
    config.library_photos_setting = LibraryPhotos::Auto;
    config.dropbox_endpoints = dropbox.endpoints.clone();
    let mut helper = Helper::open(config.clone()).unwrap();
    assert_eq!(helper.config.library_photos.as_deref(), Some(mirror.as_path()), "the folder beside the library's .photoflock");
    // Served as the mirror holds it, with the mirror's .photoflock: a device that can't reach Dropbox reads it here.
    assert_eq!(helper.config.served().get(flock_protocol::Folder::Library), Some(mirror.as_path()));
    assert_eq!(helper.config.served_library_data(), Some(mirror.join(".photoflock")));
    let link = helper.link.clone().expect("the library is in Dropbox");
    let url = link.begin().unwrap();
    dropbox.allow(&url, "PASTED");
    link.finish("PASTED").unwrap();
    link.choose("/Photos").unwrap();

    let report = helper.pass().unwrap();
    let library = report.library.as_ref().expect("the library's photos are read");
    assert_eq!(library.id.as_deref(), Some(LIBRARY), "{library:?}");
    assert!(matches!(library.facts, Some(Outcome::Saved { .. })), "{library:?}");
    assert!(matches!(library.base, Some(Outcome::Saved { .. })), "{library:?}");
    // The changed photo and the new one aren't indexed from the folder, and with no downloads allowed nothing else
    // reads them: the phone dates them itself.
    assert_eq!((library.not_read, library.from_dropbox), (2, 0), "{library:?}");
    assert_eq!(library.note, None, "a mirror that holds most of the library: {library:?}");
    assert!(matches!(report.base, Some(Outcome::Saved { .. })), "the Archive's work stands: {report:?}");

    let made: BTreeMap<String, Vec<u8>> = dropbox
        .state
        .lock()
        .unwrap()
        .files
        .values()
        .filter_map(|f| Some((f.display.strip_prefix("/Photos/.photoflock/")?.to_string(), f.data.clone())))
        .collect();
    assert_format_paths(dropbox.state.lock().unwrap().files.values().map(|f| &f.display));
    // The base layer: a library's, only photos read from bytes Dropbox holds.
    let base = format!("index/{LIBRARY}.base/");
    let manifest = flock_format::manifest::Manifest::decode(&made[&format!("{base}manifest.json")]).unwrap();
    let attributes = manifest.attributes.clone().unwrap();
    assert_eq!(attributes.get("role").map(String::as_str), Some("library"));
    assert_eq!(attributes.get("layer").map(String::as_str), Some("base"));
    let rows: Vec<flock_format::browse_index::Row> = manifest
        .files
        .iter()
        .filter(|e| e.path.starts_with("rows/"))
        .flat_map(|e| flock_format::browse_index::decode_shard(&made[&format!("{base}{}", e.path)]).unwrap())
        .collect();
    let by_path: BTreeMap<&str, &flock_format::browse_index::Row> = rows.iter().map(|r| (r.path.as_str(), r)).collect();
    assert!(!by_path.contains_key("Gone/old.jpg"), "gone from the cloud");
    assert!(!by_path.keys().any(|p| p.starts_with("@eaDir") || p.ends_with(".txt")));
    assert!(!by_path.contains_key("New/IMG_20240101_101010.jpg"), "not mirrored yet");
    assert!(!by_path.contains_key("Camera/gps.jpg"), "the mirror's copy differs: its bytes aren't used");
    assert_eq!(rows.len(), library.mirrored);
    // What the API serves of the mirror: only what was paired with Dropbox's listing, at Dropbox's times; the photo
    // Dropbox no longer has and the one whose mirror copy differs aren't the library's.
    let served =
        photoflock_server::catalog::Catalog::open_reader(&config.data.join(photoflock_server::catalog_file(flock_protocol::Folder::Library)))
            .unwrap();
    let listed: BTreeMap<String, i64> =
        served.page("", 10_000, true).unwrap().into_iter().map(|(path, known)| (path, known.unwrap().modified_ns)).collect();
    assert_eq!(listed.keys().map(String::as_str).collect::<Vec<_>>(), by_path.keys().copied().collect::<Vec<_>>());
    assert!(listed.values().all(|&modified| modified == CLOUD_MODIFIED * 1_000_000_000));
    assert_eq!(served.count(true).unwrap(), library.mirrored as i64);
    assert!(served.ready() && served.problem().is_none(), "read through, and paired with Dropbox's listing");
    assert!(served.is_paired("offset.jpg").unwrap() && !served.is_paired("Camera/gps.jpg").unwrap() && !served.is_paired("Gone/old.jpg").unwrap());
    assert!(served.page("", 10_000, false).unwrap().iter().any(|(path, _)| path == "Gone/old.jpg"), "the mirror as it is");
    let read = by_path["offset.jpg"];
    assert!(read.sha256.is_some() && read.date.is_some());
    assert_eq!(read.modified, CLOUD_MODIFIED, "the cloud's time, which the Macs' synced copies carry");

    // One facts folder, both lists: the Archive's and the library's, the library's only for what was read.
    let facts = flock_format::manifest::Manifest::decode(&made[&format!("facts/{HELPER}/manifest.json")]).unwrap();
    assert!(facts.files.iter().any(|e| e.path.starts_with(&format!("digests/{ARCHIVE}/"))));
    let records: Vec<flock_format::digest_list::DigestRecord> = facts
        .files
        .iter()
        .filter(|e| e.path.starts_with(&format!("digests/{LIBRARY}/")))
        .flat_map(|e| flock_format::digest_list::decode(&made[&format!("facts/{HELPER}/{}", e.path)]).unwrap())
        .collect();
    assert_eq!(records.len(), library.mirrored);
    assert!(records.iter().all(|r| r.modified == CLOUD_MODIFIED && r.path != "Camera/gps.jpg"));
    assert!(records.iter().all(|r| r.file_number.is_none()), "the cloud's stamp isn't the file's: no file number");
    let archive: Vec<flock_format::digest_list::DigestRecord> = facts
        .files
        .iter()
        .filter(|e| e.path.starts_with(&format!("digests/{ARCHIVE}/")))
        .flat_map(|e| flock_format::digest_list::decode(&made[&format!("facts/{HELPER}/{}", e.path)]).unwrap())
        .collect();
    assert!(!archive.is_empty() && archive.iter().all(|r| r.file_number.is_none()), "inodes only beside a Mac app");

    // The mirror is never written, nothing is put among the library's photos in Dropbox, and a second pass changes
    // nothing.
    assert_eq!(photo_snapshot(&mirror), mirror_before);
    assert!(made.keys().all(|p| p.starts_with("index/")
        || p.starts_with("facts/")
        || p.starts_with("devices/")
        || p.starts_with("helpers/")
        || !p.contains('/')));
    let report = helper.pass().unwrap();
    let library = report.library.unwrap();
    assert_eq!((library.facts, library.base), (Some(Outcome::Unchanged), Some(Outcome::Unchanged)));
    assert_eq!(report.facts, Some(Outcome::Unchanged), "each root's publishing keeps the other's list");

    // A pass that can't read library.json publishes nothing for the library, and the Archive's keeps its list.
    let marker = dropbox.state.lock().unwrap().files.remove("/photos/.photoflock/library.json").unwrap();
    let report = helper.pass().unwrap();
    let library = report.library.unwrap();
    assert!(library.note.as_deref().is_some_and(|n| n.contains("library.json")), "{library:?}");
    assert_eq!((library.facts, report.facts), (None, Some(Outcome::Unchanged)));
    dropbox.state.lock().unwrap().files.insert("/photos/.photoflock/library.json".into(), marker);

    // Another folder mounted there matches nothing Dropbox holds: nothing of it is published, the page says why, and
    // the drop to nothing waits as any drop does.
    let elsewhere = sample.data.join("../elsewhere");
    copy(&conformance().join("photos/Screens"), &elsewhere, Some(MODIFIED));
    fs::create_dir_all(elsewhere.join(".photoflock")).unwrap();
    let mut other = config.clone();
    other.library = elsewhere.join(".photoflock");
    let mut helper = Helper::open(other).unwrap();
    helper.link.as_ref().unwrap().retry();
    let library = helper.pass().unwrap().library.unwrap();
    assert!(library.note.as_deref().is_some_and(|n| n.contains("not the library's mirror")), "{library:?}");
    assert_eq!(library.mirrored, 0);
    assert!(matches!(library.facts, Some(Outcome::ShrinkWaiting { now: 0, .. })), "{library:?}");
    assert!(matches!(library.base, Some(Outcome::ShrinkWaiting { now: 0, .. })), "{library:?}");
}

/// Photos no folder on the NAS holds are read through Dropbox: the library's that its mirror lacks (or holds a
/// different copy of), and every photo of another folder of the account (Camera Uploads), which gets a base layer of
/// its own. Each is downloaded once: a moved photo is found again by its content hash.
#[test]
fn photos_no_nas_folder_holds_are_read_through_dropbox_once() {
    let sample = sample();
    let dropbox = mock::Mock::start();
    for (path, data) in tree(&sample.library) {
        dropbox.state.lock().unwrap().put(&format!("/Photos/.photoflock/{path}"), &data);
    }
    let mirror = sample.data.join("../mirror");
    copy(&conformance().join("photos"), &mirror, Some(MODIFIED));
    let photos = tree(&conformance().join("photos"));
    let clock = photos["clock.jpg"].clone();
    let offset = photos["offset.jpg"].clone();
    {
        let mut state = dropbox.state.lock().unwrap();
        for (path, data) in &photos {
            let data = if path == "Camera/gps.jpg" { offset.clone() } else { data.clone() };
            state.put(&format!("/Photos/{path}"), &data);
        }
        state.put("/Photos/New/IMG_1.jpg", &clock);
        state.put("/Camera Uploads/2026-12-01 10.00.00.jpg", &clock);
        state.put("/Camera Uploads/2026-12-02 11.00.00.jpg", &offset);
        state.put("/Camera Uploads/.hidden.jpg", &clock);
        state.put("/Camera Uploads/notes.txt", b"not a photo");
    }
    let mut config = config(&sample, HELPER, now());
    config.library = mirror.join(".photoflock");
    config.library_source = LibrarySource::Auto;
    config.library_photos_setting = LibraryPhotos::Auto;
    config.dropbox_endpoints = dropbox.endpoints.clone();
    config.other_folders = vec!["/Camera Uploads".into(), "/Not There".into()];
    config.dropbox_read_bytes = 1 << 30;
    let mut helper = Helper::open(config.clone()).unwrap();
    let link = helper.link.clone().unwrap();
    let url = link.begin().unwrap();
    dropbox.allow(&url, "PASTED");
    link.finish("PASTED").unwrap();
    link.choose("/Photos").unwrap();

    let report = helper.pass().unwrap();
    let library = report.library.as_ref().unwrap();
    assert_eq!((library.from_dropbox, library.not_read), (2, 0), "{library:?}");
    assert_eq!(library.downloaded.as_ref().map(|d| d.read), Some(2), "{library:?}");
    let [camera, missing] = &report.folders[..] else { panic!("{:?}", report.folders) };
    assert_eq!((camera.listed, camera.indexed), (2, 2), "{camera:?}");
    // Its photos' contents were read for the library already.
    assert_eq!(camera.downloaded.as_ref().map(|d| d.read), None, "{camera:?}");
    assert!(matches!(camera.base, Some(Outcome::Saved { .. })), "{camera:?}");
    assert!(missing.note.as_deref().is_some_and(|n| n.contains("not in the library's cloud storage")), "{missing:?}");

    let made: BTreeMap<String, Vec<u8>> = dropbox
        .state
        .lock()
        .unwrap()
        .files
        .values()
        .filter_map(|f| Some((f.display.strip_prefix("/Photos/.photoflock/")?.to_string(), f.data.clone())))
        .collect();
    assert_format_paths(dropbox.state.lock().unwrap().files.values().map(|f| &f.display));
    let rows = |base: &str| -> (BTreeMap<String, String>, BTreeMap<String, flock_format::browse_index::Row>) {
        let manifest = flock_format::manifest::Manifest::decode(&made[&format!("{base}manifest.json")]).unwrap();
        let rows = manifest
            .files
            .iter()
            .filter(|e| e.path.starts_with("rows/"))
            .flat_map(|e| flock_format::browse_index::decode_shard(&made[&format!("{base}{}", e.path)]).unwrap())
            .map(|r| (r.path.clone(), r))
            .collect();
        (manifest.attributes.unwrap().into_iter().collect(), rows)
    };
    let (_, library_rows) = rows(&format!("index/{LIBRARY}.base/"));
    let sha = |data: &[u8]| Some(flock_format::hashes::sha256_hex(data));
    assert_eq!(library_rows["Camera/gps.jpg"].sha256, sha(&offset), "Dropbox's copy, not the mirror's");
    assert_eq!(library_rows["New/IMG_1.jpg"].sha256, sha(&clock));
    assert!(library_rows["New/IMG_1.jpg"].date.is_some(), "its facts were read");
    let folder = flock_format::browse_index::folder_layer_id("/Camera Uploads");
    let (attributes, camera_rows) = rows(&format!("index/{folder}.base/"));
    assert_eq!(attributes.get("role").map(String::as_str), Some("folder"));
    assert_eq!(attributes.get("id"), Some(&folder));
    assert_eq!(attributes.get("folder").map(String::as_str), Some("/Camera Uploads"), "readers find the layer by it");
    assert_eq!(camera_rows.keys().map(String::as_str).collect::<Vec<_>>(), vec!["2026-12-01 10.00.00.jpg", "2026-12-02 11.00.00.jpg"]);
    assert_eq!(camera_rows["2026-12-02 11.00.00.jpg"].sha256, sha(&offset));
    // No digest list for a folder: only the Archive's and the library's.
    let facts = flock_format::manifest::Manifest::decode(&made[&format!("facts/{HELPER}/manifest.json")]).unwrap();
    assert!(!facts.files.iter().any(|e| e.path.contains(&folder)));
    let records = facts.files.iter().filter(|e| e.path.starts_with(&format!("digests/{LIBRARY}/"))).count();
    assert!(records > 0);

    // A photo moved in Dropbox is found by its content hash: nothing is downloaded again, and nothing changes.
    {
        let mut state = dropbox.state.lock().unwrap();
        let moved = state.files.remove("/camera uploads/2026-12-01 10.00.00.jpg").unwrap();
        state.put("/Camera Uploads/2026/moved.jpg", &moved.data);
    }
    let report = helper.pass().unwrap();
    assert!(report.library.as_ref().unwrap().downloaded.is_none());
    let camera = &report.folders[0];
    assert_eq!((camera.indexed, camera.downloaded.as_ref().map(|d| d.read)), (2, None), "{camera:?}");
    assert!(matches!(camera.base, Some(Outcome::Saved { .. })), "the moved photo's row: {camera:?}");

    // A budget lets only so much through a pass: the rest waits for the next.
    {
        let mut state = dropbox.state.lock().unwrap();
        for n in 0..3 {
            state.put(&format!("/Camera Uploads/big-{n}.jpg"), &[clock.as_slice(), &vec![n; 600]].concat());
        }
        // A copy of the first in line (all are as new, so by path): downloaded once, for both.
        state.put("/Camera Uploads/copy/big-0.jpg", &[clock.as_slice(), &[0; 600]].concat());
    }
    let mut small = config.clone();
    small.dropbox_read_bytes = 1;
    let mut helper = Helper::open(small).unwrap();
    helper.link.as_ref().unwrap().retry();
    let camera = helper.pass().unwrap().folders.remove(0);
    let downloaded = camera.downloaded.unwrap();
    assert_eq!((downloaded.read, downloaded.left), (1, 2), "one larger than the budget, then no more");
    assert_eq!((camera.listed, camera.indexed), (6, 4), "the first and its copy");
}

/// A layer left alone this pass, for whatever reason, changes nothing in Dropbox: not even a lease made and deleted.
#[test]
fn a_layer_with_nothing_to_write_never_touches_its_lease() {
    use flock_format::browse_index::{Kind, Role, Row};
    use photoflock_server::catalog::Catalog;
    use photoflock_server::publish::{publish_base, Writers, SHRINK_SETTLES};
    use std::sync::Arc;

    let dropbox = mock::Mock::start();
    let store: Arc<dyn flock_store::Store> = Arc::new(flock_dropbox::DropboxStore::new(dropbox.client(), "/Photos/.photoflock").unwrap());
    let sample = sample();
    let catalog = Catalog::open(&sample.data.join("layer.sqlite")).unwrap();
    let rows: Vec<Row> = (0..10).map(|i| Row::new(&format!("{i}.jpg"), 1, now(), Kind::Photo)).collect();
    let publish = |device: &str, count: usize, at: i64| {
        let before = dropbox.state.lock().unwrap().changes.len();
        let writers = Writers { active: &|_| true };
        let clock: flock_store::Clock = Arc::new(move || at);
        let outcome =
            publish_base(store.clone(), &catalog, clock, &writers, device, "NAS", Role::Archive, ARCHIVE, None, "UTC", &rows[..count]).unwrap();
        (outcome, dropbox.state.lock().unwrap().changes.len() - before)
    };
    let t = now();
    assert!(matches!(publish("nas", 10, t), (Outcome::Saved { .. }, 1..)));
    assert_eq!(publish("nas", 10, t + 60), (Outcome::Unchanged, 0));
    assert_eq!(publish("other", 9, t + 60), (Outcome::FullerElsewhere { writer: "nas".into(), listed: 10, now: 9 }, 0));
    // A drop waits its hour, watched afresh when the rows came back meanwhile.
    let waiting = (Outcome::ShrinkWaiting { now: 2, listed: 10 }, 0);
    assert_eq!(publish("nas", 2, t + 120), waiting);
    assert_eq!(publish("nas", 10, t + 180), (Outcome::Unchanged, 0));
    assert_eq!(publish("nas", 2, t + 120 + SHRINK_SETTLES), waiting);
    assert!(matches!(publish("nas", 2, t + 120 + 2 * SHRINK_SETTLES), (Outcome::Saved { .. }, 1..)));
}
