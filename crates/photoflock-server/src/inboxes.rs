//! The Inboxes the helper serves: the folders new photos arrive in (the apps also call one Unsorted), before a Mac
//! sorts them into the library. Which there are comes from the Macs, which record where their Inbox is in their device
//! files (`folders.unsorted`), and from one setting (`PHOTOFLOCK_INBOX`) for a folder on this machine's disks, which no
//! device file can place here.
//!
//! **Several.** Macs can have different Inboxes: each is served on its own, under an ID that stays the same, so no
//! photo is hidden because another Mac's folder was taken for the only one.
//!
//! **Allowed.** A device file is written by whoever can write in the library's folder, which may be shared, while the
//! helper's Dropbox access may be to the whole account. So a folder a device file names is read and served only when the
//! person who runs the helper named it (`PHOTOFLOCK_OTHER_FOLDERS`, Camera Uploads unless set) or allowed it on the
//! status page. Any other is listed as waiting for that ([`At::Asking`]), and nothing in it is read.
//!
//! **Where.** One in the library's Dropbox account is read through Dropbox.
//! One the helper has on disk is read there, also when it's the synced copy of one in Dropbox (told by the samples a Mac
//! records with it). One it can't reach is still listed, saying why ([`At::Nowhere`]), so a device shows that rather
//! than an Inbox with nothing in it.
//!
//! Each has a catalog in `/data/inboxes/<id>.sqlite`, filled by passes and read by the API, as the Archive's is. The
//! list itself is kept in `/data/inboxes.json`, so a helper started again serves what it did before its first pass
//! reads the device files.

use crate::catalog::Catalog;
use flock_format::browse_index::{folder_layer_id, normal_folder};
use flock_format::envelope::Envelope;
use flock_format::hashes::sha256_hex;
use flock_format::json::{Json, ObjectBuilder};
use flock_format::library::{enough_match, folder_samples, is_active, seen_at, RecordedPlace, INBOX_ROLE};
use flock_format::paths::file_key;
use flock_protocol::messages::InboxPlace;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// The provider name the Macs record for Dropbox.
const DROPBOX: &str = "Dropbox";
/// Why an Inbox no one has allowed isn't read.
const ASKING: &str = "allow this folder on the server's status page first, since a Mac named it and not you";
/// Catalog state: photos there no pass has read yet, so the listing doesn't have them.
const UNREAD_STATE: &str = "unread";
const LIST_FILE: &str = "inboxes.json";

/// `PHOTOFLOCK_INBOX`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboxSetting {
    /// The Macs' Inboxes, where the helper reaches them.
    Auto,
    /// Those, and this folder on the helper's own disks.
    At(PathBuf),
    /// None is served.
    Off,
}

/// Where the helper reads an Inbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum At {
    /// The folder on its own disks that `PHOTOFLOCK_INBOX` names.
    Disk,
    /// A folder of the library's cloud account, from its top (`/Camera Uploads`).
    Cloud(String),
    /// A folder of that account the person who runs the helper hasn't allowed: not read.
    Asking(String),
    /// Nowhere it can reach: why not.
    Nowhere(String),
}

/// An Inbox, as a pass found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inbox {
    pub id: String,
    /// Where the Macs say it is, when it's in a cloud account.
    pub place: Option<InboxPlace>,
    pub at: At,
}

/// Whether two records are of one folder, as the cloud compares names.
fn same_place(a: &InboxPlace, b: &InboxPlace) -> bool {
    a.provider == b.provider && same_folder(&a.path, &b.path)
}

pub fn same_folder(a: &str, b: &str) -> bool {
    file_key(&normal_folder(a)) == file_key(&normal_folder(b))
}

impl Inbox {
    fn cloud(provider: &str, path: &str, at: At) -> Inbox {
        let path = path.trim_matches('/').to_string();
        // Dropbox's is its folder layer's ID, which is where its photos' dates are.
        let id = if provider == DROPBOX { folder_layer_id(&path) } else { id_of(&format!("{provider}:{}", file_key(&path))) };
        Inbox { id, place: Some(InboxPlace { provider: provider.into(), path }), at }
    }

