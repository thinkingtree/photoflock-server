//! Who may manage the helper from its status page: the owner's signed-in browsers.
//!
//! Owning the helper means holding a device it allows or being able to read its log, never just being on the LAN or
//! reading its library. A browser signs in
//! with one of:
//! - a **ticket** an app already connected to the helper asks for (`POST /v1/console`): the app opens the page with it,
//!   so the person types nothing. Only for a device that's allowed (`access.rs`), and signed in only while it stays so;
//! - the **log code**, written to the helper's log when it starts and again each time it's used: how the first browser
//!   signs in before any app can connect (a Dropbox library has none until Dropbox is connected on this page), and
//!   the way back in when nothing else is at hand. Reading the container's log takes the NAS's administrator;
//! - a **pairing code**, six digits a signed-in browser shows, good once for a few minutes.
//!
//! Each signed-in browser holds a session token, which the page keeps in its own storage (scoped to this port, unlike
//! a cookie, which every service on the NAS's address would be sent) and sends as a bearer token. The helper keeps
//! only its SHA-256, in `/data/owner.sqlite`, so a copy of the file signs no one in. Codes and tickets live only in
//! memory. Wrong codes are counted for each address and each kind apart: after a few, that kind rests for a minute for
//! that address only, so guessing from one address doesn't shut out a browser at another, and guessing pairing codes
//! never shuts out the log code. Addresses are whole (not grouped by IPv6 /64 as remote access's handshakes are): on a
//! LAN every host shares one /64. A pairing code is also dropped after a few dozen wrong guesses from everyone
//! together, which bounds the odds of guessing six digits from many addresses; the log code, about 50 bits, needs no
//! such bound.

use crate::http::Peer;
use flock_format::hashes::sha256_hex;
use flock_store::Clock;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;

/// 3: sessions say which device signed them in. Browsers signed in before sign in again: any could be a device's that is
/// no longer allowed.
const SCHEMA_VERSION: i64 = 3;
/// Signed-in browsers kept; past it, the one used longest ago is signed out.
const SESSIONS_KEPT: i64 = 32;
/// How often a session's last use is written down.
const SEEN_EVERY: i64 = 3600;
/// How long a pairing code may be used for.
pub const PAIRING_LIFETIME: i64 = 300;
/// How long an app's ticket may be used for: the browser opens it at once.
pub const TICKET_LIFETIME: i64 = 120;
/// Tickets outstanding at once; past it, the oldest go.
const TICKETS_KEPT: usize = 8;
/// Wrong codes of one kind in a row from one sender before that kind rests for that sender.
pub const FAILURES_ALLOWED: u32 = 5;
pub const REST: i64 = 60;
/// Wrong guesses at one pairing code, from everyone together, before it's dropped: 1 in 25,000 to guess it.
pub const PAIRING_GUESSES: u32 = 40;
/// Addresses whose wrong guesses are kept, for each kind; past it, the one that guessed longest ago goes, one resting
/// only when every one is.
const SENDERS_KEPT: usize = 256;
/// The log code's letters: none that look like another (no 0/O, 1/I/L).
const LOG_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const PAIRING_DIGITS: usize = 6;

/// Why a code sign-in was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not a current code.
    Wrong,
    /// Too many wrong codes of this kind: try again at this time.
    Resting(i64),
    /// The session couldn't be written.
    Failed(String),
}

/// A signed-in browser. `grant`: the allowed device it goes back to (`access::Known.grant`): the one whose app opened the
/// page, or opened it in the browser that showed the sign-in code. It's signed in only while that device stays allowed.
/// None: it goes back to the log code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub grant: Option<String>,
}

/// One sender's wrong guesses at one kind of code.
#[derive(Default)]
struct Guess {
    failures: u32,
    resting_until: i64,
    last: i64,
}

/// Wrong guesses at one kind of code, by address (`guesser`; None: an address not known).
#[derive(Default)]
struct Guesses(HashMap<Option<IpAddr>, Guess>);

impl Guesses {
    /// Until when `sender` must wait before guessing again, if it must.
    fn resting(&self, sender: Option<IpAddr>, now: i64) -> Option<i64> {
        self.0.get(&sender).map(|g| g.resting_until).filter(|until| *until > now)
    }

    /// Counts a wrong guess from `sender`.
    fn wrong(&mut self, sender: Option<IpAddr>, now: i64) {
        if !self.0.contains_key(&sender) && self.0.len() >= SENDERS_KEPT {
            let oldest = self.0.iter().min_by_key(|(_, g)| (g.resting_until > now, g.last)).map(|(s, _)| *s);
            if let Some(oldest) = oldest {
                self.0.remove(&oldest);
            }
        }
        let guess = self.0.entry(sender).or_default();
        guess.last = now;
        guess.failures += 1;
        if guess.failures >= FAILURES_ALLOWED {
            guess.failures = 0;
            guess.resting_until = now + REST;
        }
    }

