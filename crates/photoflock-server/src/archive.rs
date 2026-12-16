//! Which Archive the photo folder is: the ID the Macs agreed on for a folder whose samples this folder holds
//! (matched as the Macs match them). The helper only follows the Macs: with no active Mac recording an
//! Archive this folder matches, it publishes nothing under any Archive ID.

use flock_format::envelope::Envelope;
use flock_format::hashes::hex;
use flock_format::library::{agreed_archive, enough_match, is_active, seen_at, FolderSample, RecordedArchive};
use std::path::{Component, Path};

/// Whether `sample` is in `root` as recorded: the same size, and the same SHA-256 where both are known (`digest` gives
/// the helper's own, from its catalog). Only a plain relative path inside `root` is looked at.
fn found(root: &Path, sample: &FolderSample, digest: &dyn Fn(&str) -> Option<[u8; 32]>) -> bool {
    let relative = Path::new(&sample.path);
    if sample.path.is_empty() || relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(root.join(relative)) else { return false };
    if !meta.is_file() || meta.len() as i64 != sample.size {
        return false;
    }
    match (&sample.sha256, digest(&sample.path)) {
        (Some(recorded), Some(known)) => recorded.eq_ignore_ascii_case(&hex(&known)),
        _ => true,
    }
}

/// The Archive the folder at `root` is, from the other devices' files.
pub fn resolve(root: &Path, devices: &[Envelope], digest: &dyn Fn(&str) -> Option<[u8; 32]>, now: i64) -> Option<RecordedArchive> {
    let matching: Vec<RecordedArchive> = devices
        .iter()
        // Macs only: another helper follows, as this one does.
        .filter(|device| is_active(seen_at(device), now) && device.value.get("helper").is_none())
        .filter_map(RecordedArchive::from_device)
        // Stricter than the Mac: a folder recorded with no samples matches no folder here, not every folder.
        .filter(|archive| !archive.samples.is_empty())
        .filter(|archive| enough_match(archive.samples.iter().filter(|s| found(root, s, digest)).count(), archive.samples.len()))
        .collect();
    agreed_archive(&matching).cloned()
}
