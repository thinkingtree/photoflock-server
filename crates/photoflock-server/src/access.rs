//! Who may use the API: enrolment nonces (in memory, single use, short-lived) and each enrolled device's token, kept in
//! `/data/access.sqlite` as its SHA-256 only, so a copy of the file gives no one a working token.

use crate::http::Peer;
use flock_format::hashes::sha256_hex;
use flock_protocol::hmac::{enrol_proof, same};
use flock_protocol::{ApiError, EnrolRequest, ErrorCode};
use flock_store::Clock;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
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

/// An enrolled device, for the status page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub device: String,
    pub name: String,
    pub enrolled_at: i64,
    pub seen_at: i64,
    pub revoked: bool,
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
}

/// A device name as the status page shows it: control characters dropped, cut to a sensible length.
fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(NAME_LIMIT).collect();
    let name = name.trim();
    if name.is_empty() {
        "Unnamed device".into()
    } else {
        name.into()
    }
}

/// Device IDs are what the apps make: UUIDs, or hex.
fn valid_device(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Access {
    pub fn open(path: &Path, clock: Clock) -> rusqlite::Result<Access> {
        let db = crate::db::open_versioned(
            path,
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS devices;",
            "CREATE TABLE IF NOT EXISTS devices(
                 device TEXT PRIMARY KEY, name TEXT NOT NULL, token_sha256 TEXT, enrolled_at INTEGER NOT NULL,
                 seen_at INTEGER NOT NULL, revoked_at INTEGER);
             CREATE UNIQUE INDEX IF NOT EXISTS devices_token ON devices(token_sha256);",
        )?;
        Ok(Access { db: Mutex::new(db), nonces: Mutex::new((0, HashMap::new())), clock })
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

    /// Checks an enrolment against the key it names (`secret` finds an accepted key's secret by its ID) and, when it
    /// holds, issues the device a new token (replacing any it had). The token is returned once and kept only hashed.
    pub fn enrol(&self, helper: &str, request: &EnrolRequest, secret: impl Fn(&str) -> Option<[u8; 32]>) -> Result<String, ApiError> {
        if !valid_device(&request.device) {
            return Err(ApiError::new(ErrorCode::BadRequest, "not a device ID"));
        }
        // The nonce is used up whatever follows, so a proof can't be tried twice against it.
        if !self.take_nonce(&request.nonce) {
            return Err(ApiError::new(ErrorCode::Nonce, "unknown or expired nonce: ask /v1/hello for another"));
        }
        let Some(secret) = secret(&request.key_id) else {
            return Err(ApiError::new(ErrorCode::StaleKey, "that key isn't accepted (rotated away?): read connect.json again"));
        };
        let expected = enrol_proof(&secret, helper, &request.key_id, &request.nonce, &request.device);
        if !same(expected.as_bytes(), request.proof.as_bytes()) {
            return Err(ApiError::new(ErrorCode::Proof, "the proof doesn't match"));
        }
        let db = self.db();
        let revoked: Option<Option<i64>> =
            db.query_row("SELECT revoked_at FROM devices WHERE device=?1", params![request.device], |r| r.get(0)).optional().map_err(busy)?;
        if revoked.flatten().is_some() {
            return Err(ApiError::new(ErrorCode::Revoked, "this device's access was removed on the helper's status page"));
        }
        let token = crate::random_hex(32).map_err(|e| ApiError::new(ErrorCode::Busy, e))?;
        let now = (self.clock)();
        db.execute(
            "INSERT INTO devices(device,name,token_sha256,enrolled_at,seen_at,revoked_at) VALUES(?1,?2,?3,?4,?4,NULL)
             ON CONFLICT(device) DO UPDATE SET name=?2, token_sha256=?3, enrolled_at=?4, seen_at=?4",
            params![request.device, clean_name(&request.name), sha256_hex(token.as_bytes()), now],
        )
        .map_err(busy)?;
        Ok(token)
    }

    /// The device a bearer token belongs to, if it's a current one; notes the device's use.
    pub fn device(&self, token: &str) -> Option<String> {
        if token.len() != 64 {
            return None;
        }
        let db = self.db();
        let (device, seen_at): (String, i64) = db
            .query_row(
                "SELECT device, seen_at FROM devices WHERE token_sha256=?1 AND revoked_at IS NULL",
                params![sha256_hex(token.as_bytes())],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        let now = (self.clock)();
        if now - seen_at >= SEEN_EVERY {
            let _ = db.execute("UPDATE devices SET seen_at=?2 WHERE device=?1", params![device, now]);
        }
        Some(device)
    }

    /// Cancels a device's token and refuses it enrolment until it's allowed again. False when there's no such device.
    pub fn revoke(&self, device: &str) -> rusqlite::Result<bool> {
        let now = (self.clock)();
        Ok(self.db().execute("UPDATE devices SET token_sha256=NULL, revoked_at=?2 WHERE device=?1", params![device, now])? > 0)
    }

    /// Forgets a device, revoked or not: it may enrol again (and must, to be used again).
    pub fn forget(&self, device: &str) -> rusqlite::Result<bool> {
        Ok(self.db().execute("DELETE FROM devices WHERE device=?1", params![device])? > 0)
    }

    pub fn list(&self) -> Vec<Paired> {
        let db = self.db();
        let Ok(mut statement) = db.prepare("SELECT device, name, enrolled_at, seen_at, revoked_at FROM devices ORDER BY seen_at DESC") else {
            return Vec::new();
        };
        statement
            .query_map([], |r| {
                Ok(Paired {
                    device: r.get(0)?,
                    name: r.get(1)?,
                    enrolled_at: r.get(2)?,
                    seen_at: r.get(3)?,
                    revoked: r.get::<_, Option<i64>>(4)?.is_some(),
                })
            })
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }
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
}
