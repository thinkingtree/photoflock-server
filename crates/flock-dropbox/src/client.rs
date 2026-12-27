//! Dropbox's HTTP API, as much of it as a `.photoflock` folder needs: download, upload, delete, list, metadata, and
//! watching a folder for changes (a cursor, then `list_folder/longpoll` on `notify.dropboxapi.com`).
//!
//! **Tokens.** The client holds the long-lived refresh token and asks for a short-lived access token when it has
//! none or the one it has is about to run out (or Dropbox calls it expired), then retries once. A refresh Dropbox
//! refuses (`invalid_grant`: revoked, or the app disconnected) is [`Error::Unauthorized`]: connecting again is the only
//! way on. Neither token is ever put in an error or a log line.
//!
//! **Retries.** Dropbox answers 429 (too many requests, or a write to the same folder at once) and 503 with a
//! `Retry-After`, which is honoured; other 5xx answers and network failures are retried after 1, 2, 4… seconds. Each
//! call gives up after a few attempts with [`Error::Unavailable`], and the helper tries again on its next tick or pass.

use crate::{header_json, percent_encode, Error, Result};
use flock_format::json::{Json, ObjectBuilder};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where the API is. Tests point these at a server of their own.
#[derive(Clone, Debug)]
pub struct Endpoints {
    /// RPC calls and the token endpoint: `https://api.dropboxapi.com`.
    pub api: String,
    /// Uploads and downloads: `https://content.dropboxapi.com`.
    pub content: String,
    /// The page a person signs in on: `https://www.dropbox.com/oauth2/authorize`.
    pub authorize: String,
    /// Long polls for a folder's changes (no token sent): `https://notify.dropboxapi.com`.
    pub notify: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            api: "https://api.dropboxapi.com".into(),
            content: "https://content.dropboxapi.com".into(),
            authorize: "https://www.dropbox.com/oauth2/authorize".into(),
            notify: "https://notify.dropboxapi.com".into(),
        }
    }
}

/// How an upload treats a file already at the path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteMode {
    /// Only where nothing is: [`Error::Conflict`] otherwise.
    Add,
    /// Replaces whatever is there.
    Overwrite,
    /// Only while the file is still this revision: [`Error::Conflict`] otherwise.
    Update(String),
}

/// A file or folder, as Dropbox lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub folder: bool,
    pub name: String,
    pub path_display: String,
    pub path_lower: String,
    /// A file's revision.
    pub rev: Option<String>,
    pub size: Option<u64>,
    /// When the file reached Dropbox (seconds), which no client can set.
    pub server_modified: Option<i64>,
    /// The modification time the uploading client gave (seconds): what the Dropbox client and Cloud Sync set a synced
    /// copy's modification time to.
    pub client_modified: Option<i64>,
    /// Dropbox's content hash, as hex.
    pub content_hash: Option<String>,
}

impl Metadata {
    fn from_json(json: &Json) -> Option<Metadata> {
        let tag = json.get(".tag").and_then(Json::as_str)?;
        if tag != "file" && tag != "folder" {
            return None;
        }
        let text = |key: &str| json.get(key).and_then(Json::as_str).map(String::from);
        Some(Metadata {
            folder: tag == "folder",
            name: text("name")?,
            path_display: text("path_display")?,
            path_lower: text("path_lower")?,
            rev: text("rev"),
            size: json.get("size").and_then(Json::as_i64).and_then(|s| u64::try_from(s).ok()),
            server_modified: json.get("server_modified").and_then(Json::as_str).and_then(flock_format::time::parse_iso8601),
            client_modified: json.get("client_modified").and_then(Json::as_str).and_then(flock_format::time::parse_iso8601),
            content_hash: text("content_hash"),
        })
    }
}

/// How long to wait between attempts, and how many to make.
#[derive(Clone, Copy, Debug)]
pub struct Retry {
    pub attempts: u32,
    /// The first wait after a failure with no `Retry-After`; doubled each time.
    pub first_wait: Duration,
    /// The longest wait honoured from a `Retry-After`.
    pub longest_wait: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry { attempts: 5, first_wait: Duration::from_secs(1), longest_wait: Duration::from_secs(60) }
    }
}

/// The largest file one upload call takes (Dropbox's limit is 150 MB); a `.photoflock` file is far smaller.
pub const UPLOAD_LIMIT: usize = 150 * 1024 * 1024;
/// The largest answer read.
const READ_LIMIT: u64 = 200 * 1024 * 1024;
/// How long a download waits for Dropbox to start answering (its body then takes as long as it takes).
const DOWNLOAD_WAIT: Duration = Duration::from_secs(120);
/// A small JPEG of a file, with the metadata of the file it was made of.
pub type Picture = (Metadata, Vec<u8>);

