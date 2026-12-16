//! Who may manage the helper from its status page: the owner's signed-in browsers.
//!
//! Owning the helper means being able to read its library or its log, never just being on the LAN. A browser signs in
//! with one of:
//! - a **ticket** an app already connected to the helper asks for (`POST /v1/console`): the app opens the page with it,
//!   so the person types nothing. An app that holds a token has proved it can read the library;
//! - the **log code**, written to the helper's log when it starts and again each time it's used: how the first browser
//!   signs in before any app can connect (a Dropbox library has none until Dropbox is connected on this page), and
//!   the way back in when nothing else is at hand. Reading the container's log takes the NAS's administrator;
//! - a **pairing code**, six digits a signed-in browser shows, good once for a few minutes.
//!
//! Each signed-in browser holds a session token, which the page keeps in its own storage (scoped to this port, unlike
//! a cookie, which every service on the NAS's address would be sent) and sends as a bearer token. The helper keeps
//! only its SHA-256, in `/data/owner.sqlite`, so a copy of the file signs no one in. Codes and tickets live only in
//! memory. Wrong codes are counted for each sender (an IPv4 address, an IPv6 /64) and each kind apart: after a few,
//! that kind rests for a minute for that sender only, so no one on the network can shut the owner out by guessing, and
//! guessing pairing codes never shuts out the log code. A pairing code is also dropped after a few dozen wrong guesses
//! from everyone together, which bounds the odds of guessing six digits from many addresses.

use flock_format::hashes::sha256_hex;
use flock_store::Clock;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;

const SCHEMA_VERSION: i64 = 2;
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
/// Senders whose wrong guesses are kept, for each kind; past it, those not resting that guessed longest ago go.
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

/// One sender's wrong guesses at one kind of code.
#[derive(Default)]
struct Guess {
    failures: u32,
    resting_until: i64,
    last: i64,
}