    fn to_json(&self) -> Json {
        let (at, detail) = match &self.at {
            At::Disk => ("disk", None),
            At::Cloud(folder) => ("cloud", Some(folder.as_str())),
            At::Asking(folder) => ("asking", Some(folder.as_str())),
            At::Nowhere(why) => ("nowhere", Some(why.as_str())),
        };
        ObjectBuilder::new()
            .set("id", self.id.as_str())
            .set("at", at)
            .maybe("detail", detail)
            .maybe("provider", self.place.as_ref().map(|p| p.provider.as_str()))
            .maybe("path", self.place.as_ref().map(|p| p.path.as_str()))
            .build()
    }

    pub fn from_json(json: &Json) -> Option<Inbox> {
        let text = |key: &str| json.get(key).and_then(Json::as_str).map(String::from);
        let at = match text("at")?.as_str() {
            "disk" => At::Disk,
            "cloud" => At::Cloud(text("detail")?),
            "asking" => At::Asking(text("detail")?),
            _ => At::Nowhere(text("detail")?),
        };
        // It names a file: only an ID this module made.
        let id = text("id").filter(|id| is_id(id))?;
        Some(Inbox { id, place: text("provider").zip(text("path")).map(|(provider, path)| InboxPlace { provider, path }), at })
    }
}

/// An ID for a folder that isn't in the library's cloud account, shaped as a folder layer's (`folder-` and 16 digits).
fn id_of(text: &str) -> String {
    format!("folder-{}", &sha256_hex(text.as_bytes())[..16])
}

fn is_id(id: &str) -> bool {
    id.strip_prefix("folder-").is_some_and(|rest| rest.len() == 16 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether one cloud folder is the other, or holds it, as the cloud compares names. "" holds every folder.
fn overlap(a: &str, b: &str) -> bool {
    let key = |path: &str| file_key(path.trim_matches('/'));
    let (a, b) = (key(a), key(b));
    let holds = |outer: &str, inner: &str| outer.is_empty() || inner == outer || inner.strip_prefix(outer).is_some_and(|rest| rest.starts_with('/'));
    holds(&a, &b) || holds(&b, &a)
}

/// What a pass knows when it works out which Inboxes there are.
pub struct Circumstances<'a> {
    pub helper: &'a str,
    /// The folder `PHOTOFLOCK_INBOX` names.
    pub disk: Option<&'a Path>,
    /// What the helper read of a file there last (its SHA-256), for telling which recorded folder it is.
    pub digest: &'a dyn Fn(&str) -> Option<[u8; 32]>,
    /// The library's folder in the cloud account; nil when the library is a folder on disk.
    pub library: Option<&'a str>,
    /// Whether the person who runs the helper lets it read this folder of the account.
    pub allowed: &'a dyn Fn(&str) -> bool,
    /// What the disk's Inbox was found to be before: photos leave an Inbox, and the samples a Mac recorded with them.
    pub before: Option<InboxPlace>,
    pub now: i64,
}

/// The Inboxes to serve, from the other devices' files: the disk's first, then the Macs' by where they are.
pub fn found(devices: &[Envelope], around: &Circumstances) -> Vec<Inbox> {
    // Macs only: another helper has none of its own.
    let macs: Vec<(&Envelope, RecordedPlace)> = devices
        .iter()
        .filter(|device| is_active(seen_at(device), around.now) && device.value.get("helper").is_none())
        .filter_map(|device| Some((device, RecordedPlace::from_device(device, INBOX_ROLE)?)))
        .collect();
    let mut inboxes = Vec::new();
    if let Some(root) = around.disk {
        // The synced copy of one in a cloud account, when most of what a Mac sampled there is here.
        let is_here = |device: &Envelope| {
            let samples = folder_samples(device, INBOX_ROLE);
            !samples.is_empty() && enough_match(samples.iter().filter(|s| crate::archive::found(root, s, around.digest)).count(), samples.len())
        };
        let cloud = |place: &RecordedPlace| {
            let provider = place.provider.clone().filter(|_| place.kind == "cloud")?;
            Some(InboxPlace { provider, path: place.path.trim_matches('/').to_string() })
        };
        // The lowest device ID's, so every pass says the same.
        let sampled = macs.iter().filter(|(device, _)| is_here(device)).min_by(|a, b| a.0.id.cmp(&b.0.id)).and_then(|(_, place)| cloud(place));
        // As before, for as long as a Mac still records an Inbox there.
        let kept = around.before.clone().filter(|before| macs.iter().any(|(_, place)| cloud(place).is_some_and(|p| same_place(&p, before))));
        inboxes.push(Inbox { id: id_of(&format!("disk:{}", around.helper)), place: sampled.or(kept), at: At::Disk });
    }
    let on_disk = inboxes.first().and_then(|inbox| inbox.place.clone());
    // By the folder rather than the ID, which two spellings of one name don't share. The first spelling in order counts,
    // so every pass says the same.
    let mut others: BTreeMap<String, Inbox> = BTreeMap::new();
    for (_, place) in &macs {
        let inbox = match (place.kind.as_str(), place.provider.as_deref()) {
            ("cloud", Some(DROPBOX)) => {
                // The account's top, or a path no folder has, is nobody's Inbox.
                let Some(folder) = place.dropbox_path() else { continue };
                match around.library {
                    // Its photos are the library's own, or the library is in it: not a folder beside the library.
                    Some(library) if overlap(library, &folder) => continue,
                    Some(_) if (around.allowed)(&folder) => Inbox::cloud(DROPBOX, &folder, At::Cloud(normal_folder(&folder))),
                    Some(_) => Inbox::cloud(DROPBOX, &folder, At::Asking(normal_folder(&folder))),
                    None => {
                        let why = "it's in Dropbox, and this server's library isn't: name its synced copy on this machine with PHOTOFLOCK_INBOX";
                        Inbox::cloud(DROPBOX, &folder, At::Nowhere(why.into()))
                    }
                }
            }
            ("cloud", Some(provider)) => {
                let why = format!("it's in {provider}, which this server can't read");
                Inbox::cloud(provider, &place.path, At::Nowhere(why))
            }
            // With a folder named, that's taken to be it.
            ("network", _) if around.disk.is_none() => {
                let why = "it's on a network share: if that's one of this machine's folders, name it with PHOTOFLOCK_INBOX";
                Inbox { id: id_of(&format!("network:{}", file_key(&place.path))), place: None, at: At::Nowhere(why.into()) }
            }
            _ => continue,
        };
        if inbox.place.as_ref().zip(on_disk.as_ref()).is_some_and(|(a, b)| same_place(a, b)) {
            continue;
        }
        let key = inbox.place.as_ref().map_or(inbox.id.clone(), |place| format!("{}:{}", place.provider, file_key(&place.path)));
        let spelled = |inbox: &Inbox| inbox.place.as_ref().map(|place| place.path.clone());
        match others.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(inbox);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) if spelled(&inbox) < spelled(entry.get()) => {
                entry.insert(inbox);
            }
            _ => {}
        }
    }
    inboxes.extend(others.into_values());
    inboxes
}