/// The most pictures one `pictures` call may ask for (Dropbox's limit).
pub const PICTURES_AT_ONCE: usize = 25;
/// How long someone opening a photo waits for Dropbox to start answering.
const OPEN_WAIT: Duration = Duration::from_secs(30);
/// How much of a file being opened is asked for first (its start is wanted soon), and at a time after that.
const FIRST_PIECE: u64 = 512 * 1024;
const PIECE: u64 = 4 * 1024 * 1024;
/// How often a piece is asked for while Dropbox asks to wait or can't be reached, and the longest wait between: someone is
/// waiting for the photo. The first is asked for less often, since nothing of the file was handed on yet.
const PIECE_ATTEMPTS: u32 = 5;
const FIRST_ATTEMPTS: u32 = 2;
const PIECE_WAIT: Duration = Duration::from_secs(15);
/// The slowest a download may arrive at on average before it's given up (and tried again): a quarter of a megabyte a
/// second, so a body that stops arriving can't hold a pass for ever.
const DOWNLOAD_RATE: u64 = 256 * 1024;

/// A file being handed on (`Client::open`): the piece at hand, and where the next starts.
struct Pieces {
    client: std::sync::Arc<Client>,
    path: String,
    content_hash: Option<String>,
    data: std::io::Cursor<Vec<u8>>,
    next: u64,
    end: u64,
}

impl std::io::Read for Pieces {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        if self.data.position() >= self.data.get_ref().len() as u64 && self.next < self.end {
            let range = self.next..self.end.min(self.next + PIECE);
            let (meta, data) = self
                .client
                .piece(&self.path, range, PIECE_ATTEMPTS)
                .map_err(|e| std::io::Error::other(e.to_string()))?
                .ok_or(std::io::ErrorKind::NotFound)?;
            if meta.content_hash != self.content_hash || data.is_empty() {
                return Err(std::io::Error::other("the file changed while it was read"));
            }
            self.next += data.len() as u64;
            self.data = std::io::Cursor::new(data);
        }
        self.data.read(into)
    }
}

/// Where a download goes, how large it's listed as (for how long it may take), and the flag that stops it part way.
#[derive(Clone, Copy)]
pub struct Sink<'a> {
    pub file: &'a std::fs::File,
    pub size: u64,
    pub stop: &'a std::sync::atomic::AtomicBool,
}

impl Sink<'_> {
    /// How long the whole body may take.
    fn wait(&self) -> Duration {
        DOWNLOAD_WAIT + Duration::from_secs(self.size / DOWNLOAD_RATE)
    }
}

/// A file a download writes, refusing more when its stop flag is set.
struct Stoppable<'a>(Sink<'a>);

impl std::io::Write for Stoppable<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.0.stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::Error::other(STOPPED));
        }
        let mut file = self.0.file;
        file.write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let mut file = self.0.file;
        file.flush()
    }
}

/// What a long poll answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Poll {
    /// Something changed past the cursor: [`Client::changes`] says what.
    pub changes: bool,
    /// How long Dropbox asks to wait before polling again.
    pub backoff: Option<Duration>,
}

/// The shortest and longest wait a long poll may ask Dropbox for, in seconds.
pub const LONGPOLL_SHORTEST: u64 = 30;
pub const LONGPOLL_LONGEST: u64 = 480;
/// Dropbox may answer a long poll this much later than the wait asked for; the call waits that long more.
const LONGPOLL_JITTER: Duration = Duration::from_secs(120);

/// What a download asked to stop says.
pub const STOPPED: &str = "stopped";
/// An access token is renewed this long before Dropbox says it runs out.
const RENEW_BEFORE: Duration = Duration::from_secs(5 * 60);

/// An agent for Dropbox: TLS with rustls and ring, Mozilla's roots built in, and HTTP errors returned as answers.
pub fn agent() -> ureq::Agent {
    // ring rather than aws-lc-rs, as for the API's own TLS (`photoflock-server`'s tls.rs): it builds for a static musl
    // binary with no C++ or cmake.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(300)))
        .timeout_connect(Some(Duration::from_secs(20)))
        .user_agent("photoflock-server")
        .build()
        .into()
}

/// One answer: its status, headers we use, and body.
struct Answer {
    status: u16,
    retry_after: Option<u64>,
    result_header: Option<String>,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Result<Json> {
        Json::parse(&self.body).map_err(|e| Error::Malformed(e.to_string()))
    }

    /// Dropbox's `error_summary` for a refusal, else the body as text (cut short).
    fn summary(&self) -> String {
        if let Ok(json) = Json::parse(&self.body) {
            if let Some(summary) = json.get("error_summary").and_then(Json::as_str) {
                return summary.to_string();
            }
            if let Some(error) = json.get("error").and_then(Json::as_str) {
                return error.to_string();
            }
        }
        String::from_utf8_lossy(&self.body[..self.body.len().min(200)]).trim().to_string()
    }

