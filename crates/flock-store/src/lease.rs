//! A writer lease: a file only one device's live lease may hold, taken by creating it where no file
//! is, kept by a heartbeat, given back by removing it. Storage that keeps lease files (`Store::keeps_lease_files`) has an
//! abandoned or ended lease replaced in one step instead, and a lease given back by marking it ended.

use crate::store::{keyed_lock, Store};
use crate::Result;
use flock_format::envelope::Envelope;
use flock_format::lease::{Lease, Timing};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub struct LeaseFile<'a> {
    pub store: &'a dyn Store,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Taking {
    Taken,
    /// Another device's lease is live (nil when one was there but couldn't be read after the race was lost).
    Held(Option<Lease>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Renewal {
    Renewed,
    /// The file is no longer this lease: another device took it over, or it was removed.
    Lost(Option<Lease>),
    /// The file couldn't be read now; try again next heartbeat.
    Unknown,
}

impl<'a> LeaseFile<'a> {
    pub fn new(store: &'a dyn Store, path: &str) -> Self {
        LeaseFile { store, path: path.to_string() }
    }

    fn read(&self) -> Result<Option<(Vec<u8>, Option<Envelope>)>> {
        Ok(self.store.data(&self.path)?.map(|data| {
            let envelope = Envelope::decode(&data).ok();
            (data, envelope)
        }))
    }

    fn lease(envelope: Option<&Envelope>) -> Option<Lease> {
        envelope.and_then(Lease::from_envelope)
    }

    /// Serializes this process's changes to the file, as the Mac does.
    fn locked<T>(&self, body: impl FnOnce() -> T) -> T {
        let lock = keyed_lock(std::path::PathBuf::from(format!("lease:{}", self.path)));
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        body()
    }

    /// Takes the lease for `lease.device` unless another device's is live at `lease.started_at`. Created only where no
    /// file is; a stale lease (or this device's own, or an unreadable one) is moved aside first, and if what was moved
    /// isn't the file read, another device replaced it meanwhile: it goes back and the lease is read again. Read back
    /// at the end, so on a synced folder a lease another device took there wins. `before_create` runs between reading
    /// and creating (tests race there).
    pub fn take(&self, lease: &Lease, mut before_create: impl FnMut()) -> Result<Taking> {
        let now = lease.started_at;
        let blocking = |envelope: Option<&Envelope>| Self::lease(envelope).filter(|other| other.device != lease.device && other.is_live(now));
        let envelope = lease.envelope(1, now).encode();
        let mut taken = false;
        for _ in 0..3 {
            let existing = self.read()?;
            if let Some(held) = blocking(existing.as_ref().and_then(|e| e.1.as_ref())) {
                return Ok(Taking::Held(Some(held)));
            }
            before_create();
            taken = self.locked(|| -> Result<bool> {
                if let Some((data, _)) = existing.as_ref().filter(|_| self.store.keeps_lease_files()) {
                    // Only over the bytes just read: false when another device replaced or removed them meanwhile.
                    return self.store.replace_if(&self.path, data, Some(&envelope));
                }
                if let Some((data, _)) = &existing {
                    if let Some(retired) = self.store.retire(&self.path)? {
                        if &retired != data {
                            let _ = self.store.create_exclusively(&self.path, &retired);
                            return Ok(false);
                        }
                    }
                }
                self.store.create_exclusively(&self.path, &envelope)
            })?;
            if taken {
                break;
            }
        }
        let now_there = self.read().ok().flatten();
        let held = blocking(now_there.as_ref().and_then(|e| e.1.as_ref()));
        if !taken || held.is_some() {
            return Ok(Taking::Held(held));
        }
        Ok(Taking::Taken)
    }

    /// Writes a fresh heartbeat at `now` while the file is still the lease `device` took at `started_at`.
    pub fn renew(&self, device: &str, started_at: i64, now: i64) -> Renewal {
        self.locked(|| {
            let Ok(read) = self.read() else { return Renewal::Unknown };
            let Some((data, envelope)) = read else { return Renewal::Lost(None) };
            // A file that's there but doesn't decode may be mid-sync: unknown, not lost, as the Mac treats it.
            let Some(envelope) = envelope else { return Renewal::Unknown };
            let current = Self::lease(Some(&envelope));
            let Some(mut lease) = current.clone().filter(|l| l.device == device && l.started_at == started_at && !l.is_ended()) else {
                return Renewal::Lost(current);
            };
            lease.heartbeat_at = now;
            let revision = envelope.revision + 1;
            // Only over the lease just read: another device that took the file meanwhile keeps its lease.
            match self.store.replace_if(&self.path, &data, Some(&lease.envelope(revision, now).encode())) {
                Ok(true) => Renewal::Renewed,
                Ok(false) => Renewal::Lost(self.read().ok().flatten().and_then(|(_, e)| Self::lease(e.as_ref()))),
                Err(_) => Renewal::Unknown,
            }
        })
    }

    /// Removes the file, or marks the lease ended where lease files stay, if it's still the lease `device` took at
    /// `started_at`.
    pub fn release(&self, device: &str, started_at: i64, now: i64) {
        self.locked(|| {
            let Ok(Some((data, envelope))) = self.read() else { return };
            let Some(envelope) = envelope else { return };
            let Some(lease) = Self::lease(Some(&envelope)).filter(|l| l.device == device && l.started_at == started_at && !l.is_ended()) else {
                return;
            };
            let ended = self.store.keeps_lease_files().then(|| lease.ended().envelope(envelope.revision + 1, now).encode());
            // Only the lease just read: one another device took meanwhile stays.
            let _ = self.store.replace_if(&self.path, &data, ended.as_deref());
        })
    }

    /// The live lease in the file, if any.
    pub fn current(&self, now: i64) -> Option<Lease> {
        let read = self.read().ok().flatten()?;
        Self::lease(read.1.as_ref()).filter(|l| l.is_live(now))
    }
}

/// A clock the holder reads for every heartbeat, so a lease is never written with a time taken before a long pass.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// A lease this process holds: heartbeats on a thread of its own every `Timing::heartbeat` seconds for
/// as long as it lives, `confirm`ed just before each write, and given back when dropped, on every path.
pub struct LeaseHolder {
    store: Arc<dyn Store>,
    path: String,
    lease: Lease,
    clock: Clock,
    lost: Arc<AtomicBool>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    heartbeat: Option<std::thread::JoinHandle<()>>,
}

/// What `LeaseHolder::hold` found.
pub enum Holding {
    Taken(LeaseHolder),
    Held(Option<Lease>),
}

impl LeaseHolder {
    /// Takes the lease at `path` for `device`, at the clock's time now, unless another device's is live; heartbeats
    /// and goes stale by `timing`.
    pub fn hold(
        store: Arc<dyn Store>,
        path: &str,
        device: &str,
        device_name: &str,
        operation: &str,
        timing: Timing,
        clock: Clock,
    ) -> Result<Holding> {
        let now = clock();
        let lease = Lease {
            device: device.into(),
            device_name: device_name.into(),
            operation: operation.into(),
            started_at: now,
            heartbeat_at: now,
            stale_after: timing.stale_after,
        };
        if let Taking::Held(other) = LeaseFile::new(store.as_ref(), path).take(&lease, || {})? {
            return Ok(Holding::Held(other));
        }
        let lost = Arc::new(AtomicBool::new(false));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let heartbeat = {
            let (store, path, lease, clock, lost, stop) = (store.clone(), path.to_string(), lease.clone(), clock.clone(), lost.clone(), stop.clone());
            std::thread::spawn(move || {
                let (stopped, wake) = &*stop;
                let mut stopped = stopped.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    stopped = wake.wait_timeout(stopped, Duration::from_secs(timing.heartbeat.max(1) as u64)).unwrap_or_else(|e| e.into_inner()).0;
                    if *stopped {
                        return;
                    }
                    if let Renewal::Lost(_) = LeaseFile::new(store.as_ref(), &path).renew(&lease.device, lease.started_at, clock()) {
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            })
        };
        Ok(Holding::Taken(LeaseHolder { store, path: path.into(), lease, clock, lost, stop, heartbeat: Some(heartbeat) }))
    }

    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    /// Writes a heartbeat now and says whether it was written: called just before writing, so a lease another device
    /// took over (or one that can't be read now) never lets two devices write.
    pub fn confirm(&self) -> bool {
        if self.lost.load(Ordering::SeqCst) {
            return false;
        }
        let renewal = LeaseFile::new(self.store.as_ref(), &self.path).renew(&self.lease.device, self.lease.started_at, (self.clock)());
        if let Renewal::Lost(_) = renewal {
            self.lost.store(true, Ordering::SeqCst);
        }
        renewal == Renewal::Renewed
    }
}

impl Drop for LeaseHolder {
    fn drop(&mut self) {
        let (stopped, wake) = &*self.stop;
        *stopped.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
        LeaseFile::new(self.store.as_ref(), &self.path).release(&self.lease.device, self.lease.started_at, (self.clock)());
    }
}
