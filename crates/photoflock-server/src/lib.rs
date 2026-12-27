//! PhotoFlock's helper (photoflock-server): indexes a read-only photo folder and keeps its cheap-tier facts in the library's
//! `.photoflock`, under its own device identity, as a Mac would read them.

pub mod access;
pub mod api;
pub mod archive;
pub mod bonjour;
pub mod catalog;
pub mod cloud_reads;
pub mod config;
pub mod db;
pub mod dropbox;
pub mod edits;
pub mod ffmpeg;
pub mod http;
pub mod inbox;
pub mod inboxes;
pub mod keys;
pub mod library;
pub mod owner;
pub mod pairing;
pub mod photos;
pub mod platform;
pub mod previews;
pub mod publish;
pub mod remote;
pub mod scan;
pub mod server;
pub mod status;
pub mod thumbs;
pub mod tls;
#[cfg(windows)]
pub mod windows;

use catalog::Catalog;
use cloud_reads::{Budget, CloudReads, Fetched};
use config::Config;
use flock_format::browse_index::Role;
use flock_format::dates::{DateFallback, Zone};
use flock_format::envelope::Envelope;
use flock_format::hashes::ContentHashes;
use flock_format::json::Json;
use flock_format::library::{is_active, is_valid_id, seen_at, LibraryDates, RecordedArchive, COLLECTION_PATH, DIGESTS_FOLDER};
use flock_format::media_kind::kind_of_path;
use flock_media::row::RowRules;
use flock_protocol::Folder;
use flock_store::devices;
use flock_store::folder::ManifestedFolder;
use flock_store::{Clock, CloudFile, CloudFolder, LocalStore, Store};
use publish::Outcome;
use status::{Phase, Status};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Random bytes from the system's generator.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|e| format!("no randomness: {e}"))?;
    Ok(bytes)
}

/// `n` random bytes as lowercase hex.
pub fn random_hex(n: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; n];
    getrandom::fill(&mut bytes).map_err(|e| format!("no randomness: {e}"))?;
    Ok(flock_format::hashes::hex(&bytes))
}

/// Opens a new file for writing that only its owner can read: mode 0600 on Unix. On Windows a file takes its folder's
/// permissions, and the data folder's are the service's and administrators' only (`service install`).
pub fn private_options() -> fs::OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Writes a file only its owner can read, whole or not at all: a temporary file beside it, synced, then renamed over.
pub fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = private_options().write(true).create(true).truncate(true).open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        flock_store::store::rename_over(&temporary, path)?;
        // The rename reaches the disk with the folder's entry, so a crash can't lose the new file. (No folder is
        // opened on Windows, where NTFS logs the rename itself.)
        #[cfg(unix)]
        if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::File::open(folder)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// The helper's device ID: made once and kept in `/data`, so it stays the same across restarts and image updates.
pub fn identity(config: &Config) -> Result<String, String> {
    if let Some(id) = &config.device_id {
        return if is_valid_id(id) { Ok(id.clone()) } else { Err(format!("--device-id {id}: not a device ID")) };
    }
    let path = config.data.join("device-id");
    if let Ok(text) = fs::read_to_string(&path) {
        let id = text.trim().to_string();
        return if is_valid_id(&id) { Ok(id) } else { Err(format!("{}: not a device ID", path.display())) };
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(format!("{id}\n").as_bytes()).and_then(|_| file.sync_all()).map_err(|e| e.to_string())?;
    Ok(id)
}

/// What a pass did, for the log.
#[derive(Debug, Default)]
pub struct Report {
    pub files: usize,
    pub read: usize,
    pub reused: usize,
    pub unreadable: usize,
    pub in_flux: usize,
    pub bytes_hashed: u64,
    pub complete: bool,
    pub problems: Vec<String>,
    pub archive: Option<String>,
    pub thumbnails: Option<thumbs::Made>,
    pub previews: Option<previews::Made>,
    pub facts: Option<Outcome>,
    pub base: Option<Outcome>,
    pub note: Option<String>,
    /// The library's own photos, when the helper reads them.
    pub library: Option<LibraryReport>,
    /// The other folders indexed beside the library (Camera Uploads).
    pub folders: Vec<FolderReport>,
}

/// What a pass did with another folder of the library's cloud account.
#[derive(Debug, Default)]
pub struct FolderReport {
    pub folder: String,
    /// Photos and videos the cloud lists there.
    pub listed: usize,
    /// Those with a row: read through the cloud, this pass or before.
    pub indexed: usize,
    pub downloaded: Option<Fetched>,
    pub base: Option<Outcome>,
    pub note: Option<String>,
}

impl FolderReport {
    /// For the status page.
    pub fn finished(&self) -> status::FolderFinished {
        status::FolderFinished {
            folder: self.folder.clone(),
            listed: self.listed,
            indexed: self.indexed,
            downloaded: self.downloaded.as_ref().map_or(0, |d| d.read),
            base: self.base.as_ref().map(Outcome::describe),
            note: self.note.clone(),
        }
    }
}

/// What a pass did with the library's own photos.
#[derive(Debug, Default)]
pub struct LibraryReport {
    pub id: Option<String>,
    pub files: usize,
    pub read: usize,
    pub complete: bool,
    pub mirrored: usize,
    /// Photos the library lists published from what was read of them through Dropbox (not in the mirror as Dropbox
    /// has them).
    pub from_dropbox: usize,
    /// Photos the library lists with no row yet: to download in a later pass.
    pub not_read: usize,
    pub downloaded: Option<Fetched>,
    pub facts: Option<Outcome>,
    pub base: Option<Outcome>,
    pub note: Option<String>,
}

impl LibraryReport {
    /// For the status page.
    pub fn finished(&self) -> status::LibraryFinished {
        status::LibraryFinished {
            id: self.id.clone(),
            files: self.files,
            read: self.read,
            mirrored: self.mirrored,
            from_dropbox: self.from_dropbox,
            not_read: self.not_read,
            downloaded: self.downloaded.as_ref().map_or(0, |d| d.read),
            facts: self.facts.as_ref().map(Outcome::describe),
            base: self.base.as_ref().map(Outcome::describe),
            note: self.note.clone(),
        }
    }
}

/// The catalog in `/data` that lists what was read of a served folder: what a pass records and the API serves from.
pub fn catalog_file(folder: Folder) -> &'static str {
    match folder {
        Folder::Archive => "catalog.sqlite",
        Folder::Library => "library.sqlite",
        // Each has its own (`Inboxes`).
        Folder::Inbox => "inboxes",
    }
}

/// The catalog state that keeps the library's ID once read, so the Archive's publishing keeps the library's digest
/// list in a pass that couldn't read `library.json`.
pub(crate) const LIBRARY_ID_STATE: &str = "library-id";