    /// The tags of a 409's error union, outermost first: `["path", "conflict", "file"]` for an upload over a file.
    /// Read from the `error` object (each level's `.tag`, then the value under that tag, or the one nested union
    /// beside it, as `reason` is in an upload's), falling back to `error_summary`'s components.
    fn error_tags(&self) -> Vec<String> {
        let Ok(json) = Json::parse(&self.body) else { return vec![] };
        let mut tags = Vec::new();
        let mut level = json.get("error");
        while let Some(Json::Object(map)) = level {
            let Some(tag) = map.get(".tag").and_then(Json::as_str) else { break };
            tags.push(tag.to_string());
            level = match map.get(tag) {
                Some(inner @ Json::Object(_)) => Some(inner),
                Some(Json::String(leaf)) => {
                    tags.push(leaf.clone());
                    None
                }
                _ => map.iter().find(|(key, value)| key.as_str() != ".tag" && value.get(".tag").is_some()).map(|(_, value)| value),
            };
        }
        if tags.is_empty() {
            if let Some(summary) = json.get("error_summary").and_then(Json::as_str) {
                // `path/conflict/file/..` (the trailing `..` keeps summaries apart; it isn't a tag).
                tags = summary.split('/').filter(|t| !t.is_empty() && !t.starts_with('.')).map(String::from).collect();
            }
        }
        tags
    }

    /// Whether Dropbox asks to wait: 429, 5xx, or a 409 saying too many writes at once (`too_many_write_operations`).
    fn asks_to_wait(&self) -> bool {
        self.status == 429 || self.status >= 500 || (self.status == 409 && self.error_tags().iter().any(|t| t == "too_many_write_operations"))
    }

    /// A refusal as an error. A 409's tags decide, matched exactly: only `conflict` is a conflict, only `not_found`
    /// is nothing there, and anything else (no space, a name Dropbox won't take…) is a refusal, never taken for
    /// either.
    fn error(&self) -> Error {
        let summary = self.summary();
        match self.status {
            409 => {
                let tags = self.error_tags();
                let has = |tag: &str| tags.iter().any(|t| t == tag);
                if has("reset") {
                    Error::Reset
                } else if has("not_found") {
                    Error::NotFound
                } else if has("conflict") {
                    Error::Conflict(summary)
                } else if has("not_file") || has("not_folder") {
                    Error::WrongKind(summary)
                } else if has("too_many_write_operations") {
                    Error::Unavailable(summary)
                } else {
                    Error::Refused(409, summary)
                }
            }
            401 => Error::Unauthorized(summary),
            _ => Error::Refused(self.status, summary),
        }
    }
}

/// A request to make, again if need be.
struct Call<'a> {
    url: String,
    /// `Dropbox-API-Arg` for content calls.
    arg: Option<String>,
    content_type: Option<&'static str>,
    body: &'a [u8],
    /// For a download: where a successful answer's body goes, written from the start on each attempt, rather than
    /// into memory. Its answer's `body` is then empty.
    sink: Option<Sink<'a>>,
    /// How long the whole call may take, when not the agent's: a long poll waits for minutes by design.
    timeout: Option<Duration>,
}

pub struct Client {
    agent: ureq::Agent,
    pub endpoints: Endpoints,
    app_key: String,
    refresh_token: String,
    access: Mutex<Option<(String, Instant)>>,
    retry: Retry,
    /// Dropbox refused the refresh token: every call fails until the account is connected again.
    refused: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("endpoints", &self.endpoints).field("app_key", &self.app_key).finish_non_exhaustive()
    }
}

impl Client {
    pub fn new(endpoints: Endpoints, app_key: &str, refresh_token: &str) -> Client {
        Client::with_agent(agent(), endpoints, app_key, refresh_token, Retry::default())
    }

    pub fn with_agent(agent: ureq::Agent, endpoints: Endpoints, app_key: &str, refresh_token: &str, retry: Retry) -> Client {
        Client {
            agent,
            endpoints,
            app_key: app_key.into(),
            refresh_token: refresh_token.into(),
            access: Mutex::new(None),
            retry,
            refused: Default::default(),
        }
    }

