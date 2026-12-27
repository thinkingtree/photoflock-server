//! The messages, each with its JSON form. Readers ignore keys they don't know, so either end can add optional fields.

use crate::{Folder, ProtocolError, Result, PROTOCOL};
use flock_format::envelope::Envelope;
use flock_format::hashes::{hex, unhex};
use flock_format::json::{Json, ObjectBuilder};
use flock_format::time::{iso8601, parse_iso8601};

fn missing(what: &str) -> ProtocolError {
    ProtocolError(format!("missing or malformed {what}"))
}

fn string(json: &Json, key: &str) -> Result<String> {
    json.get(key).and_then(Json::as_str).map(String::from).ok_or_else(|| missing(key))
}

/// 32 bytes as 64 lowercase hex digits, and in no other spelling: it goes into signed text as it is.
fn hex_32(json: &Json, key: &str) -> Result<String> {
    let text = string(json, key)?;
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ProtocolError(format!("{key}: 64 lowercase hex digits")));
    }
    Ok(text)
}

fn optional_string(json: &Json, key: &str) -> Option<String> {
    json.get(key).and_then(Json::as_str).map(String::from)
}

fn int(json: &Json, key: &str) -> Result<i64> {
    json.get(key).and_then(Json::as_i64).ok_or_else(|| missing(key))
}

fn strings(json: &Json, key: &str) -> Result<Vec<String>> {
    json.get(key)
        .and_then(Json::as_array)
        .ok_or_else(|| missing(key))?
        .iter()
        .map(|item| item.as_str().map(String::from).ok_or_else(|| missing(key)))
        .collect()
}

/// `protocols`, sorted and without repeats; from a writer that predates the list, the one it names in `protocol`, or
/// `fallback` when it names none.
fn protocols(json: &Json, fallback: Option<i64>) -> Result<Vec<i64>> {
    let mut list: Vec<i64> =
        json.get("protocols").and_then(Json::as_array).map(|items| items.iter().filter_map(Json::as_i64).collect()).unwrap_or_default();
    if list.is_empty() {
        list.push(match fallback {
            Some(protocol) => json.get("protocol").and_then(Json::as_i64).unwrap_or(protocol),
            None => int(json, "protocol")?,
        });
    }
    list.sort_unstable();
    list.dedup();
    Ok(list)
}

/// Writes a list of protocols as `protocols`, and its oldest as `protocol` for readers that know only that. An empty
/// list (never meant) is written as this build's, so what's written reads back as written.
fn with_protocols(builder: ObjectBuilder, protocols: &[i64]) -> ObjectBuilder {
    let protocols = if protocols.is_empty() { crate::PROTOCOLS } else { protocols };
    builder.set("protocol", protocols.iter().min().copied().unwrap_or(PROTOCOL)).set("protocols", protocols.to_vec())
}

fn parse(bytes: &[u8]) -> Result<Json> {
    Json::parse(bytes).map_err(|e| ProtocolError(e.to_string()))
}

/// Whether text is a 64-digit lowercase hex SHA-256.
pub fn is_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// How to reach a helper, in its device file under `helper.connection`. Nothing in it is secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    /// `host:port` (IPv6 hosts in brackets) the API answers on, most likely first.
    pub addresses: Vec<String>,
    /// The Bonjour instance name it advertises `_photoflock._tcp` under, when it does.
    pub bonjour: Option<String>,
    /// Lowercase hex SHA-256 of its TLS certificate (DER): the only certificate a device accepts from it.
    pub fingerprint: String,
    /// The protocols it speaks, oldest first (`PROTOCOLS`).
    pub protocols: Vec<i64>,
    /// How to reach it from anywhere, when remote access is on.
    pub remote: Option<Remote>,
}

/// The ALPN the API answers on over iroh: HTTP/1.1, one exchange (or several, kept alive) per bidirectional stream.
pub const REMOTE_ALPN: &str = "photoflock/http/1";

/// Streams a server takes open at once on one remote-access connection: a device fetching a grid asks a few at a time,
/// and keeps no more in flight, so a request never waits on another's stream.
pub const REMOTE_STREAMS: u32 = 8;

/// How to reach a helper from away from home, under `connection.remote`: over iroh (QUIC, peer to peer, through a
/// relay when no direct path works). Nothing in it is secret. The endpoint ID is the helper's public key, and the
/// connection's TLS proves it, so a device needs no certificate fingerprint for this path; the API still wants the
/// device's token on every request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    /// The helper's iroh endpoint ID: its Ed25519 public key, 64 lowercase hex digits.
    pub endpoint: String,
    /// The relays the helper keeps its home connection on (`https://...`), most preferred first. A device dials the
    /// endpoint through one of these, and iroh moves the connection to a direct path when hole punching finds one,
    /// so no address lookup service is needed.
    pub relays: Vec<String>,
    /// The ALPN to ask for (`REMOTE_ALPN`).
    pub alpn: String,
}

impl Remote {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("alpn", self.alpn.as_str()).set("endpoint", self.endpoint.as_str()).set("relays", self.relays.clone()).build()
    }

    pub fn from_json(json: &Json) -> Result<Remote> {
        let endpoint = string(json, "endpoint")?;
        if !is_digest(&endpoint) {
            return Err(missing("endpoint"));
        }
        Ok(Remote { endpoint, relays: strings(json, "relays")?, alpn: string(json, "alpn")? })
    }
}

impl Connection {
    pub fn to_json(&self) -> Json {
        let builder = ObjectBuilder::new()
            .set("addresses", self.addresses.clone())
            .maybe("bonjour", self.bonjour.clone())
            .set("fingerprint", self.fingerprint.as_str());
        with_protocols(builder, &self.protocols).maybe("remote", self.remote.as_ref().map(Remote::to_json)).build()
    }

    pub fn from_json(json: &Json) -> Result<Connection> {
        let fingerprint = string(json, "fingerprint")?;
        if !is_digest(&fingerprint) {
            return Err(missing("fingerprint"));
        }
        Ok(Connection {
            addresses: strings(json, "addresses")?,
            bonjour: optional_string(json, "bonjour"),
            fingerprint,
            protocols: protocols(json, None)?,
            // A remote part this reader can't read is left out, never the whole connection.
            remote: json.get("remote").and_then(|r| Remote::from_json(r).ok()),
        })
    }

    /// The connection a helper's device file records, if it records one.
    pub fn from_device(device: &Envelope) -> Option<Connection> {
        Connection::from_json(device.value.get("helper")?.get("connection")?).ok()
    }
}

/// The envelope kind of `connect.json`.
pub const CONNECT_KIND: &str = "helper-connect";

/// `helpers/<id>/connect.json`: the enrolment key. Anyone who can read it can enrol with the helper.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectKey {
    pub helper: String,
    /// Names the key, so the helper knows which one a proof was made with, and a device can tell its copy is stale.
    pub key_id: String,
    pub secret: [u8; 32],
    pub created_at: i64,
}

impl std::fmt::Debug for ConnectKey {
    /// Never prints the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectKey").field("helper", &self.helper).field("key_id", &self.key_id).field("created_at", &self.created_at).finish()
    }
}

impl ConnectKey {
    pub fn to_envelope(&self, revision: i64) -> Envelope {
        let value = ObjectBuilder::new()
            .set("createdAt", iso8601(self.created_at))
            .set("keyID", self.key_id.as_str())
            .set("protocol", PROTOCOL)
            .set("secret", hex(&self.secret))
            .build();
        Envelope::new(CONNECT_KIND, &self.helper, revision, self.created_at, &self.helper, value)
    }

