# Indexing the library from a mirror

Besides the Archive, the helper can index the library itself, so the library's browse index stays current with no
Mac running. It reads the library's photos from a local read-only mirror where it can (for example a Synology Cloud
Sync task that mirrors the library's Dropbox folder), and through Dropbox's API where it can't. It also indexes other
Dropbox folders, such as Camera Uploads, entirely through the API. Setup is in the README's "With a Cloud Sync mirror".

## Why

A library's browse index (`index/<library-id>/`) is written only by a Mac with the app open, after its scans settle.
Photos added while every Mac is closed have no row, so the phone reads their dates itself, one ranged download each.
Folders outside the library, such as Camera Uploads, are indexed by nothing at all.

## Options considered

- **The helper takes over the Mac's index while no Mac holds its lease**, carrying the Mac's rows forward. Rejected:
  the helper can't write people, scans, captions, events or user records, so a takeover would either drop them from
  the phone or need the helper to merge another writer's rows, and the next Mac would rewrite every month. The helper
  never writes a Mac's index.
- **A base layer beside it (chosen)**: `index/<library-id>.base/`, as for the Archive. Cheap rows only, its own lease,
  and the phone fills in from it where the Mac's index has no row.
- **The mirror as the truth.** Rejected: a sync client lags, and a download-only task can still hold files Dropbox no
  longer has.
- **Dropbox's listing as the truth (chosen)**, with the mirror only a cheap local copy of the bytes, used where its
  content hash agrees.
- **Writing Camera Uploads' rows into the library's layer.** Rejected: rows' paths are relative to their root, and
  mixing roots would need a new path form older phones misread.
- **A base layer per other folder (chosen)**: `index/folder-<hash>.base/`, read entirely through Dropbox.
- **Downloading everything every pass.** Rejected: what was read is cached by content hash, and a pass downloads at
  most a budget, so a backlog doesn't saturate the link.

## Where the photos are

`PHOTOFLOCK_LIBRARY_PHOTOS` (or `--library-photos`). Unset, it's the folder holding the library's `.photoflock`
(`/library` for `/library/.photoflock`) when that folder holds more than hidden names. The photos are read read-only,
by the same walker and reader as the Archive (hidden and system names skipped, so `.photoflock` is never read as
photos), with their own catalog, `/data/library.sqlite`.

## Pairing: the cloud wins

Each pass lists the library's folder through Dropbox (one recursive `list_folder`, paged, with content hashes; hidden
names left out). Each listed photo, RAW or video pairs with the mirror's file at the same path (or the same path in
another case, when only one file has it) when their Dropbox content hashes agree. A paired photo gets a full row and a
digest record, under Dropbox's path and Dropbox's `client_modified` time, which the Dropbox client and Cloud Sync give
each synced copy, so a Mac adopting by path, size and time sees the time its own copy has.

**Nothing is published from the listing alone.** A photo the mirror doesn't have yet, one whose copy differs, one
listed without a hash, or one only the mirror holds gets no row from the mirror. Every row holds facts read from the
very bytes Dropbox holds: a row made from a filename or upload time would stop the phone reading the photo's real
date.

A folder that isn't the library's mirror therefore can't publish anything wrong: nothing in it matches. When it holds
under half of what the library lists, the status page says so (still syncing, or the wrong folder).

When the library's `.photoflock` is a folder on the same machine with no cloud listing, the folder is the library and
its walk is the truth.

## Serving the mirror

