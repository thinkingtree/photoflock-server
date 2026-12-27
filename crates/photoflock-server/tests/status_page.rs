//! The status page: what it serves, that it serves nothing else, and that its JSON says what a pass is doing.

#[allow(dead_code)]
#[path = "../../flock-dropbox/tests/mock/mod.rs"]
mod mock;

use flock_format::json::Json;
use photoflock_server::http::{Handler, Request, Response};
use photoflock_server::owner::Owner;
use photoflock_server::server::{check_health, Server};
use photoflock_server::status::{Device, Finished, FolderFinished, LibraryFinished, Phase, Status};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

const NOW: i64 = 1_800_000_000;

static SERVERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn server() -> (Server, Arc<Status>) {
    let status = Arc::new(Status::new("6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f", "DiskStation", NOW - 100));
    let n = SERVERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("photoflock-server-status-owner-{}-{n}.sqlite", std::process::id()));
    photoflock_server::db::remove(&path);
    (
        Server {
            status: status.clone(),
            owner: Arc::new(Owner::open(&path, Arc::new(|| NOW), |_| {}).unwrap()),
            hosts: vec!["nas.home.arpa".into()],
            clock: Arc::new(|| NOW),
            access: None,
            keys: None,
            link: None,
            undecided: false,
            inboxes: None,
        },
        status,
    )
}

/// Answers a request from its method, target, `Host` and `Authorization`.
fn respond(server: &Server, method: &str, target: &str, host: Option<&str>, authorization: Option<&str>) -> Response {
    let mut headers = Vec::new();
    if let Some(host) = host {
        headers.push(("Host", host));
    }
    if let Some(authorization) = authorization {
        headers.push(("Authorization", authorization));
    }
    server.handle(&Request::new(method, target, &headers))
}

fn post(server: &Server, path: &str, headers: &[(&str, &str)], body: &str) -> Response {
    let mut request = Request::new("POST", path, headers);
    request.body = body.as_bytes().to_vec();
    server.handle(&request)
}

