//! A small in-memory Dropbox for tests: the token endpoint and the file calls `flock-dropbox` makes, with their
//! refusals (`path/not_found`, `path/conflict`), revisions, case-insensitive paths, paged listings, and switches to
//! make it ask for a retry (429) or call the access token expired (401). Folders can be watched as Dropbox's are: a
//! cursor from `get_latest_cursor`, a long poll on the notify endpoint (no token), and `continue` with what changed;
//! switches make a long poll ask for a backoff or reset every cursor.

use flock_dropbox::client::{Client, Endpoints, Retry};
use flock_format::json::{Json, ObjectBuilder};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct File {
    pub display: String,
    pub data: Vec<u8>,
    pub rev: u64,
    pub modified: i64,
    /// The time the uploading client gave; `modified` when it gave none.
    pub client_modified: Option<i64>,
    /// Listed with no content hash, as Dropbox lists a cloud document that isn't a download.
    pub no_hash: bool,
}

#[derive(Default)]
pub struct State {
    /// By lower-case path.
    pub files: BTreeMap<String, File>,
    /// Lower-case folder path → display path.
    pub folders: BTreeMap<String, String>,
    pub next_rev: u64,
    pub clock: i64,
    /// Bytes of files sent by `download`, but for the library's own `.photoflock`.
    pub sent: usize,
    /// Answers 429 to this many coming calls.
    pub throttle: usize,
    /// Answers 401 `expired_access_token` to this many coming calls.
    pub expire: usize,
    /// Answers the coming calls to a route with this refusal (`(route, status, summary)`), this many times.
    pub refuse: Option<(String, u16, String, usize)>,
    /// The refresh token's no good any more.
    pub revoked: bool,
    /// Access tokens handed out.
    pub tokens: Vec<String>,
    /// Every request, `route`.
    pub calls: Vec<String>,
    /// Listing page size.
    pub page: usize,
    pub app_key: String,
    pub refresh_token: String,
    /// The code `oauth2/token` takes, and the challenge it was made for (the verifier sent must match it).
    pub code: Option<(String, String)>,
    /// Counts changes: each put or delete is logged with the count it made (`changes`), which watch cursors hold.
    pub seq: u64,
    /// Every change: its count and lower-case path.
    pub changes: Vec<(u64, String)>,
    /// Cursors made before this count are reset (`reset/`).
    pub reset_before: u64,
    /// The backoff (seconds) the next long poll answers with.
    pub backoff: Option<i64>,
    /// The longest a long poll waits here, whatever it asks for (Dropbox's are minutes).
    pub longpoll_wait: Duration,
    /// When each long poll was asked, and the timeout it asked for.
    pub longpolls: Vec<(Instant, i64)>,
}

pub struct Mock {
    pub state: Arc<Mutex<State>>,
    pub endpoints: Endpoints,
    requests: Arc<AtomicUsize>,
}

fn json_answer(status: u16, json: &Json) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    tiny_http::Response::from_data(json.to_compact().into_bytes())
        .with_status_code(status)
        .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap())
}

/// A refusal as Dropbox sends one: `error_summary`, and the error union its tags make (`path/conflict/file/` →
/// `{".tag":"path","path":{".tag":"conflict","conflict":{".tag":"file"}}}`).
fn refusal(status: u16, summary: &str) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let tags: Vec<&str> = summary.split('/').filter(|t| !t.is_empty()).collect();
    let mut error = Json::object();
    for (i, tag) in tags.iter().enumerate().rev() {
        let mut level = ObjectBuilder::new().set(".tag", *tag);
        if i + 1 < tags.len() {
            level = level.set(tag, error);
        }
        error = level.build();
    }
    json_answer(status, &ObjectBuilder::new().set("error_summary", format!("{summary}..")).set("error", error).build())
}

fn parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(p, _)| p).filter(|p| !p.is_empty())
}

impl State {
    fn meta(&self, lower: &str) -> Option<Json> {
        if let Some(file) = self.files.get(lower) {
            let builder = ObjectBuilder::new()
                .set(".tag", "file")
                .set("name", file.display.rsplit('/').next().unwrap())
                .set("path_display", file.display.as_str())
                .set("path_lower", lower)
                .set("rev", format!("{:015x}", file.rev))
                .set("size", file.data.len() as i64)
                .set("server_modified", flock_format::time::iso8601(file.modified))
                .set("client_modified", flock_format::time::iso8601(file.client_modified.unwrap_or(file.modified)));
            if file.no_hash {
                return Some(builder.build());
            }
            return Some(
                builder.set("content_hash", flock_format::hashes::hex(&flock_format::hashes::ContentHasher::of(&file.data).dropbox)).build(),
            );
        }
        self.folders.get(lower).map(|display| {
            ObjectBuilder::new()
                .set(".tag", "folder")
                .set("name", display.rsplit('/').next().unwrap())
                .set("path_display", display.as_str())
                .set("path_lower", lower)
                .build()
        })
    }

