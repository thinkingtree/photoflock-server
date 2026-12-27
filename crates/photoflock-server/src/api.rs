//! The API devices use, over TLS (`tls.rs`): enrolment with the library key (or a one-time pairing key), then, with the
//! device's own token, each served folder's listing, RAW previews and originals (`/v1/<folder>/...`), grid thumbnails
//! and previews (`previews.rs`) by content, and the library's `.photoflock` files. Nothing here can change a photo, and one
//! route alone writes to the library: a device's own list of changes, filed for the Macs to carry out (`edits.rs`). A photo is served only when its folder's catalog lists it, and a `.photoflock`
//! file only from inside that folder (never the enrolment key), so no request reaches anything outside them.

use crate::access::{Access, Admitted, Bearer, Known, Source};
use crate::catalog::Catalog;
use crate::edits::Edits;
use crate::http::{self, Body, Handler, Peer, Request, Response};
use crate::inboxes::{self, Inboxes, ServedInbox};
use crate::keys::{Issuer, Keys, PairingKeys};
use crate::photos;
use crate::previews::Previews;
use crate::status::Status;
use crate::thumbs::Thumbnails;
use flock_format::hashes::{digest, hex};
use flock_format::media_kind::{kind_of_path, MediaKind};
use flock_protocol::paths::{self, FolderRoute};
use flock_protocol::{
    encode_previews, frame, AllowedHow, ApiError, AskedFrom, DataEntry, DataPage, DeviceAction, DeviceEdits, DeviceProofRequest, EditsRequest,
    EnrolRequest, Enrolled, ErrorCode, FileKind, Folder, Hello, Info, ListingEntry, ListingPage, PreviewHeader, PreviewsRequest, RemoteProofRequest,
    ThumbnailsRequest, PROTOCOLS,
};
use flock_store::{CloudFolder, Store};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Entries in a listing page unless fewer are asked for.
pub const PAGE: usize = 2000;
/// The most asked for in one page.
pub const PAGE_LIMIT: usize = 10_000;
/// RAW previews made at once: each holds an embedded JPEG (up to `photos::PREVIEW_LIMIT`) in memory.
const RAW_PREVIEWS_AT_ONCE: usize = 2;
/// `/v1/previews` answered at once: each holds up to `PreviewsRequest::MAX` previews in memory.
const PREVIEW_BATCHES_AT_ONCE: usize = 4;

pub const LIMITS: http::Limits = http::Limits {
    connections: 32,
    head_deadline: Duration::from_secs(10),
    idle: Duration::from_secs(60),
    body: 64 * 1024,
    long_body: Duration::from_secs(90),
    keep_alive: true,
};

/// A folder the API serves: where it is, and its catalog, which lists what may be served from it.
pub struct Served {
    pub folder: Folder,
    pub root: PathBuf,
    pub catalog: Mutex<Catalog>,
    /// A mirror of a cloud library: only what the last pass paired with the cloud's listing is the library's
    /// (`Catalog::set_cloud_stamps`), and its `.photoflock` is served only while it's the library's.
    pub paired_only: bool,
}

/// One folder a request is about: a `Served`, or one of the Inboxes.
struct Place<'a> {
    folder: Folder,
    catalog: &'a Mutex<Catalog>,
    paired_only: bool,
    at: At<'a>,
}

enum At<'a> {
    Disk(&'a Path),
    /// A folder of the library's cloud account.
    Cloud(&'a str),
    /// Listed only to say why it can't be read.
    Nowhere,
}

/// A listed file, opened (or, for a `HEAD`, only described).
struct Opened {
    path: String,
    size: u64,
    /// Its entity tag, when it's known to hold the content listed.
    tag: Option<String>,
    from: From,
}

enum From {
    Disk(std::fs::File),
    /// In the cloud, by the content hash listed: opened there once the range is known.
    Cloud {
        folder: String,
        content_hash: String,
    },
}

pub struct Api {
    pub helper: String,
    pub name: String,
    /// The folders served, in `Folder` order (`Config::served`).
    pub folders: Vec<Served>,
    /// The Inboxes served, which passes find.
    pub inboxes: Arc<Inboxes>,
    /// Whether the Macs' Inboxes are served at all (`PHOTOFLOCK_INBOX=off`).
    pub serves_inboxes: bool,
    /// The library's storage, for what's served from its cloud account.
    pub store: Arc<dyn Store>,
    /// The library's `.photoflock`, read for `/v1/library/data*` when the library is served.
    pub library_data: Option<PathBuf>,
    pub thumbnails: Arc<Thumbnails>,
    /// Nil with previews off: every preview asked for is answered as missing.
    pub previews: Option<Arc<Previews>>,
    pub access: Arc<Access>,
    pub edits: Arc<Edits>,
    pub keys: Arc<Keys>,
    pub pairing: PairingKeys,
    pub status: Arc<Status>,
    /// RAW previews (`/v1/preview`) being made now.
    pub raw_previews: http::Gate,
    /// `/v1/previews` answers being put together now.
    pub preview_batches: http::Gate,
    /// The status page, when it's on: an app opens it signed in (`POST /v1/console`).
    pub console: Option<Console>,
    /// The certificate it's served with (`tls::Identity.fingerprint`), which an enrolment may name.
    pub fingerprint: String,
    /// The remote access key, when remote access is on (`remote_proof`).
    pub remote_key: Option<iroh::SecretKey>,
}

/// The status page as the API knows it: who signs browsers in, and its port.
#[derive(Clone)]
pub struct Console {
    pub owner: Arc<crate::owner::Owner>,
    pub port: u16,
}

fn error(code: ErrorCode, message: &str) -> Response {
    Response::json(code.status(), &ApiError::new(code, message).to_json())
}

fn api_error(e: ApiError) -> Response {
    Response::json(e.code.status(), &e.to_json())
}

fn kind(path: &str) -> Option<FileKind> {
    FileKind::from_media(kind_of_path(path)?)
}

fn content_type(path: &str) -> &'static str {
    match flock_format::paths::extension(path).to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "png" => "image/png",
        "tif" | "tiff" => "image/tiff",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mov" => "video/quicktime",
        "mp4" | "m4v" => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Where a request for a device proof naming `key` came from, or why it gets none from there.
fn asked_from(peer: Option<Peer>, key: Option<&str>) -> Result<AskedFrom, &'static str> {
    match (peer, key) {
        (Some(peer), _) if is_local(peer) => Ok(AskedFrom::Home),
        // The key it dialled with, which it holds: a token copied off a device gets no proof for the device's key.
        (Some(Peer::Key(dialled)), Some(key)) if hex(&dialled) == key => Ok(AskedFrom::Away),
        (Some(Peer::Key(_)), Some(_)) => Err("key: not the one this connection was made with"),
        _ => Err("ask for this on the home network"),
    }
}

