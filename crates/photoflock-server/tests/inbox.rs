//! Watching the Inbox in Dropbox (an in-memory one, `mock`): a change there starts a pass over it once it settles,
//! changes elsewhere don't, Dropbox's backoff and reset are followed, and nothing is watched with the watch off or
//! Dropbox disconnected.

#[allow(dead_code)]
#[path = "../../flock-dropbox/tests/mock/mod.rs"]
mod mock;

use flock_format::envelope::Envelope;
use flock_format::json::Json;
use photoflock_server::config::{Config, LibraryPhotos};
use photoflock_server::inbox::{InboxWatch, Timing};
use photoflock_server::publish::Outcome;
use photoflock_server::{Helper, Next};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAC: &str = "0123456789abcdef0123456789abcdef";
const INBOX: &str = "/Camera Uploads";
/// Longer than the watch's shortest gap between long polls (a second), as the real 5 seconds is: a burst Dropbox
/// reports over two polls settles into one pass. Shorter, the burst's tail can come after the pass listed it, and
/// start a second one, sooner or later depending on how fast the machine is.
const DEBOUNCE: Duration = Duration::from_millis(1200);
/// Long enough for a stray pass to come due: a change the next poll reports, settled.
const NO_MORE: Duration = Duration::from_secs(3);

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn photo() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format/photos/clock.jpg")).unwrap()
}

/// A helper with its library in the mock's `/Photos`, where a Mac records its Inbox as Dropbox's Camera Uploads, after
/// one full pass (which reads where the Inbox is). Its watch, if `watch`, settles changes after `DEBOUNCE`.
struct Setup {
    dropbox: mock::Mock,
    helper: Helper,
    _temp: Temp,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.helper.stop.store(true, Ordering::SeqCst);
    }
}

fn setup(name: &str, watch: bool) -> Setup {
    setup_with(name, watch, 1 << 30)
}