    pub fn from_envelope(envelope: &Envelope) -> Result<ConnectKey> {
        if envelope.kind != CONNECT_KIND {
            return Err(ProtocolError(format!("not a {CONNECT_KIND} file")));
        }
        let value = &envelope.value;
        let secret = unhex(&string(value, "secret")?).and_then(|b| b.try_into().ok()).ok_or_else(|| missing("secret"))?;
        let created_at = parse_iso8601(&string(value, "createdAt")?).ok_or_else(|| missing("createdAt"))?;
        Ok(ConnectKey { helper: envelope.id.clone(), key_id: string(value, "keyID")?, secret, created_at })
    }

    pub fn decode(data: &[u8]) -> Result<ConnectKey> {
        ConnectKey::from_envelope(&Envelope::decode(data).map_err(|e| ProtocolError(e.to_string()))?)
    }
}

/// `GET /v1/hello`: who the helper is, and a fresh nonce to enrol with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub helper: String,
    pub name: String,
    pub version: String,
    /// The protocols it speaks, oldest first (`PROTOCOLS`).
    pub protocols: Vec<i64>,
    /// Single use, good for a couple of minutes.
    pub nonce: String,
    /// Whether devices may enrol with the library key now.
    pub auto_connect: bool,
    /// Whether it takes an enrolment naming the certificate (`EnrolRequest::bound`); false from a server before it.
    pub bound_enrolment: bool,
    /// Whether it answers `paths::DEVICE_PROOF`; false with remote access off, and from a server before it.
    pub device_proof: bool,
}

impl Hello {
    pub fn to_json(&self) -> Json {
        let builder = ObjectBuilder::new()
            .set("autoConnect", self.auto_connect)
            .set("boundEnrolment", self.bound_enrolment)
            .set("deviceProof", self.device_proof)
            .set("helper", self.helper.as_str())
            .set("name", self.name.as_str())
            .set("nonce", self.nonce.as_str());
        with_protocols(builder, &self.protocols).set("version", self.version.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<Hello> {
        let json = parse(bytes)?;
        Ok(Hello {
            helper: string(&json, "helper")?,
            name: string(&json, "name")?,
            version: string(&json, "version")?,
            protocols: protocols(&json, None)?,
            nonce: string(&json, "nonce")?,
            auto_connect: json.get("autoConnect").and_then(Json::as_bool).unwrap_or(false),
            bound_enrolment: json.get("boundEnrolment").and_then(Json::as_bool).unwrap_or(false),
            device_proof: json.get("deviceProof").and_then(Json::as_bool).unwrap_or(false),
        })
    }
}

/// `POST /v1/enrol`: a device proving it knows the library key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrolRequest {
    pub device: String,
    /// What the status page calls it ("Sam's iPhone").
    pub name: String,
    pub key_id: String,
    pub nonce: String,
    /// `hmac::enrol_proof` under the key named `key_id`, or `hmac::bound_enrol_proof` with a `certificate`.
    pub proof: String,
    /// The certificate the device is connected to (lowercase hex SHA-256 of its DER): the server refuses one that
    /// isn't its own. None from a device before it.
    pub certificate: Option<String>,
    /// What sort of device it says it is (`DEVICE_KINDS`), for the person deciding whether to allow it.
    pub kind: Option<String>,
}

/// The kinds of device the apps say they are when enrolling; a server shows no other.
pub const DEVICE_KINDS: [&str; 5] = ["mac", "iphone", "ipad", "windows", "android"];

impl EnrolRequest {
    /// The request for a key and nonce, with its proof made.
    pub fn new(key: &ConnectKey, nonce: &str, device: &str, name: &str) -> EnrolRequest {
        EnrolRequest {
            device: device.into(),
            name: name.into(),
            key_id: key.key_id.clone(),
            nonce: nonce.into(),
            proof: crate::hmac::enrol_proof(&key.secret, &key.helper, &key.key_id, nonce, device),
            certificate: None,
            kind: None,
        }
    }

    /// The same request, saying what sort of device it's from.
    pub fn of_kind(self, kind: Option<&str>) -> EnrolRequest {
        EnrolRequest { kind: kind.map(String::from), ..self }
    }

    /// `new`, its proof good only at the server with this certificate. For a server whose `Hello.bound_enrolment` is set.
    pub fn bound(key: &ConnectKey, nonce: &str, device: &str, name: &str, certificate: &str) -> EnrolRequest {
        let certificate = certificate.to_ascii_lowercase();
        EnrolRequest {
            proof: crate::hmac::bound_enrol_proof(&key.secret, &key.helper, &key.key_id, nonce, device, &certificate),
            certificate: Some(certificate),
            ..EnrolRequest::new(key, nonce, device, name)
        }
    }

    pub fn to_json(&self) -> Json {
        let mut builder = ObjectBuilder::new();
        if let Some(certificate) = &self.certificate {
            builder = builder.set("certificate", certificate.as_str());
        }
        builder
            .set("device", self.device.as_str())
            .set("keyID", self.key_id.as_str())
            .maybe("kind", self.kind.as_deref())
            .set("name", self.name.as_str())
            .set("nonce", self.nonce.as_str())
            .set("proof", self.proof.as_str())
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<EnrolRequest> {
        let json = parse(bytes)?;
        Ok(EnrolRequest {
            device: string(&json, "device")?,
            name: string(&json, "name")?,
            key_id: string(&json, "keyID")?,
            nonce: string(&json, "nonce")?,
            proof: string(&json, "proof")?,
            // Present but not text is refused, never read as an enrolment without one.
            certificate: json.get("certificate").map(|_| string(&json, "certificate")).transpose()?,
            kind: optional_string(&json, "kind"),
        })
    }
}

/// `POST /v1/remote-proof`: a nonce of the device's own (32 random bytes, lowercase hex) for the server to sign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteProofRequest {
    pub nonce: String,
}

impl RemoteProofRequest {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("nonce", self.nonce.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<RemoteProofRequest> {
        Ok(RemoteProofRequest { nonce: hex_32(&parse(bytes)?, "nonce")? })
    }
}

/// The server's proof that `endpoint` is its own: an Ed25519 signature by that key over `message`. A device asks for it
/// over HTTPS pinned to the certificate, so it learns which endpoint belongs to the server that gave it its token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteProof {
    /// The endpoint ID: its Ed25519 public key, lowercase hex (`Remote.endpoint`).
    pub endpoint: String,
    /// 64 bytes, lowercase hex.
    pub signature: String,
}

impl RemoteProof {
    /// What's signed: under a fixed label, so the signature is good for nothing else, and with the fingerprint of the
    /// server's own `certificate`, so another server can't pass this one's proof on as its own.
    pub fn message(helper: &str, certificate: &str, nonce: &str) -> Vec<u8> {
        format!("photoflock-remote-proof-v1\n{helper}\n{certificate}\n{nonce}").into_bytes()
    }
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("endpoint", self.endpoint.as_str()).set("signature", self.signature.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<RemoteProof> {
        let json = parse(bytes)?;
        Ok(RemoteProof { endpoint: string(&json, "endpoint")?, signature: string(&json, "signature")? })
    }
}

/// `POST /v1/device-proof`: an allowed device asks the server to say so, in writing, for a service that knows the
/// server's endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceProofRequest {
    /// Whoever will check the proof chose it, so the proof is for them and for now: 32 bytes, lowercase hex.
    pub nonce: String,
    /// The endpoint ID the device dials with. Without one, the proof says only that an allowed device asked at home.
    pub key: Option<String>,
}

impl DeviceProofRequest {
    pub fn to_json(&self) -> Json {
        let builder = ObjectBuilder::new();
        let builder = match &self.key {
            Some(key) => builder.set("key", key.as_str()),
            None => builder,
        };
        builder.set("nonce", self.nonce.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<DeviceProofRequest> {
        let json = parse(bytes)?;
        // Present but unreadable is refused, never read as a request without one, which asks for another proof.
        let key = json.get("key").map(|_| hex_32(&json, "key")).transpose()?;
        Ok(DeviceProofRequest { nonce: hex_32(&json, "nonce")?, key })
    }
}

/// Where a device asked for its proof from, as the server saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskedFrom {
    /// The home network, or a VPN into it.
    Home,
    /// Remote access, on a connection made with the key the proof names.
    Away,
}

impl AskedFrom {
    pub fn as_str(self) -> &'static str {
        match self {
            AskedFrom::Home => "home",
            AskedFrom::Away => "away",
        }
    }
    fn decode(json: &Json) -> Result<AskedFrom> {
        match string(json, "from")?.as_str() {
            "home" => Ok(AskedFrom::Home),
            "away" => Ok(AskedFrom::Away),
            _ => Err(ProtocolError("from: home or away".into())),
        }
    }
}

/// The server's statement that `device`, on its list, is allowed: an Ed25519 signature by its endpoint's key over
/// `key_message` (a request with a key) or `home_message` (one without).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceProof {
    /// The device's ID on this server: 1 to 64 ASCII letters, digits and hyphens, so it can't break a line.
    pub device: String,
    /// The server's endpoint ID (`Remote.endpoint`).
    pub endpoint: String,
    /// With a key only: without one, the device is at home or gets no proof.
    pub from: Option<AskedFrom>,
    /// 64 bytes, lowercase hex.
    pub signature: String,
}