const NOT_ALLOWED: &str = "allow this device first: on a device that's already allowed, or on the server's status page";

/// Whether a request came from this machine, the local network or a VPN into it: a loopback, private (RFC 1918),
/// shared (100.64.0.0/10, Tailscale's), link-local or unique local address. Not a remote access key, and not a public
/// address (a port forwarded from the internet).
pub fn is_local(peer: Peer) -> bool {
    match peer {
        Peer::Key(_) => false,
        Peer::Ip(std::net::IpAddr::V4(v4)) => {
            let shared = v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64;
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || shared
        }
        Peer::Ip(std::net::IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local(Peer::Ip(v4.into())),
            None => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
        },
    }
}

/// Whether a path in `.photoflock` may be served: no hidden name on the way (temporary files, locks), and never the
/// enrolment key (`helpers/<id>/connect.json`), which would let a device that can't read the library enrol others.
/// Compared ignoring case, as macOS and Windows open names; `data` checks the path the file opened as too.
pub fn is_served_data(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let plain = parts.iter().all(|p| !p.is_empty() && !p.starts_with('.'));
    let connect_key = match parts.as_slice() {
        // The key, and any copy a sync client made of it (`connect (conflicted copy).json`, `connect_Conflict.json`).
        [helpers, _, file] => helpers.eq_ignore_ascii_case(flock_protocol::HELPERS_FOLDER) && file.to_ascii_lowercase().starts_with("connect"),
        _ => false,
    };
    plain && !connect_key
}

/// Whether a cloud library's mirror holds the library the helper reads through the cloud: its `library.json` names
/// the ID the last pass read (a mirror of another folder, or not synced yet, serves no `.photoflock`).
fn mirrors_the_library(served: &Place, data: &Path) -> bool {
    let Some(id) = crate::db::lock(served.catalog).state(crate::LIBRARY_ID_STATE).ok().flatten() else { return false };
    let Ok(bytes) = std::fs::read(data.join(flock_format::library::LIBRARY_PATH)) else { return false };
    flock_format::envelope::Envelope::decode(&bytes).ok().is_some_and(|envelope| flock_format::library::library_id(&envelope) == Some(id.as_str()))
}

/// `path` (as `photos::path_of` gives an open file's) relative to `root`, `/`-separated; nil when it isn't inside.
fn relative_inside(root: &Path, path: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path.strip_prefix(root).ok()?.components().map(|c| c.as_os_str().to_str()).collect();
    Some(parts?.join("/"))
}