/// As `setup`, with passes downloading up to `read_bytes`.
fn setup_with(name: &str, watch: bool, read_bytes: u64) -> Setup {
    let temp = Temp(std::env::temp_dir().join(format!("photoflock-inbox-{name}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&temp.0);
    for folder in ["photos", "data"] {
        std::fs::create_dir_all(temp.0.join(folder)).unwrap();
    }
    let dropbox = mock::Mock::start();
    let now = flock_format::time::now();
    {
        let mut state = dropbox.state.lock().unwrap();
        let library = Json::parse(br#"{"libraryID":"9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d"}"#).unwrap();
        state.put("/Photos/.photoflock/library.json", &Envelope::new("library", "library", 1, now, MAC, library).encode());
        let device =
            Json::parse(br#"{"name":"Studio Mac","folders":{"unsorted":{"kind":"cloud","provider":"Dropbox","path":"Camera Uploads"}}}"#).unwrap();
        state.put(&format!("/Photos/.photoflock/devices/{MAC}.json"), &Envelope::new("device", MAC, 1, now, MAC, device).encode());
        state.put(&format!("{INBOX}/2026-12-01 10.00.00.jpg"), &photo());
    }
    let args = ["--photos", "--data"]
        .iter()
        .zip(["photos", "data"])
        .flat_map(|(flag, folder)| [flag.to_string(), temp.0.join(folder).display().to_string()]);
    // A settings file of its own (empty), so a server installed on the machine (Windows' default file) isn't read.
    let settings = temp.0.join("settings.conf");
    std::fs::write(&settings, "").unwrap();
    let args = args.chain(["--config".to_string(), settings.display().to_string()]);
    let mut config = Config::from_args(args.chain(["--dropbox", "--no-status", "--no-api", "--once"].map(String::from))).unwrap();
    config.dropbox_endpoints = dropbox.endpoints.clone();
    config.dropbox_app_key = "test-app".into();
    config.library_photos_setting = LibraryPhotos::Off;
    config.other_folders = vec![INBOX.into(), "/Scans".into()];
    config.bonjour = false;
    config.thumbnails = false;
    config.watch_inbox = watch;
    config.dropbox_read_bytes = read_bytes;
    let mut helper = Helper::open(config).unwrap();
    if watch {
        let timing = Timing { debounce: DEBOUNCE, longest: Duration::from_secs(5), poll: Duration::from_secs(30) };
        helper.inbox = Some(Arc::new(InboxWatch::new(timing, helper.clock())));
    }
    let link = helper.link.clone().unwrap();
    let url = link.begin().unwrap();
    dropbox.allow(&url, "PASTED");
    link.finish("PASTED").unwrap();
    link.choose("/Photos").unwrap();
    let report = helper.pass().unwrap();
    assert!(matches!(report.folders[0].base, Some(Outcome::Saved { .. })), "{:?}", report.folders);
    helper.watch_inbox(|_| {});
    Setup { dropbox, helper, _temp: temp }
}

impl Setup {
    fn longpolls(&self) -> Vec<Instant> {
        self.dropbox.state.lock().unwrap().longpolls.iter().map(|(at, _)| *at).collect()
    }

    fn calls(&self, route: &str) -> usize {
        self.dropbox.calls().iter().filter(|c| *c == route).count()
    }

    /// Waits for `what` to hold, for up to 10 seconds.
    fn eventually(&self, what: &str, test: impl Fn(&Setup) -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !test(self) {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// When the watch last saw a change, as the status page says.
    fn changed_at(&self) -> Option<i64> {
        self.helper.status.snapshot(0).get("inbox").and_then(|i| i.get("changedAt")).and_then(Json::as_i64)
    }

    fn inbox_line(&self) -> String {
        let snapshot = self.helper.status.snapshot(0);
        snapshot.get("inbox").and_then(|i| i.get("text")).and_then(Json::as_str).unwrap_or("").to_string()
    }
}

#[test]
fn a_change_in_the_inbox_starts_a_pass_over_it_once_it_settles() {
    let mut setup = setup("change", true);
    setup.eventually("the Inbox is long polled", |s| !s.longpolls().is_empty());
    assert!(setup.inbox_line().starts_with("watched in Dropbox: /Camera Uploads"), "{}", setup.inbox_line());
    // The long poll went to the notify endpoint with no token (the mock refuses one), and asked Dropbox's shortest wait.
    assert!(setup.dropbox.state.lock().unwrap().longpolls.iter().all(|(_, timeout)| *timeout == 30));

    // A burst of uploads: one pass, after they settle.
    let changed = Instant::now();
    for n in 0..3 {
        let mut photo = photo();
        photo.extend_from_slice(&[n; 8]);
        setup.dropbox.state.lock().unwrap().put(&format!("{INBOX}/burst-{n}.jpg"), &photo);
        std::thread::sleep(Duration::from_millis(50));
    }
    let next = setup.helper.wait(Instant::now() + Duration::from_secs(30));
    assert_eq!(next, Next::Folders(vec![INBOX.into()]));
    let waited = changed.elapsed();
    assert!(waited >= DEBOUNCE && waited < Duration::from_secs(5), "{waited:?}");

    // The pass reads the Inbox alone: the new photos are downloaded and its base layer written again.
    let report = setup.helper.pass_folders(&[INBOX.to_string()]);
    let [inbox] = &report.folders[..] else { panic!("{:?}", report.folders) };
    assert_eq!((inbox.listed, inbox.indexed), (4, 4), "{inbox:?}");
    assert_eq!(inbox.downloaded.as_ref().map(|d| d.read), Some(3), "{inbox:?}");
    assert!(matches!(inbox.base, Some(Outcome::Saved { .. })), "{inbox:?}");
    assert!(report.library.is_none() && report.files == 0, "nothing but the Inbox");
    // One pass for the burst.
    assert_eq!(setup.helper.wait(Instant::now() + NO_MORE), Next::Pass);
    let snapshot = setup.helper.status.snapshot(0);
    assert!(snapshot.get("inbox").and_then(|i| i.get("changedAt")).is_some());
}

/// A listing of the Inbox, by a full pass, covers the changes seen before it: no pass of their own follows.
#[test]
fn a_full_pass_covers_the_changes_seen_before_it() {
    let mut setup = setup("covered", true);
    setup.eventually("the Inbox is long polled", |s| !s.longpolls().is_empty());
    setup.dropbox.state.lock().unwrap().put(&format!("{INBOX}/new.jpg"), &photo());
    setup.eventually("the change is seen", |s| s.changed_at().is_some());
    let report = setup.helper.pass().unwrap();
    assert_eq!(report.folders[0].listed, 2, "{:?}", report.folders);
    assert_eq!(setup.helper.wait(Instant::now() + NO_MORE), Next::Pass);
}

#[test]
fn changes_elsewhere_or_to_hidden_files_start_nothing() {
    let setup = setup("elsewhere", true);
    setup.eventually("the Inbox is long polled", |s| !s.longpolls().is_empty());
    {
        let mut state = setup.dropbox.state.lock().unwrap();
        state.put("/Photos/2026/IMG_9.jpg", &photo());
        state.put("/Scans/scan.jpg", &photo());
        state.put("/Camera Uploads Old/beside.jpg", &photo());
        state.put(&format!("{INBOX}/.dropbox.device"), b"sync client");
    }
    let started = Instant::now();
    assert_eq!(setup.helper.wait(started + NO_MORE), Next::Pass, "only the timed pass");
    assert!(started.elapsed() >= NO_MORE - Duration::from_millis(100));
    // The hidden file was seen (the cursor moved on), and started nothing.
    assert!(setup.calls("2/files/list_folder/continue") >= 1);
}

#[test]
fn dropboxs_backoff_is_waited_out_and_a_reset_cursor_is_taken_afresh() {
    let setup = setup("backoff", true);
    setup.eventually("the Inbox is long polled", |s| !s.longpolls().is_empty());
    let before = setup.longpolls().len();
    setup.dropbox.state.lock().unwrap().backoff = Some(2);
    setup.eventually("two more polls", |s| s.longpolls().len() >= before + 3);
    let polls = setup.longpolls();
    let gaps: Vec<Duration> = polls[before.saturating_sub(1)..].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.iter().any(|g| *g >= Duration::from_secs(2)), "the backoff was waited out: {gaps:?}");
    assert!(gaps.iter().all(|g| *g >= Duration::from_millis(250)), "no poll sooner than the mock answers: {gaps:?}");

    // A reset cursor: a fresh one, and a pass (what changed meanwhile isn't known).
    let cursors = setup.calls("2/files/list_folder/get_latest_cursor");
    setup.dropbox.state.lock().unwrap().reset_cursors();
    assert_eq!(setup.helper.wait(Instant::now() + Duration::from_secs(10)), Next::Folders(vec![INBOX.into()]));
    setup.eventually("a fresh cursor", |s| s.calls("2/files/list_folder/get_latest_cursor") > cursors);
}

#[test]
fn nothing_is_watched_with_the_watch_off() {
    let setup = setup("off", false);
    assert!(setup.helper.inbox.is_none());
    setup.dropbox.state.lock().unwrap().put(&format!("{INBOX}/new.jpg"), &photo());
    assert_eq!(setup.helper.wait(Instant::now() + Duration::from_millis(1000)), Next::Pass);
    assert_eq!(setup.calls("2/files/list_folder/longpoll") + setup.calls("2/files/list_folder/get_latest_cursor"), 0);
    assert_eq!(setup.inbox_line(), "");
}

#[test]
fn disconnecting_dropbox_ends_the_watch() {
    let setup = setup("disconnect", true);
    setup.eventually("the Inbox is long polled", |s| !s.longpolls().is_empty());
    setup.helper.link.as_ref().unwrap().disconnect().unwrap();
    setup.eventually("the page says so", |s| s.inbox_line().contains("Dropbox isn't connected"));
    // A poll under way may finish; none starts after.
    std::thread::sleep(Duration::from_millis(1500));
    let polls = setup.longpolls().len();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(setup.longpolls().len(), polls);
    setup.dropbox.state.lock().unwrap().put(&format!("{INBOX}/new.jpg"), &photo());
    assert_eq!(setup.helper.wait(Instant::now() + NO_MORE), Next::Pass);
}

/// Passes over the Inbox share one download budget until a full pass refills it. With a budget of one byte, each budget
/// lets one photo through (nothing spent yet), so: one, then none, then the full pass's own, then one again.
#[test]
fn passes_over_the_inbox_share_a_budget_a_full_pass_refills() {
    let mut setup = setup_with("budget", false, 1);
    for n in 0..3u8 {
        let mut photo = photo();
        photo.extend_from_slice(&[n; 8]);
        setup.dropbox.state.lock().unwrap().put(&format!("{INBOX}/new-{n}.jpg"), &photo);
    }
    let downloaded = |report: photoflock_server::Report| report.folders[0].downloaded.as_ref().map_or(0, |d| d.read);
    let inbox = [INBOX.to_string()];
    assert_eq!(downloaded(setup.helper.pass_folders(&inbox)), 1);
    assert_eq!(downloaded(setup.helper.pass_folders(&inbox)), 0, "the budget is spent");
    let full = setup.helper.pass().unwrap();
    assert_eq!(full.folders[0].downloaded.as_ref().map_or(0, |d| d.read), 1, "the full pass's own budget");
    assert_eq!(downloaded(setup.helper.pass_folders(&inbox)), 1, "refilled by the full pass");
    assert_eq!(setup.helper.pass_folders(&inbox).folders[0].indexed, 4);
}
