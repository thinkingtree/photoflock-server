//! The enrolment key: made, kept in `/data`, published to the library as `helpers/<id>/connect.json`, and replaced on a
//! schedule (daily by default).
//!
//! **Rotation and sync lag.** A device enrols with the key in its copy of `connect.json`, which reaches it through
//! Cloud Sync and Dropbox, often minutes after the helper writes it, sometimes much longer (a phone that last listed the
//! library hours ago). So after a rotation the helper accepts the key before it for a grace period (an hour by default)
//! as well as the new one, and a device whose proof names a key the helper no longer accepts is told so
//! (`stale-key`): it reads `connect.json` again and retries. Devices already enrolled hold tokens of their own, which
//! rotation doesn't touch: the grace only matters for a first enrolment.
//!
//! **The grace starts when the new key is published**, not when it's made: while publishing fails (the library folder
//! unwritable, say), the library still holds the key before, so that key stays accepted. The key kept as "before" is
//! always the last one published, however many rotations happen while publishing fails.
//!
//! **Order of writes.** A new key is saved in `/data` before it's published, so the helper never publishes a key it
//! wouldn't accept. One lock covers deciding and publishing, so a rotation and a tick can't publish over each other.
//!
//! The secret is never logged, shown on the status page, or sent in an API answer.

use crate::write_private;
use flock_format::envelope::Envelope;
use flock_format::hashes::{hex, unhex};
use flock_format::json::{Json, ObjectBuilder};
use flock_protocol::{connect_path, ConnectKey, CONNECT_KIND};
use flock_store::{Clock, Store};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// The key before the current one.
#[derive(Clone, Debug)]
struct Previous {
    key: ConnectKey,
    /// When it stops being accepted; nil until the current key is published (the library still holds this one).
    until: Option<i64>,
}

/// What the helper accepts: the current key, and the one before it until its grace ends.
#[derive(Clone, Debug)]
struct Ring {
    current: ConnectKey,
    /// Whether the current key has reached the library.
    published: bool,
    previous: Option<Previous>,
}

/// The key's schedule, for the status page (no secrets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyState {
    pub auto_connect: bool,
    pub key_created_at: Option<i64>,
    pub next_rotation_at: Option<i64>,
    /// While the key before is still accepted.
    pub previous_accepted_until: Option<i64>,
    /// Whether the current key is in the library.
    pub published: bool,
}

pub struct Keys {
    helper: String,
    store: Arc<dyn Store>,
    /// `/data/connect-keys.json`.
    path: PathBuf,
    pub auto_connect: bool,
    rotate_every: i64,
    grace: i64,
    clock: Clock,
    ring: Mutex<Option<Ring>>,
}

/// How long a pairing key is good for: long enough to scan or paste a code, short enough that one left on a screen or in
/// a message soon reads as nothing.
pub const PAIRING_LIFETIME: i64 = 15 * 60;
/// The most pairing keys outstanding: asking for another drops the oldest.
const PAIRING_HELD: usize = 8;

/// One-time keys for pairing a device that can't read the library (`POST /v1/pairing`): kept in memory only, so a
/// restart forgets them (a code shown before is asked for again). Each is good once, until it expires, whether or not
/// automatic connection is on: an enrolled device on the home network asked for it.
/// The allowed device that asked for a pairing key: its key is good only while it stays allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issuer {
    pub grant: String,
    pub name: String,
}

pub struct PairingKeys {
    clock: Clock,
    /// Each key, with who asked for it.
    keys: Mutex<Vec<(flock_protocol::PairingKey, Issuer)>>,
}

impl PairingKeys {
    pub fn new(clock: Clock) -> PairingKeys {
        PairingKeys { clock, keys: Mutex::new(Vec::new()) }
    }

    /// A new key, good for `PAIRING_LIFETIME`.
    pub fn issue(&self, issuer: Issuer) -> Result<flock_protocol::PairingKey, String> {
        let now = (self.clock)();
        let key = flock_protocol::PairingKey {
            key_id: format!("{}{}", flock_protocol::PAIRING_PREFIX, crate::random_hex(8)?),
            secret: crate::random_bytes()?,
            expires_at: now + PAIRING_LIFETIME,
        };
        let mut keys = crate::db::lock(&self.keys);
        keys.retain(|(k, _)| k.expires_at > now);
        if keys.len() >= PAIRING_HELD {
            keys.remove(0);
        }
        keys.push((key.clone(), issuer));
        Ok(key)
    }

