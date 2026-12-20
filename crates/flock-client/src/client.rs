//! The API's requests, with the token handled: a device enrols when it has no token (or one the server no longer
//! knows), at home, and sends its token with everything else.

use crate::transport::{Request, Response, Transport};
use crate::{ClientError, Result};
use flock_protocol::messages::{
    decode_previews, ApiError, ConnectKey, ConsoleLink, DataEntry, DataPage, EnrolRequest, Enrolled, ErrorCode, Hello, Info, ListingEntry,
    ListingPage, PairingCode, PairingKey, PreviewHeader, PreviewsRequest, ThumbnailsRequest,
};
use flock_protocol::paths::{self, FolderRoute};
use flock_protocol::{frame, match_protocols, Folder, ProtocolMatch, PROTOCOLS};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Mutex;

/// Where the device finds the server's connection key: its library's `helpers/<id>/connect.json`, read again each time
/// (the server replaces it daily).
pub trait KeySource: Send + Sync {
    /// The current key, or None when there's none to read (automatic connection is off, or the library hasn't synced).
    fn key(&self) -> Option<ConnectKey>;
}

impl<F: Fn() -> Option<ConnectKey> + Send + Sync> KeySource for F {
    fn key(&self) -> Option<ConnectKey> {
        self()
    }
}

/// A page's size when listing.
const PAGE: usize = 5000;

/// One server, from one device. Keep one per server for the whole process: each device ID has one token at a time, so
/// two clients would enrol over each other.
pub struct Client {
    transport: Box<dyn Transport>,
    device: String,
    name: String,
    keys: Option<Box<dyn KeySource>>,
    token: Mutex<Option<String>>,
    /// Held while enrolling, so requests waiting on a token don't each enrol.
    enrolling: Mutex<()>,
}

impl Client {
    /// `device` is this device's own ID and `name` what the server's status page calls it. `token` is one it was given
    /// before (kept by the caller, `token()`), and `keys` where to read the connection key when it needs one.
    pub fn new(transport: Box<dyn Transport>, device: &str, name: &str, token: Option<String>, keys: Option<Box<dyn KeySource>>) -> Client {
        Client { transport, device: device.into(), name: name.into(), keys, token: Mutex::new(token), enrolling: Mutex::new(()) }
    }

    /// The token to keep for next time, once enrolled.
    pub fn token(&self) -> Option<String> {
        self.token.lock().unwrap().clone()
    }

    /// Who the server is, the protocols it speaks, and a nonce. An error when there's no protocol in common.
    pub fn hello(&self) -> Result<Hello> {
        let hello = decode(Hello::decode(&checked(self.transport.send(&Request::new("GET", paths::HELLO))?)?))?;
        check_protocols(&hello.protocols)?;
        Ok(hello)
    }