/// The files in `.photoflock` that may be served, as they are now, in path order: plain files only, never through a
/// link, and none the API won't serve (`is_served_data`). Walked afresh for each page: `.photoflock` holds hundreds of
/// files, not the photos' hundreds of thousands. A file or folder removed during the walk (the Macs rewrite index
/// files) is left out, not an error.
fn data_files(root: &Path) -> std::io::Result<Vec<DataEntry>> {
    fn gone(e: &std::io::Error) -> bool {
        e.kind() == std::io::ErrorKind::NotFound
    }
    fn walk(folder: &Path, relative: &str, into: &mut Vec<DataEntry>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(folder)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e),
            };
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let path = if relative.is_empty() { name } else { format!("{relative}/{name}") };
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e),
            };
            if meta.is_dir() {
                match walk(&entry.path(), &path, into) {
                    Err(e) if gone(&e) => {}
                    other => other?,
                }
            } else if meta.is_file() && is_served_data(&path) {
                into.push(DataEntry { path, size: meta.len() as i64, modified_ns: photos::modified_ns(&meta) });
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(root, "", &mut found)?;
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// The generation of a listing with nothing in it, of a folder that isn't read, whose catalog may still be at `generation`:
/// never one its photos were listed at.
fn unlisted(generation: i64) -> i64 {
    -1 - generation
}

impl Api {
    fn served(&self, folder: Folder) -> Option<Place<'_>> {
        let served = self.folders.iter().find(|f| f.folder == folder)?;
        Some(Place { folder, catalog: &served.catalog, paired_only: served.paired_only, at: At::Disk(&served.root) })
    }

    fn inbox<'a>(&'a self, served: &'a ServedInbox) -> Place<'a> {
        let at = match &served.inbox.at {
            inboxes::At::Disk => self.inboxes.disk.as_deref().map_or(At::Nowhere, At::Disk),
            inboxes::At::Cloud(folder) => At::Cloud(folder),
            inboxes::At::Asking(_) | inboxes::At::Nowhere(_) => At::Nowhere,
        };
        Place { folder: Folder::Inbox, catalog: &served.catalog, paired_only: false, at }
    }

    fn hello(&self, request: &Request) -> Response {
        match self.access.nonce(request.peer) {
            Ok(nonce) => Response::json(
                200,
                &Hello {
                    helper: self.helper.clone(),
                    name: self.name.clone(),
                    version: crate::VERSION.into(),
                    protocols: PROTOCOLS.to_vec(),
                    nonce,
                    auto_connect: self.keys.auto_connect,
                    bound_enrolment: true,
                    device_proof: self.remote_key.is_some(),
                }
                .to_json(),
            ),
            Err(e) => error(ErrorCode::Busy, &e),
        }
    }

    fn enrol(&self, request: &Request) -> Response {
        let Ok(enrol) = EnrolRequest::decode(&request.body) else { return error(ErrorCode::BadRequest, "not an enrolment request") };
        // A pairing key was handed on by a device already enrolled at home: it works from anywhere, once.
        let pairing = PairingKeys::names(&enrol.key_id);
        if !pairing {
            if !self.keys.auto_connect {
                return error(ErrorCode::AutoConnectOff, "enrolling with the library key is switched off on this helper");
            }
            // Reading the library is enough to enrol, and a library folder can be shared with people outside the home:
            // so it's done on the home network only, and away from home a device needs the token it got there.
            if !request.peer.is_some_and(is_local) {
                return error(ErrorCode::BadRequest, "connect on the home network once: devices enrol with the NAS there");
            }
        }
        let secret = |key_id: &str| match pairing {
            true => {
                // Good only while the device that showed the code is still allowed.
                let (secret, issuer) = self.pairing.take(key_id).filter(|(_, issuer)| self.access.holds(&issuer.grant))?;
                Some((secret, Source::Paired(issuer.name)))
            }
            false => Some((self.keys.secret(key_id)?, Source::Library)),
        };
        match self.access.enrol(&self.helper, &self.fingerprint, &enrol, request.bearer(), secret) {
            Ok(Admitted { token, approved }) => Response::json(200, &Enrolled { device: enrol.device, token, approved: Some(approved) }.to_json()),
            Err(e) if pairing && e.code == ErrorCode::StaleKey => {
                error(ErrorCode::StaleKey, "this pairing code was used or has expired: show a new one on the Mac")
            }
            Err(e) => api_error(e),
        }
    }

    /// A one-time key for pairing another device, asked for by an enrolled device on the home network (not over
    /// remote access: a token alone, copied off a phone, shouldn't let anyone add devices from anywhere).
    /// The device paired is allowed, so only an allowed one may ask.
    fn pairing(&self, issuer: Issuer) -> Response {
        match self.pairing.issue(issuer) {
            Ok(key) => Response::json(200, &key.to_json()),
            Err(e) => error(ErrorCode::Busy, &e),
        }
    }

    /// Proves which remote access endpoint is this server's: a device asks at home, where it knows the server by its
    /// certificate, and from then on dials only that endpoint, whatever the library's device file says.
    fn remote_proof(&self, request: &Request) -> Response {
        let Some(key) = &self.remote_key else { return error(ErrorCode::NotFound, "remote access is off") };
        match RemoteProofRequest::decode(&request.body) {
            Ok(asked) => Response::json(200, &flock_remote::prove(key, &self.helper, &self.fingerprint, &asked.nonce).to_json()),
            Err(e) => error(ErrorCode::BadRequest, &e.to_string()),
        }
    }

    /// Says, signed with the remote access key, that the device asking is allowed: for a service that keeps no list of
    /// its own of whose devices these are. Nothing is kept here, and what the proof is good for is the service's to say.
    fn device_proof(&self, known: &Known, request: &Request) -> Response {
        let Some(secret) = &self.remote_key else { return error(ErrorCode::NotFound, "remote access is off") };
        if known.grant.is_none() {
            return error(ErrorCode::NotApproved, NOT_ALLOWED);
        }
        let asked = match DeviceProofRequest::decode(&request.body) {
            Ok(asked) => asked,
            Err(e) => return error(ErrorCode::BadRequest, &e.to_string()),
        };
        let from = match asked_from(request.peer, asked.key.as_deref()) {
            Ok(from) => from,
            Err(why) => return error(ErrorCode::BadRequest, why),
        };
        if asked.key.as_deref() == Some(secret.public().to_string().as_str()) {
            return error(ErrorCode::BadRequest, "key: that's this server's own");
        }
        let named = asked.key.as_deref().map(|key| (key, from));
        Response::json(200, &flock_remote::prove_device(secret, &known.device, named, &asked.nonce).to_json())
    }

    fn info(&self, known: Known) -> Response {
        let describe = |folder, catalog: &Mutex<Catalog>, paired_only, inbox| {
            let catalog = crate::db::lock(catalog);
            flock_protocol::ServedFolder {
                folder,
                files: catalog.count(paired_only).unwrap_or(0),
                generation: catalog.generation(),
                ready: catalog.ready(),
                problem: catalog.problem(),
                inbox,
            }
        };
        let mut folders: Vec<_> = self.folders.iter().map(|f| describe(f.folder, &f.catalog, f.paired_only, None)).collect();
        folders.extend(self.inboxes.all().iter().map(|served| {
            let inbox = flock_protocol::ServedInbox { id: served.inbox.id.clone(), place: served.inbox.place.clone(), unread: served.unread() };
            let folder = describe(Folder::Inbox, &served.catalog, false, Some(inbox));
            match served.why_not() {
                None => folder,
                Some(why) => flock_protocol::ServedFolder {
                    files: 0,
                    generation: unlisted(folder.generation),
                    ready: true,
                    problem: Some(why.into()),
                    ..folder
                },
            }
        }));
        let (waiting, review) = if known.grant.is_some() { self.access.to_decide(known.grant.as_deref()) } else { (0, false) };
        let edits = known.grant.is_some() && self.access.may_edit(&known.device);
        let info = Info {
            helper: self.helper.clone(),
            name: self.name.clone(),
            version: crate::VERSION.into(),
            indexed_at: self.status.indexed_at(),
            folders,
            device: known.device,
            protocols: PROTOCOLS.to_vec(),
            reading: self.status.reading(),
            approved: Some(known.grant.is_some()),
            waiting,
            review,
            edits: Some(edits),
            serves_inboxes: Some(self.serves_inboxes),
        };
        Response::json(200, &info.to_json())
    }

    /// A one-time link that opens the status page signed in, for an allowed device.
    fn console(&self, grant: &str) -> Response {
        let Some(console) = &self.console else { return error(ErrorCode::NotFound, "the status page is off") };
        match console.owner.new_ticket(grant) {
            Ok(ticket) => Response::json(200, &flock_protocol::ConsoleLink::new(console.port, &ticket).to_json()),
            Err(e) => error(ErrorCode::Busy, &e),
        }
    }

    /// What manages the server: asked for by an allowed device, on the home network (not over remote access: a token
    /// alone, copied off a phone, shouldn't let anyone manage the server or add devices from anywhere).
    fn manage(&self, known: Known, request: &Request) -> Response {
        let Known { name, grant: Some(grant), .. } = known else {
            return error(ErrorCode::NotApproved, NOT_ALLOWED);
        };
        if !request.peer.is_some_and(is_local) {
            // The status page is on the LAN only: its sign-in link is no use over iroh.
            return match request.path.as_str() {
                paths::CONSOLE => error(ErrorCode::NotFound, "the status page is on the local network only"),
                paths::PAIRING => error(ErrorCode::BadRequest, "pairing codes are made on the home network only"),
                _ => error(ErrorCode::BadRequest, "devices are managed on the home network only"),
            };
        }
        let answered = |done: rusqlite::Result<bool>| match done {
            Ok(true) => None,
            Ok(false) => Some(error(ErrorCode::NotFound, "that device changed or is gone: look at the list again")),
            Err(e) => Some(error(ErrorCode::Busy, &format!("access list: {e}"))),
        };
        let action = |act: &dyn Fn(&str) -> rusqlite::Result<bool>| match DeviceAction::decode(&request.body).map(|asked| act(&asked.id)) {
            Err(e) => Some(error(ErrorCode::BadRequest, &e.to_string())),
            Ok(done) => answered(done),
        };
        let refusal = match request.path.as_str() {
            paths::CONSOLE => return self.console(&grant),
            paths::PAIRING => return self.pairing(Issuer { grant, name }),
            paths::DEVICES_ALLOW => action(&|id| self.access.allow(id, AllowedHow::Device, Some(&name))),
            paths::DEVICES_REMOVE => action(&|id| self.access.remove(id)),
            paths::DEVICES_EDITS => match DeviceEdits::decode(&request.body).map(|asked| self.access.set_edits(&asked.id, asked.edits)) {
                Err(e) => Some(error(ErrorCode::BadRequest, &e.to_string())),
                Ok(set) => answered(set),
            },
            paths::DEVICES_REVIEWED => self.access.reviewed(Some(&grant)).err().map(|e| error(ErrorCode::Busy, &format!("access list: {e}"))),
            _ => None,
        };
        refusal.unwrap_or_else(|| Response::json(200, &self.access.list(Some(&grant)).to_json()))
    }

    /// The device's own list of changes, filed under the ID its token belongs to, whatever the request says.
    fn file_edits(&self, known: &Known, request: &Request) -> Response {
        match self.edits.file(known, &request.body) {
            Err(e) => api_error(e),
            Ok(filed) => Response::json(200, &filed.to_json()),
        }
    }

    fn listing(&self, served: &Place, request: &Request) -> Response {
        let after = request.query("after").unwrap_or("");
        let limit = request.query("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(PAGE).clamp(1, PAGE_LIMIT);
        let catalog = crate::db::lock(served.catalog);
        // The generation is read first: a pass that changes the catalog meanwhile makes it newer, never older.
        let generation = catalog.generation();
        if matches!(served.at, At::Nowhere) {
            return Response::json(200, &ListingPage { generation: unlisted(generation), entries: vec![], next: None }.to_json());
        }
        let files = match catalog.page(after, limit + 1, served.paired_only) {
            Ok(files) => files,
            Err(e) => return error(ErrorCode::Busy, &format!("catalog: {e}")),
        };
        drop(catalog);
        // The cursor is the last file read, listed or not, so a page never repeats or skips.
        let next = (files.len() > limit).then(|| files[limit - 1].0.clone());
        // Which have a preview, and its long edge: a device chooses between it and the original without asking.
        let edges = match &self.previews {
            Some(previews) => previews.edges(&files.iter().take(limit).filter_map(|(_, f)| Some(f.as_ref()?.hashes.sha256)).collect::<Vec<_>>()),
            None => Default::default(),
        };
        let entries: Vec<ListingEntry> = files
            .into_iter()
            .take(limit)
            .filter_map(|(_, file)| {
                let file = file?;
                Some(ListingEntry {
                    kind: kind(&file.path)?,
                    size: file.size,
                    modified: file.modified_ns.div_euclid(1_000_000_000),
                    sha256: hex(&file.hashes.sha256),
                    width: file.facts.width,
                    height: file.facts.height,
                    orientation: file.facts.orientation,
                    preview: edges.get(&file.hashes.sha256).copied(),
                    path: file.path,
                })
            })
            .collect();
        Response::json(200, &ListingPage { generation, entries, next }.to_json())
    }

    fn thumbnails(&self, request: &Request) -> Response {
        let Ok(asked) = ThumbnailsRequest::decode(&request.body) else {
            return error(ErrorCode::BadRequest, "not a thumbnails request (at most 200 SHA-256 digests)");
        };
        let items: Vec<Option<Vec<u8>>> = asked.digests.iter().map(|d| digest(d).and_then(|d| self.thumbnails.get(&d))).collect();
        Response::new(200, "application/octet-stream", frame::encode(&items))
    }

    /// Previews by content: a header and the JPEG (or an empty item) for each digest, in order. With previews off,
    /// every one is missing.
    fn previews(&self, request: &Request) -> Response {
        let Ok(asked) = PreviewsRequest::decode(&request.body) else {
            return error(ErrorCode::BadRequest, &format!("not a previews request (at most {} SHA-256 digests)", PreviewsRequest::MAX));
        };
        let Some(_pass) = self.preview_batches.enter() else {
            return error(ErrorCode::Busy, "sending other previews: try again shortly").with("Retry-After", "1");
        };
        let now = flock_format::time::now();
        let answer: Vec<(PreviewHeader, Option<Vec<u8>>)> = asked
            .digests
            .into_iter()
            .map(|sha256| {
                let served = digest(&sha256).zip(self.previews.as_ref()).and_then(|(d, previews)| previews.get(&d, now));
                let preview = served.as_ref().map(|s| s.facts);
                (PreviewHeader { sha256, preview }, served.map(|s| s.jpeg))
            })
            .collect();
        Response::new(200, "application/octet-stream", encode_previews(&answer))
    }

    /// The file a request names, if its folder's catalog lists it and it's a plain file inside the folder, with its
    /// entity tag: the catalog's SHA-256, when the file is still as the catalog read it (else none, and a device
    /// checks what it gets against the listing's digest).
    fn file(&self, place: &Place, request: &Request) -> Result<Opened, Response> {
        let not_found = || error(ErrorCode::NotFound, &format!("no such file in the {} folder", place.folder.as_str()));
        let Some(path) = request.query("path") else { return Err(error(ErrorCode::BadRequest, "path is required")) };
        let known = {
            let catalog = crate::db::lock(place.catalog);
            if place.paired_only && !catalog.is_paired(path).unwrap_or(false) {
                return Err(not_found());
            }
            catalog.previous(path).ok().flatten().ok_or_else(not_found)?
        };
        let listed = format!("\"{}\"", hex(&known.hashes.sha256));
        let root = match place.at {
            At::Disk(root) => root,
            At::Cloud(folder) => {
                let from = From::Cloud { folder: folder.into(), content_hash: hex(&known.hashes.dropbox) };
                return Ok(Opened { path: path.into(), size: known.size.max(0) as u64, tag: Some(listed), from });
            }
            At::Nowhere => return Err(not_found()),
        };
        let file = photos::open_inside(root, path).ok().flatten().ok_or_else(not_found)?;
        let (size, modified_ns) = photos::stamp(&file).ok_or_else(not_found)?;
        let tag = (size == known.size && modified_ns == known.modified_ns).then_some(listed);
        // A mirror's file that changed since it was paired holds bytes Dropbox's listing never vouched for.
        if place.paired_only && tag.is_none() {
            return Err(not_found());
        }
        Ok(Opened { path: path.into(), size: size as u64, tag, from: From::Disk(file) })
    }

    /// `length` bytes of `opened` from `start`. What's in the cloud is passed on as it arrives, kept nowhere, and only
    /// while it's the content listed.
    fn body(&self, opened: From, path: &str, start: u64, length: u64, whole: bool, head: bool) -> Result<Body, Response> {
        let (folder, content_hash) = match opened {
            From::Disk(file) => return Ok(Body::File { file, start, length }),
            From::Cloud { folder, content_hash } => (folder, content_hash),
        };
        // Only described: nothing is opened in the cloud for it.
        if head || length == 0 {
            return Ok(Body::Stream { reader: Box::new(std::io::empty()), length });
        }
        let range = (!whole).then(|| start..start + length);
        match self.store.cloud_open(CloudFolder::Other(&folder), path, range) {
            Ok(Some(body)) if body.content_hash.as_deref() == Some(content_hash.as_str()) => Ok(Body::Stream { reader: body.reader, length }),
            // Gone, or another photo by the name, since it was listed.
            Ok(_) => Err(error(ErrorCode::NotFound, "that photo moved or changed: look at the listing again")),
            Err(e) => Err(error(ErrorCode::Busy, &format!("the cloud storage: {e}")).with("Retry-After", "5")),
        }
    }

    fn original(&self, place: &Place, request: &Request) -> Response {
        let Opened { path, size, tag, from } = match self.file(place, request) {
            Ok(found) => found,
            Err(response) => return response,
        };
        // A range is honoured only against the same content: `If-Range` naming another (or a file that changed since
        // the catalog read it) gets the whole file, never bytes of two versions stitched together.
        let same = request.header("if-range").is_none_or(|asked| tag.as_deref() == Some(asked));
        let range = if same { http::parse_range(request.header("range"), size) } else { http::Range::Whole };
        let (code, start, length) = match range {
            http::Range::Whole => (200, 0, size),
            http::Range::Part(start, length) => (206, start, length),
            http::Range::Unsatisfiable => return Response::text(416, "range not satisfiable\n").with("Content-Range", format!("bytes */{size}")),
        };
        let body = match self.body(from, &path, start, length, code == 200, request.method == "HEAD") {
            Ok(body) => body,
            Err(response) => return response,
        };
        let mut response = Response { code, content_type: content_type(&path), headers: vec![], body }.with("Accept-Ranges", "bytes");
        if code == 206 {
            response = response.with("Content-Range", format!("bytes {start}-{}/{size}", start + length - 1));
        }
        match tag {
            Some(tag) => response.with("ETag", tag),
            None => response,
        }
    }

    /// A page of the library's `.photoflock` files, read now (they change between passes: the Macs write them).
    fn data_listing(&self, root: &Path, request: &Request) -> Response {
        let after = request.query("after").unwrap_or("");
        let limit = request.query("limit").and_then(|l| l.parse::<usize>().ok()).unwrap_or(PAGE).clamp(1, PAGE_LIMIT);
        let files = match data_files(root) {
            Ok(files) => files,
            Err(e) => return error(ErrorCode::Busy, &format!("the library's folder: {e}")),
        };
        let mut entries: Vec<DataEntry> = files.into_iter().filter(|f| f.path.as_str() > after).take(limit + 1).collect();
        let next = (entries.len() > limit).then(|| entries[limit - 1].path.clone());
        entries.truncate(limit);
        Response::json(200, &DataPage { entries, next }.to_json())
    }

    /// One of the library's `.photoflock` files, whole, as it is now.
    fn data(&self, root: &Path, request: &Request) -> Response {
        let Some(path) = request.query("path") else { return error(ErrorCode::BadRequest, "path is required") };
        let not_found = || error(ErrorCode::NotFound, "no such file in the library's .photoflock");
        if !is_served_data(path) {
            return not_found();
        }
        let Some(file) = photos::open_inside(root, path).ok().flatten() else { return not_found() };
        // The name it opened as, checked again: another spelling of a name the check refuses (`CONNEC~1.JSO`, a
        // Windows short name) is still that file.
        let opened = root.canonicalize().ok().zip(photos::path_of(&file)).and_then(|(root, path)| relative_inside(&root, &path));
        if !opened.is_some_and(|path| is_served_data(&path)) {
            return not_found();
        }
        let Some((size, _)) = photos::stamp(&file) else { return not_found() };
        let content_type = if path.ends_with(".json") { "application/json" } else { "application/octet-stream" };
        Response { code: 200, content_type, headers: vec![], body: Body::File { file, start: 0, length: size as u64 } }
    }

    fn preview(&self, place: &Place, request: &Request) -> Response {
        let Opened { path, from, .. } = match self.file(place, request) {
            Ok(found) => found,
            Err(response) => return response,
        };
        // One in the cloud would be downloaded whole for it.
        let (Some(MediaKind::Raw), From::Disk(file)) = (kind_of_path(&path), from) else {
            return error(ErrorCode::NotFound, "no preview: fetch the original");
        };
        let Some(_pass) = self.raw_previews.enter() else {
            return error(ErrorCode::Busy, "making other previews: try again shortly").with("Retry-After", "1");
        };
        let preview = flock_media::thumbnail::preview(&file, photos::PREVIEW_LIMIT);
        match preview {
            Some(jpeg) => Response::new(200, "image/jpeg", jpeg),
            None => error(ErrorCode::NotFound, "no preview in this RAW: fetch the original"),
        }
    }
}

impl Api {
    /// The device a request's token belongs to, or the answer to one that has none here, or may not ask from where it is.
    fn caller(&self, request: &Request) -> Result<Known, Response> {
        let bearer = match request.bearer().map_or(Ok(Bearer::Unknown), |token| self.access.bearer(token)) {
            Err(e) => return Err(error(ErrorCode::Busy, &format!("access list: {e}"))),
            Ok(bearer) => bearer,
        };
        let known = match bearer {
            Bearer::Known(known) => known,
            Bearer::Removed => {
                return Err(error(
                    ErrorCode::Revoked,
                    "this device's access was removed: allow it again on a device that's allowed, or on the server's status page",
                ))
            }
            Bearer::Unknown => {
                return Err(error(ErrorCode::Token, "enrol first, or again: this token isn't one the helper knows").with("WWW-Authenticate", "Bearer"))
            }
        };
        // Away from home, only an allowed device: before anything else is answered, and never counted as one of the
        // devices remote access keeps places for.
        if known.grant.is_none() && !request.peer.is_some_and(is_local) {
            return Err(error(
                ErrorCode::NotApproved,
                "this device works at home, but isn't allowed away from home yet: allow it on a device that is, or on the server's status page",
            ));
        }
        Ok(known)
    }

    /// `Handler::body_limit`; `device` is called as `answer` does, before a body that may take long to arrive.
    /// Only a list of changes is longer than the rest, and only from a device that may send one: checked before any of it
    /// is read, so no one else can have the server hold it in memory.
    pub fn longest_body(&self, request: &Request, most: usize, device: &dyn Fn()) -> Result<usize, Response> {
        if (request.method.as_str(), request.path.as_str()) != ("POST", paths::EDITS) {
            return Ok(most);
        }
        let known = self.caller(request)?;
        device();
        self.edits.permits(&known).map_err(api_error)?;
        Ok(EditsRequest::LONGEST)
    }

    /// Answers a request, calling `device` as soon as it has shown it came from an enrolled device: a token the helper
    /// knows (before the work it asked for, however long that takes), or an enrolment that just made one. Remote access
    /// (`remote.rs`) tells strangers from devices by it, so it's decided by the same token check that guards the
    /// routes, never by what a request merely carries.
    pub fn answer(&self, request: &Request, device: &dyn Fn()) -> Response {
        let method = request.method.as_str();
        let path = request.path.as_str();
        match (method, path) {
            ("GET", paths::HELLO) => return self.hello(request),
            ("POST", paths::ENROL) => {
                let response = self.enrol(request);
                if response.code == 200 {
                    device();
                }
                return response;
            }
            _ => {}
        }
        let folder_route = paths::parse_folder(path);
        let route = match folder_route {
            Some((_, FolderRoute::Original)) => matches!(method, "GET" | "HEAD"),
            Some(_) => method == "GET",
            None => matches!(
                (method, path),
                ("GET", paths::INFO | paths::DEVICES)
                    | (
                        "POST",
                        paths::THUMBNAILS
                            | paths::PREVIEWS
                            | paths::CONSOLE
                            | paths::PAIRING
                            | paths::REMOTE_PROOF
                            | paths::DEVICE_PROOF
                            | paths::DEVICES_ALLOW
                            | paths::DEVICES_REMOVE
                            | paths::DEVICES_REVIEWED
                            | paths::DEVICES_EDITS
                            | paths::EDITS
                    )
            ),
        };
        if !route {
            return error(ErrorCode::NotFound, "no such route");
        }
        let known = match self.caller(request) {
            Ok(known) => known,
            Err(refusal) => return refusal,
        };
        device();
        if let Some((folder, route)) = folder_route {
            // There can be several Inboxes: a request says which, so one is never answered with another's photos.
            let inbox = match folder {
                Folder::Inbox => match request.query(paths::INBOX_QUERY) {
                    None => return error(ErrorCode::BadRequest, "inbox is required: the ID of one that info lists"),
                    Some(id) => self.inboxes.get(id),
                },
                _ => None,
            };
            let Some(served) = inbox.as_ref().map(|inbox| self.inbox(inbox)).or_else(|| self.served(folder)) else {
                return error(ErrorCode::NotFound, &format!("this helper doesn't serve the {} folder", folder.as_str()));
            };
            return match (route, &self.library_data) {
                (FolderRoute::Listing, _) => self.listing(&served, request),
                (FolderRoute::Original, _) => self.original(&served, request),
                (FolderRoute::Preview, _) => self.preview(&served, request),
                (FolderRoute::DataListing | FolderRoute::Data, Some(root)) if served.paired_only && !mirrors_the_library(&served, root) => {
                    error(ErrorCode::NotFound, "the library's .photoflock isn't served here: the mirror doesn't hold this library")
                }
                (FolderRoute::DataListing, Some(root)) => self.data_listing(root, request),
                (FolderRoute::Data, Some(root)) => self.data(root, request),
                (FolderRoute::DataListing | FolderRoute::Data, None) => error(ErrorCode::NotFound, "the library's .photoflock isn't served here"),
            };
        }
        match path {
            paths::INFO => self.info(known),
            paths::THUMBNAILS => self.thumbnails(request),
            paths::PREVIEWS => self.previews(request),
            paths::REMOTE_PROOF => self.remote_proof(request),
            paths::DEVICE_PROOF => self.device_proof(&known, request),
            paths::EDITS => self.file_edits(&known, request),
            _ => self.manage(known, request),
        }
    }
}

impl Handler for Api {
    fn handle(&self, request: &Request) -> Response {
        self.answer(request, &|| {})
    }

    fn body_limit(&self, request: &Request, most: usize) -> Result<usize, Response> {
        self.longest_body(request, most, &|| {})
    }

    fn common_headers(&self) -> &'static str {
        "X-Content-Type-Options: nosniff\r\n"
    }
}