pub struct Helper {
    pub config: Config,
    pub id: String,
    pub store: Arc<dyn Store>,
    pub catalog: Catalog,
    /// What was read of the library's own photos (`/data/library.sqlite`); nil when they aren't read.
    pub library_catalog: Option<Catalog>,
    /// What was read of photos through the cloud (`/data/cloud.sqlite`).
    pub cloud_reads: CloudReads,
    pub status: Arc<Status>,
    /// Set to stop: a pass under way stops at its next file and publishes nothing.
    pub stop: Arc<AtomicBool>,
    /// How devices reach the API, for the device file (`flock_protocol::Connection`); nil with the API off.
    pub connection: Option<Json>,
    /// Where passes keep grid thumbnails; nil with thumbnails off.
    pub thumbnails: Option<Arc<thumbs::Thumbnails>>,
    /// Where passes decide previews (`previews.rs`); nil with previews off.
    pub previews: Option<Arc<previews::Previews>>,
    /// The library's storage (`store` is this, as the writers see it): ready, or waiting for Dropbox to be connected.
    pub library: Arc<library::Library>,
    /// The Dropbox connection, when the library is in Dropbox.
    pub link: Option<Arc<dropbox::Link>>,
    /// The Inbox's watch (`inbox.rs`), with the library in Dropbox and `PHOTOFLOCK_WATCH_INBOX` on: passes tell it
    /// what to watch, and it tells [`Helper::wait`] when a pass over the Inbox is due. Started by
    /// [`Helper::watch_inbox`].
    pub inbox: Option<Arc<inbox::InboxWatch>>,
    /// Why what was kept of the Inboxes of another account couldn't be cleared from the disk.
    unkept: Option<String>,
    /// The Inboxes served (`inboxes.rs`), shared with the API.
    pub inboxes: Arc<inboxes::Inboxes>,
    /// When a full pass is due sooner than its time: photos left an Inbox, for the library, whose photos only a full
    /// pass lists.
    sooner: Option<Instant>,
    /// When the last full pass started.
    last_pass: Option<Instant>,
    /// What passes over the Inbox may still download until the next full pass refills it.
    inbox_budget: Budget,
    /// What a full pass may still download, and when that was last refilled.
    budget: Budget,
    refilled: Option<Instant>,
    /// The library's generation the last pass started with (`library_changed`).
    library_used: u64,
}

/// Thumbnails asked of the cloud before what came is kept.
const CLOUD_THUMBNAILS_AT_ONCE: usize = 100;
/// How long after photos left the Inbox the library is read, for them to be listed there.
const LIBRARY_AFTER_INBOX: Duration = Duration::from_secs(2 * 60);
/// The least between the starts of two full passes when one is brought forward.
const LEAST_BETWEEN_PASSES: Duration = Duration::from_secs(15 * 60);

/// What [`Helper::wait`] waited for.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// A full pass: the interval passed, or the library changed.
    Pass,
    /// A pass over these folders, which Dropbox said changed (the Inbox).
    Folders(Vec<String>),
    /// Asked to stop.
    Stop,
}

/// The clock every time written is read from: the system's, or fixed with `--now` (for tests).
fn clock_for(config: &Config) -> Clock {
    match config.now {
        Some(now) => Arc::new(move || now),
        None => Arc::new(flock_format::time::now),
    }
}

/// What a pass says while Dropbox isn't connected.
pub const NOT_CONNECTED: &str = "Dropbox isn't connected: connect it on the status page (Library) for the helper to write to the library";

impl Helper {
    pub fn open(mut config: Config) -> Result<Helper, String> {
        config.resolve_source();
        config.check()?;
        crate::ffmpeg::set(config.ffmpeg.clone());
        let id = identity(&config)?;
        config.keep_source()?;
        let now = config.now.unwrap_or_else(flock_format::time::now);
        let (library, link) = if config.library_source == config::LibrarySource::Undecided {
            (Arc::new(library::Library::empty(&id, config::UNDECIDED)), None)
        } else if config.uses_dropbox() {
            let library = Arc::new(library::Library::empty(&id, NOT_CONNECTED));
            let link = dropbox::Link::open(
                &config.dropbox_app_key,
                config.dropbox_endpoints.clone(),
                &config.data,
                library.clone(),
                config.dropbox_library.as_deref(),
                clock_for(&config),
            )?;
            (library, Some(Arc::new(link)))
        } else {
            let local: Arc<dyn Store> = Arc::new(LocalStore::open(&config.library).map_err(|e| e.to_string())?);
            (Arc::new(library::Library::at(&id, local)), None)
        };
        let store: Arc<dyn Store> = library.clone();
        let catalog = Catalog::open(&config.data.join(catalog_file(Folder::Archive))).map_err(|e| e.to_string())?;
        let library_catalog = match &config.library_photos {
            Some(_) => Some(Catalog::open(&config.data.join(catalog_file(Folder::Library))).map_err(|e| format!("library catalog: {e}"))?),
            None => None,
        };
        let cloud_reads = CloudReads::open(&config.data.join("cloud.sqlite")).map_err(|e| format!("cloud reads: {e}"))?;
        let status = Arc::new(Status::new(&id, &config.name, now));
        let thumbnails = match config.thumbnails {
            true => Some(Arc::new(thumbs::Thumbnails::open(&config.data.join("thumbs.sqlite")).map_err(|e| format!("thumbnails: {e}"))?)),
            false => None,
        };
        let previews = match config.previews {
            previews::Mode::Off => None,
            mode => Some(Arc::new(previews::Previews::open(&config.data, &config.served(), mode).map_err(|e| format!("previews: {e}"))?)),
        };
        if let Some(previews) = &previews {
            status.previews(previews.summary().to_json(previews.mode));
        }
        let library_used = library.generation();
        let inboxes = Arc::new(inboxes::Inboxes::open(&config.data, &config.inbox, &config.other_folders));
        let inbox =
            (config.uses_dropbox() && config.watch_inbox).then(|| Arc::new(inbox::InboxWatch::new(inbox::Timing::default(), clock_for(&config))));
        Ok(Helper {
            config,
            id,
            store,
            catalog,
            library_catalog,
            cloud_reads,
            status,
            stop: Arc::new(AtomicBool::new(false)),
            connection: None,
            thumbnails,
            previews,
            library,
            link,
            inbox,
            inboxes,
            unkept: None,
            sooner: None,
            last_pass: None,
            budget: Budget::new(0),
            refilled: None,
            inbox_budget: Budget::new(0),
            library_used,
        })
    }

    /// Whether this server runs beside the PhotoFlock Mac app, on the Mac's own disks: an Archive is matched by the
    /// Mac's record of it there, and digest records carry inodes for the app to check its files against.
    fn on_a_mac(&self) -> bool {
        cfg!(target_os = "macos") && self.config.device_kind == flock_format::library::HelperKind::Mac
    }