    /// Enrols with the library's key (`KeySource`), reading it once more when the server says it's been replaced.
    pub fn enrol(&self) -> Result<String> {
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

    /// Enrols with the one-time key in a pairing code another device showed.
    pub fn pair(&self, code: &PairingCode) -> Result<String> {
        self.enrol_with(&code.connect_key())
    }

    fn enrol_with(&self, key: &ConnectKey) -> Result<String> {
        if self.transport.is_remote() && !key.key_id.starts_with(flock_protocol::messages::PAIRING_PREFIX) {
            return Err(ClientError::EnrolAtHome);
        }
        let hello = self.hello()?;
        let request = EnrolRequest::new(key, &hello.nonce, &self.device, &self.name);
        let answer = self.transport.send(&Request::new("POST", paths::ENROL).json(&request.to_json()))?;
        let enrolled = decode(Enrolled::decode(&checked(answer)?))?;
        *self.token.lock().unwrap() = Some(enrolled.token.clone());
        Ok(enrolled.token)
    }

    /// The current token, enrolling for one when there's none.
    fn current_token(&self) -> Result<String> {
        if let Some(token) = self.token() {
            return Ok(token);
        }
        let _enrolling = self.enrolling.lock().unwrap();
        // Another request may have enrolled while this one waited.
        match self.token() {
            Some(token) => Ok(token),
            None => self.enrol(),
        }
    }

    /// Sends `request` with the token, enrolling once more when the server no longer knows it (at home only: away,
    /// the token is kept, to be tried again at home).
    fn authorized(&self, request: Request) -> Result<Response> {
        for attempt in 0..2 {
            let token = self.current_token()?;
            let answer = self.transport.send(&request.clone().header("Authorization", &format!("Bearer {token}")))?;
            if answer.status == ErrorCode::Token.status() && attempt == 0 {
                if self.transport.is_remote() {
                    return Err(ClientError::EnrolAtHome);
                }
                let mut current = self.token.lock().unwrap();
                if current.as_deref() == Some(token.as_str()) {
                    *current = None;
                }
                continue;
            }
            return ok(answer);
        }
        Err(ClientError::Refused(ApiError::new(ErrorCode::Token, "the server keeps refusing this device's token")))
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

    /// The whole listing of `folder`, page by page, and its generation. Started again when the server's catalog
    /// changes between pages, a few times at most.
    pub fn listing(&self, folder: Folder) -> Result<(i64, Vec<ListingEntry>)> {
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
                    Some(next) => after = next,
                    None => return Ok((page.generation, entries)),
                }
            }
        }
        Err(ClientError::Malformed("its catalog kept changing while it was listed".into()))
    }

    /// The library's `.photoflock` files as they are now, when the server serves the library.
    pub fn data_listing(&self) -> Result<Vec<DataEntry>> {
        let mut entries = Vec::new();
        let mut after = String::new();
        loop {
            let page = decode(DataPage::decode(&self.get(page_target(Folder::Library, FolderRoute::DataListing, &after))?))?;
            entries.extend(page.entries);
            match page.next {
                Some(next) => after = next,
                None => return Ok(entries),
            }
        }
    }

    /// One of the library's `.photoflock` files, whole; None when it isn't there.
    pub fn data(&self, path: &str) -> Result<Option<Vec<u8>>> {
        not_found_as_none(self.get(path_target(Folder::Library, FolderRoute::Data, path)))
    }

    /// Grid thumbnails (upright JPEGs) by content SHA-256; a digest the server has none for is left out.
    pub fn thumbnails(&self, digests: &[String]) -> Result<HashMap<String, Vec<u8>>> {
        let mut found = HashMap::new();
        for batch in digests.chunks(ThumbnailsRequest::MAX) {
            let request = ThumbnailsRequest { digests: batch.to_vec() };
            let body = self.authorized(Request::new("POST", paths::THUMBNAILS).json(&request.to_json()))?.body;
            let items = decode(frame::decode(&body))?;
            if items.len() != batch.len() {
                return Err(ClientError::Malformed("thumbnails for other photos than asked".into()));
            }
            found.extend(batch.iter().cloned().zip(items).filter_map(|(digest, jpeg)| Some((digest, jpeg.filter(|j| !j.is_empty())?))));
        }
        Ok(found)
    }

    /// Previews (upright JPEGs, with their sizes) by content SHA-256; a digest the server has none for is left out.
    pub fn previews(&self, digests: &[String]) -> Result<HashMap<String, (PreviewHeader, Vec<u8>)>> {
        let mut found = HashMap::new();
        for batch in digests.chunks(PreviewsRequest::MAX) {
            let request = PreviewsRequest { digests: batch.to_vec() };
            let body = self.authorized(Request::new("POST", paths::PREVIEWS).json(&request.to_json()))?.body;
            let items = decode(decode_previews(&body))?;
            if items.len() != batch.len() {
                return Err(ClientError::Malformed("previews for other photos than asked".into()));
            }
            for (digest, (header, jpeg)) in batch.iter().zip(items) {
                if header.sha256 != *digest {
                    return Err(malformed("previews for other photos than asked"));
                }
                if let (Some(jpeg), Some(_)) = (jpeg, &header.preview) {
                    found.insert(digest.clone(), (header, jpeg));
                }
            }
        }
        Ok(found)
    }

    /// A RAW's largest embedded JPEG; None when it has none.
    pub fn raw_preview(&self, folder: Folder, path: &str) -> Result<Option<Vec<u8>>> {
        not_found_as_none(self.get(path_target(folder, FolderRoute::Preview, path)))
    }

    /// The file's bytes, or those in `range` (fewer at its end), and the whole file's size. An empty range asks only
    /// for the size.
    pub fn original(&self, folder: Folder, path: &str, range: Option<Range<u64>>) -> Result<(Vec<u8>, u64)> {
        let target = path_target(folder, FolderRoute::Original, path);
        let Some(range) = range else {
            let body = self.get(target)?;
            let size = body.len() as u64;
            return Ok((body, size));
        };
        if range.is_empty() {
            let answer = self.authorized(Request::new("HEAD", &target))?;
            let size = answer.header("Content-Length").and_then(|v| v.parse().ok()).ok_or_else(|| malformed("no size for a file"))?;
            return Ok((Vec::new(), size));
        }
        let answer = self.authorized(Request::new("GET", &target).header("Range", &format!("bytes={}-{}", range.start, range.end - 1)))?;
        if answer.status == 206 {
            let total = answer
                .header("Content-Range")
                .and_then(|v| v.rsplit('/').next()?.parse().ok())
                .ok_or_else(|| malformed("a partial answer without its range"))?;
            return Ok((answer.body, total));
        }
        // The whole file (a range it didn't take): the part asked for.
        let total = answer.body.len() as u64;
        let start = range.start.min(total) as usize;
        let end = range.end.min(total) as usize;
        Ok((answer.body[start..end].to_vec(), total))
    }

    /// A one-time key for another device to enrol with, asked for on the home network only.
    pub fn pairing_key(&self) -> Result<PairingKey> {
        if self.transport.is_remote() {
            return Err(ClientError::EnrolAtHome);
        }
        let body = self.authorized(Request::new("POST", paths::PAIRING).json(&flock_format::json::ObjectBuilder::new().build()))?.body;
        decode(PairingKey::decode(&body))
    }

    /// A one-time link that opens the server's status page signed in, for the browser; it expires in minutes.
    pub fn console_link(&self) -> Result<ConsoleLink> {
        let body = self.authorized(Request::new("POST", paths::CONSOLE).json(&flock_format::json::ObjectBuilder::new().build()))?.body;
        decode(ConsoleLink::decode(&body))
    }
}

fn page_target(folder: Folder, route: FolderRoute, after: &str) -> String {
    format!("{}?limit={PAGE}&after={}", paths::folder(folder, route), flock_format::percent::encode(after))
}

fn path_target(folder: Folder, route: FolderRoute, path: &str) -> String {
    format!("{}?path={}", paths::folder(folder, route), flock_format::percent::encode(path))
}

fn check_protocols(theirs: &[i64]) -> Result<()> {
    match match_protocols(PROTOCOLS, theirs) {
        ProtocolMatch::Common(_) => Ok(()),
        ProtocolMatch::TheirsOlder => Err(ClientError::ServerOutdated),
        ProtocolMatch::TheirsNewer => Err(ClientError::ClientOutdated),
    }
}

/// The answer, when it's a success; the server's reason otherwise.
fn ok(answer: Response) -> Result<Response> {
    if (200..300).contains(&answer.status) {
        return Ok(answer);
    }
    match ApiError::decode(&answer.body) {
        Ok(error) => Err(ClientError::Refused(error)),
        Err(_) => Err(malformed(&format!("status {}", answer.status))),
    }
}

fn checked(answer: Response) -> Result<Vec<u8>> {
    ok(answer).map(|answer| answer.body)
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
