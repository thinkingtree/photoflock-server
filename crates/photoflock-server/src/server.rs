//! The status page: a tiny HTTP server (`http.rs`). `GET /` is the page (its script and style are served beside it,
//! nothing from elsewhere), `GET /api/status` the status as JSON, `GET /healthz` a liveness answer for Docker. No
//! request names a file: every path is one of these fixed few, so no request can read the file system.
//!
//! Anyone on the LAN may read the status (not whose Dropbox it is). **The page's actions** need a browser the owner
//! signed in (`owner.rs`: an app's ticket, the log code or a pairing code), and touch only the
//! helper's own state, never a photo or the library's other files: managing devices (allow one, remove one, rotate the
//! key now) and, with the library in Dropbox, the connection (begin a sign-in, finish it with the
//! code Dropbox showed, choose the library's folder, disconnect). Every `POST`, signing in included, needs a JSON body
//! (which a page elsewhere can't send without a CORS preflight this server never grants) and, when the browser sends
//! one, an `Origin` naming this host. The session is a bearer token the page keeps in its own (per-port) storage,
//! not a cookie, which the browser would also send to every other service on the NAS's address.
//!
//! Requests must name the helper by an IP address, `localhost`, a `.local` name or a name in `hosts`
//! (`PHOTOFLOCK_STATUS_HOSTS`): a web page elsewhere that points its own name at the NAS (DNS rebinding) is refused.

use crate::access::Access;
use crate::dropbox::Link;
use crate::http::{self, Handler, Request, Response};
use crate::inboxes::Inboxes;
use crate::keys::Keys;
use crate::owner::{Owner, Refused, Session};
use crate::status::Status;
use flock_format::json::{Json, ObjectBuilder};
use flock_protocol::AllowedHow;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Leaves the names of `folders` (the longest first) out of every text in `json`.
fn hide(json: &mut Json, folders: &[String]) {
    match json {
        Json::String(text) => {
            for folder in folders.iter().filter(|folder| folder.len() > 1) {
                if text.contains(folder.as_str()) {
                    *text = text.replace(folder.as_str(), "an Inbox");
                }
            }
        }
        Json::Array(items) => items.iter_mut().for_each(|item| hide(item, folders)),
        Json::Object(map) => map.values_mut().for_each(|value| hide(value, folders)),
        _ => {}
    }
}

const PAGE: &str = include_str!("page/index.html");
const SCRIPT: &str = include_str!("page/app.js");
const STYLE: &str = include_str!("page/app.css");

const LIMITS: http::Limits = http::Limits {
    connections: 16,
    head_deadline: Duration::from_secs(10),
    idle: Duration::from_secs(10),
    body: 4 * 1024,
    long_body: Duration::from_secs(10),
    keep_alive: false,
};

pub struct Server {
    pub status: Arc<Status>,
    /// Who may manage the helper from the page.
    pub owner: Arc<Owner>,
    /// Host names the page may be reached by besides IP addresses, `localhost` and `.local` names.
    pub hosts: Vec<String>,
    pub clock: flock_store::Clock,
    /// The devices enrolled with the API, and its key, when the API is on.
    pub access: Option<Arc<Access>>,
    pub keys: Option<Arc<Keys>>,
    /// The Dropbox connection, when the library is in Dropbox.
    pub link: Option<Arc<Link>>,
    /// The helper couldn't tell where the library is (`LibrarySource::Undecided`): the page says what to set.
    pub undecided: bool,
    /// The Inboxes, for allowing the folders the Macs name.
    pub inboxes: Option<Arc<Inboxes>>,
}

impl Server {
    /// Whether a request naming `host` (its `Host` header, port and all) may be answered.
    pub fn allows_host(&self, host: Option<&str>) -> bool {
        let Some(host) = host.map(str::trim) else { return true };
        // `[::1]:8787`, `192.168.1.10:8787`, `diskstation.local`
        let name = if let Some(rest) = host.strip_prefix('[') {
            match rest.split_once(']') {
                Some((address, _)) => return address.parse::<std::net::Ipv6Addr>().is_ok(),
                None => return false,
            }
        } else {
            host.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map(|(name, _)| name).unwrap_or(host)
        };
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        name.parse::<std::net::Ipv4Addr>().is_ok()
            || name == "localhost"
            || (name.ends_with(".local") && name.len() > ".local".len())
            || self.hosts.iter().any(|h| h.eq_ignore_ascii_case(&name))
    }

    /// The session of the browser the request comes from (its bearer token), when it's signed in: by the log code, or by a
    /// device that's still allowed.
    fn session(&self, request: &Request) -> Option<Session> {
        self.owner.session(request.bearer()?).filter(|session| self.stands(session))
    }