/// Wrong guesses at one kind of code, by sender (`http::sender`; None: a sender not known).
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
            self.0.retain(|_, g| g.resting_until > now);
            while self.0.len() >= SENDERS_KEPT {
                let Some(oldest) = self.0.iter().min_by_key(|(_, g)| g.last).map(|(s, _)| *s) else { break };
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

#[derive(Default)]
struct Codes {
    /// The code in the log (as `normalize` reads it), until it's used or the helper restarts.
    log: String,
    /// The pairing code a signed-in browser showed, and when it expires.
    pairing: Option<(String, i64)>,
    /// Wrong guesses at the current pairing code, from everyone.
    pairing_wrong: u32,
    /// Outstanding tickets and when each expires.
    tickets: HashMap<String, i64>,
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
            "CREATE TABLE IF NOT EXISTS sessions(token_sha256 TEXT PRIMARY KEY, created_at INTEGER NOT NULL, seen_at INTEGER NOT NULL);",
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
    fn sign_in(&self) -> Result<String, String> {
        let token = crate::random_hex(32)?;
        let now = (self.clock)();
        let db = self.db();
        let failed = |e: rusqlite::Error| format!("owner: {e}");
        db.execute("INSERT INTO sessions(token_sha256, created_at, seen_at) VALUES(?1, ?2, ?2)", params![sha256_hex(token.as_bytes()), now])
            .map_err(failed)?;
        db.execute(
            "DELETE FROM sessions WHERE token_sha256 NOT IN (SELECT token_sha256 FROM sessions ORDER BY seen_at DESC, created_at DESC LIMIT ?1)",
            params![SESSIONS_KEPT],
        )
        .map_err(failed)?;
        Ok(token)
    }

    /// Whether `token` (what a browser sent) is a signed-in session; notes its use.
    pub fn session(&self, token: &str) -> bool {
        if token.len() != 64 {
            return false;
        }
        let hash = sha256_hex(token.as_bytes());
        let db = self.db();
        let Some(seen_at) =
            db.query_row("SELECT seen_at FROM sessions WHERE token_sha256=?1", params![hash], |r| r.get::<_, i64>(0)).optional().ok().flatten()
        else {
            return false;
        };
        let now = (self.clock)();
        if now - seen_at >= SEEN_EVERY {
            let _ = db.execute("UPDATE sessions SET seen_at=?2 WHERE token_sha256=?1", params![hash, now]);
        }
        true
    }

    /// `POST /api/owner/code`: a browser at `from` signs in with the log code or a pairing code (six digits, which no
    /// log code is), each counted apart, for each sender.
    pub fn code_sign_in(&self, code: &str, from: Option<IpAddr>) -> Result<String, Refused> {
        let now = (self.clock)();
        let sender = from.map(crate::http::sender);
        let given = normalize(code);
        let is_pairing = given.len() == PAIRING_DIGITS && given.bytes().all(|b| b.is_ascii_digit());
        // Each code is used up (the log's replaced) under the lock, so two browsers can't both sign in with one.
        let replacement = {
            let mut codes = self.codes();
            let codes = &mut *codes;
            let guesses = if is_pairing { &mut codes.pairing_guesses } else { &mut codes.log_guesses };
            if let Some(until) = guesses.resting(sender, now) {
                return Err(Refused::Resting(until));
            }
            let matches = if is_pairing {
                codes.pairing.as_ref().is_some_and(|(code, expires)| *expires > now && flock_protocol::hmac::same(code.as_bytes(), given.as_bytes()))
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
                codes.pairing = None;
                None
            } else {
                let next = log_code().map_err(Refused::Failed)?;
                codes.log = normalize(&next);
                Some(next)
            }
        };
        if let Some(next) = replacement {
            self.announce(&next);
        }
        self.sign_in().map_err(Refused::Failed)
    }

    /// `POST /api/owner/ticket`: a browser an app opened signs in with the app's ticket. None when it isn't a current
    /// one.
    pub fn ticket_sign_in(&self, ticket: &str) -> Option<Result<String, String>> {
        let now = (self.clock)();
        let valid = self.codes().tickets.remove(ticket).is_some_and(|expires| expires > now);
        valid.then(|| self.sign_in())
    }

    /// `POST /v1/console`: a ticket for an app to open the page with.
    pub fn new_ticket(&self) -> Result<String, String> {
        let now = (self.clock)();
        let ticket = crate::random_hex(32)?;
        let mut codes = self.codes();
        codes.tickets.retain(|_, expires| *expires > now);
        while codes.tickets.len() >= TICKETS_KEPT {
            let Some(oldest) = codes.tickets.iter().min_by_key(|(_, expires)| **expires).map(|(t, _)| t.clone()) else { break };
            codes.tickets.remove(&oldest);
        }
        codes.tickets.insert(ticket.clone(), now + TICKET_LIFETIME);
        Ok(ticket)
    }

    /// `POST /api/owner/pair`: a code for another browser, replacing any before it. Returns it and when it expires.
    pub fn new_pairing_code(&self) -> Result<(String, i64), String> {
        let expires = (self.clock)() + PAIRING_LIFETIME;
        let code = pairing_code()?;
        let mut codes = self.codes();
        codes.pairing = Some((code.clone(), expires));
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
        let (code, _) = owner.new_pairing_code().unwrap();
        assert!(owner.session(&owner.code_sign_in(&format!(" {code} "), None).unwrap()));
        assert_eq!(owner.code_sign_in(&code, None), Err(Refused::Wrong), "used once");
        let (code, expires) = owner.new_pairing_code().unwrap();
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
        let (code, _) = owner.new_pairing_code().unwrap();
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
        let ticket = owner.new_ticket().unwrap();
        let token = owner.ticket_sign_in(&ticket).unwrap().unwrap();
        assert!(owner.session(&token));
        assert!(owner.ticket_sign_in(&ticket).is_none(), "used once");
        let ticket = owner.new_ticket().unwrap();
        now.store(1000 + TICKET_LIFETIME, Ordering::SeqCst);
        assert!(owner.ticket_sign_in(&ticket).is_none(), "expired");
        assert!(owner.ticket_sign_in("").is_none());
        for _ in 0..TICKETS_KEPT * 2 {
            owner.new_ticket().unwrap();
        }
        assert_eq!(owner.ticket_count(), TICKETS_KEPT);
    }

    #[test]
    fn sessions_survive_a_restart_and_sign_out_ends_them() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, path) = owner("restart", now.clone());
        let first = owner.ticket_sign_in(&owner.new_ticket().unwrap()).unwrap().unwrap();
        let second = owner.ticket_sign_in(&owner.new_ticket().unwrap()).unwrap().unwrap();
        assert!(!owner.session(&"0".repeat(64)));
        drop(owner);
        let reopened = Owner::open(&path, Arc::new(move || now.load(Ordering::SeqCst)), |_| {}).unwrap();
        assert!(reopened.session(&first) && reopened.session(&second));
        reopened.sign_out(Some(&first)).unwrap();
        assert!(!reopened.session(&first) && reopened.session(&second), "signing out one browser leaves the other");
        reopened.sign_out(None).unwrap();
        assert_eq!(reopened.browsers(), 0);
    }

    #[test]
    fn wrong_codes_rest_only_the_sender_that_guessed() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("senders", now.clone());
        let guesser: Option<IpAddr> = Some("2001:db8:1:2::5".parse().unwrap());
        let same_host: Option<IpAddr> = Some("2001:db8:1:2:ffff::9".parse().unwrap());
        let owner_browser: Option<IpAddr> = Some("192.0.2.7".parse().unwrap());
        for _ in 0..FAILURES_ALLOWED {
            assert_eq!(owner.code_sign_in("WRONG-GUESS", guesser), Err(Refused::Wrong));
        }
        assert_eq!(owner.code_sign_in(&owner.log_code_for_test(), guesser), Err(Refused::Resting(1000 + REST)));
        assert_eq!(owner.code_sign_in(&owner.log_code_for_test(), same_host), Err(Refused::Resting(1000 + REST)), "one /64 is one sender");
        assert!(owner.code_sign_in(&owner.log_code_for_test(), owner_browser).is_ok(), "someone else's guesses don't shut the owner out");
    }

    #[test]
    fn a_pairing_code_is_dropped_after_guesses_from_many_senders() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("many", now.clone());
        let (code, _) = owner.new_pairing_code().unwrap();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for n in 0..PAIRING_GUESSES {
            let sender: Option<IpAddr> = Some(IpAddr::from([198, 51, 100, n as u8]));
            assert_eq!(owner.code_sign_in(wrong, sender), Err(Refused::Wrong));
        }
        assert_eq!(owner.code_sign_in(&code, Some(IpAddr::from([192, 0, 2, 7]))), Err(Refused::Wrong), "dropped");
        let (code, _) = owner.new_pairing_code().unwrap();
        assert!(owner.code_sign_in(&code, Some(IpAddr::from([198, 51, 100, 1]))).is_ok(), "a new code starts the count again");
    }

    #[test]
    fn senders_kept_are_bounded() {
        let now = Arc::new(AtomicI64::new(1000));
        let (owner, _) = owner("bounded", now.clone());
        for n in 0..(SENDERS_KEPT as u32 + 50) {
            let sender: Option<IpAddr> = Some(IpAddr::from(n.to_be_bytes()));
            let _ = owner.code_sign_in("WRONG-GUESS", sender);
        }
        assert!(owner.codes().log_guesses.0.len() <= SENDERS_KEPT);
    }
}