The API serves a Dropbox library's mirror to devices that can't reach Dropbox, with the same rule: its listing holds
only the photos the last pass paired with Dropbox's listing (by path and the bytes read), at Dropbox's modification
times, so a photo Dropbox no longer has, or whose mirror copy differs, isn't listed or served, and the count `Info`
gives is what the base layer holds. The catalog keeps each pairing as `cloud_stamps` (path, SHA-256, Dropbox's time).
Before a pass pairs, and while Dropbox isn't connected, nothing is listed; a file the mirror changed since it was
paired isn't served until a pass pairs it again. Thumbnails and previews are made for the mirror's
photos as for any served folder.

The mirror's `.photoflock` is served only while its `library.json` names the library the helper reads through
Dropbox: a mirror of another folder, or one not synced yet, serves none. It trails Dropbox by the mirror's sync, so a
device can see a manifest before its shards: it reads the shards it can, as from any synced copy, and the enrolment
key, and any copy a sync client made of it, is never served.

## What the mirror lacks comes through Dropbox

A listed photo with no matching mirror copy is downloaded through the API and read and hashed by the Archive's reader.

- **Downloads stream to a file**, never into memory, so videos of any size fit: one scratch file in `/data`, made
  afresh (readable only by the helper) for each photo and removed after. A download gets two minutes plus its size at
  a quarter of a megabyte a second, so a stalled body can't hold a pass. A stop request ends it at once.
- **What was read is kept by Dropbox content hash** (`/data/cloud.sqlite`): SHA-256, Dropbox hash, the facts read,
  and the reader's version. A photo moved or renamed in Dropbox pairs with it without another download; copies of one
  photo download once; once the mirror has a photo, the mirror's copy is used. A read no listing wanted for 30 days is
  forgotten. A failed download, or one whose bytes aren't the listed hash, waits a day. A newer reader doesn't empty
  the layers: an older read stands until it's read again as the budget allows.
- **One budget a pass** (`PHOTOFLOCK_DROPBOX_READ_GB`, 10 GB by default): the library's photos first, then the other
  folders', newest `client_modified` first. With hourly passes a large backlog downloads up to about 240 GB a day,
  then only what's new. A file larger than the whole budget is still read when nothing else was this pass. `0`
  downloads nothing.
- What's still waiting is left to the phone, which dates it itself as it always did.

After downloads, the pass pairs again, so what was just read is published in the same pass.

## Other folders

Each folder in `PHOTOFLOCK_OTHER_FOLDERS` (default `/Camera Uploads`, `off` for none) is listed through Dropbox, its
path checked as `.photoflock` paths are, read entirely through Dropbox by the same budget and cache, and published as
a base layer only, under the library's `.photoflock`, with the same lease and shrink rules as the others. It has no
digest list, since no Mac pairs one with that folder. A folder Dropbox doesn't have, or a library with no cloud
listing, is a note on the status page. A folder that is a Mac's Inbox is also watched between passes, and passed over
on its own soon after it changes ([dropbox.md](dropbox.md#watching-the-inbox)). A Mac's Inbox in Dropbox is read the same way
once it's named here or allowed on the status page, and served to devices ([dropbox.md](dropbox.md#serving-the-inbox)).

The layer's ID is `folder-` and the first 16 hex digits of the SHA-256 of the folder's path in lower case, with one
leading `/` and none trailing (`/camera uploads`). It's written at `index/<id>.base/`, its manifest has `role`
`folder`, and its rows' paths are relative to the folder. The phone computes the same ID; both sides are tested
against the same literal values.

## What it writes

- `facts/<helper-id>/digests/<library-id>/`, beside the Archive's list. Each root's publish keeps the other's list as
  it is, so a pass that can't read one root never retires its list.
- `index/<library-id>.base/` (`role` `library`, `layer` `base`) and `index/folder-<hash>.base/` (`role` `folder`, with
  the folder it describes in its `folder` attribute, which is how readers find it), by
  the same rules as the Archive's base layer: only after a complete read, under its own lease, a drop to under half of
  the previous rows waits an hour of passes that see it, and a fuller layer another live writer keeps is left alone.

## Order within a pass

The Archive (scan, publish), then the library and other folders, then the Archive's thumbnails. A pass started by a
change in the Inbox does only that folder's part. A failure in the
library's part is a note on the status page and in the log, never a failed pass; likewise a failure publishing the
Archive no longer stops the library's part.

## How the Mac, the helper and the phone avoid clashing

- **Different files, enforced.** A Mac writes `index/<library-id>/` and `facts/<mac-id>/`; the helper writes
  `index/<library-id>.base/` and `facts/<helper-id>/`, and `ScopedStore` refuses it anything else. Neither writes the
  other's folder, so there's no lease to contend for between them.
- **Different readers.** The Mac reads its own Dropbox folder; the helper reads the mirror and Dropbox's API. Neither
  reads through the other or slows the other's disk.
- **The Mac adopts, never trusts.** The helper's library digest list is an unchecked source: photos the Mac holds only
  in the cloud get a key for shared results without a download, and never count as the Mac's own digests.
- **The phone prefers the Mac.** It pairs its own Dropbox listing with the Mac's rows first (by content hash, then path
  and size), then pairs what's left with the base layer's. A Mac's row wins whenever it matches. The base layer only
  dates and places photos the Mac's index doesn't have.
- **The phone checks the layer is this library's** (`role`, `id`), and keeps the rows it holds when a refresh can't
  read the layer.
- **Both can be stale without harm.** A row pairs only with a listed file of the same content (or the same path and
  size where one side has no hash), so a deleted or changed photo's old row, in either layer, pairs with nothing.

## Format notes for `.photoflock`

These files live in the user's library, so changes to them are additive:

- **Added:** `index/<library-id>.base/` (the base layer format, `role` `library`), `index/folder-<16 hex>.base/`
  (`role` `folder`) and the helper's `facts/<helper-id>/digests/<library-id>/`. Nothing existing changes.
- **Shared pieces:** `flock_format::browse_index` (`path`, `base_layer_id`, `folder_layer_id`, `FOLDER_ATTRIBUTE`, `Role`) and
  `flock_format::library` (`library_id`) in Rust, with their Swift counterparts in the app, pinned by the fixtures in
  `conformance/format/`.
- **Older app builds:** a Mac ignores every `index/` folder but its own; an older phone reads only
  `index/<library-id>/` and never asks for a base or folder layer. A manifest with an unknown `role` isn't decoded, so
  it's skipped.
- **Removing them:** delete the `.base` folders or the helper's facts folder at any time; the next pass writes them
  again. `PHOTOFLOCK_LIBRARY_PHOTOS=off` stops reading the library (its list is retired with the Archive's next
  publish); `PHOTOFLOCK_OTHER_FOLDERS=off` stops the folder layers.
- **Privacy:** the same as the Archive's base layer: paths, dates and GPS of the photos, readable by anyone who can
  read the library folder, as the photos themselves are. Camera Uploads is in the same Dropbox account as the library.

## Performance

The first pass reads and hashes the whole mirror, at roughly the Archive's rate (about 19 MB/s on an older Intel NAS); after
that, only what changed.

## Not yet

- Thumbnails for the library and for photos read through Dropbox.
- Reading Dropbox's changes with a cursor instead of a full listing each pass.
- A Mac using the folder layers (it ignores them today).
