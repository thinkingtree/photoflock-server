# Manifests, writing and leases

`.photoflock` usually sits in a folder a cloud client syncs, so files arrive at other devices one at a time, in any
order, sometimes late. The rules on this page make sure a reader never reads half a file, never mixes files from two
versions, and never takes a missing file for an empty one.

## Write-then-rename

Nearly every file is written whole to a temporary file, flushed to disk, then renamed over its destination (the
exceptions are below). A reader sees the
old file or the new one, never part of one.

- The Mac app makes its temporary file in the system's temporary items folder when the library is on the startup
  disk, and otherwise at the top of `.photoflock` as `.tmp-<UUID>.<extension>` (upper-case UUID, hidden). It removes
  `.tmp-*` files there that are more than an hour old.
- The helper, writing to a folder, uses `.photoflock/.tmp-<UUID>.photoflock-tmp`, so a sync client can be told to
  skip them. Writing through Dropbox's API it makes no temporary files.
- A file being moved aside (a lease being replaced) is renamed, read, then removed. The Mac names it
  `.tmp-retired-<UUID>.json`; the helper `.tmp-retired-<UUID>.photoflock-tmp`.

Readers skip every hidden name, so they never see a temporary file.

Two operations are not write-then-rename:

- **Create exclusively** (leases): created only where no file is, in one small write.
- **Write exclusively** (print orders): written to a temporary file, then renamed into place only if nothing is
  there (on macOS, `renamex_np` with `RENAME_EXCL`, falling back to `link` where the file system lacks it).
- **Numbered packs**: renamed into place with an exclusive rename, taking the next number if one is taken. Where the
  file system has no exclusive rename, the folder's lock covers a check followed by a rename.

## Manifested folders

`facts/<device>/`, `index/<id>/` and `index/<id>.base/` are manifested folders. Each has one writer at a time, and a
`manifest.json` that lists every file the folder holds for readers.

### `manifest.json`

Pretty JSON with sorted keys, **no final newline**.

| Key | Type | Meaning |
|---|---|---|
| `format` | integer | The manifest format. Currently **1**. |
| `writtenAt` | date string | When it was saved. |
| `files` | array | The files the folder holds, sorted by `path`. |
| `retired` | array | Files no longer listed, still kept a while: `{"path": string, "retiredAt": date}`, sorted by `path`. |
| `fresh` | `true`, optional | Only in a placeholder (below). |
| `revision` | integer, optional | Grows with every save. |
| `attributes` | object of strings, optional | What the folder is. Browse indexes use it; `facts/` doesn't. |

Each `files` entry:

| Key | Type | Meaning |
|---|---|---|
| `path` | string | Relative to the folder, `/` between names. |
| `size` | integer | Bytes. |
| `sha256` | string | SHA-256 of the whole file, lowercase hex. |
| `items` | integer, optional | How many records or rows the file holds. |
| `revision` | integer, optional | The manifest revision that first listed these bytes at this path. |

`revision` is `max(previous revision + 1, now in whole seconds since 1970)`. A listed file keeps the revision it was
first listed with as long as its path, size and hash stay the same. Readers use revisions only for ordering; they
detect a change by `sha256`.

### Reading a manifested folder

1. Read `manifest.json`. If it isn't there, the folder holds nothing yet.
2. If it is there but can't be read, or its `format` is above 1, stop: this is an error, **not** an empty folder.
3. If `fresh` is `true`, the folder holds nothing yet: its writer is starting over.
4. Read only the files in `files`. Use a file only once its size and SHA-256 match its entry; until then it hasn't
   finished syncing. Try again later.
5. Ignore everything else in the folder, `retired` files included.

`conformance/format/golden/manifests/` holds two manifests the Mac app wrote, one a placeholder.

### Writing a manifested folder

1. Hold the folder's writer lease, where it has one (browse indexes), and the folder's lock on your own machine.
2. If the folder has no manifest:
   - If it holds files that arrived recently, they may be another writer's, still arriving ahead of their manifest:
     stop and try later. The Mac app and the helper wait until every such file's change time is at least the retiring
     delay old.
   - Otherwise write a placeholder first: `{"files": [], "format": 1, "fresh": true, "retired": [], "writtenAt": ...}`.
     A crash before the real manifest then leaves files the next save sweeps.
3. Write each new data file (write-then-rename) under a name never used for other bytes (below). Leave files already
   there alone.
4. **Save the manifest last**, after every file it lists is in place. This is what makes a change visible.
5. Entries no longer listed move to `retired`, with `retiredAt` now. Retired entries older than the retiring delay are
   dropped.
6. Remove every file in the folder that is neither listed nor retired (except hidden names and the folder's lease)
   and whose change time is at least the retiring delay old, then remove empty subfolders. A newer unlisted file may
   be another writer's, still arriving ahead of its manifest (two devices both believing they hold the lease on two
   copies of a synced folder): it is left for a later save to judge.

When the list of files and the attributes are unchanged, the manifest is left alone, unless it is older than the
refresh interval: then it is saved again with a new `writtenAt`, which shows the writer is still alive.

