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
| `index/settings-lease.json` | Macs saving the settings files listed [below](#the-settings-lease) | `settings` |

The settings lease has the same fields but its own rules: see [the settings lease](#the-settings-lease). What
follows, up to there, is about the other three.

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
   On storage that can replace a file only while it's still the version read (a cloud API's revisions), steps 2 and 3
   may be one: replace the file you read with the new lease, and start again if it changed or is gone.
4. Read the file again. If another device's live lease is there now, it took the lease on another copy of a synced
   folder, and it wins. The Mac app also starts again if the file is missing or holds anything but the bytes it wrote.

**Renewing**: while the file still holds your `device` and `startedAt`, write a new `heartbeatAt` and one more
`revision`, only over the bytes you just read. If it holds anything else, you lost the lease: stop writing. If it
can't be read now (mid-sync), try again at the next heartbeat.

**Before each write**, renew once more, and write only if that worked.

**Releasing**: if the file still holds your `device` and `startedAt`, remove it, or leave it there ended: the same
lease with `heartbeatAt` `1970-01-01T00:00:00Z` and one more `revision`. An ended lease is abandoned by the rule above,
however far apart two devices' clocks are, so a `lease.json` that's there doesn't mean anyone is writing. Never renew
one. The helper ends its leases this way when it writes through Dropbox's API, where each deletion would notify the
library's owner, and removes them elsewhere.

A Mac holds a browse index lease the whole time it can publish, and gives it back when it can't (or after an hour
unused). The helper takes a base layer's lease for one write and gives it back after. On a synced folder a lease is
best effort: two devices on two copies can both take one before either copy syncs, and step 4 settles it once it has.

### The settings lease

A Mac that saves settings rereads a file and then replaces it. `index/settings-lease.json` keeps another Mac from writing
in between. One lease covers every file it guards:

- `library.json`, `collection.json`, `templates.json`;
- `categories/`, `places/`, `people/`, `faces/` and `devices/`, for a Mac's writes there: moving a deleted item or a
  merged conflicted copy to `trash/` included.

It doesn't cover `metadata/`, `boxes/`, `searches/`, `shares/`, `books/`, `cards/` or anything else. A helper doesn't take it: of the
files above it writes only its own device file, which no other device rewrites.

It is an envelope of kind `lease` with the value keys above, except that:

- the envelope's `id` is a new random UUID each time the lease is taken, so no two leases have the same bytes;
- `revision` stays 1, and `heartbeatAt` stays equal to `startedAt`: it is never renewed;
- `staleAfter` is 120, but the dates and `staleAfter` are for people. **Nobody judges this lease by them**, so devices
  whose clocks differ still agree. Every device measures time on its own clock, one that keeps running while it sleeps.

**Taking**:

1. Note the time, then create the file exclusively, where no file is.
2. Read it back. The lease is yours only if the file holds exactly the bytes you wrote.
   If it doesn't, look again as in step 3.
3. If a file is there, it is held. Look again every quarter of a second or so, and give up for now after about 8 seconds.
4. Remember the bytes you found and when you first saw them, also between tries. Once the same bytes have stayed there for
   **120 seconds**, their holder is gone: move the file aside by renaming it, read what you moved, and put it back (create
   exclusively) if it isn't what you watched. Otherwise go on from step 1, then wait a second before the first write,
   in case another device was taking over at the same moment.

A file that is there but can't be read is held, and is never taken over.

**Writing**: a holder may write for **30 seconds** from the time noted in step 1. For each file:

1. Write the new contents to a temporary file and flush it, before taking the lease where you can.
2. Read the lease file. If it doesn't hold your bytes, you lost the lease: don't write.
3. Read the file you are about to replace. If it isn't the version your change was merged from, don't write: merge again
   from what is there now.
4. If your 30 seconds are over, don't write.
5. Rename the temporary file into place at once.

A deletion makes the same checks before renaming its entry into `trash/`, and again before removing the file. If the second
check fails and the file is still there, remove the entry you wrote: left behind, it says that the file was deleted. Longer
work gives the lease back and takes a new one.

**Releasing**: read the file. If it doesn't hold your bytes, leave it alone. Otherwise move it aside and read what you
moved: remove it if it was yours, and put it back (create exclusively) if it wasn't.

A change that couldn't be saved, because the lease was held, the time ran out or the folder couldn't be reached, stays
pending on that device, which tries again later. Where the lease is used, a change is
never written without it.

**Readers ignore this file.** Settings can be read at any time, since each file is replaced whole.

It isn't a complete guarantee:

- In a folder that the Mac app recognises as synced by a cloud client, each Mac has its own copy, so a lease would exclude
  nobody and none is taken. Each file is still reread just before it is replaced (step 3 of writing), and
  [conflicted copies](envelopes.md#conflicted-copies) are merged.
- Not every version of the Mac app takes it. One that doesn't rereads a file just before replacing it, so a change can
  still be overwritten in between. The Mac that made the change merges it back at its next pass, unless the other one has
  written the file again first.
- A rename that a network holds up for longer than about 90 seconds can land after another device took the lease over.
- So can a take-over that stalls for over a second between reading an abandoned lease and moving it aside, while a third
  device takes the lease.

A tool that writes any of the files it covers, other than its own device file, should take it, unless a cloud client syncs
the folder.

The rules for the other leases are in `flock_store::lease` (`LeaseFile`, `LeaseHolder`) and the value in `flock_format::lease`.