/// Serves the API over TLS on `address` until the process ends.
pub fn start(api: Arc<Api>, tls: Arc<rustls::ServerConfig>, address: std::net::SocketAddr) -> std::io::Result<std::net::SocketAddr> {
    let listener = std::net::TcpListener::bind(address)?;
    http::accept(listener, &LIMITS, move |stream| {
        if let Ok(tls) = crate::tls::wrap(&tls, stream) {
            let _ = http::serve_connection(tls, api.as_ref(), &LIMITS);
        }
    })
}

/// The API, running.
pub struct Running {
    pub address: std::net::SocketAddr,
    pub fingerprint: String,
    pub access: Arc<Access>,
    pub keys: Arc<Keys>,
    /// Kept for as long as the advertisement should last.
    pub bonjour: Option<mdns_sd::ServiceDaemon>,
    /// The API over iroh, when remote access is on and started.
    pub remote: Option<crate::remote::Running>,
}

/// Starts the helper's HTTPS API: its certificate, key and access list, the device file saying how to reach it, the
/// key's schedule (checked every minute, whatever a pass is doing), and Bonjour. `log` gets what's worth a line.
pub fn start_for(helper: &mut crate::Helper, address: std::net::SocketAddr, console: Option<Console>, log: fn(&str)) -> Result<Running, String> {
    let config = helper.config.clone();
    let identity = crate::tls::load_or_create(&config.data)?;
    let keys = Arc::new(Keys::open(
        &helper.id,
        helper.store.clone(),
        &config.data,
        config.auto_connect,
        config.key_rotation,
        config.key_grace,
        helper.clock(),
    )?);
    let access = Arc::new(Access::open(&config.data.join("access.sqlite"), helper.clock()).map_err(|e| format!("access list: {e}"))?);
    let roots = config.served();
    let folders = roots
        .iter()
        // Each Inbox has a catalog of its own.
        .filter(|(folder, _)| *folder != Folder::Inbox)
        .map(|(folder, root)| {
            let catalog =
                Catalog::open_reader(&config.data.join(crate::catalog_file(folder))).map_err(|e| format!("{} catalog: {e}", folder.as_str()))?;
            let paired_only = folder == Folder::Library && config.uses_dropbox();
            Ok(Served { folder, root: root.to_path_buf(), catalog: std::sync::Mutex::new(catalog), paired_only })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let library_data = config.served_library_data();
    let thumbnails = match &helper.thumbnails {
        Some(t) => t.clone(),
        None => Arc::new(crate::thumbs::Thumbnails::open(&config.data.join("thumbs.sqlite")).map_err(|e| format!("thumbnails: {e}"))?),
    };
    helper.status.security_code(flock_protocol::security_code(&identity.fingerprint));
    let remote_key = config.remote.as_ref().map(|_| crate::remote::secret_key(&config.data));
    let edits = Arc::new(Edits::new(&helper.id, helper.library.clone(), access.clone(), helper.clock()));
    let api = Arc::new(Api {
        fingerprint: identity.fingerprint.clone(),
        remote_key: remote_key.as_ref().and_then(|key| key.as_ref().ok().cloned()),
        helper: helper.id.clone(),
        name: config.name.clone(),
        folders,
        inboxes: helper.inboxes.clone(),
        serves_inboxes: config.inbox != inboxes::InboxSetting::Off,
        store: helper.store.clone(),
        library_data,
        thumbnails,
        previews: helper.previews.clone(),
        access: access.clone(),
        edits: edits.clone(),
        keys: keys.clone(),
        pairing: PairingKeys::new(helper.clock()),
        status: helper.status.clone(),
        raw_previews: http::Gate::new(RAW_PREVIEWS_AT_ONCE),
        preview_batches: http::Gate::new(PREVIEW_BATCHES_AT_ONCE),
        console,
    });
    let bound = start(api.clone(), identity.config.clone(), address).map_err(|e| format!("{address}: {e}"))?;
    // Remote access: the same API over iroh. Started before the device file is written, so the file says how to
    // reach it; a failure leaves it out and the API at home as it is.
    let remote = config.remote.as_ref().zip(remote_key).and_then(|(remote, key)| {
        let started = key.and_then(|key| {
            let described = crate::remote::describe(&key, remote);
            crate::remote::start(api.clone(), key, remote, log).map(|running| (running, described))
        });
        match started {
            Ok((running, described)) => {
                log(&format!(
                    "remote access on: endpoint {} through {}",
                    running.id,
                    if described.relays.is_empty() { "no relay (direct paths only)".to_string() } else { described.relays.join(", ") },
                ));
                Some((running, described))
            }
            Err(e) => {
                log(&format!("remote access not started: {e}"));
                None
            }
        }
    });
    let (remote, described) = remote.unzip();
    let addresses = if config.addresses.is_empty() { crate::config::local_addresses(bound.port()) } else { config.addresses.clone() };
    if addresses.is_empty() || addresses.iter().all(|a| a.starts_with("172.")) {
        log("devices may not reach the API: set PHOTOFLOCK_ADDRESSES to this machine's LAN address and the published port (e.g. 192.168.1.20:8788)");
    }
    let bonjour = match config.bonjour {
        true => match crate::bonjour::advertise(&config.name, &helper.id, bound.port()) {
            Ok(daemon) => Some(daemon),
            Err(e) => {
                log(&format!("Bonjour not started: {e}"));
                None
            }
        },
        false => None,
    };
    let connection = flock_protocol::Connection {
        addresses: addresses.clone(),
        bonjour: bonjour.as_ref().map(|_| config.name.clone()),
        fingerprint: identity.fingerprint.clone(),
        protocols: flock_protocol::PROTOCOLS.to_vec(),
        remote: described,
    };
    helper.connection = Some(connection.to_json());
    // With Dropbox not connected yet, the device file waits for the tick below to find it connected.
    if helper.library.is_ready() {
        helper.record_self()?;
    }
    log(&format!(
        "API on https://{bound}/ (certificate {}, devices reach it at {}); automatic connection {}",
        &identity.fingerprint[..16],
        addresses.join(", "),
        if config.auto_connect { "on" } else { "off" }
    ));
    // The key's schedule: made, rotated when due, kept published, and the device file that says how to reach the API
    // kept current. Checked every minute, whatever the pass is doing, so a library connected meanwhile (Dropbox, on
    // the status page) gets both within a minute. With no library ready, both wait.
    let ticking = keys.clone();
    let status = helper.status.clone();
    let clock = helper.clock();
    let library = helper.library.clone();
    let link = helper.link.clone();
    let (id, name, kind, described) = (helper.id.clone(), config.name.clone(), config.device_kind, helper.connection.clone());
    // The library the device file was last written to (`Library::generation`): once for each one put in place.
    let recorded = std::sync::atomic::AtomicU64::new(0);
    // `first`: the tick made as the helper starts, before the status page is up, which asks nothing of Dropbox (the
    // pass that follows, and the next tick, find the library).
    let tick = move |first: bool| {
        if let (Some(link), false) = (&link, first) {
            link.retry();
        }
        let generation = library.generation();
        let Some(store) = library.pinned() else { return };
        let problem = |what: String| {
            log(&what);
            status.problem(clock(), what);
        };
        if recorded.load(std::sync::atomic::Ordering::SeqCst) != generation {
            match flock_store::devices::record_self(store.as_ref(), &id, &name, kind, crate::VERSION, described.as_ref(), clock()) {
                Ok(_) => recorded.store(generation, std::sync::atomic::Ordering::SeqCst),
                Err(e) => problem(format!("device file: {e}")),
            }
        }
        match ticking.tick() {
            Ok(Some(what)) => log(what),
            Ok(None) => {}
            Err(e) => problem(format!("connection key: {e}")),
        }
        if !first {
            match edits.retire() {
                Ok(0) => {}
                Ok(_) => log("withdrew what removed devices still asked for"),
                Err(e) => problem(format!("removed devices' changes: {e}")),
            }
        }
    };
    tick(true);
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        tick(false);
    });
    Ok(Running { address: bound, fingerprint: identity.fingerprint, access, keys, bonjour, remote })
}