| Folder | Retiring delay | Refresh interval |
|---|---|---|
| `facts/<device>/` | 24 hours | 24 hours |
| `index/<id>/`, `index/<id>.base/` | 24 hours | 24 hours |

A reader holding an older manifest can still read every file it lists for at least the retiring delay.

A save that would drop a folder to under half its rows or records is held back until the drop has lasted an hour:
by the Mac for its browse indexes and its digest lists in `facts/`, and by the helper for both its base layers and its
digest lists. A tool should do the same: a drop is far more often a folder that is briefly unreadable than photos that are
gone.

### File names

- **Hash-named files** (digest list shards, row shards, prints): `<prefix><hash16>.<extension>`, where `<hash16>` is
  the first 16 lowercase hex digits of the SHA-256 of the file's whole bytes. The prefix may contain folders:
  `rows/2024-07-`, `digests/<list id>/05-`. The same bytes always get the same name, so an unchanged shard keeps its
  name, its entry and its revision.
- **Numbered files** (scan result packs): `NNNNNN.<extension>`, the number in decimal, zero-padded to six digits (and
  longer past 999999). A new file takes one more than the highest number in the folder, in `files` and in `retired`.
  A number isn't reused while any file, entry or retired entry has it. Readers order them by the number, not the
  name.

Either way, a reader holding an old manifest never finds other bytes under a name it lists while the retiring delay
keeps that name in use.

## Writer leases

A lease says which device is writing something that only one device may write at a time. It is a file that only one
device's live lease may hold.

| File | Guards | `operation` |
|---|---|---|
| `index/<id>/lease.json` | A Mac's browse index | `browseIndex` |
| `index/<id>.base/lease.json`, `index/folder-<hash16>.base/lease.json` | A base layer | `browseIndex` |
| `lease.json` at the top | Library-wide restructuring by a Mac | `tidy`, `renameEvents` or `archiveSweep` |

A lease is an envelope of kind `lease`, `id` and `modifiedBy` the holder's device ID, `revision` 1 when taken and one
more at each heartbeat:

| Value key | Type | Meaning |
|---|---|---|
| `device` | string | The holder's device ID. |
| `deviceName` | string | Its name, for people. |
| `operation` | string | What it is doing. |
| `startedAt` | date string | When it took the lease. Together with `device`, names this lease. |
| `heartbeatAt` | date string | Its last heartbeat. |
| `staleAfter` | number | Seconds after `heartbeatAt` that the lease is abandoned, as the holder chose it. |

```json
{
  "format" : 2,
  "id" : "6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f",
  "kind" : "lease",
  "modifiedAt" : "2026-12-13T23:56:32Z",
  "modifiedBy" : "6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f",
  "revision" : 1,
  "value" : {
    "device" : "6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f",
    "deviceName" : "My NAS",
    "heartbeatAt" : "2026-12-13T23:57:02Z",
    "operation" : "browseIndex",
    "staleAfter" : 2700,
    "startedAt" : "2026-12-13T23:56:32Z"
  }
}
```

A lease is live while `now - heartbeatAt` is under its own `staleAfter`; after that it is abandoned and anyone may
take it. A reader never judges a lease by its own timing, so a holder can lengthen its window without every other
device updating first. A lease without `staleAfter`, or with one that isn't a positive number, doesn't decode and is
taken as stale. A reader honors at most a day (`MAX_STALE_AFTER`), whatever the holder wrote.

| Lease | Heartbeat | `staleAfter` |
|---|---|---|
| `browseIndex` | 5 minutes | 45 minutes |
| Restructuring (`lease.json` at the top) | 30 seconds | 15 minutes |

The windows are several heartbeats long, and long enough for a sync client to carry a heartbeat to another device that
is busy with other uploads or briefly paused. Both are `SharedLease.Timing` in the Mac app and `lease::Timing` here.

**Taking** (up to three tries):

1. Read the file. If it holds another device's live lease, it is held: stop.
2. If a file is there (stale, your own, or unreadable), move it aside by renaming it, and read what you moved. If it
   isn't what you read in step 1, another device replaced it meanwhile: put it back (create exclusively) and start
   again.
3. Create the new lease exclusively, where no file is.
4. Read the file again. If another device's live lease is there now, it took the lease on another copy of a synced
   folder, and it wins.

**Renewing**: while the file still holds your `device` and `startedAt`, write a new `heartbeatAt` and one more
`revision`, only over the bytes you just read. If it holds anything else, you lost the lease: stop writing. If it
can't be read now (mid-sync), try again at the next heartbeat.

**Before each write**, renew once more, and write only if that worked.

**Releasing**: remove the file if it still holds your `device` and `startedAt`.

A Mac holds a browse index lease the whole time it can publish, and gives it back when it can't (or after an hour
unused). The helper takes a base layer's lease for one write and gives it back after. On a synced folder a lease is
best effort: two devices on two copies can both take one before either copy syncs, and step 4 settles it once it has.

The rules are in `flock_store::lease` (`LeaseFile`, `LeaseHolder`) and the value in `flock_format::lease`.
