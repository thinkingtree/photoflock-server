//! The API's requests, with the token handled: a device enrols when it has no token (or one the server no longer
//! knows), at home, and sends its token with everything else.

use crate::transport::{Exchanged, Request, Transport};
use crate::{ClientError, Result};
use flock_protocol::http1::{Answer, ExchangeError};
use flock_protocol::messages::{
    decode_previews, ApiError, ConnectKey, ConsoleLink, DataEntry, DataPage, DeviceProof, DeviceProofRequest, EditsFiled, EditsRequest, EnrolRequest,
    Enrolled, ErrorCode, Hello, Info, ListingEntry, ListingPage, PairingCode, PairingKey, PreviewHeader, PreviewsRequest, ServedFolder,
    ThumbnailsRequest,
};
use flock_protocol::paths::{self, FolderRoute};
use flock_protocol::{frame, match_protocols, Folder, ProtocolMatch, PROTOCOLS};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};

/// Where the device finds the server's connection key: its library's `helpers/<id>/connect.json`, read again each time
/// (the server replaces it daily).
pub trait KeySource: Send + Sync {
    /// The current key, or None when there's none to read (automatic connection is off, or the library hasn't synced).
    /// Called while the client is enrolling: it must not call the client.
    fn key(&self) -> Option<ConnectKey>;
}

impl<F: Fn() -> Option<ConnectKey> + Send + Sync> KeySource for F {
    fn key(&self) -> Option<ConnectKey> {
        self()
    }
}

/// A folder a server serves: the Archive or the library, or one of its Inboxes by its ID (`ServedInbox.id`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Served {
    Archive,
    Library,
    Inbox(String),
}

impl Served {
    pub fn folder(&self) -> Folder {
        match self {
            Served::Archive => Folder::Archive,
            Served::Library => Folder::Library,
            Served::Inbox(_) => Folder::Inbox,
        }
    }

    /// What the server says of it.
    pub fn found(&self, info: &Info) -> Option<ServedFolder> {
        match self {
            Served::Inbox(id) => info.inboxes().find(|(_, inbox)| inbox.id == *id).map(|(folder, _)| folder.clone()),
            other => info.folder(other.folder()).cloned(),
        }
    }

    /// A route's path, to which the caller adds its query.
    fn target(&self, route: FolderRoute) -> String {
        let path = paths::folder(self.folder(), route);
        match self {
            Served::Inbox(id) => format!("{path}?{}={}&", paths::INBOX_QUERY, flock_format::percent::encode(id)),
            _ => format!("{path}?"),
        }
    }
}

/// A folder's whole listing, and the generation it's of.
#[derive(Clone, Debug, PartialEq)]
pub struct Listing {
    pub generation: i64,
    pub entries: Vec<ListingEntry>,
}

/// Bytes of a file, and the whole file's size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Original {
    pub data: Vec<u8>,
    pub total: u64,
}

/// A preview: its sizes and where it came from, and the JPEG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub header: PreviewHeader,
    pub jpeg: Vec<u8>,
}

/// A page's size when listing.
const PAGE: usize = 5000;

/// The most of a file read whole (`original` without a range); read anything larger by range.
pub const WHOLE_FILE_LIMIT: usize = 256 << 20;

/// One server, from one device. Keep one per server for the whole process: each device ID has one token at a time, so
/// two clients would enrol over each other.
pub struct Client {
    transport: Arc<dyn Transport>,
    device: String,
    name: String,
    kind: Option<String>,
    keys: Option<Arc<dyn KeySource>>,
    token: Mutex<Option<String>>,
    /// Held while enrolling, so requests waiting on a token don't each enrol, and enrolments don't cross.
    enrolling: Mutex<()>,
}