    fn make_folders(&mut self, display: &str) {
        let mut path = display;
        while let Some(folder) = parent(path) {
            self.folders.entry(folder.to_lowercase()).or_insert_with(|| folder.to_string());
            path = folder;
        }
    }

    fn changed(&mut self, lower: &str) {
        self.seq += 1;
        let seq = self.seq;
        self.changes.push((seq, lower.to_string()));
    }

    /// Makes every watch cursor handed out so far invalid.
    pub fn reset_cursors(&mut self) {
        self.seq += 1;
        self.reset_before = self.seq;
    }

    /// Changes past `seq` inside `folder` (lower case, "" for the top), oldest first, each path once.
    fn changed_since(&self, seq: u64, folder: &str) -> Vec<String> {
        let prefix = format!("{folder}/");
        let mut paths: Vec<String> = Vec::new();
        for (_, path) in self.changes.iter().filter(|(s, p)| *s > seq && p.starts_with(&prefix)) {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        paths
    }

    pub fn put(&mut self, display: &str, data: &[u8]) {
        self.changed(&display.to_lowercase());
        self.next_rev += 1;
        self.make_folders(display);
        let modified = self.clock;
        self.files.insert(
            display.to_lowercase(),
            File { display: display.into(), data: data.into(), rev: self.next_rev, modified, client_modified: None, no_hash: false },
        );
    }

    pub fn data(&self, path: &str) -> Option<Vec<u8>> {
        self.files.get(&path.to_lowercase()).map(|f| f.data.clone())
    }
}

fn arg(request: &tiny_http::Request) -> Option<Json> {
    let header = request.headers().iter().find(|h| h.field.equiv("Dropbox-API-Arg"))?;
    let text = header.value.as_str();
    // The client escapes past ASCII; a JSON parser reads the escapes.
    Json::parse(text.as_bytes()).ok()
}

fn form(body: &[u8]) -> BTreeMap<String, String> {
    let decode = |s: &str| {
        let bytes = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() + 1 {
                out.push(u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap(), 16).unwrap());
                i += 3;
            } else {
                out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    };
    String::from_utf8_lossy(body).split('&').filter_map(|pair| pair.split_once('=')).map(|(k, v)| (decode(k), decode(v))).collect()
}

impl Mock {
    pub fn start() -> Mock {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        let state = Arc::new(Mutex::new(State {
            page: 1000,
            clock: 1_800_000_000,
            longpoll_wait: Duration::from_millis(300),
            app_key: "test-app".into(),
            refresh_token: "refresh-1".into(),
            ..Default::default()
        }));
        let requests = Arc::new(AtomicUsize::new(0));
        for _ in 0..8 {
            let (server, state, requests) = (server.clone(), state.clone(), requests.clone());
            std::thread::spawn(move || {
                for mut request in server.incoming_requests() {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let mut body = Vec::new();
                    let _ = request.as_reader().read_to_end(&mut body);
                    let response = if request.url() == "/2/files/list_folder/longpoll" {
                        longpoll(&state, &request, &body)
                    } else {
                        handle(&state, &request, &body)
                    };
                    let _ = request.respond(response);
                }
            });
        }
        let endpoints = Endpoints { api: base.clone(), content: base.clone(), authorize: format!("{base}/oauth2/authorize"), notify: base.clone() };
        Mock { state, endpoints, requests }
    }

    pub fn client(&self) -> Arc<Client> {
        let retry = Retry { attempts: 4, first_wait: Duration::from_millis(5), longest_wait: Duration::from_millis(20) };
        let (key, refresh) = {
            let state = self.state.lock().unwrap();
            (state.app_key.clone(), state.refresh_token.clone())
        };
        Arc::new(Client::with_agent(flock_dropbox::client::agent(), self.endpoints.clone(), &key, &refresh, retry))
    }

    /// What Dropbox's page would do for `authorize_url`: makes `code` the one it shows, for that URL's challenge.
    pub fn allow(&self, authorize_url: &str, code: &str) {
        let challenge = authorize_url.split(['?', '&']).find_map(|p| p.strip_prefix("code_challenge=")).expect("a challenge");
        self.state.lock().unwrap().code = Some((code.into(), challenge.into()));
    }

    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }
}