    /// The clock every time written is read from when it's written (fixed with `--now`, for tests).
    pub fn clock(&self) -> Clock {
        clock_for(&self.config)
    }

    pub fn now(&self) -> i64 {
        (self.clock())()
    }

    /// The zone and fallback dates read with: the library's (`collection.json`), else the helper's defaults. An error
    /// when the file is there but can't be read: reading with the defaults would rewrite every shard, then flip back.
    fn rules(&self, now: i64) -> Result<(RowRules, String), String> {
        let dates = match self.store.data(COLLECTION_PATH).map_err(|e| format!("{COLLECTION_PATH}: {e}"))? {
            None => LibraryDates::default(),
            Some(data) => LibraryDates::from_collection(&Envelope::decode(&data).map_err(|e| format!("{COLLECTION_PATH}: {e}"))?),
        };
        let (zone, name) = dates
            .calendar_time_zone
            .as_deref()
            .and_then(|name| Some((Zone::named(name)?, name.to_string())))
            .or_else(|| Some((Zone::named(&self.config.default_time_zone)?, self.config.default_time_zone.clone())))
            .unwrap_or((Zone::Fixed(0), "UTC".into()));
        let fallback = dates.undated_date_fallback.as_deref().and_then(DateFallback::parse).unwrap_or(DateFallback::DEFAULT);
        Ok((RowRules { zone, fallback, now }, name))
    }

    /// The other devices, for the status page.
    fn seen(&self, others: &[Envelope], archive: Option<&RecordedArchive>, now: i64) -> Vec<status::Device> {
        others
            .iter()
            .map(|device| {
                let facts = ManifestedFolder::new(self.store.as_ref(), &publish::facts_path(&device.id), &[]);
                status::Device {
                    id: device.id.clone(),
                    name: device.value.get("name").and_then(Json::as_str).unwrap_or("").to_string(),
                    helper: device.value.get("helper").is_some(),
                    active: is_active(seen_at(device), now),
                    seen_at: seen_at(device),
                    digests: facts.manifest().ok().flatten().and_then(|m| m.listed_items(DIGESTS_FOLDER)),
                    archive_owner: archive.is_some_and(|a| a.device == device.id),
                }
            })
            .collect()
    }

    /// Writes the helper's device file when it's due or what it says changed.
    pub fn record_self(&self) -> Result<devices::Recorded, String> {
        devices::record_self(self.store.as_ref(), &self.id, &self.config.name, self.config.device_kind, VERSION, self.connection.as_ref(), self.now())
            .map_err(|e| format!("device file: {e}"))
    }

    /// One pass: record the helper, scan, publish what a complete scan found for the Archive the Macs agreed on, then
    /// make the thumbnails files lack. Every time written is read from the clock as it's written, never from before
    /// the scan.
    pub fn pass(&mut self) -> Result<Report, String> {
        if let Some(link) = &self.link {
            link.retry();
        }
        let is_asked = self.inboxes.is_asked() || self.library_changed();
        self.inboxes.pass_begins();
        // One brought forward spends what the timed one before it left. Passes over the Inbox until the next full pass
        // share a budget of their own. One the person asked for, by allowing a folder or choosing a library, has a whole one.
        let interval = std::time::Duration::from_secs(self.config.interval.unwrap_or(0));
        let is_early = self.sooner.take().is_some_and(|sooner| sooner <= Instant::now()) && self.refilled.is_some_and(|at| at.elapsed() < interval);
        if !is_early || is_asked {
            self.budget = Budget::new(self.config.dropbox_read_bytes);
            self.inbox_budget = self.budget;
            self.refilled = Some(Instant::now());
        }
        self.last_pass = Some(Instant::now());
        self.library_used = self.library.generation();
        let mut result = self.on_pinned(|helper, writing| {
            if !writing && helper.link.is_some() {
                helper.inboxes.unreachable(helper.config.no_library());
            }
            helper.pass_on(writing)
        });
        if let Err(problem) = &result {
            // The pass ended before it reached them.
            self.inboxes.unreachable(problem);
        }
        if let (Ok(report), Some(problem)) = (&mut result, self.unkept.take()) {
            report.problems.push(problem);
        }
        result
    }

    /// Runs `body` with one library (`writing`: there is one) whatever's chosen on the page meanwhile
    /// (`Library::pinned`).
    fn on_pinned<T>(&mut self, body: impl FnOnce(&mut Self, bool) -> T) -> T {
        let pinned = match &self.link {
            Some(link) => {
                let (of, pinned) = link.pinned();
                // Before anything is read: what was allowed in one account says nothing of another.
                self.unkept = of.and_then(|of| self.inboxes.belong_to(&of).err());
                pinned
            }
            None => self.library.pinned(),
        };
        let writing = pinned.is_some();
        let library: Arc<dyn Store> = self.library.clone();
        self.store = pinned.unwrap_or_else(|| library.clone());
        let result = body(self, writing);
        self.store = library;
        result
    }

    /// A pass over only `folders` (the Inbox, which Dropbox said changed): each is listed, what's still unread
    /// downloaded while the budget passes over the Inbox share until the next full pass lasts, and its base layer
    /// published, as a full pass does with it. The Archive, the library's photos and thumbnails wait for the timed
    /// pass. The report has only `folders` and `problems`.
    pub fn pass_folders(&mut self, folders: &[String]) -> Report {
        if let Some(link) = &self.link {
            link.retry();
        }
        self.status.begin_inbox_pass(self.now());
        let mut report = Report::default();
        self.on_pinned(|helper, writing| {
            let mut budget = helper.inbox_budget;
            helper.index_folders(folders, writing, &mut budget, &mut report);
            helper.inbox_budget = budget;
        });
        report
    }

