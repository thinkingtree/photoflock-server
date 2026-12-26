//! Who may use the API: enrolment nonces (in memory, single use, short-lived) and each enrolled device's token, kept in
//! `/data/access.sqlite` as its SHA-256 only, so a copy of the file gives no one a working token.
//!
//! A device that enrols with the library's key works on the home network at once, and **waits** to be allowed before it's
//! used away from home or manages the server (`api.rs` holds it to that): the library can be shared with people the
//! Archive and the server aren't for. An allowed device or a browser signed in to the status page allows it. Allowed
//! without asking: the first device a new server meets, one paired with an allowed device's code, those connected before
//! the server asked, and one whose token's hash someone with the server's own files put in `/data/allow-devices/` (an
//! app beside its own server can). The owner is never shut out: the status page's log code needs no device.

use crate::http::Peer;
use flock_format::hashes::sha256_hex;
use flock_protocol::hmac::{bound_enrol_proof, enrol_proof, same};
use flock_protocol::{AllowedHow, ApiError, DeviceEntry, DeviceList, DeviceState, EnrolRequest, ErrorCode, DEVICE_KINDS};
use flock_store::Clock;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// How long a nonce may be used for.
pub const NONCE_LIFETIME: i64 = 120;
/// Nonces outstanding at once; past it, the oldest go.
const NONCES_KEPT: usize = 256;
/// Nonces outstanding for one address; past it, that address's oldest go, so one host asking over and over can't
/// push out everyone else's.
const NONCES_PER_PEER: usize = 8;
/// Nonces outstanding for all peers named by a key (devices away from home) together: a new key costs nothing, so a
/// limit per key would hold no one back, and this keeps them from pushing out the LAN's.
const NONCES_BY_KEY: usize = 32;
/// How often a device's last use is written down.
const SEEN_EVERY: i64 = 60;
/// The longest device name kept.
const NAME_LIMIT: usize = 80;

const SCHEMA_VERSION: i64 = 1;

/// How long the first device may ask again without its token (`enrol`).
const FIRST_RETRY: i64 = 120;
/// How long a waiting device that never used its token is kept (its answer was lost, and it asked again).
const UNUSED_KEPT: i64 = 600;
/// Devices waiting to be allowed at once; past it, one that never used its token goes, or the one longest unseen (it
/// enrols again).
const WAITING_KEPT: i64 = 64;
/// Where someone with the server's own files allows a device: a file here named by the SHA-256 of the device's token.
const ALLOW_FOLDER: &str = "allow-devices";

/// The device a token belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub device: String,
    pub name: String,
    /// This allowing of it, when it's allowed: a new one each time, so what it was given under one that has ended (a
    /// signed-in browser, a pairing code) ends with it (`Access::holds`).
    pub grant: Option<String>,
}

/// What an enrolment was made with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The library's key, which anyone the library is shared with can read.
    Library,
    /// A pairing code from the allowed device with this name.
    Paired(String),
}

/// An enrolment that held: the device's token, and whether it's allowed.
#[derive(Clone, PartialEq, Eq)]
pub struct Admitted {
    pub token: String,
    pub approved: bool,
}

/// Whose share of the nonces a request comes from: one address's, or that of every peer named by a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Share {
    Address(std::net::IpAddr),
    Keys,
}

impl Share {
    fn of(peer: Peer) -> Share {
        match peer {
            Peer::Ip(address) => Share::Address(address),
            Peer::Key(_) => Share::Keys,
        }
    }
    fn most(self) -> usize {
        match self {
            Share::Address(_) => NONCES_PER_PEER,
            Share::Keys => NONCES_BY_KEY,
        }
    }
}

/// Outstanding nonces: when each expires, its place in the order issued, and whose share it's in.
type Nonces = HashMap<String, (i64, u64, Option<Share>)>;

pub struct Access {
    db: Mutex<Connection>,
    /// Each outstanding nonce: when it expires, the order it was issued in (so the oldest is the first issued, even
    /// within a second), and who asked for it.
    nonces: Mutex<(u64, Nonces)>,
    clock: Clock,
    /// `ALLOW_FOLDER`, beside the database.
    allow_folder: PathBuf,
    /// An allowed device's token was used (the fact `used`): see `enrol`'s first device.
    used: AtomicBool,
}

/// Characters that show nothing or reorder what's around them: two names that look the same could differ by them.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
        | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

/// A device name as it's shown: control and invisible characters dropped, white space evened, cut to a sensible length.
fn clean_name(name: &str) -> String {
    let name: String = name.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|c| !c.is_control() && !is_invisible(*c)).collect();
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(NAME_LIMIT).collect();
    let name = name.trim();
    if name.is_empty() {
        "Unnamed device".into()
    } else {
        name.into()
    }
}

/// Names compared as a person reads them: by their letters and digits, whatever their case, accents' spelling, spaces and
/// punctuation. Lookalike letters of other alphabets still differ.
fn same_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let read: String = name.nfkc().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    if read.is_empty() {
        name.into()
    } else {
        read
    }
}

fn kind_of(request: &EnrolRequest) -> Option<&'static str> {
    DEVICE_KINDS.into_iter().find(|kind| request.kind.as_deref() == Some(*kind))
}