impl DeviceProof {
    /// `device` is allowed, and asked with `key` from there. Under a label of its own, so neither statement passes for
    /// the other, or for another signature by the same key.
    pub fn key_message(device: &str, key: &str, from: AskedFrom, nonce: &str) -> Vec<u8> {
        format!("photoflock-device-proof-v1\n{device}\n{key}\n{}\n{nonce}", from.as_str()).into_bytes()
    }
    /// `device` is allowed, and asked on the home network.
    pub fn home_message(device: &str, nonce: &str) -> Vec<u8> {
        format!("photoflock-server-proof-v1\n{device}\n{nonce}").into_bytes()
    }
    pub fn to_json(&self) -> Json {
        let builder = ObjectBuilder::new().set("device", self.device.as_str()).set("endpoint", self.endpoint.as_str());
        let builder = match self.from {
            Some(from) => builder.set("from", from.as_str()),
            None => builder,
        };
        builder.set("signature", self.signature.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<DeviceProof> {
        let json = parse(bytes)?;
        Ok(DeviceProof {
            device: string(&json, "device")?,
            endpoint: string(&json, "endpoint")?,
            from: json.get("from").map(|_| AskedFrom::decode(&json)).transpose()?,
            signature: string(&json, "signature")?,
        })
    }
}

/// The answer to an enrolment: the device's own bearer token, which it keeps (in the Keychain) and sends from now on.
#[derive(Clone, PartialEq, Eq)]
pub struct Enrolled {
    pub device: String,
    pub token: String,
    /// Whether the device is allowed away from home and to manage the server (`Info.approved`).
    pub approved: Option<bool>,
}

impl std::fmt::Debug for Enrolled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Enrolled").field("device", &self.device).field("approved", &self.approved).finish_non_exhaustive()
    }
}

impl Enrolled {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().maybe("approved", self.approved).set("device", self.device.as_str()).set("token", self.token.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<Enrolled> {
        let json = parse(bytes)?;
        Ok(Enrolled { device: string(&json, "device")?, token: string(&json, "token")?, approved: json.get("approved").and_then(Json::as_bool) })
    }
}

/// `POST /v1/console`'s answer: where a device opens the helper's status page signed in. `path` carries a one-time
/// sign-in ticket in its fragment (never sent to a server or kept in a log), short-lived; the device opens
/// `http://<the host it reached the API at>:<port><path>` in the browser.
#[derive(Clone, PartialEq, Eq)]
pub struct ConsoleLink {
    pub port: u16,
    pub path: String,
}

impl std::fmt::Debug for ConsoleLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleLink").field("port", &self.port).finish_non_exhaustive()
    }
}

impl ConsoleLink {
    /// The page's fragment key the ticket goes under.
    pub const TICKET: &'static str = "signin";