    fn stands(&self, session: &Session) -> bool {
        match (&session.grant, &self.access) {
            (Some(grant), Some(access)) => access.holds(grant),
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    fn signed_in(&self, request: &Request) -> bool {
        self.session(request).is_some()
    }

    /// The status, with the API's devices and key schedule when it's on (never the key itself), and where the library
    /// is (never a token).
    fn snapshot(&self, viewer: Option<&Session>) -> Json {
        let signed_in = viewer.is_some();
        let mut json = self.status.snapshot((self.clock)());
        if let Json::Object(map) = &mut json {
            let mut library = match &self.link {
                Some(link) => link.snapshot(),
                None if self.undecided => ObjectBuilder::new().set("kind", "undecided").set("problem", crate::config::UNDECIDED).build(),
                None => ObjectBuilder::new().set("kind", "folder").build(),
            };
            if let Json::Object(library) = &mut library {
                library.insert("canManage".into(), signed_in.into());
                // Anyone on the LAN reads the status: not whose Dropbox it is.
                if !signed_in {
                    library.remove("account");
                    library.remove("email");
                }
            }
            map.insert("library".into(), library);
            map.insert(
                "owner".into(),
                ObjectBuilder::new().set("signedIn", signed_in).maybe("browsers", signed_in.then(|| self.owner.browsers())).build(),
            );
            // Names of folders in someone's Dropbox: not for anyone on the LAN.
            if let (Some(inboxes), true) = (&self.inboxes, signed_in) {
                map.insert("inboxChoices".into(), inboxes.choices());
            }
            if !signed_in {
                // It names folders as each Mac spells them, also ones never served.
                if let Some(Json::Object(inbox)) = map.get_mut("inbox") {
                    inbox.insert("text".into(), "sign in to see which folders are watched".into());
                }
                let private = self.inboxes.as_ref().map(|inboxes| inboxes.private_folders()).unwrap_or_default();
                map.values_mut().for_each(|value| hide(value, &private));
            }
            if let Some(access) = &self.access {
                // Anyone on the LAN reads the status: names and times, not what names a device to the server.
                let mut list = access.list(viewer.and_then(|v| v.grant.as_deref())).to_json();
                if let (false, Json::Object(list)) = (signed_in, &mut list) {
                    if let Some(Json::Array(devices)) = list.get_mut("devices") {
                        for device in devices {
                            if let Json::Object(device) = device {
                                device.remove("id");
                            }
                        }
                    }
                }
                map.insert("paired".into(), list);
            }
            if let Some(keys) = &self.keys {
                let state = keys.state();
                map.insert(
                    "connect".into(),
                    ObjectBuilder::new()
                        .set("autoConnect", state.auto_connect)
                        .maybe("keyCreatedAt", state.key_created_at)
                        .maybe("nextRotationAt", state.next_rotation_at)
                        .maybe("previousAcceptedUntil", state.previous_accepted_until)
                        .set("published", state.published)
                        .set("canManage", signed_in)
                        .build(),
                );
            }
        }
        json
    }

    /// What every `POST` needs: a JSON body and an `Origin` (when sent) naming this host. The refusal, or nil.
    fn refuse_elsewhere(request: &Request) -> Option<Response> {
        let json_body = request.header("content-type").is_some_and(|t| t.split(';').next().is_some_and(|t| t.trim() == "application/json"));
        let origin_ok = request.header("origin").is_none_or(|origin| {
            let host = origin.split_once("://").map(|(_, rest)| rest).unwrap_or(origin);
            request.header("host").is_some_and(|h| h.eq_ignore_ascii_case(host))
        });
        (!json_body || !origin_ok).then(|| Response::text(403, "refused: not from this page\n"))
    }

    /// Every action's checks: from this page, and a signed-in browser. The refusal, or nil to go ahead.
    fn refuse(&self, request: &Request) -> Option<Response> {
        if let Some(refusal) = Self::refuse_elsewhere(request) {
            return Some(refusal);
        }
        if !self.signed_in(request) {
            return Some(Response::new(401, "application/json", r#"{"error":"sign in"}"#));
        }
        None
    }

    /// The session that signs this browser in, for the page to keep, and the status as it now sees it.
    fn signed_in_as(&self, session: &str) -> Response {
        // By a device removed since it asked for the link or code: signed in to nothing.
        let Some(viewer) = self.owner.session(session).filter(|s| self.stands(s)) else {
            let _ = self.owner.sign_out(Some(session));
            return Response::text(403, "the device that signed this browser in was removed\n");
        };
        Response::json(200, &ObjectBuilder::new().set("session", session).set("status", self.snapshot(Some(&viewer))).build())
    }

    /// `POST /api/owner/code` (`{"code"}`), `/ticket` (`{"ticket"}`): sign a browser in. `/pair` (a code
    /// for another browser) and `/signout` (`{"everywhere"}`) need one signed in already.
    fn owner_action(&self, request: &Request) -> Response {
        if let Some(refusal) = Self::refuse_elsewhere(request) {
            return refusal;
        }
        let body = Json::parse(&request.body).ok();
        let field = |key: &str| body.as_ref().and_then(|j| j.get(key)).and_then(Json::as_str);
        match request.path.as_str() {
            "/api/owner/code" => match self.owner.code_sign_in(field("code").unwrap_or(""), request.peer) {
                Ok(token) => self.signed_in_as(&token),
                Err(Refused::Wrong) => Response::text(403, "that code isn't a current one\n"),
                Err(Refused::Resting(until)) => {
                    Response::text(429, "too many wrong codes: wait a minute\n").with("Retry-After", (until - (self.clock)()).max(1).to_string())
                }
                Err(Refused::Failed(e)) => Response::text(503, &format!("{e}\n")),
            },
            "/api/owner/ticket" => match self.owner.ticket_sign_in(field("ticket").unwrap_or("")) {
                Some(Ok(token)) => self.signed_in_as(&token),
                Some(Err(e)) => Response::text(503, &format!("{e}\n")),
                None => Response::text(403, "that link was used or expired: open the helper from the app again\n"),
            },
            "/api/owner/pair" | "/api/owner/signout" => {
                if let Some(refusal) = self.refuse(request) {
                    return refusal;
                }
                if request.path == "/api/owner/pair" {
                    let Some(session) = self.session(request) else { return Response::text(401, "sign in\n") };
                    return match self.owner.new_pairing_code(session) {
                        Ok((code, expires)) => Response::json(200, &ObjectBuilder::new().set("code", code).set("expiresAt", expires).build()),
                        Err(e) => Response::text(503, &format!("{e}\n")),
                    };
                }
                let everywhere = body.as_ref().and_then(|j| j.get("everywhere")).and_then(Json::as_bool).unwrap_or(false);
                match self.owner.sign_out(if everywhere { None } else { request.bearer() }) {
                    Ok(()) => Response::json(200, &self.snapshot(None)),
                    Err(e) => Response::text(503, &format!("{e}\n")),
                }
            }
            _ => Response::text(404, "not found\n"),
        }
    }

    /// `POST /api/dropbox/begin`, `/finish` (`{"code"}`), `/library` (`{"folder"}`), `/disconnect`.
    fn dropbox(&self, request: &Request) -> Response {
        if let Some(refusal) = self.refuse(request) {
            return refusal;
        }
        let Some(link) = &self.link else { return Response::text(404, "the library isn't in Dropbox\n") };
        let field = |key: &str| Json::parse(&request.body).ok().and_then(|j| j.get(key).and_then(Json::as_str).map(String::from));
        let done = match request.path.as_str() {
            "/api/dropbox/begin" => match link.begin() {
                Ok(url) => {
                    return Response::json(
                        200,
                        &ObjectBuilder::new().set("authorizeURL", url).set("status", self.snapshot(self.session(request).as_ref())).build(),
                    );
                }
                Err(e) => Err(e),
            },
            "/api/dropbox/finish" => match field("code") {
                Some(code) => link.finish(&code),
                None => return Response::text(400, "which code?\n"),
            },
            "/api/dropbox/library" => match field("folder") {
                Some(folder) => link.choose(&folder),
                None => return Response::text(400, "which folder?\n"),
            },
            "/api/dropbox/disconnect" => link.disconnect(),
            _ => return Response::text(404, "not found\n"),
        };
        match done {
            Ok(()) => Response::json(200, &self.snapshot(self.session(request).as_ref())),
            Err(e) => Response::text(409, &format!("{e}\n")),
        }
    }

    /// `POST /api/inbox/allow` (`{"folder", "allowed"}`): whether the helper reads a folder a Mac names as its Inbox.
    fn inbox(&self, request: &Request) -> Response {
        if let Some(refusal) = self.refuse(request) {
            return refusal;
        }
        let Some(inboxes) = &self.inboxes else { return Response::text(404, "no Inbox is served\n") };
        let body = Json::parse(&request.body).ok();
        let folder = body.as_ref().and_then(|j| j.get("folder")).and_then(Json::as_str);
        let allowed = body.as_ref().and_then(|j| j.get("allowed")).and_then(Json::as_bool);
        let (Some(folder), Some(allowed), "/api/inbox/allow") = (folder, allowed, request.path.as_str()) else {
            return Response::text(400, "which folder, and is it allowed?\n");
        };
        match inboxes.allow(folder, allowed) {
            Ok(true) => Response::json(200, &self.snapshot(self.session(request).as_ref())),
            Ok(false) => Response::text(404, "no Mac names that folder as its Inbox any more\n"),
            Err(e) => Response::text(503, &format!("{e}\n")),
        }
    }

    /// `POST /api/devices/allow`, `/remove` (`{"device"}`, its `DeviceEntry.id`), `/edits` (`{"device", "edits"}`), `/reviewed`; `/api/key/rotate`.
    fn act(&self, request: &Request) -> Response {
        if let Some(refusal) = self.refuse(request) {
            return refusal;
        }
        let (Some(access), Some(keys)) = (&self.access, &self.keys) else { return Response::text(404, "the API is off\n") };
        let device = Json::parse(&request.body).ok().and_then(|j| j.get("device").and_then(Json::as_str).map(String::from));
        let done = match (request.path.as_str(), device) {
            ("/api/devices/allow", Some(device)) => access.allow(&device, AllowedHow::Page, None).map_err(|e| e.to_string()),
            ("/api/devices/remove", Some(device)) => access.remove(&device).map_err(|e| e.to_string()),
            ("/api/devices/edits", Some(device)) => match Json::parse(&request.body).ok().and_then(|j| j.get("edits").and_then(Json::as_bool)) {
                Some(edits) => access.set_edits(&device, edits).map_err(|e| e.to_string()),
                None => return Response::text(400, "on or off?\n"),
            },
            ("/api/devices/reviewed", _) => {
                access.reviewed(self.session(request).and_then(|s| s.grant).as_deref()).map(|_| true).map_err(|e| e.to_string())
            }
            ("/api/key/rotate", _) => keys.rotate_now().map(|_| true),
            ("/api/devices/allow" | "/api/devices/remove" | "/api/devices/edits", None) => return Response::text(400, "which device?\n"),
            _ => return Response::text(404, "not found\n"),
        };
        match done {
            // Removing the device this browser goes back to signs it out.
            Ok(true) => Response::json(200, &self.snapshot(self.session(request).as_ref())),
            Ok(false) => Response::text(404, "that device changed or is gone: look at the list again\n"),
            Err(e) => Response::text(503, &format!("{e}\n")),
        }
    }
}

impl Handler for Server {
    fn handle(&self, request: &Request) -> Response {
        if !self.allows_host(request.header("host")) {
            return Response::text(421, "this helper answers to its IP address, a .local name or PHOTOFLOCK_STATUS_HOSTS\n");
        }
        let path = request.path.as_str();
        if request.method == "POST" && (path.starts_with("/api/devices/") || path.starts_with("/api/key/")) {
            return self.act(request);
        }
        if request.method == "POST" && path.starts_with("/api/owner/") {
            return self.owner_action(request);
        }
        if request.method == "POST" && path.starts_with("/api/inbox/") {
            return self.inbox(request);
        }
        if request.method == "POST" && path.starts_with("/api/dropbox/") {
            return self.dropbox(request);
        }
        if request.method != "GET" && request.method != "HEAD" {
            return Response::text(405, "read-only\n").with("Allow", "GET, HEAD");
        }
        match path {
            "/" | "/index.html" => Response::new(200, "text/html; charset=utf-8", PAGE),
            "/app.js" => Response::new(200, "text/javascript; charset=utf-8", SCRIPT),
            "/app.css" => Response::new(200, "text/css; charset=utf-8", STYLE),
            "/healthz" => Response::text(200, "ok\n"),
            "/api/status" => Response::json(200, &self.snapshot(self.session(request).as_ref())),
            _ => Response::text(404, "not found\n"),
        }
    }

    fn common_headers(&self) -> &'static str {
        "X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'\r\n"
    }
}

impl Server {
    /// Serves on `address` on threads of its own until the process ends.
    pub fn start(self, address: SocketAddr) -> io::Result<SocketAddr> {
        let server = Arc::new(self);
        http::accept(TcpListener::bind(address)?, &LIMITS, move |stream| {
            let _ = http::serve_connection(stream, server.as_ref(), &LIMITS);
        })
    }
}

/// `--health`: asks the status server at `address` whether it answers, for Docker's health check (the image has no
/// curl). A server bound to every address is asked on this machine's loopback.
pub fn check_health(address: SocketAddr) -> bool {
    let mut address = address;
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() { [127, 0, 0, 1].into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
    }
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(3)) else { return false };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    if stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").is_err() {
        return false;
    }
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).is_ok() && line.starts_with("HTTP/1.1 200")
}
