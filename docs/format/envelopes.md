# JSON, envelopes and dates

## How JSON is spelled

Every JSON file is UTF-8. The apps write it one of two ways:

- **Pretty** (envelopes, manifests): two-space indent, a space on both sides of the colon (`"a" : 1`), one item per
  line.
- **Compact** (the JSON inside row shards and inside scan result payloads): no whitespace at all.

Both ways:

- Object keys are sorted at every level, by their code points. The keys the format defines are ASCII; keys made
  from data (device IDs in `missingOn`, book and card field keys) may not be.
- `/` is not escaped, except in scan result payloads (see [facts](facts.md#payloads)), which write `\/`.
- Non-ASCII text is written as raw UTF-8, not `\u` escapes.
- `"` and `\` are escaped. `\n`, `\r`, `\t`, `\b` and `\f` use their short escapes. Other control characters are
  written `\u0001` (four lowercase hex digits).
- A number that is a whole number is written without `.0` (`1700000000`, `-28800`).
- Other numbers use the shortest digits that read back as the same 64-bit double. Plain decimal is used from 0.0001
  up to 2^53; outside that range an exponent of at least two digits is used (`1e-07`, `1e+16`,
  `1.2345678901234568e+20`). The Rust writes negative zero as `-0`; not verified against the Mac app.
- An empty array or object, when pretty, takes two lines with an empty line between: `[` newline, newline, then the
  closing bracket at the opening line's indent.
- A value that is absent is left out. The apps never write `null` for an absent field, except where a page says so.

Readers must accept any valid JSON: other spacing, key orders, escapes and number spellings all read the same. The
spelling matters only to a writer that wants byte-identical files, which the shards' hash-based names reward. The
`flock_format::json` module writes exactly this spelling, and `conformance/format/golden/numbers.json` pins the
numbers (negative zero aside).

A reader should read every number as a 64-bit double, and an integer field as a double that is a whole number. File
sizes stay exact up to 2^53.

## Dates in JSON

A date in any JSON file is an ISO 8601 internet date-time in UTC, to the whole second, with a `Z`:
`2026-12-13T23:56:32Z`. Writers floor times to whole seconds. The apps' readers also accept an offset
(`2026-12-14T00:56:32+01:00`) but refuse fractional seconds, so a writer must not write them.

Exceptions, each noted where it applies: row and digest times are whole seconds since 1970 as integers; a row's
capture `date` is seconds since 1970 as a double; book and card field stamps (`changedAt` inside `fields`) are seconds
since 1970 as a double.

How a photo's own capture date and time zone are stored is in [the browse index](browse-index.md#dates-and-time-zones)
and [encodings](encodings.md#reading-a-photos-date).

## The envelope

Every settings file, device file, lease and activity record is an envelope: a JSON object with these keys.

| Key | Type | Meaning |
|---|---|---|
| `format` | integer | The envelope format. Currently **2**. |
| `kind` | string | What the file is: `library`, `collection`, `templates`, `device`, `category`, `place`, `person`, `faces`, `photoMetadata`, `photoBox`, `savedSearch`, `photoShare`, `photoBook`, `photoCard`, `printOrder`, `photoEdits`, `photoEditOutcomes`, `lease`, `activity`, `batches`, `helper-connect`. |
| `id` | string | The item's ID: usually the file name without `.json`. Empty for `collection.json`. |
| `revision` | integer | Counts the file's versions. A writer writes one more than the highest it has seen. |
| `modifiedAt` | date string | When it was last written. |
| `modifiedBy` | string | The device ID of the device that wrote it. |
| `value` | any JSON | The content. Its shape depends on `kind`. |

Example (`conformance/format/rust-output/.photoflock/collection.json`):

```json
{
  "format" : 2,
  "id" : "",
  "kind" : "collection",
  "modifiedAt" : "2026-12-13T23:56:32Z",
  "modifiedBy" : "0123456789abcdef0123456789abcdef",
  "revision" : 2,
  "value" : {
    "calendarTimeZone" : "America/Los_Angeles",
    "undatedDateFallback" : "filename"
  }
}
```

The file is pretty JSON with sorted keys and **one final newline**.

Reading:

- `format`, `kind`, `id` and `revision` are required. Without them the file is malformed: skip it.
- A missing or unreadable `modifiedAt` reads as the distant past (`0000-12-30T00:00:00Z` in the apps). A missing
  `modifiedBy` reads as empty. A missing `value` reads as `null`.
- Other top-level keys are kept. A writer that rewrites the file must write them back unchanged
  (`conformance/format/golden/envelopes/extra.json` is such a file). The trash uses this for its own keys.
- Inside `value`, a writer that rewrites a file must keep keys it doesn't know, too. The Mac app lays its new value over
  the old one and keeps everything else.

Writing:

- `format` is the larger of the file's format and 2.
- `revision` is one more than the highest revision seen for this file, including its trashed copy.
- `modifiedAt` is now, `modifiedBy` your device ID.
- The Mac app re-reads each file just before writing it, and skips a file that changed since it listed the folder,
  until its next pass.

### A newer format

A file whose `format` is greater than 2 was written by a newer app that may have changed what its value means. The Mac
app reads what it can of that file and never writes, moves or removes it (nor its conflicted copies), and goes on
writing every other file. Only a newer `library.json` makes the whole library read-only. A tool should do the same.
See [versions](versions.md#how-each-kind-of-change-is-made).

### Merging

Several Macs may change the same settings file. Each Mac keeps the version it last saw (the base) and merges three
ways:

- A field changed on one side only takes that side's value.
- Lists that are really sets merge as sets, by a key: template `rules` by `id`, `companionFolders` by name (trimmed,
  NFC, case-insensitive), face `decisions` by photo and box, category example lists by root, path and SHA-256.
- A field changed on both sides goes to the newer edit: the Mac's local change time against the file's `modifiedAt`.
- An item deleted on one Mac and edited on another is kept if the edit is in the library when the deleting Mac saves. If the
  file was already deleted, the item goes on the other Mac too, which offers the person its version back.

Records in `metadata/`, `boxes/`, `books/` and `cards/` merge entry by entry instead, by each entry's `changedAt`.
See [settings](settings.md#photo-records). Records in `shares/` have no entries: they merge field by field, by each
field's `changedAt`, as a book's fields do.

A tool that only reads needs none of this. A tool that writes settings should change only the fields it means to,
keep the rest, and bump `revision`.

### Missing files

A file that is missing from a listing isn't always deleted: a sync client can carry a save as a delete and an add, and a
network folder can be listed without a file that is being replaced at that moment. For a settings file it has seen before,
the Mac app takes the item for deleted only when

- `trash/` holds its entry (below) at the revision the Mac last saw or a later one, or
- it can't be opened by name either, and is still missing at least 20 seconds after the Mac first missed it.

Until then the Mac keeps what it has. Files in `boxes/`, `searches/`, `shares/`, `books/` and `cards/` always wait out
the 20 seconds. A tool should be as careful.

## Conflicted copies

Cloud sync clients make copies when two devices change a file at once: `places/X (Sam's conflicted copy).json`,
`places/X 2.json`, `places/X (1).json`. The apps recognise a copy by its content, not its name: a `.json` file in the
same folder whose envelope `kind` and `id` name the same file.

- The file at its proper name (`<kind>.json` at the top level, `<folder>/<id>.json` below) wins.
- If the proper file is missing, the copy with the highest revision (then path) stands in for it.
- If the proper file is there but unreadable, its copies are ignored.
- The Mac app merges each copy into the proper file, three ways, writes the result with the higher revision, and moves
  the copy to `trash/copy-<UUID>.json` (for photo records, `trash/<kind>-<UUID>.json`) with the extra top-level keys
  `deletedAt`, `deletedBy` and `mergedCopyOf` (the proper file's path).

Copies of `library.json` and device files are not merged. Readers should use the file at its proper name.

## The trash

`trash/` keeps deleted settings files, records and files, so a Mac that missed the delete doesn't bring the item
back, and so a person can recover it by hand. Besides envelopes it holds non-envelope files and folders: snapshots
and print folders (`*.print`).

- A deleted settings file's envelope moves to `trash/<path without .json, "/" replaced by "-">.json`, for example
  `trash/categories-<uuid>.json`. A deleted box, saved search, link, book or card goes to `trash/<kind>-<UUID>.json` instead, so
  look for it by `originalPath`, not by name. Either way it keeps every key and gains the top-level keys `deletedAt`
  (date), `deletedBy` (device ID) and `originalPath`.
- Merged conflicted copies of record files are at `trash/<kind>-<UUID>.json` too. They carry `deletedAt`, `deletedBy` and
  `mergedCopyOf`, and no `originalPath`: among envelopes, only those with `originalPath` are deleted items. Check that
  nothing is at `originalPath` before treating the item as gone: it may have been made again. If several
  entries name the same `originalPath`, the one with the latest `deletedAt` is the last deleted.
- Non-JSON files are moved in with their path flattened the same way, for example
  `trash/snapshots-ab-<name>.pfsnap`. Their modification time is set to the time they were trashed.
- Items are removed 180 days after `deletedAt` (for non-JSON files, after their modification time).
- When a deleted settings file is recreated or restored, its trash entry is removed. The entry of a box, saved search, link,
  book or card stays until its 180 days are up.

Readers should not read `trash/` as part of the library.