    /// The secret of the key named `key_id`, taken: it's used up whether or not the proof made with it holds, so a code
    /// can't be tried twice.
    pub fn take(&self, key_id: &str) -> Option<([u8; 32], Issuer)> {
        let now = (self.clock)();
        let mut keys = crate::db::lock(&self.keys);
        let index = keys.iter().position(|(k, _)| k.key_id == key_id)?;
        let (key, issuer) = keys.remove(index);
        (key.expires_at > now).then_some((key.secret, issuer))
    }

    /// Whether `key_id` names a pairing key (any, current or not), not a library key.
    pub fn names(key_id: &str) -> bool {
        key_id.starts_with(flock_protocol::PAIRING_PREFIX)
    }
}

fn new_key(helper: &str, now: i64) -> Result<ConnectKey, String> {
    Ok(ConnectKey { helper: helper.into(), key_id: crate::random_hex(8)?, secret: crate::random_bytes()?, created_at: now })
}

fn key_json(key: &ConnectKey) -> ObjectBuilder {
    ObjectBuilder::new().set("createdAt", key.created_at).set("keyID", key.key_id.as_str()).set("secret", hex(&key.secret))
}

fn key_from(json: &Json, helper: &str) -> Option<ConnectKey> {
    Some(ConnectKey {
        helper: helper.into(),
        key_id: json.get("keyID")?.as_str()?.into(),
        secret: unhex(json.get("secret")?.as_str()?)?.try_into().ok()?,
        created_at: json.get("createdAt")?.as_i64()?,
    })
}

impl Ring {
    fn to_json(&self) -> Json {
        ObjectBuilder::new()
            .set("current", key_json(&self.current).set("published", self.published).build())
            .maybe("previous", self.previous.as_ref().map(|p| key_json(&p.key).maybe("acceptedUntil", p.until).build()))
            .build()
    }

    fn from_json(json: &Json, helper: &str) -> Option<Ring> {
        let current = json.get("current")?;
        Some(Ring {
            current: key_from(current, helper)?,
            published: current.get("published").and_then(Json::as_bool).unwrap_or(false),
            previous: json
                .get("previous")
                .and_then(|p| Some(Previous { key: key_from(p, helper)?, until: p.get("acceptedUntil").and_then(Json::as_i64) })),
        })
    }

    /// A ring with a new current key. The key before is the last one published: the current one if it was, else the
    /// one before it still (its grace not yet begun, as the library still holds it).
    fn rotated(&self, key: ConnectKey) -> Ring {
        let previous = match self.published {
            true => Some(Previous { key: self.current.clone(), until: None }),
            false => self.previous.clone(),
        };
        Ring { current: key, published: false, previous }
    }
}

