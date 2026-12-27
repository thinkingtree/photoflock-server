# Folder layout

Everything lives in one folder named `.photoflock` at the top of the library's folder. The photos themselves are never
inside it. Paths below are relative to `.photoflock/`.

## The tree

```
.photoflock/
  library.json                      the library's ID                                  envelope, kind library
  collection.json                   library-wide settings (time zone, date fallback)   envelope, kind collection
  templates.json                    folder templates                                   envelope, kind templates
  lease.json                        restructuring lease, only while one runs           envelope, kind lease
  devices/<device-id>.json          one per device                                     envelope, kind device
  categories/<uuid>.json            one per category                                   envelope, kind category
  places/<uuid>.json                one per saved place                                envelope, kind place
  people/<uuid>.json                one per person                                     envelope, kind person
  faces/<person-uuid>.json          named-face decisions for one person                envelope, kind faces
  metadata/<00..3f>.json            ratings, captions, keywords, favorites (64 shards) envelope, kind photoMetadata
  boxes/<uuid>.json                 photo boxes                                        envelope, kind photoBox
  searches/<uuid>.json              saved searches                                     envelope, kind savedSearch
  shares/<uuid>.json                links to shared boxes, books and cards             envelope, kind photoShare
  books/<uuid>.json                 photo books                                        envelope, kind photoBook
  books/<uuid>.print/<sha256>.<ext> a book's print files (PDF, JPEG)
  cards/<uuid>.json                 photo cards                                        envelope, kind photoCard
  cards/<uuid>.print/<sha256>.<ext> a card's print files
  orders/<uuid>.json                print orders                                       envelope, kind printOrder
  snapshots/<aa>/<name>.pfsnap      small JPEG copies of example photos and faces      binary
  project-covers/books/<id>.pfsnap  rendered cover previews (a cache)                  binary
  project-covers/cards/<id>.pfsnap
  designs/<template>-<suffix>/      downloaded card designs, pinned for other Macs
  activity/<yyyy-mm>/<device>-<uuid>.json  hints of what a Mac changed                 envelope, kind activity
  batches/<device-id>.json          a Mac's sorting batch claims                       envelope, kind batches
  helpers/<helper-id>/connect.json  a helper's enrolment key                           envelope, kind helper-connect
  edits/<device-id>.json            the changes made on one phone                     envelope, kind photoEdits
  edit-outcomes/<device-id>.json    what one Mac did with phones' changes              envelope, kind photoEditOutcomes
  facts/<device-id>/                one device's published facts (manifested)
    manifest.json
    NNNNNN.pack                     scan result packs (SQLite)
    digests/<list-id>/NN-<hash16>.digests   digest list shards
  index/settings-lease.json         settings lease, only while a Mac saves settings   envelope, kind lease
  index/<id>/                       a Mac's browse index of a root (manifested)
    manifest.json
    lease.json
    rows/<month>-<hash16>.rows
    prints/<month>-<hash16>.prints
  index/<id>.base/                  a base layer for the same root (manifested)
    manifest.json
    lease.json
    rows/<month>-<hash16>.rows
  index/folder-<hash16>.base/       a base layer for another folder of the cloud account
  trash/                            deleted settings, records and files, kept 180 days
  .tmp-*                            temporary files mid-write (hidden)
```

`<id>` in `index/` is an Archive ID or the library ID. `<month>` is `yyyy-mm` or `undated`. `<hash16>` is the first 16
lowercase hex digits of the SHA-256 of the file's own bytes. Each is described on its own page.

## Who writes each part

| Path | Written by | Read by |
|---|---|---|
| `library.json`, `collection.json`, `templates.json` | Macs | every device |
| `devices/<id>.json` | that device only | every device |
| `categories/`, `places/`, `people/`, `faces/`, `metadata/`, `boxes/`, `searches/`, `books/`, `cards/` | Macs | Macs, and the phone for some |
| `shares/` | Macs | Macs |
| `orders/`, `*.print/`, `snapshots/`, `project-covers/`, `designs/` | Macs | Macs |
| `activity/`, `batches/`, `lease.json` | Macs | Macs |
| `helpers/<id>/` | that helper only | Macs, phones |
| `edits/<id>.json` | a helper, for that phone only | Macs, phones |
| `edit-outcomes/<id>.json` | that Mac only | Macs, phones |
| `facts/<id>/` | that device only | Macs |
| `index/settings-lease.json` | Macs, one at a time | Macs |
| `index/<id>/` | one Mac at a time, under its lease | phones |
| `index/<id>.base/`, `index/folder-*.base/` | helpers, one at a time, under the lease | phones |
| `trash/` | Macs | Macs |

A device writes only its own device file, `facts/` folder and `helpers/` folder, with two exceptions on the Mac: a
person removing another Mac from the library trashes that Mac's device file and deletes its `facts/` folder (and its
batch claims, if it is inactive), and a Mac deletes `facts/` folders that have no device file and haven't been
written for 90 days. See [devices](devices.md#removing-a-mac). A helper never writes a Mac's index (`index/<id>/`).
A tool of your own should write only files that are yours, and leave the rest as they are.

The Mac writes to `.photoflock` only while its **Library Data** setting is on (the default). With it off, the Mac
leaves `.photoflock` untouched and keeps its snapshots, print files and print orders in its own storage, in the same layout.

## Kinds of file

There are four kinds of file, each with its own rules:

- **Settings files** (`*.json` at the top level or one folder down): an [envelope](envelopes.md) around a JSON value.
  Several devices may rewrite the same file. They merge field by field, and Macs take turns writing
  most of them, under the [settings lease](writing.md#the-settings-lease).
- **Manifested folders** (`facts/<id>/`, `index/<id>/`, `index/<id>.base/`): one writer each. A `manifest.json`
  lists every file the folder holds, with its size and SHA-256, and is saved after them. Readers read only what a
  manifest lists. See [writing](writing.md).
- **Write-once content files** (`*.print/`, `snapshots/`, `project-covers/`): binary files named by their content
  or their subject, written once.
- **Leases** (`lease.json`, `index/settings-lease.json`): a short-lived claim that one device is writing. See [writing](writing.md#writer-leases).

## Names a reader skips

- Any name starting with `.` is hidden: `.tmp-*` temporary files, `.DS_Store`, a sync client's own files. Skip them.
- A file in a manifested folder that its manifest doesn't list isn't there yet, or is on its way out. Skip it.
- A sync client's conflicted copy (`collection (Sam's conflicted copy).json`, `collection 2.json`) is not the file.
  The Mac app merges it into the file and moves it to the trash. See [envelopes](envelopes.md#conflicted-copies).
- Folders and files not described here: a newer version may add them. Skip them, and a tool should never delete
  them.

## Settings listing

When the Mac app reads settings it lists `.photoflock` and its direct subfolders only (one level down), reads only
regular `*.json` files, skips hidden names and symbolic links, and never lists these folders as settings: `trash`,
`snapshots`, `orders`, `project-covers`, `batches`, `edits`, `edit-outcomes`, `card-covers` (retired, no longer written), `facts`, `index`,
`helpers`, and any folder whose name ends in `.print`. `activity/` and `lease.json` are not settings either.

A file's kind comes from its path: `library.json`, `collection.json` and `templates.json` at the top level, and the
first folder name for the rest (`categories` is kind `category`, `places` is `place`, `people` is `person`, `faces` is
`faces`, `devices` is `device`). Every envelope also names its `kind`.
