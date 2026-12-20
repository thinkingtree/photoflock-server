//! What a library's `.photoflock` says about the library as a whole: its ID (which names its browse index) and the
//! Archives its Macs record (each with its own index beside the library's). docs/format/devices.md.

use crate::Result;
use flock_format::envelope::Envelope;
use flock_format::library::{self, recorded_archive_id, RecordedPlace, ARCHIVE_ROLE};
use flock_store::{devices, Store};

/// An Archive the library's Macs record: its index is `index/<id>/` in the library's `.photoflock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Archive {
    pub id: String,
    /// Where it is, as the most recent device file that records a place recorded it: one another device can reach
    /// (not a Mac's own disk) when any does. None when none records a place.
    pub folder: Option<RecordedPlace>,
    /// The Macs that use it, by name: the one whose place is used first, then the rest in order.
    pub mac_names: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Library {
    /// None when `library.json` is missing or names no ID: then there's no library index to read.
    pub id: Option<String>,
    /// By ID.
    pub archives: Vec<Archive>,
    /// `library.json` is there but couldn't be read. (Device files that can't be read are skipped, as in the apps.)
    pub library_file_unreadable: bool,
}

impl Library {
    /// Reads `library.json` and the device files.
    pub fn read(store: &dyn Store) -> Result<Library> {
        let mut result = Library::default();
        match devices::library_file(store) {
            Ok(envelope) => result.id = envelope.as_ref().and_then(library::library_id).map(String::from),
            Err(flock_store::StoreError::Format(..)) => result.library_file_unreadable = true,
            Err(e) => return Err(e.into()),
        }
        result.archives = archives(&devices::all(store)?);
        Ok(result)
    }

    /// The browse indexes to read for this library, as `index/<id>/` names them: the library's, its base layer, then
    /// each Archive's and its base layer. Folder layers are found by their manifests instead (browse-index.md).
    pub fn index_ids(&self) -> Vec<String> {
        use flock_format::browse_index::base_layer_id;
        self.id.iter().chain(self.archives.iter().map(|a| &a.id)).flat_map(|id| [id.clone(), base_layer_id(id)]).collect()
    }
}

/// One Archive per ID the device files record. Every Mac counts, active or not: a Mac gone quiet still says where its
/// Archive is.
pub fn archives(devices: &[Envelope]) -> Vec<Archive> {
    struct Record<'a> {
        archive: &'a str,
        device: &'a str,
        mac_name: Option<&'a str>,
        folder: Option<RecordedPlace>,
        recorded_at: i64,
    }
    let mut records: Vec<Record> = devices
        .iter()
        .filter_map(|device| {
            Some(Record {
                archive: recorded_archive_id(device)?,
                device: &device.id,
                mac_name: device.value.get("name").and_then(|name| name.as_str()),
                folder: RecordedPlace::from_device(device, ARCHIVE_ROLE),
                recorded_at: device.modified_at,
            })
        })
        .collect();
    // Newest first, then by device for files written in the same second.
    records.sort_by(|a, b| b.recorded_at.cmp(&a.recorded_at).then(a.device.cmp(b.device)));
    let mut ids: Vec<&str> = records.iter().map(|r| r.archive).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .map(|id| {
            let mine: Vec<&Record> = records.iter().filter(|r| r.archive == id).collect();
            let place =
                mine.iter().find(|r| r.folder.as_ref().is_some_and(|f| f.kind != "local")).or_else(|| mine.iter().find(|r| r.folder.is_some()));
            let mut names: Vec<String> = mine.iter().filter_map(|r| r.mac_name.map(String::from)).collect();
            names.sort_by_key(|name| (name.to_lowercase(), name.clone()));
            names.dedup();
            if let Some(first) = place.and_then(|p| p.mac_name) {
                names.retain(|name| name != first);
                names.insert(0, first.to_string());
            }
            Archive { id: id.to_string(), folder: place.and_then(|p| p.folder.clone()), mac_names: names }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::json::ObjectBuilder;

    fn device(id: &str, name: &str, archive: &str, kind: Option<&str>, at: i64) -> Envelope {
        let folders =
            kind.map(|kind| ObjectBuilder::new().set(ARCHIVE_ROLE, ObjectBuilder::new().set("kind", kind).set("path", "Archive").build()).build());
        let value = ObjectBuilder::new()
            .set("name", name)
            .set("archiveIDs", ObjectBuilder::new().set("archive", ObjectBuilder::new().set("id", archive).build()).build())
            .maybe("folders", folders)
            .build();
        Envelope::new("device", id, 1, at, id, value)
    }

    #[test]
    fn archives_take_the_newest_reachable_place() {
        let a = "11111111-2222-4333-8444-555555555555";
        let b = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let found = archives(&[
            device("m1", "Studio", a, Some("network"), 10),
            device("m2", "Laptop", a, Some("local"), 20),
            device("m3", "attic", a, Some("network"), 5),
            device("m4", "Old", b, None, 1),
            device("m5", "Folder name", "Archive", Some("network"), 30),
        ]);
        assert_eq!(found.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), [a, b]);
        assert_eq!(found[0].folder.as_ref().unwrap().kind, "network");
        assert_eq!(found[0].mac_names, ["Studio", "attic", "Laptop"]);
        assert_eq!(found[1].folder, None);
        assert_eq!(found[1].mac_names, ["Old"]);
        // A place on a Mac's own disk only when no other is recorded.
        assert_eq!(archives(&[device("m2", "Laptop", a, Some("local"), 20)])[0].folder.as_ref().unwrap().kind, "local");
    }
}
