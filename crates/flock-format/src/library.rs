//! The library files the helper reads to know what it indexes: other devices' device files (`devices/<id>.json`, with
//! their Archive IDs, where their folders are, and folder samples) and `collection.json`'s date settings. Also the
//! helper's own device file.

use crate::envelope::Envelope;
use crate::json::{Json, ObjectBuilder};
use crate::time::{iso8601, parse_iso8601};

/// The folder beside a library's photos that holds its shared data.
pub const SHARED_FOLDER: &str = ".photoflock";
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

/// The Archive ID a device file records (`archiveIDs.archive.id`); nil without one, or for one that isn't an ID.
pub fn recorded_archive_id(envelope: &Envelope) -> Option<&str> {
    envelope.value.get("archiveIDs")?.get("archive")?.get("id")?.as_str().filter(|id| is_valid_id(id))
}

/// The samples a device file records of its folder for `role`: none without the folder, or for one with none.
pub fn folder_samples(envelope: &Envelope, role: &str) -> Vec<FolderSample> {
    let items = recorded_folder(envelope, role).and_then(|folder| folder.get("samples")).and_then(Json::as_array);
    let sample = |item: &Json| {
        Some(FolderSample {
            path: item.get("path")?.as_str()?.to_string(),
            size: item.get("size")?.as_f64()? as i64,
            sha256: item.get("sha256").and_then(Json::as_str).map(String::from),
        })
    };
    items.map(|items| items.iter().filter_map(sample).collect()).unwrap_or_default()
}

impl RecordedArchive {
    /// The Archive a device file records with its folder; nil without either.
    pub fn from_device(envelope: &Envelope) -> Option<RecordedArchive> {
        let archive_id = recorded_archive_id(envelope)?;
        let since = parse_iso8601(envelope.value.get("archiveIDs")?.get("archive")?.get("since")?.as_str()?)?;
        let folder = recorded_folder(envelope, ARCHIVE_ROLE)?;
        folder.get("kind")?.as_str()?;
        let samples = folder_samples(envelope, ARCHIVE_ROLE);
        Some(RecordedArchive { device: envelope.id.clone(), archive_id: archive_id.into(), since, samples })
    }
}

/// The roles a Mac's device file records folders under (`folders.<role>`). The Archive is recorded wherever it is;
/// the Inbox (the folder new photos arrive in, which the apps also call Unsorted) only when it's on a NAS or in cloud
/// storage, where another device could reach it.
pub const ARCHIVE_ROLE: &str = "archive";
pub const INBOX_ROLE: &str = "unsorted";

fn recorded_folder<'a>(envelope: &'a Envelope, role: &str) -> Option<&'a Json> {
    envelope.value.get("folders")?.get(role)
}

/// Where a device file says one of that Mac's folders is (`folders.<role>`): what kind of place (`network`, `cloud`,
/// `external`, `local`), a cloud folder's provider (`Dropbox`), and the path inside the share or the provider's folder,
/// `/`-separated with no leading `/` ("" at its top). Never an absolute path on that Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedPlace {
    pub kind: String,
    pub provider: Option<String>,
    pub path: String,
}

impl RecordedPlace {
    /// The folder the device file records for `role`; nil without one.
    pub fn from_device(envelope: &Envelope, role: &str) -> Option<RecordedPlace> {
        let folder = recorded_folder(envelope, role)?;
        Some(RecordedPlace {
            kind: folder.get("kind")?.as_str()?.to_string(),
            provider: folder.get("provider").and_then(Json::as_str).map(String::from),
            path: folder.get("path").and_then(Json::as_str).unwrap_or("").to_string(),
        })
    }