/// An Inbox being served, with its catalog opened for reading.
pub struct ServedInbox {
    pub inbox: Inbox,
    pub catalog: Mutex<Catalog>,
}

impl ServedInbox {
    pub fn unread(&self) -> i64 {
        unread(&crate::db::lock(&self.catalog))
    }
}

fn unread(catalog: &Catalog) -> i64 {
    catalog.state(UNREAD_STATE).ok().flatten().and_then(|n| n.parse().ok()).unwrap_or(0)
}

pub fn set_unread(catalog: &Catalog, unread: usize) -> rusqlite::Result<()> {
    catalog.set_state(UNREAD_STATE, (unread > 0).then(|| unread.to_string()).as_deref())
}

/// The Inboxes served now: a pass sets them, the API reads them.
pub struct Inboxes {
    data: PathBuf,
    /// The folder `PHOTOFLOCK_INBOX` names.
    pub disk: Option<PathBuf>,
    /// The cloud folders the configuration names: allowed without asking.
    named: Vec<String>,
    kept: Mutex<Kept>,
    served: RwLock<Vec<Arc<ServedInbox>>>,
    /// The person allowed a folder, or took that back, since the last pass.
    asked: AtomicBool,
}

/// What `inboxes.json` keeps.
#[derive(Clone, Default, PartialEq)]
struct Kept {
    /// The cloud account and the library in it that all of this is of (`Inboxes::belong_to`).
    of: Option<String>,
    /// The folders allowed on the status page.
    allowed: Vec<String>,
    /// The IDs of those no longer allowed, whose base layers are still to be removed from the library.
    withdrawn: Vec<String>,
    inboxes: Vec<Inbox>,
}

