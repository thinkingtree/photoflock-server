//! The lists of changes made on phones: the one thing a device can have written into the library, and only this file of
//! its own (`edits/<device-id>.json`, `flock_format::phone_edits`). The server checks a list's form, files it under the
//! device its token belongs to and does nothing else with it: the Macs decide what becomes of each change.

use crate::access::{Access, Known};
use crate::library::Library;
use flock_format::envelope::Envelope;
use flock_format::json::Json;
use flock_format::phone_edits::{self, checked_changes, edits_envelope, edits_path, EDITS_FOLDER, LONGEST_FILE};
use flock_protocol::{ApiError, EditsFiled, EditsRequest, ErrorCode};
use flock_store::{Clock, Store, StoreError};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError, RwLock, TryLockError};

/// The newest `version` of `library.json`'s value this reads.
const LIBRARY_VERSION: i64 = 1;
/// How long a removed device's emptied list stays, for Macs that were away to see it withdrawn.
const EMPTIED_KEPT: i64 = 30 * 24 * 60 * 60;
/// How often the lists are looked over for ones to delete, with no device removed meanwhile.
const LOOKED_OVER: i64 = 24 * 60 * 60;
/// How soon they are again when one of them, or the library, couldn't be read or written.
const FAILED_AGAIN: i64 = 10 * 60;

pub struct Edits {
    helper: String,
    library: Arc<Library>,
    access: Arc<Access>,
    clock: Clock,
    /// Read while a device's list is filed, written while removed devices' are withdrawn: a removal is seen by one or the
    /// other.
    withdrawing: RwLock<()>,
    /// The devices whose lists are being filed: one request at a time for each.
    filing: Mutex<HashSet<String>>,
    /// Held while a list is parsed, which takes many times its length: one at a time.
    parsing: Mutex<()>,
    /// What `retire` last went through: the devices removed, and the library, then; and when to go through it all again.
    retired: Mutex<Option<(u64, u64, i64)>>,
}

/// A device's turn to file, given back when dropped.
struct Turn<'a> {
    edits: &'a Edits,
    device: String,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        crate::db::lock(&self.edits.filing).remove(&self.device);
    }
}

/// What's at a device's path.
enum Filed {
    Nothing,
    /// Not a list, or not whole: the next one filed replaces it.
    Damaged,
    List(Envelope),
}

fn unavailable(e: StoreError) -> ApiError {
    ApiError::new(ErrorCode::Busy, format!("the library: {e}"))
}

impl Edits {
    pub fn new(helper: &str, library: Arc<Library>, access: Arc<Access>, clock: Clock) -> Edits {
        Edits {
            helper: helper.into(),
            library,
            access,
            clock,
            withdrawing: RwLock::default(),
            filing: Mutex::default(),
            parsing: Mutex::default(),
            retired: Mutex::default(),
        }
    }

    /// Whether a device may have its changes filed, as it stands now.
    pub fn permits(&self, known: &Known) -> Result<(), ApiError> {
        if !known.grant.as_deref().is_some_and(|grant| self.access.holds(grant)) {
            return Err(ApiError::new(ErrorCode::NotApproved, "this device isn't allowed to make changes: allow it first"));
        }
        if !self.access.may_edit(&known.device) {
            return Err(ApiError::new(ErrorCode::EditsOff, "changes from this device are switched off on the server"));
        }
        Ok(())
    }

