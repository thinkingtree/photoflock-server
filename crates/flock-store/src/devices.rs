//! `devices/`: other devices' files (read), and the helper's own (written).

use crate::store::Store;
use crate::{Result, StoreError};
use flock_format::envelope::Envelope;
use flock_format::json::Json;
use flock_format::library::{self, device_path, helper_device_envelope, HelperKind, DEVICES_FOLDER, SEEN_INTERVAL};

/// Every readable device file but `except`'s, by device ID. A file that can't be read is skipped: a device file only
/// adds what the helper may follow, so missing one never makes it write anything more.
pub fn others(store: &dyn Store, except: &str) -> Result<Vec<Envelope>> {
    Ok(all(store)?.into_iter().filter(|envelope| envelope.id != except).collect())
}

/// Every device file in the library, read as the apps read them: one that can't be read, or isn't at its own ID's
/// name, is skipped.
pub fn all(store: &dyn Store) -> Result<Vec<Envelope>> {
    Ok(read(store)?.0)
}

/// `all`, and whether every one could be read: a file that couldn't be says nothing of what its device no longer has.
pub fn read(store: &dyn Store) -> Result<(Vec<Envelope>, bool)> {
    let (mut found, mut whole) = (Vec::new(), true);
    for name in store.names(DEVICES_FOLDER)? {
        let Some(id) = name.strip_suffix(".json") else { continue };
        if !library::is_valid_device_id(id) {
            continue;
        }
        let data = match store.data(&device_path(id)) {
            Ok(Some(data)) => data,
            Ok(None) => continue,
            Err(_) => {
                whole = false;
                continue;
            }
        };
        match Envelope::decode(&data) {
            // Only the file at its own name counts (a sync client's copy is the Mac's to sort out).
            Ok(envelope) if envelope.kind == library::DEVICE_KIND && envelope.id == id => found.push(envelope),
            Ok(_) => {}
            Err(_) => whole = false,
        }
    }
    Ok((found, whole))
}

/// What `record_self` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorded {
    Written,
    /// Current already: written less than `SEEN_INTERVAL` ago with the same name and version.
    Unchanged,
}

/// The library's `library.json`; None when it isn't there. An error when it can't be read.
pub fn library_file(store: &dyn Store) -> Result<Option<Envelope>> {
    match store.data(library::LIBRARY_PATH)? {
        None => Ok(None),
        Some(data) => Envelope::decode(&data).map(Some).map_err(|e| crate::StoreError::Format(library::LIBRARY_PATH.into(), e)),
    }
}

/// Writes the helper's own device file when it's missing, describes it differently, or was seen `SEEN_INTERVAL` ago.
/// Refuses to touch a file at its ID that isn't a helper's: an ID another device uses is never taken over.
pub fn record_self(
    store: &dyn Store,
    id: &str,
    name: &str,
    kind: HelperKind,
    version: &str,
    connection: Option<&Json>,
    now: i64,
) -> Result<Recorded> {
    let path = device_path(id);
    let previous = match store.data(&path)? {
        Some(data) => match Envelope::decode(&data) {
            Ok(envelope) if envelope.value.get("helper").is_some() => Some(envelope),
            Ok(_) => return Err(StoreError::UnsafePath(format!("{path} belongs to another device"))),
            Err(e) => return Err(StoreError::Format(path, e)),
        },
        None => None,
    };
    if let Some(previous) = &previous {
        let helper = previous.value.get("helper");
        let same = previous.value.get("name").and_then(Json::as_str) == Some(name)
            && helper.and_then(|h| h.get("version")).and_then(Json::as_str) == Some(version)
            && helper.and_then(|h| h.get("kind")).and_then(Json::as_str) == Some(kind.as_str())
            && helper.and_then(|h| h.get("connection")) == connection;
        if same && now - library::seen_at(previous) < SEEN_INTERVAL && previous.modified_at <= now {
            return Ok(Recorded::Unchanged);
        }
    }
    let revision = previous.as_ref().map(|p| p.revision + 1).unwrap_or(1);
    store.write(&path, &helper_device_envelope(id, name, kind, version, connection, revision, now, previous.as_ref()).encode())?;
    Ok(Recorded::Written)
}
