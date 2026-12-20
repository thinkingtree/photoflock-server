//! A local copy of one browse index, kept current by fetching only the months whose files changed (browse-index.md,
//! "Reading an index"). Each month's rows file, and its prints file when asked for, is kept as the bytes the manifest
//! verified, with the SHA-256 it was read at.

use crate::{ReaderError, Result};
use flock_format::browse_index::{self, Index, Info, Listed, Row};
use flock_format::json::{Json, ObjectBuilder};
use flock_format::manifest::Entry;
use flock_store::{ManifestedFolder, Store};
use std::collections::BTreeMap;

/// One index's copy, in a folder of its own in a local store (the reader's cache, which it may write).
pub struct IndexCache<'a> {
    pub cache: &'a dyn Store,
    /// The index's ID, as `index/<id>/` names it.
    pub id: String,
}

/// What a sync did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Synced {
    /// None when nothing is published yet: no manifest, or only a writer's placeholder.
    pub info: Option<Info>,
    /// Months whose rows were fetched this time.
    pub fetched: Vec<String>,
    /// Months listed but not readable yet (still syncing, or written in a newer format): what was kept of them stays.
    pub unavailable: Vec<String>,
    /// Months whose prints were fetched this time.
    pub fetched_prints: Vec<String>,
}

/// What the cache holds, kept in `state.json`.
#[derive(Clone, Debug, Default, PartialEq)]
struct State {
    rows: BTreeMap<String, String>,
    prints: BTreeMap<String, String>,
    attributes: Option<BTreeMap<String, String>>,
}

const STATE: &str = "state.json";

impl IndexCache<'_> {
    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.id)
    }

    fn file(&self, listed: Listed, month: &str) -> String {
        self.path(&format!(
            "{month}.{}",
            match listed {
                Listed::Rows => browse_index::ROWS_EXTENSION,
                Listed::Prints => flock_format::prints::EXTENSION,
            }
        ))
    }

    fn state(&self) -> State {
        let Ok(Some(data)) = self.cache.data(&self.path(STATE)) else { return State::default() };
        let Ok(json) = Json::parse(&data) else { return State::default() };
        let map = |key: &str| -> BTreeMap<String, String> {
            json.get(key)
                .and_then(Json::as_object)
                .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
                .unwrap_or_default()
        };
        let attributes = json.get("attributes").and_then(Json::as_object).map(|_| map("attributes"));
        State { rows: map("rows"), prints: map("prints"), attributes }
    }

    fn save(&self, state: &State) -> Result<()> {
        let object = |map: &BTreeMap<String, String>| Json::Object(map.iter().map(|(k, v)| (k.clone(), Json::from(v.as_str()))).collect());
        let json = ObjectBuilder::new()
            .set("rows", object(&state.rows))
            .set("prints", object(&state.prints))
            .maybe("attributes", state.attributes.as_ref().map(object))
            .build();
        Ok(self.cache.write(&self.path(STATE), json.to_compact().as_bytes())?)
    }

    /// What the cache held at the last sync: the index's facts and every month's rows, without reading the library.
    pub fn cached(&self) -> (Option<Info>, BTreeMap<String, Vec<Row>>) {
        let state = self.state();
        let info = state.attributes.as_ref().and_then(|a| Info::from_attributes(a).ok());
        let rows = state
            .rows
            .keys()
            .filter_map(|month| {
                let data = self.cache.data(&self.file(Listed::Rows, month)).ok()??;
                Some((month.clone(), browse_index::decode_shard(&data).ok()?))
            })
            .collect();
        (info, rows)
    }

    /// The bytes of a month's prints file the cache holds (`flock_format::prints::decode` reads them).
    pub fn cached_prints(&self, month: &str) -> Option<Vec<u8>> {
        self.cache.data(&self.file(Listed::Prints, month)).ok()?
    }

    /// Brings the cache up to date with the index in `library` (the library's `.photoflock`): fetches the months whose
    /// files changed, forgets those no longer listed, and keeps prints only when `prints` is true. With nothing
    /// published, the cache holds nothing. An error for a manifest that can't be read or isn't an index this build reads.
    pub fn sync(&self, library: &dyn Store, prints: bool) -> Result<Synced> {
        let folder = ManifestedFolder::new(library, &browse_index::path(&self.id), &[]);
        let index = match folder.manifest()? {
            None => None,
            Some(manifest) => Index::from_manifest(&manifest).map_err(|e| ReaderError::Index(self.id.clone(), e))?,
        };
        let mut state = self.state();
        let Some(index) = index else {
            self.cache.remove(&self.id)?;
            return Ok(Synced::default());
        };
        let mut synced = Synced { info: Some(index.info.clone()), ..Synced::default() };
        let kinds: &[Listed] = if prints { &[Listed::Rows, Listed::Prints] } else { &[Listed::Rows] };
        if !prints {
            for month in std::mem::take(&mut state.prints).keys() {
                self.cache.remove(&self.file(Listed::Prints, month))?;
            }
        }
        for &listed in kinds {
            let read = match listed {
                Listed::Rows => &mut state.rows,
                Listed::Prints => &mut state.prints,
            };
            for month in index.removed_months(listed, read) {
                self.cache.remove(&self.file(listed, &month))?;
                read.remove(&month);
            }
            for month in index.changed_months(listed, read) {
                let entry: &Entry = &index.files(listed)[&month];
                match folder.verified_data(entry)?.filter(|data| readable(listed, data)) {
                    Some(data) => {
                        self.cache.write(&self.file(listed, &month), &data)?;
                        read.insert(month.clone(), entry.sha256.clone());
                        match listed {
                            Listed::Rows => synced.fetched.push(month),
                            Listed::Prints => synced.fetched_prints.push(month),
                        }
                    }
                    None if listed == Listed::Rows => synced.unavailable.push(month),
                    None => {}
                }
            }
        }
        state.attributes = Some(index.info.attributes());
        self.save(&state)?;
        Ok(synced)
    }
}

