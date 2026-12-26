//! What the helper writes, and only there: its device file, its digest lists in `facts/<helper-id>/`, and the browse
//! indexes' base layers in `index/<id>.base/`, `<id>` the Archive ID or the library ID. Never a Mac's index
//! (`index/<id>/`), never another device's facts, never the photos.

use crate::catalog::Catalog;
use flock_format::browse_index::{self, Info, Role, Row, BASE_LAYER};
use flock_format::digest_list::{self, DigestRecord};
use flock_format::lease;
use flock_format::library::{DIGESTS_FOLDER, FACTS_FOLDER, RETIRED_DELAY, SEEN_INTERVAL};
use flock_format::manifest::{Entry, Manifest};
use flock_store::folder::ManifestedFolder;
use flock_store::{Clock, Holding, LeaseHolder, Store};
use std::collections::BTreeMap;
use std::sync::Arc;

/// How long a sudden drop to under half the rows (or digests) waits before it's published (as long as the Mac waits).
pub const SHRINK_SETTLES: i64 = 60 * 60;
/// The browse index's manifest refresh and retiring delay, as the Mac's.
pub const INDEX_REFRESH: i64 = 24 * 60 * 60;
pub const LEASE_OPERATION: &str = "browseIndex";

/// `index/<id>.base` (`browse_index::base_layer_id`).
pub fn base_path(id: &str) -> String {
    browse_index::path(&browse_index::base_layer_id(id))
}

pub fn facts_path(device: &str) -> String {
    format!("{FACTS_FOLDER}/{device}")
}

/// What happened to one folder this pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Saved {
        written: usize,
    },
    Unchanged,
    /// A drop to under half of what's listed, waiting to have lasted `SHRINK_SETTLES`.
    ShrinkWaiting {
        now: usize,
        listed: usize,
    },
    /// Another writer's base layer lists more rows than this pass found: left alone.
    FullerElsewhere {
        writer: String,
        listed: usize,
        now: usize,
    },
    /// Another device's live lease holds it.
    Held(String),
    /// A newer app wrote it, in a row format this build doesn't write: left alone, so the household's index is never
    /// taken back to an older format.
    NewerFormat {
        writer: String,
        format: i64,
    },
}

impl Outcome {
    /// For the log and the status page.
    pub fn describe(&self) -> String {
        match self {
            Outcome::Saved { written } => format!("saved ({written} new files)"),
            Outcome::Unchanged => "unchanged".into(),
            Outcome::ShrinkWaiting { now, listed } => format!("waiting: {now} found where {listed} are listed (a drop to under half waits an hour)"),
            Outcome::FullerElsewhere { writer, listed, now } => format!("left alone: {writer}'s fuller index lists {listed}, this pass found {now}"),
            Outcome::Held(by) => format!("held by {by}"),
            Outcome::NewerFormat { writer, format } => format!("left alone: {writer} writes it in row format {format}, newer than this helper's"),
        }
    }
}

/// A shrink watch, kept in the catalog so a restart doesn't reset it: whether `count` may replace `listed` now. A root
/// that stops publishing forgets its watches ([`forget_shrink_watches`]), so a drop is always watched for an hour of
/// passes that see it.
fn shrink_accepts(catalog: &Catalog, key: &str, count: usize, listed: Option<usize>, now: i64) -> bool {
    let key = shrink_key(key);
    match listed {
        Some(listed) if count * 2 < listed => {
            let since = catalog.state(&key).ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(now);
            let _ = catalog.set_state(&key, Some(&since.to_string()));
            now - since >= SHRINK_SETTLES
        }
        _ => {
            let _ = catalog.set_state(&key, None);
            true
        }
    }
}

fn shrink_key(key: &str) -> String {
    format!("shrink:{key}")
}

fn facts_watch(list_id: &str) -> String {
    format!("facts:{list_id}")
}

/// Forgets `id`'s shrink watches (its digest list's and its base layer's): for a root that published nothing this pass.
pub fn forget_shrink_watches(catalog: &Catalog, id: &str) {
    for key in [facts_watch(id), base_path(id)] {
        let _ = catalog.set_state(&shrink_key(&key), None);
    }
}

fn listed(manifest: &Option<Manifest>, prefix: &str) -> Option<usize> {
    manifest.as_ref()?.listed_items(prefix)
}

