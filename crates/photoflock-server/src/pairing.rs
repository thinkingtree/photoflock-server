//! What a root's files give to publish: a digest record and a browse-index row for each photo read from the bytes.
//! The Archive and the library's own photos both come through here.
//!
//! The library's photos are read from a folder that's usually a mirror of the library's cloud folder (Synology Cloud
//! Sync's download-only copy of Dropbox), which can lag the cloud or hold what the cloud no longer does. So when the
//! library's storage lists its files with content hashes ([`Store::cloud_files`](flock_store::Store), Dropbox),
//! **the cloud wins**: each photo it lists pairs with the folder's file at the same path (or the same path in another
//! case where only one file has it, Dropbox's names being case-insensitive) when their Dropbox content hashes agree,
//! and is published under the cloud's path and time. A photo the folder has no matching copy of is published from what
//! was read of it through the cloud ([`crate::cloud_reads`], by its content hash) once it has been downloaded, and is
//! wanted for download until then. A photo the cloud lists without a hash, and one only the folder still holds, are
//! left out: the phone dates what has no row itself, from its own listing, so a row is published only where its facts
//! were read from the very bytes the cloud holds. A folder with no copy on the NAS (Camera Uploads) is paired with
//! nothing read: every photo comes through the cloud.
//!
//! Without such a listing (the Archive, or a library whose `.photoflock` is a folder on the NAS) the folder is the
//! root, and every file read is published.
//!
//! The cloud's time is its client modification time, which the Mac's synced copy of each file carries, so a Mac
//! adopting these digests (by path, size and time) and a phone pairing rows find the same files.

use crate::catalog::Known;
use crate::cloud_reads::CloudRead;
use flock_format::browse_index::Row;
use flock_format::digest_list::DigestRecord;
use flock_format::hashes::hex;
use flock_format::media_kind::{kind_of_path, path_is_ignored, MediaKind};
use flock_format::paths::FileKeys;
use flock_media::row::{row, FileFacts, RowRules};
use flock_store::CloudFile;

const NANOS: i64 = 1_000_000_000;

/// What a root's photos give to publish.
#[derive(Debug, Default)]
pub struct Paired {
    pub records: Vec<DigestRecord>,
    pub rows: Vec<Row>,
    /// Photos read from the folder: each has a record and (when it's a photo, RAW or video) a row.
    pub read: usize,
    /// With a listing, photos published from what was read of them through the cloud.
    pub from_cloud: usize,
    /// With a listing, photos with a content hash that nothing has read yet: to download.
    pub wanted: Vec<CloudFile>,
    /// With a listing, the photos it lists.
    pub listed: usize,
    /// With a listing, those of them the folder holds at the same path with other content.
    pub differing: usize,
}

impl Paired {
    /// Listed photos neither the folder nor the cloud's reads had: left to the phone and the Macs for now.
    pub fn not_read(&self) -> usize {
        self.listed.saturating_sub(self.read + self.from_cloud)
    }

    /// For the status page: when the folder holds under half of what the cloud lists, it may be catching up, or not
    /// be the library's mirror at all. Nothing wrong is published either way (only what matches is), so it's a note.
    pub fn note(&self, folder: &str) -> Option<String> {
        (self.listed > 0 && self.read * 2 < self.listed).then(|| {
            format!(
                "{folder} holds {} of the {} photos the library lists, {} more with other content: still syncing, or not the library's mirror?",
                self.read, self.listed, self.differing
            )
        })
    }

    /// A photo read (from the folder, or through the cloud: `through_cloud`), under `path`, `size` and `modified_ns`
    /// (the cloud's, when there's a listing). `file_number`: the file's inode, for a record of the folder's file as it
    /// was read.
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        known: &Known,
        kind: MediaKind,
        path: &str,
        size: i64,
        modified_ns: i64,
        file_number: Option<u64>,
        rules: &RowRules,
        through_cloud: bool,
    ) {
        self.records.push(DigestRecord {
            path: path.to_string(),
            size,
            modified: modified_ns.div_euclid(NANOS),
            sha256: known.hashes.sha256,
            dropbox: Some(known.hashes.dropbox),
            file_number,
        });
        let facts = FileFacts { path, size, modified: modified_ns as f64 / 1e9, kind };
        if let Some(row) = row(&facts, Some(&known.hashes), &known.facts, rules) {
            self.rows.push(row);
        }
        if through_cloud {
            self.from_cloud += 1;
        } else {
            self.read += 1;
        }
    }
}

/// A photo, RAW or video (a sidecar, a hidden or system name, or another file has no row).
pub(crate) fn media(path: &str) -> Option<MediaKind> {
    match kind_of_path(path) {
        Some(MediaKind::Sidecar) | None => None,
        Some(_) if path_is_ignored(path) => None,
        kind => kind,
    }
}

/// What was read through the cloud of the file with a content hash ([`crate::cloud_reads::CloudReads::get`]).
pub type FromCloud<'a> = &'a dyn Fn(&str) -> Option<CloudRead>;