/// Whether this build reads a fetched file: one in a newer format is kept out, as a month still syncing is.
fn readable(listed: Listed, data: &[u8]) -> bool {
    match listed {
        Listed::Rows => browse_index::decode_shard(data).is_ok(),
        Listed::Prints => flock_format::prints::decode(data).is_ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::browse_index::{encode_shard, rows_prefix, Kind};
    use flock_store::LocalStore;
    use std::path::PathBuf;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("flock-reader-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn row(path: &str) -> Row {
        Row {
            path: path.into(),
            size: 1,
            modified: 0,
            sha256: None,
            dropbox: None,
            kind: Kind::Photo,
            date: None,
            offset: None,
            date_source: None,
            width: None,
            height: None,
            location: None,
            other: Default::default(),
            camera: None,
            screenshot: None,
        }
    }

    fn publish(library: &LocalStore, months: &[(&str, &str)], now: i64) {
        let info = Info {
            role: "library".into(),
            id: "L".into(),
            writer: "W".into(),
            writer_name: None,
            includes_people: false,
            calendar_time_zone: None,
            extra: BTreeMap::new(),
        };
        let files = months.iter().map(|(month, path)| (rows_prefix(month), browse_index::ROWS_EXTENSION, encode_shard(&[row(path)]), 1));
        ManifestedFolder::new(library, &browse_index::path("L"), &["lease.json"])
            .replace_with(now, 0, 0, files, Some(info.attributes()), |_| false)
            .unwrap();
    }

    #[test]
    fn fetches_only_changed_months_and_forgets_removed_ones() {
        let (library_folder, cache_folder) = (folder("library"), folder("cache"));
        let library = LocalStore::open(&library_folder).unwrap();
        let cache_store = LocalStore::open(&cache_folder).unwrap();
        let cache = IndexCache { cache: &cache_store, id: "L".into() };

        assert_eq!(cache.sync(&library, false).unwrap(), Synced::default());
        publish(&library, &[("2024-07", "a.jpg"), ("2024-08", "b.jpg")], 1);
        let synced = cache.sync(&library, false).unwrap();
        assert_eq!(synced.fetched, ["2024-07", "2024-08"]);
        assert_eq!(synced.info.unwrap().id, "L");

        publish(&library, &[("2024-07", "a.jpg"), ("2024-09", "c.jpg")], 2);
        assert_eq!(cache.sync(&library, false).unwrap().fetched, ["2024-09"]);
        let (info, rows) = cache.cached();
        assert_eq!(info.unwrap().writer, "W");
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["2024-07", "2024-09"]);
        assert_eq!(rows["2024-09"][0].path, "c.jpg");

        // A month whose file hasn't finished syncing is kept for later.
        let manifest = ManifestedFolder::new(&library, &browse_index::path("L"), &[]).manifest().unwrap().unwrap();
        let september = manifest.files.iter().find(|e| e.path.contains("2024-09")).unwrap();
        publish(&library, &[("2024-07", "a.jpg"), ("2024-09", "d.jpg")], 3);
        let manifest = ManifestedFolder::new(&library, &browse_index::path("L"), &[]).manifest().unwrap().unwrap();
        let newer = manifest.files.iter().find(|e| e.path.contains("2024-09")).unwrap();
        assert_ne!(newer.sha256, september.sha256);
        std::fs::write(flock_store::paths::native_join(&library_folder, &format!("{}/{}", browse_index::path("L"), newer.path)), b"partial").unwrap();
        assert_eq!(cache.sync(&library, false).unwrap().unavailable, ["2024-09"]);
        assert_eq!(cache.cached().1["2024-09"][0].path, "c.jpg");

        // Nothing published: nothing kept.
        library.remove(&browse_index::path("L")).unwrap();
        assert_eq!(cache.sync(&library, false).unwrap().info, None);
        assert!(cache.cached().1.is_empty());
        for path in [library_folder, cache_folder] {
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}