/// Only the signed-in owner sees or decides which folders the Macs name are read.
#[test]
fn inboxes_are_allowed_by_the_owner_alone() {
    use photoflock_server::inboxes::{Inbox, Inboxes};
    let data = std::env::temp_dir().join(format!("photoflock-server-status-inboxes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let inboxes = Arc::new(Inboxes::open(&data, &photoflock_server::inboxes::InboxSetting::Auto, &[]));
    let asking = Json::parse(br#"{"id":"folder-0123456789abcdef","at":"asking","detail":"/Private"}"#).unwrap();
    inboxes.set(vec![Inbox::from_json(&asking).unwrap()]).unwrap();
    let (mut server, _) = server();
    server.inboxes = Some(inboxes.clone());
    let body = r#"{"folder":"/Private","allowed":true}"#;
    let status = |bearer: Option<&str>| String::from_utf8(respond(&server, "GET", "/api/status", Some(HOST.1), bearer).bytes().to_vec()).unwrap();
    assert_eq!(post(&server, "/api/inbox/allow", &[HOST, JSON_TYPE], body).code, 401);
    assert!(!status(None).contains("/Private") && !inboxes.is_allowed("/Private"));

    let session = sign_in(&server);
    assert!(status(Some(&session)).contains("/Private"));
    let elsewhere = [HOST, JSON_TYPE, ("Authorization", session.as_str()), ("Origin", "http://elsewhere.example")];
    assert_eq!(post(&server, "/api/inbox/allow", &elsewhere, body).code, 403);
    let signed_in = [HOST, JSON_TYPE, ("Authorization", session.as_str())];
    assert_eq!(post(&server, "/api/inbox/allow", &signed_in, r#"{"folder":"/Other","allowed":true}"#).code, 404);
    assert_eq!(post(&server, "/api/inbox/allow", &signed_in, body).code, 200);
    assert!(inboxes.is_allowed("/Private"));
    server.status.inbox(Some("/Never served not watched".into()), None);
    assert!(status(Some(&session)).contains("/Never served") && !status(None).contains("Never served"));
    server.status.problem(1, "/Private/a.jpg: couldn't be read".into());
    assert!(status(Some(&session)).contains("/Private/a.jpg") && !status(None).contains("Private"));
    let _ = std::fs::remove_dir_all(&data);
}

const HOST: (&str, &str) = ("Host", "192.168.1.10:8787");
const JSON_TYPE: (&str, &str) = ("Content-Type", "application/json");

fn json(body: &[u8]) -> Json {
    Json::parse(body).unwrap()
}

/// The `Authorization` header a browser sends after signing in: the session the sign-in answered with.
fn session_from(response: &Response) -> String {
    assert_eq!(response.code, 200, "{}", String::from_utf8_lossy(response.bytes()));
    assert!(!response.headers.iter().any(|(name, _)| *name == "Set-Cookie"), "no cookie: every service on the NAS's address would get it");
    format!("Bearer {}", json(response.bytes()).get("session").and_then(Json::as_str).unwrap())
}

/// Signs a browser in with the code in the helper's log.
fn sign_in(server: &Server) -> String {
    let body = format!(r#"{{"code":"{}"}}"#, server.owner.log_code_for_test());
    session_from(&post(server, "/api/owner/code", &[HOST, JSON_TYPE], &body))
}

#[test]
fn the_json_says_what_the_pass_is_doing() {
    let (server, status) = server();
    status.begin_pass(3, NOW - 60);
    status.phase(Phase::Reading);
    status.progress(|p| {
        p.listed = 10;
        p.listed_bytes = 5000;
        p.to_read = 4;
        p.to_read_bytes = 4000;
        p.read = 1;
        p.read_bytes = 1000;
        p.reused = 6;
    });
    status.devices(vec![Device {
        id: "0123456789abcdef0123456789abcdef".into(),
        name: "Sam's MacBook".into(),
        helper: false,
        active: true,
        seen_at: NOW - 3600,
        digests: Some(42),
        archive_owner: true,
    }]);
    status.problem(NOW - 5, "Camera/x.jpg: Permission denied".into());
    let response = respond(&server, "GET", "/api/status", Some("192.168.1.10:8787"), None);
    assert_eq!((response.code, response.content_type), (200, "application/json"));
    let body = json(response.bytes());
    assert_eq!(body.get("phase").and_then(Json::as_str), Some("reading"));
    assert_eq!(body.get("name").and_then(Json::as_str), Some("DiskStation"));
    let progress = body.get("progress").unwrap();
    assert_eq!(progress.get("pass").and_then(Json::as_i64), Some(3));
    assert_eq!(progress.get("toReadBytes").and_then(Json::as_i64), Some(4000));
    assert_eq!(progress.get("readBytes").and_then(Json::as_i64), Some(1000));
    assert_eq!(body.get("devices").and_then(Json::as_array).map(Vec::len), Some(1));
    assert_eq!(body.get("devices").unwrap().as_array().unwrap()[0].get("digests").and_then(Json::as_i64), Some(42));
    assert_eq!(body.get("problems").unwrap().as_array().unwrap()[0].get("text").and_then(Json::as_str), Some("Camera/x.jpg: Permission denied"));
    assert!(body.get("previews").is_none(), "previews off: nothing said");

    // Previews: the mode, what the store holds, and why photos have none; the phase's progress.
    let summary = photoflock_server::previews::Summary {
        generated: 5,
        nas: 3,
        bytes: 2_500_000,
        missing: vec![("format".into(), 2), ("no-nas-thumbnail".into(), 1)],
        held_out: 1,
    };
    status.previews(summary.to_json(photoflock_server::previews::Mode::Generate { edge: 2048, limit: Some(1 << 30) }));
    status.phase(Phase::Previews);
    status.progress(|p| {
        p.previews_to_make = 9;
        p.previews_made = 4;
    });
    let body = json(respond(&server, "GET", "/api/status", Some("192.168.1.10:8787"), None).bytes());
    assert_eq!(body.get("phase").and_then(Json::as_str), Some("previews"));
    let progress = body.get("progress").unwrap();
    assert_eq!((progress.get("previewsToMake").and_then(Json::as_i64), progress.get("previewsMade").and_then(Json::as_i64)), (Some(9), Some(4)));
    let previews = body.get("previews").unwrap();
    assert_eq!(
        previews.to_compact(),
        r#"{"bytes":2500000,"edge":2048,"generated":5,"heldOut":1,"limitBytes":1073741824,"missing":{"format":2,"no-nas-thumbnail":1},"mode":"generate","nas":3}"#
    );

    // A finished pass: progress gone, the last pass and what it wrote kept.
    status.finish_pass(
        Finished {
            at: NOW,
            seconds: 12.0,
            files: 10,
            read: 4,
            complete: true,
            archive: Some("0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c".into()),
            facts: Some("saved (2 new files)".into()),
            base: Some("unchanged".into()),
            note: None,
            library: Some(LibraryFinished {
                id: Some("5d0f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c".into()),
                files: 7,
                read: 7,
                mirrored: 5,
                from_dropbox: 1,
                not_read: 1,
                downloaded: 1,
                facts: Some("saved (1 new files)".into()),
                base: Some("saved (3 new files)".into()),
                note: None,
            }),
            folders: vec![FolderFinished {
                folder: "/Camera Uploads".into(),
                listed: 3,
                indexed: 2,
                downloaded: 2,
                base: Some("saved (2 new files)".into()),
                note: None,
            }],
        },
        Some(10),
        Some(NOW + 3600),
    );
    status.phase(Phase::Idle);
    let body = json(respond(&server, "GET", "/api/status", Some("192.168.1.10:8787"), None).bytes());
    assert!(body.get("progress").is_none());
    assert_eq!(body.get("lastWritten").and_then(|w| w.get("facts")).and_then(Json::as_str), Some("saved (2 new files)"));
    let library = body.get("lastPass").and_then(|l| l.get("library")).unwrap();
    assert_eq!(library.get("mirrored").and_then(Json::as_i64), Some(5));
    assert_eq!(library.get("fromDropbox").and_then(Json::as_i64), Some(1));
    assert_eq!(library.get("notRead").and_then(Json::as_i64), Some(1));
    let folders = body.get("lastPass").and_then(|l| l.get("folders")).and_then(Json::as_array).unwrap();
    assert_eq!(folders[0].get("folder").and_then(Json::as_str), Some("/Camera Uploads"));
    assert_eq!(folders[0].get("indexed").and_then(Json::as_i64), Some(2));
    assert_eq!(library.get("browseIndex").and_then(Json::as_str), Some("saved (3 new files)"));
    assert_eq!(body.get("nextPassAt").and_then(Json::as_i64), Some(NOW + 3600));
    assert_eq!(body.get("catalogFiles").and_then(Json::as_i64), Some(10));

    // A pass over the Inbox alone: its line changes, the rest of the last pass and the next pass's time stand.
    status.inbox(Some("watched in Dropbox: /Camera Uploads".into()), Some(NOW - 10));
    status.begin_inbox_pass(NOW);
    let body = json(respond(&server, "GET", "/api/status", Some("192.168.1.10:8787"), None).bytes());
    assert_eq!(body.get("progress").and_then(|p| p.get("pass")).and_then(Json::as_i64), Some(0));
    status.finish_folders(vec![FolderFinished {
        folder: "/Camera Uploads".into(),
        listed: 4,
        indexed: 4,
        downloaded: 2,
        base: Some("saved (1 new files)".into()),
        note: None,
    }]);
    let body = json(respond(&server, "GET", "/api/status", Some("192.168.1.10:8787"), None).bytes());
    assert!(body.get("progress").is_none());
    for last in ["lastPass", "lastWritten"] {
        let folders = body.get(last).and_then(|l| l.get("folders")).and_then(Json::as_array).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].get("indexed").and_then(Json::as_i64), Some(4), "{last}");
    }
    assert_eq!(body.get("lastPass").and_then(|l| l.get("files")).and_then(Json::as_i64), Some(10));
    assert_eq!(body.get("nextPassAt").and_then(Json::as_i64), Some(NOW + 3600));
    let inbox = body.get("inbox").unwrap();
    assert_eq!(inbox.get("text").and_then(Json::as_str), Some("sign in to see which folders are watched"));
    assert_eq!(inbox.get("changedAt").and_then(Json::as_i64), Some(NOW - 10));
}

#[test]
fn only_its_own_few_paths_are_served_and_nothing_is_written() {
    let (server, _) = server();
    assert_eq!(respond(&server, "GET", "/", Some("192.168.1.10:8787"), None).content_type, "text/html; charset=utf-8");
    assert_eq!(respond(&server, "GET", "/app.js", Some("192.168.1.10:8787"), None).code, 200);
    assert_eq!(respond(&server, "GET", "/healthz?x=1", Some("192.168.1.10:8787"), None).code, 200);
    for path in ["/../etc/passwd", "/%2e%2e/etc/passwd", "/photos/clock.jpg", "/api/status/../../catalog.sqlite", "//etc/passwd", "/data/device-id"] {
        assert_eq!(respond(&server, "GET", path, Some("192.168.1.10:8787"), None).code, 404, "{path}");
    }
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        assert_eq!(respond(&server, method, "/api/status", Some("192.168.1.10:8787"), None).code, 405, "{method}");
    }
    // The page loads nothing from elsewhere.
    let page = String::from_utf8(respond(&server, "GET", "/", Some("192.168.1.10:8787"), None).bytes().to_vec()).unwrap();
    assert!(!page.contains("http://") && !page.contains("https://"));
}

/// An access list with one allowed device: where it is, the device's token, and the list.
fn allowing_one() -> ((std::path::PathBuf, String), Arc<photoflock_server::access::Access>) {
    use photoflock_server::access::{Access, Source};
    let path = std::env::temp_dir().join(format!("photoflock-server-status-access-{}.sqlite", std::process::id()));
    photoflock_server::db::remove(&path);
    let access = Arc::new(Access::open(&path, Arc::new(|| NOW)).unwrap());
    let key = flock_protocol::ConnectKey { helper: "helper".into(), key_id: "k".into(), secret: [7; 32], created_at: 0 };
    let request = flock_protocol::EnrolRequest::new(&key, &access.nonce(None).unwrap(), "mac-1", "Sam's Mac");
    let token = access.enrol("helper", "certificate", &request, None, |_| Some(([7; 32], Source::Library))).unwrap().token;
    ((path, token), access)
}

#[test]
fn a_browser_signs_in_with_the_log_code_then_others_with_a_pairing_code() {
    let (mut server, _) = server();
    let (path, access) = allowing_one();
    let grant = match access.bearer(&path.1).unwrap() {
        photoflock_server::access::Bearer::Known(known) => known.grant.unwrap(),
        other => panic!("{other:?}"),
    };
    server.access = Some(access);
    let status = |authorization: Option<&str>| json(respond(&server, "GET", "/api/status", Some("192.168.1.10:8787"), authorization).bytes());
    let signed_in = |json: &Json| json.get("owner").and_then(|o| o.get("signedIn")).and_then(Json::as_bool);
    assert_eq!(signed_in(&status(None)), Some(false));
    // Being on the LAN isn't enough: there is nothing to claim.
    assert_eq!(post(&server, "/api/owner/claim", &[HOST, JSON_TYPE], "{}").code, 404);

    // Signing in is a request from this page, to this helper by a name it answers to.
    let code = format!(r#"{{"code":"{}"}}"#, server.owner.log_code_for_test());
    assert_eq!(post(&server, "/api/owner/code", &[HOST], &code).code, 403, "not JSON");
    assert_eq!(post(&server, "/api/owner/code", &[HOST, JSON_TYPE, ("Origin", "http://evil.example")], &code).code, 403);
    assert_eq!(post(&server, "/api/owner/code", &[("Host", "evil.example"), JSON_TYPE], &code).code, 421);
    let first = sign_in(&server);
    assert_eq!(post(&server, "/api/owner/code", &[HOST, JSON_TYPE], &code).code, 403, "the log code is replaced once used");
    assert_eq!(signed_in(&status(Some(&first))), Some(true));
    assert_eq!(signed_in(&status(Some(&format!("Bearer {}", "0".repeat(64))))), Some(false));

    // A second browser: a pairing code from the first one, used once.
    assert_eq!(post(&server, "/api/owner/pair", &[HOST, JSON_TYPE], "{}").code, 401, "only a signed-in browser shows one");
    let paired = json(post(&server, "/api/owner/pair", &[HOST, JSON_TYPE, ("Authorization", &first)], "{}").bytes());
    let body = format!(r#"{{"code":"{}"}}"#, paired.get("code").and_then(Json::as_str).unwrap());
    let second = session_from(&post(&server, "/api/owner/code", &[HOST, JSON_TYPE], &body));
    assert_ne!(second, first);
    assert_eq!(post(&server, "/api/owner/code", &[HOST, JSON_TYPE], &body).code, 403, "used once");

    // An app's ticket, once.
    let ticket = format!(r#"{{"ticket":"{}"}}"#, server.owner.new_ticket(&grant).unwrap());
    let third = session_from(&post(&server, "/api/owner/ticket", &[HOST, JSON_TYPE], &ticket));
    assert_eq!(post(&server, "/api/owner/ticket", &[HOST, JSON_TYPE], &ticket).code, 403);
    assert_eq!(post(&server, "/api/owner/ticket", &[HOST, JSON_TYPE], r#"{"ticket":"made-up"}"#).code, 403);

    // Signing out this browser leaves the others; everywhere signs out every one.
    assert_eq!(post(&server, "/api/owner/signout", &[HOST, JSON_TYPE, ("Authorization", &third)], "{}").code, 200);
    assert_eq!((signed_in(&status(Some(&third))), signed_in(&status(Some(&first)))), (Some(false), Some(true)));
    assert_eq!(post(&server, "/api/owner/signout", &[HOST, JSON_TYPE, ("Authorization", &second)], r#"{"everywhere":true}"#).code, 200);
    assert_eq!(signed_in(&status(Some(&first))), Some(false));
    // The page and the health check hold no status: always there.
    assert_eq!(respond(&server, "GET", "/", Some("192.168.1.10:8787"), None).code, 200);
    assert_eq!(respond(&server, "GET", "/healthz", Some("192.168.1.10:8787"), None).code, 200);
}

#[test]
fn wrong_codes_rest_code_sign_in_for_a_minute() {
    let (server, _) = server();
    for _ in 0..photoflock_server::owner::FAILURES_ALLOWED {
        assert_eq!(post(&server, "/api/owner/code", &[HOST, JSON_TYPE], r#"{"code":"WRONG-GUESS"}"#).code, 403);
    }
    let body = format!(r#"{{"code":"{}"}}"#, server.owner.log_code_for_test());
    let resting = post(&server, "/api/owner/code", &[HOST, JSON_TYPE], &body);
    assert_eq!(resting.code, 429);
    assert!(resting.headers.iter().any(|(name, value)| *name == "Retry-After" && value == &photoflock_server::owner::REST.to_string()));
}

#[test]
fn it_answers_over_http() {
    let (server, _) = server();
    let bound = server.start("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut stream = TcpStream::connect(bound).unwrap();
    stream.write_all(b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.contains("Content-Security-Policy: default-src 'none'"));
    let body = text.split("\r\n\r\n").nth(1).unwrap();
    assert_eq!(json(body.as_bytes()).get("device").and_then(Json::as_str), Some("6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f"));
    assert!(check_health(bound));
    assert!(check_health(std::net::SocketAddr::from(([0, 0, 0, 0], bound.port()))), "an unspecified address is asked on loopback");
    // A request head past the limit is cut off, not read forever.
    let mut stream = TcpStream::connect(bound).unwrap();
    let _ = stream.write_all(&vec![b'a'; 64 * 1024]);
    let mut text = String::new();
    let _ = stream.read_to_string(&mut text);
    assert!(!text.contains("200 OK"));
}

#[test]
fn a_page_elsewhere_pointing_its_name_at_the_nas_is_refused() {
    let (server, _) = server();
    for host in
        ["192.168.1.10:8787", "192.168.1.10", "[::1]:8787", "localhost:8787", "DiskStation.local:8787", "nas.home.arpa", "NAS.home.arpa.:8787"]
    {
        assert_eq!(respond(&server, "GET", "/api/status", Some(host), None).code, 200, "{host}");
    }
    for host in ["evil.example:8787", "attacker.com", "192.168.1.10.evil.example", ".local", "[::1", "localhost.evil.example"] {
        assert_eq!(respond(&server, "GET", "/api/status", Some(host), None).code, 421, "{host}");
    }
}

#[test]
fn devices_are_managed_only_from_a_signed_in_browser_on_the_page() {
    use photoflock_server::access::Access;
    use photoflock_server::keys::Keys;
    let root = std::env::temp_dir().join(format!("photoflock-server-status-manage-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".photoflock")).unwrap();
    let store: Arc<dyn flock_store::Store> = Arc::new(flock_store::LocalStore::open(&root.join(".photoflock")).unwrap());
    let clock: flock_store::Clock = Arc::new(|| NOW);
    let keys = Arc::new(Keys::open("helper", store.clone(), &root, true, 86_400, 3600, clock.clone()).unwrap());
    keys.tick().unwrap();
    let access = Arc::new(Access::open(&root.join("access.sqlite"), clock.clone()).unwrap());
    let key = flock_protocol::ConnectKey::decode(&store.data(&flock_protocol::connect_path("helper")).unwrap().unwrap()).unwrap();
    let nonce = access.nonce(None).unwrap();
    let request = flock_protocol::EnrolRequest::new(&key, &nonce, "phone-1", "Sam's iPhone");
    let library = |id: &str| Some((keys.secret(id)?, photoflock_server::access::Source::Library));
    access.enrol("helper", "certificate", &request, None, library).unwrap();

    let (mut managed, _) = server();
    managed.access = Some(access.clone());
    managed.keys = Some(keys.clone());
    let (host, json_type) = (HOST, JSON_TYPE);
    let session = sign_in(&managed);
    let auth = ("Authorization", session.as_str());
    let body = r#"{"device":"phone-1"}"#;

    // The status lists the device and the key's schedule, never the key.
    let status = respond(&managed, "GET", "/api/status", Some("192.168.1.10:8787"), Some(&session));
    let text = String::from_utf8(status.bytes().to_vec()).unwrap();
    assert!(!text.contains(&flock_format::hashes::hex(&key.secret)) && !text.contains(&key.key_id));
    let json = json(status.bytes());
    assert_eq!(json.get("paired").unwrap().get("devices").unwrap().as_array().unwrap()[0].get("name").and_then(Json::as_str), Some("Sam's iPhone"));
    assert_eq!(json.get("connect").unwrap().get("nextRotationAt").and_then(Json::as_i64), Some(NOW + 86_400));

    assert_eq!(post(&managed, "/api/devices/remove", &[host, json_type], body).code, 401, "not signed in");
    assert_eq!(post(&managed, "/api/devices/remove", &[host, auth], body).code, 403, "not JSON: a form elsewhere could send that");
    assert_eq!(post(&managed, "/api/devices/remove", &[host, auth, json_type, ("Origin", "http://evil.example")], body).code, 403);
    assert_eq!(post(&managed, "/api/devices/remove", &[("Host", "evil.example"), auth, json_type], body).code, 421);
    assert_eq!(post(&managed, "/api/devices/remove", &[host, auth, json_type], r#"{"device":"nobody"}"#).code, 404);
    assert_eq!(access.list(None).devices[0].state, flock_protocol::DeviceState::Allowed);
    let off = r#"{"device":"phone-1","edits":false}"#;
    assert_eq!(post(&managed, "/api/devices/edits", &[host, json_type], off).code, 401);
    assert_eq!(post(&managed, "/api/devices/edits", &[host, auth, json_type], r#"{"device":"phone-1"}"#).code, 400);
    assert_eq!(post(&managed, "/api/devices/edits", &[host, auth, json_type], off).code, 200);
    assert_eq!(access.list(None).devices[0].edits, Some(false));
    let done = post(&managed, "/api/devices/remove", &[host, auth, json_type, ("Origin", "http://192.168.1.10:8787")], body);
    assert_eq!(done.code, 200);
    assert!(access.list(None).devices.is_empty());
    assert_eq!(post(&managed, "/api/devices/allow", &[host, auth, json_type], body).code, 404, "gone until it tries again");

    // It enrols again and uses its token, which is refused; the page allows it, by the entry it showed.
    let nonce = access.nonce(None).unwrap();
    let request = flock_protocol::EnrolRequest::new(&key, &nonce, "phone-1", "Sam's iPhone");
    let again = access.enrol("helper", "certificate", &request, None, library).unwrap();
    assert!(!again.approved && access.bearer(&again.token).unwrap() == photoflock_server::access::Bearer::Removed);
    let shown = |session: Option<&str>| {
        let status = respond(&managed, "GET", "/api/status", Some("192.168.1.10:8787"), session);
        let list = crate::json(status.bytes()).get("paired").unwrap().get("devices").unwrap().as_array().unwrap()[0].clone();
        list.get("id").and_then(Json::as_str).map(String::from)
    };
    assert_eq!(shown(None), None, "what names a device isn't for everyone on the LAN");
    let id = shown(Some(&session)).unwrap();
    assert_eq!(post(&managed, "/api/devices/allow", &[host, json_type], &format!(r#"{{"device":"{id}"}}"#)).code, 401);
    assert_eq!(post(&managed, "/api/devices/allow", &[host, auth, json_type], &format!(r#"{{"device":"{id}"}}"#)).code, 200);
    assert_eq!(access.list(None).devices[0].state, flock_protocol::DeviceState::Allowed);
    assert_eq!(post(&managed, "/api/key/rotate", &[host, auth, json_type], "{}").code, 200);
    assert!(keys.secret(&key.key_id).is_none(), "rotated now: the old key isn't accepted");

    // Another helper's session manages nothing here.
    let (mut other, _) = server();
    other.access = Some(access);
    other.keys = Some(keys);
    assert_eq!(post(&other, "/api/key/rotate", &[host, json_type, auth], "{}").code, 401);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn dropbox_is_connected_only_from_a_signed_in_browser_and_its_token_never_shows() {
    use photoflock_server::dropbox::Link;
    use photoflock_server::library::Library;
    let root = std::env::temp_dir().join(format!("photoflock-server-status-dropbox-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let dropbox = mock::Mock::start();
    dropbox.state.lock().unwrap().put("/Photos/.photoflock/library.json", b"{}");
    let library = Arc::new(Library::empty("helper", "not connected"));
    let link = Arc::new(Link::open("test-app", dropbox.endpoints.clone(), &root, library.clone(), None, Arc::new(|| NOW)).unwrap());
    let (mut managed, _) = server();
    managed.link = Some(link.clone());
    let (host, json_type) = (HOST, JSON_TYPE);
    let session = sign_in(&managed);
    let auth = ("Authorization", session.as_str());

    assert_eq!(post(&managed, "/api/dropbox/begin", &[host, json_type], "{}").code, 401, "not signed in");
    assert_eq!(post(&managed, "/api/dropbox/begin", &[host, auth], "{}").code, 403, "not JSON");
    assert_eq!(post(&managed, "/api/dropbox/begin", &[host, auth, json_type, ("Origin", "http://evil.example")], "{}").code, 403);
    let begun = post(&managed, "/api/dropbox/begin", &[host, auth, json_type], "{}");
    assert_eq!(begun.code, 200);
    let begun = json(begun.bytes());
    let url = begun.get("authorizeURL").and_then(Json::as_str).unwrap().to_string();
    assert!(url.contains("client_id=test-app") && url.contains("code_challenge_method=S256"));
    assert_eq!(begun.get("status").unwrap().get("library").unwrap().get("awaitingCode").and_then(Json::as_bool), Some(true));

    dropbox.allow(&url, "CODE");
    assert_eq!(post(&managed, "/api/dropbox/finish", &[host, auth, json_type], r#"{"code":"nope"}"#).code, 409);
    assert_eq!(post(&managed, "/api/dropbox/finish", &[host, auth, json_type], r#"{"code":"CODE"}"#).code, 200);
    assert!(!library.is_ready(), "no folder chosen yet");
    assert_eq!(post(&managed, "/api/dropbox/library", &[host, auth, json_type], r#"{"folder":"/Elsewhere"}"#).code, 409);
    let chosen = post(&managed, "/api/dropbox/library", &[host, auth, json_type], r#"{"folder":"/Photos"}"#);
    assert_eq!(chosen.code, 200);
    assert!(library.is_ready());
    let status = respond(&managed, "GET", "/api/status", Some("192.168.1.10:8787"), Some(&session));
    let text = String::from_utf8(status.bytes().to_vec()).unwrap();
    assert!(!text.contains("refresh-1") && !text.contains("access-"), "no token in the status");
    assert_eq!(json(status.bytes()).get("library").unwrap().get("folder").and_then(Json::as_str), Some("/Photos"));

    // Whose Dropbox it is shows only to a signed-in browser.
    let anyone = json(respond(&managed, "GET", "/api/status", Some("192.168.1.10:8787"), None).bytes());
    assert!(anyone.get("library").unwrap().get("account").is_none() && anyone.get("library").unwrap().get("email").is_none());
    assert_eq!(post(&managed, "/api/dropbox/disconnect", &[host, json_type], "{}").code, 401);
    assert!(library.is_ready());
    assert_eq!(post(&managed, "/api/dropbox/disconnect", &[host, auth, json_type], "{}").code, 200);
    assert!(!library.is_ready());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_library_that_cant_be_told_is_said_with_the_setting_to_make() {
    let (mut server, _) = server();
    let library = |server: &Server| {
        let answer = respond(server, "GET", "/api/status", Some("192.168.1.10"), None);
        Json::parse(answer.bytes()).unwrap().get("library").unwrap().clone()
    };
    assert_eq!(library(&server).get("kind").and_then(Json::as_str), Some("folder"));
    server.undecided = true;
    let said = library(&server);
    assert_eq!(said.get("kind").and_then(Json::as_str), Some("undecided"));
    assert!(said.get("problem").and_then(Json::as_str).unwrap().contains("PHOTOFLOCK_LIBRARY"));
}