/// Makes `facts/<device>/` list exactly `records` as the digest list of `list_id` (an Archive ID, or the library ID
/// for the library's own photos): one shard per folder hash, only changed shards written. The other lists whose IDs
/// `keep` accepts stay as they are (a root not read this pass keeps its last list); any other is retired (an Archive
/// ID the Macs no longer agree on). The Mac adopts these as unchecked digests, never as its own. The
/// helper writes no packs: the folder holds digest lists and nothing else.
pub fn publish_facts(
    store: &dyn Store,
    catalog: &Catalog,
    device: &str,
    list_id: &str,
    records: &[DigestRecord],
    keep: &dyn Fn(&str) -> bool,
    now: i64,
) -> flock_store::Result<Outcome> {
    let folder = ManifestedFolder::new(store, &facts_path(device), &[]);
    let list = |id: &str| format!("{DIGESTS_FOLDER}/{id}/");
    let mine = list(list_id);
    let listed = listed(&folder.manifest()?, &mine);
    if !shrink_accepts(catalog, &facts_watch(list_id), records.len(), listed, now) {
        return Ok(Outcome::ShrinkWaiting { now: records.len(), listed: listed.unwrap_or(0) });
    }
    // By reference, each shard encoded only as the folder takes it (as `publish_base`).
    let mut shards: BTreeMap<u64, Vec<&DigestRecord>> = BTreeMap::new();
    for record in records {
        shards.entry(digest_list::shard_of(&record.path)).or_default().push(record);
    }
    // The list an entry is in: `digests/<id>/…`.
    let list_of = |path: &str| path.strip_prefix(&format!("{DIGESTS_FOLDER}/")).and_then(|rest| rest.split_once('/')).map(|(id, _)| id.to_string());
    let files = shards.into_iter().map(|(shard, list)| {
        let items = list.len() as i64;
        (format!("{mine}{shard:02}-"), digest_list::EXTENSION, digest_list::encode_of(list), items)
    });
    let others = |entry: &Entry| list_of(&entry.path).is_some_and(|id| id != list_id && keep(&id));
    let (update, written) = folder.replace_with(now, RETIRED_DELAY, SEEN_INTERVAL, files, None, others)?;
    Ok(if update.saved { Outcome::Saved { written } } else { Outcome::Unchanged })
}

/// Who else writes a base layer, as the helper sees them this pass.
pub struct Writers<'a> {
    /// Whether the device with this ID recorded itself recently (its device file is active).
    pub active: &'a dyn Fn(&str) -> bool,
}

/// Writes the base layer of `id`'s browse index (`role` says whether `id` is an Archive's or the library's, or another
/// folder's, `folder`, which the manifest names so readers find the layer by it): `rows` by month, under the folder's
/// lease, which is taken
/// for this write and given back after it on every path. Left alone when another device's live lease holds it, when
/// another writer that is still writing lists more rows than this pass found (a helper that has scanned less never
/// replaces a fuller one; a writer that stopped saving its layer two days ago, such as a helper whose `/data` was lost,
/// only gets the shrink wait), when a newer app wrote it in a newer row format, or
/// while a drop to under half waits. Every time written is read from `clock` when it's written.
#[allow(clippy::too_many_arguments)]
pub fn publish_base(
    store: Arc<dyn Store>,
    catalog: &Catalog,
    clock: Clock,
    writers: &Writers,
    device: &str,
    device_name: &str,
    role: Role,
    id: &str,
    layer_folder: Option<&str>,
    time_zone: &str,
    rows: &[Row],
) -> flock_store::Result<Outcome> {
    let path = base_path(id);
    let folder = ManifestedFolder::new(store.as_ref(), &path, &[lease::FILE_NAME]);
    // By reference, each month encoded only as the folder takes it: a layer's rows are never held twice, nor every
    // month's bytes at once.
    let mut months: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        months.entry(row.month()).or_default().push(row);
    }
    let files = || {
        months.iter().map(|(month, rows)| {
            let items = rows.len() as i64;
            (browse_index::rows_prefix(month), browse_index::ROWS_EXTENSION, browse_index::encode_shard_of(rows.clone()), items)
        })
    };
    let attributes = Info {
        role: role.as_str().into(),
        id: id.into(),
        writer: device.into(),
        writer_name: Some(device_name.into()),
        includes_people: false,
        calendar_time_zone: Some(time_zone.into()),
        extra: [(BASE_LAYER.0.to_string(), BASE_LAYER.1.to_string())]
            .into_iter()
            .chain(layer_folder.map(|f| (browse_index::FOLDER_ATTRIBUTE.to_string(), browse_index::normal_folder(f))))
            .collect(),
    }
    .attributes();
    let listed = |manifest: &Option<Manifest>| listed(manifest, browse_index::ROWS_FOLDER);
    // Why a layer isn't this pass's to write: a newer app writes it in a newer row format, another writer that is still
    // writing has a fuller one, or a sharp drop is still waiting.
    let left_alone = |manifest: &Option<Manifest>| {
        if let Some(outcome) = newer_format(manifest) {
            return Some(outcome);
        }
        let listed = listed(manifest);
        let writer = manifest.as_ref().and_then(|m| m.attributes.as_ref()?.get("writer"));
        if let (Some(writer), Some(listed)) = (writer, listed) {
            // Still writing: its device is active and it saved the layer recently (a live writer refreshes it daily).
            let fresh = manifest.as_ref().is_some_and(|m| clock() - m.written_at < 2 * INDEX_REFRESH);
            if writer != device && listed > rows.len() && fresh && (writers.active)(writer) {
                return Some(Outcome::FullerElsewhere { writer: writer.clone(), listed, now: rows.len() });
            }
        }
        (!shrink_accepts(catalog, &path, rows.len(), listed, clock()))
            .then(|| Outcome::ShrinkWaiting { now: rows.len(), listed: listed.unwrap_or(0) })
    };
    // Before taking the lease, so it's taken only for a write: this helper never holds a lease another writer waits on
    // for nothing, and the lease's file doesn't come and go with every pass (Dropbox tells people about each file
    // deleted). Checked again under the lease.
    let manifest = folder.manifest()?;
    if let Some(outcome) = left_alone(&manifest) {
        return Ok(outcome);
    }
    // The count first: it tells most changed layers without encoding them.
    if listed(&manifest) == Some(rows.len()) && folder.is_already(clock(), INDEX_REFRESH, files(), &attributes)? {
        return Ok(Outcome::Unchanged);
    }
    let holder = match LeaseHolder::hold(
        store.clone(),
        &format!("{path}/{}", lease::FILE_NAME),
        device,
        device_name,
        LEASE_OPERATION,
        lease::Timing::BROWSE_INDEX,
        clock.clone(),
    )? {
        Holding::Taken(holder) => holder,
        Holding::Held(other) => return Ok(Outcome::Held(other.map(|l| l.device_name).unwrap_or_else(|| "another device".into()))),
    };
    if let Some(outcome) = left_alone(&folder.manifest()?) {
        return Ok(outcome);
    }
    // Just before writing: a lease another device took over meanwhile never lets two write.
    if !holder.confirm() {
        return Ok(Outcome::Held("another device, or a lease that couldn't be confirmed just now".into()));
    }
    let (update, written) = folder.replace_with(clock(), INDEX_REFRESH, INDEX_REFRESH, files(), Some(attributes), |_| false)?;
    Ok(if update.saved { Outcome::Saved { written } } else { Outcome::Unchanged })
}