#[cfg(test)]
mod local_peer_tests {
    use super::*;

    #[test]
    fn only_this_machine_and_the_home_network_are_local() {
        let ip = |a: &str| Peer::Ip(a.parse().unwrap());
        for local in [
            "127.0.0.1",
            "10.0.0.5",
            "172.17.0.1",
            "192.168.1.20",
            "169.254.3.4",
            "100.64.0.1",
            "100.101.102.103",
            "::1",
            "fd12::1",
            "fe80::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_local(ip(local)), "{local}");
        }
        for remote in ["8.8.8.8", "100.63.255.255", "100.128.0.1", "2001:db8::1", "2606:4700::1", "::ffff:8.8.8.8"] {
            assert!(!is_local(ip(remote)), "{remote}");
        }
        assert!(!is_local(Peer::Key([0; 32])), "remote access");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_proof_says_where_it_was_asked_from() {
        let ip = |text: &str| Some(Peer::Ip(text.parse().unwrap()));
        let key = "07".repeat(32);
        for key in [None, Some(key.as_str())] {
            assert_eq!(asked_from(ip("192.168.1.20"), key), Ok(AskedFrom::Home));
            assert!(asked_from(ip("8.8.8.8"), key).is_err());
            assert!(asked_from(ip("2001:db8::1"), key).is_err());
            assert!(asked_from(None, key).is_err());
        }
        assert_eq!(asked_from(Some(Peer::Key([7; 32])), Some(&key)), Ok(AskedFrom::Away));
        assert!(asked_from(Some(Peer::Key([8; 32])), Some(&key)).is_err());
        assert!(asked_from(Some(Peer::Key([7; 32])), None).is_err());
    }

    #[test]
    fn the_enrolment_key_and_a_sync_clients_copies_of_it_are_never_served() {
        for refused in
            ["helpers/h/connect.json", "helpers/h/Connect.JSON", "helpers/h/connect (conflicted copy).json", "helpers/h/connect_Conflict.json"]
        {
            assert!(!is_served_data(refused), "{refused}");
        }
        assert!(is_served_data("devices/h.json") && is_served_data("settings/people.json"));
    }

    #[test]
    fn a_mirrors_photoflock_is_served_only_while_it_holds_the_library_read_through_the_cloud() {
        let temp = std::env::temp_dir().join(format!("photoflock-mirror-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(temp.join(".photoflock")).unwrap();
        let path = temp.join("library.sqlite");
        Catalog::open(&path).unwrap().set_state(crate::LIBRARY_ID_STATE, Some("9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d")).unwrap();
        let catalog = Mutex::new(Catalog::open_reader(&path).unwrap());
        let served = Place { folder: Folder::Library, catalog: &catalog, paired_only: true, at: At::Disk(&temp) };
        let data = temp.join(".photoflock");
        assert!(!mirrors_the_library(&served, &data), "no library.json yet");
        let write = |id: &str| {
            let value = flock_format::json::Json::parse(format!(r#"{{"libraryID":"{id}"}}"#).as_bytes()).unwrap();
            let envelope = flock_format::envelope::Envelope::new("library", "library", 1, 0, "mac", value);
            std::fs::write(data.join("library.json"), envelope.encode()).unwrap();
        };
        write("0b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d");
        assert!(!mirrors_the_library(&served, &data), "another library");
        write("9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d");
        assert!(mirrors_the_library(&served, &data));
        let _ = std::fs::remove_dir_all(&temp);
    }
}
