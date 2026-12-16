# Versions and compatibility

## Every format number

| What | Where | Current | A reader that meets a higher one |
|---|---|---|---|
| Envelope | `format` in every envelope | 2 | Reads what it can, writes nothing to the library's settings. |
| Manifest | `format` in `manifest.json` | 1 | Reads nothing from the folder, and doesn't take it for empty. |
| Browse index rows | `rowFormat` manifest attribute | `1` | Treats the folder as not an index it can read. |
| Rows shard | byte 4 of `PFBR` | 1 | Skips the shard (a newer app wrote it). |
| Prints file | byte 4 of `PFBP` | 1 | Skips the file. |
| Prints encoding | byte 5 of `PFBP` | 1 (int8), 2 (float16) | Unknown value: the file is malformed. |
| Digest list shard | byte 4 of `PFDL` | 1 | Any other value: doesn't read it. The list is then incomplete. |
| Scan result pack | SQLite `user_version` | 1 | Any other value: skips the pack. |
| Pack parameters | `v=`, `m=`, `p=`, `f=` in `parameters` | per kind | Looks up only the parameters it wants, so others never match. |
| Snapshot | byte 6 of `PFSNAP` | 1 | Doesn't read it. |
| Project cover | `PFCOVER1` | 1 | Doesn't read it. |
| Photo boxes | `version` in the value | 2 | Version 1 is converted by the Mac app. |
| Saved searches, books, cards | `version` in the value | 1 | A writer keeps the higher version. |
| Helper connection | `protocol` | 1 | |

Format history worth knowing: envelope format 2 added categories' `archiveAliases` and templates' `notCategories`, and
dropped categories' `name` and the old `ignoredCategories` tombstones. A format 1 file is read; the Mac app writes 2.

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
| Row hash fields | The cloud hash for the root's place (`dropbox` or `onedrive`) | `sha256` and `dropbox` on every hashed row. |
| RAW rows | Include `width` and `height` | Leave them out. |
| Rows' rich fields | `people`, `places`, `area`, `aesthetics`, `caption`, `description`, `text`, `rating`, `favorite`, `keywords` | Never. Manifest `people` is `0`. |
| `layer` attribute | Not written or read | Written as `base` on base layers. |
| Prints, packs | Written | Neither written nor read (`flock-format` has no codec for them). |
| Browse index lease | Held continuously, heartbeat every 30 s | Taken for one write, then released. |
| Strictness | A known row key of the wrong type fails the shard | Rust's reader drops the bad field and keeps the row. |
| Inflate limit | None | 512 MiB (digest lists), 1 GiB (rows). |
| Device IDs | Mac: 32 hex | Helper: lowercase UUID. Rust also refuses device IDs containing NUL. |
| QuickXorHash | Computed | Not computed. |

One quirk of the Rust row type: a row key literally named `rows` would be dropped when the Rust reads and rewrites a
row. No row has one.

## Not verified

- Whether image prints (in packs and prints files) are stored at unit length.
- The rounding the Mac app uses when narrowing floats to float16.
- How two Macs settle on one library ID if both create `library.json` at once (the sync client's surviving file
  decides; there is no other rule).
- The units of a face's `yaw`, `pitch` and `roll`.
- Whether book and card fields starting `local.` can reach the file.
- The structure of design packs in `designs/`.