/// `Outcome::NewerFormat` when a newer app published the layer in a row format this helper doesn't write.
fn newer_format(manifest: &Option<Manifest>) -> Option<Outcome> {
    let attributes = manifest.as_ref()?.attributes.as_ref()?;
    let format = browse_index::row_format(attributes).filter(|f| *f > i64::from(browse_index::ROW_FORMAT))?;
    let writer = attributes.get("writer").cloned().unwrap_or_else(|| "a newer app".into());
    Some(Outcome::NewerFormat { writer, format })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh catalog, removed when the test ends.
    struct Scratch(std::path::PathBuf, Catalog);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn catalog(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("publish-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let catalog = Catalog::open(&dir.join("catalog.sqlite")).unwrap();
        Scratch(dir, catalog)
    }

    #[test]
    fn a_drop_is_published_once_hourly_passes_have_seen_it_for_an_hour() {
        let scratch = catalog("hourly");
        let catalog = &scratch.1;
        let t = 1_800_000_000;
        // Passes an interval and a pass's length apart.
        assert!(!shrink_accepts(catalog, "k", 10, Some(100), t));
        assert!(shrink_accepts(catalog, "k", 10, Some(100), t + 3700));
        // Growth, or no drop, ends the watch.
        assert!(shrink_accepts(catalog, "k", 90, Some(100), t + 3800));
        assert!(!shrink_accepts(catalog, "k", 10, Some(100), t + 3900));
    }

    #[test]
    fn a_root_that_stopped_publishing_watches_a_drop_afresh() {
        let scratch = catalog("forget");
        let catalog = &scratch.1;
        let t = 1_800_000_000;
        assert!(!shrink_accepts(catalog, &facts_watch("id"), 10, Some(100), t));
        assert!(!shrink_accepts(catalog, &base_path("id"), 10, Some(100), t));
        forget_shrink_watches(catalog, "id");
        // Days later: a full hour again.
        assert!(!shrink_accepts(catalog, &facts_watch("id"), 10, Some(100), t + 86_400));
        assert!(!shrink_accepts(catalog, &base_path("id"), 10, Some(100), t + 86_400));
        assert!(shrink_accepts(catalog, &facts_watch("id"), 10, Some(100), t + 86_400 + 3600));
    }
}
