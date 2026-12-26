//! A folder one writer owns, indexed by a manifest the writer saves last: files are write-once under a name never
//! reused for other bytes, a file the manifest stops listing stays for the retiring delay, and anything else in the
//! folder is swept when the manifest is next saved, once it is as old as the retiring delay.

use crate::store::Store;
use crate::{Result, StoreError};
use flock_format::manifest::{self, Entry, Manifest, Retired};
use std::collections::{BTreeMap, HashMap, HashSet};

pub struct ManifestedFolder<'a> {
    pub store: &'a dyn Store,
    /// Relative to the store.
    pub path: String,
    /// Names at the top level that aren't the writer's files and are never swept (a browse index's `lease.json`).
    pub foreign_names: Vec<String>,
}

/// What `update` saved.
#[derive(Clone, Debug)]
pub struct Update {
    pub manifest: Manifest,
    /// The folder had no manifest before, or only the placeholder of a change that failed: whatever was published
    /// earlier is gone.
    pub started_fresh: bool,
    /// A new manifest was written.
    pub saved: bool,
}

/// A change in progress: the manifest as it was, and the files the new one will list (at first, the same ones).
pub struct Transaction<'f, 'a> {
    pub previous: Manifest,
    pub files: Vec<Entry>,
    pub attributes: Option<BTreeMap<String, String>>,
    folder: &'f ManifestedFolder<'a>,
    /// What the folder holds, listed when first needed: a file already there isn't written again.
    stored: Option<StoredFiles>,
}

impl Transaction<'_, '_> {
    /// Adds `data` as `<prefix><hash>.<ext>`, named by its SHA-256 so a reader holding an older manifest never finds other
    /// bytes under a name it lists. Bytes already there are kept as they are; anything else there (gone, damaged) is
    /// written again. Through a store whose listing has content hashes that's checked from one listing of the
    /// folder, so a cloud store doesn't download every unchanged file each time; elsewhere the file is read back.
    pub fn add_hashed(&mut self, data: &[u8], prefix: &str, extension: &str, items: Option<i64>) -> Result<Entry> {
        let entry = hashed_entry(data, prefix, extension, items);
        if !self.files.iter().any(|e| e.is_same_file(&entry)) {
            self.files.push(entry.clone());
        }
        if self.stored.is_none() {
            self.stored = Some(StoredFiles::list(self.folder)?);
        }
        let path = self.folder.store_path(&entry.path);
        let there = self.stored.as_ref().expect("listed").holds(self.folder, &entry, data)?;
        if !there {
            self.folder.store.write(&path, data)?;
            self.stored.as_mut().expect("listed").wrote(&entry, data);
        }
        Ok(entry)
    }
}

/// Which files a folder already holds: checked against one listing's content hashes for a store that has them
/// (`Store::content_hashes`), so a cloud store downloads nothing, and by reading each file back elsewhere.
struct StoredFiles(Option<HashMap<String, String>>);

impl StoredFiles {
    fn list(folder: &ManifestedFolder) -> Result<Self> {
        Ok(StoredFiles(folder.store.content_hashes(&folder.path)?))
    }

    /// Whether `entry`'s file is there and holds exactly `data`.
    fn holds(&self, folder: &ManifestedFolder, entry: &Entry, data: &[u8]) -> Result<bool> {
        Ok(match &self.0 {
            Some(hashes) => hashes.get(&entry.path.to_lowercase()) == Some(&dropbox_content_hash(data)),
            None => folder.store.data(&folder.store_path(&entry.path))?.is_some_and(|stored| entry.verifies(&stored)),
        })
    }

    fn wrote(&mut self, entry: &Entry, data: &[u8]) {
        if let Some(hashes) = &mut self.0 {
            hashes.insert(entry.path.to_lowercase(), dropbox_content_hash(data));
        }
    }
}

/// `data`'s entry, named `<prefix><hash>.<ext>` by its SHA-256.
fn hashed_entry(data: &[u8], prefix: &str, extension: &str, items: Option<i64>) -> Entry {
    let mut entry = Entry::of("", data);
    entry.path = format!("{prefix}{}.{extension}", &entry.sha256[..16]);
    entry.items = items;
    entry
}

impl<'a> ManifestedFolder<'a> {
    pub fn new(store: &'a dyn Store, path: &str, foreign_names: &[&str]) -> Self {
        ManifestedFolder { store, path: path.to_string(), foreign_names: foreign_names.iter().map(|s| s.to_string()).collect() }
    }

    pub fn store_path(&self, relative: &str) -> String {
        format!("{}/{relative}", self.path)
    }

