# Library, collection and devices

## IDs

| ID | Form | Made by |
|---|---|---|
| Library ID | A UUID, 8-4-4-4-12 hex digits. The Mac app makes it in **upper case**. | The first Mac to share the library. |
| Archive ID | A UUID. The Mac app makes it in **lower case**. | The first Mac to record the Archive; other Macs adopt it. |
| Mac device ID | 32 lowercase hex digits. Derived on the Mac, stable across reinstalls; separate per macOS user. Treat it as opaque. | The Mac. |
| Helper device ID | A lowercase UUID. | The helper, once, kept in its own data. |
| Category, place, person, rule IDs | UUIDs. The Mac app writes them in upper case. | Macs. |
| Box, search, book, card, order, metadata entry IDs | Lowercase UUIDs. | Macs. |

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
| `archiveSamples` | array of strings, optional | Up to 5 names of top-level folders of the Archive the first Mac used, sorted. Written once, when missing. A Mac whose Archive holds none of them warns that it may be a different Archive. |

The envelope's `id` is the library ID too, but some writers leave it empty: take the ID from `value.libraryID`. A
reader must refuse a `libraryID` that isn't a UUID.

**How devices agree on the library ID.** The first Mac to share a library writes `library.json` with a new ID. Every
device that joins later takes the ID from the file. A Mac that finds a different ID than it expected refuses to join
("This folder contains a different shared library"). There is no further agreement rule: if two Macs create the
library at the same moment, the file a sync client keeps at the proper name decides. Not verified: what a Mac does
when the ID in the file changes after it joined; the Mac app doesn't appear to reconcile it.

## `collection.json`

An envelope of kind `collection`, with an empty `id`. Library-wide settings.

| Value key | Type | Meaning |
|---|---|---|
| `calendarTimeZone` | string, optional | An IANA time zone name (`America/Los_Angeles`). A capture date with no time zone of its own is read in it, and dates shown by the calendar use it. Readers ignore a zone they don't know. The Mac app always writes it. |
| `undatedDateFallback` | string, optional | How a photo without a camera date is dated: `none`, `filename` (the default) or `filenameThenFileTimestamps`. Readers ignore other values. See [encodings](encodings.md#the-date-fallback). |
| `companionFolders` | array, optional | Names of folders that hold other versions of an event's photos (`Edits`, `RAW`, `Originals`…). Each item is `{"name": string, "showInLibrary": bool, "addedManually"?: bool}`. Names compare trimmed, NFC and case-insensitive. |

`favoriteThreshold` and `ignoredCategories` are retired keys. Older files may hold them; the Mac app drops them when it
next writes the file.

## Device files: `devices/<device-id>.json`

An envelope of kind `device`, `id` and `modifiedBy` the device ID. Only that device writes it. Removing an inactive Mac
moves its file to the trash.

| Value key | Type | Meaning |
|---|---|---|
| `name` | string | The device's name, for people. |
| `seenAt` | date string | When the device last said it uses the library. |
| `folders` | object, optional | Where this Mac's folders are, by role. Macs only. |
| `archiveIDs` | object, optional | The Archive ID this Mac uses. Macs only. |
| `helper` | object, optional | Present only in a helper's file, and marks it as a helper. |

Readers must ignore value keys they don't know, and a device file whose envelope `id` isn't its file name.

### Activity

- A device rewrites `seenAt` when it is missing, at least 24 hours old, or in the future, and whenever `name`,
  `folders` or `archiveIDs` change. A helper does the same, and also when its version or connection changes.
- When a device was last seen is the later of `seenAt` and the envelope's `modifiedAt`. An older file without
  `seenAt` goes by `modifiedAt`.
- A device not seen for **90 days** is inactive. Inactive devices don't count: their Archive IDs aren't adopted, their
  facts aren't read, and a Mac can remove them.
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

A `local` folder is written as `{"kind": "local", "path": ""}` with no samples: no other device can reach it.

Each sample is `{"path": string, "size": integer, "sha256"?: string}`: a path relative to the folder, the file's size
in bytes, and its SHA-256 in lowercase hex when the Mac knew it. The Mac picks up to 5 top-level entries spread
evenly through the folder's sorted listing, and follows each down (at most 6 levels, the first 50 names of each) to its
first regular file. Nobody reads a file just to hash it for a sample.

**Matching samples.** A folder is the one described when most of the samples match: strictly more than half
(`matching * 2 > total`). A folder with no samples matches any folder. A sample matches when a file at its path has its
size and, where both sides know it, its SHA-256. A cloud placeholder that hasn't downloaded (size 0) matches by name.
`flock_format::library::enough_match` is the rule in Rust.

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
2. the ID of every other **active** Mac whose `folders.archive` samples match this Mac's Archive folder.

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
| `kind` | string | `nas`. |
| `version` | string | The helper's version. |
| `connection` | object, optional | How devices reach the helper's API. Never holds a secret. |

| `connection` key | Type | Meaning |
|---|---|---|
| `addresses` | array of strings | `host:port`, IPv6 in brackets, most likely first. |
| `bonjour` | string, optional | The helper's instance name for the `_photoflock._tcp` service. |
| `fingerprint` | string | SHA-256 of the helper's TLS certificate (DER), lowercase hex. |
| `protocol` | integer | The app/helper protocol version, currently 1. |
| `remote` | object, optional | Remote access: `alpn` (`photoflock/http/1`), `endpoint` (the iroh endpoint ID, 64 lowercase hex: an Ed25519 public key), `relays` (relay URLs). |

The golden `conformance/protocol/connection.json` and `connection-remote.json` pin the `connection` object. A helper
isn't counted as a Mac. The helper keeps value keys and envelope keys it doesn't know when it rewrites its file, and
refuses to write over a device file at its ID that has no `helper` key. The design is in
[connecting the apps](../connecting-apps.md).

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

Records are kept 90 days by `date` (an unreadable one, until its month ends), and empty month folders are removed.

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