    /// Whether Dropbox has refused this client's refresh token (revoked, or the app disconnected).
    pub fn is_refused(&self) -> bool {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn app_key(&self) -> &str {
        &self.app_key
    }

    /// Sends `call`, retrying what Dropbox says is worth retrying. `token` adds the access token.
    fn send(agent: &ureq::Agent, retry: Retry, call: &Call, token: Option<&str>) -> Result<Answer> {
        let mut wait = retry.first_wait;
        let mut last = String::new();
        for attempt in 0..retry.attempts.max(1) {
            if attempt > 0 {
                std::thread::sleep(wait);
                wait = (wait * 2).min(retry.longest_wait);
            }
            // A download asked to stop isn't tried again.
            if call.sink.is_some_and(|sink| sink.stop.load(std::sync::atomic::Ordering::SeqCst)) {
                return Err(Error::Refused(0, STOPPED.into()));
            }
            let mut request = agent.post(&call.url);
            if let Some(token) = token {
                request = request.header("Authorization", &format!("Bearer {token}"));
            }
            if let Some(arg) = &call.arg {
                request = request.header("Dropbox-API-Arg", arg);
            }
            if let Some(content_type) = call.content_type {
                request = request.header("Content-Type", content_type);
            }
            if let Some(sink) = call.sink {
                // A large photo or video takes as long as its size allows at a slow rate.
                request =
                    request.config().timeout_global(None).timeout_recv_body(Some(sink.wait())).timeout_recv_response(Some(DOWNLOAD_WAIT)).build();
            } else if let Some(timeout) = call.timeout {
                request = request.config().timeout_global(Some(timeout)).build();
            }
            let response = if call.body.is_empty() && call.content_type.is_none() { request.send_empty() } else { request.send(call.body) };
            let mut response = match response {
                Ok(response) => response,
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            };
            let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from);
            let status = response.status().as_u16();
            let retry_after = header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
            let result_header = header("dropbox-api-result");
            if let (200, Some(sink)) = (status, call.sink) {
                use std::io::{Seek, SeekFrom};
                let mut file = sink.file;
                // The file is the NAS's own: a failure to write it isn't Dropbox's, and isn't retried.
                file.set_len(0).and_then(|_| file.seek(SeekFrom::Start(0))).map_err(|e| Error::Refused(0, format!("the download's file: {e}")))?;
                let mut reader = response.body_mut().with_config().limit(u64::MAX).reader();
                match std::io::copy(&mut reader, &mut Stoppable(sink)) {
                    Ok(_) => return Ok(Answer { status, retry_after, result_header, body: Vec::new() }),
                    Err(_) if sink.stop.load(std::sync::atomic::Ordering::SeqCst) => return Err(Error::Refused(0, STOPPED.into())),
                    Err(e) => {
                        last = e.to_string();
                        continue;
                    }
                }
            }
            let body = match response.body_mut().with_config().limit(READ_LIMIT).read_to_vec() {
                Ok(body) => body,
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            };
            let answer = Answer { status, retry_after, result_header, body };
            if answer.asks_to_wait() {
                last = format!("{status} {}", answer.summary());
                if let Some(seconds) = answer.retry_after {
                    wait = Duration::from_secs(seconds).min(retry.longest_wait).max(retry.first_wait.min(Duration::from_secs(seconds)));
                }
                continue;
            }
            return Ok(answer);
        }
        Err(Error::Unavailable(last))
    }

    /// A fresh access token from the refresh token.
    fn refresh(&self) -> Result<String> {
        let body =
            format!("grant_type=refresh_token&refresh_token={}&client_id={}", percent_encode(&self.refresh_token), percent_encode(&self.app_key));
        let call = Call {
            url: format!("{}/oauth2/token", self.endpoints.api),
            arg: None,
            content_type: Some("application/x-www-form-urlencoded"),
            body: body.as_bytes(),
            sink: None,
            timeout: None,
        };
        let answer = Self::send(&self.agent, self.retry, &call, None)?;
        if answer.status == 400 || answer.status == 401 {
            // `invalid_grant`: the refresh token is no good any more.
            self.refused.store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(Error::Unauthorized(answer.summary()));
        }
        if answer.status != 200 {
            return Err(answer.error());
        }
        let json = answer.json()?;
        let token = json.get("access_token").and_then(Json::as_str).ok_or(Error::Malformed("no access_token".into()))?.to_string();
        let lifetime = json.get("expires_in").and_then(Json::as_i64).unwrap_or(4 * 60 * 60).max(0) as u64;
        let until = Instant::now() + Duration::from_secs(lifetime).saturating_sub(RENEW_BEFORE);
        *self.access.lock().unwrap_or_else(|e| e.into_inner()) = Some((token.clone(), until));
        Ok(token)
    }

    fn token(&self) -> Result<String> {
        let cached = self.access.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match cached {
            Some((token, until)) if Instant::now() < until => Ok(token),
            _ => self.refresh(),
        }
    }

    /// Sends `call` with the access token; one that Dropbox calls expired or invalid is refreshed and the call made again.
    fn authorized(&self, call: &Call) -> Result<Answer> {
        let answer = Self::send(&self.agent, self.retry, call, Some(&self.token()?))?;
        if answer.status != 401 {
            return Ok(answer);
        }
        *self.access.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let answer = Self::send(&self.agent, self.retry, call, Some(&self.refresh()?))?;
        if answer.status == 401 {
            return Err(Error::Unauthorized(answer.summary()));
        }
        Ok(answer)
    }

