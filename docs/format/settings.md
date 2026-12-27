# Settings and records

All the files on this page are [envelopes](envelopes.md) unless they say otherwise. Value keys are listed; keys marked
optional are left out when they have no value. Readers must keep (when rewriting) and otherwise ignore keys they don't
know.

The big documents (books, cards, saved search queries) are described to their top-level keys. Their deeper structure
is the Mac app's own and changes with it.

## Photo references

Settings that name a photo use a photo reference:

| Key | Type | Meaning |
|---|---|---|
| `root` | string | `library`, `archive`, or (in batch claims) `unsorted`. |
| `path` | string | The photo's main file, relative to its root. |
| `sha256` | string, optional | The SHA-256 of the file's bytes, lowercase hex. |
| `dropboxHash` | string, optional | Dropbox's content hash, 64 lowercase hex. Only beside `sha256`. |
| `oneDriveHash` | string, optional | OneDrive's QuickXorHash, 40 lowercase hex. Only beside `sha256`. |

Readers find the photo by path first, then by hash. The hashes are described in [encodings](encodings.md#hashes).

## `templates.json`

Kind `templates`. How the library's folders are named.

| Value key | Type | Meaning |
|---|---|---|
| `rules` | array | Folder templates, each below. Required: without it the file can't be read. Readers skip a rule they can't read (a `kind` they don't know, a missing key), not the list. |
| `sectionConvention` | string, optional | `numbered` or `dated`. |
| `sectionSplitting` | string, optional | `off`, `byDestination` or `byDay`. |

Each rule:

| Key | Type | Meaning |
|---|---|---|
| `id` | string, UUID | The rule's ID. Rules merge by it. |
| `kind` | string | `Events`, `Categories`, `Documents`, `Folders` or `Other`. |
| `pattern` | string | The folder pattern. |
| `enabled` | bool | |
| `confirmed` | bool | |
| `partialDates` | bool, optional | |
| `notCategories` | array of strings, optional | Folders the pattern matches that aren't categories. Left out when empty. |

## `categories/<uuid>.json`

Kind `category`. A category is a folder of the library, named by its destination.

| Value key | Type | Meaning |
|---|---|---|
| `rule` | string, UUID | The template rule it follows. |
| `destination` | string | Its folder path, which is also its name. |
| `archiveAliases` | array of strings, optional | Names the same category has in the Archive. |
| `setup` | object, optional | How photos are suggested for it: `description` (string), `enabled` (bool), `automaticSuggestions` (bool), `locationRules`, `peopleHints`, `examples`. |

- `locationRules`: `{"enabled": bool, "conditions": [{"id", "placeID", "relation": "isAt" or "isNotAt"}], "missingGPS": "useNormalMatching" or "excludeCategory"}`.
- `peopleHints`: an object keyed `noPeople`, `handsOnly`, `portrait`, `group`, `crowd` or `animal`, each `expect`,
  `avoid` or `ignore`.
- `examples`: `{"selected", "added", "excluded", "sample"}`, all four arrays of photo references, all four present
  when `examples` is. References without `sha256` are dropped on reading. The lists merge as sets by root, path and
  SHA-256.

`name` is a retired key (format 1). The Mac app removes it when it rewrites the file.

## `places/<uuid>.json`

Kind `place`. A saved place.

| Value key | Type | Meaning |
|---|---|---|
| `name` | string | |
| `latitude`, `longitude` | number | Degrees. |
| `radiusMeters` | number | |
| `isHome` | bool | |
| `from`, `to` | date strings, optional | When the place applies (a former home, say). |

## `people/<uuid>.json`

Kind `person`.

| Value key | Type | Meaning |
|---|---|---|
| `name` | string | |
| `birthday` | object, optional | `{"month": integer, "day": integer}`. A `year` in older files is ignored. |

## `faces/<person-uuid>.json`

Kind `faces`. Which faces people confirmed or rejected as this person. Written only while the library shares named
faces.

| Value key | Type | Meaning |
|---|---|---|
| `decisions` | array | `{"photo": photo reference, "rect": [x, y, w, h], "state": "confirmed" or "rejected"}`, sorted by key. |

`rect` is the face's box normalized to the photo as shown upright (0 to 1), origin at the top left, each number
rounded to 4 decimals. Decisions merge by photo plus the box rounded to 3 decimals. A reader places a decision on a
face it detected when their boxes overlap by at least half (intersection over union 0.5).

The faces themselves (boxes and face prints) are in the [scan result packs](facts.md#scan-result-packs).

## Photo records

`metadata/`, `boxes/`, `books/` and `cards/` hold **records**: lists of entries, each about one photo, each merged on
its own. An entry:

| Key | Type | Meaning |
|---|---|---|
| `id` | string | The entry's ID: a random lowercase UUID, made once and kept for the entry's life. |
| `root` | string | `library` or `archive`. |
| `path` | string | The photo's main file, relative to its root. |
| `sha256` | string, optional | Lowercase hex. |
| *state* | see each file | The entry's value, under a key that says what it is (`rating`, `caption`, `tagged`, `picked`, `included`…). |
| `keyword` | string | Keyword entries only: the keyword as typed. |
| `base` | same as the state, optional | What the photo's own file said when the value was set. |
| `changedAt` | date string | When the value was set. |
| `changedBy` | string | The device that set it. |
| `removed` | `true`, optional | A tombstone: the entry was removed. It keeps its last value. |
| `removedAt` | date string, optional | When it was first removed. |
| `missingOn` | object, optional | `{device ID: date}`: the devices that can't find the photo, since when. |

Merging: for the same `id`, the newer `changedAt` wins, then the larger `changedBy`. Unknown keys on an entry are kept.
A device writes or clears only its own key in `missingOn`. Tombstones are dropped 210 days after `removedAt` (or
`changedAt`). When every device with a file in `devices/` that isn't a helper (active or not) has had the photo missing
for 180 days, a Mac writes a tombstone for it. Helpers (a device file with `helper`) don't count: a helper writes no
`missingOn`. A device flags a photo only when the folder it was in is reachable and the file is confirmed gone, never
for an unplugged drive or a folder missing altogether, so a photo kept where only a helper reaches keeps its entries. Readers match an
entry to a photo by path, then by `sha256`.

### `metadata/<00..3f>.json`

Kind `photoMetadata`, `id` the shard name. Ratings, captions and keywords PhotoFlock records itself, 64 shards.

- Value: `{"photos": [entry, ...]}`, entries sorted by `id`.
- The shard an entry goes in: read the first two characters of its `id` as a hex byte `b` (a non-hex character makes
  `b` 0), then the shard is `b * 64 / 256` (that is, `b / 4`) as two lowercase hex digits: `00` to `3f`.
- One entry is one value of one kind, told apart by its state key:

| State key | Type | Meaning |
|---|---|---|
| `rating` | integer 0 to 5 | Stars. 0 means cleared to unrated. Any other number makes the entry unreadable (skip it, keep it on rewrite). |
| `caption` | string | The caption. `""` means cleared. |
| `tagged` | bool | With `keyword`: `true` adds the keyword to the photo, `false` removes it explicitly. One entry per photo and keyword. |

- Keywords compare folded: trimmed, runs of spaces, `,` and `;` made one space, cut to 64 characters, then case,
  diacritic and width insensitive.
- **A favorite is the keyword `Favorite`.** `tagged: false` on it means "explicitly not a favorite".
- A record's `base` may be −1 for a rating: a file's own XMP rating runs from −1 (rejected) to 5. PhotoFlock itself
  records 0 to 5.
- PhotoFlock treats the photo's own file as the truth: when a photo's file changes after the record was set and no
  longer says what `base` says, the record is overtaken and removed.

### `boxes/<uuid>.json`

Kind `photoBox`. A box of picked photos.

| Value key | Type | Meaning |
|---|---|---|
| `version` | integer | 2. |
| `name` | string | |
| `nameChangedAt` | date string | The newer name wins. |
| `createdAt` | date string | The earliest wins. |
| `createdBy` | string | Device ID. |
| `photos` | array | Entries with state key `picked` (bool). No `base` or `keyword`. |

### `books/<uuid>.json` and `cards/<uuid>.json`

Kinds `photoBook` and `photoCard`.

| Value key | Type | Meaning |
|---|---|---|
| `version` | integer | 1. |
| `id` | string | The book's or card's ID. |
| `createdAt` | date string | |
| `createdBy` | string | |
| `fields` | object | The design, field by field: `{key: {"value": any JSON, "changedAt": number, "changedBy": string}}`. |
| `photos` | array | Entries. |

- A field's `changedAt` is seconds since 1970 as a number, with a fraction (an ISO date is also read). `value: null`
  means cleared. For the same key the newer `changedAt` wins. At the same moment, the larger `changedBy` wins; then,
  if the values differ, the value that names more photo references; then the value whose JSON text
  is larger (keys sorted, no whitespace, `/` written `\/`, compared as Unicode text). Every Mac so picks the same one.
- A photo inside `fields` is named `entry:<entry id>`, as a value, a list item, an object key, or after the last `.` of
  a field key (`sourceCrop.entry:<id>`).
- Book entries' state keys: `included` (bool), `caption` (string), `group` (a group ID or `none`), `featured` (bool),
  `keptAfterRemoval` (bool), `placement` (object).
- Book field keys include `title`, `layoutRequirement`, `usePhotoCaptions`, `useEventNames`, `includeEventDates`,
  `settings.<name>`, `groupTitle.<group>`, `eventOrder.<…>`, `spread.<spread id>`, `photoGroup.<group>`,
  `sourceCrop.<photo>`, `photoTurn.<photo>`, `cover.<part>` and `cover.turn.<photo>`.
- `layoutRequirement` names the layout a book was made with. Its value is `{"generation": 2}`.
- Card entries' state key: `included` (bool). Card field keys include `title`, `settings`, `panelPhotos.<panel>`,
  `panelTexts.<panel>`, `panelFrames.<panel>`, `panelTextFrames.<panel>`, `sourceCrop.<photo>`,
  `photoTurn.<photo>`, `manualCrop.<photo>` and `caption.<photo>`; panels are `front`, `insideLeft`, `insideRight` and
  `back`.
- `photoTurn.<photo>` is how far the photo is turned in that book or card alone: 1, 2 or 3 quarter turns clockwise from
  upright; absent or null when it isn't turned. `cover.turn.<photo>` (0 to 3) is the book cover's own turn; absent or
  null, the photo is turned there as on the pages.
- A photo's `sourceCrop` is in the upright photo, before the turn. Two crops are in the photo as cropped by that and
  then turned: a reframe (the part a person chose to show in a frame: a card's `manualCrop.<photo>`, and `reframe` in a
  book's spreads, cover and `placement`), and the `crop` of a photo's `frame` in a spread. Each has the turn it was made
  in beside it as `turns`, absent for none. Where that isn't the photo's turn now (on the cover, its turn there),
  readers don't use the crop: a spread's reframe gives way to its frame's `crop`, and any other to a crop of the
  reader's own.
- Fields whose key starts `local.` are a Mac's own notes about the file, and do reach it. Readers should ignore
  them; a copy of a book or card leaves them behind.

## `searches/<uuid>.json`

Kind `savedSearch`.

| Value key | Type | Meaning |
|---|---|---|
| `version` | integer | 1. |
| `name` | string | |
| `nameChangedAt` | date string | |
| `query` | object | `{"chips": [object], "text": string, "people": "all" or "any", "peopleNoOthers"?: true}`. |
| `queryChangedAt` | date string | |
| `createdAt` | date string | |
| `createdBy` | string | |

Each chip has a `type` and an optional display `name`, plus a value by type: `favorites`; `rating` (`"N+"`, `"N"`,
`"unrated"`, `"rejected"`); `keyword`; `photoBox`, `notInPhotoBox`, `photoBook`, `notInPhotoBook`, `category`, `event`,
`person`, `place` (each with `id`); `date` (`undated: true`, a `relative` span, or `from`/`through` bounds of
`{year, month?, day?}`); `media` (`images`, `raw`, `videos`); `orientation`; `metadata`; `cameraKind`; `camera`
(`model`); and Mac-only `subject`, `storage` and `area`. A reader that meets a chip it doesn't know should keep it and
treat the search as read-only.

## `shares/<uuid>.json`

Kind `photoShare`. A photo box, book or card shared as a link. The file holds what opens the link, so anyone who can
read the library's folder can open it. Don't copy it anywhere more people can read. A record with a `mark` doesn't hold
what changes or stops the link: that takes the remote access code of the account that made it, which is never in the
library. An older record with `manage` does: anyone who can read it can also change or stop its link.

| Value key | Type | Meaning |
|---|---|---|
| `version` | integer | 1. |
| `id` | string | The record's ID, the same as the file's name. |
| `createdAt` | date string | |
| `createdBy` | string | Device ID. |
| `fields` | object | As in a [book](#booksuuidjson-and-cardsuuidjson): `{key: {"value", "changedAt", "changedBy"}}`, merged the same way. |
| `photos` | array | Empty. |

| Field key | Type | Meaning |
|---|---|---|
| `box` | string, optional | The ID of the photo box the link shares. The box may have been deleted since. |
| `book` | string, optional | The ID of the [book](#booksuuidjson-and-cardsuuidjson) the link shares, in the same way. |
| `card` | string, optional | The ID of the card the link shares, in the same way. |
| `share` | string | The link's ID at the service: 16 bytes, base64url without padding. With a `mark`, the first 16 bytes of the SHA-256 of `photoflock-share/1 id\|` followed by the text of `mark`; never use a code for a link whose ID isn't its mark's. |
| `secret` | string | The key the photos are encrypted with: 32 random bytes, base64url without padding. It's the part of the link after `#`. |
| `mark` | string, optional | A random key that tells the link's photos apart in its list, and gives the link its ID: 32 random bytes, base64url without padding. It gives no right to the link. Missing only in older links, which have `manage`. |
| `manage` | string, optional | Only in older links, instead of `mark`: a secret that lets whoever has it change or stop the link. Don't write it in a new record, and keep it in one that has it: such a link goes on with it until it ends. |
| `end` | number | When the link stops opening, in seconds since 1970. |
| `originals` | bool | The original files are shared too, beside the smaller copies. |
| `sender` | string, optional | The name shown to whoever opens the link. |
| `cover` | string, optional | Stands for the photo chosen for the top of the page, keyed with the record's `mark` (or `manage`), so it can't be matched to a photo without the record. Without it the page picks one. |
| `captions` | bool, optional | The page shows the photos' captions. Without it, it doesn't. |
| `eventNames` | bool, optional | The page shows the names of the events the photos are from. Without it, it doesn't. |
| `keepUpdated` | bool | The link follows changes to what it shares. |
| `openPhotos` | bool, optional | A book's or card's photos open larger. Without it, they don't. |
| `savePhotos` | bool, optional | Its photos can be saved too. Without it, they can't. |
| `pdf` | bool, optional | It can be saved as a PDF. Without it, it can't. |
| `uploader` | string | Device ID of the Mac that uploads for the link. |
| `published` | object, optional | What the link shows: `{"at": number, "photos": integer, "bytes": integer, "missing": integer, "signature": string}`. `at` is in seconds since 1970, `missing` counts photos that couldn't be read, and `signature` changes when the link would show something else. Missing until the first upload is done. |
| `stopping` | bool, optional | True once a person chose to stop the link. It may still open until a Mac that can manage it (with the account's code, or the record's `manage`) has stopped it. |

Exactly one of `box`, `book` and `card` is there. A reader that finds none of the three should keep the file as it is,
and may still stop the link.

A reader that finds neither `mark` nor `manage`, or a `share` that isn't its mark's, leaves the file as it is and
doesn't list the link.

The file goes to the trash once a person has stopped the link and the service has confirmed that it no longer opens.
Otherwise it goes 30 days after `end`, if the Mac knows what the link shares. One with `stopping` waits for the
service, however long ago it ended.

## Print orders and print files

### `orders/<uuid>.json`

Kind `printOrder`. Written once (the first file written wins), `revision` 1. The only later change is a cancellation:
`revision` 2, `modifiedBy` empty, and `cancelledAt` added.

| Value key | Type | Meaning |
|---|---|---|
| `id` | string | The order ID. |
| `endpoint` | string | The print service's URL. |
| `project` | object | `{"id", "kind": "book" or "card", "title"}`. |
| `orderNumber` | integer | |
| `createdAt` | date string | |
| `statusKey` | string | |
| `product` | object, optional | `{"sku", "catalogRevision", "pages": integer, "fileSpecification"?}`. |
| `files` | array | `{"kind": "cover", "jacket", "interior" or "card", "file": {"sha256", "size": integer, "pathExtension"}}`, in the order cover, jacket, interior, card. |
| `preview` | object, optional | A file, as in `files[].file`. |
| `renderedBy` | string, optional | The app version that rendered it. |
| `reorderOf` | string, optional | The order this one repeats. |
| `cancelledAt` | date string, optional | |

### `books/<id>.print/` and `cards/<id>.print/`

The files an order sends to print: PDFs, and an optional JPEG preview. Each is named `<sha256>.<ext>`: the SHA-256 of
its bytes in lowercase hex, and a lowercase extension. Written once and never replaced; orders of the same design share
files. A reader must check that a file's bytes hash to its name. Which file is which is recorded only in the order.

## Snapshots: `snapshots/<aa>/<name>.pfsnap`

Small JPEG copies of photos that settings point to, so a Mac without the photo can still show it: category examples
and confirmed faces. Binary, written once.

- `<name>` for a category example is the photo's SHA-256 (64 hex). For a face it is
  `<photo sha256>-<16 hex>`, the 16 hex being the first 8 bytes of the SHA-256 of the text `x,y,w,h`: the face box
  normalized to the upright photo, origin top left, each number rounded to 4 decimals and then written with 3
  (`%.3f`).
- `<aa>` is the first two characters of `<name>`.

Layout, big-endian:

| Offset | Size | Content |
|---|---|---|
| 0 | 6 | ASCII `PFSNAP` |
| 6 | 1 | Format, `0x01` |
| 7 | 1 | Kind: `1` example, `2` face, `3` project cover |
| 8 | 4 | UInt32: the photo's upright width in pixels |
| 12 | 4 | UInt32: its upright height |
| 16 | 16 | Faces only: four Float32 (x, y, w, h), the crop within the upright photo, normalized, origin top left |
| 16 or 32 | rest | A JPEG |

An example's JPEG is the upright photo at 1024 pixels on its long edge. A face's is the face box plus half its size
on each side, at 256 pixels.

## Project covers: `project-covers/books/<id>.pfsnap`, `project-covers/cards/<id>.pfsnap`

A rendered preview of a book's or card's front, a cache any Mac may rebuild:

| Offset | Size | Content |
|---|---|---|
| 0 | 8 | ASCII `PFCOVER1` |
| 8 | 64 | ASCII lowercase hex: a revision that changes when the cover changes |
| 72 | rest | A snapshot as above, kind 3, a 600-pixel JPEG |

## Designs: `designs/<template>-<suffix>/`

A copy of a downloaded card design pack, kept so other Macs can open cards that use it. The folder holds the pack's
`template.json` and an `assets/` folder. `<template>` is the design's ID with characters other than letters, digits,
`-` and `_` replaced by `_`; `<suffix>` is the pack's SHA-256, or `r<revision>` without one. `designs/.staging-<UUID>/`
folders appear while one is copied. The pack's own format isn't covered here.
