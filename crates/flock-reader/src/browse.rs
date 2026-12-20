//! A library to browse: its photos, each paired with what an index says of it, grouped by month. What a viewer shows
//! as its grid, read through any `Source`: the library's index (a Mac's) and its base layer (a server's) kept in a
//! local cache month by month (`IndexCache`), the library listed, and each file matched to a row (`matching`).
//!
//! Only the library's own folder: its Archives are other roots, read through their own sources.

use crate::index_cache::IndexCache;
use crate::library::Library;
use crate::matching::match_rows;
use crate::source::{ListedFile, Readiness, Source};
use crate::Result;
use flock_format::browse_index::{self, Row, UNDATED};
use flock_store::Store;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

/// A photo or video as browsing shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub file: ListedFile,
    /// The row describing it: the Mac's index's, else its base layer's; None for a photo neither has read.
    pub row: Option<Row>,
    /// The row describes the file at another path (moved since): what it says of its folder no longer holds.
    pub moved: bool,
}

impl Entry {
    /// The month it's grouped in (`yyyy-mm`, or `undated`): its row's date at the row's own offset.
    pub fn month(&self) -> String {
        browse_index::month(self.row.as_ref().and_then(|r| r.date), self.row.as_ref().and_then(|r| r.offset))
    }
}

/// The library as one read found it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Browsed {
    /// By month key, each newest first (undated ones by path).
    pub months: BTreeMap<String, Vec<Entry>>,
    /// Index months fetched this time.
    pub fetched: usize,
    /// The library's `library.json` names no ID (missing, or unreadable): there's no index to read, so nothing is dated.
    pub unnamed: bool,
    /// Indexes that couldn't be synced (what was cached of them is used), and months not readable yet (still syncing,
    /// or written in a newer format): photos they'd date show as undated until they can be read.
    pub index_problems: Vec<String>,
    /// What the listing couldn't read.
    pub listing_problems: Vec<String>,
    /// False when the listing missed part of the library.
    pub complete: bool,
    /// How much of the library the source has (`Source::readiness`): None for one that has all of it.
    pub readiness: Option<Readiness>,
}

impl Browsed {
    /// The month keys, newest first, `undated` last.
    pub fn month_keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = self.months.keys().map(String::as_str).filter(|k| *k != UNDATED).rev().collect();
        if self.months.contains_key(UNDATED) {
            keys.push(UNDATED);
        }
        keys
    }

    pub fn photos(&self) -> usize {
        self.months.values().map(Vec::len).sum()
    }

    pub fn indexed(&self) -> usize {
        self.months.values().flatten().filter(|e| e.row.is_some()).count()
    }
}

/// Reads the library through `source` as it is now, keeping its indexes in `cache` (the reader's own store, which it
/// may write): only the months that changed are fetched. An error when the library itself can't be read (its
/// `library.json`, or the source out of reach); an index that can't be synced is a problem, not an error.
pub fn browse(source: &dyn Source, cache: &dyn Store, stop: &AtomicBool) -> Result<Browsed> {
    source.refresh()?;
    let store = source.store();
    let library = Library::read(store.as_ref())?;
    let mut browsed = Browsed { readiness: source.readiness(), ..Browsed::default() };
    let Some(id) = library.id else {
        browsed.unnamed = true;
        return finish(source, &[], &[], browsed, stop);
    };
    // The Mac's index, then its base layer, whose rows fill in what the Mac's lacks.
    let mut layers = [id.clone(), browse_index::base_layer_id(&id)].map(|layer| {
        let index = IndexCache { cache, id: layer.clone() };
        match index.sync(store.as_ref(), false) {
            Ok(synced) => {
                browsed.fetched += synced.fetched.len();
                if !synced.unavailable.is_empty() {
                    browsed.index_problems.push(format!("index {layer}: months not readable yet: {}", synced.unavailable.join(", ")));
                }
            }
            Err(e) => browsed.index_problems.push(format!("index {layer}: {e}")),
        }
        index.cached().1.into_values().flatten().collect::<Vec<Row>>()
    });
    let base = std::mem::take(&mut layers[1]);
    finish(source, &layers[0], &base, browsed, stop)
}

fn finish(source: &dyn Source, rows: &[Row], base: &[Row], mut browsed: Browsed, stop: &AtomicBool) -> Result<Browsed> {
    let listing = source.list("", stop);
    let matches = match_rows(&listing.files, rows, base, source.listing_hash());
    for (file, found) in listing.files.iter().zip(matches) {
        let entry = Entry { file: file.clone(), row: found.map(|m| m.row.clone()), moved: found.is_some_and(|m| m.moved) };
        browsed.months.entry(entry.month()).or_default().push(entry);
    }
    for entries in browsed.months.values_mut() {
        let date = |e: &Entry| e.row.as_ref().and_then(|r| r.date);
        entries.sort_by(|a, b| date(b).total_cmp_opt(date(a)).then_with(|| a.file.path.cmp(&b.file.path)));
    }
    browsed.listing_problems = listing.problems;
    browsed.complete = listing.complete;
    Ok(browsed)
}

