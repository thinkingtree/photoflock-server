# The browse index

A browse index lists every photo and video under one root, with what a device needs to show and search it without
reading the photos: hashes, dates, size, place, camera, people, captions, text, ratings. The phone reads it; a Mac
writes it. It is split by month, so a change rewrites only the months it touches.

## Indexes and layers

Each index is a [manifested folder](writing.md#manifested-folders) under `index/`:

| Folder | What | Written by |
|---|---|---|
| `index/<archive-id>/` | A Mac's index of an Archive | One Mac at a time |
| `index/<library-id>/` | A Mac's index of the library | One Mac at a time |
| `index/<archive-id>.base/` | A base layer for an Archive | A helper |
| `index/<library-id>.base/` | A base layer for the library | A helper |
| `index/folder-<hash16>.base/` | A base layer for another folder of the library's cloud account, such as `/Camera Uploads`, or for an Inbox on the helper's own disks | A helper |

A **base layer** holds only the cheap fields a helper can read from a photo's bytes: path, size, time, hashes, date,
size in pixels, location, camera. It sits beside the Mac's index and never inside it, so the Mac's manifest never
sweeps it. A reader fills in from the base layer only where the Mac's index has no row.

**A folder layer is found by its manifest, not its name.** Its manifest's `folder` attribute names the folder it
describes. A reader lists `index/`, reads the manifest of each `*.base` folder that isn't the library's or an Archive's
base layer, and keeps those whose `role` is `folder`, that aren't placeholders, whose `rowFormat` it reads, and whose
`folder` matches the one it wants: compared as the path with one leading `/` and no trailing `/`, in Unicode NFC, case
folded. Where two layers name the same folder, the one whose manifest was written last wins. A reader may remember
where it found a layer, but must check the `folder` attribute each time it reads it.

The helper names a folder layer's directory `folder-` followed by the first 16 lowercase hex digits of the SHA-256 of
the folder's path, lower-cased, with one leading `/` and no trailing `/` (`/Camera Uploads` gives
`index/folder-5174f90db635878f.base/`; `flock_format::browse_index::folder_layer_id`). That name only keeps one
helper writing to one place: no reader derives it, so a writer may name a layer differently.

**An Inbox on the helper's own disks** (`PHOTOFLOCK_INBOX`) is no folder of a cloud account, so its layer has `role` `folder`
and no `folder` attribute. A reader that looks for a folder by that attribute doesn't find it, and should skip it. A device that reads the
Inbox from the helper finds it by the ID the helper gives that Inbox (`inbox.id` in `Info.folders`), which is the layer's `id`.

Each folder holds:

```
manifest.json
lease.json                       the writer's lease (not listed in the manifest)
rows/<month>-<hash16>.rows       one per month that has photos
prints/<month>-<hash16>.prints   image prints, one per month that has any (Mac indexes only)
```

