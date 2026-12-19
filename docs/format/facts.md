# Facts

Each device publishes what it learned about photos in its own folder, `facts/<device-id>/`, so other devices don't
have to learn it again: the photos' hashes (digest lists) and the results of the Mac's scans (packs). It is a
[manifested folder](writing.md#manifested-folders): one writer (the device), a manifest saved last, files named once.

```
facts/<device-id>/
  manifest.json
  000001.pack                         scan result packs, numbered (Macs only)
  000002.pack
  digests/<list-id>/NN-<hash16>.digests   digest list shards
```

Nothing else is kept there. The manifest has no `attributes`. `items` on each entry is the number of records in the
file. The retiring delay and refresh interval are both 24 hours.

A helper's facts folder holds digest lists only.

## Whose facts count

A reader lists the folders in `facts/` (skipping hidden names) and leaves out:

- a device whose device file shows it inactive (not seen for 90 days);
- a device with no device file whose manifest's `writtenAt` is 90 days old or more.

## Digest lists

A digest list says, for each photo under one root, its path, size, modification time, SHA-256 and (where known)
Dropbox content hash. A Mac uses another device's list to learn a photo's SHA-256 without reading the photo, and so to
find shared results for it. What it takes from another Mac's list stays unchecked: it uses it only to find shared
results, and never republishes it. What it takes from a helper's list (a device whose file in `devices/` has `helper`)
by path, size and modified second, for a root it reaches over the network, it takes as its own SHA-256 (and Dropbox
hash), the same trust it gives its own hash of a network file whose size and time haven't changed: the helper read the
same bytes where they live. A Mac then never reads that photo to fingerprint it, and lists the hash as its own. A
match by Dropbox hash, or on a root on the Mac's own disks, stays unchecked.

### Lists and shards

- `<list-id>` is the root's ID: an Archive ID, or the library ID for the library's own photos. Use it exactly as
  recorded, case included.
- A list is split into 32 shards by folder. A record's shard is the [stable hash](encodings.md#the-stable-short-hash)
  of its folder (everything before the path's last `/`, or `""` for a file at the top), modulo 32.
- Shard `NN` is written `digests/<list-id>/NN-<hash16>.digests`, `NN` two decimal digits (`00` to `31`), `<hash16>`
  the first 16 hex digits of the file's SHA-256. Only shards with records are written.
- A list is complete only when every shard its manifest lists is there and verified. A reader must not use part of a
  list: a missing shard reads as missing photos.
- A list with no records has no files.

### Which photos are listed

Every photo, RAW and video under the root that is in its place and available, and whose SHA-256 the device computed
(for a Mac, also one it took from a helper's list as its own, above).
Paths are relative to the root.

### Shard layout (`PFDL`, version 2)

| Offset | Size | Content |
|---|---|---|
| 0 | 4 | ASCII `PFDL` |
| 4 | 1 | Version, `0x02` |
| 5 | rest | The body, [raw DEFLATE](encodings.md#compression) |

The body, inflated:

```
varint  count
count × record, sorted by path:
  varint  path length in bytes
  bytes   path, UTF-8
  varint  size, as the 64 bits of a signed integer (not zigzag)
  varint  zigzag(modified)
  32      SHA-256, raw bytes
  varint  extension area length in bytes
  entries filling the extension area, each:
    u8      tag
    varint  length in bytes
    bytes   value
```

| Tag | Value |
|---|---|
| 1 | Dropbox content hash, 32 raw bytes |
| 2 | The file's number on its volume (its inode) when it was read, 8 bytes, little-endian. Written only by a server running on a Mac as a Mac device, for a file read from a folder (not under a cloud listing's stamp): a reader compares it only with the same file on the same machine. A NAS's lists don't carry it. |

- Varints are unsigned LEB128: seven bits per byte, low bits first, the high bit set on every byte but the last.
  See [encodings](encodings.md#varints-and-zigzag).
- `modified` is the file's modification time in whole seconds since 1970, rounded down. Devices agree on times only to
  the second. Zigzag lets times before 1970 stay short.
- **Readers skip entries whose tag they don't know**, using its length. This is how a record gains a field (a OneDrive
  hash, say) without a new version: a new tag, never a new meaning for an old one. Tag numbers are never reused.
- Writers write entries in ascending tag order, at most one per tag, so the same record always gives the same bytes.
- A known tag with a value of the wrong length is damage: don't read the file.
- Paths are sorted by their text (see [the browse index](browse-index.md#sort-order) on how the Mac and the helper
  sort differ for decomposed names). Readers must not depend on the order.
- Bytes after the last record are ignored.
- Any other magic or version: don't read the file.

A worked example is in the [walkthrough](walkthrough.md#a-digest-list-shard-byte-by-byte).
`flock_format::digest_list` encodes and decodes it, and `conformance/format/golden/digests/` holds shards the Mac app
wrote.

### Matching a photo to a record

A Mac matches one of its photos to a record by path, size and modified second, or by Dropbox hash and size. Paths
compare as Unicode-equivalent: a precomposed (NFC) and a decomposed (NFD) spelling of a path are the same path. It
looks at devices in ascending device ID order and takes the first match, except that on a root it reaches over the
network a helper's match by path is taken first.

## Scan result packs

The Mac's scans (faces, people and subjects, image prints for search, aesthetics, captions, OCR text, perceptual
hashes) are slow. Each Mac publishes its results so the others can use them instead of scanning again. Only Macs
write packs.

### Files

- `NNNNNN.pack` at the top of the device's folder ([numbered](writing.md#file-names)), never rewritten.
- Each holds at most 8,000 records.
- When more than 12 packs are part full, the Mac merges the run from the first part-full pack to the newest, oldest
  first so newer records win, into new full packs, numbered after all existing ones, and retires the old ones.
- A merge also drops records whose SHA-256 is in no counting device's digest list (no photo anyone has). If any of
  those lists is incomplete, or a device has packs but no list yet, it drops nothing.
- A second kind of merge rewrites every pack. The Mac runs it only after the library stops sharing named faces, if it
  had published faces. It drops every `faces` record and, like the first kind, records no counting digest list holds.

### A pack is an SQLite database

A pack is an SQLite 3 database file with one table. The schema is equivalent to this DDL (the text SQLite stores in
`sqlite_master` may be spaced differently):

```sql
CREATE TABLE results (
  sha256     BLOB NOT NULL CHECK(length(sha256)=32),
  kind       TEXT NOT NULL,
  parameters TEXT NOT NULL,
  payload    BLOB NOT NULL,
  vectors    BLOB,
  PRIMARY KEY(sha256, kind, parameters)
) WITHOUT ROWID
```

- The page size is 16,384 bytes and the journal mode is `DELETE` (no `-wal` file). The file's `user_version` (the
  4-byte big-endian integer at offset 60 of the SQLite header) is **1**.
- A reader must skip a pack whose `user_version` isn't 1.
- Open it read-only, ideally as immutable (`file:<path>?immutable=1`), so no journal or lock files appear in the
  synced folder.

| Column | Content |
|---|---|
| `sha256` | The photo's SHA-256, 32 raw bytes. The result is about these bytes, wherever the file is. |
| `kind` | What the result is (below). |
| `parameters` | How it was made: model, version, orientation… (below). Compared as exact text. |
| `payload` | UTF-8 JSON, stored as a BLOB. |
| `vectors` | Raw vectors, or NULL. |

### Parameters

`parameters` is a list of `name=value` parts joined by `;`, in this order, each present only where the kind has it:

| Part | Meaning |
|---|---|
| `m=<model>` | The model's ID, an opaque string. |
| `v=<integer>` | The scanner's version. |
| `o=<integer>` | The orientation the photo was read in. Always present. `0` for every photo but a RAW; for a RAW, the orientation its XMP sidecar sets (`0` if none). |
| `f=<integer>` | The frame version: `0` for a photo, `1` for a video (a frame taken from it). |
| `p=<integer>` | The prompt version (captions). |
| `failed=os<major>` | The scan failed on this macOS major version (faces). |

| Kind | Parameters | Example |
|---|---|---|
| `faces` | m, v, o, f (+ failed) | `m=<face model>;v=3;o=0;f=0` (a video: `v=3001`, `f=1`) |
| `subjects` | v, o, f | `v=4;o=0;f=0` |
| `imagePrint` | m, o, f | `m=mobileclip-s0-3e0a7bf-center-crop-v1;o=0;f=0` |
| `aesthetics` | v, o | `v=1;o=0` |
| `caption` | m, o, f, p | `m=<caption model>;o=0;f=0;p=3` |
| `text` | v, o | `v=1;o=0` |
| `dhash` | o | `o=0` |

Model IDs and versions change when the Mac's models do. Treat them as opaque; a reader that wants a result made a
particular way looks up the exact parameters, and finds nothing for others. The values above are today's.

### Payloads

Compact JSON, keys sorted, written with `/` escaped as `\/`. Absent optional keys are left out.

**`faces`**: the faces found in the photo. An illustration (the numbers are made up):

```json
{"faces":[{"h":0.21,"pitch":-3.1,"quality":0.72,"roll":1.5,"w":0.16,"x":0.41,"y":0.22,"yaw":4.2}],"failed":false}
```

- `faces`: in the order the vectors follow. Each has `x`, `y`, `w`, `h` (the box, normalized to the upright photo,
  origin top left), `quality` (a number), and optional `yaw`, `pitch`, `roll` (numbers: the head's pose as the face detector reports it; units not verified).
- `failed`: `true` with an empty `faces` when the scan failed; such a record's parameters end in `failed=os<major>`.
- `frame` (optional): `{"value": integer, "timescale": integer}`, the time of the video frame scanned. Never on a
  photo; a video's record may lack it (older scans), and a failed record may have it.
- **vectors**: one face print per face, 512 [float16](encodings.md#float16-vectors) values each (1,024 bytes),
  one after another. NULL when there are no faces. A reader must check that the vectors are exactly 1,024 bytes per
  face. Prints are normalized to unit length as 32-bit floats before narrowing to float16, so on disk they are only
  approximately unit length.
- The Mac publishes `faces` records only while the library shares named faces.

**`subjects`**: who and what is in the photo.

| Key | Type |
|---|---|
| `personCount`, `faceCount`, `handCount` | integer |
| `largestPersonFraction`, `personCoverage`, `largestFaceFraction`, `animalCoverage` | number |
| `animalKind` | string, optional |
| `regions` | array of `{"kind", "x", "y", "width", "height", "person"?: integer}` |

A region's `kind` is `face`, `body`, `thighs`, `lowerLegs` or `subject`. A record with a kind the reader doesn't
know is skipped.

**`imagePrint`**: payload `{}`. The vector is the photo's image print for text search, 512 float16 values (1,024
bytes), from the model named in `m=`. Normalized to unit length as 32-bit floats before narrowing, so approximately
unit length on disk.

**`aesthetics`**: `{"score": number, "utility": bool}`. Not published for RAW files.

**`caption`**: `{"text": string}`, a description a model wrote.

**`text`**: the text found in the photo (OCR).

| Key | Type | Meaning |
|---|---|---|
| `lines` | array | `{"text", "score", "x", "y", "width", "height"}`. Boxes normalized, origin at the **bottom** left. |
| `rectangleArea` | number | |
| `recognitionSeconds` | number | |
| `suggestion` | object, optional | `{"category", "reasons": [string]}`. `category` is `Receipts & invoices`, `Screenshots`, `Pages & scans`, `Signs & references` or `Other documents`. |
| `assessment` | object, optional | `{"version", "likelihood", "reasons": [string]}`. `likelihood` is `likelyDocument`, `uncertain` or `unlikelyDocument`. |

**`dhash`**: `{"dhash": "<16 lowercase hex>"}`, a 64-bit perceptual hash for finding near-duplicates.

A payload or vectors a reader can't decode count as no result.

### Picking a result

For a photo's SHA-256, kind and parameters, take the record from the device with the lowest device ID (compared as
text) that has it, and within that device from its highest-numbered pack. Skip packs that can't be read or verified.
One record is picked per key **before** its payload is decoded: if that record turns out malformed, the result is
missing, and another device's record for the key is not used instead.

For faces, a failure record counts only when it is keyed `failed=os<major>` with the reader's own macOS major
version, and only when no device has a success for the photo.

## Where the rest is

People's names and face decisions are [settings](settings.md#facesperson-uuidjson). Category examples are inside
[category files](settings.md#categoriesuuidjson). Neither is under `facts/`.