impl Client {
    /// `device` is this device's own ID and `name` what the server's status page calls it. `token` is one it was given
    /// before (kept by the caller, `token()`), and `keys` where to read the connection key when it needs one (None for
    /// a device that can't read the library and pairs instead).
    pub fn new(transport: Arc<dyn Transport>, device: &str, name: &str, token: Option<String>, keys: Option<Arc<dyn KeySource>>) -> Client {
        Client { transport, device: device.into(), name: name.into(), kind: None, keys, token: Mutex::new(token), enrolling: Mutex::new(()) }
    }

    /// Says what sort of device this is when it enrols (`flock_protocol::DEVICE_KINDS`), for the person allowing it.
    pub fn of_kind(self, kind: &str) -> Client {
        Client { kind: Some(kind.into()), ..self }
    }

    /// The token to keep for next time, once enrolled.
    pub fn token(&self) -> Option<String> {
        lock(&self.token).clone()
    }

    /// Who the server is, the protocols it speaks, and a nonce. An error when there's no protocol in common.
    pub fn hello(&self) -> Result<Hello> {
        let hello = decode(Hello::decode(&checked(self.transport.send(&Request::new("GET", paths::HELLO))?.answer)?))?;
        check_protocols(&hello.protocols)?;
        Ok(hello)
    }

    /// Enrols with the library's key (`KeySource`), reading it once more when the server says it's been replaced.
    pub fn enrol(&self) -> Result<String> {
        let _enrolling = lock(&self.enrolling);
        self.enrol_from_library()
    }

    /// Enrols with the one-time key in a pairing code another device showed; from anywhere.
    /// Only with the helper the code names first: each of its `others` has a client of its own to pair.
    pub fn pair(&self, code: &PairingCode) -> Result<String> {
        let _enrolling = lock(&self.enrolling);
        self.enrol_with(&code.connect_key())
    }

    /// `enrol`, with `enrolling` held.
    fn enrol_from_library(&self) -> Result<String> {
        let keys = self.keys.as_ref().ok_or(ClientError::NoKey)?;
        let key = keys.key().ok_or(ClientError::NoKey)?;
        match self.enrol_with(&key) {
            Err(ClientError::Refused(e)) if e.code == ErrorCode::StaleKey => {
                let newer = keys.key().filter(|newer| newer.key_id != key.key_id).ok_or(ClientError::Refused(e))?;
                self.enrol_with(&newer)
            }
            other => other,
        }
    }