fn handle(state: &Mutex<State>, request: &tiny_http::Request, body: &[u8]) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let mut s = state.lock().unwrap();
    let route = request.url().trim_start_matches('/').to_string();
    s.calls.push(route.clone());
    if route == "oauth2/token" {
        let form = form(body);
        if form.get("client_id") != Some(&s.app_key) {
            return refusal(400, "invalid_client");
        }
        match form.get("grant_type").map(String::as_str) {
            Some("refresh_token") => {
                if s.revoked || form.get("refresh_token") != Some(&s.refresh_token) {
                    return json_answer(400, &ObjectBuilder::new().set("error", "invalid_grant").build());
                }
            }
            Some("authorization_code") => {
                let Some((code, challenge)) = s.code.clone() else {
                    return json_answer(400, &ObjectBuilder::new().set("error", "invalid_grant").build());
                };
                let verified = form.get("code_verifier").is_some_and(|v| flock_dropbox::oauth::challenge_for(v) == challenge);
                if form.get("code") != Some(&code) || !verified {
                    return json_answer(400, &ObjectBuilder::new().set("error", "invalid_grant").build());
                }
                s.code = None;
                let token = format!("access-{}", s.tokens.len() + 1);
                s.tokens.push(token.clone());
                return json_answer(
                    200,
                    &ObjectBuilder::new()
                        .set("access_token", token)
                        .set("expires_in", 14400)
                        .set("refresh_token", s.refresh_token.as_str())
                        .set("account_id", "dbid:test")
                        .build(),
                );
            }
            _ => return refusal(400, "unsupported_grant_type"),
        }
        let token = format!("access-{}", s.tokens.len() + 1);
        s.tokens.push(token.clone());
        return json_answer(200, &ObjectBuilder::new().set("access_token", token).set("expires_in", 14400).build());
    }
    let bearer = request.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().to_string());
    let valid = bearer.as_deref().and_then(|b| b.strip_prefix("Bearer ")).is_some_and(|t| s.tokens.last().is_some_and(|last| last == t));
    if !valid {
        return refusal(401, "invalid_access_token/");
    }
    if s.expire > 0 {
        s.expire -= 1;
        // The token in use is no longer good: a refresh makes a new one.
        s.tokens.push("expired".into());
        return refusal(401, "expired_access_token/");
    }
    if let Some((only, status, summary, times)) = s.refuse.clone() {
        if only == route && times > 0 {
            s.refuse = if times > 1 { Some((only, status, summary.clone(), times - 1)) } else { None };
            return refusal(status, &summary);
        }
    }
    if s.throttle > 0 {
        s.throttle -= 1;
        return refusal(429, "too_many_write_operations/").with_header(tiny_http::Header::from_bytes("Retry-After", "0").unwrap());
    }
    let rpc = || Json::parse(body).ok();
    match route.as_str() {
        "2/files/download" => {
            let path = arg(request).and_then(|a| a.get("path").and_then(Json::as_str).map(str::to_lowercase)).unwrap_or_default();
            match s.files.get(&path) {
                Some(file) => {
                    let mut meta = s.meta(&path).unwrap();
                    if let Json::Object(map) = &mut meta {
                        map.remove(".tag");
                    }
                    let data = file.data.clone();
                    let range = request.headers().iter().find(|h| h.field.equiv("Range")).map(|h| h.value.as_str().to_string());
                    let range = range.as_deref().and_then(|r| r.strip_prefix("bytes=")?.split_once('-')).map(|(start, end)| {
                        let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
                        start..(end + 1).min(data.len())
                    });
                    let (status, data) = range.map_or((200, data.clone()), |range| (206, data[range].to_vec()));
                    if !path.contains("/.photoflock/") {
                        s.sent += data.len();
                    }
                    tiny_http::Response::from_data(data)
                        .with_status_code(status)
                        .with_header(tiny_http::Header::from_bytes("Dropbox-API-Result", flock_dropbox_header(&meta)).unwrap())
                }
                None if s.folders.contains_key(&path) => refusal(409, "path/not_file/"),
                None => refusal(409, "path/not_found/"),
            }
        }
        // Its own picture of a JPEG is the file itself here, and it makes none of anything else.
        "2/files/get_thumbnail_batch" => {
            let asked = rpc().and_then(|r| r.get("entries").and_then(Json::as_array).map(|a| a.to_vec())).unwrap_or_default();
            let made = asked.iter().map(|entry| {
                let path = entry.get("path").and_then(Json::as_str).unwrap_or("").to_lowercase();
                match s.files.get(&path).filter(|_| path.ends_with(".jpg")) {
                    Some(file) => {
                        let mut meta = s.meta(&path).unwrap();
                        if let Json::Object(map) = &mut meta {
                            map.remove(".tag");
                        }
                        let picture = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &file.data);
                        ObjectBuilder::new().set(".tag", "success").set("metadata", meta).set("thumbnail", picture).build()
                    }
                    None => {
                        let why = if s.files.contains_key(&path) { "unsupported_extension" } else { "path" };
                        ObjectBuilder::new().set(".tag", "failure").set("failure", ObjectBuilder::new().set(".tag", why).build()).build()
                    }
                }
            });
            json_answer(200, &ObjectBuilder::new().set("entries", Json::Array(made.collect())).build())
        }
        "2/files/upload" => {
            let arg = arg(request).unwrap();
            let display = arg.get("path").and_then(Json::as_str).unwrap().to_string();
            let lower = display.to_lowercase();
            let existing = s.files.get(&lower).cloned();
            match arg.get("mode") {
                Some(Json::String(mode)) if mode == "add" => {
                    if existing.is_some() || s.folders.contains_key(&lower) {
                        return refusal(409, "path/conflict/file/");
                    }
                }
                Some(Json::String(mode)) if mode == "overwrite" => {}
                Some(update) => {
                    let rev = update.get("update").and_then(Json::as_str).unwrap();
                    // Without it Dropbox may take an update of a file that's gone, or of bytes already there.
                    if arg.get("strict_conflict").and_then(Json::as_bool) != Some(true) {
                        return refusal(400, "an update without strict_conflict");
                    }
                    if existing.as_ref().map(|f| format!("{:015x}", f.rev)).as_deref() != Some(rev) {
                        return refusal(409, "path/conflict/file/");
                    }
                }
                None => return refusal(400, "no mode"),
            }
            let display = existing.map(|f| f.display).unwrap_or(display);
            s.put(&display, body);
            let mut meta = s.meta(&lower).unwrap();
            if let Json::Object(map) = &mut meta {
                map.remove(".tag");
            }
            json_answer(200, &meta)
        }
        "2/files/delete_v2" => {
            let arg = rpc().unwrap();
            let path = arg.get("path").and_then(Json::as_str).unwrap().to_lowercase();
            if let Some(file) = s.files.get(&path) {
                if let Some(rev) = arg.get("parent_rev").and_then(Json::as_str) {
                    if format!("{:015x}", file.rev) != rev {
                        return refusal(409, "path_write/conflict/file/");
                    }
                }
                let meta = s.meta(&path).unwrap();
                s.files.remove(&path);
                s.changed(&path);
                return json_answer(200, &ObjectBuilder::new().set("metadata", meta).build());
            }
            if s.folders.contains_key(&path) {
                let meta = s.meta(&path).unwrap();
                let prefix = format!("{path}/");
                s.files.retain(|k, _| !k.starts_with(&prefix));
                s.folders.retain(|k, _| k != &path && !k.starts_with(&prefix));
                s.changed(&path);
                return json_answer(200, &ObjectBuilder::new().set("metadata", meta).build());
            }
            refusal(409, "path_lookup/not_found/")
        }
        "2/files/get_metadata" => {
            let path = rpc().unwrap().get("path").and_then(Json::as_str).unwrap().to_lowercase();
            match s.meta(&path) {
                Some(meta) => json_answer(200, &meta),
                None => refusal(409, "path/not_found/"),
            }
        }
        "2/files/list_folder/get_latest_cursor" => {
            let path = rpc().unwrap().get("path").and_then(Json::as_str).unwrap().to_lowercase();
            if !path.is_empty() && !s.folders.contains_key(&path) {
                return refusal(409, "path/not_found/");
            }
            json_answer(200, &ObjectBuilder::new().set("cursor", watch_cursor(s.seq, &path)).build())
        }
        "2/files/list_folder/continue" if rpc().unwrap().get("cursor").and_then(Json::as_str).is_some_and(|c| c.starts_with("watch|")) => {
            let (seq, path) = parse_watch_cursor(rpc().unwrap().get("cursor").and_then(Json::as_str).unwrap());
            if seq < s.reset_before {
                return refusal(409, "reset/");
            }
            let entries: Vec<Json> = s
                .changed_since(seq, &path)
                .iter()
                .map(|lower| {
                    s.meta(lower).unwrap_or_else(|| {
                        ObjectBuilder::new()
                            .set(".tag", "deleted")
                            .set("name", lower.rsplit('/').next().unwrap())
                            .set("path_lower", lower.as_str())
                            .set("path_display", lower.as_str())
                            .build()
                    })
                })
                .collect();
            json_answer(
                200,
                &ObjectBuilder::new().set("entries", Json::Array(entries)).set("has_more", false).set("cursor", watch_cursor(s.seq, &path)).build(),
            )
        }
        "2/files/list_folder" | "2/files/list_folder/continue" => {
            let arg = rpc().unwrap();
            let (path, recursive, offset) = match arg.get("cursor").and_then(Json::as_str) {
                Some(cursor) => {
                    let mut parts = cursor.splitn(3, '|');
                    let offset: usize = parts.next().unwrap().parse().unwrap();
                    let recursive = parts.next().unwrap() == "r";
                    (parts.next().unwrap().to_string(), recursive, offset)
                }
                None => {
                    let path = arg.get("path").and_then(Json::as_str).unwrap().to_lowercase();
                    if s.files.contains_key(&path) {
                        return refusal(409, "path/not_folder/");
                    }
                    // "" is Dropbox's top level.
                    if !path.is_empty() && !s.folders.contains_key(&path) {
                        return refusal(409, "path/not_found/");
                    }
                    (path, arg.get("recursive").and_then(Json::as_bool).unwrap_or(false), 0)
                }
            };
            let prefix = format!("{path}/");
            let inside = |p: &String| p.starts_with(&prefix) && (recursive || !p[prefix.len()..].contains('/'));
            let mut all: Vec<Json> = Vec::new();
            for folder in s.folders.keys().filter(|p| inside(p)) {
                all.push(s.meta(folder).unwrap());
            }
            for file in s.files.keys().filter(|p| inside(p)) {
                all.push(s.meta(file).unwrap());
            }
            let page: Vec<Json> = all.iter().skip(offset).take(s.page).cloned().collect();
            let more = offset + page.len() < all.len();
            json_answer(
                200,
                &ObjectBuilder::new()
                    .set("entries", Json::Array(page.clone()))
                    .set("has_more", more)
                    .set("cursor", format!("{}|{}|{path}", offset + page.len(), if recursive { "r" } else { "n" }))
                    .build(),
            )
        }
        "2/users/get_current_account" => json_answer(
            200,
            &ObjectBuilder::new()
                .set("name", ObjectBuilder::new().set("display_name", "Test Person").build())
                .set("email", "test@example.com")
                .build(),
        ),
        "2/auth/token/revoke" => {
            s.revoked = true;
            tiny_http::Response::from_data(b"null".to_vec())
        }
        _ => refusal(404, "unknown route"),
    }
}

