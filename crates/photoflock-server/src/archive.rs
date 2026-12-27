//! Which Archive the photo folder is: the ID the Macs agreed on for a folder whose samples this folder holds
//! (matched as the Macs match them). The helper only follows the Macs: with no active Mac recording an
//! Archive this folder matches, it publishes nothing under any Archive ID.

use flock_format::envelope::Envelope;
use flock_format::hashes::hex;
use flock_format::library::{agreed_archive, enough_match, is_active, seen_at, FolderSample, RecordedArchive, RecordedPlace, ARCHIVE_ROLE};
use std::path::{Component, Path};

/// Whether `sample` is in `root` as recorded: the same size, and the same SHA-256 where both are known (`digest` gives
/// the helper's own, from its catalog). Only a plain relative path inside `root` is looked at.
pub(crate) fn found(root: &Path, sample: &FolderSample, digest: &dyn Fn(&str) -> Option<[u8; 32]>) -> bool {
    let relative = Path::new(&sample.path);
    if sample.path.is_empty()
        || relative.components().any(|c| !matches!(c, Component::Normal(_)))
        || (cfg!(windows) && !flock_store::paths::is_native_relative(&sample.path))
    {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(flock_store::paths::native_join(root, &sample.path)) else { return false };
    if !meta.is_file() || meta.len() as i64 != sample.size {
        return false;
    }
    match (&sample.sha256, digest(&sample.path)) {
        (Some(recorded), Some(known)) => recorded.eq_ignore_ascii_case(&hex(&known)),
        _ => true,
    }
}

/// The Archive the folder at `root` is, from the other devices' files. An Archive on a Mac's own disk (`local`) is a
/// helper's only when the helper runs on a Mac (`on_a_mac`): usually that Mac's own server, though another Mac's holding a
/// copy whose samples match takes it too. A NAS holding a copy of one Mac's Archive never publishes as it.
pub fn resolve(root: &Path, devices: &[Envelope], digest: &dyn Fn(&str) -> Option<[u8; 32]>, now: i64, on_a_mac: bool) -> Option<RecordedArchive> {
    let local = |device: &Envelope| RecordedPlace::from_device(device, ARCHIVE_ROLE).is_some_and(|place| place.kind == "local");
    let matching: Vec<RecordedArchive> = devices
        .iter()
        // Macs only: another helper follows, as this one does.
        .filter(|device| is_active(seen_at(device), now) && device.value.get("helper").is_none())
        .filter(|device| on_a_mac || !local(device))
        .filter_map(RecordedArchive::from_device)
        // Stricter than the Mac: a folder recorded with no samples matches no folder here, not every folder.
        .filter(|archive| !archive.samples.is_empty())
        .filter(|archive| enough_match(archive.samples.iter().filter(|s| found(root, s, digest)).count(), archive.samples.len()))
        .collect();
    agreed_archive(&matching).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::json::Json;

    #[test]
    fn a_macs_own_disk_archive_is_only_a_mac_helpers() {
        let root = std::env::temp_dir().join(format!("archive-local-{}", std::process::id()));
        std::fs::create_dir_all(root.join("2024")).unwrap();
        std::fs::write(root.join("2024/a.jpg"), b"abc").unwrap();
        let now = 1_766_000_000;
        let device = |kind: &str| {
            let value = format!(
                r#"{{"name":"Mac","seenAt":"{}","archiveIDs":{{"archive":{{"id":"01234567-89ab-cdef-0123-456789abcdef","since":"2026-01-01T00:00:00Z"}}}},"folders":{{"archive":{{"kind":"{kind}","path":"","samples":[{{"path":"2024/a.jpg","size":3}}]}}}}}}"#,
                flock_format::time::iso8601(now)
            );
            Envelope::new("device", "mac1", 1, now, "mac1", Json::parse(value.as_bytes()).unwrap())
        };
        let none = |_: &str| None;
        assert!(resolve(&root, &[device("local")], &none, now, true).is_some(), "its own Mac's server");
        assert!(resolve(&root, &[device("local")], &none, now, false).is_none(), "a NAS holding a copy");
        assert!(resolve(&root, &[device("external")], &none, now, false).is_some());
        let _ = std::fs::remove_dir_all(root);
    }
}