    fn enrol_with(&self, key: &ConnectKey) -> Result<String> {
        let hello = self.hello()?;
        // A server that takes it gets an enrolment good only for its certificate, so one passed on to another is refused.
        let request = match self.transport.certificate() {
            Some(certificate) if hello.bound_enrolment => EnrolRequest::bound(key, &hello.nonce, &self.device, &self.name, certificate),
            _ => EnrolRequest::new(key, &hello.nonce, &self.device, &self.name),
        };
        let mut request = Request::new("POST", paths::ENROL).json(&request.of_kind(self.kind.as_deref()).to_json());
        // The token it holds says it's the same device, which then stays allowed.
        if let Some(token) = self.token() {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        let answer = self.transport.send(&request)?.answer;
        // The request is well formed: the server refuses it as a bad request only away from home (by the address it
        // came from, which a forwarded port makes a public one).
        let body = checked(answer).map_err(not_at_home)?;
        let enrolled = decode(Enrolled::decode(&body))?;
        *lock(&self.token) = Some(enrolled.token.clone());
        Ok(enrolled.token)
    }

    /// The current token, enrolling for one when there's none.
    fn current_token(&self) -> Result<String> {
        if let Some(token) = self.token() {
            return Ok(token);
        }
        let _enrolling = lock(&self.enrolling);
        // Another request may have enrolled while this one waited.
        match self.token() {
            Some(token) => Ok(token),
            None => self.enrol_from_library(),
        }
    }

    /// Sends `request` with the token, enrolling once more when the server no longer knows it: at home, and with the
    /// library's key. Away, the token is kept, to be tried again at home.
    fn authorized(&self, request: Request) -> Result<Answer> {
        ok(self.authorized_answer(request)?)
    }

    /// `authorized`, with the answer as it came whatever its status.
    fn authorized_answer(&self, request: Request) -> Result<Answer> {
        let mut retried = false;
        loop {
            let token = self.current_token()?;
            let Exchanged { answer, remote } = self.transport.send(&request.clone().header("Authorization", &format!("Bearer {token}")))?;
            if answer.code != ErrorCode::Token.status() || retried {
                return Ok(answer);
            }
            if self.keys.is_none() {
                return Err(ClientError::NoKey);
            }
            if remote {
                return Err(ClientError::NotAtHome);
            }
            let mut current = lock(&self.token);
            if current.as_deref() == Some(token.as_str()) {
                *current = None;
            }
            retried = true;
        }
    }

    fn get(&self, target: String) -> Result<Vec<u8>> {
        Ok(self.authorized(Request::new("GET", &target))?.body)
    }

    /// What the server serves, and when it last indexed.
    pub fn info(&self) -> Result<Info> {
        let info = decode(Info::decode(&self.get(paths::INFO.into())?))?;
        check_protocols(&info.protocols)?;
        Ok(info)
    }

    /// The whole listing of `folder`, page by page. Started again when the server's catalog changes between pages, a
    /// few times at most; then `Busy`, to try later.
    pub fn listing(&self, folder: &Served) -> Result<Listing> {
        for _ in 0..3 {
            let mut entries = Vec::new();
            let mut after = String::new();
            let mut generation = None;
            loop {
                let page = decode(ListingPage::decode(&self.get(page_target(folder, FolderRoute::Listing, &after))?))?;
                if *generation.get_or_insert(page.generation) != page.generation {
                    break;
                }
                entries.extend(page.entries);
                match page.next {
                    None => return Ok(Listing { generation: page.generation, entries }),
                    Some(next) => after = advanced(&after, next)?,
                }
            }
        }
        Err(ClientError::Refused(ApiError::new(ErrorCode::Busy, "its catalog kept changing while it was listed")))
    }

    /// The library's `.photoflock` files as they are now, when the server serves the library.
    pub fn data_listing(&self) -> Result<Vec<DataEntry>> {
        let mut entries = Vec::new();
        let mut after = String::new();
        loop {
            let page = decode(DataPage::decode(&self.get(page_target(&Served::Library, FolderRoute::DataListing, &after))?))?;
            entries.extend(page.entries);
            match page.next {
                None => return Ok(entries),
                Some(next) => after = advanced(&after, next)?,
            }
        }
    }

    /// One of the library's `.photoflock` files, whole; None when it isn't there.
    pub fn data(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let request = Request::new("GET", &path_target(&Served::Library, FolderRoute::Data, path)).limit(WHOLE_FILE_LIMIT);
        not_found_as_none(self.authorized(request).map(|answer| answer.body))
    }

    /// Grid thumbnails (upright JPEGs) by content SHA-256; a digest the server has none for is left out.
    pub fn thumbnails(&self, digests: &[String]) -> Result<HashMap<String, Vec<u8>>> {
        let mut found = HashMap::new();
        for batch in digests.chunks(ThumbnailsRequest::MAX) {
            let request = ThumbnailsRequest { digests: batch.to_vec() };
            let body = self.authorized(Request::new("POST", paths::THUMBNAILS).json(&request.to_json()))?.body;
            let items = decode(frame::decode(&body))?;
            if items.len() != batch.len() {
                return Err(malformed("thumbnails for other photos than asked"));
            }
            found.extend(batch.iter().cloned().zip(items).filter_map(|(digest, jpeg)| Some((digest, jpeg.filter(|j| !j.is_empty())?))));
        }
        Ok(found)
    }

    /// Previews (upright JPEGs, with their sizes) by content SHA-256; a digest the server has none for is left out.
    pub fn previews(&self, digests: &[String]) -> Result<HashMap<String, Preview>> {
        let mut found = HashMap::new();
        for batch in digests.chunks(PreviewsRequest::MAX) {
            let request = PreviewsRequest { digests: batch.to_vec() };
            let body = self.authorized(Request::new("POST", paths::PREVIEWS).json(&request.to_json()))?.body;
            let items = decode(decode_previews(&body))?;
            if items.len() != batch.len() {
                return Err(malformed("previews for other photos than asked"));
            }
            for (digest, (header, jpeg)) in batch.iter().zip(items) {
                if header.sha256 != *digest {
                    return Err(malformed("previews for other photos than asked"));
                }
                if let (Some(jpeg), Some(_)) = (jpeg, &header.preview) {
                    found.insert(digest.clone(), Preview { header, jpeg });
                }
            }
        }
        Ok(found)
    }

    /// A RAW's largest embedded JPEG; None when it has none.
    pub fn raw_preview(&self, folder: &Served, path: &str) -> Result<Option<Vec<u8>>> {
        not_found_as_none(self.get(path_target(folder, FolderRoute::Preview, path)))
    }

    /// The file's bytes, or those in `range` (fewer at its end, none past it), and the whole file's size. An empty
    /// range asks only for the size. With `sha256` (the listing's), a range is read only from that content: a file
    /// that changed since is `Changed`, never bytes of two versions. A whole file is read up to `WHOLE_FILE_LIMIT`.
    pub fn original(&self, folder: &Served, path: &str, range: Option<Range<u64>>, sha256: Option<&str>) -> Result<Original> {
        let target = path_target(folder, FolderRoute::Original, path);
        let Some(range) = range else {
            let data = self.authorized(Request::new("GET", &target).limit(WHOLE_FILE_LIMIT))?.body;
            return Ok(Original { total: data.len() as u64, data });
        };
        if range.is_empty() {
            let answer = self.authorized(Request::new("HEAD", &target))?;
            let total = answer.header("Content-Length").and_then(|v| v.parse().ok()).ok_or_else(|| malformed("no size for a file"))?;
            return Ok(Original { data: Vec::new(), total });
        }
        let length = usize::try_from(range.end - range.start).map_err(|_| malformed("a range too long to hold"))?;
        let mut request = Request::new("GET", &target).header("Range", &format!("bytes={}-{}", range.start, range.end - 1));
        request = request.limit(length.saturating_add(64 << 10));
        if let Some(sha256) = sha256 {
            request = request.header("If-Range", &format!("\"{sha256}\""));
        }
        let answer = match self.authorized_answer(request) {
            // The whole file instead of a range, too long to take: with `If-Range`, it isn't the content asked for.
            Err(ClientError::Exchange(ExchangeError::TooLong(Some(200)))) if sha256.is_some() => return Err(ClientError::Changed),
            other => other?,
        };
        let total = |answer: &Answer| -> Result<u64> {
            answer
                .header("Content-Range")
                .and_then(|v| v.rsplit('/').next()?.parse().ok())
                .ok_or_else(|| malformed("a range answer without its size"))
        };
        // Past the end (or any range of an empty file): no bytes, and the size.
        if answer.code == 416 {
            return Ok(Original { data: Vec::new(), total: total(&answer)? });
        }
        let answer = ok(answer)?;
        match answer.code {
            206 => Ok(Original { total: total(&answer)?, data: answer.body }),
            // The whole file instead of a range: it isn't the content asked for.
            _ if sha256.is_some() => Err(ClientError::Changed),
            _ => {
                let total = answer.body.len() as u64;
                let (start, end) = (range.start.min(total) as usize, range.end.min(total) as usize);
                Ok(Original { data: answer.body[start..end].to_vec(), total })
            }
        }
    }

    /// Has the server file this device's list of changes in place of the one before (`Info.edits` says whether it may).
    /// Look at `filed` in the answer: when it's false, send the list again from the `revision` it has.
    pub fn file_edits(&self, edits: &EditsRequest) -> Result<EditsFiled> {
        decode(EditsFiled::decode(&self.authorized(Request::new("POST", paths::EDITS).json(&edits.to_json()))?.body))
    }

    /// The server's statement that this device is allowed (`Hello.device_proof` says whether it makes them), for the
    /// service that chose `nonce`. `key`: the endpoint ID this device dials with; None asks what only a device at home gets.
    pub fn device_proof(&self, nonce: &str, key: Option<&str>) -> Result<DeviceProof> {
        let asked = DeviceProofRequest { nonce: nonce.into(), key: key.map(String::from) };
        decode(DeviceProof::decode(&self.authorized(Request::new("POST", paths::DEVICE_PROOF).json(&asked.to_json()))?.body))
    }

    /// A one-time key for another device to enrol with, asked for on the home network only.
    pub fn pairing_key(&self) -> Result<PairingKey> {
        let body =
            self.authorized(Request::new("POST", paths::PAIRING).json(&flock_format::json::ObjectBuilder::new().build())).map_err(not_at_home)?.body;
        decode(PairingKey::decode(&body))
    }

    /// A one-time link that opens the server's status page signed in, for the browser; it expires in minutes.
    pub fn console_link(&self) -> Result<ConsoleLink> {
        let body = self.authorized(Request::new("POST", paths::CONSOLE).json(&flock_format::json::ObjectBuilder::new().build()))?.body;
        decode(ConsoleLink::decode(&body))
    }
}

/// A lock that a panic elsewhere (in a `KeySource` of another language's) doesn't make unusable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The next page's cursor, which must move on: a server that repeats one would be listed forever.
fn advanced(after: &str, next: String) -> Result<String> {
    if next == after {
        return Err(malformed("a listing whose cursor doesn't move on"));
    }
    Ok(next)
}

fn page_target(folder: &Served, route: FolderRoute, after: &str) -> String {
    format!("{}limit={PAGE}&after={}", folder.target(route), flock_format::percent::encode(after))
}

fn path_target(folder: &Served, route: FolderRoute, path: &str) -> String {
    format!("{}path={}", folder.target(route), flock_format::percent::encode(path))
}

fn check_protocols(theirs: &[i64]) -> Result<()> {
    match match_protocols(PROTOCOLS, theirs) {
        ProtocolMatch::Common(_) => Ok(()),
        ProtocolMatch::TheirsOlder => Err(ClientError::ServerOutdated),
        ProtocolMatch::TheirsNewer => Err(ClientError::ClientOutdated),
    }
}

/// The answer, when it's a success; the server's reason otherwise. An answer without one (a HEAD's) is named by its
/// status.
fn ok(answer: Answer) -> Result<Answer> {
    if (200..300).contains(&answer.code) {
        return Ok(answer);
    }
    if let Ok(error) = ApiError::decode(&answer.body) {
        return Err(ClientError::Refused(error));
    }
    let code = match answer.code {
        400 => ErrorCode::BadRequest,
        401 => ErrorCode::Token,
        404 => ErrorCode::NotFound,
        503 => ErrorCode::Busy,
        status => return Err(malformed(&format!("status {status}"))),
    };
    Err(ClientError::Refused(ApiError::new(code, format!("status {}", answer.code))))
}

fn checked(answer: Answer) -> Result<Vec<u8>> {
    ok(answer).map(|answer| answer.body)
}

/// A refusal as a bad request, of a request that's well formed, is the server's way of saying it's done at home only.
fn not_at_home(error: ClientError) -> ClientError {
    match error {
        ClientError::Refused(e) if e.code == ErrorCode::BadRequest => ClientError::NotAtHome,
        other => other,
    }
}

fn not_found_as_none(result: Result<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    match result {
        Ok(body) => Ok(Some(body)),
        Err(ClientError::Refused(e)) if e.code == ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn decode<T>(result: flock_protocol::Result<T>) -> Result<T> {
    result.map_err(|e| malformed(&e.0))
}

fn malformed(what: &str) -> ClientError {
    ClientError::Malformed(what.into())
}