    /// Waits for what comes next: a full pass at `until` (or once the library changes), a pass over the Inbox once
    /// a change there has settled, or the helper stopping.
    pub fn wait(&self, until: Instant) -> Next {
        loop {
            if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                return Next::Stop;
            }
            let until = self.sooner.map_or(until, |sooner| sooner.min(until));
            if self.library_changed() || self.inboxes.is_asked() || Instant::now() >= until {
                return Next::Pass;
            }
            if let Some(folders) = self.inbox.as_ref().and_then(|inbox| inbox.due(self.library.generation())) {
                return Next::Folders(folders);
            }
            std::thread::sleep(until.saturating_duration_since(Instant::now()).min(std::time::Duration::from_millis(100)));
        }
    }

    /// Starts watching the Inbox (`inbox.rs`), when the library is in Dropbox and the watch is on. `log` gets a line
    /// as each folder's watch starts or stops.
    pub fn watch_inbox(&self, log: fn(&str)) {
        if let (Some(inbox), Some(link)) = (&self.inbox, &self.link) {
            inbox.start(link.clone(), self.library.clone(), self.status.clone(), self.stop.clone(), log);
        }
    }

    /// Whether the library changed since the last pass started (Dropbox connected or disconnected, or another folder
    /// chosen on the page): that pass wrote to the library it had, or to none, so the next shouldn't wait for the
    /// interval.
    pub fn library_changed(&self) -> bool {
        self.library.changed_since(self.library_used)
    }

    fn pass_on(&mut self, writing: bool) -> Result<Report, String> {
        let clock = self.clock();
        let mut report = Report::default();
        // With Dropbox not connected yet, the pass still reads the photos and makes thumbnails, and writes nothing.
        if writing {
            self.record_self()?;
            // The devices as they are now, for the page while the scan runs.
            if let Ok((mut others, whole)) = devices::read(self.store.as_ref()) {
                others.retain(|device| device.id != self.id);
                self.status.devices(self.seen(&others, None, clock()));
                if let Err(e) = self.find_inboxes(&others, whole) {
                    report.problems.push(e);
                }
                // What was published of a folder no longer read.
                for id in self.inboxes.outdated() {
                    let layer = format!("{}/{}", flock_format::browse_index::FOLDER, flock_format::browse_index::base_layer_id(&id));
                    if let Err(e) = self.store.remove(&layer).map_err(|e| e.to_string()).and_then(|_| self.inboxes.removed(&id)) {
                        report.problems.push(format!("{layer}: {e}"));
                    }
                }
                if let Err(e) = self.forget_dropped() {
                    report.problems.push(format!("thumbnails: {e}"));
                }
                if let Some(inbox) = &self.inbox {
                    inbox.set_targets(inbox::targets(&others, &self.indexed_folders(), clock()), self.library_used);
                }
            }
        }
        let pass = self.catalog.next_pass().map_err(|e| e.to_string())?;
        self.status.begin_pass(pass, clock());
        let roots = self.config.served();
        let pictures = self.thumbnails.is_some() || self.previews.is_some();
        // What the served folders want thumbnails and previews for, and whether that's all of them (so what no folder
        // holds any more is forgotten).
        let mut wanted: Vec<thumbs::Wanted> = Vec::new();
        let mut complete = true;
        let mut stopped = false;
        let published = match self.config.photos.clone() {
            Some(photos) => {
                self.status.begin_folder("Archive", Some(Folder::Archive));
                let scan = scan::scan(&photos, &self.catalog, pass, &self.status, &self.stop, false);
                report.files = scan.files.len();
                report.read = scan.read;
                report.reused = scan.reused;
                report.unreadable = scan.unreadable;
                report.in_flux = scan.in_flux;
                report.bytes_hashed = scan.bytes_hashed;
                report.complete = scan.complete;
                report.problems = scan.problems.clone();
                scan.settle(&self.catalog, pass);
                if pictures {
                    wanted = scan.wanted(Folder::Archive);
                }
                (complete, stopped) = (scan.complete, scan.stopped);
                if !stopped {
                    let problem = (!complete).then(|| match scan.problems.first() {
                        Some(problem) => format!("part of it couldn't be read: {problem}"),
                        None => "part of it couldn't be read".into(),
                    });
                    let _ = self.catalog.finish_pass(problem.as_deref());
                }
                if writing {
                    self.publish(scan, &mut report)
                } else {
                    report.note = Some(self.config.no_library().into());
                    Ok(())
                }
            }
            None => {
                report.complete = true;
                if !writing {
                    report.note = Some(self.config.no_library().into());
                }
                Ok(())
            }
        };
        // The Inbox on disk before the library: a photo sorted meanwhile is listed in both for a while, which a device
        // tells by its content, and never in neither.
        let mut inboxes_whole = true;
        if !stopped {
            let mut inbox_wanted = Vec::new();
            inboxes_whole = self.index_disk_inbox(writing, &mut inbox_wanted, &mut report);
            if pictures {
                wanted.extend(inbox_wanted);
            }
        }
        let folders = self.indexed_folders();
        let indexes_more = self.config.library_photos.is_some() || !folders.is_empty();
        let library_served = roots.get(Folder::Library).is_some();
        if indexes_more && !stopped && !self.stop.load(std::sync::atomic::Ordering::SeqCst) {
            // The page shows the Archive's counts again for its thumbnails.
            let archive_progress = self.status.progress_now();
            // One download budget for the pass: the library's photos first, then the other folders'.
            let mut budget = self.budget;
            if self.config.library_photos.is_some() {
                let mut library_wanted = (pictures && library_served).then(Vec::new);
                let library = self.index_library(pass, writing, &mut budget, library_wanted.as_mut());
                complete &= !library_served || library.0.complete;
                wanted.extend(library_wanted.unwrap_or_default());
                report.problems.extend(library.1);
                report.library = Some(library.0);
            }
            // Read through the library's cloud account: a library in a folder on disk has none, and nothing to report.
            let folders = if self.store.keeps_cloud_listing() { folders } else { Vec::new() };
            self.index_folders(&folders, writing, &mut budget, &mut report);
            self.budget = budget;
            self.cloud_reads.forget_unused(clock());
            self.status.restore_progress(archive_progress);
        } else {
            // The library's photos weren't read: what they want isn't known.
            complete &= !library_served;
        }
        complete &= inboxes_whole;
        // A pass that wrote nothing while a library was connected skips its thumbnails, for the pass that follows at
        // once to publish without waiting for them (it makes them).
        let superseded = !writing && self.library_changed();
        if let Some(thumbnails) = self.thumbnails.clone().filter(|_| !stopped && !superseded && !self.stop.load(std::sync::atomic::Ordering::SeqCst))
        {
            let made = self
                .inboxes
                .digests()
                .and_then(|elsewhere| thumbnails.make(&roots, &wanted, &elsewhere, complete, self.now(), &self.status, &self.stop));
            match made {
                Ok(made) => report.thumbnails = Some(made),
                Err(e) => report.problems.push(format!("thumbnails: {e}")),
            }
        }
        // Previews after the thumbnails, so the grid never waits for them; they give way to a pass over the Inbox, and
        // to the pass a library connected or chosen on the page wants.
        if let Some(previews) = self.previews.clone().filter(|_| !stopped && !superseded && !self.stop.load(std::sync::atomic::Ordering::SeqCst)) {
            let (inbox, library, used) = (self.inbox.clone(), self.library.clone(), self.library_used);
            let give_way = move || inbox.as_ref().is_some_and(|inbox| inbox.waiting()) || library.changed_since(used);
            match previews.make(&wanted, complete, self.now(), &self.status, &self.stop, previews::PHASE_BUDGET, &give_way) {
                Ok(made) => report.previews = Some(made),
                Err(e) => report.problems.push(format!("previews: {e}")),
            }
            self.status.previews(previews.summary().to_json(previews.mode));
        }
        // A failed publish is the pass's problem, and what it did with the library's photos still reaches the page.
        if let Err(e) = published {
            report.note = Some(format!("publishing failed: {e}"));
            report.problems.push(format!("publishing: {e}"));
        }
        Ok(report)
    }

    /// Publishes what a scan found: nothing unless it's complete and the Macs agree on an Archive it holds.
    fn publish(&mut self, scan: scan::Scan, report: &mut Report) -> Result<(), String> {
        let clock = self.clock();
        if !scan.complete {
            report.note = Some(
                if scan.stopped { "stopped part way: nothing published" } else { "the scan wasn't complete: nothing published this pass" }.into(),
            );
            return Ok(());
        }

        self.status.phase(Phase::Publishing);
        let others = devices::others(self.store.as_ref(), &self.id).map_err(|e| e.to_string())?;
        let digests: HashMap<&str, [u8; 32]> = scan.files.iter().map(|(f, _)| (f.path.as_str(), f.hashes.sha256)).collect();
        let on_a_mac = self.on_a_mac();
        let Some(photos) = &self.config.photos else { return Ok(()) };
        let archive = archive::resolve(photos, &others, &|path| digests.get(path).copied(), clock(), on_a_mac);
        self.status.devices(self.seen(&others, archive.as_ref(), clock()));
        let Some(archive) = archive else {
            report.note = Some(
                "no active Mac records an Archive this folder holds: waiting for one (open PhotoFlock on a Mac with this folder as its Archive)"
                    .into(),
            );
            return Ok(());
        };
        report.archive = Some(archive.archive_id.clone());

        let (rules, zone_name) = self.rules(clock())?;
        let paired = pairing::pair(None, &scan.files, &rules, &|_| None, self.on_a_mac());
        drop(scan);
        // The library's own list stays as it is: its pass writes it.
        let library_list = self.library_catalog.as_ref().and_then(|c| c.state(LIBRARY_ID_STATE).ok().flatten());
        let keep = |id: &str| library_list.as_deref() == Some(id);
        let (facts, base) = self.publish_root(&self.catalog, Role::Archive, &archive.archive_id, None, &zone_name, &paired, Some(&keep), &others)?;
        report.facts = facts;
        self.status.lease(Some(match &base {
            Outcome::Held(by) => format!("held by {by}: the base layer waits"),
            _ => "taken for the write, then given back".into(),
        }));
        report.base = Some(base);
        Ok(())
    }

    /// Publishes one root's digest list (`facts/<helper>/digests/<id>/`, keeping the other lists `keep` accepts; none
    /// without `keep`, for a folder no Mac pairs a list with) and its browse index's base layer (`index/<id>.base/`),
    /// with `catalog` keeping their shrink watches.
    #[allow(clippy::too_many_arguments)]
    fn publish_root(
        &self,
        catalog: &Catalog,
        role: Role,
        id: &str,
        folder: Option<&str>,
        zone_name: &str,
        paired: &pairing::Paired,
        keep: Option<&dyn Fn(&str) -> bool>,
        others: &[Envelope],
    ) -> Result<(Option<Outcome>, Outcome), String> {
        let clock = self.clock();
        let facts = keep
            .map(|keep| publish::publish_facts(self.store.as_ref(), catalog, &self.id, id, &paired.records, keep, clock()))
            .transpose()
            .map_err(|e| format!("facts: {e}"))?;
        let active = |device: &str| others.iter().any(|d| d.id == device && is_active(seen_at(d), clock()));
        let base = publish::publish_base(
            self.store.clone(),
            catalog,
            clock.clone(),
            &publish::Writers { active: &active },
            &self.id,
            &self.config.name,
            role,
            id,
            folder,
            zone_name,
            &paired.rows,
        )
        .map_err(|e| format!("browse index: {e}"))?;
        Ok((facts, base))
    }

    /// Reads the library's own photos (`Config::library_photos`) and, when the helper writes to the library and the read was
    /// complete, publishes their digest list (`facts/<helper>/digests/<library-id>/`) and the library's base layer
    /// (`index/<library-id>.base/`), paired with the cloud's listing (`pairing::pair`). Returns what it did and
    /// the problems it met. Nothing here stops the pass: the Archive's work stands whatever happens to the library's.
    fn index_library(
        &mut self,
        pass: i64,
        writing: bool,
        budget: &mut Budget,
        wanted: Option<&mut Vec<thumbs::Wanted>>,
    ) -> (LibraryReport, Vec<String>) {
        let result = self.read_and_publish_library(pass, writing, budget, wanted);
        // Through the library, unless stopped: whole, or why not. A mirror of Dropbox serves only what this pass
        // paired, so it's whole once the pairing is kept (it read some of the mirror, or published the layer).
        if let Some(catalog) = self.library_catalog.as_ref().filter(|_| !self.stop.load(std::sync::atomic::Ordering::SeqCst)) {
            let report = &result.0;
            let whole = report.complete && (!self.config.uses_dropbox() || report.mirrored > 0 || report.base.is_some());
            let problem = (!whole).then(|| report.note.clone().unwrap_or_else(|| "it couldn't be read through".into()));
            let _ = catalog.finish_pass(problem.as_deref());
        }
        // Published nothing: a drop seen before is watched afresh when publishing resumes.
        if result.0.facts.is_none() {
            let catalog = self.library_catalog.as_ref();
            if let Some((catalog, id)) = catalog.and_then(|c| Some((c, c.state(LIBRARY_ID_STATE).ok().flatten()?))) {
                publish::forget_shrink_watches(catalog, &id);
            }
        }
        result
    }

    /// `wanted`, when given, gets the photos read for their thumbnails and previews (the library's served).
    fn read_and_publish_library(
        &mut self,
        pass: i64,
        writing: bool,
        budget: &mut Budget,
        wanted: Option<&mut Vec<thumbs::Wanted>>,
    ) -> (LibraryReport, Vec<String>) {
        let clock = self.clock();
        let mut report = LibraryReport::default();
        let (Some(root), Some(catalog)) = (self.config.library_photos.clone(), self.library_catalog.as_ref()) else { return (report, vec![]) };
        self.status.begin_folder("Library", Some(Folder::Library));
        let scan = scan::scan(&root, catalog, pass, &self.status, &self.stop, false);
        let mut problems: Vec<String> = scan.problems.iter().map(|p| format!("library photos: {p}")).collect();
        report.files = scan.files.len();
        report.read = scan.read;
        report.complete = scan.complete;
        scan.settle(catalog, pass);
        if let Some(wanted) = wanted {
            wanted.extend(scan.wanted(Folder::Library));
        }
        let note = |report: &mut LibraryReport, note: String| report.note = Some(note);
        // Not connected (or disconnected): nothing is paired with Dropbox's listing, so nothing of the mirror is served as
        // the library's. Nor is anything of a folder's library, where pairs an earlier Dropbox one left would say it's
        // still that.
        if !writing || !self.config.uses_dropbox() {
            if let Err(e) = catalog.set_cloud_stamps(&[], pass) {
                problems.push(format!("the library catalog: {e}"));
            }
        }
        if !writing {
            note(&mut report, self.config.no_library().into());
            return (report, problems);
        }
        if !scan.complete {
            note(
                &mut report,
                if scan.stopped { "stopped part way: nothing published" } else { "the read wasn't complete: nothing published" }.into(),
            );
            return (report, problems);
        }
        self.status.phase(Phase::Publishing);
        let id = match library::library_id(self.store.as_ref()) {
            Ok(id) => id,
            Err(e) => {
                note(&mut report, e);
                return (report, problems);
            }
        };
        let _ = catalog.set_state(LIBRARY_ID_STATE, Some(&id));
        report.id = Some(id.clone());
        let outcome = (|| -> Result<(), String> {
            let cloud = self.store.cloud_files(CloudFolder::Library).map_err(|e| format!("the library's listing: {e}"))?;
            let (rules, zone_name) = self.rules(clock())?;
            let (paired, downloaded) = self.pair_and_download(cloud.as_deref(), &scan.files, &rules, CloudFolder::Library, "Library", budget);
            // What the API serves of the mirror: only what this pairing found is the library's, at the cloud's times.
            if cloud.is_some() {
                let stamps: Vec<(String, [u8; 32], i64)> = paired
                    .rows
                    .iter()
                    .filter_map(|row| {
                        let sha256 = flock_format::hashes::unhex(row.sha256.as_deref()?)?.try_into().ok()?;
                        Some((row.path.clone(), sha256, row.modified))
                    })
                    .collect();
                catalog.set_cloud_stamps(&stamps, pass).map_err(|e| format!("the library catalog: {e}"))?;
            }
            drop(scan);
            self.status.phase(Phase::Publishing);
            problems.extend(downloaded.as_ref().map(|d| d.problems.clone()).unwrap_or_default());
            report.downloaded = downloaded;
            report.mirrored = paired.read;
            report.from_dropbox = paired.from_cloud;
            report.not_read = paired.not_read();
            report.note = paired.note(&root.display().to_string());
            self.stopped()?;
            let others = devices::others(self.store.as_ref(), &self.id).map_err(|e| e.to_string())?;
            let (facts, base) = self.publish_root(catalog, Role::Library, &id, None, &zone_name, &paired, Some(&|_| true), &others)?;
            report.facts = facts;
            report.base = Some(base);
            Ok(())
        })();
        if let Err(e) = outcome {
            // The mirror's note (another folder?) stays: it's often why.
            report.note = Some(match report.note.take() {
                Some(before) => format!("{e} ({before})"),
                None => e,
            });
        }
        (report, problems)
    }

    /// Asked to stop: nothing more is published.
    fn stopped(&self) -> Result<(), String> {
        match self.stop.load(std::sync::atomic::Ordering::SeqCst) {
            true => Err("stopped part way: nothing published".into()),
            false => Ok(()),
        }
    }

    /// Pairs a folder's listing with what was read of its copy on the NAS and through the cloud
    /// ([`pairing::pair`]), downloads what's still wanted while the pass's budget lasts, and pairs again with that.
    fn pair_and_download(
        &self,
        cloud: Option<&[CloudFile]>,
        read: &[(catalog::Known, flock_format::media_kind::MediaKind)],
        rules: &RowRules,
        folder: CloudFolder,
        name: &str,
        budget: &mut Budget,
    ) -> (pairing::Paired, Option<Fetched>) {
        let clock = self.clock();
        let from_cloud = |hash: &str| self.cloud_reads.get(hash, clock());
        let paired = pairing::pair(cloud, read, rules, &from_cloud, self.on_a_mac());
        if paired.wanted.is_empty() {
            return (paired, None);
        }
        let scratch = self.config.data.join("download.tmp");
        // Made while its bytes are here. The cloud is asked for those of photos read before, and makes none of a video.
        let thumbnail = |file: &CloudFile, scratch: &std::path::Path, hashes: &ContentHashes, facts: &flock_media::MediaFacts| {
            let (Some(thumbnails), Some(kind)) = (&self.thumbnails, kind_of_path(&file.path)) else { return };
            let Some((size, modified_ns)) = photos::open(scratch).ok().and_then(|f| photos::stamp(&f)) else { return };
            let wanted = thumbs::Wanted {
                folder: Folder::Inbox,
                path: file.path.clone(),
                sha256: hashes.sha256,
                kind,
                size,
                modified_ns,
                orientation: facts.orientation.unwrap_or(1),
                orientation_known: facts.orientation.is_some(),
                width: facts.width,
                height: facts.height,
            };
            let _ = thumbnails.make_downloaded(scratch, &wanted, clock(), &self.stop);
        };
        let is_allowed = || !matches!(folder, CloudFolder::Other(folder) if !self.inboxes.is_allowed(folder));
        let served = matches!(folder, CloudFolder::Other(folder) if self.inboxes.in_cloud(folder).is_some());
        let fetched = cloud_reads::fetch(
            self.store.as_ref(),
            folder,
            name,
            &paired.wanted,
            &self.cloud_reads,
            &scratch,
            budget,
            clock(),
            &self.status,
            &self.stop,
            &is_allowed,
            served.then_some(&thumbnail as cloud_reads::Downloaded),
        );
        let paired = if fetched.read > 0 { pairing::pair(cloud, read, rules, &from_cloud, self.on_a_mac()) } else { paired };
        (paired, Some(fetched))
    }

    /// The cloud folders indexed: those named (`PHOTOFLOCK_OTHER_FOLDERS`), and the Inboxes served from the cloud.
    fn indexed_folders(&self) -> Vec<String> {
        let mut folders = self.config.other_folders.clone();
        for inbox in self.inboxes.cloud_folders() {
            if !folders.iter().any(|f| flock_format::paths::file_key(f) == flock_format::paths::file_key(&inbox)) {
                folders.push(inbox);
            }
        }
        folders
    }

    /// Forgets the thumbnails of photos only Inboxes no longer read had.
    fn forget_dropped(&self) -> rusqlite::Result<()> {
        let mut dropped = self.inboxes.take_dropped();
        let Some(thumbnails) = self.thumbnails.as_ref().filter(|_| !dropped.is_empty()) else { return Ok(()) };
        let mut kept = self.inboxes.digests()?;
        for catalog in std::iter::once(&self.catalog).chain(&self.library_catalog) {
            kept.extend(catalog.digests()?);
        }
        dropped.retain(|sha256| !kept.contains(sha256));
        thumbnails.forget(&dropped)
    }

    /// Works out which Inboxes there are from the device files (`inboxes::found`), and serves those.
    /// Not `whole` (a file couldn't be read), those known before stay as well.
    fn find_inboxes(&self, others: &[Envelope], whole: bool) -> Result<(), String> {
        if self.config.inbox == inboxes::InboxSetting::Off {
            return self.inboxes.set(vec![]);
        }
        let disk = self.inboxes.on_disk();
        let digest = |path: &str| Some(crate::db::lock(&disk.as_ref()?.catalog).previous(path).ok()??.hashes.sha256);
        let library = self.store.cloud_library_folder();
        let mut found = inboxes::found(
            others,
            &inboxes::Circumstances {
                helper: &self.id,
                disk: self.inboxes.disk.as_deref(),
                digest: &digest,
                library: library.as_deref(),
                allowed: &|folder| self.inboxes.is_allowed(folder),
                before: disk.as_ref().and_then(|disk| disk.inbox.place.clone()),
                now: self.now(),
            },
        );
        if !whole {
            let known: Vec<inboxes::Inbox> = self.inboxes.all().iter().map(|served| served.inbox.clone()).collect();
            found.extend(
                known.into_iter().filter(|known| known.at != inboxes::At::Disk && !found.iter().any(|f| f.id == known.id)).collect::<Vec<_>>(),
            );
        }
        self.inboxes.set(found)
    }

    /// Reads the Inbox on this machine's disks, when there is one, into its catalog and its photos' base layer.
    /// `wanted` gets its photos for their thumbnails and previews. Whether what it wants is all known.
    fn index_disk_inbox(&mut self, writing: bool, wanted: &mut Vec<thumbs::Wanted>, report: &mut Report) -> bool {
        let Some(root) = self.config.inbox_folder().map(std::path::Path::to_path_buf) else { return true };
        // With no library yet there are no device files to find it from: it's served all the same.
        if self.inboxes.on_disk().is_none() {
            if let Err(e) = self.find_inboxes(&[], true) {
                report.problems.push(e);
            }
        }
        let Some(served) = self.inboxes.on_disk() else { return false };
        let id = served.inbox.id.clone();
        let mut folder = FolderReport { folder: root.display().to_string(), ..Default::default() };
        let read = (|| -> Result<bool, String> {
            let catalog = self.inboxes.catalog(&id)?;
            if let Err(problem) = self.config.check_inbox() {
                let _ = catalog.finish_pass(Some(&problem));
                return Err(problem);
            }
            self.status.begin_folder("Inbox", Some(Folder::Inbox));
            let pass = catalog.next_pass().map_err(|e| e.to_string())?;
            let scan = scan::scan(&root, &catalog, pass, &self.status, &self.stop, true);
            report.problems.extend(scan.problems.iter().map(|p| format!("Inbox: {p}")));
            scan.settle(&catalog, pass);
            wanted.extend(scan.wanted(Folder::Inbox));
            if scan.stopped {
                return Ok(false);
            }
            let problem = (!scan.complete).then(|| match scan.problems.first() {
                Some(problem) => format!("part of it couldn't be read: {problem}"),
                None => "part of it couldn't be read".into(),
            });
            let _ = catalog.finish_pass(problem.as_deref());
            (folder.listed, folder.indexed) = (scan.files.len(), scan.files.len());
            if writing && scan.complete && self.inboxes.publishing(&id, None)? {
                self.status.phase(Phase::Publishing);
                let (rules, zone_name) = self.rules(self.now())?;
                let paired = pairing::pair(None, &scan.files, &rules, &|_| None, false);
                let others = devices::others(self.store.as_ref(), &self.id).map_err(|e| e.to_string())?;
                // No folder of the cloud account: a reader finds it by the ID the server gives its Inbox.
                let (_, base) = self.publish_root(&catalog, Role::Folder, &id, None, &zone_name, &paired, None, &others)?;
                folder.base = Some(base);
            }
            Ok(scan.complete)
        })();
        let whole = read.unwrap_or_else(|problem| {
            folder.note = Some(problem);
            false
        });
        report.folders.push(folder);
        whole
    }

    /// Lists in the served Inbox at the cloud's `folder` what was read of the photos there (`listing`), and gets their
    /// thumbnails from the cloud. How many photos left it since.
    fn fill_inbox(&self, folder: &str, listing: &[CloudFile]) -> Result<usize, String> {
        let Some(served) = self.inboxes.in_cloud(folder) else { return Ok(0) };
        let catalog = self.inboxes.catalog(&served.inbox.id)?;
        // An Inbox inside this one lists its own.
        let inside = self.inboxes.inside(folder);
        let others = |path: &str| {
            let key = flock_format::paths::file_key(path);
            inside.iter().any(|inner| key.strip_prefix(inner.as_str()).is_some_and(|rest| rest.starts_with('/')))
        };
        let now = self.now();
        let mut listed: Vec<(String, ContentHashes)> = Vec::new();
        // None when it stopped being allowed meanwhile: nothing is kept then.
        let fill = |listed: &mut Vec<(String, ContentHashes)>| -> rusqlite::Result<Option<usize>> {
            let before = catalog.digests()?;
            let pass = catalog.next_pass()?;
            let (mut changed, mut unread) = (false, 0);
            catalog.begin()?;
            for file in listing.iter().filter(|file| pairing::media(&file.path).is_some() && !others(&file.path)) {
                let read = file.content_hash.as_ref().and_then(|hash| self.cloud_reads.get(hash, now));
                let (Some(read), Some(size), Some(modified)) = (read, file.size, file.modified) else {
                    unread += 1;
                    continue;
                };
                let known = catalog::Known {
                    path: file.path.clone(),
                    size,
                    modified_ns: modified.saturating_mul(1_000_000_000),
                    inode: 0,
                    sidecar: String::new(),
                    hashes: read.hashes,
                    facts: read.facts,
                };
                listed.push((known.path.clone(), known.hashes));
                let same = catalog
                    .current(&known.path, known.size, known.modified_ns, 0, "")?
                    .is_some_and(|before| before.hashes == known.hashes && before.facts.to_json() == known.facts.to_json());
                if same {
                    catalog.touch(&known.path, pass)?;
                } else {
                    catalog.record(&known, pass)?;
                    changed = true;
                }
            }
            changed |= catalog.forget_unseen(pass)? > 0;
            if changed {
                catalog.set_state("generation", Some(&pass.to_string()))?;
            }
            inboxes::set_unread(&catalog, unread)?;
            catalog.finish_pass(None)?;
            // Taken back after this, it's emptied after this.
            if self.inboxes.in_cloud(folder).is_none() {
                return Ok(None);
            }
            catalog.commit()?;
            let here: std::collections::HashSet<[u8; 32]> = listed.iter().map(|(_, hashes)| hashes.sha256).collect();
            Ok(Some(before.iter().filter(|sha256| !here.contains(*sha256)).count()))
        };
        let Some(left) = fill(&mut listed).map_err(|e| format!("inbox catalog: {e}"))? else { return Ok(0) };
        if let Some(thumbnails) = &self.thumbnails {
            self.cloud_thumbnails(thumbnails, folder, &listed)?;
        }
        Ok(left)
    }

    /// Asks the cloud for the thumbnails `photos` (each a path in `folder`, and its SHA-256) lack: far smaller than the
    /// photos, which are never downloaded for this.
    fn cloud_thumbnails(&self, thumbnails: &thumbs::Thumbnails, folder: &str, photos: &[(String, ContentHashes)]) -> Result<(), String> {
        let digests: Vec<[u8; 32]> = photos.iter().map(|(_, hashes)| hashes.sha256).collect();
        let mut lacking = thumbnails.lacking(&digests, self.now()).map_err(|e| format!("thumbnails: {e}"))?;
        // Copies of one photo once.
        let asked: Vec<&(String, ContentHashes)> = photos.iter().filter(|(_, hashes)| lacking.remove(&hashes.sha256)).collect();
        for batch in asked.chunks(CLOUD_THUMBNAILS_AT_ONCE) {
            if self.stop.load(std::sync::atomic::Ordering::SeqCst) || self.inboxes.in_cloud(folder).is_none() {
                return Ok(());
            }
            let paths: Vec<&str> = batch.iter().map(|(path, _)| path.as_str()).collect();
            let made = self.store.cloud_pictures(CloudFolder::Other(folder), &paths).map_err(|e| format!("thumbnails from the cloud: {e}"))?;
            for ((_, hashes), picture) in batch.iter().zip(made) {
                // Not this time: asked again by the next pass.
                let Ok(picture) = picture else { continue };
                // Of the content read, or of nothing: one of a photo that changed since is never kept under this digest.
                let hash = flock_format::hashes::hex(&hashes.dropbox);
                let same = picture.as_ref().is_none_or(|picture| picture.content_hash.as_deref() == Some(hash.as_str()));
                if same {
                    let jpeg = picture.as_ref().map(|picture| picture.jpeg.as_slice());
                    thumbnails.keep_cloud(&hashes.sha256, jpeg, self.now()).map_err(|e| format!("thumbnails: {e}"))?;
                }
            }
        }
        Ok(())
    }

    /// Indexes each of `folders` ([`index_folder`](Self::index_folder)) into `report`, until asked to stop.
    fn index_folders(&mut self, folders: &[String], writing: bool, budget: &mut Budget, report: &mut Report) {
        for folder in folders {
            if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            if !self.inboxes.is_allowed(folder) {
                continue;
            }
            let (folder, problems) = self.index_folder(folder, writing, budget);
            report.problems.extend(problems);
            report.folders.push(folder);
        }
    }

    /// Indexes another folder of the library's cloud account (`Config::other_folders`, such as `/Camera Uploads`),
    /// read entirely through the cloud, into its own base layer (`index/folder-<hash>.base/`,
    /// `browse_index::folder_layer_id`). Every row comes from bytes the cloud holds; a photo not downloaded yet has
    /// none and is dated by the phone, as before. Returns what it did and the problems it met.
    fn index_folder(&mut self, folder: &str, writing: bool, budget: &mut Budget) -> (FolderReport, Vec<String>) {
        let clock = self.clock();
        // An Inbox's own ID, which is this folder's as the Macs spell it.
        let served = self.inboxes.in_cloud(folder).map(|served| served.inbox.id.clone());
        let id = served.unwrap_or_else(|| flock_format::browse_index::folder_layer_id(folder));
        let mut left = 0;
        let mut report = FolderReport { folder: folder.to_string(), ..Default::default() };
        let mut problems = Vec::new();
        let outcome = (|| -> Result<(), String> {
            if !writing {
                return Err(self.config.no_library().into());
            }
            let listed_at = Instant::now();
            let listing = self.store.cloud_files(CloudFolder::Other(folder)).map_err(|e| format!("its listing: {e}"))?;
            let Some(listing) = listing else {
                // Gone, not out of reach: nothing of it is listed any more.
                left = self.fill_inbox(folder, &[])?;
                return Err("not in the library's cloud storage".into());
            };
            // The Inbox's changes seen before this listing are in it.
            if let Some(inbox) = &self.inbox {
                inbox.covered(folder, listed_at);
            }
            let (rules, zone_name) = self.rules(clock())?;
            self.status.begin_folder(folder, self.inboxes.in_cloud(folder).map(|_| Folder::Inbox));
            // What's been read is served before the rest downloads, which can take hours.
            match self.fill_inbox(folder, &listing) {
                Ok(gone) => left = gone,
                Err(e) => problems.push(format!("{folder}: {e}")),
            }
            let (paired, downloaded) = self.pair_and_download(Some(&listing), &[], &rules, CloudFolder::Other(folder), folder, budget);
            problems.extend(downloaded.as_ref().map(|d| d.problems.clone()).unwrap_or_default());
            if downloaded.as_ref().is_some_and(|d| d.read > 0) {
                if let Err(e) = self.fill_inbox(folder, &listing) {
                    problems.push(format!("{folder}: {e}"));
                }
            }
            report.downloaded = downloaded;
            report.listed = paired.listed;
            report.indexed = paired.from_cloud;
            self.stopped()?;
            self.status.phase(Phase::Publishing);
            let others = devices::others(self.store.as_ref(), &self.id).map_err(|e| e.to_string())?;
            if !self.inboxes.publishing(&id, Some(folder))? {
                return Err("not allowed any more: nothing published".into());
            }
            let (_, base) = self.publish_root(&self.catalog, Role::Folder, &id, Some(folder), &zone_name, &paired, None, &others)?;
            report.base = Some(base);
            Ok(())
        })();
        if let Err(e) = outcome {
            // Not read through: said with the Inbox, whose photos stay listed as they were.
            if let Some(served) = self.inboxes.in_cloud(folder).filter(|_| self.stopped().is_ok() && report.listed == 0) {
                self.inboxes.problem(&served.inbox.id, &e);
            }
            report.note = Some(e);
            publish::forget_shrink_watches(&self.catalog, &id);
        }
        if left > 0 && self.config.library_photos.is_some() {
            // Time for a Mac to finish sorting, and for the library's mirror to get the photos.
            let soon = Instant::now() + LIBRARY_AFTER_INBOX;
            let earliest = self.last_pass.map_or(soon, |last| soon.max(last + LEAST_BETWEEN_PASSES));
            self.sooner.get_or_insert(earliest);
        }
        (report, problems)
    }
}
