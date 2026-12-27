//! Watching the Inbox: with the library in Dropbox, the folder new photos arrive in (the apps' Inbox, which they also
//! call Unsorted; Camera Uploads, often) is watched through Dropbox's long poll, and a change there starts a pass over
//! that folder alone within seconds, rather than at the next timed pass. Every other folder waits for the timed pass.
//!
//! **Which folder.** Each Mac records where its Inbox is in its device file (`folders.unsorted`), when it's on a NAS
//! or in cloud storage. The folders watched are those Dropbox Inboxes of active Macs that the helper indexes anyway (named
//! in `PHOTOFLOCK_OTHER_FOLDERS`, or allowed on the status page: `inboxes.rs`): watching one it doesn't read would start passes that read nothing new. A pass works
//! them out from the device files it reads ([`targets`]); the watch follows.
//!
//! **Watching.** One thread per folder runs `flock_dropbox::watch::watch_folder` (a cursor, Dropbox's long poll, its
//! backoff and reset, failures waited out). A supervising thread starts and stops those as the folders, the connection
//! or the library change: with Dropbox disconnected or refused, nothing is watched. A watch that was stopped can still
//! be waiting on Dropbox; what it says after that is ignored.
//!
//! **Debounce.** A burst of uploads becomes one pass: the pass waits until the folder has been quiet for a few seconds
//! ([`Timing::debounce`]), or a minute after the first change while uploads keep coming ([`Timing::longest`]). A
//! listing of the folder (by any pass) covers the changes seen before it started ([`InboxWatch::covered`]); a pass
//! that never lists it (Dropbox down, say) leaves them waiting.

use crate::dropbox::Link;
use crate::library::Library;
use crate::status::Status;
use flock_dropbox::watch::{pause, watch_folder, Watcher};
use flock_format::envelope::Envelope;
use flock_format::library::{is_active, seen_at, RecordedPlace, INBOX_ROLE};
use flock_format::paths::FileKeys;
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

/// How often the supervisor looks at the folders and the connection.
const SUPERVISE_EVERY: Duration = Duration::from_millis(500);

/// The folders to watch, and why the Inboxes the Macs record aren't, when some aren't.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Targets {
    /// As the folders indexed are spelled (a pass over one indexes it under that name).
    pub folders: Vec<String>,
    pub note: Option<String>,
}

/// The Inboxes active Macs record in Dropbox (`others`: the device files a pass read) that the helper indexes
/// (`indexed`: `Helper::indexed_folders`), matched by `FileKeys` (Dropbox's paths ignore case).
pub fn targets(others: &[Envelope], indexed: &[String], now: i64) -> Targets {
    let recorded: BTreeSet<String> = others
        .iter()
        .filter(|device| is_active(seen_at(device), now))
        .filter_map(|device| RecordedPlace::from_device(device, INBOX_ROLE)?.dropbox_path())
        .collect();
    let mut folders = Vec::new();
    let mut unread = Vec::new();
    // By `FileKeys`: the exact folder, else the one folder spelled another way.
    let keys = FileKeys::new(indexed.iter(), |folder| folder.as_str());
    for inbox in &recorded {
        match keys.get(inbox) {
            Some(folder) if !folders.contains(folder) => folders.push(folder.clone()),
            Some(_) => {}
            None => unread.push(inbox.as_str()),
        }
    }
    let note = match (recorded.is_empty(), unread.is_empty()) {
        (true, _) => Some("not watched: no Mac records an Inbox in Dropbox (passes run on the timer)".to_string()),
        (false, true) => None,
        (false, false) => {
            Some(format!("{} not watched: the helper isn't allowed to read {}", unread.join(", "), if unread.len() == 1 { "it" } else { "them" }))
        }
    };
    Targets { folders, note }
}

/// Changes seen in a folder and not covered by a listing yet: when the first and the last were seen.
#[derive(Clone, Copy)]
struct Pending {
    first: Instant,
    last: Instant,
}

#[derive(Default)]
struct State {
    /// What the last pass that read the device files found, with the library's generation it read them in; nil
    /// before one did. Another library's targets count as none.
    targets: Option<(u64, Targets)>,
    pending: BTreeMap<String, Pending>,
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