    /// The manifest, nil when there is none. An error when it's there but can't be read, so no caller takes an
    /// unreadable manifest for a missing one.
    pub fn manifest(&self) -> Result<Option<Manifest>> {
        let path = self.store_path(manifest::NAME);
        match self.store.data(&path)? {
            None => Ok(None),
            Some(data) => Manifest::decode(&data).map(Some).map_err(|e| StoreError::Format(path, e)),
        }
    }

    /// The bytes of `entry`'s file once they match what the manifest lists.
    pub fn verified_data(&self, entry: &Entry) -> Result<Option<Vec<u8>>> {
        Ok(self.store.data(&self.store_path(&entry.path))?.filter(|data| entry.verifies(data)))
    }

    /// Makes the folder list exactly `files` (each `(prefix, extension, bytes, items)`, added by its hash) and
    /// `attributes`, writing only files not there already, along with what it lists now that `keep` accepts (another
    /// writer's part of a shared folder). Returns what was saved and how many files were new.
    pub fn replace_with(
        &self,
        now: i64,
        retiring: i64,
        refresh_after: i64,
        files: impl IntoIterator<Item = (String, &'static str, Vec<u8>, i64)>,
        attributes: Option<BTreeMap<String, String>>,
        keep: impl Fn(&Entry) -> bool,
    ) -> Result<(Update, usize)> {
        self.update(now, retiring, refresh_after, |transaction| {
            let before: HashSet<String> = transaction.files.iter().map(|e| e.sha256.clone()).collect();
            transaction.files.retain(|e| keep(e));
            let mut written = 0;
            for (prefix, extension, data, items) in files {
                let entry = transaction.add_hashed(&data, &prefix, extension, Some(items))?;
                written += usize::from(!before.contains(&entry.sha256));
            }
            if attributes.is_some() {
                transaction.attributes = attributes;
            }
            Ok(written)
        })
    }

    /// Whether `replace_with` (keeping nothing else) would change nothing: the manifest lists exactly `files` and
    /// `attributes`, isn't due its refresh, and every file is there whole. Writes nothing, so a writer can ask before
    /// it takes the folder's lease.
    pub fn is_already(
        &self,
        now: i64,
        refresh_after: i64,
        files: impl IntoIterator<Item = (String, &'static str, Vec<u8>, i64)>,
        attributes: &BTreeMap<String, String>,
    ) -> Result<bool> {
        let Some(manifest) = self.manifest()? else { return Ok(false) };
        if manifest.is_placeholder() || manifest.attributes.as_ref() != Some(attributes) || now - manifest.written_at >= refresh_after {
            return Ok(false);
        }
        let stored = StoredFiles::list(self)?;
        let mut entries = Vec::new();
        for (prefix, extension, data, items) in files {
            let entry = hashed_entry(&data, &prefix, extension, Some(items));
            if !manifest.files.iter().any(|e| e.is_same_file(&entry)) || !stored.holds(self, &entry, &data)? {
                return Ok(false);
            }
            entries.push(entry);
        }
        Ok(same_files(&entries, &manifest.files))
    }

    /// Changes the folder: the one way to write it. Holds the folder's lock, reads the manifest strictly, runs `body`,
    /// then saves a manifest listing exactly `transaction.files`. When `body` fails no manifest is saved, and what it
    /// added is swept next time. When nothing is listed differently the manifest is left alone unless it's
    /// `refresh_after` old.
    pub fn update<T>(&self, now: i64, retiring: i64, refresh_after: i64, body: impl FnOnce(&mut Transaction) -> Result<T>) -> Result<(Update, T)> {
        let mut body = Some(body);
        let mut outcome = None;
        self.store.locked(&self.path, &mut || {
            let body = body.take().expect("runs once");
            outcome = Some(self.update_locked(now, retiring, refresh_after, body)?);
            Ok(())
        })?;
        Ok(outcome.expect("ran"))
    }

    fn update_locked<T>(&self, now: i64, retiring: i64, refresh_after: i64, body: impl FnOnce(&mut Transaction) -> Result<T>) -> Result<(Update, T)> {
        let previous = match self.manifest()? {
            Some(manifest) => manifest,
            None => {
                let found = self.stored_files()?;
                if !found.iter().all(|f| self.is_foreign_copy(f)) {
                    // Files with no manifest: leftovers once they've sat here a while; recent ones may still be
                    // arriving with their manifest. The change time counts, which a sync client can't backdate.
                    // A change time that can't be read is an error, never "long ago".
                    for f in &found {
                        let settled = self.is_foreign_copy(f) || self.store.changed_at(&self.store_path(f))?.is_none_or(|at| now - at >= retiring);
                        if !settled {
                            return Err(StoreError::UnlistedFiles(found));
                        }
                    }
                }
                // A placeholder first, so a crash before the real manifest leaves files `commit` can sweep later.
                let placeholder = Manifest::placeholder(now);
                self.write(&placeholder)?;
                placeholder
            }
        };
        let started_fresh = previous.is_placeholder();
        let mut transaction = Transaction {
            files: previous.files.clone(),
            attributes: previous.attributes.clone(),
            previous: previous.clone(),
            folder: self,
            stored: None,
        };
        let result = body(&mut transaction)?;
        let Transaction { files, attributes, .. } = transaction;
        if !started_fresh && same_files(&files, &previous.files) && attributes == previous.attributes && now - previous.written_at < refresh_after {
            return Ok((Update { manifest: previous, started_fresh: false, saved: false }, result));
        }
        let manifest = self.commit(files, attributes, &previous, now, retiring)?;
        Ok((Update { manifest, started_fresh, saved: true }, result))
    }

    /// A sync client's copy of one of `foreign_names` at the top level (`lease (Sam's conflicted copy).json`).
    fn is_foreign_copy(&self, relative: &str) -> bool {
        if relative.contains('/') {
            return false;
        }
        let (stem, ext) = flock_format::paths::split_name(relative);
        self.foreign_names.iter().any(|foreign| {
            let (foreign_stem, foreign_ext) = flock_format::paths::split_name(foreign);
            ext == foreign_ext && stem.starts_with(&format!("{foreign_stem} "))
        })
    }

    fn commit(
        &self,
        files: Vec<Entry>,
        attributes: Option<BTreeMap<String, String>>,
        previous: &Manifest,
        now: i64,
        retiring: i64,
    ) -> Result<Manifest> {
        // A file keeps the revision that first listed it; revisions only grow, the clock's seconds the floor.
        let revision = (previous.revision.unwrap_or(0) + 1).max(now);
        let mut files: Vec<Entry> = files
            .into_iter()
            .map(|mut entry| {
                entry.revision = Some(previous.files.iter().find(|p| p.is_same_file(&entry)).and_then(|p| p.revision).unwrap_or(revision));
                entry
            })
            .collect();
        let listed: HashSet<String> = files.iter().map(|e| e.path.clone()).collect();
        let mut retired: Vec<Retired> = previous.retired.iter().filter(|r| !listed.contains(&r.path)).cloned().collect();
        let known: HashSet<String> = retired.iter().map(|r| r.path.clone()).collect();
        for entry in &previous.files {
            if !listed.contains(&entry.path) && !known.contains(&entry.path) {
                retired.push(Retired { path: entry.path.clone(), retired_at: now });
            }
        }
        retired.retain(|r| now - r.retired_at < retiring);
        files.sort_by(|a, b| a.path.cmp(&b.path));
        retired.sort_by(|a, b| a.path.cmp(&b.path));
        let manifest = Manifest { format: manifest::FORMAT, written_at: now, files, retired, fresh: None, revision: Some(revision), attributes };
        self.write(&manifest)?;
        // In any letter case: a cloud store lists a folder in the case it was made in, which may not be ours.
        let kept: HashSet<String> = listed.iter().chain(manifest.retired.iter().map(|r| &r.path)).map(|p| p.to_lowercase()).collect();
        for stray in self.stored_files()? {
            // Only once it has sat here for the retiring delay: a recent unlisted file may be another writer's, on
            // another copy of a synced folder, arriving ahead of its manifest (two devices that each believed they held
            // the lease). Sweeping it would delete what that writer's manifest lists. A change time that can't be read
            // keeps the file for now.
            let path = self.store_path(&stray);
            if !kept.contains(&stray.to_lowercase()) && self.store.changed_at(&path).ok().flatten().is_some_and(|at| now - at >= retiring) {
                let _ = self.store.remove(&path);
            }
        }
        self.store.remove_empty_folders(&self.path);
        Ok(manifest)
    }

    fn write(&self, manifest: &Manifest) -> Result<()> {
        self.store.write(&self.store_path(manifest::NAME), &manifest.encode())
    }

    /// The files in the folder besides the manifest and the foreign names, relative to it; hidden ones left out.
    pub fn stored_files(&self) -> Result<Vec<String>> {
        Ok(self.store.files(&self.path)?.into_iter().filter(|f| f != manifest::NAME && !self.foreign_names.contains(f)).collect())
    }
}

/// The same files listed, whatever the bookkeeping says.
pub fn same_files(a: &[Entry], b: &[Entry]) -> bool {
    let keys = |entries: &[Entry]| entries.iter().map(|e| (e.path.clone(), e.size, e.sha256.clone())).collect::<HashSet<_>>();
    keys(a) == keys(b)
}

fn dropbox_content_hash(data: &[u8]) -> String {
    flock_format::hashes::hex(&flock_format::hashes::ContentHasher::of(data).dropbox)
}
