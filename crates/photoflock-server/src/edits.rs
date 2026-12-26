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
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

/// How long a removed device's emptied list stays, for Macs that were away to see it withdrawn.
const EMPTIED_KEPT: i64 = 30 * 24 * 60 * 60;
/// How often the lists are looked over for ones to delete, with no device removed meanwhile.
const LOOKED_OVER: i64 = 24 * 60 * 60;

pub struct Edits {
    helper: String,
    library: Arc<Library>,
    access: Arc<Access>,
    clock: Clock,
    /// Held while a list is read and written, so two requests, or one and its device's removal, never cross.
    writing: Mutex<()>,
    /// What `retire` last went through: the devices removed, and the library, then; and when.
    retired: Mutex<Option<(u64, u64)>>,
    retired_at: AtomicI64,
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
        Edits { helper: helper.into(), library, access, clock, writing: Mutex::new(()), retired: Mutex::new(None), retired_at: AtomicI64::new(0) }
    }

    fn filed(store: &dyn Store, device: &str) -> flock_store::Result<Filed> {
        let Some(data) = store.data(&edits_path(device))? else { return Ok(Filed::Nothing) };
        Ok(Envelope::decode(&data).map_or(Filed::Damaged, Filed::List))
    }

    /// Files a device's whole list in place of the one before. Only when it was made knowing that one (`base`, its
    /// revision): a request that was delayed, or sent twice, then never brings back what was withdrawn since. Otherwise
    /// it's answered with the revision there is, for the device to send its list again.
    pub fn file(&self, known: &Known, request: &EditsRequest) -> Result<EditsFiled, ApiError> {
        let refused = |message: &str| ApiError::new(ErrorCode::BadRequest, message);
        let store = self.library.pinned().ok_or_else(|| ApiError::new(ErrorCode::Busy, "the library isn't connected"))?;
        let store = store.as_ref();
        let _writing = crate::db::lock(&self.writing);
        // As it stands now: it may have been removed, or switched off, while this waited.
        match &known.grant {
            Some(grant) if self.access.holds(grant) => {}
            _ => return Err(ApiError::new(ErrorCode::NotApproved, "this device isn't allowed to make changes: allow it first")),
        }
        if !self.access.may_edit(&known.device) {
            return Err(ApiError::new(ErrorCode::EditsOff, "changes from this device are switched off on the server"));
        }
        let library = flock_store::devices::library_file(store).map_err(unavailable)?;
        let library = library.ok_or_else(|| ApiError::new(ErrorCode::Busy, "the library has no library.json"))?;
        if phone_edits::is_newer(&library) {
            return Err(refused("a newer PhotoFlock wrote this library: update the server"));
        }
        if flock_format::library::library_id(&library) != Some(request.library.as_str()) {
            return Err(ApiError::new(ErrorCode::NotFound, "the server writes to another library than the one these changes are for"));
        }
        let filed = match Self::filed(store, &known.device).map_err(unavailable)? {
            Filed::List(list) if phone_edits::is_newer(&list) => return Err(refused("a newer server wrote this device's list: update this one")),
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
    /// for once a day; one that fails is tried again at the next call. Returns how many lists it changed.
    pub fn retire(&self) -> Result<usize, String> {
        let now = (self.clock)();
        let at = (self.access.removals(), self.library.generation());
        let done = *crate::db::lock(&self.retired) == Some(at) && now - self.retired_at.load(Ordering::SeqCst) < LOOKED_OVER;
        let Some(store) = self.library.pinned().filter(|_| !done) else { return Ok(0) };
        let store = store.as_ref();
        let mut changed = 0;
        for name in store.names(EDITS_FOLDER).map_err(|e| e.to_string())? {
            let Some(device) = name.strip_suffix(".json").filter(|id| phone_edits::is_edits_device(id)) else { continue };
            if !self.access.is_removed(device).map_err(|e| e.to_string())? {
                continue;
            }
            let _writing = crate::db::lock(&self.writing);
            // Allowed again while this waited.
            if !self.access.is_removed(device).map_err(|e| e.to_string())? {
                continue;
            }
            let Filed::List(list) = Self::filed(store, device).map_err(|e| e.to_string())? else { continue };
            if list.id != device || list.modified_by != self.helper || phone_edits::is_newer(&list) {
                continue;
            }
            if list.value.get("changes").and_then(Json::as_array).is_none_or(|changes| !changes.is_empty()) {
                let name = list.value.get("name").and_then(Json::as_str).unwrap_or("");
                let emptied = edits_envelope(device, name, Vec::new(), Some(&list), now, &self.helper);
                store.write(&edits_path(device), &emptied.encode()).map_err(|e| e.to_string())?;
            } else if now - list.modified_at >= EMPTIED_KEPT {
                store.remove(&edits_path(device)).map_err(|e| e.to_string())?;
            } else {
                continue;
            }
            changed += 1;
        }
        self.retired_at.store(now, Ordering::SeqCst);
        *crate::db::lock(&self.retired) = Some(at);
        Ok(changed)
    }
}