impl Kept {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("allowed", Json::Array(self.allowed.iter().map(|folder| folder.as_str().into()).collect()))
            .set("inboxes", Json::Array(self.inboxes.iter().map(Inbox::to_json).collect()))
            .maybe("of", self.of.as_deref())
            .set("withdrawn", Json::Array(self.withdrawn.iter().map(|id| id.as_str().into()).collect()))
            .build()
    }

    fn from_json(json: &Json) -> Kept {
        let items = |key: &str| json.get(key).and_then(Json::as_array).into_iter().flatten();
        Kept {
            of: json.get("of").and_then(Json::as_str).map(String::from),
            allowed: items("allowed").filter_map(Json::as_str).map(String::from).collect(),
            withdrawn: items("withdrawn").filter_map(Json::as_str).filter(|id| is_id(id)).map(String::from).collect(),
            inboxes: items("inboxes").filter_map(Inbox::from_json).collect(),
        }
    }
}

impl Inboxes {
    /// Those served before the helper stopped, until a pass reads the device files again.
    pub fn open(data: &Path, setting: &InboxSetting, named: &[String]) -> Inboxes {
        let disk = match setting {
            InboxSetting::At(path) => Some(path.clone()),
            _ => None,
        };
        let kept = std::fs::read(data.join(LIST_FILE)).ok().and_then(|bytes| Json::parse(&bytes).ok()).map(|json| Kept::from_json(&json));
        let kept = kept.unwrap_or_default();
        let before = kept.inboxes.clone();
        let inboxes = Inboxes {
            data: data.into(),
            disk,
            named: named.to_vec(),
            kept: Mutex::new(kept),
            served: RwLock::default(),
            asked: AtomicBool::new(false),
        };
        // What the configuration no longer has goes now, not at the first pass.
        let still = |inbox: &Inbox| {
            *setting != InboxSetting::Off
                && match &inbox.at {
                    At::Disk => inboxes.disk.is_some(),
                    At::Cloud(folder) => inboxes.is_allowed(folder),
                    At::Asking(_) | At::Nowhere(_) => true,
                }
        };
        let _ = inboxes.replace(before.into_iter().filter(still).collect());
        inboxes
    }

    fn save(&self, kept: &Kept) -> Result<(), String> {
        crate::write_private(&self.data.join(LIST_FILE), kept.to_json().to_compact().as_bytes()).map_err(|e| format!("{LIST_FILE}: {e}"))
    }

    /// Whether the helper may read this folder of the cloud account.
    pub fn is_allowed(&self, folder: &str) -> bool {
        // One in an allowed folder is read with it anyway.
        let allows = |allowed: &String| {
            same_folder(allowed, folder) || file_key(&normal_folder(folder)).starts_with(&format!("{}/", file_key(&normal_folder(allowed))))
        };
        self.named.iter().any(allows) || crate::db::lock(&self.kept).allowed.iter().any(allows)
    }

    /// Lets the helper read `folder`, one a Mac records as its Inbox, or takes that back. False for another folder, and
    /// for one the configuration names, which is changed there. It's served, or not any more, from the next pass on,
    /// which starts at once (`take_asked`).
    pub fn allow(&self, folder: &str, allowed: bool) -> Result<bool, String> {
        let is = |inbox: &Inbox| matches!(&inbox.at, At::Cloud(f) | At::Asking(f) if same_folder(f, folder));
        if self.named.iter().any(|named| same_folder(named, folder)) || !self.all().iter().any(|served| is(&served.inbox)) {
            return Ok(false);
        }
        {
            let mut kept = crate::db::lock(&self.kept);
            let mut next = kept.clone();
            next.allowed.retain(|known| !same_folder(known, folder));
            if allowed {
                next.allowed.push(normal_folder(folder));
            }
            let ids = self.all().iter().filter(|served| is(&served.inbox)).map(|served| served.inbox.id.clone()).collect::<Vec<_>>();
            next.withdrawn.retain(|id| !ids.contains(id));
            if !allowed {
                next.withdrawn.extend(ids);
            }
            self.save(&next)?;
            *kept = next;
        }
        if !allowed {
            // Nothing of it is answered from now on, whatever the pass finds.
            let asks = |mut inbox: Inbox| {
                if is(&inbox) {
                    inbox.at = At::Asking(normal_folder(folder));
                }
                inbox
            };
            self.set(self.all().iter().map(|served| asks(served.inbox.clone())).collect())?;
        }
        self.asked.store(true, Ordering::SeqCst);
        Ok(true)
    }

