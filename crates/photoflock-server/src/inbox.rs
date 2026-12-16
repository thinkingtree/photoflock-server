//! Watching the Inbox: with the library in Dropbox, the folder new photos arrive in (the apps' Inbox, which they also
//! call Unsorted; Camera Uploads, often) is watched through Dropbox's long poll, and a change there starts a pass over
//! that folder alone within seconds, rather than at the next timed pass. Every other folder waits for the timed pass.
//!
//! **Which folder.** Each Mac records where its Inbox is in its device file (`folders.unsorted`), when it's on a NAS
//! or in cloud storage. The folders watched are those Dropbox Inboxes of active Macs that the helper indexes anyway
//! (`PHOTOFLOCK_OTHER_FOLDERS`): watching one it doesn't read would start passes that read nothing new. A pass works
//! them out from the device files it reads ([`targets`]); the watch follows.
//!
//! **Watching.** One thread per folder takes a cursor for the folder as it is (`list_folder/get_latest_cursor`), then
//! long polls (`notify.dropboxapi.com`, no token) until Dropbox says something changed, reads what (`list_folder/
//! continue`, which moves the cursor on), and, unless only hidden files changed, marks the folder changed. Dropbox's
//! `backoff` is waited out before the next poll; a cursor Dropbox resets is taken afresh, and the folder counts as
//! changed (what changed meanwhile isn't known). Failures wait 5 seconds, then twice as long each time, up to 5
//! minutes. A supervising thread starts and stops the watches as the folders, the connection, or the library change:
//! with Dropbox disconnected or refused, nothing is watched.
//!
//! **Debounce.** A burst of uploads becomes one pass: the pass waits until the folder has been quiet for a few seconds
//! ([`Timing::debounce`]), or a minute after the first change while uploads keep coming ([`Timing::longest`]).

use crate::dropbox::Link;
use crate::library::Library;
use crate::status::Status;
use flock_dropbox::{Client, Error};
use flock_format::envelope::Envelope;
use flock_format::library::{is_active, seen_at, RecordedPlace, INBOX_ROLE};
use flock_store::Clock;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the watch waits before starting a pass, and how long it asks Dropbox to hold a poll.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// A pass starts once the folder has been quiet this long…
    pub debounce: Duration,
    /// …or this long after the first change it covers, while changes keep coming.
    pub longest: Duration,
    /// How long a long poll waits for a change (Dropbox takes 30 seconds to 8 minutes).
    pub poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing { debounce: Duration::from_secs(5), longest: Duration::from_secs(60), poll: Duration::from_secs(300) }
    }
}

/// The first wait after a failure, doubled each time up to the longest.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_LONGEST: Duration = Duration::from_secs(300);
/// A folder Dropbox doesn't have is looked for again after this long.
const MISSING_WAIT: Duration = Duration::from_secs(60);
/// A poll that says nothing changed sooner than this waits out the rest before the next, so a server answering at once
/// can't make the watch spin.
const SHORTEST_POLL: Duration = Duration::from_secs(1);
/// How often the supervisor looks at the folders and the connection.
const SUPERVISE_EVERY: Duration = Duration::from_millis(500);

/// The folders to watch, and why the Inboxes the Macs record aren't, when some aren't.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Targets {
    /// As `PHOTOFLOCK_OTHER_FOLDERS` spells them (a pass over one indexes it under that name).
    pub folders: Vec<String>,
    pub note: Option<String>,
}

/// The Inboxes active Macs record in Dropbox (`others`: the device files a pass read) that the helper indexes
/// (`indexed`: `Config::other_folders`). Dropbox's paths ignore case, so they're matched that way.
pub fn targets(others: &[Envelope], indexed: &[String], now: i64) -> Targets {
    let recorded: BTreeSet<String> = others
        .iter()
        .filter(|device| is_active(seen_at(device), now))
        .filter_map(|device| RecordedPlace::from_device(device, INBOX_ROLE)?.dropbox_path())
        .collect();
    let mut folders = Vec::new();
    let mut unread = Vec::new();
    for inbox in &recorded {
        match indexed.iter().find(|f| f.to_lowercase() == inbox.to_lowercase()) {
            Some(folder) if !folders.contains(folder) => folders.push(folder.clone()),
            Some(_) => {}
            None => unread.push(inbox.as_str()),
        }
    }
    let note = match (recorded.is_empty(), unread.is_empty()) {
        (true, _) => Some("not watched: no Mac records an Inbox in Dropbox (passes run on the timer)".to_string()),
        (false, true) => None,
        (false, false) => Some(format!(
            "{} not watched: the helper doesn't index {} (PHOTOFLOCK_OTHER_FOLDERS)",
            unread.join(", "),
            if unread.len() == 1 { "it" } else { "them" }
        )),
    };
    Targets { folders, note }
}