    pub fn new(port: u16, ticket: &str) -> ConsoleLink {
        ConsoleLink { port, path: format!("/#{}={ticket}", Self::TICKET) }
    }
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("port", self.port as i64).set("path", self.path.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<ConsoleLink> {
        let json = parse(bytes)?;
        let port = u16::try_from(int(&json, "port")?).map_err(|_| ProtocolError("port out of range".into()))?;
        let path = string(&json, "path")?;
        if !path.starts_with('/') {
            return Err(ProtocolError("path must start with /".into()));
        }
        Ok(ConsoleLink { port, path })
    }
}

/// What went wrong, as a code a device acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    /// The key named isn't one the helper accepts (rotated away): read `connect.json` again and retry.
    StaleKey,
    /// The nonce is unknown, used or expired: ask for another.
    Nonce,
    /// The proof didn't check out.
    Proof,
    /// Enrolment with the library key is switched off on this helper.
    AutoConnectOff,
    /// This device's access was removed: it reads nothing until it's allowed again. Its token is still its own, and works then.
    Revoked,
    /// No token, or one the helper doesn't know: enrol again.
    Token,
    /// This device works on the home network, but someone must allow it before it's used away from home or manages the
    /// server. Written as `bad-request` with a `reason`, so an app made before it shows the message.
    NotApproved,
    /// Changes from this device are switched off on the server (`Info.edits`). Written as `NotApproved` is.
    EditsOff,
    /// The request itself was wrong.
    BadRequest,
    /// No such file, or none the helper serves.
    NotFound,
    /// The helper is too busy: retry later.
    Busy,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 11] = [
        ErrorCode::StaleKey,
        ErrorCode::Nonce,
        ErrorCode::Proof,
        ErrorCode::AutoConnectOff,
        ErrorCode::Revoked,
        ErrorCode::Token,
        ErrorCode::NotApproved,
        ErrorCode::EditsOff,
        ErrorCode::BadRequest,
        ErrorCode::NotFound,
        ErrorCode::Busy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::StaleKey => "stale-key",
            ErrorCode::Nonce => "nonce",
            ErrorCode::Proof => "proof",
            ErrorCode::AutoConnectOff => "auto-connect-off",
            ErrorCode::Revoked => "revoked",
            ErrorCode::Token => "token",
            ErrorCode::NotApproved => "not-approved",
            ErrorCode::EditsOff => "edits-off",
            ErrorCode::BadRequest => "bad-request",
            ErrorCode::NotFound => "not-found",
            ErrorCode::Busy => "busy",
        }
    }

    pub fn parse(text: &str) -> Option<ErrorCode> {
        ErrorCode::ALL.into_iter().find(|code| code.as_str() == text)
    }

    /// The HTTP status the helper answers it with.
    pub fn status(self) -> u16 {
        match self {
            ErrorCode::StaleKey
            | ErrorCode::Nonce
            | ErrorCode::Proof
            | ErrorCode::AutoConnectOff
            | ErrorCode::Revoked
            | ErrorCode::NotApproved
            | ErrorCode::EditsOff => 403,
            ErrorCode::Token => 401,
            ErrorCode::BadRequest => 400,
            ErrorCode::NotFound => 404,
            ErrorCode::Busy => 503,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> ApiError {
        ApiError { code, message: message.into() }
    }
    pub fn to_json(&self) -> Json {
        // An app that doesn't know the newer code still reads the error, and shows its message.
        let (error, reason) = match self.code {
            ErrorCode::NotApproved | ErrorCode::EditsOff => (ErrorCode::BadRequest, Some(self.code.as_str())),
            code => (code, None),
        };
        ObjectBuilder::new().set("error", error.as_str()).set("message", self.message.as_str()).maybe("reason", reason).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<ApiError> {
        let json = parse(bytes)?;
        let code = ErrorCode::parse(&string(&json, "error")?).ok_or_else(|| missing("error"))?;
        let code = optional_string(&json, "reason").and_then(|reason| ErrorCode::parse(&reason)).unwrap_or(code);
        Ok(ApiError { code, message: optional_string(&json, "message").unwrap_or_default() })
    }
}

/// A folder a helper serves, as `Info` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedFolder {
    pub folder: Folder,
    /// Photos and videos its listing has.
    pub files: i64,
    /// Its listing's generation (`ListingPage.generation`): a device whose copy is of it needn't list it again.
    pub generation: i64,
    /// A pass has been through it since the helper started. Until then its listing may be empty or part of the
    /// folder, so a device says the helper is still reading rather than that the folder is empty. Sent only when
    /// false; a helper that doesn't send it is ready.
    pub ready: bool,
    /// Why the last pass couldn't make its listing whole (Dropbox not connected, a folder it couldn't read): its
    /// listing is what's served, which may be none of it.
    pub problem: Option<String>,
    /// For `Folder::Inbox`: which one.
    pub inbox: Option<ServedInbox>,
}

/// Which Inbox a served folder is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedInbox {
    /// What names it in requests (`paths::INBOX_QUERY`), and its browse index's base layer when it has one. The same
    /// from one start of the helper to the next.
    pub id: String,
    /// Where it is, as the Macs' device files record it (`folders.unsorted`), which is how a change made to one of its
    /// photos names it. None for a folder the helper was given that no Mac records: its photos can only be looked at.
    pub place: Option<InboxPlace>,
    /// Photos there the helper hasn't read yet, so its listing doesn't have them.
    pub unread: i64,
}

/// Where an Inbox is, for every device alike: a cloud provider's name and the folder's path in the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxPlace {
    pub provider: String,
    /// `/`-separated, with no leading `/`.
    pub path: String,
}

impl ServedInbox {
    fn to_json(&self) -> Json {
        let place = self.place.as_ref().map(|p| ObjectBuilder::new().set("path", p.path.as_str()).set("provider", p.provider.as_str()).build());
        ObjectBuilder::new().set("id", self.id.as_str()).maybe("place", place).maybe("unread", (self.unread > 0).then_some(self.unread)).build()
    }

    fn from_json(json: &Json) -> Result<ServedInbox> {
        let place =
            json.get("place").and_then(|place| Some(InboxPlace { provider: string(place, "provider").ok()?, path: string(place, "path").ok()? }));
        let id = string(json, "id")?;
        // Apps name files and requests by it.
        if id.is_empty() || id.len() > 100 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(ProtocolError("inbox id: up to 100 ASCII letters, digits and -".into()));
        }
        Ok(ServedInbox { id, place, unread: json.get("unread").and_then(Json::as_i64).unwrap_or(0) })
    }
}

impl ServedFolder {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("files", self.files)
            .set("folder", self.folder.as_str())
            .set("generation", self.generation)
            .maybe("inbox", self.inbox.as_ref().map(ServedInbox::to_json))
            .maybe("problem", self.problem.as_deref())
            .maybe("ready", (!self.ready).then_some(false))
            .build()
    }

    /// Nil for a folder this reader doesn't know (one a later helper serves).
    pub fn from_json(json: &Json) -> Result<Option<ServedFolder>> {
        let Some(folder) = Folder::parse(&string(json, "folder")?) else { return Ok(None) };
        // An Inbox no request could name is one this reader doesn't know.
        let inbox = json.get("inbox").and_then(|inbox| ServedInbox::from_json(inbox).ok());
        if folder == Folder::Inbox && inbox.is_none() {
            return Ok(None);
        }
        Ok(Some(ServedFolder {
            inbox,
            folder,
            files: int(json, "files")?,
            generation: int(json, "generation")?,
            ready: json.get("ready").and_then(Json::as_bool).unwrap_or(true),
            problem: json.get("problem").and_then(Json::as_str).map(String::from),
        }))
    }
}

/// `GET /v1/info`: what the helper has, for a device's status line ("DiskStation · connected · indexed 2 hours ago").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub helper: String,
    pub name: String,
    pub version: String,
    /// When the last complete pass finished.
    pub indexed_at: Option<i64>,
    /// The folders it serves, in `Folder` order; a device asks only for these.
    pub folders: Vec<ServedFolder>,
    /// The device this token belongs to.
    pub device: String,
    /// The protocols it speaks, as in `Hello`.
    pub protocols: Vec<i64>,
    /// The folder it's reading now, and how far: none between passes, or while it's doing something else (making
    /// thumbnails).
    pub reading: Option<Reading>,
    /// Whether this device is allowed away from home and to manage the server. None from a server that doesn't ask:
    /// every device is.
    pub approved: Option<bool>,
    /// For an allowed device: how many devices wait to be allowed (`DeviceList`).
    pub waiting: i64,
    /// For an allowed device: devices connected before the server asked, which it allowed itself, haven't been looked
    /// over yet (`DeviceList.review`).
    pub review: bool,
    /// Whether this device may send the changes made on it (`POST /v1/edits`): it's allowed, and they aren't switched off
    /// for it. None from a server that takes none.
    pub edits: Option<bool>,
    /// Whether it serves the Macs' Inboxes (`inboxes`): false when it's told not to. None from a server older than that.
    pub serves_inboxes: Option<bool>,
}

/// How far the helper is through reading a served folder (`Info.reading`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub folder: Folder,
    /// Files found so far.
    pub listed: i64,
    /// Of those, the ones that changed since it last read them: what it has to read.
    pub to_read: i64,
    /// Of those, the ones read.
    pub read: i64,
}

impl Reading {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("folder", self.folder.as_str()).set("listed", self.listed).set("read", self.read).set("toRead", self.to_read).build()
    }

    /// Nil for a folder this reader doesn't know.
    pub fn from_json(json: &Json) -> Result<Option<Reading>> {
        let Some(folder) = Folder::parse(&string(json, "folder")?) else { return Ok(None) };
        Ok(Some(Reading { folder, listed: int(json, "listed")?, to_read: int(json, "toRead")?, read: int(json, "read")? }))
    }
}