    /// Whether what's allowed changed since a pass last began.
    pub fn is_asked(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    pub fn pass_begins(&self) {
        self.asked.store(false, Ordering::SeqCst);
    }

    /// Those whose base layers are to be removed from the library, until `removed` says they are.
    pub fn withdrawn(&self) -> Vec<String> {
        crate::db::lock(&self.kept).withdrawn.clone()
    }

    pub fn removed(&self, id: &str) -> Result<(), String> {
        let mut kept = crate::db::lock(&self.kept);
        kept.withdrawn.retain(|withdrawn| withdrawn != id);
        self.save(&kept)
    }

    /// For the status page of the person who runs the helper: the cloud folders that can be allowed there, and whether they are.
    pub fn choices(&self) -> Json {
        let choice = |served: &Arc<ServedInbox>| {
            let (folder, allowed) = match &served.inbox.at {
                At::Cloud(folder) => (folder, true),
                At::Asking(folder) => (folder, false),
                At::Disk | At::Nowhere(_) => return None,
            };
            // Only what a click there changes.
            let is_choice = !allowed || crate::db::lock(&self.kept).allowed.iter().any(|known| same_folder(known, folder));
            is_choice.then(|| ObjectBuilder::new().set("allowed", allowed).set("folder", folder.as_str()).build())
        };
        Json::Array(self.all().iter().filter_map(choice).collect())
    }

    /// Says which account and library what follows is of. All that was kept of another goes: its Inboxes, and what was
    /// allowed there.
    pub fn belong_to(&self, of: &str) -> Result<(), String> {
        let before = crate::db::lock(&self.kept).of.clone();
        if before.as_deref() == Some(of) {
            return Ok(());
        }
        if before.is_some() {
            {
                let mut kept = crate::db::lock(&self.kept);
                kept.allowed.clear();
                kept.withdrawn.clear();
            }
            self.replace(self.all().iter().map(|served| served.inbox.clone()).filter(|inbox| inbox.at == At::Disk).collect())?;
        }
        let mut kept = crate::db::lock(&self.kept);
        kept.of = Some(of.into());
        self.save(&kept)
    }

    fn catalog_file(&self, id: &str) -> PathBuf {
        self.data.join("inboxes").join(format!("{id}.sqlite"))
    }

    pub fn all(&self) -> Vec<Arc<ServedInbox>> {
        self.served.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The Inbox a request names.
    pub fn get(&self, id: &str) -> Option<Arc<ServedInbox>> {
        self.all().into_iter().find(|served| served.inbox.id == id)
    }

    pub fn on_disk(&self) -> Option<Arc<ServedInbox>> {
        self.all().into_iter().find(|served| served.inbox.at == At::Disk)
    }

    /// The Inbox read through the cloud at `folder`.
    pub fn in_cloud(&self, folder: &str) -> Option<Arc<ServedInbox>> {
        let same = |at: &At| matches!(at, At::Cloud(f) if same_folder(f, folder));
        self.all().into_iter().find(|served| same(&served.inbox.at))
    }

    /// The cloud folders to read.
    pub fn cloud_folders(&self) -> Vec<String> {
        let folder = |served: Arc<ServedInbox>| match &served.inbox.at {
            At::Cloud(folder) => Some(folder.clone()),
            _ => None,
        };
        self.all().into_iter().filter_map(folder).collect()
    }

    /// The Inboxes inside the one at `folder`, as paths in it: their photos are their own, listed once.
    pub fn inside(&self, folder: &str) -> Vec<String> {
        let outer = format!("{}/", file_key(&normal_folder(folder)));
        self.cloud_folders().iter().filter_map(|f| file_key(f).strip_prefix(&outer).map(String::from)).collect()
    }

    /// An Inbox's catalog, for a pass to fill.
    pub fn catalog(&self, id: &str) -> Result<Catalog, String> {
        let path = self.catalog_file(id);
        std::fs::create_dir_all(path.parent().expect("in the data folder")).map_err(|e| e.to_string())?;
        let is_new = !path.exists();
        let catalog = Catalog::open(&path).map_err(|e| format!("inbox catalog: {e}"))?;
        if is_new {
            // Its generations go on from any this Inbox had before its catalog was removed, so a device never takes a new
            // listing for the one it has: fewer passes than seconds ever went by.
            let _ = catalog.set_state("pass", Some(&flock_format::time::now().to_string()));
        }
        Ok(catalog)
    }

    /// Why an Inbox couldn't be read this time: what it listed before stays.
    pub fn problem(&self, id: &str, problem: &str) {
        if let Ok(catalog) = self.catalog(id) {
            let _ = catalog.finish_pass(Some(problem));
        }
    }

    /// As `problem`, for each one in the cloud, when none of it could be reached.
    pub fn unreachable(&self, problem: &str) {
        for served in self.all().iter().filter(|served| matches!(served.inbox.at, At::Cloud(_))) {
            self.problem(&served.inbox.id, problem);
        }
    }

    /// Serves `found` in place of what was served. One no longer served loses its catalog, and one out of reach says so
    /// and lists nothing.
    pub fn set(&self, found: Vec<Inbox>) -> Result<(), String> {
        for inbox in &found {
            let why = match &inbox.at {
                At::Nowhere(why) => Some(why.as_str()),
                At::Asking(_) => Some(ASKING),
                At::Disk | At::Cloud(_) => None,
            };
            if let Some(why) = why {
                let catalog = self.catalog(&inbox.id)?;
                let fill = || -> rusqlite::Result<()> {
                    let pass = catalog.next_pass()?;
                    if catalog.forget_unseen(pass)? > 0 {
                        catalog.set_state("generation", Some(&pass.to_string()))?;
                    }
                    set_unread(&catalog, 0)?;
                    catalog.finish_pass(Some(why))
                };
                fill().map_err(|e| format!("inbox catalog: {e}"))?;
            }
        }
        self.replace(found)
    }

    /// Serves `inboxes`, keeps that list for a later start, and removes the catalog of every other.
    fn replace(&self, inboxes: Vec<Inbox>) -> Result<(), String> {
        {
            let mut kept = crate::db::lock(&self.kept);
            if kept.inboxes != inboxes {
                let next = Kept { inboxes: inboxes.clone(), ..kept.clone() };
                self.save(&next)?;
                *kept = next;
            }
        }
        let ids: BTreeSet<String> = inboxes.iter().map(|inbox| inbox.id.clone()).collect();
        self.serve(inboxes)?;
        for file in std::fs::read_dir(self.data.join("inboxes")).into_iter().flatten().flatten() {
            // `<id>.sqlite`, and what SQLite keeps beside it.
            let is_gone = file.file_name().to_str().and_then(|name| name.split_once(".sqlite")).is_some_and(|(id, _)| is_id(id) && !ids.contains(id));
            if is_gone {
                let _ = std::fs::remove_file(file.path());
            }
        }
        Ok(())
    }

    fn serve(&self, inboxes: Vec<Inbox>) -> Result<(), String> {
        let before = self.all();
        let mut served = Vec::new();
        for inbox in inboxes {
            if let Some(same) = before.iter().find(|s| s.inbox == inbox) {
                served.push(same.clone());
                continue;
            }
            // Made first: a reader never makes one.
            drop(self.catalog(&inbox.id)?);
            let catalog = Catalog::open_reader(&self.catalog_file(&inbox.id)).map_err(|e| format!("inbox catalog: {e}"))?;
            served.push(Arc::new(ServedInbox { inbox, catalog: Mutex::new(catalog) }));
        }
        *self.served.write().unwrap_or_else(|e| e.into_inner()) = served;
        Ok(())
    }

    /// The content of every photo listed: what thumbnails are kept for.
    pub fn digests(&self) -> rusqlite::Result<std::collections::HashSet<[u8; 32]>> {
        let mut digests = std::collections::HashSet::new();
        for served in self.all() {
            digests.extend(crate::db::lock(&served.catalog).digests()?);
        }
        Ok(digests)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_766_000_000;

    fn mac(id: &str, inbox: &str, seen: i64) -> Envelope {
        let value = Json::parse(format!(r#"{{"name":"Mac","folders":{{"unsorted":{inbox}}}}}"#).as_bytes()).unwrap();
        Envelope::new("device", id, 1, seen, id, value)
    }

    fn dropbox(path: &str) -> String {
        format!(r#"{{"kind":"cloud","provider":"Dropbox","path":"{path}"}}"#)
    }

    fn around<'a>(disk: Option<&'a Path>, library: Option<&'a str>) -> Circumstances<'a> {
        Circumstances { helper: "nas", disk, digest: &|_| None, library, allowed: &|folder| folder != "/Private", before: None, now: NOW }
    }

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn temp(name: &str) -> Temp {
        let path = std::env::temp_dir().join(format!("flock-inboxes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Temp(path)
    }

    #[test]
    fn each_macs_inbox_in_dropbox_is_served_once_and_the_librarys_own_folders_arent() {
        let macs = [
            mac("a", &dropbox("Camera Uploads"), NOW),
            mac("b", &dropbox("camera uploads"), NOW),
            mac("c", &dropbox("Phone/New"), NOW),
            mac("d", &dropbox("Photos/Inbox"), NOW),
            mac("e", &dropbox(""), NOW),
            mac("f", &dropbox("../Private"), NOW),
            mac("g", &dropbox("Old"), NOW - flock_format::library::INACTIVE_AFTER - 1),
        ];
        let inboxes = found(&macs, &around(None, Some("/Photos")));
        let folders: Vec<&At> = inboxes.iter().map(|i| &i.at).collect();
        assert_eq!(inboxes.len(), 2, "{inboxes:?}");
        assert!(folders.contains(&&At::Cloud("/Camera Uploads".into())) && folders.contains(&&At::Cloud("/Phone/New".into())));
        assert!(inboxes.iter().any(|i| i.id == folder_layer_id("/Camera Uploads")), "its folder layer's ID");
        // A name that only starts as the library's does is another folder.
        assert_eq!(found(&[mac("a", &dropbox("Photos New"), NOW)], &around(None, Some("/Photos"))).len(), 1);
        // Everything is in the account's top.
        assert!(found(&macs, &around(None, Some(""))).is_empty());
    }

    #[test]
    fn an_inbox_out_of_reach_says_why() {
        let macs = [
            mac("a", &dropbox("Camera Uploads"), NOW),
            mac("b", r#"{"kind":"network","path":"Inbox"}"#, NOW),
            mac("c", r#"{"kind":"cloud","provider":"OneDrive","path":"Pictures"}"#, NOW),
        ];
        let why: Vec<String> = found(&macs, &around(None, None))
            .into_iter()
            .map(|inbox| match inbox.at {
                At::Nowhere(why) => why,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(why.len(), 3);
        for word in ["Dropbox", "network share", "OneDrive"] {
            assert!(why.iter().any(|w| w.contains(word)), "{word}: {why:?}");
        }
    }

    #[test]
    fn a_folder_on_disk_is_the_dropbox_one_it_holds_the_samples_of() {
        let temp = temp("disk");
        std::fs::write(temp.0.join("a.jpg"), b"abc").unwrap();
        let sampled = |size: i64| {
            let samples = format!(r#"[{{"path":"a.jpg","size":{size}}}]"#);
            [mac("a", &format!(r#"{{"kind":"cloud","provider":"Dropbox","path":"Camera Uploads","samples":{samples}}}"#), NOW)]
        };
        let inboxes = found(&sampled(3), &around(Some(&temp.0), Some("/Photos")));
        assert_eq!(inboxes.len(), 1, "served from disk alone: {inboxes:?}");
        let place = inboxes[0].place.clone();
        assert!(inboxes[0].at == At::Disk && place.as_ref().is_some_and(|p| p.path == "Camera Uploads"));

        // Its samples sorted away since: still that one while a Mac records it, and another folder without that.
        let kept = found(&sampled(9), &Circumstances { before: place.clone(), ..around(Some(&temp.0), Some("/Photos")) });
        assert_eq!((kept.len(), kept[0].place.clone()), (1, place.clone()));
        let other = found(&sampled(9), &around(Some(&temp.0), Some("/Photos")));
        assert_eq!((other.len(), other[0].place.clone()), (2, None));
        let nobody = found(&[], &Circumstances { before: place, ..around(Some(&temp.0), None) });
        assert_eq!((nobody.len(), nobody[0].place.clone()), (1, None));
        // One on a share is taken to be the folder named.
        assert_eq!(found(&[mac("a", r#"{"kind":"network","path":"Inbox"}"#, NOW)], &around(Some(&temp.0), None)).len(), 1);
    }

    #[test]
    fn whats_served_outlasts_a_restart_and_goes_when_its_no_longer_an_inbox() {
        let temp = temp("kept");
        let inboxes = Inboxes::open(&temp.0, &InboxSetting::Auto, &["/Camera Uploads".into()]);
        assert!(inboxes.all().is_empty());
        inboxes.set(found(&[mac("a", &dropbox("Camera Uploads"), NOW)], &around(None, Some("/Photos")))).unwrap();
        let id = folder_layer_id("/Camera Uploads");
        assert!(inboxes.get(&id).is_some() && inboxes.get("folder-0000000000000000").is_none() && inboxes.get("../catalog").is_none());
        assert!(inboxes.in_cloud("/camera uploads").is_some());

        let again = Inboxes::open(&temp.0, &InboxSetting::Auto, &["/Camera Uploads".into()]);
        assert_eq!(again.all()[0].inbox, inboxes.all()[0].inbox);
        assert!(Inboxes::open(&temp.0, &InboxSetting::Auto, &[]).all().is_empty(), "no longer named, nor allowed");
        assert!(!again.catalog_file(&id).exists());
        again.set(again.all().iter().map(|served| served.inbox.clone()).collect()).unwrap();
        assert!(Inboxes::open(&temp.0, &InboxSetting::Off, &["/Camera Uploads".into()]).all().is_empty(), "switched off");
        assert!(Inboxes::open(&temp.0, &InboxSetting::Auto, &["/Camera Uploads".into()]).all().is_empty(), "and nothing is left of it");
    }

    #[test]
    fn a_folder_only_a_device_file_names_waits_to_be_allowed() {
        let temp = temp("asking");
        let macs = [mac("a", &dropbox("Private"), NOW)];
        let inboxes = Inboxes::open(&temp.0, &InboxSetting::Auto, &["/Camera Uploads".into()]);
        inboxes.belong_to("account:/Photos").unwrap();
        let find = || {
            let around = Circumstances { allowed: &|folder| inboxes.is_allowed(folder), ..around(None, Some("/Photos")) };
            inboxes.set(found(&macs, &around)).unwrap();
        };
        find();
        assert_eq!(inboxes.all()[0].inbox.at, At::Asking("/Private".into()));
        assert!(inboxes.cloud_folders().is_empty() && inboxes.in_cloud("/Private").is_none());
        assert_eq!(inboxes.choices().to_compact(), r#"[{"allowed":false,"folder":"/Private"}]"#);
        assert!(!inboxes.allow("/Elsewhere", true).unwrap(), "no Mac's Inbox");
        assert!(!inboxes.is_asked());

        assert!(inboxes.allow("/private", true).unwrap() && inboxes.is_asked());
        find();
        assert_eq!(inboxes.cloud_folders(), ["/Private"]);
        assert!(Inboxes::open(&temp.0, &InboxSetting::Auto, &[]).in_cloud("/Private").is_some(), "kept");
        // Taken back, it's gone before any pass.
        assert!(inboxes.allow("/Private", false).unwrap());
        assert!(inboxes.cloud_folders().is_empty());

        // Allowed in one account's library, not in another's.
        inboxes.allow("/Private", true).unwrap();
        inboxes.belong_to("another:/Photos").unwrap();
        assert!(inboxes.all().is_empty() && !inboxes.is_allowed("/Private"));
    }

    #[test]
    fn two_spellings_of_a_folder_are_one_inbox() {
        let macs = [mac("a", &dropbox("Te\u{301}le\u{301}"), NOW), mac("b", &dropbox("T\u{e9}l\u{e9}"), NOW)];
        let one = found(&macs, &around(None, Some("/Photos")));
        assert_eq!(one.len(), 1, "{one:?}");
        let turned: Vec<Envelope> = macs.iter().rev().cloned().collect();
        assert_eq!(found(&turned, &around(None, Some("/Photos"))), one);
    }

    #[test]
    fn a_new_catalog_never_repeats_a_generation() {
        let temp = temp("generations");
        let inboxes = Inboxes::open(&temp.0, &InboxSetting::Auto, &[]);
        let id = folder_layer_id("/Camera Uploads");
        assert!(inboxes.catalog(&id).unwrap().next_pass().unwrap() > NOW);
    }

    #[test]
    fn a_kept_list_names_no_file_outside_its_folder() {
        let json = Json::parse(br#"{"id":"../../catalog","at":"cloud","detail":"/Camera Uploads"}"#).unwrap();
        assert!(Inbox::from_json(&json).is_none());
    }
}