/// Changes seen and not passed over yet.
struct Pending {
    first: Instant,
    last: Instant,
    folders: BTreeSet<String>,
}

#[derive(Default)]
struct State {
    /// What the last pass that read the device files found; nil before one did.
    targets: Option<Targets>,
    pending: Option<Pending>,
    /// The folders watched now, with what's wrong with each watch (nil: nothing).
    watching: BTreeMap<String, Option<String>>,
    /// Whether Dropbox is connected with the library in place, as the supervisor last saw.
    connected: bool,
    /// When the last change was seen (seconds).
    changed_at: Option<i64>,
}

/// What the watches, the passes and the status page share.
pub struct InboxWatch {
    pub timing: Timing,
    clock: Clock,
    state: Mutex<State>,
}

impl InboxWatch {
    pub fn new(timing: Timing, clock: Clock) -> InboxWatch {
        InboxWatch { timing, clock, state: Mutex::new(State::default()) }
    }

    fn with<T>(&self, body: impl FnOnce(&mut State) -> T) -> T {
        body(&mut crate::db::lock(&self.state))
    }

    /// What a pass found to watch.
    pub fn set_targets(&self, targets: Targets) {
        self.with(|s| s.targets = Some(targets));
    }

    pub fn targets(&self) -> Vec<String> {
        self.with(|s| s.targets.as_ref().map(|t| t.folders.clone()).unwrap_or_default())
    }

    /// Dropbox said `folder` changed.
    pub fn changed(&self, folder: &str) {
        let now = Instant::now();
        let at = (self.clock)();
        self.with(|s| {
            s.changed_at = Some(at);
            let pending = s.pending.get_or_insert_with(|| Pending { first: now, last: now, folders: BTreeSet::new() });
            pending.last = now;
            pending.folders.insert(folder.to_string());
        });
    }

    /// A full pass starts: it reads every folder, so the changes seen so far are covered.
    pub fn forget_changes(&self) {
        self.with(|s| s.pending = None);
    }

    /// Whether changes are waiting for a pass.
    pub fn has_changes(&self) -> bool {
        self.with(|s| s.pending.is_some())
    }

    /// The folders that changed, once the changes have settled ([`Timing`]); they're taken, for the pass that follows.
    pub fn due(&self) -> Option<Vec<String>> {
        let now = Instant::now();
        self.with(|s| {
            let pending = s.pending.as_ref()?;
            if now.duration_since(pending.last) < self.timing.debounce && now.duration_since(pending.first) < self.timing.longest {
                return None;
            }
            let folders = s.pending.take()?.folders;
            // Only folders still watched: one dropped meanwhile waits for the timed pass like any other.
            let targets = s.targets.as_ref().map(|t| t.folders.clone()).unwrap_or_default();
            let due: Vec<String> = folders.into_iter().filter(|f| targets.contains(f)).collect();
            (!due.is_empty()).then_some(due)
        })
    }

    fn watching(&self, folder: &str, problem: Option<String>) {
        self.with(|s| {
            if let Some(entry) = s.watching.get_mut(folder) {
                *entry = problem;
            }
        });
    }

    /// The status page's line: what's watched and how it's going, or why nothing is.
    fn describe(&self) -> Option<String> {
        self.with(|s| {
            let note = s.targets.as_ref().and_then(|t| t.note.clone());
            if !s.connected {
                return Some("not watched: Dropbox isn't connected with the library in place".into());
            }
            if s.watching.is_empty() {
                return Some(note.unwrap_or_else(|| "not watched yet: the first pass reads where the Macs' Inboxes are".into()));
            }
            let folders: Vec<String> = s
                .watching
                .iter()
                .map(|(folder, problem)| match problem {
                    Some(problem) => format!("{folder} ({problem}; trying again)"),
                    None => folder.clone(),
                })
                .collect();
            let mut text = format!("watched in Dropbox: {}; a change starts a pass over it within seconds", folders.join(", "));
            if let Some(note) = note {
                text.push_str(&format!(" ({note})"));
            }
            Some(text)
        })
    }

    fn report(&self, status: &Status) {
        let changed_at = self.with(|s| s.changed_at);
        status.inbox(self.describe(), changed_at);
    }

    /// Starts the supervising thread: it watches each folder [`targets`] names while Dropbox is connected with the
    /// library in place, and keeps the status page's line. It ends when `stop` is set.
    pub fn start(self: &Arc<Self>, link: Arc<Link>, library: Arc<Library>, status: Arc<Status>, stop: Arc<AtomicBool>, log: fn(&str)) {
        let watch = self.clone();
        std::thread::spawn(move || watch.supervise(&link, &library, &status, &stop, log));
    }