    /// The folder's path from the top of the Dropbox account (`/Camera Uploads`), when it's a Dropbox folder below its
    /// top; nil for anywhere else, the account's top, or a path with `.` or `..` in it.
    pub fn dropbox_path(&self) -> Option<String> {
        if self.kind != "cloud" || self.provider.as_deref() != Some("Dropbox") {
            return None;
        }
        let components: Vec<&str> = self.path.split('/').filter(|c| !c.is_empty()).collect();
        if components.is_empty() || components.iter().any(|c| *c == "." || *c == ".." || c.contains('\0')) {
            return None;
        }
        Some(crate::browse_index::normal_folder(&components.join("/")))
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

/// What a helper runs on (`helper.kind` in its device file), so devices can name it ("the office Mac mini" rather than
/// "NAS") and prefer an always-on machine. A reader takes a kind it doesn't know as a NAS's peer: any helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HelperKind {
    /// A NAS, in a container: the default.
    Nas,
    /// A Mac, as a login agent of the Mac app (or built and run by hand).
    Mac,
    /// A Windows PC, as a service (or run in a console).
    Windows,
}

impl HelperKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HelperKind::Nas => "nas",
            HelperKind::Mac => "mac",
            HelperKind::Windows => "windows",
        }
    }

    pub fn parse(text: &str) -> Option<HelperKind> {
        match text {
            "nas" => Some(HelperKind::Nas),
            "mac" => Some(HelperKind::Mac),
            "windows" => Some(HelperKind::Windows),
            _ => None,
        }
    }

    /// The kind a helper's device file records: nil for a device that isn't a helper, or a kind this build doesn't know.
    pub fn of_device(envelope: &Envelope) -> Option<HelperKind> {
        envelope.value.get("helper")?.get("kind")?.as_str().and_then(HelperKind::parse)
    }
}

/// The helper's own device file. It records a name and `seenAt` as a Mac's does, so Macs list it and count its facts,
/// and a `helper` object saying what it is. It records no `folders` and no `archiveIDs`: those are how Macs agree on an
/// Archive ID and how a phone finds an Archive's files, and the helper only follows the Macs there, never leads.
/// `connection` (how devices reach its API: addresses, certificate fingerprint; never a secret) goes in `helper`.
#[allow(clippy::too_many_arguments)]
pub fn helper_device_envelope(
    id: &str,
    name: &str,
    kind: HelperKind,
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
    value.insert(
        "helper".into(),
        ObjectBuilder::new().maybe("connection", connection.cloned()).set("kind", kind.as_str()).set("version", version).build(),
    );
    let mut envelope = Envelope::new(DEVICE_KIND, id, revision, now, id, Json::Object(value));
    if let Some(previous) = previous {
        envelope.extra = previous.extra.clone();
    }
    envelope
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(folders: &str) -> Envelope {
        Envelope::new(DEVICE_KIND, "mac", 1, 0, "mac", Json::parse(format!(r#"{{"name":"Mac","folders":{folders}}}"#).as_bytes()).unwrap())
    }

    #[test]
    fn a_macs_inbox_is_read_from_its_device_file() {
        let mac = device(
            r#"{"unsorted":{"kind":"cloud","provider":"Dropbox","path":"Camera Uploads","samples":[]},"archive":{"kind":"network","path":"Archive"}}"#,
        );
        let inbox = RecordedPlace::from_device(&mac, INBOX_ROLE).unwrap();
        assert_eq!(inbox, RecordedPlace { kind: "cloud".into(), provider: Some("Dropbox".into()), path: "Camera Uploads".into() });
        assert_eq!(inbox.dropbox_path().as_deref(), Some("/Camera Uploads"));
        assert_eq!(RecordedPlace::from_device(&mac, ARCHIVE_ROLE).unwrap().dropbox_path(), None, "on a NAS");
        assert_eq!(RecordedPlace::from_device(&device("{}"), INBOX_ROLE), None);

        let place = |provider: &str, path: &str| RecordedPlace { kind: "cloud".into(), provider: Some(provider.into()), path: path.into() };
        assert_eq!(place("Dropbox", "").dropbox_path(), None, "the account's top");
        assert_eq!(place("Dropbox", "Family/Inbox/").dropbox_path().as_deref(), Some("/Family/Inbox"));
        assert_eq!(place("iCloud Drive", "Inbox").dropbox_path(), None);
        assert_eq!(place("Dropbox", "a/../b").dropbox_path(), None);
    }
}
