//! Pairing the files a source lists with browse index rows. By the content hash the listing carries, which follows a
//! file moved or renamed since the index was written; otherwise by path (encodings.md, "Matching a file across
//! devices") and size, but only when one side has no hash of that kind: two different hashes are two different files,
//! whatever the size. Rows for files no longer listed pair with nothing.
//!
//! A file can be matched against two sets of rows: a Mac's index first, then a helper's base layer for the files the
//! Mac's index has no row for. A Mac's row wins whenever it matches.

use crate::source::ListedFile;
use flock_format::browse_index::Row;
use flock_format::paths::{file_key, FileKeys};
use std::collections::HashMap;

/// Which content hash a listing carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListingHash {
    Dropbox,
    OneDrive,
    Sha256,
}

impl ListingHash {
    /// The row's hash of this kind, lowercase; None when it records none.
    pub fn of(self, row: &Row) -> Option<String> {
        match self {
            ListingHash::Dropbox => row.dropbox.as_deref(),
            // Rows keep fields the helper doesn't write among the others.
            ListingHash::OneDrive => row.other.get("onedrive").and_then(flock_format::json::Json::as_str),
            ListingHash::Sha256 => row.sha256.as_deref(),
        }
        .map(str::to_ascii_lowercase)
    }
}

/// The row a listed file matched.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Match<'a> {
    pub row: &'a Row,
    /// The row describes the file at another path (moved or renamed since): what it says of its folder (event,
    /// categories) no longer holds; what belongs to the bytes (people, scans) does.
    pub moved: bool,
}

/// Each file's match, by its index in `files`: against `rows`, then the files they leave unmatched against `fallback`.
pub fn match_rows<'a>(files: &[ListedFile], rows: &'a [Row], fallback: &'a [Row], kind: Option<ListingHash>) -> Vec<Option<Match<'a>>> {
    let mut result = match_against(files, rows, kind);
    if !fallback.is_empty() {
        let rest: Vec<usize> = (0..files.len()).filter(|&i| result[i].is_none()).collect();
        let unmatched: Vec<ListedFile> = rest.iter().map(|&i| files[i].clone()).collect();
        for (i, found) in rest.into_iter().zip(match_against(&unmatched, fallback, kind)) {
            result[i] = found;
        }
    }
    result
}

fn match_against<'a>(files: &[ListedFile], rows: &'a [Row], kind: Option<ListingHash>) -> Vec<Option<Match<'a>>> {
    let mut by_hash: HashMap<String, Vec<&'a Row>> = HashMap::new();
    if let Some(kind) = kind {
        for row in rows {
            if let Some(hash) = kind.of(row) {
                by_hash.entry(hash).or_default().push(row);
            }
        }
    }
    let by_path = FileKeys::new(rows, |row: &Row| row.path.as_str());
    files
        .iter()
        .map(|file| {
            let file_hash = kind.and(file.content_hash.as_ref()).map(|hash| hash.to_ascii_lowercase());
            if let Some(candidates) = file_hash.as_ref().and_then(|hash| by_hash.get(hash)) {
                // Copies of one photo share a hash: the one at this path if it's there, else the first by path.
                let key = file_key(&file.path);
                return match candidates.iter().find(|row| file_key(&row.path) == key) {
                    Some(same) => Some(Match { row: same, moved: false }),
                    None => candidates.iter().min_by(|a, b| a.path.cmp(&b.path)).map(|row| Match { row, moved: true }),
                };
            }
            let row = by_path.get(&file.path)?;
            let row_hash = kind.and_then(|kind| kind.of(row));
            (row.size == file.size && (row_hash.is_none() || file_hash.is_none())).then_some(Match { row, moved: false })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::browse_index::Kind;

    fn row(path: &str, size: i64, sha: Option<&str>) -> Row {
        Row {
            path: path.into(),
            size,
            modified: 0,
            sha256: sha.map(String::from),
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

    fn file(path: &str, size: i64, hash: Option<&str>) -> ListedFile {
        ListedFile { path: path.into(), kind: flock_format::media_kind::MediaKind::Image, size, modified_ns: 0, content_hash: hash.map(String::from) }
    }

    #[test]
    fn pairs_by_hash_then_path_and_size() {
        let rows = [row("2024/A.jpg", 5, Some("aa")), row("2024/b.jpg", 7, None), row("2024/c.jpg", 9, Some("cc"))];
        let files = [
            file("2024/a.jpg", 5, None),            // another spelling of the path
            file("Moved/b2.jpg", 7, None),          // no hash: path only, so no match
            file("Elsewhere/x.jpg", 1, Some("CC")), // moved, found by hash
            file("2024/b.jpg", 8, None),            // the size changed
            file("2024/c.jpg", 9, Some("dd")),      // a different hash at the same path: another file
        ];
        let found = match_rows(&files, &rows, &[], Some(ListingHash::Sha256));
        let paths: Vec<_> = found.iter().map(|m| m.map(|m| (m.row.path.as_str(), m.moved))).collect();
        assert_eq!(paths, [Some(("2024/A.jpg", false)), None, Some(("2024/c.jpg", true)), None, None]);
        // Without hashes, path and size alone; the base layer fills in what the Mac's rows don't.
        let base = [row("Moved/b2.jpg", 7, None)];
        let found = match_rows(&files, &rows, &base, None);
        assert_eq!(found[1].unwrap().row.path, "Moved/b2.jpg");
        assert_eq!(found[4].unwrap().row.path, "2024/c.jpg");
    }
}
