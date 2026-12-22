# Versions and compatibility

## Every format number

| What | Where | Current | A reader that meets a higher one |
|---|---|---|---|
| Envelope | `format` in every envelope | 2 (frozen, see below) | Reads what it can of that file and never writes it. Only a newer `library.json` makes the whole library read-only. |
| Manifest | `format` in `manifest.json` | 1 | Reads nothing from the folder, and doesn't take it for empty. |
| Browse index rows | `rowFormat` manifest attribute | `1` | Treats the folder as not an index it can read, and never writes it. |
| Rows shard | byte 4 of `PFBR` | 1 | Skips the shard (a newer app wrote it). |
| Prints file | byte 4 of `PFBP` | 1 | Skips the file. |
| Prints encoding | byte 5 of `PFBP` | 1 (int8), 2 (float16) | Unknown value: the file is malformed. |
| Digest list shard | byte 4 of `PFDL` | 2 | Any other value: doesn't read it. The list is then incomplete. New hashes are new tags, not new versions ([facts](facts.md#digest-lists)). |
| Scan result pack | SQLite `user_version` | 1 | Any other value: skips the pack. |
| Pack parameters | `v=`, `m=`, `p=`, `f=` in `parameters` | per kind | Looks up only the parameters it wants, so others never match. |
| Snapshot | byte 6 of `PFSNAP` | 1 | Doesn't read it. |
| Project cover | `PFCOVER1` | 1 | Doesn't read it. |
| Every kind's value | `version` in the value (missing means 1) | 2 for photo boxes, 1 for every other kind | Reads what it can of that file and never writes, merges, moves or removes it; the rest of the library is written as usual. Photo boxes version 1 is converted by the Mac app. Never locks the kinds each device writes only for itself or that are judged otherwise: `device`, `batches`, `activity`, `lease` and `helper-connect`. A `library.json` with a newer `version` makes the whole library read-only, as a newer `format` does. |
| Helper connection | `protocols` in the device file's `connection`, `Hello` and `Info` (the first two also write `protocol`, the oldest) | `[1]` | Talks in the highest protocol both sides speak. With none in common, says which side to update: the helper when its highest is below the reader's, the reader otherwise. Never hides the helper. |
| Lease | `staleAfter` in the value | required | A lease is judged by the window its holder wrote, never the reader's own. One the reader can't read whole (a newer format or value) is judged by its `heartbeatAt` and `staleAfter` alone, or held for a day after `modifiedAt` without them, and never renewed, released or replaced while it holds. None of this applies to the [settings lease](writing.md#the-settings-lease): whatever it holds, it is judged only by how long its bytes stay the same. |

Format history worth knowing: envelope format 2 added categories' `archiveAliases` and templates' `notCategories`, and
dropped categories' `name` and the old `ignoredCategories` tombstones. A format 1 file is read; the Mac app writes 2.
Digest lists went to version 2 to carry an extension area per record; a version 1 list is not read, and the writer
replaces it at its next publish.

## How each kind of change is made

The library is written by Macs, NAS helpers and (later) phones of different ages, and the helper is the hardest to
update. So a change must lock as little as it can, and only as long as it must:

- **Envelope `format` stays at 2.** It says how the envelope itself is laid out. Every kind's value may carry
  `version`, an integer, 1 when missing. A change to what one kind of file means raises that kind's value `version`,
  so it locks only files of that kind. Device files, batch claims, activity records, leases and helper connection files are never locked by their `version`: each is written only by the device it names, or (a lease) judged by the window its holder wrote or, for the settings lease, by watching it, and a reader that can't read one whole reads what it can of it.
- **A newer file locks only itself.** A reader that meets a file in a newer format (an envelope's `format`, a value's
  `version`, a manifest's `rowFormat`) reads what it can of it, never rewrites, moves or removes it, and goes on
  writing every other file. A change made on the older device to such a file is kept there, with its pending write,
  and the person is told to update; it is merged once that device can write the file. Only a `library.json` in a
  newer format makes the whole library read-only, so the library's own layout is the one thing that can still be
  changed for everyone at once.
- **New elements in a list are skipped, not fatal.** A shared list (template rules, companion folders, rows in a
  shard, records in a digest list) whose element this build can't read, such as a rule `kind` or a companion `match`
  it doesn't know, skips that element and keeps the rest. A writer that rewrites the file keeps the skipped elements
  as they were, after its own.
- **A field whose known key holds the wrong type** makes that element unreadable (so it is skipped), never the file,
  and never a silently dropped field. Both the Mac app and the helper do this.
- **A new row format** (`rowFormat` 2) is written to a folder of its own beside the format 1 one, so older phones keep
  reading theirs until every reader has moved on. A writer never publishes into a folder whose manifest names a
  newer `rowFormat`.
- **A new hash in a digest list** is a new tag in each record's extension area, never a new version.
- **Requiring a newer helper** is a last resort: the Mac app may, but only when there's no way to keep the change to
  the files the older helper ignores.

## What changes without a version

New optional fields are added without changing any number. This is how rows gained `camera` and `onedrive`. So:

- **Readers must ignore keys they don't know**, in envelopes, values, rows, payloads and manifest attributes.
- **Writers that rewrite a file must keep keys they don't know**: envelope keys, value keys, record entry keys,
  template rule keys. Never write back a smaller object than you read.
- **Readers must ignore files and folders they don't know** in `.photoflock`, and never delete them.
- **Readers must ignore record kinds they don't know**: an unknown `kind` in a pack, an unknown chip in a saved search
  (keep it, and don't edit the search), an unknown region kind in `subjects` (skip that record).
- **Retired keys** (rows' `event` and `categories`, categories' `name`, collection's `favoriteThreshold` and
  `ignoredCategories`) may still appear in older files. Ignore them.

A change that would change the meaning of something already stored gets a new format number, and older apps stop
reading (or writing) what they can't understand rather than misread it.

## What readers must tolerate

- **Files still syncing.** A manifest may list files that haven't arrived, or arrived with other bytes. Check size
  and SHA-256 and wait.
- **Files not yet listed.** A manifested folder may hold files its manifest doesn't list yet. Ignore them.
- **Placeholders.** A manifest with `fresh: true` lists nothing. The folder holds nothing yet.
- **Retired files** stay for a day after a manifest stops listing them. Ignore them.
- **Conflicted copies** of envelopes, named by the sync client. Use the file at its proper name.
- **A missing `modifiedAt`, `modifiedBy` or `value`** in an envelope. Use the defaults in [envelopes](envelopes.md#the-envelope).
- **IDs in either case.** UUIDs may be upper or lower case; use them exactly as written.
- **Devices that have gone.** Device files of inactive devices, facts of devices with no device file. Leave them be.
- **Damage.** A file that doesn't decode is an error to report, never an empty file or a deleted photo.

## Where the Mac app and this repository differ

The Mac app is the reference. Where the helper's Rust behaves differently, this is what's on disk:

| Topic | Mac app | Helper (Rust) |
|---|---|---|
| Path order in shards | Unicode canonical order | UTF-8 byte order. Same for NFC names; for decomposed names the bytes (and file name) differ, never the meaning. |
| Row hash fields | `sha256`, plus the cloud hash for the root's place (`dropbox` or `onedrive`) | `sha256` and `dropbox` on every hashed row. |
| RAW rows | Include `width` and `height` | Leave them out. |
| Rows' rich fields | `people`, `places`, `area`, `aesthetics`, `caption`, `description`, `text`, `rating`, `favorite`, `keywords` | Never. Manifest `people` is `0`. |
| `layer` attribute | Not written or read | Written as `base` on base layers. |
| Prints, packs | Written | Neither written nor read (`flock-format` has no codec for them). |
| Browse index lease | Held continuously, heartbeat every 5 minutes | Taken for one write, then released. |
| Inflate limit | None | 512 MiB (digest lists), 1 GiB (rows). |
| Device IDs | Mac: 32 hex | Helper: lowercase UUID. Rust also refuses device IDs containing NUL. |
| QuickXorHash | Computed | Not computed. |

One quirk of the Rust row type: a row key literally named `rows` would be dropped when the Rust reads and rewrites a
row. No row has one.

## Not verified

- How the Mac app spells negative zero in JSON (the Rust writes `-0`; no golden pins it).
- The units of a face's `yaw`, `pitch` and `roll`.
- The structure of design packs in `designs/`.