impl Info {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .maybe("approved", self.approved)
            .set("device", self.device.as_str())
            .maybe("edits", self.edits)
            .set("folders", Json::Array(self.folders.iter().map(ServedFolder::to_json).collect()))
            .set("helper", self.helper.as_str())
            .maybe("indexedAt", self.indexed_at)
            .set("name", self.name.as_str())
            .set("protocols", self.protocols.clone())
            .maybe("reading", self.reading.as_ref().map(Reading::to_json))
            .maybe("review", self.review.then_some(true))
            .maybe("servesInboxes", self.serves_inboxes)
            .set("version", self.version.as_str())
            .maybe("waiting", (self.waiting > 0).then_some(self.waiting))
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<Info> {
        let json = parse(bytes)?;
        let folders = json.get("folders").and_then(Json::as_array).ok_or_else(|| missing("folders"))?;
        Ok(Info {
            helper: string(&json, "helper")?,
            name: string(&json, "name")?,
            version: string(&json, "version")?,
            indexed_at: json.get("indexedAt").and_then(Json::as_i64),
            folders: folders.iter().filter_map(|f| ServedFolder::from_json(f).transpose()).collect::<Result<_>>()?,
            device: string(&json, "device")?,
            protocols: protocols(&json, None)?,
            // Progress only: one it can't read is no progress, not a failed answer.
            reading: json.get("reading").and_then(|reading| Reading::from_json(reading).ok().flatten()),
            approved: json.get("approved").and_then(Json::as_bool),
            waiting: json.get("waiting").and_then(Json::as_i64).unwrap_or(0),
            review: json.get("review").and_then(Json::as_bool).unwrap_or(false),
            edits: json.get("edits").and_then(Json::as_bool),
            serves_inboxes: json.get("servesInboxes").and_then(Json::as_bool),
        })
    }

    /// The Inboxes it serves, or would: one it can't reach is listed with a `problem`.
    pub fn inboxes(&self) -> impl Iterator<Item = (&ServedFolder, &ServedInbox)> {
        self.folders.iter().filter_map(|f| Some((f, f.inbox.as_ref().filter(|_| f.folder == Folder::Inbox)?)))
    }

    /// The folder it serves as `folder`, if it serves one (the Archive or the library; `inboxes` has the Inboxes).
    pub fn folder(&self, folder: Folder) -> Option<&ServedFolder> {
        self.folders.iter().find(|f| f.folder == folder)
    }
}

/// Where a device stands with the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    Allowed,
    /// To be allowed: until then it works on the home network only, or not at all (`DeviceEntry.again`).
    Waiting,
}

impl DeviceState {
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceState::Allowed => "allowed",
            DeviceState::Waiting => "waiting",
        }
    }
    pub fn parse(text: &str) -> Option<DeviceState> {
        [DeviceState::Allowed, DeviceState::Waiting].into_iter().find(|s| s.as_str() == text)
    }
}

/// Why a device is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowedHow {
    /// The first device a new server met.
    First,
    /// Connected before the server asked.
    Before,
    /// Paired with a code from an allowed device (`by`).
    Paired,
    /// Allowed on another device (`by`).
    Device,
    /// Allowed on the status page.
    Page,
    /// Allowed by the server's own machine.
    Machine,
}

impl AllowedHow {
    pub const ALL: [AllowedHow; 6] =
        [AllowedHow::First, AllowedHow::Before, AllowedHow::Paired, AllowedHow::Device, AllowedHow::Page, AllowedHow::Machine];
    pub fn as_str(self) -> &'static str {
        match self {
            AllowedHow::First => "first",
            AllowedHow::Before => "before",
            AllowedHow::Paired => "paired",
            AllowedHow::Device => "device",
            AllowedHow::Page => "page",
            AllowedHow::Machine => "machine",
        }
    }
    pub fn parse(text: &str) -> Option<AllowedHow> {
        AllowedHow::ALL.into_iter().find(|h| h.as_str() == text)
    }
}

/// A device as an allowed one sees it. Its name and kind are its own words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceEntry {
    /// What the actions name it by. A waiting device that enrols again gets another, so what was looked at is what's
    /// allowed.
    pub id: String,
    pub name: String,
    pub kind: Option<String>,
    pub joined_at: i64,
    pub seen_at: i64,
    pub state: DeviceState,
    pub how: Option<AllowedHow>,
    /// The name of the device that allowed or paired it.
    pub by: Option<String>,
    /// Another device in the list has this name.
    pub same_name: bool,
    /// Waiting, and saying it's the same device as another here that's allowed or waits too, without showing it has that
    /// one's token: that device set up again, or another passing for it. Allowing it replaces an allowed one.
    pub replaces: bool,
    /// Waiting, after its access was removed: it tried to connect again (`joined_at` says when it first did), and reads
    /// nothing until it's allowed.
    pub again: bool,
    /// Another that's waiting says it's the same device (`replaces` is set too): one of them may be passing for it.
    pub contested: bool,
    /// Allowed: whether it may make changes (`DeviceEdits`). None from a server that takes none.
    pub edits: Option<bool>,
}

impl DeviceEntry {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .maybe("again", self.again.then_some(true))
            .maybe("by", self.by.as_deref())
            .maybe("contested", self.contested.then_some(true))
            .maybe("edits", self.edits)
            .maybe("how", self.how.map(AllowedHow::as_str))
            .set("id", self.id.as_str())
            .set("joinedAt", self.joined_at)
            .maybe("kind", self.kind.as_deref())
            .set("name", self.name.as_str())
            .maybe("replaces", self.replaces.then_some(true))
            .maybe("sameName", self.same_name.then_some(true))
            .set("seenAt", self.seen_at)
            .set("state", self.state.as_str())
            .build()
    }
    /// Nil for a state this reader doesn't know.
    pub fn from_json(json: &Json) -> Result<Option<DeviceEntry>> {
        let Some(state) = DeviceState::parse(&string(json, "state")?) else { return Ok(None) };
        let flag = |key: &str| json.get(key).and_then(Json::as_bool).unwrap_or(false);
        Ok(Some(DeviceEntry {
            id: string(json, "id")?,
            name: string(json, "name")?,
            kind: optional_string(json, "kind"),
            joined_at: int(json, "joinedAt")?,
            seen_at: int(json, "seenAt")?,
            state,
            how: optional_string(json, "how").and_then(|how| AllowedHow::parse(&how)),
            by: optional_string(json, "by"),
            same_name: flag("sameName"),
            replaces: flag("replaces"),
            again: flag("again"),
            contested: flag("contested"),
            edits: json.get("edits").and_then(Json::as_bool),
        }))
    }
}

/// `GET /v1/devices`, and the answer to each action on them: for an allowed device on the home network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceList {
    /// Waiting first, then allowed; the newest first in each. A removed device isn't listed, unless it tries again.
    pub devices: Vec<DeviceEntry>,
    /// Some were allowed only because they were connected before the server asked, and no one has looked them over.
    pub review: bool,
    /// A removed device that tries to connect again is listed (`DeviceEntry.again`). Not by a server before 0.17: it refuses
    /// one until its status page lets it connect again.
    pub asks_again: bool,
    /// Such an older server holds some it refuses. Read only: they aren't among `devices`.
    pub holds_removed: bool,
}