/// Device IDs are what the apps make: UUIDs, or hex.
fn valid_device(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Access {
    /// Opens the list. One from before devices were allowed one by one keeps every device it has as allowed
    /// (`AllowedHow::Before`). `devices` holds the allowed and the removed, as that version knew it, and `waiting` the
    /// rest, so an older server put back finds the devices it knows and never takes a waiting one's token.
    pub fn open(path: &Path, clock: Clock) -> rusqlite::Result<Access> {
        let mut db = crate::db::open_versioned(
            path,
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS devices; DROP TABLE IF EXISTS waiting; DROP TABLE IF EXISTS facts;",
            "CREATE TABLE IF NOT EXISTS devices(
                 device TEXT PRIMARY KEY, name TEXT NOT NULL, token_sha256 TEXT, enrolled_at INTEGER NOT NULL,
                 seen_at INTEGER NOT NULL, revoked_at INTEGER);
             CREATE UNIQUE INDEX IF NOT EXISTS devices_token ON devices(token_sha256);
             CREATE TABLE IF NOT EXISTS waiting(
                 id TEXT PRIMARY KEY, device TEXT NOT NULL, name TEXT NOT NULL, kind TEXT, token_sha256 TEXT NOT NULL UNIQUE,
                 enrolled_at INTEGER NOT NULL, seen_at INTEGER NOT NULL, used INTEGER NOT NULL DEFAULT 0, previous_sha256 TEXT);
             CREATE TABLE IF NOT EXISTS facts(name TEXT PRIMARY KEY) WITHOUT ROWID;",
        )?;
        let change = db.transaction()?;
        for column in ["kind", "how", "by_name", "grant_id", "granted_sha256", "previous_sha256"] {
            let known: bool = change.query_row("SELECT COUNT(*) FROM pragma_table_info('devices') WHERE name=?1", params![column], |r| r.get(0))?;
            if !known {
                change.execute_batch(&format!("ALTER TABLE devices ADD COLUMN {column} TEXT"))?;
            }
        }
        // Devices an older server let in, now or since it was put back (when it may have given a token for an ID this one
        // had allowed: `granted_sha256` is the token the allowing was for): allowed, and to be looked over.
        let looked_over_no_more = change.execute(
            "UPDATE devices SET how='before', by_name=NULL, grant_id=lower(hex(randomblob(16))), granted_sha256=token_sha256, previous_sha256=NULL
             WHERE revoked_at IS NULL AND (grant_id IS NULL OR granted_sha256 IS NOT token_sha256)",
            [],
        )?;
        if looked_over_no_more > 0 {
            change.execute("DELETE FROM facts WHERE name LIKE 'reviewed:%'", [])?;
        }
        change.execute("INSERT OR IGNORE INTO facts(name) SELECT 'met' WHERE EXISTS(SELECT 1 FROM devices)", [])?;
        let used = change.query_row("SELECT EXISTS(SELECT 1 FROM facts WHERE name='used')", [], |r| r.get(0))?;
        change.commit()?;
        let allow_folder = path.parent().unwrap_or(Path::new("")).join(ALLOW_FOLDER);
        Ok(Access { db: Mutex::new(db), nonces: Mutex::new((0, HashMap::new())), clock, allow_folder, used: AtomicBool::new(used) })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        crate::db::lock(&self.db)
    }

    /// A fresh nonce for `/v1/hello`.
    pub fn nonce(&self, peer: Option<Peer>) -> Result<String, String> {
        let now = (self.clock)();
        let nonce = crate::random_hex(16)?;
        let mut guard = crate::db::lock(&self.nonces);
        let (issued, nonces) = &mut *guard;
        nonces.retain(|_, (expires, _, _)| *expires > now);
        let share = peer.map(Share::of);
        let oldest = |nonces: &Nonces, only: Option<Share>| {
            nonces.iter().filter(|(_, (_, _, from))| only.is_none() || *from == only).min_by_key(|(_, (_, order, _))| *order).map(|(n, _)| n.clone())
        };
        while let Some(limit) = share.map(Share::most) {
            if nonces.values().filter(|(_, _, from)| *from == share).count() < limit {
                break;
            }
            let Some(old) = oldest(nonces, share) else { break };
            nonces.remove(&old);
        }
        while nonces.len() >= NONCES_KEPT {
            let Some(old) = oldest(nonces, None) else { break };
            nonces.remove(&old);
        }
        *issued += 1;
        nonces.insert(nonce.clone(), (now + NONCE_LIFETIME, *issued, share));
        Ok(nonce)
    }

    /// Uses up a nonce: true when it was outstanding and unexpired.
    fn take_nonce(&self, nonce: &str) -> bool {
        let now = (self.clock)();
        crate::db::lock(&self.nonces).1.remove(nonce).is_some_and(|(expires, _, _)| expires > now)
    }

    /// Checks an enrolment against the key it names (`secret` finds an accepted key's secret by its ID, and what it is)
    /// and, when it holds, issues the device a new token. The token is returned once and kept only hashed.
    /// `certificate` is this server's own (`tls::Identity.fingerprint`): a proof made for another's is refused.
    /// `current`: the token the request carried.
    ///
    /// The library's key says a device can read the library, not that it's the device it names: so only one that carries
    /// the named device's token takes its place. Another waits beside it, whether the one it names is allowed or waits
    /// too, and that one's token goes on working. A device's old token works until the new one is used: the answer
    /// may be lost on its way.
    pub fn enrol(
        &self,
        helper: &str,
        certificate: &str,
        request: &EnrolRequest,
        current: Option<&str>,
        secret: impl Fn(&str) -> Option<([u8; 32], Source)>,
    ) -> Result<Admitted, ApiError> {
        if !valid_device(&request.device) {
            return Err(ApiError::new(ErrorCode::BadRequest, "not a device ID"));
        }
        // The nonce is used up whatever follows, so a proof can't be tried twice against it.
        if !self.take_nonce(&request.nonce) {
            return Err(ApiError::new(ErrorCode::Nonce, "unknown or expired nonce: ask /v1/hello for another"));
        }
        let Some((secret, source)) = secret(&request.key_id) else {
            return Err(ApiError::new(ErrorCode::StaleKey, "that key isn't accepted (rotated away?): read connect.json again"));
        };
        let expected = match &request.certificate {
            Some(named) if named != certificate => {
                return Err(ApiError::new(ErrorCode::Proof, "this enrolment was made for another server"));
            }
            Some(named) => bound_enrol_proof(&secret, helper, &request.key_id, &request.nonce, &request.device, named),
            None => enrol_proof(&secret, helper, &request.key_id, &request.nonce, &request.device),
        };
        if !same(expected.as_bytes(), request.proof.as_bytes()) {
            return Err(ApiError::new(ErrorCode::Proof, "the proof doesn't match"));
        }
        let token = crate::random_hex(32).map_err(|e| ApiError::new(ErrorCode::Busy, e))?;
        let fresh = crate::random_hex(16).map_err(|e| ApiError::new(ErrorCode::Busy, e))?;
        let (name, kind, now) = (clean_name(&request.name), kind_of(request), (self.clock)());
        let (hash, current) = (sha256_hex(token.as_bytes()), current.map(|t| sha256_hex(t.as_bytes())));
        let mut db = self.db();
        let change = db.transaction().map_err(busy)?;
        // Whether its access was removed, and whether the token carried is its own.
        let held: Option<(bool, bool)> = change
            .query_row(
                "SELECT revoked_at IS NOT NULL, coalesce(token_sha256=?2 OR previous_sha256=?2, 0) FROM devices WHERE device=?1",
                params![request.device, current],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(busy)?;
        if held.is_some_and(|(revoked, _)| revoked) {
            return Err(ApiError::new(ErrorCode::Revoked, "this device's access was removed on the helper's status page"));
        }
        let is_held = held.is_some_and(|(_, own)| own);
        // The first device a new server meets is its owner's: there's none yet to allow it. It's still the first when it
        // asks again within moments, before any token was used (the answer was lost on its way).
        let retry: Option<i64> = change
            .query_row(
                "SELECT enrolled_at FROM devices WHERE device=?1 AND how='first' AND enrolled_at>?2",
                params![request.device, now - FIRST_RETRY],
                |r| r.get(0),
            )
            .optional()
            .map_err(busy)?
            .filter(|_| !self.used.load(Ordering::SeqCst));
        let first = change.execute("INSERT OR IGNORE INTO facts(name) VALUES('met')", []).map_err(busy)? > 0 || retry.is_some();
        let how = match &source {
            // One an older server let in is still one to look over, whoever's code it uses (its own, say).
            Source::Paired(_) if to_look_over(&change, &request.device) => Some((AllowedHow::Before, None)),
            Source::Paired(by) => Some((AllowedHow::Paired, Some(by.as_str()))),
            Source::Library if first => Some((AllowedHow::First, None)),
            Source::Library => None,
        };
        let approved = is_held || how.is_some();
        if is_held {
            // The same device, new token (its name changed, say): allowed as it was.
            change
                .execute(
                    "UPDATE devices SET name=?2, kind=coalesce(?3, kind), token_sha256=?4, granted_sha256=?4, previous_sha256=?6, seen_at=?5
                     WHERE device=?1",
                    params![request.device, name, kind, hash, now, current],
                )
                .map_err(busy)?;
        } else if let Some((how, by)) = how {
            change.execute("DELETE FROM waiting WHERE device=?1", params![request.device]).map_err(busy)?;
            change
                .execute(
                    "INSERT OR REPLACE INTO devices(device,name,kind,token_sha256,enrolled_at,seen_at,revoked_at,how,by_name,grant_id,granted_sha256)
                     VALUES(?1,?2,?3,?4,?9,?5,NULL,?6,?7,?8,?4)",
                    params![request.device, name, kind, hash, now, how.as_str(), by, fresh, retry.unwrap_or(now)],
                )
                .map_err(busy)?;
        } else {
            // The waiting device itself, unchanged, keeps its place; anything else is a new one to look at, so what a
            // person was shown is never another device by the time they allow it.
            let kept = change
                .execute(
                    "UPDATE waiting SET token_sha256=?1, previous_sha256=?4, seen_at=?2
                     WHERE device=?3 AND (token_sha256=?4 OR previous_sha256=?4) AND name=?5 AND kind IS ?6",
                    params![hash, now, request.device, current, name, kind],
                )
                .map_err(busy)?;
            if kept == 0 {
                // Its own earlier entry goes, by its token only. Another that says it's this device stays, and both are
                // shown so (`DeviceEntry.replaces`). One that never used its token goes after a while.
                change
                    .execute(
                        "DELETE FROM waiting WHERE (device=?1 AND (token_sha256=?2 OR previous_sha256=?2)) OR (used=0 AND enrolled_at<=?3)",
                        params![request.device, current, now - UNUSED_KEPT],
                    )
                    .map_err(busy)?;
                change
                    .execute(
                        "DELETE FROM waiting WHERE id IN (SELECT id FROM waiting ORDER BY used DESC, seen_at DESC, rowid DESC LIMIT -1 OFFSET ?1)",
                        params![WAITING_KEPT - 1],
                    )
                    .map_err(busy)?;
                change
                    .execute(
                        "INSERT INTO waiting(id,device,name,kind,token_sha256,enrolled_at,seen_at) VALUES(?1,?2,?3,?4,?5,?6,?6)",
                        params![format!("w-{fresh}"), request.device, name, kind, hash, now],
                    )
                    .map_err(busy)?;
            }
        }
        change.commit().map_err(busy)?;
        Ok(Admitted { token, approved })
    }

    /// The device a bearer token belongs to, if it's a current one; notes the device's use. An error isn't "unknown": told
    /// that, a device drops its token and would have to be allowed again.
    pub fn device(&self, token: &str) -> rusqlite::Result<Option<Known>> {
        if token.len() != 64 {
            return Ok(None);
        }
        let hash = sha256_hex(token.as_bytes());
        let now = (self.clock)();
        let mut db = self.db();
        // The device, when it was last seen, and whether this is news of its token: the first use of it.
        let find = |db: &Connection, sql: &str| -> rusqlite::Result<Option<(Known, i64, bool)>> {
            db.query_row(sql, params![hash], |r| Ok((Known { device: r.get(0)?, name: r.get(1)?, grant: r.get(2)? }, r.get(3)?, r.get(4)?)))
                .optional()
        };
        const ALLOWED: &str = "SELECT device, name, grant_id, seen_at, token_sha256=?1 AND previous_sha256 IS NOT NULL FROM devices
             WHERE (token_sha256=?1 OR previous_sha256=?1) AND revoked_at IS NULL";
        const WAITING: &str = "SELECT device, name, NULL, seen_at, used=0 OR (token_sha256=?1 AND previous_sha256 IS NOT NULL) FROM waiting
             WHERE token_sha256=?1 OR previous_sha256=?1";
        let mut found = find(&db, ALLOWED)?;
        if found.is_none() {
            found = find(&db, WAITING)?;
            // Allowed by someone with the server's own files.
            let file = self.allow_folder.join(&hash);
            if found.is_some() && file.is_file() {
                let id: String = db.query_row("SELECT id FROM waiting WHERE token_sha256=?1 OR previous_sha256=?1", params![hash], |r| r.get(0))?;
                if allow(&mut db, &id, AllowedHow::Machine, None, now)? {
                    let _ = std::fs::remove_file(&file);
                }
                found = find(&db, ALLOWED)?.or(found);
            }
        }
        let Some((known, seen_at, first_use)) = found else { return Ok(None) };
        if known.grant.is_some() && !self.used.load(Ordering::SeqCst) && db.execute("INSERT OR IGNORE INTO facts(name) VALUES('used')", []).is_ok() {
            self.used.store(true, Ordering::SeqCst);
        }
        if first_use || now - seen_at >= SEEN_EVERY {
            // A new token in use ends the one before it.
            let noted = match known.grant {
                Some(_) => {
                    "UPDATE devices SET seen_at=?2, previous_sha256=iif(token_sha256=?1, NULL, previous_sha256) WHERE token_sha256=?1 OR previous_sha256=?1"
                }
                None => {
                    "UPDATE waiting SET seen_at=?2, used=1, previous_sha256=iif(token_sha256=?1, NULL, previous_sha256) WHERE token_sha256=?1 OR previous_sha256=?1"
                }
            };
            let _ = db.execute(noted, params![hash, now]);
        }
        Ok(Some(known))
    }

    /// Whether an allowing (`Known.grant`) still stands.
    pub fn holds(&self, grant: &str) -> bool {
        self.db().query_row("SELECT 1 FROM devices WHERE grant_id=?1 AND revoked_at IS NULL", params![grant], |_| Ok(())).is_ok()
    }

    /// Allows the waiting device `id`: it keeps its token, and takes the place of the one with its device ID. False when
    /// it isn't waiting (any longer).
    pub fn allow(&self, id: &str, how: AllowedHow, by: Option<&str>) -> rusqlite::Result<bool> {
        let now = (self.clock)();
        allow(&mut self.db(), id, how, by, now)
    }

    /// Removes a device, allowed or waiting: cancels its token and refuses its ID until it's forgotten. A waiting one that
    /// says it's a device that's allowed, or waits too, only goes, leaving that one as it was. False when there's no such device.
    pub fn remove(&self, id: &str) -> rusqlite::Result<bool> {
        let now = (self.clock)();
        let mut db = self.db();
        let change = db.transaction()?;
        let mut removed = change.execute(
            "INSERT OR IGNORE INTO devices(device,name,kind,token_sha256,enrolled_at,seen_at,revoked_at)
             SELECT device, name, kind, NULL, enrolled_at, seen_at, ?2 FROM waiting
             WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM waiting other WHERE other.device=waiting.device AND other.id<>waiting.id)",
            params![id, now],
        )?;
        removed += change.execute("DELETE FROM waiting WHERE id=?1", params![id])?;
        if removed == 0 {
            removed = change.execute(
                "UPDATE devices SET token_sha256=NULL, previous_sha256=NULL, grant_id=NULL, revoked_at=?2 WHERE device=?1 AND revoked_at IS NULL",
                params![id, now],
            )?;
            if removed > 0 {
                // Its ID is refused from now on: also to one that waits under it.
                change.execute("DELETE FROM waiting WHERE device=?1", params![id])?;
            }
        }
        change.commit()?;
        Ok(removed > 0)
    }

    /// Forgets a removed device: it may enrol again, and then waits to be allowed like any other.
    pub fn forget(&self, id: &str) -> rusqlite::Result<bool> {
        Ok(self.db().execute("DELETE FROM devices WHERE device=?1 AND revoked_at IS NOT NULL", params![id])? > 0)
    }

    /// Someone looked over the devices allowed because they were connected before the server asked: the person at the
    /// allowed device `viewer`, who speaks for that device only (it may be one to remove, or let in by one), or one signed
    /// in with the log code (nil), who speaks for all.
    pub fn reviewed(&self, viewer: Option<&str>) -> rusqlite::Result<()> {
        let db = self.db();
        match viewer {
            Some(grant) => db.execute("INSERT OR IGNORE INTO facts(name) VALUES('reviewed:' || ?1)", params![grant])?,
            None => db.execute("UPDATE devices SET by_name='' WHERE how='before' AND by_name IS NULL", [])?,
        };
        Ok(())
    }

    /// How many devices wait, and whether `viewer` (as in `reviewed`) has any allowed ones to look over.
    pub fn to_decide(&self, viewer: Option<&str>) -> (i64, bool) {
        let db = self.db();
        (db.query_row("SELECT COUNT(*) FROM waiting", [], |r| r.get(0)).unwrap_or(0), to_review(&db, viewer))
    }

    /// Every device, as `viewer` (as in `reviewed`) sees them.
    pub fn list(&self, viewer: Option<&str>) -> DeviceList {
        let db = self.db();
        let read = || -> rusqlite::Result<Vec<DeviceEntry>> {
            let mut statement = db.prepare(
                "SELECT id, name, kind, enrolled_at, seen_at, 'waiting', NULL, NULL,
                        EXISTS(SELECT 1 FROM devices d WHERE d.device=waiting.device AND d.revoked_at IS NULL)
                            OR EXISTS(SELECT 1 FROM waiting other WHERE other.device=waiting.device AND other.id<>waiting.id), 0 AS place
                 FROM waiting
                 UNION ALL
                 SELECT device, name, kind, enrolled_at, seen_at, iif(revoked_at IS NULL, 'allowed', 'removed'), how, by_name, 0,
                        iif(revoked_at IS NULL, 1, 2) AS place
                 FROM devices ORDER BY place, 4 DESC, 1",
            )?;
            let rows = statement.query_map([], |r| {
                Ok(DeviceEntry {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    kind: r.get(2)?,
                    joined_at: r.get(3)?,
                    seen_at: r.get(4)?,
                    state: DeviceState::parse(&r.get::<_, String>(5)?).unwrap_or(DeviceState::Removed),
                    how: r.get::<_, Option<String>>(6)?.and_then(|how| AllowedHow::parse(&how)),
                    by: r.get::<_, Option<String>>(7)?.filter(|by| !by.is_empty()),
                    same_name: false,
                    replaces: r.get(8)?,
                })
            })?;
            rows.collect()
        };
        let mut devices = read().unwrap_or_default();
        let mut names: HashMap<String, usize> = HashMap::new();
        for device in devices.iter().filter(|d| d.state != DeviceState::Removed) {
            *names.entry(same_name(&device.name)).or_default() += 1;
        }
        for device in &mut devices {
            device.same_name = device.state != DeviceState::Removed && names.get(&same_name(&device.name)).is_some_and(|n| *n > 1);
        }
        DeviceList { devices, review: to_review(&db, viewer) }
    }
}

