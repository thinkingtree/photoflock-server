# Library, collection and devices

## IDs

| ID | Form | Made by |
|---|---|---|
| Library ID | A UUID, 8-4-4-4-12 hex digits. The Mac app makes it in **upper case**. | The first Mac to share the library. |
| Archive ID | A UUID. The Mac app makes it in **lower case**. | The first Mac to record the Archive; other Macs adopt it. |
| Mac device ID | 32 lowercase hex digits. Derived on the Mac, stable across reinstalls; separate per macOS user. Treat it as opaque. | The Mac. |
| Helper device ID | A lowercase UUID. | The helper, once, kept in its own data. |
| Category, place, person, rule IDs | UUIDs. The Mac app writes them in upper case. | Macs. |
| Box, search, book, card, metadata entry IDs | Lowercase UUIDs. | Macs. |
| Print order IDs | Opaque text. | The print service: taken from the ticket it issues for the order. |

Rules for readers:

- An ID that names a folder (an Archive ID or library ID, in `facts/<device>/digests/<id>/` and `index/<id>/`) must be
  a UUID, in either case, and is used **exactly as recorded**: case matters in folder names, so never change its case.
- A device ID is any non-empty text that doesn't contain `/` or NUL and doesn't start with `.`. Don't assume a form.
- IDs are compared as text.

## `library.json`

An envelope of kind `library`. It is what makes a `.photoflock` folder a library.

| Value key | Type | Meaning |
|---|---|---|
| `libraryID` | string, UUID | The library's ID. Names the library's browse index (`index/<libraryID>/`) and its digest lists. |
| `archiveSamples` | array of strings, optional | Up to 5 names of non-hidden top-level folders (directories only) of the Archive of the Mac that wrote it, sorted. Written when the key is missing or empty, never refreshed otherwise; `[]` when that Mac has no Archive. A Mac whose Archive holds none of the names, in a file another Mac wrote, warns that it may be a different Archive. |

The Mac writes the ID the file names (or, for a new file, the one it made) as the envelope's `id`, but older files
may carry another one there (and a hand-made file may leave it empty). Always take the ID from `value.libraryID`. A reader must refuse a `libraryID` that
isn't a UUID.