impl DeviceList {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("devices", Json::Array(self.devices.iter().map(DeviceEntry::to_json).collect()))
            .maybe("review", self.review.then_some(true))
            .maybe("asksAgain", self.asks_again.then_some(true))
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<DeviceList> {
        let json = parse(bytes)?;
        let devices = json.get("devices").and_then(Json::as_array).ok_or_else(|| missing("devices"))?;
        Ok(DeviceList {
            devices: devices.iter().filter_map(|d| DeviceEntry::from_json(d).transpose()).collect::<Result<_>>()?,
            review: json.get("review").and_then(Json::as_bool).unwrap_or(false),
            asks_again: json.get("asksAgain").and_then(Json::as_bool).unwrap_or(false),
            holds_removed: devices.iter().any(|d| d.get("state").and_then(Json::as_str) == Some("removed")),
        })
    }
}

/// The body of `POST /v1/devices/allow`, and `/remove`: which device (`DeviceEntry.id`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceAction {
    pub id: String,
}

impl DeviceAction {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("id", self.id.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<DeviceAction> {
        Ok(DeviceAction { id: string(&parse(bytes)?, "id")? })
    }
}

/// The body of `POST /v1/devices/edits`: whether an allowed device (`DeviceEntry.id`) may make changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceEdits {
    pub id: String,
    pub edits: bool,
}

impl DeviceEdits {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("edits", self.edits).set("id", self.id.as_str()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<DeviceEdits> {
        let json = parse(bytes)?;
        Ok(DeviceEdits { id: string(&json, "id")?, edits: json.get("edits").and_then(Json::as_bool).ok_or_else(|| missing("edits"))? })
    }
}

/// `POST /v1/edits`: every change made on the device that still counts, in place of the list it sent before. The server
/// files it as `edits/<device-id>.json` (`docs/format/phone-edits.md`) and leaves what becomes of it to the Macs.
#[derive(Clone, Debug, PartialEq)]
pub struct EditsRequest {
    /// The revision of the list this one was made from: what the last answer said, 0 before any.
    pub base: i64,
    /// The changes, as the file has them.
    pub changes: Json,
    /// The library they're for, by its ID.
    pub library: String,
}

impl EditsRequest {
    /// The longest body the server reads.
    pub const LONGEST: usize = flock_format::phone_edits::LONGEST_FILE;

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("base", self.base)
            .set("changes", self.changes.clone())
            .set("library", self.library.as_str())
            .set("version", flock_format::phone_edits::VERSION)
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<EditsRequest> {
        let mut json = parse(bytes)?;
        if int(&json, "version")? != flock_format::phone_edits::VERSION {
            return Err(ProtocolError("a version of the list this server doesn't know: update the server".into()));
        }
        // Moved, not copied: it can be long. One with too many goes no further.
        let changes = match &mut json {
            Json::Object(object) => object.remove("changes"),
            _ => None,
        };
        let changes = changes.ok_or_else(|| missing("changes"))?;
        if changes.as_array().is_some_and(|changes| changes.len() > flock_format::phone_edits::MOST_CHANGES) {
            return Err(ProtocolError(format!("more than {} changes", flock_format::phone_edits::MOST_CHANGES)));
        }
        Ok(EditsRequest { base: int(&json, "base")?, library: string(&json, "library")?, changes })
    }
}

/// The answer to `EditsRequest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditsFiled {
    /// Whether the list was filed. If not, `base` wasn't the revision there is: send the list again, as it is by now, from
    /// `revision`.
    pub filed: bool,
    pub revision: i64,
    /// The `changedAt` of each change filed with another than it was sent with, by its ID: the device takes it for its own.
    pub dates: std::collections::BTreeMap<String, String>,
}

impl EditsFiled {
    /// `sent` and `written` are the same changes, in the same order (`written` empty when nothing was filed).
    pub fn new(filed: bool, revision: i64, sent: &Json, written: &[Json]) -> EditsFiled {
        let sent = sent.as_array().map(Vec::as_slice).unwrap_or_default();
        let date = |change: &Json| optional_string(change, "changedAt");
        let dates = sent.iter().zip(written).filter(|(sent, written)| date(sent) != date(written));
        let dates = dates.filter_map(|(_, written)| Some((optional_string(written, "id")?, date(written)?))).collect();
        EditsFiled { filed, revision, dates }
    }
    pub fn to_json(&self) -> Json {
        let dates: std::collections::BTreeMap<String, Json> = self.dates.iter().map(|(id, date)| (id.clone(), date.as_str().into())).collect();
        ObjectBuilder::new()
            .maybe("dates", (!dates.is_empty()).then_some(Json::Object(dates)))
            .set("filed", self.filed)
            .set("revision", self.revision)
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<EditsFiled> {
        let json = parse(bytes)?;
        let dates = json.get("dates").and_then(Json::as_object);
        Ok(EditsFiled {
            filed: json.get("filed").and_then(Json::as_bool).ok_or_else(|| missing("filed"))?,
            revision: int(&json, "revision")?,
            dates: dates.into_iter().flatten().filter_map(|(id, date)| Some((id.clone(), date.as_str()?.to_string()))).collect(),
        })
    }
}

/// The kind of a listed file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Raw,
    Video,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Image => "image",
            FileKind::Raw => "raw",
            FileKind::Video => "video",
        }
    }
    pub fn parse(text: &str) -> Option<FileKind> {
        [FileKind::Image, FileKind::Raw, FileKind::Video].into_iter().find(|k| k.as_str() == text)
    }

    /// The kind a file of this media kind is listed as; sidecars aren't listed.
    pub fn from_media(kind: flock_format::media_kind::MediaKind) -> Option<FileKind> {
        use flock_format::media_kind::MediaKind;
        match kind {
            MediaKind::Image => Some(FileKind::Image),
            MediaKind::Raw => Some(FileKind::Raw),
            MediaKind::Video => Some(FileKind::Video),
            MediaKind::Sidecar => None,
        }
    }
}

/// One photo or video of a served folder, as the helper last read it.
#[derive(Clone, Debug, PartialEq)]
pub struct ListingEntry {
    /// Relative to the folder's root, `/`-separated, as the file system spells it.
    pub path: String,
    pub size: i64,
    /// Whole seconds since 1970.
    pub modified: i64,
    pub sha256: String,
    pub kind: FileKind,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// EXIF orientation 1–8 (a RAW's sidecar's when it has one): how to turn the original and its previews.
    /// Thumbnails come upright.
    pub orientation: Option<u16>,
    /// The long edge of the preview the helper has for it (`POST /v1/previews`), in pixels; nil when it has none.
    pub preview: Option<u32>,
}

impl ListingEntry {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .maybe("height", self.height.map(i64::from))
            .set("kind", self.kind.as_str())
            .set("modified", self.modified)
            .maybe("orientation", self.orientation.map(i64::from))
            .set("path", self.path.as_str())
            .maybe("preview", self.preview.map(i64::from))
            .set("sha256", self.sha256.as_str())
            .set("size", self.size)
            .maybe("width", self.width.map(i64::from))
            .build()
    }
    pub fn from_json(json: &Json) -> Result<ListingEntry> {
        let small = |key: &str| json.get(key).and_then(Json::as_i64).and_then(|v| u32::try_from(v).ok());
        Ok(ListingEntry {
            path: string(json, "path")?,
            size: int(json, "size")?,
            modified: int(json, "modified")?,
            sha256: string(json, "sha256")?,
            kind: FileKind::parse(&string(json, "kind")?).ok_or_else(|| missing("kind"))?,
            width: small("width"),
            height: small("height"),
            orientation: small("orientation").and_then(|o| u16::try_from(o).ok()),
            preview: small("preview"),
        })
    }
}