/// Whether `viewer` has devices an older server let in to look over.
fn to_review(db: &Connection, viewer: Option<&str>) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE how='before' AND by_name IS NULL AND revoked_at IS NULL)
            AND NOT EXISTS(SELECT 1 FROM facts WHERE name='reviewed:' || ?1)",
        params![viewer],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// Whether `device` was let in by an older server and nobody has vouched for it since.
fn to_look_over(db: &Connection, device: &str) -> bool {
    db.query_row("SELECT 1 FROM devices WHERE device=?1 AND how='before' AND by_name IS NULL AND revoked_at IS NULL", params![device], |_| Ok(()))
        .is_ok()
}

fn allow(db: &mut Connection, id: &str, how: AllowedHow, by: Option<&str>, now: i64) -> rusqlite::Result<bool> {
    let change = db.transaction()?;
    let allowed = change.execute(
        "INSERT OR REPLACE INTO devices(device,name,kind,token_sha256,enrolled_at,seen_at,revoked_at,how,by_name,grant_id,granted_sha256,previous_sha256)
         SELECT device, name, kind, token_sha256, enrolled_at, ?4, NULL, ?2, ?3, lower(hex(randomblob(16))), token_sha256, previous_sha256
         FROM waiting WHERE id=?1",
        params![id, how.as_str(), by, now],
    )?;
    change.execute("DELETE FROM waiting WHERE id=?1", params![id])?;
    change.commit()?;
    Ok(allowed > 0)
}