    /// An RPC call (`/2/<route>`) with a JSON argument; its JSON answer.
    pub fn rpc(&self, route: &str, arg: Option<&Json>) -> Result<Json> {
        let body = arg.map(Json::to_compact);
        let call = Call {
            url: format!("{}/2/{route}", self.endpoints.api),
            arg: None,
            content_type: body.as_ref().map(|_| "application/json"),
            body: body.as_deref().map(str::as_bytes).unwrap_or(&[]),
            sink: None,
            timeout: None,
        };
        let answer = self.authorized(&call)?;
        if answer.status != 200 {
            return Err(answer.error());
        }
        if answer.body.is_empty() {
            return Ok(Json::Null);
        }
        answer.json()
    }

    /// The file's bytes and metadata; nil when there's no file at `path`.
    pub fn download(&self, path: &str) -> Result<Option<(Vec<u8>, Metadata)>> {
        let call = Call {
            url: format!("{}/2/files/download", self.endpoints.content),
            arg: Some(header_json(&ObjectBuilder::new().set("path", path).build())),
            content_type: None,
            body: &[],
            sink: None,
            timeout: None,
        };
        let answer = self.authorized(&call)?;
        match answer.status {
            200 => {
                let header = answer.result_header.as_deref().ok_or(Error::Malformed("no Dropbox-API-Result".into()))?;
                let json = Json::parse(header.as_bytes()).map_err(|e| Error::Malformed(e.to_string()))?;
                // The result header has no `.tag`: it's always a file.
                let meta = Metadata::from_json(&with_tag(json, "file")).ok_or(Error::Malformed("download metadata".into()))?;
                Ok(Some((answer.body, meta)))
            }
            _ => match answer.error() {
                Error::NotFound => Ok(None),
                other => Err(other),
            },
        }
    }

