//! What the helper is doing, for its status page: kept by the pass as it goes, read as a snapshot. Paths and counts
//! only, never a file's contents.

use flock_format::json::{Json, ObjectBuilder};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

/// Problems kept for the page; older ones are only in the log.
const PROBLEMS_KEPT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    /// Walking the folder: every file's size and modification time.
    Listing,
    /// Reading and hashing the files that changed.
    Reading,
    Publishing,
    /// Making grid thumbnails of what has none.
    Thumbnails,
    /// Making previews of what has none, or finding the NAS's (`previews.rs`).
    Previews,
    /// Between passes.
    Idle,
    Stopping,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Listing => "listing",
            Phase::Reading => "reading",
            Phase::Publishing => "publishing",
            Phase::Thumbnails => "thumbnails",
            Phase::Previews => "previews",
            Phase::Idle => "idle",
            Phase::Stopping => "stopping",
        }
    }
}

/// The pass under way.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub pass: i64,
    pub started_at: i64,
    /// The folder being read: `Archive` or `Library`.
    pub folder: String,
    /// The served folder it is, if it's one (`Info.reading`).
    pub served: Option<flock_protocol::Folder>,
    pub listed: usize,
    pub listed_bytes: u64,
    /// Files whose size, modification time or sidecar changed since the catalog read them: what's left to read.
    pub to_read: usize,
    pub to_read_bytes: u64,
    pub read: usize,
    pub read_bytes: u64,
    pub reused: usize,
    /// Files that couldn't be read this pass: what was read of them before is kept.
    pub unreadable: usize,
    pub in_flux: usize,
    /// When reading began, for the rate.
    pub reading_since: Option<Instant>,
    pub thumbnails_to_make: usize,
    pub thumbnails_made: usize,
    pub previews_to_make: usize,
    pub previews_made: usize,
}

/// What a finished pass did.
#[derive(Clone, Debug, Default)]
pub struct Finished {
    pub at: i64,
    pub seconds: f64,
    pub files: usize,
    pub read: usize,
    pub complete: bool,
    pub archive: Option<String>,
    pub facts: Option<String>,
    pub base: Option<String>,
    pub note: Option<String>,
    /// What the pass did with the library's own photos, when the helper reads them.
    pub library: Option<LibraryFinished>,
    /// What it did with the other folders it indexes (Camera Uploads).
    pub folders: Vec<FolderFinished>,
}

/// What a finished pass did with another folder of the library's cloud account.
#[derive(Clone, Debug, Default)]
pub struct FolderFinished {
    pub folder: String,
    /// Photos and videos the cloud lists there, and those with a row.
    pub listed: usize,
    pub indexed: usize,
    /// Downloaded and read this pass.
    pub downloaded: usize,
    pub base: Option<String>,
    pub note: Option<String>,
}

/// What a finished pass did with the library's own photos.
#[derive(Clone, Debug, Default)]
pub struct LibraryFinished {
    pub id: Option<String>,
    /// Files in the folder.
    pub files: usize,
    pub read: usize,
    /// Photos the library lists that were indexed from the folder, from what was read of them through Dropbox, and
    /// those with no row yet.
    pub mirrored: usize,
    pub from_dropbox: usize,
    pub not_read: usize,
    /// Downloaded and read this pass.
    pub downloaded: usize,
    pub facts: Option<String>,
    pub base: Option<String>,
    pub note: Option<String>,
}

/// A device seen in the library's `devices/`.
#[derive(Clone, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub helper: bool,
    pub active: bool,
    pub seen_at: i64,
    /// Digests its facts folder lists, when it has one.
    pub digests: Option<usize>,
    /// Whether it's the Mac whose Archive this folder is.
    pub archive_owner: bool,
}

#[derive(Debug, Default)]
struct State {
    /// The API's certificate as the code the apps show (`flock_protocol::security_code`), once it's on.
    security_code: Option<String>,
    phase: Option<Phase>,
    progress: Option<Progress>,
    last: Option<Finished>,
    /// The last pass that wrote something, and what.
    last_written: Option<Finished>,
    lease: Option<String>,
    devices: Vec<Device>,
    problems: VecDeque<(i64, String)>,
    next_pass_at: Option<i64>,
    catalog_files: Option<i64>,
    /// When the last complete pass finished.
    indexed_at: Option<i64>,
    /// Whether the Inbox is watched for changes, and where, or why not; and when it last changed.
    inbox: Option<(String, Option<i64>)>,
    /// What the previews store holds (`previews::Summary::to_json`), when previews are on.
    previews: Option<Json>,
}

/// Whether an outcome (`Outcome::describe`) says something was written.
fn wrote(outcome: &Option<String>) -> bool {
    outcome.as_deref().is_some_and(|o| o.starts_with("saved"))
}

/// Shared between the pass and the status server.
#[derive(Debug)]
pub struct Status {
    pub device: String,
    pub name: String,
    pub started_at: i64,
    state: Mutex<State>,
}

impl Status {
    pub fn new(device: &str, name: &str, started_at: i64) -> Status {
        Status { device: device.into(), name: name.into(), started_at, state: Mutex::new(State::default()) }
    }