    /// What a pass found to watch, in the library of `generation` (`Library::generation`).
    pub fn set_targets(&self, targets: Targets, generation: u64) {
        self.with(|s| s.targets = Some((generation, targets)));
    }

    /// The folders to watch in the library of `generation`: none when the last targets were another library's.
    pub fn targets(&self, generation: u64) -> Vec<String> {
        self.with(|s| targets_in(s, generation))
    }

    /// Dropbox said `folder` changed, unless `stop` (the watch that saw it was stopped meanwhile).
    fn changed_unless(&self, folder: &str, stop: &AtomicBool) {
        let now = Instant::now();
        let at = (self.clock)();
        self.with(|s| {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            s.changed_at = Some(at);
            let pending = s.pending.entry(folder.to_string()).or_insert(Pending { first: now, last: now });
            pending.last = now;
        });
    }

    /// Dropbox said `folder` changed.
    pub fn changed(&self, folder: &str) {
        self.changed_unless(folder, &AtomicBool::new(false));
    }

    /// A listing of `folder` that started at `listed_at` was read: the changes seen before then are in it.
    pub fn covered(&self, folder: &str, listed_at: Instant) {
        self.with(|s| {
            if s.pending.get(folder).is_some_and(|p| p.last < listed_at) {
                s.pending.remove(folder);
            }
        });
    }

    /// Whether a change is waiting for a pass over the Inbox (settled or not): long work gives way to it.
    pub fn waiting(&self) -> bool {
        self.with(|s| !s.pending.is_empty())
    }

    /// The folders that changed in the library of `generation`, once their changes have settled ([`Timing`]); they're
    /// taken, for the pass that follows. Changes in folders no longer watched are dropped: the timed pass reads them.
    pub fn due(&self, generation: u64) -> Option<Vec<String>> {
        let now = Instant::now();
        self.with(|s| {
            let first = s.pending.values().map(|p| p.first).min()?;
            let last = s.pending.values().map(|p| p.last).max()?;
            if now.duration_since(last) < self.timing.debounce && now.duration_since(first) < self.timing.longest {
                return None;
            }
            let targets = targets_in(s, generation);
            let due: Vec<String> = std::mem::take(&mut s.pending).into_keys().filter(|f| targets.contains(f)).collect();
            (!due.is_empty()).then_some(due)
        })
    }

    /// What's wrong with `folder`'s watch now, unless `stop` (that watch was stopped, and another may have its place).
    fn watching(&self, folder: &str, problem: Option<String>, stop: &AtomicBool) {
        self.with(|s| {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            if let Some(entry) = s.watching.get_mut(folder) {
                *entry = problem;
            }
        });
    }