    fn supervise(self: Arc<Self>, link: &Link, library: &Library, status: &Status, stop: &AtomicBool, log: fn(&str)) {
        let mut workers: HashMap<String, Arc<AtomicBool>> = HashMap::new();
        // The connection and library the workers watch with: when either changes, they start again.
        let mut watching_with: Option<(u64, u64)> = None;
        let stop_all = |workers: &mut HashMap<String, Arc<AtomicBool>>| {
            for (folder, worker) in workers.drain() {
                worker.store(true, Ordering::SeqCst);
                log(&format!("the Inbox {folder}: no longer watched"));
            }
        };
        loop {
            if stop.load(Ordering::SeqCst) {
                stop_all(&mut workers);
                return;
            }
            // The library's generation read before the client: a change between the two restarts once more than needed.
            let generation = library.generation();
            let client = link.watch_client();
            let with = client.as_ref().map(|(_, connection)| (*connection, generation));
            if with != watching_with {
                stop_all(&mut workers);
                watching_with = with;
            }
            let targets = if client.is_some() { self.targets() } else { vec![] };
            workers.retain(|folder, worker| {
                let keep = targets.contains(folder);
                if !keep {
                    worker.store(true, Ordering::SeqCst);
                    log(&format!("the Inbox {folder}: no longer watched"));
                }
                keep
            });
            if let Some((client, _)) = &client {
                let new: Vec<&String> = targets.iter().filter(|f| !workers.contains_key(*f)).collect();
                for folder in new {
                    let worker = Arc::new(AtomicBool::new(false));
                    workers.insert(folder.clone(), worker.clone());
                    log(&format!("the Inbox {folder}: watched in Dropbox for changes"));
                    let (watch, client, folder) = (self.clone(), client.clone(), folder.clone());
                    std::thread::spawn(move || watch.watch_folder(&client, &folder, &worker));
                }
            }
            self.with(|s| {
                s.connected = client.is_some();
                s.watching.retain(|folder, _| workers.contains_key(folder));
                for folder in workers.keys() {
                    s.watching.entry(folder.clone()).or_default();
                }
            });
            self.report(status);
            pause(stop, SUPERVISE_EVERY);
        }
    }

    /// Watches one folder until `stop` is set.
    fn watch_folder(&self, client: &Client, folder: &str, stop: &AtomicBool) {
        let stopped = || stop.load(Ordering::SeqCst);
        let mut cursor: Option<String> = None;
        let mut failures = 0u32;
        let failed = |failures: &mut u32, problem: String| {
            *failures += 1;
            self.watching(folder, Some(problem));
            pause(stop, retry_wait(*failures));
        };
        while !stopped() {
            let Some(current) = cursor.clone() else {
                match client.latest_cursor(folder, true) {
                    Ok(fresh) => {
                        cursor = Some(fresh);
                        failures = 0;
                        self.watching(folder, None);
                    }
                    Err(Error::NotFound) => {
                        self.watching(folder, Some("not in Dropbox".into()));
                        pause(stop, MISSING_WAIT);
                    }
                    Err(e) => failed(&mut failures, e.to_string()),
                }
                continue;
            };
            let asked = Instant::now();
            match client.longpoll(&current, self.timing.poll) {
                Ok(poll) => {
                    if poll.changes && !stopped() {
                        match client.changes(&current) {
                            Ok((paths, next)) => {
                                cursor = Some(next);
                                if paths.iter().any(|path| !hidden_inside(folder, path)) {
                                    self.changed(folder);
                                }
                            }
                            Err(Error::Reset) => {
                                cursor = None;
                                self.changed(folder);
                            }
                            Err(e) => {
                                failed(&mut failures, e.to_string());
                                continue;
                            }
                        }
                    }
                    failures = 0;
                    self.watching(folder, None);
                    let mut wait = poll.backoff.unwrap_or_default();
                    if !poll.changes {
                        wait = wait.max(SHORTEST_POLL.saturating_sub(asked.elapsed()));
                    }
                    pause(stop, wait);
                }
                // Changes may have been missed: the folder is read again.
                Err(Error::Reset) => {
                    cursor = None;
                    if !stopped() {
                        self.changed(folder);
                    }
                }
                Err(e) => failed(&mut failures, e.to_string()),
            }
        }
    }
}

/// How long to wait after the `failures`th failure in a row: 5 seconds, then twice as long each time, up to 5 minutes.
pub fn retry_wait(failures: u32) -> Duration {
    RETRY_FIRST.saturating_mul(1u32 << failures.saturating_sub(1).min(16)).min(RETRY_LONGEST)
}