/// Orders optional dates with None last-equal (within a month they're all dated, or all undated).
trait TotalCmpOpt {
    fn total_cmp_opt(self, other: Self) -> std::cmp::Ordering;
}

impl TotalCmpOpt for Option<f64> {
    fn total_cmp_opt(self, other: Self) -> std::cmp::Ordering {
        match (self, other) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FolderSource;
    use flock_format::browse_index::{encode_shard, rows_prefix, Info, Kind};
    use flock_store::LocalStore;
    use flock_store::ManifestedFolder;

    const ID: &str = "9b2f4c1e-5d6a-4e7b-8c9d-0e1f2a3b4c5d";

    fn dated(path: &str, date: f64) -> Row {
        let mut row = Row::new(path, 5, 0, Kind::Photo);
        (row.date, row.offset) = (Some(date), Some(0));
        row
    }

    fn publish(library: &LocalStore, id: &str, rows: &[Row]) {
        let info = Info {
            role: "library".into(),
            id: id.into(),
            writer: "W".into(),
            writer_name: None,
            includes_people: false,
            calendar_time_zone: None,
            extra: BTreeMap::new(),
        };
        let mut months: BTreeMap<String, Vec<Row>> = BTreeMap::new();
        for row in rows {
            months.entry(browse_index::month(row.date, row.offset)).or_default().push(row.clone());
        }
        let files = months.into_iter().map(|(month, rows)| (rows_prefix(&month), browse_index::ROWS_EXTENSION, encode_shard(&rows), 1));
        ManifestedFolder::new(library, &browse_index::path(id), &["lease.json"])
            .replace_with(1, 0, 0, files, Some(info.attributes()), |_| false)
            .unwrap();
    }

    #[test]
    fn a_library_reads_as_months_of_its_photos_from_its_index_then_its_base_layer() {
        let temp = std::env::temp_dir().join(format!("flock-reader-browse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let library = temp.join("library");
        std::fs::create_dir_all(library.join(".photoflock")).unwrap();
        std::fs::create_dir_all(library.join("2024")).unwrap();
        for name in ["a.jpg", "b.jpg", "c.jpg", "d.jpg"] {
            std::fs::write(library.join("2024").join(name), b"12345").unwrap();
        }
        let cache_folder = temp.join("cache");
        std::fs::create_dir_all(&cache_folder).unwrap();
        let cache = LocalStore::open(&cache_folder).unwrap();
        let never = AtomicBool::new(false);
        let source = FolderSource::open(&library).unwrap();

        // No library.json: everything undated, and said why.
        let browsed = browse(&source, &cache, &never).unwrap();
        assert_eq!(browsed.month_keys(), [UNDATED]);
        assert_eq!((browsed.photos(), browsed.indexed(), browsed.unnamed), (4, 0, true));
        assert!(browsed.index_problems.is_empty());

        let data = LocalStore::open(&library.join(".photoflock")).unwrap();
        let file = flock_format::json::Json::parse(format!(r#"{{"libraryID":"{ID}"}}"#).as_bytes()).unwrap();
        data.write("library.json", &flock_format::envelope::Envelope::new("library", "library", 1, 0, "mac", file).encode()).unwrap();
        // The Mac's index dates a and b; the base layer dates a otherwise (the Mac's row wins) and c.
        let (july, july_later, august) = (1_720_000_000.0, 1_720_100_000.0, 1_723_000_000.0);
        publish(&data, ID, &[dated("2024/a.jpg", july), dated("2024/b.jpg", july_later)]);
        publish(&data, &browse_index::base_layer_id(ID), &[dated("2024/a.jpg", august), dated("2024/c.jpg", august)]);

        let browsed = browse(&source, &cache, &never).unwrap();
        assert!(browsed.index_problems.is_empty() && !browsed.unnamed, "{:?}", browsed.index_problems);
        assert_eq!(browsed.month_keys(), ["2024-08", "2024-07", UNDATED]);
        let paths = |month: &str| browsed.months[month].iter().map(|e| e.file.path.as_str()).collect::<Vec<_>>();
        assert_eq!(paths("2024-07"), ["2024/b.jpg", "2024/a.jpg"], "newest first");
        assert_eq!(paths("2024-08"), ["2024/c.jpg"]);
        assert_eq!(paths(UNDATED), ["2024/d.jpg"]);
        assert_eq!((browsed.photos(), browsed.indexed(), browsed.fetched), (4, 3, 2), "a month of each layer");
        assert!(browsed.complete);

        // Read again with nothing changed: nothing fetched, the same months.
        let again = browse(&source, &cache, &never).unwrap();
        assert_eq!((again.fetched, again.months), (0, browsed.months));
        let _ = std::fs::remove_dir_all(&temp);
    }
}