    /// The status page's line: what's watched and how it's going, or why nothing is.
    fn describe(&self) -> Option<String> {
        self.with(|s| {
            let note = s.targets.as_ref().and_then(|(_, t)| t.note.clone());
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
            let targets = if client.is_some() { self.targets(generation) } else { vec![] };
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
                    // A new watch starts with no problem: the one it replaces said its own.
                    self.with(|s| s.watching.insert(folder.clone(), None));
                    log(&format!("the Inbox {folder}: watched in Dropbox for changes"));
                    let (watch, client, folder) = (self.clone(), client.clone(), folder.clone());
                    std::thread::spawn(move || {
                        let poll = watch.timing.poll;
                        let watcher = FolderWatcher { watch, folder, stop: worker };
                        watch_folder(&client, &watcher.folder, poll, &watcher.stop, &watcher);
                    });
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
}

fn targets_in(s: &State, generation: u64) -> Vec<String> {
    s.targets.as_ref().filter(|(g, _)| *g == generation).map(|(_, t)| t.folders.clone()).unwrap_or_default()
}

/// One folder's watch, reporting to the Inbox's state while it isn't stopped.
struct FolderWatcher {
    watch: Arc<InboxWatch>,
    folder: String,
    stop: Arc<AtomicBool>,
}

impl Watcher for FolderWatcher {
    fn changed(&self) {
        self.watch.changed_unless(&self.folder, &self.stop);
    }
    fn problem(&self, problem: Option<String>) {
        self.watch.watching(&self.folder, problem, &self.stop);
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
        watch.set_targets(Targets { folders: vec!["/Camera Uploads".into()], note: None }, 1);
        assert_eq!(watch.due(1), None);
        watch.changed("/Camera Uploads");
        assert_eq!(watch.due(1), None, "not settled yet");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(watch.due(1), Some(vec!["/Camera Uploads".to_string()]));
        assert_eq!(watch.due(1), None, "taken");

        // Changes that keep coming wait no longer than `longest`.
        let started = Instant::now();
        let due = loop {
            watch.changed("/Camera Uploads");
            if let Some(due) = watch.due(1) {
                break due;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(due, vec!["/Camera Uploads"]);
        assert!(started.elapsed() >= Duration::from_millis(400) && started.elapsed() < Duration::from_secs(2));

        // A listing covers what changed before it started, not what changed after.
        watch.changed("/Camera Uploads");
        watch.covered("/Camera Uploads", Instant::now());
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(watch.due(1), None);
        let listed_at = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        watch.changed("/Camera Uploads");
        watch.covered("/Camera Uploads", listed_at);
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(watch.due(1), Some(vec!["/Camera Uploads".to_string()]));
        // A folder no longer watched, or another library's, waits for the timed pass.
        watch.changed("/Old Inbox");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(watch.due(1), None);
        watch.changed("/Camera Uploads");
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(watch.due(2), None);
        assert!(watch.targets(2).is_empty());
    }

    #[test]
    fn a_superseded_watchs_reports_are_ignored_and_its_successors_count() {
        let watch = Arc::new(InboxWatch::new(Timing::default(), Arc::new(|| NOW)));
        watch.with(|s| s.watching.insert("/Camera Uploads".into(), None));
        let old = Arc::new(AtomicBool::new(false));
        watch.watching("/Camera Uploads", Some("down".into()), &old);
        // Replaced: the old watch is stopped, and what it says after counts for nothing.
        old.store(true, Ordering::SeqCst);
        watch.with(|s| s.watching.insert("/Camera Uploads".into(), None));
        watch.changed_unless("/Camera Uploads", &old);
        watch.watching("/Camera Uploads", Some("stale".into()), &old);
        assert!(watch.with(|s| s.pending.is_empty() && s.changed_at.is_none() && s.watching["/Camera Uploads"].is_none()));
        let new = AtomicBool::new(false);
        watch.changed_unless("/Camera Uploads", &new);
        assert!(watch.with(|s| s.pending.contains_key("/Camera Uploads") && s.changed_at == Some(NOW)));
    }

    #[test]
    fn another_librarys_targets_are_ignored() {
        let timing = Timing { debounce: Duration::from_millis(10), longest: Duration::from_secs(1), poll: Duration::from_secs(30) };
        let watch = InboxWatch::new(timing, Arc::new(|| NOW));
        watch.set_targets(Targets { folders: vec!["/Camera Uploads".into()], note: None }, 7);
        assert_eq!(watch.targets(7), vec!["/Camera Uploads"]);
        assert!(watch.targets(8).is_empty(), "read in another library");
        watch.changed("/Camera Uploads");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(watch.due(8), None, "dropped: the timed pass reads the new library");
        watch.changed("/Camera Uploads");
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(watch.due(7), Some(vec!["/Camera Uploads".to_string()]));
    }

    #[test]
    fn a_stopped_watch_says_nothing() {
        let watch = Arc::new(InboxWatch::new(Timing::default(), Arc::new(|| NOW)));
        watch.with(|s| s.watching.insert("/Camera Uploads".into(), None));
        let stopped = FolderWatcher { watch: watch.clone(), folder: "/Camera Uploads".into(), stop: Arc::new(AtomicBool::new(true)) };
        stopped.problem(Some("down".into()));
        stopped.changed();
        assert!(watch.with(|s| s.pending.is_empty() && s.watching["/Camera Uploads"].is_none()));
    }
}