    fn with<T>(&self, body: impl FnOnce(&mut State) -> T) -> T {
        body(&mut crate::db::lock(&self.state))
    }

    pub fn security_code(&self, code: Option<String>) {
        self.with(|s| s.security_code = code);
    }

    pub fn phase(&self, phase: Phase) {
        self.with(|s| s.phase = Some(phase));
    }

    pub fn progress(&self, body: impl FnOnce(&mut Progress)) {
        self.with(|s| body(s.progress.get_or_insert_with(Progress::default)));
    }

    /// Starts reading another folder this pass: its counts start again.
    pub fn begin_folder(&self, folder: &str, served: Option<flock_protocol::Folder>) {
        self.with(|s| {
            let (pass, started_at) = s.progress.as_ref().map(|p| (p.pass, p.started_at)).unwrap_or_default();
            s.progress = Some(Progress { pass, started_at, folder: folder.into(), served, ..Default::default() });
        });
    }

    /// The served folder being read now, and how far (`Info.reading`): none between passes, while making thumbnails
    /// or previews, or while reading a folder that isn't served (an Inbox).
    pub fn reading(&self) -> Option<flock_protocol::Reading> {
        self.with(|s| {
            if !matches!(s.phase, Some(Phase::Listing | Phase::Reading | Phase::Publishing)) {
                return None;
            }
            let progress = s.progress.as_ref()?;
            Some(flock_protocol::Reading {
                folder: progress.served?,
                listed: progress.listed as i64,
                to_read: progress.to_read as i64,
                read: progress.read as i64,
            })
        })
    }

    /// The progress as it is, to put back with [`Status::restore_progress`] once another folder's reading is done.
    pub fn progress_now(&self) -> Option<Progress> {
        self.with(|s| s.progress.clone())
    }

    pub fn restore_progress(&self, progress: Option<Progress>) {
        if let Some(progress) = progress {
            self.with(|s| s.progress = Some(progress));
        }
    }

    pub fn begin_pass(&self, pass: i64, now: i64) {
        self.with(|s| {
            s.progress = Some(Progress { pass, started_at: now, ..Default::default() });
            s.next_pass_at = None;
            // What the last pass noted (Dropbox not connected, say) may no longer hold: this pass says again.
            if let Some(last) = s.last.as_mut() {
                last.note = None;
            }
        });
    }

    pub fn finish_pass(&self, finished: Finished, catalog_files: Option<i64>, next_pass_at: Option<i64>) {
        self.with(|s| {
            let library = finished.library.as_ref();
            let wrote = [&finished.facts, &finished.base, &library.and_then(|l| l.facts.clone()), &library.and_then(|l| l.base.clone())]
                .into_iter()
                .chain(finished.folders.iter().map(|f| &f.base))
                .any(wrote);
            if wrote {
                s.last_written = Some(finished.clone());
            }
            if finished.complete {
                s.indexed_at = Some(finished.at);
            }
            s.last = Some(finished);
            s.progress = None;
            s.catalog_files = catalog_files;
            s.next_pass_at = next_pass_at;
        });
    }

    /// Starts a pass over only the Inbox (Dropbox said it changed): no pass number, the timed pass's time unchanged.
    pub fn begin_inbox_pass(&self, now: i64) {
        self.with(|s| {
            s.progress = Some(Progress { started_at: now, ..Default::default() });
            s.phase = Some(Phase::Listing);
        });
    }

    /// Finishes a pass over only some folders: their lines in the last pass are replaced (or added), and the rest of
    /// what it says stands.
    pub fn finish_folders(&self, folders: Vec<FolderFinished>) {
        self.with(|s| {
            for (last, written) in [(s.last.as_mut(), false), (s.last_written.as_mut(), true)] {
                let Some(last) = last else { continue };
                for folder in &folders {
                    if written && !wrote(&folder.base) {
                        continue;
                    }
                    match last.folders.iter_mut().find(|f| f.folder == folder.folder) {
                        Some(line) => *line = folder.clone(),
                        None => last.folders.push(folder.clone()),
                    }
                }
            }
            s.progress = None;
        });
    }

    /// What the page says about watching the Inbox (nil says nothing), and when Dropbox last said it changed.
    pub fn inbox(&self, text: Option<String>, changed_at: Option<i64>) {
        self.with(|s| s.inbox = text.map(|text| (text, changed_at)));
    }

    pub fn problem(&self, at: i64, text: String) {
        self.with(|s| {
            if s.problems.len() == PROBLEMS_KEPT {
                s.problems.pop_front();
            }
            s.problems.push_back((at, text));
        });
    }

    /// What the previews store holds now.
    pub fn previews(&self, summary: Json) {
        self.with(|s| s.previews = Some(summary));
    }

    pub fn lease(&self, text: Option<String>) {
        self.with(|s| s.lease = text);
    }

    pub fn devices(&self, devices: Vec<Device>) {
        self.with(|s| s.devices = devices);
    }

    /// When the last complete pass finished.
    pub fn indexed_at(&self) -> Option<i64> {
        self.with(|s| s.indexed_at)
    }