impl Keys {
    /// Reads the keys kept in `/data`. With automatic connection off, nothing is kept and `connect.json` is removed
    /// at the first tick.
    pub fn open(
        helper: &str,
        store: Arc<dyn Store>,
        data: &std::path::Path,
        auto_connect: bool,
        rotate_every: i64,
        grace: i64,
        clock: Clock,
    ) -> Result<Keys, String> {
        let path = data.join("connect-keys.json");
        let ring = match std::fs::read(&path) {
            Ok(bytes) if auto_connect => {
                let json = Json::parse(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                Some(Ring::from_json(&json, helper).ok_or(format!("{}: not a key ring", path.display()))?)
            }
            Ok(_) => {
                std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                None
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(Keys {
            helper: helper.into(),
            store,
            path,
            auto_connect,
            rotate_every: rotate_every.max(60),
            grace: grace.max(0),
            clock,
            ring: Mutex::new(ring),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Option<Ring>> {
        crate::db::lock(&self.ring)
    }

    /// Saves `ring` in `/data`, then makes it the one in force.
    fn install(&self, slot: &mut Option<Ring>, ring: Ring) -> Result<(), String> {
        write_private(&self.path, ring.to_json().to_pretty().as_bytes()).map_err(|e| format!("{}: {e}", self.path.display()))?;
        *slot = Some(ring);
        Ok(())
    }

    /// Makes the key when there's none, rotates it when it's due, and makes sure the library's `connect.json` is the
    /// current key (or gone, with automatic connection off). Run every minute or so; returns what it did, for the log.
    pub fn tick(&self) -> Result<Option<&'static str>, String> {
        let mut slot = self.lock();
        self.tick_locked(&mut slot)
    }

    fn tick_locked(&self, slot: &mut Option<Ring>) -> Result<Option<&'static str>, String> {
        let now = (self.clock)();
        let path = connect_path(&self.helper);
        if !self.auto_connect {
            let ours = self
                .store
                .data(&path)
                .map_err(|e| e.to_string())?
                .is_some_and(|data| Envelope::decode(&data).is_ok_and(|e| e.kind == CONNECT_KIND && e.id == self.helper));
            if ours {
                self.store.remove(&path).map_err(|e| e.to_string())?;
                return Ok(Some("automatic connection is off: removed connect.json"));
            }
            return Ok(None);
        }
        let mut did = None;
        match slot.as_ref() {
            None => {
                self.install(slot, Ring { current: new_key(&self.helper, now)?, published: false, previous: None })?;
                did = Some("made a connection key");
            }
            // Due, or made in the future (the clock went back): replaced.
            Some(ring) if now - ring.current.created_at >= self.rotate_every || ring.current.created_at > now + 300 => {
                let rotated = ring.rotated(new_key(&self.helper, now)?);
                self.install(slot, rotated)?;
                did = Some("rotated the connection key");
            }
            Some(ring) if ring.previous.as_ref().is_some_and(|p| p.until.is_some_and(|until| until <= now)) => {
                let expired = Ring { previous: None, ..ring.clone() };
                self.install(slot, expired)?;
            }
            Some(_) => {}
        }
        let ring = slot.clone().expect("made above");
        // Publish when the library's copy isn't the current key.
        let existing = self.store.data(&path).map_err(|e| e.to_string())?;
        let existing = existing.as_deref().and_then(|d| Envelope::decode(d).ok());
        let same = existing.as_ref().and_then(|e| ConnectKey::from_envelope(e).ok()).is_some_and(|k| k == ring.current);
        if !same {
            let revision = existing.map(|e| e.revision + 1).unwrap_or(1);
            self.store.write(&path, &ring.current.to_envelope(revision).encode()).map_err(|e| format!("{path}: {e}"))?;
            did = did.or(Some("published connect.json"));
        }
        if !ring.published {
            // In the library now: the key before's grace begins.
            let previous = ring.previous.clone().map(|p| Previous { until: p.until.or(Some(now + self.grace)), ..p });
            self.install(slot, Ring { published: true, previous, ..ring })?;
        }
        Ok(did)
    }

    /// Replaces the key at once, accepting the old one no longer: devices enrolled keep their tokens, anyone holding
    /// only the old key can't enrol. Publishes the new one.
    pub fn rotate_now(&self) -> Result<(), String> {
        if !self.auto_connect {
            return Err("automatic connection is off".into());
        }
        let mut slot = self.lock();
        self.install(&mut slot, Ring { current: new_key(&self.helper, (self.clock)())?, published: false, previous: None })?;
        self.tick_locked(&mut slot).map(|_| ())
    }

    /// The secret of the key named `key_id`, if it's one the helper accepts now.
    pub fn secret(&self, key_id: &str) -> Option<[u8; 32]> {
        if !self.auto_connect {
            return None;
        }
        let now = (self.clock)();
        let slot = self.lock();
        let ring = slot.as_ref()?;
        if ring.current.key_id == key_id {
            return Some(ring.current.secret);
        }
        ring.previous.as_ref().filter(|p| p.key.key_id == key_id && p.until.is_none_or(|until| now < until)).map(|p| p.key.secret)
    }

    pub fn state(&self) -> KeyState {
        let now = (self.clock)();
        let slot = self.lock();
        let ring = slot.as_ref();
        KeyState {
            auto_connect: self.auto_connect,
            key_created_at: ring.map(|r| r.current.created_at),
            next_rotation_at: ring.map(|r| r.current.created_at + self.rotate_every),
            previous_accepted_until: ring.and_then(|r| r.previous.as_ref()).and_then(|p| p.until).filter(|until| *until > now),
            published: ring.is_some_and(|r| r.published),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn issuer() -> Issuer {
        Issuer { grant: "g".into(), name: "Sam's Mac".into() }
    }

    #[test]
    fn a_pairing_key_works_once_until_it_expires() {
        let now = Arc::new(AtomicI64::new(1_000));
        let clock = now.clone();
        let keys = PairingKeys::new(Arc::new(move || clock.load(Ordering::SeqCst)));
        let first = keys.issue(issuer()).unwrap();
        assert!(PairingKeys::names(&first.key_id));
        assert_eq!(keys.take(&first.key_id), Some((first.secret, issuer())));
        assert_eq!(keys.take(&first.key_id), None, "used once");

        let late = keys.issue(issuer()).unwrap();
        now.fetch_add(PAIRING_LIFETIME, Ordering::SeqCst);
        assert_eq!(keys.take(&late.key_id), None, "expired");

        // Asking for more than are held drops the oldest.
        let held: Vec<_> = (0..=PAIRING_HELD).map(|_| keys.issue(issuer()).unwrap()).collect();
        assert_eq!(keys.take(&held[0].key_id), None);
        assert!(keys.take(&held[PAIRING_HELD].key_id).is_some());
    }
}
