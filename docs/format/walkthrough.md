# Read a library in 10 minutes

This walks through a real `.photoflock`: the one in `conformance/format/rust-output/.photoflock`, which the helper
wrote from the sample photos in `conformance/format/photos/`, and the Mac app's golden files in
`conformance/format/golden/`. Every byte shown is in those files. You need Python 3 and nothing else.

```
cd conformance/format/rust-output/.photoflock
```

## 1. Which library is this?

`library.json` is an [envelope](envelopes.md#the-envelope). The ID is in its value:

```json
{
  "format" : 2,
  "id" : "11111111-2222-4333-8444-555555555555",
  "kind" : "library",
  ...
  "value" : {
    "libraryID" : "11111111-2222-4333-8444-555555555555"
  }
}
```

`collection.json` says the library's calendar time zone is `America/Los_Angeles` and undated photos are dated from
their file names.

## 2. Who uses it?

`devices/` holds two files:

- `0123456789abcdef0123456789abcdef.json`: a Mac ("Studio Mac"). Its `folders.archive` says its Archive is the
  folder `Archive` on a network share (`kind` `network`, with its `server` and `volumeName`), with three sample
  files, and its `archiveIDs` says
  the Archive's ID is `0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c`, made 2026-01-01.
- `6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f.json`: a helper (it has a `helper` key, `kind` `nas`). No folders, no
  Archive IDs.

The helper's photo folder holds all three of the Mac's samples (`Camera/gps.jpg`, `offset.jpg`, `clock.tiff`) at
the sizes and hashes recorded, so it is the Mac's Archive, and the helper published under its ID. Both devices were
seen on 2026-12-13, so both count as active until 90 days after that; read today, long after, they would be
inactive. See [devices](devices.md).

## 3. Open a browse index

`index/` holds one folder, `0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c.base`: the base layer of the Archive. No Mac
index (`index/0b6f3f1e-…/` without `.base`) is there, so the base layer is all there is.

Its `manifest.json` begins:

```json
{
  "attributes" : {
    "calendarTimeZone" : "America/Los_Angeles",
    "id" : "0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c",
    "kind" : "browseIndex",
    "layer" : "base",
    "people" : "0",
    "role" : "archive",
    "rowFormat" : "1",
    "writer" : "6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f",
    "writerName" : "..."
  },
  "files" : [
    ...
    {
      "items" : 2,
      "path" : "rows/2024-03-3cbacf788cb3ec91.rows",
      "revision" : 1797206192,
      "sha256" : "3cbacf788cb3ec915475bed63d62929a39152b5fac4e531acf97a97baa3274f9",
      "size" : 377
    },
```

Check the attributes: `kind` is `browseIndex`, `role` is `archive`, `id` matches the folder name without `.base`,
and `rowFormat` is `1`, which we read. Not `fresh`, `format` 1: we can read it.

The March 2024 shard holds 2 rows, is 377 bytes, and its name ends in the first 16 hex digits of its SHA-256.
Check it before using it:

```
$ shasum -a 256 index/*/rows/2024-03-*.rows
3cbacf788cb3ec915475bed63d62929a39152b5fac4e531acf97a97baa3274f9  ...
$ wc -c < index/*/rows/2024-03-*.rows
377
```

Both match the entry. Had they not, the file would still be syncing.

## 4. A rows shard byte by byte

The first bytes:

```
$ xxd -l 16 index/*/rows/2024-03-*.rows
00000000: 5046 4252 01ad 92c1 6e1c 210c 865f 65c5  PFBR....n.!.._e.
```

| Bytes | Meaning |
|---|---|
| `50 46 42 52` | `PFBR`: a rows shard |
| `01` | Format 1 |
| `ad 92 c1 …` to the end | Raw DEFLATE |

Inflate the rest with no zlib header:

```
$ python3 -c "import sys,zlib; d=open(sys.argv[1],'rb').read(); print(zlib.decompress(d[5:], -15).decode())" index/*/rows/2024-03-*.rows
```

```json
{"rows":[{"date":1709280000,"dateSource":"filenameDate","dropbox":"a7429042b247a8394e2851a5a14a45d80c3c8fa6bb045e63ebe359fb9386d47c","height":48,"kind":"photo","modified":1700000000,"offset":-28800,"path":"Screens/Screenshot 2024-03-01 at 12.34.56.png","screenshot":true,"sha256":"755e6329fca817b961c3b7eda9708c685d748263cdd7cf87228ed1201e748897","size":280,"width":64},{"date":1709325296,"dropbox":"3ad39adc9bb670556c84df9ce99c7c786e88ce74b553da155c52361482994450","height":48,"kind":"photo","modified":1700000000,"offset":-28800,"path":"offset.jpg","sha256":"a87994cfc5993a48261354d52b4b2f6fe1071a55e7cddda11bad48b4a4beaf71","size":1026,"width":64}]}
```

Read the first row:

- `path` `Screens/Screenshot 2024-03-01 at 12.34.56.png`, relative to the Archive.
- `kind` `photo`, `size` 280 bytes, `modified` 1700000000 (2023-11-14T22:13:20Z).
- No camera date in the PNG, so the library's fallback (`filename`) dated it from its name: `dateSource`
  `filenameDate`, a date with no time, so midnight. `date` 1709280000 is 2024-03-01T08:00:00Z. `offset` −28800 is
  −8 hours, Los Angeles in March before daylight saving. Wall-clock time: 1709280000 − 28800 = 2024-03-01 00:00:00,
  so the month is `2024-03`, the shard it's in.
- `screenshot` because its name starts `Screenshot`. `width` 64, `height` 48.
- Both `sha256` and `dropbox` hashes, so a phone listing Dropbox can match it without downloading it.

The second row, `offset.jpg`, has no `dateSource`: its date came from its EXIF, with its own offset.

All rows of the index, with their months:

| Month shard | Path | `date` | `offset` |
|---|---|---|---|
| 2017-10 | clock.tiff | 1507749194 | −25200 |
| 2019-01 | digitized.heic | 1546378445 | −28800 |
| 2021-11 | clock.jpg | 1636273800 | −25200 |
| 2022-02 | Camera/null island.jpg | 1645597342 | −28800 |
| 2023-01 | Screens/IMG_20230102_030405.png | 1672657445 | −28800 |
| 2023-07 | iptc.jpg | 1688454900 | 7200 |
| 2024-03 | Screens/Screenshot 2024-03-01 at 12.34.56.png | 1709280000 | −28800 |
| 2024-03 | offset.jpg | 1709325296 | −28800 |
| 2024-07 | Camera/gps.jpg | 1720149300 | −25200 |
| 2024-12 | creationdate.mov | 1735081205 | −28800 |
| 2025-06 | offset.heic | 1751295598 | 32400 |
| undated | Screens/plain.png | | |
| undated | undated.png | | |

A Mac's index has the same framing with more fields. `conformance/format/golden/rows/1969-12.rows` holds one row the
Mac app wrote with `people`, `places`, `area`, `aesthetics`, `caption`, `description`, `text`, `rating`, `favorite`
and `keywords`, a date before 1970, and a path with quotes, a backslash, a control character and an emoji. See
[the browse index](browse-index.md#row-fields).

## 5. A digest list shard byte by byte

The smallest shard the Mac app wrote is `conformance/format/golden/digests/05.digests`, 54 bytes (in a library it
would be named `05-c341dc2f6900daa0.digests`, by its SHA-256):

```
$ xxd ../../golden/digests/05.digests
00000000: 5046 444c 0263 644d d4cb 2a48 6768 3832  PFDL.cdM..*Hgh82
00000010: ff2a 4fc0 6c5e 37c7 e587 7771 f4ff d208  .*O.l^7...wq....
00000020: 9d2b 1fae 50b7 b2c1 a5fa 60b9 b5ac 436e  .+..P.....`...Cn
00000030: 4573 db3b 0600                           Es.;..
```

`50 46 44 4c` is `PFDL`, `02` the version, and the other 49 bytes are raw DEFLATE. Inflated, the body is 46 bytes:

```
01 05 61 2e 6a 70 67 00 80 c4 9f d5 0c 50 9b 0d 46 41 a7 c3 ba 08 8f fa 28 55 9d 1f 57 20 7e a9
80 44 7b c1 77 3b 1d 40 6d 78 83 86 ee 00
```

| Bytes | Field | Value |
|---|---|---|
| `01` | count | 1 record |
| `05` | path length | 5 |
| `61 2e 6a 70 67` | path | `a.jpg` |
| `00` | size | 0 bytes |
| `80 c4 9f d5 0c` | zigzag modified | 3400000000, so 1700000000 (2023-11-14T22:13:20Z) |
| `50 9b … 86 ee` (32 bytes) | SHA-256 | `509b0d4641a7c3ba088ffa28559d1f57207ea980447bc1773b1d406d788386ee` |
| `00` | extension area length | empty: no Dropbox hash |

Decoding the varint `80 c4 9f d5 0c`: the low seven bits of each byte, lowest first, are 0, 68, 31, 85, 12, so
`0 + 68·2^7 + 31·2^14 + 85·2^21 + 12·2^28 = 3400000000`. It is even, so the time is positive: 3400000000 / 2.

Why shard 05? `a.jpg` is at the top, so its folder is `""`, whose FNV-1a is `cbf29ce484222325`, and that mod 32 is
5. The helper's shards in `rust-output` work the same way: `Camera/gps.jpg` and `Camera/null island.jpg` are in
shard 14, because FNV-1a of `Camera` is `54d1b2a64667e32e`, which is 14 mod 32. That shard's records each have a
Dropbox hash: an extension area of 34 bytes (`22`), holding tag `01`, length `20` (32), and the hash.

The helper's facts are in `facts/6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f/`: three shards of the list
`0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c` (the Archive), 13 records in all, one per photo. See [facts](facts.md).

## 6. All of it, in one script

This reads every browse index and digest list in a `.photoflock` folder, checking every file against its manifest.
It skips the safety limits a real reader should have (see [encodings](encodings.md#compression)).

```python
import hashlib, json, os, sys, zlib

root = sys.argv[1]  # the .photoflock folder

def envelope(path):
    with open(os.path.join(root, path), "rb") as f:
        return json.load(f)

def manifested(folder):
    """The files a manifested folder lists, each verified, as {path: bytes}."""
    try:
        manifest = envelope(os.path.join(folder, "manifest.json"))
    except FileNotFoundError:
        return {}, {}  # no manifest yet: the folder holds nothing
    if manifest["format"] > 1:
        raise ValueError("written by a newer PhotoFlock")
    if manifest.get("fresh"):
        return manifest, {}
    files = {}
    for entry in manifest["files"]:
        try:
            with open(os.path.join(root, folder, entry["path"]), "rb") as f:
                data = f.read()
        except FileNotFoundError:
            continue  # still syncing
        if len(data) == entry["size"] and hashlib.sha256(data).hexdigest() == entry["sha256"]:
            files[entry["path"]] = data
    return manifest, files

def rows(data):
    assert data[:4] == b"PFBR" and data[4] == 1
    return json.loads(zlib.decompress(data[5:], -15))["rows"]

def varint(body, i):
    value = shift = 0
    while True:
        byte = body[i]; i += 1
        value |= (byte & 0x7F) << shift; shift += 7
        if byte < 0x80:
            return value, i

def digests(data):
    assert data[:4] == b"PFDL" and data[4] == 2
    body = zlib.decompress(data[5:], -15)
    count, i = varint(body, 0)
    for _ in range(count):
        length, i = varint(body, i)
        path = body[i:i + length].decode(); i += length
        size, i = varint(body, i)
        z, i = varint(body, i)
        modified = (z >> 1) ^ -(z & 1)
        sha256 = body[i:i + 32].hex(); i += 32
        extensions, i = varint(body, i)
        end, dropbox = i + extensions, None
        while i < end:
            tag = body[i]
            length, i = varint(body, i + 1)
            if tag == 1:
                dropbox = body[i:i + length].hex()
            i += length
        yield path, size, modified, sha256, dropbox

library_id = envelope("library.json")["value"]["libraryID"]
print("library", library_id)
for name in sorted(os.listdir(os.path.join(root, "index"))):
    if name.startswith("."):
        continue
    manifest, files = manifested(os.path.join("index", name))
    attributes = manifest.get("attributes", {})
    if attributes.get("kind") != "browseIndex" or not attributes.get("rowFormat", "").isdigit():
        continue
    if int(attributes["rowFormat"]) > 1:
        continue  # rows a newer PhotoFlock wrote
    print(name, attributes["role"], attributes["id"])
    for path, data in sorted(files.items()):
        if path.startswith("rows/") and path.endswith(".rows"):
            for row in rows(data):
                print("  ", path[5:12], row["path"], row.get("date"), row.get("offset"))
for device in sorted(os.listdir(os.path.join(root, "facts"))):
    if device.startswith("."):
        continue
    manifest, files = manifested(os.path.join("facts", device))
    for path, data in sorted(files.items()):
        if path.startswith("digests/"):
            for record in digests(data):
                print(device, path.split("/")[1], *record[:3])
```

```
$ python3 read.py conformance/format/rust-output/.photoflock
library 11111111-2222-4333-8444-555555555555
0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c.base archive 0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c
   2017-10 clock.tiff 1507749194 -25200
   ...
   undated undated.png None None
6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f 0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c clock.jpg 1006 1700000000
   ...
```

## 7. Where to go next

- A Mac's library has much more: settings ([settings](settings.md)), scan results in SQLite packs, which any SQLite
  tool opens ([facts](facts.md#scan-result-packs)), and image prints ([browse index](browse-index.md#prints-pfbp-format-1)).
- Before you write anything, read [writing](writing.md): write-then-rename, the manifest last, leases, and write only
  your own files.
- `cargo test -p flock-format` checks the Rust codecs against every golden; a codec of your own can do the same with
  `conformance/format/inputs/` and `golden/`.