/// `GET /v1/<folder>/listing?after=<cursor>&limit=<n>`: a page of a folder's photos and videos in path order.
#[derive(Clone, Debug, PartialEq)]
pub struct ListingPage {
    /// Changes whenever a pass changes what's listed: a device whose whole listing is of this generation is current.
    pub generation: i64,
    pub entries: Vec<ListingEntry>,
    /// The cursor for the next page; absent on the last.
    pub next: Option<String>,
}

impl ListingPage {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("entries", Json::Array(self.entries.iter().map(ListingEntry::to_json).collect()))
            .set("generation", self.generation)
            .maybe("next", self.next.clone())
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<ListingPage> {
        let json = parse(bytes)?;
        let entries = json.get("entries").and_then(Json::as_array).ok_or_else(|| missing("entries"))?;
        Ok(ListingPage {
            generation: int(&json, "generation")?,
            entries: entries.iter().map(ListingEntry::from_json).collect::<Result<_>>()?,
            next: optional_string(&json, "next"),
        })
    }
}

/// `POST /v1/thumbnails`: grid thumbnails by content (SHA-256), so one can't be stale. The answer is a frame
/// (`frame.rs`) with an item per digest, in order: a JPEG, upright, or empty when the helper has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailsRequest {
    pub digests: Vec<String>,
}

impl ThumbnailsRequest {
    /// The most asked for at once.
    pub const MAX: usize = 200;

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("digests", self.digests.clone()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<ThumbnailsRequest> {
        Ok(ThumbnailsRequest { digests: digests(bytes, Self::MAX)? })
    }
}

/// A request's `digests`: at most `max`, each a SHA-256 in lowercase hex.
fn digests(bytes: &[u8], max: usize) -> Result<Vec<String>> {
    let digests = strings(&parse(bytes)?, "digests")?;
    if digests.len() > max || !digests.iter().all(|d| is_digest(d)) {
        return Err(missing("digests"));
    }
    Ok(digests)
}

/// `POST /v1/previews`: previews by content (SHA-256), larger than grid thumbnails (up to the helper's
/// `PHOTOFLOCK_PREVIEW_SIZE`, 2048 px by default, or the NAS's own 1280 px thumbnail), upright, with no metadata. The
/// answer is a frame (`frame.rs`) with two items per digest, in order: its `PreviewHeader` (JSON), then the JPEG, empty
/// when the header says there's none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewsRequest {
    pub digests: Vec<String>,
}

impl PreviewsRequest {
    /// The most asked for at once (a preview is up to a megabyte or so).
    pub const MAX: usize = 16;

    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("digests", self.digests.clone()).build()
    }
    pub fn decode(bytes: &[u8]) -> Result<PreviewsRequest> {
        Ok(PreviewsRequest { digests: digests(bytes, Self::MAX)? })
    }
}

/// One file of the library's `.photoflock`, as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataEntry {
    /// Relative to `.photoflock`, `/`-separated (`library.json`, `index/<id>.base/manifest.json`).
    pub path: String,
    pub size: i64,
    /// Nanoseconds since 1970: with `size`, what tells a device the file changed.
    pub modified_ns: i64,
}

impl DataEntry {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("modifiedNs", self.modified_ns).set("path", self.path.as_str()).set("size", self.size).build()
    }
    pub fn from_json(json: &Json) -> Result<DataEntry> {
        Ok(DataEntry { path: string(json, "path")?, size: int(json, "size")?, modified_ns: int(json, "modifiedNs")? })
    }
}

/// `GET /v1/library/data-listing?after=<cursor>&limit=<n>`: a page of the library's `.photoflock` files in path order,
/// read when asked. The enrolment key (`helpers/<id>/connect.json`) and hidden files are never listed or served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataPage {
    pub entries: Vec<DataEntry>,
    /// The cursor for the next page; absent on the last.
    pub next: Option<String>,
}

impl DataPage {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("entries", Json::Array(self.entries.iter().map(DataEntry::to_json).collect()))
            .maybe("next", self.next.clone())
            .build()
    }
    pub fn decode(bytes: &[u8]) -> Result<DataPage> {
        let json = parse(bytes)?;
        let entries = json.get("entries").and_then(Json::as_array).ok_or_else(|| missing("entries"))?;
        Ok(DataPage { entries: entries.iter().map(DataEntry::from_json).collect::<Result<_>>()?, next: optional_string(&json, "next") })
    }
}

/// `POST /v1/pairing`'s answer: a key one more device can enrol with, once, until `expires_at`, from anywhere (over
/// remote access too) and whether or not enrolling with the library key is on. Asked for by a device already enrolled,
/// on the home network, to hand on in a `PairingCode`.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingKey {
    /// Starts with `PAIRING_PREFIX`, so it's never taken for a library key's ID.
    pub key_id: String,
    pub secret: [u8; 32],
    pub expires_at: i64,
}

/// The start of every pairing key's ID.
pub const PAIRING_PREFIX: &str = "pair-";

impl std::fmt::Debug for PairingKey {
    /// Never prints the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingKey").field("key_id", &self.key_id).field("expires_at", &self.expires_at).finish_non_exhaustive()
    }
}

impl PairingKey {
    pub fn to_json(&self) -> Json {
        ObjectBuilder::new().set("expiresAt", self.expires_at).set("keyID", self.key_id.as_str()).set("secret", hex(&self.secret)).build()
    }
    pub fn from_json(json: &Json) -> Result<PairingKey> {
        let key_id = string(json, "keyID")?;
        if !key_id.starts_with(PAIRING_PREFIX) {
            return Err(missing("keyID"));
        }
        let secret = unhex(&string(json, "secret")?).and_then(|b| b.try_into().ok()).ok_or_else(|| missing("secret"))?;
        Ok(PairingKey { key_id, secret, expires_at: int(json, "expiresAt")? })
    }
    pub fn decode(bytes: &[u8]) -> Result<PairingKey> {
        PairingKey::from_json(&parse(bytes)?)
    }
}

/// What a device shows (as text and a QR code) for another to connect to a helper it can't find in the library: one it
/// can't read (a library on a Mac's or a NAS's own disks). Everything to reach the helper and enrol once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingCode {
    pub helper: String,
    /// What the helper is called.
    pub name: String,
    pub connection: Connection,
    pub key: PairingKey,
    /// The owner's other helpers, each with a key of its own: for a library and an Archive served by different ones. A
    /// device enrols with this helper first and then with each of these. None of them names others, and a reader that
    /// doesn't know the field pairs with this helper alone. Only the first `PAIRING_CODE_OTHERS` are written or read.
    pub others: Vec<PairingCode>,
}

/// The most `PairingCode::others` in a code: with remote access each helper takes about 750 characters, and a QR code that a
/// phone reads easily holds about 2,300 (2,331 at error correction M).
pub const PAIRING_CODE_OTHERS: usize = 1;

/// The start of a pairing code's text.
pub const PAIRING_CODE_PREFIX: &str = "photoflock-pair:";