    /// Nil while another request files a list for the device, or for one whose ID differs in letter case alone.
    fn turn(&self, device: &str) -> Option<Turn<'_>> {
        let device = device.to_ascii_lowercase();
        crate::db::lock(&self.filing).insert(device.clone()).then(|| Turn { edits: self, device })
    }

    fn filed(store: &dyn Store, device: &str) -> flock_store::Result<Filed> {
        let Some(data) = store.data(&edits_path(device))? else { return Ok(Filed::Nothing) };
        Ok(Envelope::decode(&data).map_or(Filed::Damaged, Filed::List))
    }

    /// Files a device's whole list in place of the one before. Only when it was made knowing that one (`base`, its
    /// revision): a request that was delayed, or sent twice, then never brings back what was withdrawn since. Otherwise
    /// it's answered with the revision there is, for the device to send its list again.
    pub fn file(&self, known: &Known, body: &[u8]) -> Result<EditsFiled, ApiError> {
        let refused = |message: &str| ApiError::new(ErrorCode::BadRequest, message);
        let request = {
            let _parsing = crate::db::lock(&self.parsing);
            EditsRequest::decode(body).map_err(|e| refused(&e.to_string()))?
        };
        let store = self.library.pinned().ok_or_else(|| ApiError::new(ErrorCode::Busy, "the library isn't connected"))?;
        let store = store.as_ref();
        let _turn = self.turn(&known.device).ok_or_else(|| ApiError::new(ErrorCode::Busy, "a list from this device is being filed already"))?;
        let _filing = self.withdrawing.read().unwrap_or_else(PoisonError::into_inner);
        self.permits(known)?;
        let library = flock_store::devices::library_file(store).map_err(unavailable)?;
        let library = library.ok_or_else(|| ApiError::new(ErrorCode::Busy, "the library has no library.json"))?;
        if library.is_newer_than(LIBRARY_VERSION) {
            return Err(refused("a newer PhotoFlock wrote this library: update the server"));
        }
        if flock_format::library::library_id(&library) != Some(request.library.as_str()) {
            return Err(ApiError::new(ErrorCode::NotFound, "the server writes to another library than the one these changes are for"));
        }
        let filed = match Self::filed(store, &known.device).map_err(unavailable)? {
            Filed::List(list) if list.is_newer_than(phone_edits::VERSION) => {
                return Err(refused("a newer server wrote this device's list: update this one"))
            }
            Filed::List(list) if list.id == known.device => Some(list),
            // A disk that ignores letter case opened another device's list.
            Filed::List(list) if list.id.eq_ignore_ascii_case(&known.device) => {
                return Err(refused("another device's ID differs only in letter case"))
            }
            Filed::List(_) | Filed::Damaged => None,
            Filed::Nothing => {
                let names = store.names(EDITS_FOLDER).map_err(unavailable)?;
                let own = format!("{}.json", known.device);
                if names.iter().any(|name| *name != own && name.eq_ignore_ascii_case(&own)) {
                    return Err(refused("another device's ID differs only in letter case"));
                }
                None
            }
        };
        let now = (self.clock)();
        let changes = checked_changes(&request.changes, filed.as_ref(), now).map_err(|e| refused(&e))?;
        let answer = |filed: bool, revision: i64, changes: &[Json]| EditsFiled::new(filed, revision, &request.changes, changes);
        let revision = filed.as_ref().map_or(0, |f| f.revision);
        let list = edits_envelope(&known.device, &known.name, changes, filed.as_ref(), now, &self.helper);
        let changes = list.value.get("changes").and_then(Json::as_array).map(Vec::as_slice).unwrap_or_default();
        // The same list again: its answer was lost, say.
        if filed.as_ref().is_some_and(|f| f.value == list.value) {
            return Ok(answer(true, revision, changes));
        }
        if request.base != revision {
            return Ok(answer(false, revision, &[]));
        }
        let data = list.encode();
        if data.len() > LONGEST_FILE {
            return Err(refused("the list is too long"));
        }
        store.write(&edits_path(&known.device), &data).map_err(unavailable)?;
        Ok(answer(true, list.revision, changes))
    }

    /// Withdraws what removed devices still ask for: their lists are emptied, and deleted a month later. Only lists this
    /// server wrote, of devices someone removed on it. Does nothing when no device was removed since the last time, but
    /// for once a day; one that fails keeps no other from it, and is tried again in a while. While a list is being
    /// filed this leaves it all for the next call. Returns how many lists it changed.
    pub fn retire(&self) -> Result<usize, String> {
        let now = (self.clock)();
        let (removals, library) = (self.access.removals(), self.library.generation());
        let done = crate::db::lock(&self.retired).is_some_and(|(r, l, again)| (r, l) == (removals, library) && now < again);
        let Some(store) = self.library.pinned().filter(|_| !done) else { return Ok(0) };
        let _withdrawing = match self.withdrawing.try_write() {
            Ok(held) => held,
            Err(TryLockError::Poisoned(held)) => held.into_inner(),
            Err(TryLockError::WouldBlock) => return Ok(0),
        };
        let done = |after: i64| *crate::db::lock(&self.retired) = Some((removals, library, now + after));
        done(FAILED_AGAIN);
        let (mut changed, mut failed) = (0, None);
        for name in store.names(EDITS_FOLDER).map_err(|e| e.to_string())? {
            match name.strip_suffix(".json").filter(|id| phone_edits::is_edits_device(id)).map(|device| self.withdraw(store.as_ref(), device, now)) {
                Some(Ok(true)) => changed += 1,
                Some(Err(e)) => failed = failed.or(Some(format!("{name}: {e}"))),
                Some(Ok(false)) | None => {}
            }
        }
        if let Some(failed) = failed {
            return Err(failed);
        }
        done(LOOKED_OVER);
        Ok(changed)
    }

    /// Takes a removed device's list one step further, if there's one to take.
    fn withdraw(&self, store: &dyn Store, device: &str, now: i64) -> Result<bool, String> {
        if !self.access.is_removed(device).map_err(|e| e.to_string())? {
            return Ok(false);
        }
        let Filed::List(list) = Self::filed(store, device).map_err(|e| e.to_string())? else { return Ok(false) };
        if list.id != device || list.modified_by != self.helper || list.is_newer_than(phone_edits::VERSION) {
            return Ok(false);
        }
        if list.value.get("changes").and_then(Json::as_array).is_none_or(|changes| !changes.is_empty()) {
            let name = list.value.get("name").and_then(Json::as_str).unwrap_or("");
            let emptied = edits_envelope(device, name, Vec::new(), Some(&list), now, &self.helper);
            store.write(&edits_path(device), &emptied.encode()).map_err(|e| e.to_string())?;
        } else if now - list.modified_at >= EMPTIED_KEPT {
            store.remove(&edits_path(device)).map_err(|e| e.to_string())?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }
}
