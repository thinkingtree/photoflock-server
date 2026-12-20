# Encodings and hashes

## Compression

Every compressed file (digest list shards, rows shards, prints) is **raw DEFLATE** (RFC 1951): no zlib header and no
checksum. In most libraries, inflate it with a negative window size (`zlib.decompress(data, -15)` in Python,
`DeflateDecoder` in Rust's `flate2`).

To write bytes identical to the Mac app's, deflate with zlib at level 5 and its default window (15), memory level (8)
and strategy. Identical bytes give the same file name, so an unchanged shard keeps its name. Readers don't need this,
and should limit how much they inflate: the helper refuses digest list bodies over 512 MiB and rows bodies over 1 GiB.
`flock_format::compression` does both.

## Varints and zigzag

Digest lists store integers as unsigned LEB128 varints: seven bits per byte, the low seven bits first, the high bit
(`0x80`) set on every byte except the last.

```
300 = 0b1_0010_1100   ->  0xAC 0x02
```

Signed values use zigzag first: `z = (n << 1) ^ (n >> 63)` (arithmetic shift, 64-bit), decoded as
`n = (z >> 1) ^ -(z & 1)`. So 0, −1, 1, −2 become 0, 1, 2, 3, and 1700000000 becomes 3400000000, the five bytes
`80 c4 9f d5 0c`.

A digest list's `size` is not zigzagged: it is the 64 bits of the signed size read as unsigned. Sizes are never
negative, so this is the same number. A reader should stop at a varint longer than ten bytes.

## Hex

Every hash in JSON is lowercase hex. Readers should accept upper case too.

## Hashes

### SHA-256

The SHA-256 of a file's bytes is a photo's identity everywhere in PhotoFlock: in digest lists, rows, packs, photo
references and snapshot names. It is also how manifests check files, and what hash-named files are named by. JSON
writes it as 64 lowercase hex digits; binary files store the 32 raw bytes.

### Dropbox's content hash

As Dropbox defines it: split the bytes into blocks of 4,194,304 bytes (4 MiB; the last may be shorter), take the
SHA-256 of each block, concatenate the 32-byte block hashes, and take the SHA-256 of that. An empty file has no blocks,
so its hash is the SHA-256 of zero bytes (`e3b0c442…b855`). 32 bytes, 64 hex digits.

`conformance/format/golden/hashes.json` holds both hashes of bytes `i % 251` for lengths 0, 1, 4,194,303, 4,194,304,
4,194,305 and 9,437,184. `flock_format::hashes::DropboxContentHasher` computes it.

### OneDrive's QuickXorHash

As Microsoft defines it, written in lowercase hex rather than the base64 Microsoft's API uses:

1. Start with a 160-bit register of zeros.
2. XOR byte number `i` (from 0) into the register at bit position `(11 × i) mod 160`, wrapping round the 160 bits.
   Bit positions count from bit 0 of register byte 0 (little-endian).
3. XOR the file's length, as 8 little-endian bytes, into the register's last 8 bytes (bytes 12 to 19).
4. The hash is the register's 20 bytes, byte 0 first: 40 hex digits.

| Bytes | QuickXorHash |
|---|---|
| none | `0000000000000000000000000000000000000000` |
| `a` | `6100000000000000000000000100000000000000` |
| `abc` | `6110c31800000000000000000300000000000000` |
| 1,000 bytes, `i % 251` | `29ba617290a89576f5ff75a6f79d2f533797d5eb` |

These were checked against the Mac app's implementation. `flock-format`'s `QuickXorHasher` computes it; the helper
doesn't record it.

### Which cloud hash a file carries

The Mac app computes SHA-256, Dropbox's and OneDrive's hash in one read of the bytes. It writes a cloud hash so a
device can match a cloud listing to photos without downloading them:

- In rows: `dropbox` for roots in Dropbox or not in a cloud folder; `onedrive` for roots in OneDrive.
- In digest lists: Dropbox's only, when known.
- In photo references: `dropboxHash` and `oneDriveHash`, beside `sha256`.

Other cloud services (iCloud Drive, Google Drive, Synology Drive) report no hash PhotoFlock uses.

### The stable short hash

64-bit FNV-1a over the text's UTF-8 bytes:

```
h = 0xcbf29ce484222325
for each byte b:  h = (h XOR b) × 0x00000100000001b3   (mod 2^64)
```

| Text | FNV-1a | mod 32 |
|---|---|---|
| `""` | `cbf29ce484222325` | 5 |
| `a` | `af63dc4c8601ec8c` | 12 |
| `Camera` | `54d1b2a64667e32e` | 14 |
| `2024/2024_07_04 - Lake` | `627b69a461e09fbf` | 31 |

It picks a digest record's shard (the hash of its folder, mod 32). No normalization is applied: `Café` precomposed
and decomposed hash differently, as `conformance/format/golden/hashes.json` shows. `flock_format::hashes::stable_hash`.

Note that `golden/hashes.json` writes each `fnv1a` in lowercase hex **without** zero padding: a hash whose top digit
is 0 appears with 15 digits (or fewer). Pad to 16 digits before comparing as text, or compare as numbers.

### Other short IDs from SHA-256

- Hash-named files: the first 16 hex digits of the file's SHA-256.
- Folder layer IDs: `folder-` and the first 16 hex digits of the SHA-256 of the folder's lower-case path
  ([browse index](browse-index.md#indexes-and-layers)).
- Face snapshot names: the first 8 bytes (16 hex) of the SHA-256 of `x,y,w,h` ([settings](settings.md#snapshots-snapshotsaanamepfsnap)).

## Vectors

### float16 vectors

IEEE 754 binary16 values, 2 bytes each, **little-endian**, one after another. No header, no count: the width comes
from the context (512 for today's face prints and image prints). Used by face prints and image prints in packs, and
by prints files with encoding `0x02`. Converting to 32-bit floats is exact. Narrowing from 32-bit floats rounds to
nearest, ties to even; values too large overflow to ±infinity. Vectors are normalized to unit length as 32-bit floats
before they are narrowed (or quantized), so on disk they are only approximately unit length.

```
3c00 -> 1.0     bc00 -> -1.0     3800 -> 0.5     0000 -> 0.0
stored as bytes 00 3c, 00 bc, 00 38, 00 00
```

### int8 vectors

Used by prints files with encoding `0x01`:

```
f32 LE   scale
i8 × width   values (two's complement)
value[i] = i8[i] × scale
```

The Mac app quantizes with `scale = max(|v|) / 127` (or 1 when every value is 0) and
`q = clamp(round(v / scale), -127, 127)`, rounding halves away from zero. It never writes −128. Image prints are
compared by dot product, as cosine similarity.

## Reading a photo's date

A row's `date` and `offset` must come out the same on every device, or the same photo lands in two months. The Mac app
is the reference, `flock_format::dates` ports its rules, and `conformance/format/inputs/dates.json` with
`golden/dates.json` pins them. In short:

**Photos.** Take EXIF `DateTimeOriginal` with `OffsetTimeOriginal`, else `DateTimeDigitized` with
`OffsetTimeDigitized`.

- The date must be exactly `yyyy:MM:dd HH:mm:ss` with a valid calendar date and time. Anything else is no date.
- An offset must be exactly `+HH:MM` or `-HH:MM`. With a valid one, the date is read at that offset. With an offset of
  that form but out of range (`+99:99`), there's no date. With none, the date is read as a camera clock in the
  library's `calendarTimeZone` (a time a daylight-saving change skips reads as the next valid time; a repeated one as
  the first).
- If no offset was used, an XMP creation date (`photoshop:DateCreated`, then IPTC's date and time, then
  `xmp:CreateDate`, the first with a time of day) is used when there was no EXIF date, or when it names the same clock
  as the EXIF date, and its offset then gives the zone.
- A RAW file's XMP sidecar wins over the RAW for date and orientation.

**Videos.** QuickTime `com.apple.quicktime.creationdate`, else `©day`, read as `yyyy-MM-ddTHH:mm:ss` then `Z`,
`±HH`, `±HHMM` or `±HH:MM`, with no fraction or space. Trailing NULs are dropped. The reading is lenient in one way:
a day past the month's end (up to 31) and hour 24 roll over into the next days (`2024-02-30T24:00:00Z` is
2024-03-02T00:00:00Z). Minutes and seconds must be 59 or less. The offset is kept only when written with a colon.

### The date fallback

A photo without a date from its metadata is dated by `collection.json`'s `undatedDateFallback`:

- `none`: undated.
- `filename` (the default): a date in the file's name, without its extension. `2024-03-01`, `2024_03_01`,
  `2024.03.01` or `20240301`, years 1800 to 2199, optionally followed by a time after `T`, `_`, space or `-`
  (`12:34:56`, `12.34.56`, `12-34-56` or `123456`), optionally followed by `Z`, `z`, or an offset `±HHMM` or `±HH:MM` with hours up to 14 and any minutes up to 59. A name with
  two different dates, or date-like text that isn't a valid date, gives no date. A date alone is midnight. The date is
  read at the name's offset, else in the library's zone. `dateSource` is `filenameDate` or `filenameDateTime`.
- `filenameThenFileTimestamps`: as `filename`, else the file's modification time, unless it is 0 or less or later than
  a day from now. `dateSource` is `fileModification`, and the date keeps the file system's fraction of a second.

## Media kinds

Which files are photos is decided by extension, case-insensitive:

| Kind | Extensions |
|---|---|
| photo | jpg, jpeg, heic, heif, png, tif, tiff, gif, bmp, webp, avif, jxl |
| raw | cr2, cr3, nef, nrw, arw, raf, rw2, orf, dng, pef, srw |
| video | mov, mp4, m4v, 3gp, avi, mpeg, mpg |
| sidecar (no row) | xmp, aae, thm |

The Mac app also asks macOS about other extensions, so a Mac's index may list a few more. Hidden names and the names
system and NAS software add (`.DS_Store`, `Thumbs.db`, `desktop.ini`, `@eaDir`, `#recycle`, `#snapshot`, `@Recycle`,
`__MACOSX` and the like) are skipped, with everything under them. A screenshot is a photo whose name starts
`screenshot` or `screen shot`, case-insensitive.

## Matching a file across devices

Devices spell one file's path differently: Dropbox and the cloud services keep the case each device first wrote, macOS
hands out decomposed names (NFD) on some volumes, and a case-sensitive SMB share can even hold two files whose names
differ only in case. Wherever one device's path is looked up among another's (digest records, browse index rows, the
helper pairing its catalog with the cloud's listing), the lookup is:

1. the exact path, if a file has it;
2. otherwise the path's **key**, if exactly one file has that key. Two files with one key match neither.

The key is the path composed to NFC, then lower-cased by Unicode's default mapping one character at a time, with no
locale and no context (`İ` becomes `i̇`, a final `Σ` becomes `σ`, `ß` stays). Apps: `FileKey`; helper:
`flock_format::paths::file_key` and `FileKeys`. Golden: `file-keys.json`.