/// Whether `path` (as Dropbox lists a change) is a hidden file or inside a hidden folder of `folder`: a sync client's
/// own (`.dropbox.device`), which no pass reads.
fn hidden_inside(folder: &str, path: &str) -> bool {
    let (folder, path) = (folder.to_lowercase(), path.to_lowercase());
    let inside = path.strip_prefix(&format!("{}/", folder.trim_end_matches('/'))).unwrap_or("");
    inside.split('/').any(|component| component.starts_with('.'))
}

/// Sleeps for `wait`, or until `stop` is set.
fn pause(stop: &AtomicBool, wait: Duration) {
    let until = Instant::now() + wait;
    while !stop.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::json::Json;

    const NOW: i64 = 1_800_000_000;

    fn mac(id: &str, inbox: &str, seen: i64) -> Envelope {
        let value = format!(r#"{{"name":"Mac","folders":{{"unsorted":{inbox}}}}}"#);
        Envelope::new("device", id, 1, seen, id, Json::parse(value.as_bytes()).unwrap())
    }

    #[test]
    fn the_inboxes_watched_are_the_macs_dropbox_ones_the_helper_indexes() {
        let indexed = vec!["/Camera Uploads".to_string(), "/Scans".to_string()];
        let dropbox = |path: &str| format!(r#"{{"kind":"cloud","provider":"Dropbox","path":"{path}"}}"#);
        let others = [
            mac("a", &dropbox("camera uploads"), NOW),
            mac("b", &dropbox("Camera Uploads"), NOW),
            mac("c", r#"{"kind":"network","server":"smb://nas/photo","path":"Inbox"}"#, NOW),
        ];
        assert_eq!(targets(&others, &indexed, NOW), Targets { folders: vec!["/Camera Uploads".into()], note: None });

        let elsewhere = [mac("a", &dropbox("Phone"), NOW), mac("b", &dropbox("Scans"), NOW)];
        let found = targets(&elsewhere, &indexed, NOW);
        assert_eq!(found.folders, vec!["/Scans"]);
        assert!(found.note.as_deref().is_some_and(|n| n.starts_with("/Phone not watched")), "{found:?}");

        let none = targets(&others[2..], &indexed, NOW);
        assert!(none.folders.is_empty() && none.note.as_deref().is_some_and(|n| n.contains("no Mac records an Inbox in Dropbox")));
        // A Mac not seen for months doesn't count.
        let gone = [mac("a", &dropbox("Camera Uploads"), NOW - flock_format::library::INACTIVE_AFTER - 1)];
        assert!(targets(&gone, &indexed, NOW).folders.is_empty());
    }

    #[test]
    fn a_burst_of_changes_becomes_one_pass_once_it_settles() {
        let timing = Timing { debounce: Duration::from_millis(100), longest: Duration::from_millis(400), poll: Duration::from_secs(30) };
        let watch = InboxWatch::new(timing, Arc::new(|| NOW));
        watch.set_targets(Targets { folders: vec!["/Camera Uploads".into()], note: None });
        assert_eq!(watch.due(), None);
        watch.changed("/Camera Uploads");
        assert_eq!(watch.due(), None, "not settled yet");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(watch.due(), Some(vec!["/Camera Uploads".to_string()]));
        assert_eq!(watch.due(), None, "taken");

        // Changes that keep coming wait no longer than `longest`.
        let started = Instant::now();
        let due = loop {
            watch.changed("/Camera Uploads");
            if let Some(due) = watch.due() {
                break due;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(due, vec!["/Camera Uploads"]);
        assert!(started.elapsed() >= Duration::from_millis(400) && started.elapsed() < Duration::from_secs(2));

        // A full pass covers what changed before it; a folder no longer watched waits for the timed pass.
        watch.changed("/Camera Uploads");
        watch.forget_changes();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(watch.due(), None);
        watch.changed("/Old Inbox");
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(watch.due(), None);
    }

    #[test]
    fn failures_wait_longer_each_time_up_to_five_minutes() {
        let waits: Vec<u64> = (1..=8).map(|n| retry_wait(n).as_secs()).collect();
        assert_eq!(waits, vec![5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(retry_wait(1000).as_secs(), 300);
    }

    #[test]
    fn only_hidden_files_changing_starts_no_pass() {
        assert!(hidden_inside("/Camera Uploads", "/Camera Uploads/.dropbox.device"));
        assert!(hidden_inside("/Camera Uploads", "/camera uploads/.sync/x.jpg"));
        assert!(!hidden_inside("/Camera Uploads", "/Camera Uploads/2026/IMG_1.jpg"));
        assert!(!hidden_inside("/Camera Uploads", "/Camera Uploads"), "the folder itself");
    }
}