`<month>` is `yyyy-mm` or `undated`. `<hash16>` is the first 16 hex digits of the file's SHA-256. To find a file's
month, take the last path component, cut it at its last `-`, and accept `undated` or four digits, `-`, two digits.
A file under `rows/` ending `.rows` is a rows shard; under `prints/` ending `.prints`, a prints file. Ignore any other
listed file. Where a manifest lists two files of one kind for a month (it shouldn't), the later entry counts.

## The manifest's attributes

A browse index's manifest has `attributes`, all string values:

| Attribute | Required | Meaning |
|---|---|---|
| `kind` | yes | `browseIndex`. |
| `role` | yes | `archive`, `library` or `folder`: which kind of root the rows describe. |
| `id` | yes | The Archive ID, the library ID, or for `folder` the layer's directory name (without `.base`). |
| `folder` | for `folder`, but for an Inbox on a helper's disks | The folder a folder layer describes, from the top of the cloud account, with one leading `/` and no trailing `/`, for example `/Camera Uploads`. How readers find the layer (above). |
| `writer` | yes | The device ID of the writer. |
| `writerName` | no | Its name. |
| `rowFormat` | yes | `1`. A reader must refuse an index whose `rowFormat` is missing, not a number, or above what it reads. A writer must not publish into a folder whose manifest names a higher one, nor take or keep its lease: that index belongs to a newer app ([versions](versions.md#how-each-kind-of-change-is-made)). |
| `people` | no | `1` when rows include `people`, else `0`. |
| `calendarTimeZone` | no | The library's calendar time zone when the index was written (an IANA name). The Mac app always writes it. |
| `printEncoding` | no | `int8` or `float16`: how `prints/` stores vectors. Only when there are prints. |
| `printModel` | no | The image print model's ID, for example `mobileclip-s0-3e0a7bf-center-crop-v1`. Only when there are prints. A reader uses prints only from a model it has. |
| `dropboxCursor` | no | A Dropbox `list_folder` cursor for the root, when the Mac was signed in to Dropbox. A new cursor alone doesn't make a new manifest. |
| `layer` | no | `base`, written by the helper on base layers. The Mac app doesn't read it; the folder name says it's a base layer. |

A reader must treat an index without `kind` `browseIndex`, a known `role`, an `id` and a `writer` as not an index, and
ignore attributes it doesn't know. A base layer's rows should be used only if its `role` and `id` are the ones its
folder name says.

## Rows shards (`PFBR`, format 1)

| Offset | Size | Content |
|---|---|---|
| 0 | 4 | ASCII `PFBR` |
| 4 | 1 | Format, `0x01` |
| 5 | rest | [Raw DEFLATE](encodings.md#compression) of the body |

The body is [compact JSON](envelopes.md#how-json-is-spelled): `{"rows":[...]}`, one object per photo, sorted by `path`,
keys sorted. A reader must refuse a format byte above 1 (a newer app wrote it) and ignore keys it doesn't know, both
at the top and in rows.

```
{"rows":[{"date":1709280000,"dateSource":"filenameDate","height":20,"kind":"photo","modified":1700000000,
"offset":-28800,"path":"Screens/Screenshot 2024-03-01 at 12.34.56.png","screenshot":true,"size":5,"width":10}]}
```

(`conformance/format/golden/rows/2024-03.rows`, inflated, broken over two lines here.)

### Which month a row goes in

The month is the row's `date` read as wall-clock time at its own `offset`: shift `date` by `offset` seconds, take the
UTC calendar year and month, and write `yyyy-mm` with a four-digit year. Without `date`, the month is `undated`.
Round `date` down to a whole second first. An `offset` larger than 18 hours either way is read as 0. Dates before 1970
work: `-86400.25` with offset `19800` is `1969-12`. `conformance/format/golden/months.json` pins the rule.

The manifest's `calendarTimeZone` plays no part: it was used only to make `offset` for photos with no zone of their
own.

### Sort order

Rows (and digest records) are sorted by path. The Mac app sorts by Unicode canonical order; the helper sorts by UTF-8
bytes. The two agree for ASCII and precomposed (NFC) names; for decomposed names the order, and so the bytes and the
file's hash, may differ. The meaning never does, and readers must not depend on the order.

### Row fields

`path`, `size`, `modified` and `kind` are always present. Every other key is left out when it has no value.

| Key | JSON type | Meaning |
|---|---|---|
| `path` | string | The file's path relative to the root. |
| `size` | integer | Bytes. |
| `modified` | integer | Modification time, whole seconds since 1970, rounded down. |
| `kind` | string | `photo`, `raw` or `video`. |
| `sha256` | string | SHA-256 of the file's bytes, 64 lowercase hex. Only a hash the writer computed itself. |
| `dropbox` | string | Dropbox's content hash, 64 lowercase hex. |
| `onedrive` | string | OneDrive's QuickXorHash, 40 lowercase hex. |
| `date` | number | Capture time, seconds since 1970. May have a fraction. |
| `offset` | integer | Seconds east of UTC that `date` reads in as wall-clock time. Present whenever `date` is. |
| `dateSource` | string | Present only when the date wasn't the photo's own metadata: `filenameDate`, `filenameDateTime` or `fileModification`. |
| `width`, `height` | integer | Pixels, as the photo is shown (swapped for EXIF orientations 5 to 8). Both or neither. |
| `location` | array of 2 numbers | `[latitude, longitude]`, each rounded to 6 decimals (half away from zero). |
| `camera` | string | Make and model, as `Make Model` (`Apple iPhone 15 Pro`), trimmed of spaces. |
| `screenshot` | `true` | The photo is a screenshot. |
| `people` | array | `{"face": [x, y, w, h], "id": string}`: one per person, sorted by `id`. `id` is the person's file in `people/`. The box is normalized to the upright photo, origin top left, each number rounded to 4 decimals. Only when the manifest says `people` `1`. |
| `places` | array | `{"id": string, "name": string, "inferred"?: true}`: saved places the photo is in, sorted by `id`. `inferred` when only an inferred location puts it there. |
| `area` | object | Where the photo is: `country`, `countryCode`, `region`, `locality` (strings, each optional) and `inferred` (`true` when the location was inferred). Present only with at least one of `locality`, `region` or `country`. |
| `aesthetics` | number | An aesthetics score from −1 to 1, rounded to 3 decimals. |
| `caption` | string | The caption shown for the photo: PhotoFlock's own record, else the file's. |
| `description` | string | A description a model wrote. |
| `text` | string | Text found in the photo (OCR), trimmed. |
| `rating` | integer | −1 (rejected) to 5. Left out when 0. |
| `favorite` | `true` | A favorite. |
| `keywords` | array of strings | The keywords shown for the photo, without `Favorite`. |

Notes:

- **Hash fields.** The Mac app writes `sha256` whenever it has computed it, plus the cloud hash for where the root
  lives: `dropbox` for a root in Dropbox or on a network share or local disk, `onedrive` for a root in OneDrive,
  neither for other cloud folders. The helper writes `sha256` and `dropbox` on every row it hashed. A reader should
  use whichever is present.
- **Which hash matches.** A phone matches a file it lists in the cloud to a row by the hash its cloud reports. Among
  rows with that hash it prefers the row at the same path (compared case-insensitively, NFC), else the lowest path
  (the photo moved). Without a hash on either side it falls back to the same path and size.
- **Fields the helper never writes**: `people`, `places`, `area`, `aesthetics`, `caption`, `description`, `text`,
  `rating`, `favorite`, `keywords`, `onedrive`. The helper also leaves `width` and `height` out for RAW files (a RAW's
  own structure gives the preview's size, not the sensor's); the Mac app writes them.
- **Rows without a hash** are still listed.
- **Retired fields.** `event` and `categories` were once written. Readers derive events and categories from paths and
  `templates.json` now, and must ignore those keys if they meet them.
- **Types.** The Mac app's reader rejects a whole shard if a known key has the wrong JSON type. A writer must use the
  types above.

`conformance/format/golden/rows/1969-12.rows` holds a row with every rich field, and odd characters in its path.

### Dates and time zones

A row stores a capture moment (`date`, UTC seconds) and the offset it was taken at (`offset`). Show the photo's
time as `date + offset` read as UTC wall-clock time. `offset` already applies daylight saving for that moment.

Where `offset` comes from, in order:

1. The photo's own offset (EXIF `OffsetTimeOriginal`, an XMP date with an offset, a QuickTime date with one).
2. For a date read from a file name with an offset in it, that offset.
3. Otherwise the library's `calendarTimeZone` at that moment.

How the date itself is read, and the date fallback, are in [encodings](encodings.md#reading-a-photos-date).

## Prints (`PFBP`, format 1)

`prints/<month>-<hash16>.prints` holds the image prints (vectors for text search) of that month's rows, keyed by path.
Mac indexes only. The manifest's `printModel` names the model and `items` counts the prints.

Header, not compressed:

| Offset | Size | Content |
|---|---|---|
| 0 | 4 | ASCII `PFBP` |
| 4 | 1 | Format, `0x01` |
| 5 | 1 | Encoding: `0x01` int8, `0x02` float16 |
| 6 | 2 | Vector width (values per vector), UInt16 little-endian |
| 8 | rest | Raw DEFLATE of the records |

Records, inflated, sorted by path, read until the end:

```
u16 LE   path length in bytes
bytes    path, UTF-8 (the row's path)
bytes    the vector
```

The vector is `4 + width` bytes for int8 (a float32 scale, then one signed byte per value) and `2 × width` bytes for
float16. Both are described in [encodings](encodings.md#vectors). Every vector in a file has the header's width,
and every value is finite. The
Mac app writes int8, with today's model at width 512.

A format byte above 1 means a newer app wrote the file: don't read it. An unknown encoding byte, or a record cut short,
makes the file malformed.

## Writing an index

- Mac indexes: the Mac holds the index's lease while it can publish, and writes about every 15 minutes once its scans
  have settled. A month's shard is rewritten only when its bytes change, which, because the bytes are deterministic and
  the name is their hash, keeps unchanged months' names and revisions.
- Base layers: the helper takes the lease for one write, and only when it has something to write. It leaves a base
  layer alone when another writer's layer lists more rows, that writer's device is active, and its manifest was saved
  in the last 48 hours: a helper that has read less never replaces one that has read more.
- Both wait an hour before publishing a drop to under half the listed rows.

## Reading an index

1. Read the manifest ([how](writing.md#reading-a-manifested-folder)). Check its attributes.
2. Fetch the rows shards it lists. A shard whose `sha256` hasn't changed since you last read it hasn't changed.
3. Use each file only once its size and SHA-256 match the manifest.
4. For the library: match photos against the Mac's index (`index/<library-id>/`) first, then fill in the photos still
   unmatched from the base layer (`index/<library-id>.base/`). A Mac's row always wins.
5. For another cloud folder: read the folder layer whose `folder` attribute names it (above).

Nothing on the reading side checks `writtenAt` or whether the writer is active: an index is as current as its writer
last made it.