    /// A right code from `sender`: its count starts again.
    fn right(&mut self, sender: Option<IpAddr>) {
        self.0.remove(&sender);
    }
}

/// Whom wrong guesses are counted against: the address itself, an IPv4 one written as IPv6 read as IPv4.
fn guesser(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

#[derive(Default)]
struct Codes {
    /// The code in the log (as `normalize` reads it), until it's used or the helper restarts.
    log: String,
    /// The pairing code a signed-in browser showed, and when it expires.
    pairing: Option<(String, i64, Session)>,
    /// Wrong guesses at the current pairing code, from everyone.
    pairing_wrong: u32,
    /// Outstanding tickets, when each expires, and the allowed device each is for.
    tickets: HashMap<String, (i64, String)>,
    log_guesses: Guesses,
    pairing_guesses: Guesses,
}

pub struct Owner {
    db: Mutex<Connection>,
    codes: Mutex<Codes>,
    clock: Clock,
    log: fn(&str),
}

/// A code as typed: case, spaces and dashes ignored.
fn normalize(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace() && *c != '-').map(|c| c.to_ascii_uppercase()).collect()
}

fn log_code() -> Result<String, String> {
    // 10 letters of 31: about 50 bits, against five guesses a minute.
    let letters: String = crate::random_bytes::<10>()?.iter().map(|b| LOG_CODE_ALPHABET[*b as usize % LOG_CODE_ALPHABET.len()] as char).collect();
    Ok(format!("{}-{}", &letters[..5], &letters[5..]))
}

fn pairing_code() -> Result<String, String> {
    Ok(format!("{:06}", u32::from_le_bytes(crate::random_bytes::<4>()?) % 1_000_000))
}

impl Owner {
    pub fn open(path: &Path, clock: Clock, log: fn(&str)) -> Result<Owner, String> {
        let db = crate::db::open_versioned(
            path,
            SCHEMA_VERSION,
            "DROP TABLE IF EXISTS owner; DROP TABLE IF EXISTS sessions;",
            "CREATE TABLE IF NOT EXISTS sessions(token_sha256 TEXT PRIMARY KEY, created_at INTEGER NOT NULL, seen_at INTEGER NOT NULL, grant_id TEXT);",
        )
        .map_err(|e| format!("owner: {e}"))?;
        let owner = Owner { db: Mutex::new(db), codes: Mutex::new(Codes::default()), clock, log };
        let code = log_code()?;
        owner.codes().log = normalize(&code);
        owner.announce(&code);
        Ok(owner)
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        crate::db::lock(&self.db)
    }