fn busy(e: rusqlite::Error) -> ApiError {
    ApiError::new(ErrorCode::Busy, format!("access list: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_asking_over_and_over_does_not_push_out_anyone_elses_nonce() {
        let path = std::env::temp_dir().join(format!("access-nonces-{}.sqlite", std::process::id()));
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let (phone, flood) = (Some(Peer::Ip("192.168.1.20".parse().unwrap())), Some(Peer::Ip("192.168.1.66".parse().unwrap())));
        let mine = access.nonce(phone).unwrap();
        let first_of_flood = access.nonce(flood).unwrap();
        for _ in 0..NONCES_KEPT * 2 {
            access.nonce(flood).unwrap();
        }
        assert_eq!(crate::db::lock(&access.nonces).1.len(), 1 + NONCES_PER_PEER);
        assert!(!access.take_nonce(&first_of_flood), "the flood's own oldest went");
        assert!(access.take_nonce(&mine));
        assert!(!access.take_nonce(&mine), "single use");
        crate::db::remove(&path);
    }

    #[test]
    fn devices_away_from_home_share_one_part_of_the_nonces_however_many_keys_they_make() {
        let path = std::env::temp_dir().join(format!("access-nonces-keys-{}.sqlite", std::process::id()));
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let mine = access.nonce(Some(Peer::Ip("192.168.1.20".parse().unwrap()))).unwrap();
        let away = access.nonce(Some(Peer::Key([1; 32]))).unwrap();
        // A new key for every request, as many as are kept in all.
        for i in 0..NONCES_KEPT as u64 * 2 {
            let mut key = [9u8; 32];
            key[..8].copy_from_slice(&i.to_le_bytes());
            access.nonce(Some(Peer::Key(key))).unwrap();
        }
        assert_eq!(crate::db::lock(&access.nonces).1.len(), 1 + NONCES_BY_KEY);
        assert!(access.take_nonce(&mine), "the LAN's nonce stays");
        assert!(!access.take_nonce(&away), "the oldest of the keys' share went");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    const SECRET: [u8; 32] = [7; 32];

    fn enrol(access: &Access, device: &str, name: &str, current: Option<&str>) -> Admitted {
        let key = flock_protocol::ConnectKey { helper: "h".into(), key_id: "k".into(), secret: SECRET, created_at: 0 };
        let request = EnrolRequest::new(&key, &access.nonce(None).unwrap(), device, name);
        access.enrol("h", "c", &request, current, |_| Some((SECRET, Source::Library))).unwrap()
    }

    fn at(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("access-{name}-{}.sqlite", std::process::id()));
        crate::db::remove(&path);
        path
    }

    /// The list as servers before 0.16 made it, with a device in use and one removed.
    fn made_before(path: &Path, token: &str) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "PRAGMA user_version=1;
             CREATE TABLE devices(device TEXT PRIMARY KEY, name TEXT NOT NULL, token_sha256 TEXT, enrolled_at INTEGER NOT NULL,
                 seen_at INTEGER NOT NULL, revoked_at INTEGER);
             CREATE UNIQUE INDEX devices_token ON devices(token_sha256);
             INSERT INTO devices VALUES('gone', 'Old phone', NULL, 1, 1, 2);",
        )
        .unwrap();
        db.execute("INSERT INTO devices VALUES('mac', 'Sam''s Mac', ?1, 5, 6, NULL)", params![sha256_hex(token.as_bytes())]).unwrap();
    }

    #[test]
    fn a_list_from_before_keeps_its_devices_allowed_until_someone_looks_them_over() {
        let (path, token) = (at("before"), "a".repeat(64));
        made_before(&path, &token);
        let open = || Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let access = open();
        let grant = access.device(&token).unwrap().unwrap().grant.expect("allowed, with the token it had");
        let list = access.list(None);
        assert!(list.review);
        assert_eq!(
            list.devices.iter().map(|d| (d.id.as_str(), d.state, d.how)).collect::<Vec<_>>(),
            vec![("mac", DeviceState::Allowed, Some(AllowedHow::Before)), ("gone", DeviceState::Removed, None),]
        );
        assert!(!enrol(&access, "new", "New phone", None).approved, "not a new server's first device");
        access.reviewed(None).unwrap();
        assert!(!access.list(None).review && access.to_decide(None) == (1, false));
        drop(access);
        let access = open();
        assert!(!access.list(None).review, "stays looked over");
        assert_eq!(access.device(&token).unwrap().unwrap().grant, Some(grant), "and allowed as it was");
        crate::db::remove(&path);
    }

    #[test]
    fn an_older_server_put_back_knows_its_devices_and_no_waiting_one() {
        let path = at("put-back");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let mac = enrol(&access, "mac", "Sam's Mac", None);
        let phone = enrol(&access, "phone", "Kitchen phone", None);
        drop(access);
        // The older server's own statements.
        let db = Connection::open(&path).unwrap();
        assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), 1, "it would drop another version's list");
        let known = |token: &str| {
            db.query_row(
                "SELECT device, seen_at FROM devices WHERE token_sha256=?1 AND revoked_at IS NULL",
                params![sha256_hex(token.as_bytes())],
                |_| Ok(()),
            )
            .is_ok()
        };
        assert!(known(&mac.token) && !known(&phone.token));
        db.execute(
            "INSERT INTO devices(device,name,token_sha256,enrolled_at,seen_at,revoked_at) VALUES('later','Later','x',9,9,NULL)
             ON CONFLICT(device) DO UPDATE SET name='Later'",
            [],
        )
        .unwrap();
        drop(db);
        let list = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap().list(None);
        assert!(list.review, "what it let in meanwhile is to be looked over");
        crate::db::remove(&path);
    }

    #[test]
    fn the_first_device_asks_again_when_the_answer_was_lost() {
        let path = at("lost");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        enrol(&access, "mac", "Sam's Mac", None);
        assert!(!enrol(&access, "phone", "Kitchen phone", None).approved, "another isn't the first");
        let again = enrol(&access, "mac", "Sam's Mac", None);
        assert!(again.approved);
        access.device(&again.token).unwrap().unwrap();
        drop(access);
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        assert!(!enrol(&access, "mac", "Sam's Mac", None).approved, "its token was used: another passing for it waits");
        crate::db::remove(&path);
    }

    #[test]
    fn names_are_shown_plainly_and_twins_are_said() {
        assert_eq!(same_name("Sam\u{2019}s Mac"), same_name("sam's  MAC"));
        assert_ne!(same_name("Sam's Mac"), same_name("Kitchen Mac"));
        assert_eq!(clean_name("Sam\u{2019}s\u{200b} \u{202e}Mac\n "), "Sam\u{2019}s Mac");
        assert_eq!(clean_name("\u{2066}\u{3164}"), "Unnamed device");
        let path = at("twins");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        enrol(&access, "mac", "Sam's Mac", None);
        enrol(&access, "other", "sam's \u{200b} MAC", None);
        enrol(&access, "third", "Kitchen phone", None);
        for device in access.list(None).devices {
            assert_eq!(device.same_name, device.name != "Kitchen phone", "{}", device.name);
        }
        crate::db::remove(&path);
    }

    #[test]
    fn waiting_devices_are_bounded_and_push_out_no_allowed_one() {
        let path = at("flood");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let mac = enrol(&access, "mac", "Sam's Mac", None);
        for i in 0..WAITING_KEPT * 2 {
            enrol(&access, &format!("flood-{i}"), "x", None);
        }
        assert_eq!(access.to_decide(None).0, WAITING_KEPT);
        assert!(access.device(&mac.token).unwrap().unwrap().grant.is_some());
        crate::db::remove(&path);
    }

    /// Someone with the library's key names a device that waits: the owner sees two, and neither loses its token.
    #[test]
    fn another_naming_a_waiting_device_stands_beside_it() {
        let path = at("beside");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        enrol(&access, "mac", "Sam's Mac", None);
        let kitchen = enrol(&access, "kitchen", "Kitchen Mac", None);
        // Before Kitchen Mac has even used its token.
        let other = enrol(&access, "kitchen", "Kitchen Mac", None);
        assert!(access.device(&kitchen.token).unwrap().is_some() && access.device(&other.token).unwrap().is_some());
        let waiting: Vec<_> = access.list(None).devices.into_iter().filter(|d| d.state == DeviceState::Waiting).collect();
        assert!(waiting.len() == 2 && waiting.iter().all(|d| d.replaces && d.same_name));
        // One removed leaves the other, and doesn't refuse its ID; one allowed leaves the other waiting, marked.
        access.remove(&waiting[0].id).unwrap();
        assert_eq!(access.list(None).devices.iter().filter(|d| d.state == DeviceState::Removed).count(), 0);
        enrol(&access, "kitchen", "Kitchen Mac", None);
        assert!(access.list(None).devices.iter().filter(|d| d.state == DeviceState::Waiting).all(|d| d.replaces));
        assert!(access.allow(&waiting[1].id, AllowedHow::Page, None).unwrap());
        assert!(access.list(None).devices.iter().any(|d| d.state == DeviceState::Waiting && d.replaces));
        // The ID removed is refused to the one waiting under it too.
        access.remove("kitchen").unwrap();
        assert_eq!(access.list(None).devices.iter().map(|d| d.state).collect::<Vec<_>>(), vec![DeviceState::Allowed, DeviceState::Removed]);
        crate::db::remove(&path);
    }

    #[test]
    fn a_lost_answer_costs_an_allowed_device_nothing() {
        let path = at("lost-later");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let mac = enrol(&access, "mac", "Sam's Mac", None);
        access.device(&mac.token).unwrap().unwrap();
        // Renamed twice, neither answer arriving: it goes on with the token it has.
        for name in ["Studio", "Studio Mac"] {
            assert!(enrol(&access, "mac", name, Some(&mac.token)).approved);
            assert!(access.device(&mac.token).unwrap().unwrap().grant.is_some());
        }
        let renamed = enrol(&access, "mac", "Studio Mac", Some(&mac.token));
        access.device(&renamed.token).unwrap().unwrap();
        assert!(access.device(&mac.token).unwrap().is_none(), "the old one ends once the new one is used");
        assert!(!enrol(&access, "mac", "Studio Mac", Some(&mac.token)).approved);
        crate::db::remove(&path);
    }

    #[test]
    fn a_waiting_device_keeps_its_place_through_a_lost_answer_and_unused_ones_go() {
        let path = at("waiting-lost");
        let now = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(1000));
        let clock = now.clone();
        let access = Access::open(&path, std::sync::Arc::new(move || clock.load(Ordering::SeqCst))).unwrap();
        enrol(&access, "mac", "Sam's Mac", None);
        let phone = enrol(&access, "phone", "Kitchen phone", None);
        access.device(&phone.token).unwrap().unwrap();
        enrol(&access, "phone", "Kitchen phone", Some(&phone.token));
        assert!(access.device(&phone.token).unwrap().is_some());
        assert_eq!(access.to_decide(None).0, 1);
        enrol(&access, "ghost", "Ghost", None);
        now.store(1000 + UNUSED_KEPT, Ordering::SeqCst);
        enrol(&access, "tablet", "Tablet", None);
        assert!(!access.list(None).devices.iter().any(|d| d.name == "Ghost"));
        assert!(access.list(None).devices.iter().any(|d| d.name == "Kitchen phone"));
        crate::db::remove(&path);
    }

    #[test]
    fn a_broken_list_is_an_error_not_an_unknown_device() {
        let path = at("broken");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let mac = enrol(&access, "mac", "Sam's Mac", None);
        Connection::open(&path).unwrap().execute_batch("ALTER TABLE devices RENAME TO elsewhere").unwrap();
        assert!(access.device(&mac.token).is_err());
        crate::db::remove(&path);
    }

    #[test]
    fn a_token_an_older_server_gave_for_an_allowed_device_is_looked_over() {
        let path = at("retoken");
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let mac = enrol(&access, "mac", "Sam's Mac", None);
        let grant = access.device(&mac.token).unwrap().unwrap().grant.unwrap();
        drop(access);
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        assert!(!access.list(None).review && access.holds(&grant), "unchanged");
        drop(access);
        let taken = "b".repeat(64);
        Connection::open(&path).unwrap().execute("UPDATE devices SET token_sha256=?1", params![sha256_hex(taken.as_bytes())]).unwrap();
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        assert!(access.list(None).review && !access.holds(&grant));
        assert_eq!(access.list(None).devices[0].how, Some(AllowedHow::Before));
        crate::db::remove(&path);
    }

    #[test]
    fn a_device_from_before_looks_the_list_over_for_itself_only() {
        let (path, token) = (at("own-review"), "a".repeat(64));
        made_before(&path, &token);
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        let old = access.device(&token).unwrap().unwrap().grant.unwrap();
        access.reviewed(Some(&old)).unwrap();
        assert!(!access.to_decide(Some(&old)).1 && access.to_decide(None).1, "another device is still told");
        enrol(&access, "new", "New phone", None);
        let id = access.list(None).devices[0].id.clone();
        access.allow(&id, AllowedHow::Page, None).unwrap();
        let new: String = access.db().query_row("SELECT grant_id FROM devices WHERE device='new'", [], |r| r.get(0)).unwrap();
        access.reviewed(Some(&new)).unwrap();
        assert!(!access.to_decide(Some(&new)).1 && access.to_decide(None).1, "nor does one it let in speak for others");
        // By its own pairing code it stays one to look over.
        let key = flock_protocol::ConnectKey { helper: "h".into(), key_id: "k".into(), secret: SECRET, created_at: 0 };
        let request = EnrolRequest::new(&key, &access.nonce(None).unwrap(), "mac", "Sam's Mac");
        assert!(access.enrol("h", "c", &request, None, |_| Some((SECRET, Source::Paired("Sam's Mac".into())))).unwrap().approved);
        assert!(access.to_decide(None).1);
        // Another let in by an older server put back is news to those who had looked.
        Connection::open(&path)
            .unwrap()
            .execute("INSERT INTO devices(device,name,token_sha256,enrolled_at,seen_at) VALUES('later','Later','x',9,9)", [])
            .unwrap();
        drop(access);
        let access = Access::open(&path, std::sync::Arc::new(|| 1000)).unwrap();
        assert!(access.to_decide(Some(&new)).1);
        access.reviewed(None).unwrap();
        assert!(!access.to_decide(Some(&new)).1 && !access.to_decide(None).1, "the log code speaks for all");
        crate::db::remove(&path);
    }
}