/// Pairs the cloud's listing (`cloud`, nil for storage that keeps none) with what was read of the folder (`read`) and
/// through the cloud (`from_cloud`): the records and rows to publish, and what's still to download. `file_numbers`: the
/// records of files read from the folder carry their inodes, for a reader on this machine (a Mac app beside its server).
pub fn pair(cloud: Option<&[CloudFile]>, read: &[(Known, MediaKind)], rules: &RowRules, from_cloud: FromCloud, file_numbers: bool) -> Paired {
    // One record and at most one row a photo read: sized once, not doubled past it (a 74,000-photo Archive's rows held
    // room for 131,072).
    let mut paired = Paired { records: Vec::with_capacity(read.len()), rows: Vec::with_capacity(read.len()), ..Default::default() };
    let Some(cloud) = cloud else {
        for (file, kind) in read {
            paired.push(file, *kind, &file.path, file.size, file.modified_ns, file_numbers.then_some(file.inode as u64), rules, false);
        }
        return paired;
    };
    // The same file in another case or normalization, where only one file has it (`paths::FileKeys`).
    let keys = FileKeys::new(read.iter().map(|(known, _)| known), |known| known.path.as_str());
    for file in cloud {
        let Some(kind) = media(&file.path) else { continue };
        paired.listed += 1;
        let copy = keys.get(&file.path);
        let Some(hash) = file.content_hash.as_deref() else { continue };
        if let Some(copy) = copy {
            if hash == hex(&copy.hashes.dropbox) {
                let modified_ns = file.modified.map(|s| s.saturating_mul(NANOS)).unwrap_or(copy.modified_ns);
                paired.push(copy, kind, &file.path, file.size.unwrap_or(copy.size), modified_ns, None, rules, false);
                continue;
            }
            paired.differing += 1;
        }
        // Not in the folder as the cloud has it: what was read through the cloud, if anything.
        let (Some(size), Some(modified)) = (file.size, file.modified) else { continue };
        match from_cloud(hash) {
            Some(read) => {
                let modified_ns = modified.saturating_mul(NANOS);
                let known =
                    Known { path: file.path.clone(), size, modified_ns, inode: 0, sidecar: String::new(), hashes: read.hashes, facts: read.facts };
                paired.push(&known, kind, &file.path, size, modified_ns, None, rules, true);
                // An older reader's: it stands until read again.
                if !read.current {
                    paired.wanted.push(file.clone());
                }
            }
            None => paired.wanted.push(file.clone()),
        }
    }
    paired
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::dates::{DateFallback, Zone};
    use flock_format::hashes::ContentHasher;

    fn none(_: &str) -> Option<CloudRead> {
        None
    }

    fn rules() -> RowRules {
        RowRules { zone: Zone::Fixed(0), fallback: DateFallback::DEFAULT, now: 1_800_000_000 }
    }

    fn known(path: &str, bytes: &[u8]) -> (Known, MediaKind) {
        let known = Known {
            path: path.into(),
            size: bytes.len() as i64,
            modified_ns: 1_700_000_123_456_789_000,
            inode: 1,
            sidecar: String::new(),
            hashes: ContentHasher::of(bytes),
            facts: flock_media::MediaFacts::default(),
        };
        (known, kind_of_path(path).unwrap())
    }

    fn cloud(path: &str, bytes: &[u8]) -> CloudFile {
        CloudFile {
            path: path.into(),
            size: Some(bytes.len() as i64),
            modified: Some(1_600_000_000),
            content_hash: Some(hex(&ContentHasher::of(bytes).dropbox)),
        }
    }

    #[test]
    fn the_cloud_wins_and_only_what_matches_it_is_published() {
        let read = [known("2024/a.jpg", b"a"), known("2024/B.JPG", b"b"), known("2024/changed.jpg", b"old"), known("2024/gone.jpg", b"gone")];
        let mut document = cloud("2024/doc.jpg", b"d");
        document.content_hash = None;
        let listing = [
            cloud("2024/a.jpg", b"a"),
            // Another case, the same file.
            cloud("2024/b.jpg", b"b"),
            cloud("2024/changed.jpg", b"new"),
            cloud("2024/not-mirrored.mov", b"m"),
            document,
            cloud("2024/a.xmp", b"x"),
            cloud("notes.txt", b"t"),
        ];
        let paired = pair(Some(&listing), &read, &rules(), &none, false);
        let paths: Vec<&str> = paired.rows.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["2024/a.jpg", "2024/b.jpg"]);
        assert_eq!((paired.read, paired.listed, paired.differing, paired.not_read()), (2, 5, 1, 3));
        // Wanted from the cloud: the changed photo and the one not mirrored (not the one with no hash).
        let wanted: Vec<&str> = paired.wanted.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(wanted, vec!["2024/changed.jpg", "2024/not-mirrored.mov"]);
        // Under the cloud's path and time.
        let records: Vec<(&str, i64)> = paired.records.iter().map(|r| (r.path.as_str(), r.modified)).collect();
        assert_eq!(records, vec![("2024/a.jpg", 1_600_000_000), ("2024/b.jpg", 1_600_000_000)]);
        assert_eq!(paired.rows[0].modified, 1_600_000_000);
        assert_eq!(paired.rows[0].sha256.as_deref(), Some(hex(&ContentHasher::of(b"a").sha256).as_str()));
        assert!(paired.note("/library").is_some(), "2 of 5: a note, and still published");
    }

    #[test]
    fn another_folder_publishes_nothing_and_says_so() {
        let read = [known("x/1.jpg", b"1"), known("x/2.jpg", b"2")];
        let paired = pair(Some(&[cloud("y/1.jpg", b"1"), cloud("x/2.jpg", b"two")]), &read, &rules(), &none, false);
        assert!(paired.rows.is_empty() && paired.records.is_empty());
        assert!(paired.note("/library").unwrap().contains("0 of the 2"));
        // A mirror catching up: no note.
        let paired = pair(Some(&[cloud("x/1.jpg", b"1"), cloud("x/2.jpg", b"2"), cloud("x/3.jpg", b"3")]), &read, &rules(), &none, false);
        assert_eq!((paired.rows.len(), paired.note("/library")), (2, None));
        // An empty library has nothing to say.
        assert_eq!(pair(Some(&[]), &read, &rules(), &none, false).note("/library"), None);
    }

    #[test]
    fn what_was_read_through_the_cloud_fills_in_by_content_hash() {
        let read_files = [known("2024/a.jpg", b"a")];
        let listing = [cloud("2024/a.jpg", b"a"), cloud("2024/moved.jpg", b"downloaded"), cloud("2024/new.jpg", b"new")];
        let downloaded = ContentHasher::of(b"downloaded");
        let read = |current| CloudRead { hashes: downloaded, facts: flock_media::MediaFacts::default(), current };
        let from_cloud = |hash: &str| (hash == hex(&downloaded.dropbox)).then(|| read(true));
        let paired = pair(Some(&listing), &read_files, &rules(), &from_cloud, false);
        assert_eq!((paired.read, paired.from_cloud, paired.not_read()), (1, 1, 1));
        let rows: Vec<(&str, Option<&str>)> = paired.rows.iter().map(|r| (r.path.as_str(), r.sha256.as_deref())).collect();
        assert_eq!(rows[1], ("2024/moved.jpg", Some(hex(&downloaded.sha256).as_str())));
        assert_eq!(paired.records.len(), 2);
        assert_eq!(paired.wanted.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), vec!["2024/new.jpg"]);
        // A folder with no copy on the NAS: everything through the cloud.
        let paired = pair(Some(&listing), &[], &rules(), &from_cloud, false);
        assert_eq!((paired.read, paired.from_cloud, paired.wanted.len()), (0, 1, 2));
        // An older reader's read stands, and is wanted again.
        let stale = |hash: &str| (hash == hex(&downloaded.dropbox)).then(|| read(false));
        let paired = pair(Some(&listing), &read_files, &rules(), &stale, false);
        assert_eq!((paired.from_cloud, paired.wanted.len()), (1, 2));
    }

    #[test]
    fn with_no_listing_the_folder_is_the_root() {
        let read = [known("a.jpg", b"a"), known("b.mov", b"b")];
        let paired = pair(None, &read, &rules(), &none, false);
        assert_eq!((paired.rows.len(), paired.records.len(), paired.read), (2, 2, 2));
        // Whole seconds in the digest list, the file's own time (to the nanosecond) for the row.
        assert_eq!(paired.records[0].modified, 1_700_000_123);
        assert_eq!(paired.rows[0].modified, 1_700_000_123);
    }

    /// Beside a Mac app, a folder's records carry their inodes; elsewhere, and for a cloud listing's stamp, none.
    #[test]
    fn only_a_folders_records_on_a_mac_carry_inodes() {
        let read = [known("a.jpg", b"a")];
        assert_eq!(pair(None, &read, &rules(), &none, true).records[0].file_number, Some(1));
        assert_eq!(pair(None, &read, &rules(), &none, false).records[0].file_number, None);
        assert_eq!(pair(Some(&[cloud("a.jpg", b"a")]), &read, &rules(), &none, true).records[0].file_number, None);
    }

    #[test]
    fn two_files_one_name_in_different_cases_pair_only_exactly() {
        let read = [known("a.jpg", b"one"), known("A.jpg", b"two")];
        // Two candidates by case: neither is taken.
        assert_eq!(pair(Some(&[cloud("a.JPG", b"one")]), &read, &rules(), &none, false).read, 0);
        let listing = [cloud("a.jpg", b"one"), cloud("x.JPG", b"x")];
        let paired = pair(Some(&listing), &[read[0].clone(), read[1].clone(), known("X.jpg", b"x")], &rules(), &none, false);
        assert_eq!(paired.read, 2);
    }
}