    fn codes(&self) -> std::sync::MutexGuard<'_, Codes> {
        crate::db::lock(&self.codes)
    }

    fn announce(&self, code: &str) {
        (self.log)(&format!("status page sign-in code (open the page and enter it to manage the helper): {code}"));
    }

    /// Signs a browser in: a fresh session token, returned once and kept only hashed.
    fn sign_in(&self, session: &Session) -> Result<String, String> {
        let token = crate::random_hex(32)?;
        let now = (self.clock)();
        let db = self.db();
        let failed = |e: rusqlite::Error| format!("owner: {e}");
        db.execute(
            "INSERT INTO sessions(token_sha256, created_at, seen_at, grant_id) VALUES(?1, ?2, ?2, ?3)",
            params![sha256_hex(token.as_bytes()), now, session.grant],
        )
        .map_err(failed)?;
        db.execute(
            "DELETE FROM sessions WHERE token_sha256 NOT IN (SELECT token_sha256 FROM sessions ORDER BY seen_at DESC, created_at DESC LIMIT ?1)",
            params![SESSIONS_KEPT],
        )
        .map_err(failed)?;
        Ok(token)
    }

    /// The signed-in session `token` (what a browser sent) is, if it's one; notes its use. Whether the device it goes back
    /// to is still allowed is the caller's to check (`server.rs`).
    pub fn session(&self, token: &str) -> Option<Session> {
        if token.len() != 64 {
            return None;
        }
        let hash = sha256_hex(token.as_bytes());
        let db = self.db();
        let (seen_at, session) = db
            .query_row("SELECT seen_at, grant_id FROM sessions WHERE token_sha256=?1", params![hash], |r| {
                Ok((r.get::<_, i64>(0)?, Session { grant: r.get(1)? }))
            })
            .optional()
            .ok()
            .flatten()?;
        let now = (self.clock)();
        if now - seen_at >= SEEN_EVERY {
            let _ = db.execute("UPDATE sessions SET seen_at=?2 WHERE token_sha256=?1", params![hash, now]);
        }
        Some(session)
    }

    /// `POST /api/owner/code`: a browser at `from` (the status page is served over TCP only, so always an address
    /// outside tests) signs in with the log code or a pairing code (six digits, which no
    /// log code is), each counted apart, for each address.
    pub fn code_sign_in(&self, code: &str, from: Option<Peer>) -> Result<String, Refused> {
        let now = (self.clock)();
        let sender = match from {
            Some(Peer::Ip(address)) => Some(guesser(address)),
            Some(Peer::Key(_)) | None => None,
        };
        let given = normalize(code);
        let is_pairing = given.len() == PAIRING_DIGITS && given.bytes().all(|b| b.is_ascii_digit());
        // Each code is used up (the log's replaced) under the lock, so two browsers can't both sign in with one.
        let (replacement, session) = {
            let mut codes = self.codes();
            let codes = &mut *codes;
            let guesses = if is_pairing { &mut codes.pairing_guesses } else { &mut codes.log_guesses };
            if let Some(until) = guesses.resting(sender, now) {
                return Err(Refused::Resting(until));
            }
            let matches = if is_pairing {
                codes
                    .pairing
                    .as_ref()
                    .is_some_and(|(code, expires, _)| *expires > now && flock_protocol::hmac::same(code.as_bytes(), given.as_bytes()))
            } else {
                !given.is_empty() && flock_protocol::hmac::same(codes.log.as_bytes(), given.as_bytes())
            };
            if !matches {
                guesses.wrong(sender, now);
                if is_pairing && codes.pairing.is_some() {
                    codes.pairing_wrong += 1;
                    if codes.pairing_wrong >= PAIRING_GUESSES {
                        codes.pairing = None;
                    }
                }
                return Err(Refused::Wrong);
            }
            guesses.right(sender);
            if is_pairing {
                let shown_by = codes.pairing.take().map(|(_, _, session)| session).ok_or(Refused::Wrong)?;
                (None, shown_by)
            } else {
                let next = log_code().map_err(Refused::Failed)?;
                codes.log = normalize(&next);
                (Some(next), Session { grant: None })
            }
        };
        if let Some(next) = replacement {
            self.announce(&next);
        }
        self.sign_in(&session).map_err(Refused::Failed)
    }

    /// `POST /api/owner/ticket`: a browser an app opened signs in with the app's ticket. None when it isn't a current
    /// one.
    pub fn ticket_sign_in(&self, ticket: &str) -> Option<Result<String, String>> {
        let now = (self.clock)();
        let (_, grant) = self.codes().tickets.remove(ticket).filter(|(expires, _)| *expires > now)?;
        Some(self.sign_in(&Session { grant: Some(grant) }))
    }

    /// `POST /v1/console`: a ticket for an allowed device's app to open the page with (`grant`: its `Known.grant`).
    pub fn new_ticket(&self, grant: &str) -> Result<String, String> {
        let now = (self.clock)();
        let ticket = crate::random_hex(32)?;
        let mut codes = self.codes();
        codes.tickets.retain(|_, (expires, _)| *expires > now);
        while codes.tickets.len() >= TICKETS_KEPT {
            let Some(oldest) = codes.tickets.iter().min_by_key(|(_, (expires, _))| *expires).map(|(t, _)| t.clone()) else { break };
            codes.tickets.remove(&oldest);
        }
        codes.tickets.insert(ticket.clone(), (now + TICKET_LIFETIME, grant.into()));
        Ok(ticket)
    }

    /// `POST /api/owner/pair`: a code for another browser, replacing any before it. Returns it and when it expires.
    /// `shown_by`: the browser showing it.
    pub fn new_pairing_code(&self, shown_by: Session) -> Result<(String, i64), String> {
        let expires = (self.clock)() + PAIRING_LIFETIME;
        let code = pairing_code()?;
        let mut codes = self.codes();
        codes.pairing = Some((code.clone(), expires, shown_by));
        codes.pairing_wrong = 0;
        Ok((code, expires))
    }

    /// Signs out one browser, or every browser.
    pub fn sign_out(&self, token: Option<&str>) -> rusqlite::Result<()> {
        let db = self.db();
        match token {
            Some(token) => db.execute("DELETE FROM sessions WHERE token_sha256=?1", params![sha256_hex(token.as_bytes())])?,
            None => db.execute("DELETE FROM sessions", [])?,
        };
        Ok(())
    }

    /// Browsers signed in now.
    pub fn browsers(&self) -> i64 {
        self.db().query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap_or(0)
    }

    /// The code in the log now, as typed (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn log_code_for_test(&self) -> String {
        let code = self.codes().log.clone();
        format!("{}-{}", &code[..5], &code[5..])
    }

    #[cfg(test)]
    fn ticket_count(&self) -> usize {
        self.codes().tickets.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;

    fn owner(name: &str, now: Arc<AtomicI64>) -> (Owner, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("owner-{name}-{}.sqlite", std::process::id()));
        crate::db::remove(&path);
        (Owner::open(&path, Arc::new(move || now.load(Ordering::SeqCst)), |_| {}).unwrap(), path)
    }

    #[test]
    fn a_pairing_code_works_once_and_expires() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("pairing", now.clone());
        let (code, _) = owner.new_pairing_code(Session { grant: None }).unwrap();
        assert!(owner.session(&owner.code_sign_in(&format!(" {code} "), None).unwrap()).is_some());
        assert_eq!(owner.code_sign_in(&code, None), Err(Refused::Wrong), "used once");
        let (code, expires) = owner.new_pairing_code(Session { grant: None }).unwrap();
        now.store(expires, Ordering::SeqCst);
        assert_eq!(owner.code_sign_in(&code, None), Err(Refused::Wrong), "expired");
    }

    #[test]
    fn the_log_code_is_replaced_when_used_and_read_forgivingly() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("log", now);
        let code = owner.log_code_for_test();
        assert!(owner.code_sign_in(&code.to_lowercase().replace('-', " "), None).is_ok());
        assert_ne!(owner.log_code_for_test(), code);
        assert_eq!(owner.code_sign_in(&code, None), Err(Refused::Wrong));
        assert_eq!(normalize("ab-c d e"), "ABCDE");
    }

    #[test]
    fn one_log_code_signs_in_one_browser_even_at_once() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("race", now);
        let owner = Arc::new(owner);
        let code = owner.log_code_for_test();
        let tries: Vec<_> = (0..8)
            .map(|_| {
                let (owner, code) = (owner.clone(), code.clone());
                std::thread::spawn(move || owner.code_sign_in(&code, None).is_ok())
            })
            .collect();
        assert_eq!(tries.into_iter().map(|t| t.join().unwrap()).filter(|signed_in| *signed_in).count(), 1);
    }

    #[test]
    fn wrong_pairing_codes_rest_pairing_only() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("rest", now.clone());
        let (code, _) = owner.new_pairing_code(Session { grant: None }).unwrap();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..FAILURES_ALLOWED {
            assert_eq!(owner.code_sign_in(wrong, None), Err(Refused::Wrong));
        }
        assert_eq!(owner.code_sign_in(&code, None), Err(Refused::Resting(1000 + REST)));
        assert!(owner.code_sign_in(&owner.log_code_for_test(), None).is_ok(), "the log code isn't shut out by pairing guesses");
        now.store(1000 + REST, Ordering::SeqCst);
        assert!(owner.code_sign_in(&code, None).is_ok(), "one sender's guesses rest it, and don't drop the code");
        for _ in 0..FAILURES_ALLOWED {
            assert_eq!(owner.code_sign_in("WRONG-GUESS", None), Err(Refused::Wrong));
        }
        assert_eq!(owner.code_sign_in(&owner.log_code_for_test(), None), Err(Refused::Resting(1000 + 2 * REST)));
        assert_eq!(owner.code_sign_in("", None), Err(Refused::Resting(1000 + 2 * REST)));
    }

    #[test]
    fn an_apps_ticket_signs_in_once() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("ticket", now.clone());
        let ticket = owner.new_ticket("g").unwrap();
        let token = owner.ticket_sign_in(&ticket).unwrap().unwrap();
        assert_eq!(owner.session(&token), Some(Session { grant: Some("g".into()) }));
        assert!(owner.ticket_sign_in(&ticket).is_none(), "used once");
        let ticket = owner.new_ticket("g").unwrap();
        now.store(1000 + TICKET_LIFETIME, Ordering::SeqCst);
        assert!(owner.ticket_sign_in(&ticket).is_none(), "expired");
        assert!(owner.ticket_sign_in("").is_none());
        for _ in 0..TICKETS_KEPT * 2 {
            owner.new_ticket("g").unwrap();
        }
        assert_eq!(owner.ticket_count(), TICKETS_KEPT);
    }

    #[test]
    fn sessions_survive_a_restart_and_sign_out_ends_them() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, path) = owner("restart", now.clone());
        let first = owner.ticket_sign_in(&owner.new_ticket("g").unwrap()).unwrap().unwrap();
        let second = owner.ticket_sign_in(&owner.new_ticket("g").unwrap()).unwrap().unwrap();
        assert!(owner.session(&"0".repeat(64)).is_none());
        drop(owner);
        let reopened = Owner::open(&path, Arc::new(move || now.load(Ordering::SeqCst)), |_| {}).unwrap();
        assert!(reopened.session(&first).is_some() && reopened.session(&second).is_some());
        reopened.sign_out(Some(&first)).unwrap();
        assert!(reopened.session(&first).is_none() && reopened.session(&second).is_some(), "signing out one browser leaves the other");
        reopened.sign_out(None).unwrap();
        assert_eq!(reopened.browsers(), 0);
    }

    #[test]
    fn wrong_codes_rest_only_the_sender_that_guessed() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("senders", now.clone());
        let guesser: Option<IpAddr> = Some("192.0.2.66".parse().unwrap());
        let same_host: Option<IpAddr> = Some("::ffff:192.0.2.66".parse().unwrap());
        let owner_browser: Option<IpAddr> = Some("2001:db8:1:2::7".parse().unwrap());
        let lan_neighbour: Option<IpAddr> = Some("2001:db8:1:2::5".parse().unwrap());
        for _ in 0..FAILURES_ALLOWED {
            assert_eq!(owner.code_sign_in("WRONG-GUESS", guesser.map(Peer::Ip)), Err(Refused::Wrong));
        }
        assert_eq!(owner.code_sign_in(&owner.log_code_for_test(), guesser.map(Peer::Ip)), Err(Refused::Resting(1000 + REST)));
        assert_eq!(
            owner.code_sign_in(&owner.log_code_for_test(), same_host.map(Peer::Ip)),
            Err(Refused::Resting(1000 + REST)),
            "IPv4 written as IPv6 is the same address"
        );
        for _ in 0..FAILURES_ALLOWED {
            assert_eq!(owner.code_sign_in("WRONG-GUESS", lan_neighbour.map(Peer::Ip)), Err(Refused::Wrong));
        }
        assert!(
            owner.code_sign_in(&owner.log_code_for_test(), owner_browser.map(Peer::Ip)).is_ok(),
            "someone else's guesses don't shut the owner out"
        );
    }

    #[test]
    fn a_pairing_code_is_dropped_after_guesses_from_many_senders() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("many", now.clone());
        let (code, _) = owner.new_pairing_code(Session { grant: None }).unwrap();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for n in 0..PAIRING_GUESSES {
            let sender: Option<IpAddr> = Some(IpAddr::from([198, 51, 100, n as u8]));
            assert_eq!(owner.code_sign_in(wrong, sender.map(Peer::Ip)), Err(Refused::Wrong));
        }
        assert_eq!(owner.code_sign_in(&code, Some(Peer::Ip(IpAddr::from([192, 0, 2, 7])))), Err(Refused::Wrong), "dropped");
        let (code, _) = owner.new_pairing_code(Session { grant: None }).unwrap();
        assert!(owner.code_sign_in(&code, Some(Peer::Ip(IpAddr::from([198, 51, 100, 1])))).is_ok(), "a new code starts the count again");
    }

    #[test]
    fn senders_kept_are_bounded() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("bounded", now.clone());
        for n in 0..(SENDERS_KEPT as u32 + 50) {
            let sender: Option<IpAddr> = Some(IpAddr::from(n.to_be_bytes()));
            let _ = owner.code_sign_in("WRONG-GUESS", sender.map(Peer::Ip));
        }
        assert!(owner.codes().log_guesses.0.len() <= SENDERS_KEPT);
    }

    #[test]
    fn a_resting_address_outlasts_a_flood_of_new_ones() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("flood", now.clone());
        let guesser: Option<IpAddr> = Some(IpAddr::from([203, 0, 113, 9]));
        for _ in 0..FAILURES_ALLOWED {
            let _ = owner.code_sign_in("WRONG-GUESS", guesser.map(Peer::Ip));
        }
        for n in 0..(SENDERS_KEPT as u32 * 2) {
            now.store(1001 + i64::from(n % 50), Ordering::SeqCst);
            let _ = owner.code_sign_in("WRONG-GUESS", Some(Peer::Ip(IpAddr::from((10u32 << 24 | n).to_be_bytes()))));
        }
        assert!(
            matches!(owner.code_sign_in(&owner.log_code_for_test(), guesser.map(Peer::Ip)), Err(Refused::Resting(_))),
            "flooding doesn't end a rest"
        );
    }
}