    /// Dropbox's own small JPEGs of the files at `paths` (at most `PICTURES_AT_ONCE`), in order, each with the metadata
    /// of the file it was made of; nil for one whose content Dropbox makes none of (a video, a broken file), and an error
    /// for one refused for another reason (a file that's gone or moved, or something passing). About 480 by 320 pixels,
    /// upright.
    pub fn pictures(&self, paths: &[String]) -> Result<Vec<Result<Option<Picture>>>> {
        let tag = |tag: &str| ObjectBuilder::new().set(".tag", tag).build();
        let entries: Vec<Json> = paths
            .iter()
            .map(|path| {
                ObjectBuilder::new()
                    .set("path", path.as_str())
                    .set("format", tag("jpeg"))
                    .set("size", tag("w480h320"))
                    .set("mode", tag("fitone_bestfit"))
                    .build()
            })
            .collect();
        let body = ObjectBuilder::new().set("entries", Json::Array(entries)).build().to_compact();
        let call = Call {
            url: format!("{}/2/files/get_thumbnail_batch", self.endpoints.content),
            arg: None,
            content_type: Some("application/json"),
            body: body.as_bytes(),
            sink: None,
            timeout: None,
        };
        let answer = self.authorized(&call)?;
        if answer.status != 200 {
            return Err(answer.error());
        }
        let json = answer.json()?;
        let made = json.get("entries").and_then(Json::as_array).ok_or(Error::Malformed("no thumbnail entries".into()))?;
        // Answered in the order asked: a different number can't be told apart.
        if made.len() != paths.len() {
            return Err(Error::Malformed("thumbnail entries missing".into()));
        }
        let picture = |entry: &Json| {
            if entry.get(".tag").and_then(Json::as_str) != Some("success") {
                let why = entry.get("failure").and_then(|f| f.get(".tag")).and_then(Json::as_str).unwrap_or("no reason given");
                let is_final = ["unsupported_extension", "unsupported_image", "encrypted_content", "conversion_error"].contains(&why);
                return if is_final { Ok(None) } else { Err(Error::Unavailable(format!("no thumbnail: {why}"))) };
            }
            let read = || {
                let meta = Metadata::from_json(&with_tag(entry.get("metadata")?.clone(), "file"))?;
                let jpeg = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, entry.get("thumbnail")?.as_str()?).ok()?;
                Some((meta, jpeg))
            };
            read().map(Some).ok_or(Error::Malformed("a thumbnail entry".into()))
        };
        Ok(made.iter().map(picture).collect())
    }

    /// Opens the file at `path` for reading a piece at a time, all of it or `range` of it: for handing a photo on without
    /// keeping it. Its metadata comes first, so a caller can tell that it's still the content it means before a byte is
    /// passed on; a piece of other content fails the reading. Nil when there's no file at `path`. In pieces, since
    /// whoever reads it may be slow (a phone away from home): only Dropbox is held to a time, and no connection to it
    /// waits on them.
    pub fn open(
        self: &std::sync::Arc<Self>,
        path: &str,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<Option<(Metadata, Box<dyn std::io::Read + Send>)>> {
        let start = range.as_ref().map_or(0, |range| range.start);
        let until = range.map(|range| range.end);
        let first = start..until.unwrap_or(u64::MAX).min(start + FIRST_PIECE);
        let Some((meta, data)) = self.piece(path, first, FIRST_ATTEMPTS)? else { return Ok(None) };
        let next = start + data.len() as u64;
        let end = until.or(meta.size).unwrap_or(next);
        let pieces =
            Pieces { client: self.clone(), path: path.into(), content_hash: meta.content_hash.clone(), data: std::io::Cursor::new(data), next, end };
        Ok(Some((meta, Box::new(pieces))))
    }

    /// `range` of the file at `path`, and the file's metadata; nil when there's no file there. Waits as long as Dropbox asks
    /// before asking again, up to `attempts` times.
    fn piece(&self, path: &str, range: std::ops::Range<u64>, attempts: u32) -> Result<Option<(Metadata, Vec<u8>)>> {
        let mut wait = self.retry.first_wait;
        for _ in 1..attempts {
            let mut asked = None;
            match self.piece_once(path, range.clone(), &mut asked) {
                Err(Error::Unavailable(_)) => {}
                other => return other,
            }
            std::thread::sleep(asked.unwrap_or(wait).min(PIECE_WAIT));
            wait *= 2;
        }
        self.piece_once(path, range, &mut None)
    }

    /// `asked`: how long Dropbox asks to wait, when it does.
    fn piece_once(&self, path: &str, range: std::ops::Range<u64>, asked: &mut Option<Duration>) -> Result<Option<(Metadata, Vec<u8>)>> {
        let length = range.end.saturating_sub(range.start);
        for renewed in [false, true] {
            let token = if renewed { self.refresh()? } else { self.token()? };
            let request = self
                .agent
                .post(format!("{}/2/files/download", self.endpoints.content))
                .header("Authorization", format!("Bearer {token}"))
                .header("Dropbox-API-Arg", header_json(&ObjectBuilder::new().set("path", path).build()))
                .header("Range", format!("bytes={}-{}", range.start, range.end.saturating_sub(1)))
                .config()
                .timeout_global(None)
                .timeout_recv_response(Some(OPEN_WAIT))
                .timeout_recv_body(Some(OPEN_WAIT + Duration::from_secs(length / DOWNLOAD_RATE)))
                .build();
            let mut response = request.send_empty().map_err(|e| Error::Unavailable(e.to_string()))?;
            let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from);
            let (status, result_header) = (response.status().as_u16(), header("dropbox-api-result"));
            let retry_after = header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
            *asked = retry_after.map(Duration::from_secs);
            // A range answered with the whole file would be handed on as its middle.
            if status == 206 {
                let result = result_header.as_deref().ok_or(Error::Malformed("no Dropbox-API-Result".into()))?;
                let json = Json::parse(result.as_bytes()).map_err(|e| Error::Malformed(e.to_string()))?;
                let meta = Metadata::from_json(&with_tag(json, "file")).ok_or(Error::Malformed("download metadata".into()))?;
                let data = response.body_mut().with_config().limit(length + 1).read_to_vec().map_err(|e| Error::Unavailable(e.to_string()))?;
                return Ok(Some((meta, data)));
            }
            let body = response.body_mut().with_config().limit(64 * 1024).read_to_vec().unwrap_or_default();
            let answer = Answer { status, retry_after, result_header, body };
            if status == 401 && !renewed {
                continue;
            }
            return match answer.error() {
                Error::NotFound => Ok(None),
                _ if answer.asks_to_wait() => Err(Error::Unavailable(answer.summary())),
                other => Err(other),
            };
        }
        unreachable!("the second attempt always returns")
    }

    /// Downloads the file at `path` into `to` (from its start, replacing what it held), streamed rather than held in
    /// memory: for photos and videos. Its metadata; nil when there's no file at `path`. Stopped (`to.stop`), it fails
    /// with `STOPPED`, not retried.
    pub fn download_to(&self, path: &str, to: Sink) -> Result<Option<Metadata>> {
        let call = Call {
            url: format!("{}/2/files/download", self.endpoints.content),
            arg: Some(header_json(&ObjectBuilder::new().set("path", path).build())),
            content_type: None,
            body: &[],
            sink: Some(to),
            timeout: None,
        };
        let answer = self.authorized(&call)?;
        match answer.status {
            200 => {
                let header = answer.result_header.as_deref().ok_or(Error::Malformed("no Dropbox-API-Result".into()))?;
                let json = Json::parse(header.as_bytes()).map_err(|e| Error::Malformed(e.to_string()))?;
                Ok(Some(Metadata::from_json(&with_tag(json, "file")).ok_or(Error::Malformed("download metadata".into()))?))
            }
            _ => match answer.error() {
                Error::NotFound => Ok(None),
                other => Err(other),
            },
        }
    }

    /// Uploads `data` to `path` (creating its folders), checks Dropbox stored exactly these bytes, and returns the file.
    pub fn upload(&self, path: &str, data: &[u8], mode: &WriteMode) -> Result<Metadata> {
        if data.len() > UPLOAD_LIMIT {
            return Err(Error::Refused(413, format!("{} bytes is more than one upload takes", data.len())));
        }
        let mode = match mode {
            WriteMode::Add => Json::from("add"),
            WriteMode::Overwrite => Json::from("overwrite"),
            WriteMode::Update(rev) => ObjectBuilder::new().set(".tag", "update").set("update", rev.as_str()).build(),
        };
        let arg =
            ObjectBuilder::new().set("path", path).set("mode", mode).set("autorename", false).set("mute", true).set("strict_conflict", true).build();
        let call = Call {
            url: format!("{}/2/files/upload", self.endpoints.content),
            arg: Some(header_json(&arg)),
            content_type: Some("application/octet-stream"),
            body: data,
            sink: None,
            timeout: None,
        };
        let answer = self.authorized(&call)?;
        if answer.status != 200 {
            return Err(answer.error());
        }
        let meta = Metadata::from_json(&with_tag(answer.json()?, "file")).ok_or(Error::Malformed("upload metadata".into()))?;
        let expected = flock_format::hashes::hex(&flock_format::hashes::ContentHasher::of(data).dropbox);
        if meta.content_hash.as_deref().is_some_and(|hash| !hash.eq_ignore_ascii_case(&expected)) {
            return Err(Error::Malformed(format!("{path}: Dropbox stored other bytes than were sent")));
        }
        Ok(meta)
    }

    /// Deletes the file or folder at `path` (only while a file is still `parent_rev`, when given). False when nothing
    /// was there.
    pub fn delete(&self, path: &str, parent_rev: Option<&str>) -> Result<bool> {
        let arg = ObjectBuilder::new().set("path", path).maybe("parent_rev", parent_rev).build();
        match self.rpc("files/delete_v2", Some(&arg)) {
            Ok(_) => Ok(true),
            Err(Error::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The file or folder at `path`; nil when there's none.
    pub fn metadata(&self, path: &str) -> Result<Option<Metadata>> {
        match self.rpc("files/get_metadata", Some(&ObjectBuilder::new().set("path", path).build())) {
            Ok(json) => Ok(Metadata::from_json(&json)),
            Err(Error::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Everything in the folder at `path` (and under it, when `recursive`) as Dropbox lists it, which for a recursive
    /// listing includes the folder itself; nil when there's no folder. A file at `path` is [`Error::WrongKind`].
    pub fn list(&self, path: &str, recursive: bool) -> Result<Option<Vec<Metadata>>> {
        let page = match self.rpc("files/list_folder", Some(&list_arg(path, recursive))) {
            Ok(page) => page,
            Err(Error::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let (entries, _) = self.pages(page)?;
        Ok(Some(entries.iter().filter_map(Metadata::from_json).collect()))
    }

    /// Every entry of a listing that starts with `page`, following its cursor while Dropbox has more; and the cursor
    /// that lists what changes after.
    fn pages(&self, mut page: Json) -> Result<(Vec<Json>, String)> {
        let mut found = Vec::new();
        loop {
            let entries = page.get("entries").and_then(Json::as_array).ok_or(Error::Malformed("list without entries".into()))?;
            found.extend(entries.iter().cloned());
            let cursor = page.get("cursor").and_then(Json::as_str).ok_or(Error::Malformed("a listing without a cursor".into()))?.to_string();
            if page.get("has_more").and_then(Json::as_bool) != Some(true) {
                return Ok((found, cursor));
            }
            page = self.rpc("files/list_folder/continue", Some(&ObjectBuilder::new().set("cursor", cursor).build()))?;
        }
    }

    /// A cursor for the folder at `path` (and under it, when `recursive`) as it is now, listing nothing: what changes
    /// after is [`changes`](Self::changes)'. [`Error::NotFound`] when there's no folder.
    pub fn latest_cursor(&self, path: &str, recursive: bool) -> Result<String> {
        let answer = self.rpc("files/list_folder/get_latest_cursor", Some(&list_arg(path, recursive)))?;
        answer.get("cursor").and_then(Json::as_str).map(String::from).ok_or(Error::Malformed("no cursor".into()))
    }

    /// What changed since `cursor`: each entry's `path_display` (files and folders added or changed, and what was
    /// deleted), and the cursor to watch from next. [`Error::Reset`] when the cursor is no longer valid.
    pub fn changes(&self, cursor: &str) -> Result<(Vec<String>, String)> {
        let page = self.rpc("files/list_folder/continue", Some(&ObjectBuilder::new().set("cursor", cursor).build()))?;
        let (entries, cursor) = self.pages(page)?;
        let paths = entries.iter().filter_map(|e| e.get("path_display").and_then(Json::as_str).map(String::from)).collect();
        Ok((paths, cursor))
    }

    /// Waits until something changes past `cursor` or `timeout` passes (Dropbox takes 30 to 480 seconds, and may
    /// answer up to 90 seconds later than asked): whether something changed, and how long Dropbox asks to wait before
    /// the next poll. Sent to `notify.dropboxapi.com` without the access token, as Dropbox asks. [`Error::Reset`] when
    /// the cursor is no longer valid. Tried once: a failure is the caller's to wait out ([`crate::watch`]), so one call
    /// never takes much longer than `timeout`.
    pub fn longpoll(&self, cursor: &str, timeout: Duration) -> Result<Poll> {
        let seconds = timeout.as_secs().clamp(LONGPOLL_SHORTEST, LONGPOLL_LONGEST);
        let body = ObjectBuilder::new().set("cursor", cursor).set("timeout", seconds as i64).build().to_compact();
        let call = Call {
            url: format!("{}/2/files/list_folder/longpoll", self.endpoints.notify),
            arg: None,
            content_type: Some("application/json"),
            body: body.as_bytes(),
            sink: None,
            timeout: Some(Duration::from_secs(seconds) + LONGPOLL_JITTER),
        };
        let answer = Self::send(&self.agent, Retry { attempts: 1, ..self.retry }, &call, None)?;
        if answer.status != 200 {
            return Err(answer.error());
        }
        let json = answer.json()?;
        Ok(Poll {
            changes: json.get("changes").and_then(Json::as_bool).ok_or(Error::Malformed("a long poll without changes".into()))?,
            backoff: json.get("backoff").and_then(Json::as_i64).map(|s| Duration::from_secs(s.max(0) as u64)),
        })
    }

    /// The signed-in account's name and email, for the status page.
    pub fn account(&self) -> Result<(String, Option<String>)> {
        let json = self.rpc("users/get_current_account", None)?;
        let name = json.get("name").and_then(|n| n.get("display_name")).and_then(Json::as_str).unwrap_or("").to_string();
        Ok((name, json.get("email").and_then(Json::as_str).map(String::from)))
    }

    /// Gives the token back to Dropbox, so the helper's access ends there too.
    pub fn revoke(&self) -> Result<()> {
        self.rpc("auth/token/revoke", None).map(|_| ())
    }
}

/// `list_folder`'s argument (and `get_latest_cursor`'s, the same): deleted entries left out.
fn list_arg(path: &str, recursive: bool) -> Json {
    ObjectBuilder::new().set("path", path).set("recursive", recursive).set("include_deleted", false).set("limit", 2000).build()
}

fn with_tag(json: Json, tag: &str) -> Json {
    match json {
        Json::Object(mut map) => {
            map.entry(".tag".into()).or_insert_with(|| Json::from(tag));
            Json::Object(map)
        }
        other => other,
    }
}

/// Exchanges the code a person pasted for a refresh token (`oauth::Pkce`): `(refresh token, account ID)`.
pub fn exchange_code(agent: &ureq::Agent, endpoints: &Endpoints, app_key: &str, code: &str, verifier: &str) -> Result<(String, String)> {
    let body = format!(
        "grant_type=authorization_code&code={}&client_id={}&code_verifier={}",
        percent_encode(code.trim()),
        percent_encode(app_key),
        percent_encode(verifier)
    );
    let call = Call {
        url: format!("{}/oauth2/token", endpoints.api),
        arg: None,
        content_type: Some("application/x-www-form-urlencoded"),
        body: body.as_bytes(),
        sink: None,
        timeout: None,
    };
    // One attempt: a code works once, so a retry after an answer lost on the way would only be refused.
    let answer = Client::send(agent, Retry { attempts: 1, ..Retry::default() }, &call, None)?;
    if answer.status == 400 || answer.status == 401 {
        return Err(Error::Unauthorized(answer.summary()));
    }
    if answer.status != 200 {
        return Err(answer.error());
    }
    let json = answer.json()?;
    let refresh =
        json.get("refresh_token").and_then(Json::as_str).ok_or(Error::Malformed("no refresh_token: was token_access_type=offline asked?".into()))?;
    let account = json.get("account_id").and_then(Json::as_str).unwrap_or("").to_string();
    Ok((refresh.to_string(), account))
}