    /// The status as the page reads it.
    pub fn snapshot(&self, now: i64) -> Json {
        self.with(|s| {
            let progress = s.progress.as_ref().map(|p| {
                let seconds = p.reading_since.map(|since| since.elapsed().as_secs_f64()).unwrap_or(0.0);
                let rate = (seconds >= 1.0).then_some(p.read_bytes as f64 / seconds);
                let left = p.to_read_bytes.saturating_sub(p.read_bytes) as f64;
                let eta = rate.filter(|r| *r > 0.0).map(|r| (left / r).round() as i64);
                ObjectBuilder::new()
                    .set("pass", p.pass)
                    .set("startedAt", p.started_at)
                    .set("folder", p.folder.as_str())
                    .set("listed", p.listed as i64)
                    .set("listedBytes", p.listed_bytes as i64)
                    .set("toRead", p.to_read as i64)
                    .set("toReadBytes", p.to_read_bytes as i64)
                    .set("read", p.read as i64)
                    .set("readBytes", p.read_bytes as i64)
                    .set("reused", p.reused as i64)
                    .set("unreadable", p.unreadable as i64)
                    .set("inFlux", p.in_flux as i64)
                    .set("thumbnailsToMake", p.thumbnails_to_make as i64)
                    .set("thumbnailsMade", p.thumbnails_made as i64)
                    .set("previewsToMake", p.previews_to_make as i64)
                    .set("previewsMade", p.previews_made as i64)
                    .maybe("bytesPerSecond", rate.map(|r| r.round()))
                    .maybe("etaSeconds", eta)
                    .build()
            });
            let finished = |f: &Finished| {
                ObjectBuilder::new()
                    .set("at", f.at)
                    .set("seconds", (f.seconds * 10.0).round() / 10.0)
                    .set("files", f.files as i64)
                    .set("read", f.read as i64)
                    .set("complete", f.complete)
                    .maybe("archive", f.archive.as_ref())
                    .maybe("facts", f.facts.as_ref())
                    .maybe("browseIndex", f.base.as_ref())
                    .maybe("note", f.note.as_ref())
                    .maybe(
                        "library",
                        f.library.as_ref().map(|l| {
                            ObjectBuilder::new()
                                .maybe("id", l.id.as_ref())
                                .set("files", l.files as i64)
                                .set("read", l.read as i64)
                                .set("mirrored", l.mirrored as i64)
                                .set("fromDropbox", l.from_dropbox as i64)
                                .set("notRead", l.not_read as i64)
                                .set("downloaded", l.downloaded as i64)
                                .maybe("facts", l.facts.as_ref())
                                .maybe("browseIndex", l.base.as_ref())
                                .maybe("note", l.note.as_ref())
                                .build()
                        }),
                    )
                    .set(
                        "folders",
                        Json::Array(
                            f.folders
                                .iter()
                                .map(|folder| {
                                    ObjectBuilder::new()
                                        .set("folder", folder.folder.as_str())
                                        .set("listed", folder.listed as i64)
                                        .set("indexed", folder.indexed as i64)
                                        .set("downloaded", folder.downloaded as i64)
                                        .maybe("browseIndex", folder.base.as_ref())
                                        .maybe("note", folder.note.as_ref())
                                        .build()
                                })
                                .collect(),
                        ),
                    )
                    .build()
            };
            let devices: Vec<Json> = s
                .devices
                .iter()
                .map(|d| {
                    ObjectBuilder::new()
                        .set("id", &d.id)
                        .set("name", &d.name)
                        .set("kind", if d.helper { "helper" } else { "mac" })
                        .set("active", d.active)
                        .set("seenAt", d.seen_at)
                        .maybe("digests", d.digests.map(|n| n as i64))
                        .set("archiveOwner", d.archive_owner)
                        .build()
                })
                .collect();
            let problems: Vec<Json> =
                s.problems.iter().rev().map(|(at, text)| ObjectBuilder::new().set("at", *at).set("text", text).build()).collect();
            ObjectBuilder::new()
                .set("version", crate::VERSION)
                .set("device", &self.device)
                .set("name", &self.name)
                .set("now", now)
                .set("startedAt", self.started_at)
                .maybe("securityCode", s.security_code.as_deref())
                .set("phase", s.phase.unwrap_or(Phase::Starting).as_str())
                .maybe("progress", progress)
                .maybe("lastPass", s.last.as_ref().map(finished))
                .maybe("lastWritten", s.last_written.as_ref().map(finished))
                .maybe("lease", s.lease.as_ref())
                .set("devices", devices)
                .set("problems", problems)
                .maybe("nextPassAt", s.next_pass_at)
                .maybe(
                    "inbox",
                    s.inbox.as_ref().map(|(text, changed_at)| ObjectBuilder::new().set("text", text).maybe("changedAt", *changed_at).build()),
                )
                .maybe("catalogFiles", s.catalog_files)
                .maybe("previews", s.previews.clone())
                .maybe("indexedAt", s.indexed_at)
                .build()
        })
    }
}
