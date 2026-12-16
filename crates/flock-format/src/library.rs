//! The library files the helper reads to know what it indexes: other devices' device files (`devices/<id>.json`, with
//! their Archive IDs and folder samples) and `collection.json`'s date settings. Also the helper's own device file.

use crate::envelope::Envelope;
use crate::json::{Json, ObjectBuilder};
use crate::time::{iso8601, parse_iso8601};

pub const DEVICES_FOLDER: &str = "devices";
pub const FACTS_FOLDER: &str = "facts";
pub const DEVICE_KIND: &str = "device";
pub const COLLECTION_PATH: &str = "collection.json";
/// The file that makes a `.photoflock` a library's, naming it.
pub const LIBRARY_PATH: &str = "library.json";
pub const DIGESTS_FOLDER: &str = "digests";
/// A device that hasn't recorded itself in this long no longer counts.
pub const INACTIVE_AFTER: i64 = 90 * 24 * 60 * 60;
/// How often a device records that it still uses the library, and refreshes its facts manifest.
pub const SEEN_INTERVAL: i64 = 24 * 60 * 60;
/// How long a file a manifest stopped listing stays (facts and browse index alike).
pub const RETIRED_DELAY: i64 = 24 * 60 * 60;

pub fn device_path(id: &str) -> String {
    format!("{DEVICES_FOLDER}/{id}.json")
}

/// IDs that name folders (Archive IDs, library IDs) are UUIDs, so one can't leave the folder it names.
pub fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36 && bytes.iter().enumerate().all(|(i, b)| if [8, 13, 18, 23].contains(&i) { *b == b'-' } else { b.is_ascii_hexdigit() })
}

/// A device ID that can name a folder in `facts/`: not empty, no `/`, not starting with a dot.
pub fn is_valid_device_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.starts_with('.') && !id.contains('\0')
}

/// A file inside a shared folder another device can look for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderSample {
    pub path: String,
    pub size: i64,
    pub sha256: Option<String>,
}

/// Whether enough of `total` samples matched: most of them. No samples match any folder.
pub fn enough_match(matching: usize, total: usize) -> bool {
    total == 0 || matching * 2 > total
}

/// An Archive another device records: its ID, when the ID was made, and the samples of where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedArchive {
    pub device: String,
    pub archive_id: String,
    pub since: i64,
    pub samples: Vec<FolderSample>,
}

impl RecordedArchive {
    /// The Archive a device file records with its folder; nil without either.
    pub fn from_device(envelope: &Envelope) -> Option<RecordedArchive> {
        let ids = envelope.value.get("archiveIDs")?.get("archive")?;
        let archive_id = ids.get("id")?.as_str()?;
        let since = parse_iso8601(ids.get("since")?.as_str()?)?;
        if !is_valid_id(archive_id) {
            return None;
        }
        let folder = envelope.value.get("folders")?.get("archive")?;
        folder.get("kind")?.as_str()?;
        let samples = folder
            .get("samples")
            .and_then(Json::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(FolderSample {
                            path: item.get("path")?.as_str()?.to_string(),
                            size: item.get("size")?.as_f64()? as i64,
                            sha256: item.get("sha256").and_then(Json::as_str).map(String::from),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(RecordedArchive { device: envelope.id.clone(), archive_id: archive_id.into(), since, samples })
    }
}

/// When a device file's device last used the library: the later of its `seenAt` and the file's date.
pub fn seen_at(envelope: &Envelope) -> i64 {
    envelope.value.get("seenAt").and_then(Json::as_str).and_then(parse_iso8601).unwrap_or(i64::MIN).max(envelope.modified_at)
}

pub fn is_active(seen_at: i64, now: i64) -> bool {
    now - seen_at < INACTIVE_AFTER
}

/// The Archive ID the Macs agreed on for a folder found to be theirs: the oldest, then the lowest device ID
/// (as the Macs resolve it, without an ID of the helper's own: it never makes one).
pub fn agreed_archive(found: &[RecordedArchive]) -> Option<&RecordedArchive> {
    found.iter().min_by(|a, b| (a.since, &a.device, &a.archive_id).cmp(&(b.since, &b.device, &b.archive_id)))
}

/// The library's ID from `library.json`'s envelope: nil when it names none, or
/// names something that isn't an ID.
pub fn library_id(envelope: &Envelope) -> Option<&str> {
    envelope.value.get("libraryID").and_then(Json::as_str).filter(|id| is_valid_id(id))
}

/// `collection.json`'s date settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryDates {
    pub calendar_time_zone: Option<String>,
    pub undated_date_fallback: Option<String>,
}

impl LibraryDates {
    pub fn from_collection(envelope: &Envelope) -> LibraryDates {
        LibraryDates {
            calendar_time_zone: envelope.value.get("calendarTimeZone").and_then(Json::as_str).map(String::from),
            undated_date_fallback: envelope.value.get("undatedDateFallback").and_then(Json::as_str).map(String::from),
        }
    }
}

/// The helper's own device file. It records a name and `seenAt` as a Mac's does, so Macs list it and count its facts,
/// and a `helper` object saying what it is. It records no `folders` and no `archiveIDs`: those are how Macs agree on an
/// Archive ID and how a phone finds an Archive's files, and the helper only follows the Macs there, never leads.
/// `connection` (how devices reach its API: addresses, certificate fingerprint; never a secret) goes in `helper`.
pub fn helper_device_envelope(
    id: &str,
    name: &str,
    version: &str,
    connection: Option<&Json>,
    revision: i64,
    now: i64,
    previous: Option<&Envelope>,
) -> Envelope {
    let mut value = match previous.map(|e| &e.value) {
        Some(Json::Object(map)) => map.clone(),
        _ => Default::default(),
    };
    value.insert("name".into(), Json::String(name.into()));
    value.insert("seenAt".into(), Json::String(iso8601(now)));
    value.insert("helper".into(), ObjectBuilder::new().maybe("connection", connection.cloned()).set("kind", "nas").set("version", version).build());
    let mut envelope = Envelope::new(DEVICE_KIND, id, revision, now, id, Json::Object(value));
    if let Some(previous) = previous {
        envelope.extra = previous.extra.clone();
    }
    envelope
}