**How devices agree on the library ID.** The first Mac to share a library writes `library.json` with a new ID. Every
device that joins later takes the ID from the file, and a writer never changes the ID once the file names one. The file
at its proper name is the library's ID for every device; conflicted copies of it are never read. A Mac that joined an
existing library and finds the file naming another ID by the time it publishes refuses to finish ("This folder
contains a different shared library"). If two Macs create the library at the same moment, the sync client keeps one
file, and the Mac whose file lost finishes its join anyway. After joining, a Mac checks the file on every pass; when
it names another ID, the Mac takes that ID and deletes the library browse indexes it wrote under any other ID. Its
digest list under the old ID is retired by its next publication that can list every root it describes.

## `collection.json`

An envelope of kind `collection`, with an empty `id`. Library-wide settings.

| Value key | Type | Meaning |
|---|---|---|
| `calendarTimeZone` | string, optional | An IANA time zone name (`America/Los_Angeles`). A capture date with no time zone of its own is read in it, and dates shown by the calendar use it. Readers ignore a zone they don't know. The Mac app always writes it. |
| `undatedDateFallback` | string, optional | How a photo without a camera date is dated: `none`, `filename` (the default) or `filenameThenFileTimestamps`. Readers ignore other values. See [encodings](encodings.md#the-date-fallback). |
| `companionFolders` | array, optional | Names of folders that hold other versions of an event's photos (`Edits`, `RAW`, `Originals`…). Each item is `{"name": string, "showInLibrary": bool, "addedManually"?: bool, "match"?: "name" or "word", "matchCase"?: bool}`. `match` is how the name is found in a folder's name: the whole name (`name`, the default) or a whole word or phrase of it (`word`). `matchCase` true makes case count (default false). Readers skip an item they can't read (a `match` they don't know, a missing key), not the list. Names compare trimmed, in NFC, and case-insensitive unless `matchCase`. When the key is missing or isn't a list, the apps use their defaults: `Edits`, `Edited`, `RAW`, `Originals`, `Exports`, `Export`, `JPG`, `JPEG`, `Selects`, each matched by its whole name and shown in the library. |

## Device files: `devices/<device-id>.json`

An envelope of kind `device`, `id` and `modifiedBy` the device ID. Only that device writes it. The one exception is
removal: a person can remove another Mac from the library on any Mac, which moves that Mac's device file to the trash
(see [removing a Mac](#removing-a-mac)).

| Value key | Type | Meaning |
|---|---|---|
| `name` | string | The device's name, for people. |
| `seenAt` | date string | When the device last said it uses the library. |
| `folders` | object, optional | Where this Mac's folders are, by role. Macs only. |
| `additionalInboxes` | array, optional | Folders this Mac sorts besides its sorting inbox. See [`additionalInboxes`](#additionalinboxes). Macs only. |
| `archiveIDs` | object, optional | The Archive ID this Mac uses. Macs only. |
| `phoneEdits` | object, optional | What this Mac carries out of the [changes made on phones](phone-edits.md) beyond those to the library's and the Archive's photos: `{"inbox": true}` for photos in its Inbox. Without it, or without the key, a phone offers none there. Macs only. |
| `helper` | object, optional | Present only in a helper's file, and marks it as a helper. |

Readers must ignore value keys they don't know, and a device file whose envelope `id` isn't its file name.

### Activity

- A Mac rewrites `seenAt` when it is missing, at least 24 hours old, or in the future, and whenever `name`,
  `folders`, `additionalInboxes` or `archiveIDs` change.
- A helper rewrites its file when its `name`, `helper.kind`, `helper.version` or `helper.connection` differ from
  what it would write, or when 24 hours have passed since it was last seen (the later of `seenAt` and `modifiedAt`),
  or when the envelope's `modifiedAt` is in the future. A missing `seenAt` alone, or a `seenAt` alone in the future,
  doesn't make it rewrite (`flock_store::devices::record_self`).
- When a device was last seen is the later of `seenAt` and the envelope's `modifiedAt`. An older file without
  `seenAt` goes by `modifiedAt`.
- A device not seen for **90 days** is inactive. An inactive device's Archive ID isn't adopted and its facts aren't
  read. Other rules still count every file in `devices/`, active or not: the
  [missing-photo rule](settings.md#photo-records) waits for every device with a file there, helpers excepted.
- A Mac always counts itself active.

### `folders`

An object keyed by the folder's role: `archive`, `unsorted` (the sorting inbox) or `documents`. The Mac app writes
`archive` for any kind of folder, and `unsorted` and `documents` only when they are on a network share or in a cloud
folder, where another Mac could find them. The library itself (role `organized`) is never written: it is the folder
that holds `.photoflock`.

Each value describes where the folder is:

| Key | Type | Meaning |
|---|---|---|
| `kind` | string | `network` (an SMB share), `cloud` (a synced cloud folder), `external` (a removable disk) or `local`. |
| `path` | string | The folder's path inside the share, volume or cloud folder, `/` between names; `""` at its top. |
| `server` | string, network only | The share's URL with any user name, password, query and fragment removed: `smb://nas.local/Photos`. |
| `volumeName` | string, network and external | The mounted volume's name. |
| `provider` | string, cloud only | The cloud service's name: `Dropbox`, `OneDrive`, `iCloud Drive`, `Google Drive`, `Synology Drive`. |
| `samples` | array, optional | Up to 5 files inside the folder, so another device can tell whether a folder it sees is the same. |

A helper reads `unsorted` to find the Inboxes it serves: a `cloud` one in the account it reads the library from, once
the person who runs the helper allowed that folder (a device file alone never makes a helper read one), or one whose
samples match a folder it was told is an Inbox. There can be as many as there are Macs, and no reader should take one for
the only one.

A `local` folder is written as `{"kind": "local", "path": ""}`, with samples like any other: no other Mac can reach it,
but a helper running on a Mac (`helper.kind` `mac`) finds the Archive it serves by them: usually that Mac's own server,
though another Mac's helper holding a copy whose samples match takes it too, and serves the same photos. A helper
of another kind never takes a `local` folder as its Archive, even when the samples match a copy it holds. Files written before
helpers ran on Macs have no samples for a `local` folder.

Each sample is `{"path": string, "size": integer, "sha256"?: string}`: a path relative to the folder, the file's size
in bytes, and its SHA-256 in lowercase hex when the Mac knew it. The Mac picks up to 5 top-level entries spread
evenly through the folder's listing, and follows each down (at most 6 levels, the first 50 names of each) to its
first regular file that isn't empty. Hidden names are skipped at every level, and names are sorted in the natural
order the Mac's Finder uses (`IMG_2` before `IMG_10`, case-insensitive). Nobody reads a file just to hash it for a
sample.

**Matching samples.** A folder is the one described when most of the samples match: strictly more than half
(`matching * 2 > total`). A folder with no samples matches any folder. A sample matches when a file at its path has its
size and, where both sides know it, its SHA-256. A cloud placeholder that hasn't downloaded (size 0) matches by name.
`flock_format::library::enough_match` is the rule in Rust.

### `additionalInboxes`

The folders a Mac sorts photos from besides its sorting inbox (`folders.unsorted`), so two Macs don't sort the same one.
Only folders on a network share or in a cloud folder are listed, where another Mac could find them; the key is left out
when there are none. Each item has the keys of a [`folders`](#folders) value, and:

| Key | Type | Meaning |
|---|---|---|
| `id` | string | A lowercase UUID the Mac gave the folder. |
| `addedAt` | date string | When the Mac started sorting it as an additional folder. |

One Mac at a time sorts such a folder. A Mac leaves one of its own additional folders alone, sorting none of its photos,
while an active Mac's file records the same folder:

- as its `folders.unsorted`, whenever it was chosen, or
- in its `additionalInboxes` with an earlier `addedAt`, or the same `addedAt` and a lower device ID.

Two items are the same folder when both are on the same share at the same `path`. For any other pair, including cloud
folders, which two accounts can name alike, this Mac must find the other's folder at its own and most of its `samples` must
match. Once a Mac has given way for a folder, the same place is enough, since sorting takes the samples away. Two empty
folders at the same `path` with the same `provider` may be one or two people's own: a Mac doesn't add such a folder, but
doesn't give way for one it already sorts.

A Mac takes new samples of its sorting inbox and its additional folders when the recorded ones no longer match.

These photos aren't in the library until they are sorted. A reader that shows the library, a phone or a helper, doesn't
show, serve or count them, and readers that don't know the key need nothing: the folder isn't one of `folders`.

### `archiveIDs`

```json
"archiveIDs" : {
  "archive" : {
    "id" : "0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c",
    "since" : "2026-01-01T00:00:00Z"
  }
}
```

`id` is the Archive ID; `since` is when that ID was made. A Mac writes it only when it has an Archive and a
`folders.archive` description.

**How Macs agree on an Archive ID.** Each Mac gathers the candidates:

1. its own recorded ID, if it was recorded for the same place;
2. the ID of every other **active** Mac whose `folders.archive` description leads to this Mac's Archive folder.

For step 2 the samples alone aren't enough. The Mac first locates the described folder by place: on a network share by
its `server` (same host and share, case-insensitive) or `volumeName`, on an external drive by `volumeName` among the
mounted volumes other than the startup disk, in a cloud folder by its `provider`, then by `path` inside it. The folder found must be this Mac's own Archive folder, and its samples must then match. A `local`
folder never matches another Mac's.

The candidate with the lowest `(since, device ID, Archive ID)`, compared in that order, wins: the oldest ID, then the
lowest device ID. A Mac that adopts an ID keeps its maker's `since`. With no candidate, the Mac makes a new
lowercase UUID with `since` now. IDs that aren't UUIDs are ignored. `flock_format::library::agreed_archive` is the
same rule.

A helper never records `folders` or `archiveIDs`, so it never leads: it reads the Macs' device files, finds an Archive
whose samples its own folder holds, and publishes under the ID the Macs agreed on.

### A Mac's device file

```json
{
  "format" : 2,
  "id" : "0123456789abcdef0123456789abcdef",
  "kind" : "device",
  "modifiedAt" : "2026-12-13T23:56:32Z",
  "modifiedBy" : "0123456789abcdef0123456789abcdef",
  "revision" : 4,
  "value" : {
    "archiveIDs" : {
      "archive" : {
        "id" : "0b6f3f1e-8f5c-4b8e-9a51-0e3c3d2a1b7c",
        "since" : "2026-01-01T00:00:00Z"
      }
    },
    "folders" : {
      "archive" : {
        "kind" : "network",
        "path" : "Archive",
        "samples" : [
          {
            "path" : "Camera/gps.jpg",
            "sha256" : "b778edac2246bdf9695a57bf0bf0f24b9aa36c6d78ae100951b989ad6c82b039",
            "size" : 1040
          }
        ],
        "server" : "smb://nas.local/photo",
        "volumeName" : "photo"
      }
    },
    "name" : "Studio Mac",
    "seenAt" : "2026-12-13T23:56:32Z"
  }
}
```

### A helper's device file

```json
"value" : {
  "helper" : {
    "connection" : {
      "addresses" : ["192.168.1.20:8788", "[fd00::2]:8788"],
      "bonjour" : "My NAS",
      "fingerprint" : "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      "protocol" : 1,
      "protocols" : [1],
      "remote" : {
        "alpn" : "photoflock/http/1",
        "endpoint" : "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6",
        "relays" : ["https://relay.example/"]
      }
    },
    "kind" : "nas",
    "version" : "0.6.1"
  },
  "name" : "My NAS",
  "seenAt" : "2026-12-13T23:56:32Z"
}
```

| `helper` key | Type | Meaning |
|---|---|---|
| `kind` | string | What the helper runs on: `nas` (a NAS, in a container), `mac` (a Mac) or `windows` (a Windows PC). Readers take a kind they don't know as any helper; more kinds may follow. |
| `version` | string | The helper's version. |
| `connection` | object, optional | How devices reach the helper's API. Never holds a secret. |

| `connection` key | Type | Meaning |
|---|---|---|
| `addresses` | array of strings | `host:port`, IPv6 in brackets, most likely first. |
| `bonjour` | string, optional | The helper's instance name for the `_photoflock._tcp` service. |
| `fingerprint` | string | SHA-256 of the helper's TLS certificate (DER), lowercase hex. |
| `protocol` | integer | The oldest app/helper protocol version the helper speaks, for readers that know only one. |
| `protocols` | array of integers, optional | Every protocol version the helper speaks, oldest first; currently `[1]`. Missing means `[protocol]`. |
| `remote` | object, optional | Remote access: `alpn` (`photoflock/http/1`), `endpoint` (the iroh endpoint ID, 64 lowercase hex: an Ed25519 public key), `relays` (relay URLs). |

The golden `conformance/protocol/connection.json` and `connection-remote.json` pin the `connection` object. A helper
isn't counted as a Mac. The helper keeps value keys and envelope keys it doesn't know when it rewrites its file, and
refuses to write over a device file at its ID that has no `helper` key. The design is in
[connecting the apps](../connecting-apps.md).

### Removing a Mac

A device changes only its own files, with two exceptions on the Mac:

- **Removing a Mac.** A person can remove another Mac from the library on any Mac. That Mac's device file moves to
  the trash, its `facts/<id>/` folder is deleted, and, if it is inactive, its `batches/<id>.json` is deleted too. If
  the removed Mac uses the library again, it writes its device file again.
- **Abandoned facts.** A Mac deletes any `facts/<id>/` folder that has no device file (other than its own) and whose
  manifest was last written 90 days ago or more.

## A helper's connection files: `helpers/<helper-id>/connect.json`

An envelope of kind `helper-connect`, `id` and `modifiedBy` the helper's ID. Present only while the helper's automatic
connection is on.

| Value key | Type | Meaning |
|---|---|---|
| `createdAt` | date string | When the key was made. |
| `keyID` | string | Names the key. |
| `protocol` | integer | 1. |
| `secret` | string | 32 random bytes, lowercase hex. Proves a device can read the library when it enrols. |

The secret is the library's: anyone who can read `.photoflock` can read it. A tool must never copy it anywhere else.
`conformance/protocol/connect.json` is an example.

## Activity records: `activity/<yyyy-mm>/<device-id>-<UUID>.json`

Hints of what a Mac changed in the library's folders, for other Macs to rescan. An envelope of kind `activity`, `id`
the upper-case UUID in the name, `revision` 1, never rewritten. The month folder is the record's month in UTC.

| Value key | Type | Meaning |
|---|---|---|
| `operation` | string | `applied`, `undone`, `tidied`, `renamed` or `archived`. |
| `date` | date string | When. |
| `folders` | array | `{"root": "library" or "archive", "path": string, "added": integer, "removed": integer}`, sorted by root then path. |

Records are kept 90 days by `date`. A record that can't be read is taken as dated at the end of its month folder's
month, and the same 90 days apply. Empty month folders are removed.

## Batch claims: `batches/<device-id>.json`

Which photos in the shared sorting inbox (`unsorted`) a Mac is working on, so two Macs don't sort the same photos. An
envelope of kind `batches`, `id` the Mac's ID. The Mac rebuilds it on every pass.

| Value key | Type | Meaning |
|---|---|---|
| `claims` | array | `{"batch": string, "name": string, "openedAt": date, "lastActivityAt": date, "applying": bool, "photos": [photo reference]}`. Photo references use the root `unsorted`. |
| `takeovers` | array | `{"from": device ID, "batch": string, "photos": [photo reference], "takenAt": date}`: claims this Mac took from another. |

Rules: another Mac's claims count only while its device file exists and its `folders.unsorted` matches this Mac's
inbox. A takeover voids a claim when `takenAt` is at or after its `openedAt`. Between two claims of the same photo, the
earlier `openedAt` wins, then the lower device ID. A claim marked `applying` whose `lastActivityAt` is under 60 seconds
old can't be taken over. Claims never expire on their own.

Photo references are described in [settings](settings.md#photo-references).