fn watch_cursor(seq: u64, folder: &str) -> String {
    format!("watch|{seq}|{folder}")
}

fn parse_watch_cursor(cursor: &str) -> (u64, String) {
    let mut parts = cursor.splitn(3, '|').skip(1);
    (parts.next().unwrap().parse().unwrap(), parts.next().unwrap().to_string())
}

/// `list_folder/longpoll`, on the notify endpoint: no token taken, the lock held only to look. Answers when something
/// changed in the cursor's folder, or after the shorter of the wait asked and `longpoll_wait`.
fn longpoll(state: &Mutex<State>, request: &tiny_http::Request, body: &[u8]) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let arg = Json::parse(body).ok();
    let cursor = arg.as_ref().and_then(|a| a.get("cursor")).and_then(Json::as_str).map(String::from);
    let timeout = arg.as_ref().and_then(|a| a.get("timeout")).and_then(Json::as_i64).unwrap_or(30);
    let wait = {
        let mut s = state.lock().unwrap();
        s.calls.push("2/files/list_folder/longpoll".into());
        s.longpolls.push((Instant::now(), timeout));
        if request.headers().iter().any(|h| h.field.equiv("Authorization")) {
            return refusal(400, "the long poll takes no token");
        }
        if !(30..=480).contains(&timeout) {
            return refusal(400, "timeout: 30 to 480");
        }
        s.longpoll_wait.min(Duration::from_secs(timeout as u64))
    };
    let Some((seq, path)) = cursor.filter(|c| c.starts_with("watch|")).map(|c| parse_watch_cursor(&c)) else {
        return refusal(400, "not a cursor");
    };
    let until = Instant::now() + wait;
    loop {
        {
            let mut s = state.lock().unwrap();
            if seq < s.reset_before {
                return refusal(409, "reset/");
            }
            let changes = !s.changed_since(seq, &path).is_empty();
            if changes || Instant::now() >= until {
                let backoff = s.backoff.take();
                return json_answer(200, &ObjectBuilder::new().set("changes", changes).maybe("backoff", backoff).build());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The result header as Dropbox sends it: JSON with everything past ASCII escaped.
fn flock_dropbox_header(json: &Json) -> String {
    let mut out = String::new();
    for c in json.to_compact().chars() {
        if (c as u32) < 0x7f {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}
