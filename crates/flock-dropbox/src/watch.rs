//! Watching one Dropbox folder for changes until told to stop: a cursor for the folder as it is
//! (`list_folder/get_latest_cursor`), a long poll with it (`notify.dropboxapi.com`, no token) until Dropbox says
//! something changed, then what changed (`list_folder/continue`, which moves the cursor on).
//!
//! - Dropbox's `backoff` is waited out before the next poll, after an error too.
//! - A cursor Dropbox resets is taken afresh, and counts as a change: what changed meanwhile isn't known.
//! - A folder that's gone is looked for again after a minute.
//! - Other failures wait 5 seconds, then twice as long each time, up to 5 minutes.
//! - Changes only to hidden files ([`is_hidden`](flock_store::paths::is_hidden)) aren't reported.
//! - No two polls start less than a second apart, whatever the server answers, so the watch can't spin.

use crate::client::Client;
use crate::Error;
use flock_store::paths::is_hidden;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The first wait after a failure, doubled each time up to the longest.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_LONGEST: Duration = Duration::from_secs(300);
/// A folder Dropbox doesn't have is looked for again after this long.
const MISSING_WAIT: Duration = Duration::from_secs(60);
/// The shortest time between the starts of two polls.
const SHORTEST_POLL: Duration = Duration::from_secs(1);

/// What the watch tells its owner.
pub trait Watcher {
    /// Something other than hidden files changed in the folder (or Dropbox reset the cursor).
    fn changed(&self);
    /// What's wrong with the watch now (it keeps trying), or nil once it works again.
    fn problem(&self, problem: Option<String>);
}

/// Watches `folder` (its path from the account's top, `/Camera Uploads`) and what's under it, asking Dropbox to hold
/// each poll for `poll`, until `stop` is set. Calls are made with `client`; neither callback is called once `stop` is
/// set.
pub fn watch_folder(client: &Client, folder: &str, poll: Duration, stop: &AtomicBool, watcher: &dyn Watcher) {
    let stopped = || stop.load(Ordering::SeqCst);
    let changed = || {
        if !stopped() {
            watcher.changed();
        }
    };
    let problem = |problem: Option<String>| {
        if !stopped() {
            watcher.problem(problem);
        }
    };
    let mut cursor: Option<String> = None;
    let mut failures = 0u32;
    // How long Dropbox last asked to wait, kept for the error path.
    let mut backoff = Duration::ZERO;
    let fail = |failures: &mut u32, backoff: Duration, text: String| {
        *failures += 1;
        problem(Some(text));
        pause(stop, retry_wait(*failures).max(backoff));
    };
    while !stopped() {
        let Some(current) = cursor.clone() else {
            match client.latest_cursor(folder, true) {
                Ok(fresh) => {
                    cursor = Some(fresh);
                    failures = 0;
                    problem(None);
                }
                Err(Error::NotFound) => {
                    problem(Some("not in Dropbox".into()));
                    pause(stop, MISSING_WAIT);
                }
                Err(e) => fail(&mut failures, backoff, e.to_string()),
            }
            continue;
        };
        let asked = Instant::now();
        let answer = client.longpoll(&current, poll).and_then(|answer| {
            backoff = answer.backoff.unwrap_or_default();
            if !answer.changes || stopped() {
                return Ok(());
            }
            let (paths, next) = client.changes(&current)?;
            cursor = Some(next);
            let prefix = format!("{}/", folder.trim_end_matches('/').to_lowercase());
            if paths.iter().any(|path| !is_hidden(path.to_lowercase().strip_prefix(&prefix).unwrap_or(""))) {
                changed();
            }
            Ok(())
        });
        match answer {
            Ok(()) => {
                failures = 0;
                problem(None);
                pause(stop, backoff.max(SHORTEST_POLL.saturating_sub(asked.elapsed())));
            }
            // Changes may have been missed: the folder counts as changed, and is watched from a fresh cursor.
            Err(Error::Reset) => {
                cursor = None;
                changed();
                pause(stop, backoff.max(SHORTEST_POLL.saturating_sub(asked.elapsed())));
            }
            // Gone: looked for afresh, and counts as changed (its photos went with it).
            Err(Error::NotFound) => {
                cursor = None;
                changed();
            }
            Err(e) => fail(&mut failures, backoff, e.to_string()),
        }
    }
}

/// How long to wait after the `failures`th failure in a row: 5 seconds, then twice as long each time, up to 5 minutes.
pub fn retry_wait(failures: u32) -> Duration {
    RETRY_FIRST.saturating_mul(1u32 << failures.saturating_sub(1).min(16)).min(RETRY_LONGEST)
}

/// Sleeps for `wait`, or until `stop` is set.
pub fn pause(stop: &AtomicBool, wait: Duration) {
    let until = Instant::now() + wait;
    while !stop.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_wait_longer_each_time_up_to_five_minutes() {
        let waits: Vec<u64> = (1..=8).map(|n| retry_wait(n).as_secs()).collect();
        assert_eq!(waits, vec![5, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(retry_wait(1000).as_secs(), 300);
    }

    #[test]
    fn a_pause_ends_when_stopped() {
        let stop = AtomicBool::new(true);
        let started = Instant::now();
        pause(&stop, Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}