impl PairingCode {
    pub fn to_json(&self) -> Json {
        let mut code = self.own_json();
        if !self.others.is_empty() {
            code = code.set("others", Json::Array(self.others.iter().take(PAIRING_CODE_OTHERS).map(|other| other.own_json().build()).collect()));
        }
        code.build()
    }

    /// Without `others`.
    fn own_json(&self) -> ObjectBuilder {
        ObjectBuilder::new()
            .set("connection", self.connection.to_json())
            .set("helper", self.helper.as_str())
            .set("key", self.key.to_json())
            .set("name", self.name.as_str())
    }

    pub fn from_json(json: &Json) -> Result<PairingCode> {
        let mut code = PairingCode::own_from_json(json)?;
        // One this build can't read, or that names a helper already named, is left out: the rest still pair.
        for other in json.get("others").and_then(Json::as_array).into_iter().flatten().filter_map(|other| PairingCode::own_from_json(other).ok()) {
            if code.others.len() < PAIRING_CODE_OTHERS && other.helper != code.helper && code.others.iter().all(|known| known.helper != other.helper)
            {
                code.others.push(other);
            }
        }
        Ok(code)
    }

    /// Without `others`.
    fn own_from_json(json: &Json) -> Result<PairingCode> {
        Ok(PairingCode {
            helper: string(json, "helper")?,
            name: string(json, "name")?,
            connection: Connection::from_json(json.get("connection").ok_or_else(|| missing("connection"))?)?,
            key: PairingKey::from_json(json.get("key").ok_or_else(|| missing("key"))?)?,
            others: Vec::new(),
        })
    }

    /// The code as text: `PAIRING_CODE_PREFIX` and its JSON in base64url, without padding.
    pub fn to_text(&self) -> String {
        format!("{PAIRING_CODE_PREFIX}{}", flock_format::base64url::encode(self.to_json().to_compact().as_bytes()))
    }

    /// A code read back from its text, with any white space around or inside it (a code wrapped in a message) ignored.
    pub fn parse(text: &str) -> Result<PairingCode> {
        let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let body = text.strip_prefix(PAIRING_CODE_PREFIX).ok_or_else(|| ProtocolError("not a PhotoFlock pairing code".into()))?;
        let json = flock_format::base64url::decode(body).ok_or_else(|| ProtocolError("a pairing code that's been cut short or changed".into()))?;
        PairingCode::from_json(&parse(&json)?)
    }

    /// The key as the enrolment proof takes one (`EnrolRequest::new`).
    pub fn connect_key(&self) -> ConnectKey {
        ConnectKey { helper: self.helper.clone(), key_id: self.key.key_id.clone(), secret: self.key.secret, created_at: 0 }
    }
}

/// Where a preview came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewSource {
    /// Made by the helper from the photo (a JPEG, or a RAW's embedded JPEG).
    Generated,
    /// The NAS's own thumbnail (Synology Photos' `SYNOPHOTO_THUMB_XL`, 1280 px), turned upright when needed.
    Nas,
}

impl PreviewSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PreviewSource::Generated => "generated",
            PreviewSource::Nas => "nas",
        }
    }
    pub fn parse(text: &str) -> Option<PreviewSource> {
        [PreviewSource::Generated, PreviewSource::Nas].into_iter().find(|s| s.as_str() == text)
    }
}

/// A preview's facts: its pixel size, and the original's upright pixel size, to map what's found in it (a face's box)
/// onto the original by proportion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewFacts {
    pub width: u32,
    pub height: u32,
    /// The original's pixel size, upright (its orientation applied); nil when the helper doesn't know it.
    pub original_width: Option<u32>,
    pub original_height: Option<u32>,
    pub source: PreviewSource,
}

/// The header before each preview in `/v1/previews`' answer: the digest asked for, and the preview's facts, or none
/// (`"missing":true`, followed by an empty item).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewHeader {
    pub sha256: String,
    pub preview: Option<PreviewFacts>,
}

impl PreviewHeader {
    pub fn to_json(&self) -> Json {
        let builder = ObjectBuilder::new();
        match &self.preview {
            None => builder.set("missing", true).set("sha256", self.sha256.as_str()).build(),
            Some(p) => builder
                .set("height", p.height as i64)
                .maybe("originalHeight", p.original_height.map(i64::from))
                .maybe("originalWidth", p.original_width.map(i64::from))
                .set("sha256", self.sha256.as_str())
                .set("source", p.source.as_str())
                .set("width", p.width as i64)
                .build(),
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<PreviewHeader> {
        let json = parse(bytes)?;
        let sha256 = string(&json, "sha256")?;
        if !is_digest(&sha256) {
            return Err(missing("sha256"));
        }
        if json.get("missing").and_then(Json::as_bool) == Some(true) {
            return Ok(PreviewHeader { sha256, preview: None });
        }
        let pixels = |key: &str| json.get(key).and_then(Json::as_i64).and_then(|v| u32::try_from(v).ok());
        let source = PreviewSource::parse(&string(&json, "source")?).ok_or_else(|| missing("source"))?;
        let preview = PreviewFacts {
            width: pixels("width").ok_or_else(|| missing("width"))?,
            height: pixels("height").ok_or_else(|| missing("height"))?,
            original_width: pixels("originalWidth"),
            original_height: pixels("originalHeight"),
            source,
        };
        Ok(PreviewHeader { sha256, preview: Some(preview) })
    }
}

/// `/v1/previews`' answer: a header and a JPEG (or an empty item) per digest asked for.
pub fn encode_previews(previews: &[(PreviewHeader, Option<Vec<u8>>)]) -> Vec<u8> {
    let items: Vec<Option<Vec<u8>>> =
        previews.iter().flat_map(|(header, jpeg)| [Some(header.to_json().to_compact().into_bytes()), jpeg.clone()]).collect();
    crate::frame::encode(&items)
}

/// Reads `/v1/previews`' answer: each header with its JPEG (nil when missing).
pub fn decode_previews(data: &[u8]) -> Result<Vec<(PreviewHeader, Option<Vec<u8>>)>> {
    let items = crate::frame::decode(data)?;
    if items.len() % 2 != 0 {
        return Err(ProtocolError("previews: a header without its item".into()));
    }
    items
        .chunks(2)
        .map(|pair| {
            let header = PreviewHeader::decode(pair[0].as_deref().ok_or_else(|| missing("header"))?)?;
            if header.preview.is_some() != pair[1].is_some() {
                return Err(ProtocolError("previews: the header and its item disagree".into()));
            }
            Ok((header, pair[1].clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_never_prints() {
        let key = ConnectKey { helper: "h".into(), key_id: "k".into(), secret: [7; 32], created_at: 0 };
        assert!(!format!("{key:?}").contains(&hex(&[7; 32])));
        let enrolled = Enrolled { device: "d".into(), token: "secret-token".into(), approved: None };
        assert!(!format!("{enrolled:?}").contains("secret-token"));
        let pairing = PairingKey { key_id: "pair-1".into(), secret: [7; 32], expires_at: 0 };
        assert!(!format!("{pairing:?}").contains(&hex(&[7; 32])));
    }

    #[test]
    fn error_codes_round_trip() {
        for code in ErrorCode::ALL {
            assert_eq!(ErrorCode::parse(code.as_str()), Some(code));
        }
    }
}
