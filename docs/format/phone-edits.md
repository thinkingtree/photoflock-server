# Changes made on phones

A phone never writes the library's records or photos. It keeps one list of the changes its person made, and a NAS helper
files that list for it. Macs carry the changes out and each says, in a file of its own, what became of them. No two devices
write the same file, so nothing here is merged and no lease is needed.

- A **favorite or rating** becomes an ordinary [photo record](settings.md#photo-records) at once, on every Mac that reads it: its
  entry's `changedAt` is the change's, `changedBy` the phone's device ID, and the `id` of a new entry the change's `id`. The newest `changedAt` wins, as
  between Macs.
- A **turn or a mark for Trash** waits on the Mac until a person there applies it. It is only for a photo in the library's
  folder or in the Inbox, not in an Archive, and only for a file with exactly the `sha256` the change names.

Both files are [envelopes](envelopes.md). Like device files, their value's `version` never locks anything: each is written for
only one device.

## `edits/<device-id>.json`

Envelope kind `photoEdits`. The file name and the envelope's `id` are the phone's device ID (1–64 ASCII letters, digits and
hyphens). One phone's whole list, replaced each time. A PhotoFlock server writes it for the phone, and is its `modifiedBy`.

```json
{
  "format": 2,
  "id": "3F2A9C1E-5B7D-4E11-8C6A-0D9B7E54A210",
  "kind": "photoEdits",
  "modifiedAt": "2026-12-26T21:40:00Z",
  "modifiedBy": "helper-7c1e",
  "revision": 12,
  "value": {
    "changes": [
      {
        "changedAt": "2026-12-26T21:39:12Z",
        "id": "0b0f6f0e-6f0a-4a53-9a55-0f8c8f3f2b11",
        "path": "2026/Lake Days/IMG_0412.HEIC",
        "quarterTurns": 1,
        "root": "library",
        "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
      },
      {
        "changedAt": "2026-12-26T21:38:40Z",
        "favorite": true,
        "id": "5a4c2c53-9a0f-4a0e-b9c7-7f2a0c1d9e42",
        "path": "2026/Lake Days/IMG_0409.HEIC",
        "replaced": false,
        "root": "library"
      }
    ],
    "name": "Kitchen phone",
    "version": 1
  }
}
```

| Key in `value` | Meaning |
|---|---|
| `version` | 1. |
| `name` | What to call the phone, at most 80 Unicode code points. A reader drops control and text-direction characters. |
| `changes` | At most 5,000. The whole file is at most 4 MiB (4,194,304 bytes). A reader reads nothing of a longer list or file. |

| Key in a change | Meaning |
|---|---|
| `id` | A lowercase UUID, made with the change. Setting the same thing on the same photo again is a new change with a new ID, which replaces the old one in the list. An ID is never used again. |
| `root`, `path` | The photo's main file: `library` or `archive` (for a photo in the Inbox, see [below](#photos-in-the-inbox)), and its path in that root, `/` between folders, with no empty, `.` or `..` part, at most 4,096 bytes of UTF-8. Spelled exactly as the browse index has it, Unicode form included. |
| `sha256` | The content the phone showed, lowercase hex. Required for `quarterTurns` and `trash`; for the others it helps find a photo that moved. |
| one of `favorite`, `rating`, `quarterTurns`, `trash` | What the change sets: `true` or `false`; 0 (none) to 5; clockwise quarter turns 1 to 3 of the file as it is; `true`. A turn can't name a RAW file, whose turns are kept in a sidecar: its own content doesn't say whether it was turned. A Mac refuses it. |
| `replaced` | Optional, for `favorite` and `rating`: what the phone showed before. For putting it back. |
| `changedAt` | When the person made it, also when it is sent later: UTC, whole seconds, ending in `Z`, as every date in these files. A reader accepts a fraction and drops it. |

Rules:

- A list has at most one change of each kind for a photo.
- **A key without a value is left out**, never written as `null`. A reader takes `null` as left out.
- **A new change is dated later than the one it replaces**, by at least a second, and later than the value the phone showed, when it
  knows that value's date.
- **Clocks.** When a server first files a change dated later than its own clock, it sets `changedAt` to its own time, and never changes it
  again. As a backstop a reader takes the file's `modifiedAt` when that is earlier than `changedAt`.
- **Order.** A server files a list only if it is newer than the one it has from that device, so one sent earlier and delayed brings nothing
  back: with PhotoFlock's server, the phone says which `revision` its list was made from ([Changes made on a
  device](../connecting-apps.md#changes-made-on-a-device)). `revision` counts the lists it filed.
- **Withdrawing.** A change that is no longer in a list that was read is withdrawn. A file that is missing, damaged, too long, still
  downloading or of a newer version withdraws nothing. An entry whose `id` can be read counts as listed even when the rest of it can't.
  Leaving out a favorite or rating doesn't undo it: undoing one is a new change with the earlier value.
- **How long a phone lists a change.** Until it is withdrawn, or settled: `applied` and `removed` for 8 days after that, since a Mac can undo
  an Apply for 7 days, or put a removed change back, and the change then waits again; `refused` for 8 days, so that another Mac that is
  asleep can still do it; `taken` until the phone has shown the result. A phone whose list is
  full leaves out what is settled first, oldest first, and otherwise tells its person that it can't take more changes. A server refuses a
  list that is too long.
- **Retiring a list.** To withdraw everything a removed device still asks for, the server writes its list with no `changes`, and may delete the
  file 30 days later. A phone installed again has a new device ID, and its old list is retired when the old device is removed.
- **Device IDs** are compared exactly, and no two in a library may differ only in letter case, since a disk may not tell them apart.
- **New kinds of change** (a caption, a keyword) are new keys. A reader skips a change with none of the keys it knows, and must not
  read one with two of them. So a new kind never adds its key beside an old one. Unknown keys are ignored.
- **A newer `version`** means the file isn't read. It locks nothing: only that phone's server writes it.

### Photos in the Inbox

The Inbox is the folder of new photos a Mac sorts into the library ([`folders.unsorted`](devices.md#folders)). Macs can have
different ones. A change to a photo in one that's in a cloud account has everything about the change under one key, `inbox`:

```json
{
  "changedAt": "2026-12-26T21:41:03Z",
  "id": "c2b4a7de-0d0e-4a86-8a3e-5b1f0f6f7a10",
  "inbox": { "favorite": true, "path": "Camera Uploads", "provider": "Dropbox", "replaced": false, "size": 2481193 },
  "path": "2026-12-26 09.14.02.heic",
  "root": "library",
  "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
}
```

| Key in `inbox` | Meaning |
|---|---|
| `provider`, `path` | The Inbox, as the Mac's device file records it (`folders.unsorted`, of kind `cloud`). Compared without regard to letter case. The change's own `path` is within it. |
| `size` | The size in bytes of the file the phone showed. |
| one of `favorite`, `rating`, `quarterTurns`, `trash`, and `replaced` | As in any change. None of them is beside `inbox`. |

- **`root` is `library`**, and the kind of change is only inside `inbox`: a reader that doesn't know the key finds no kind of change
  it knows, and skips the change. It must never look for the photo in the library.
- **A Mac says that it carries them out**, by [`phoneEdits`](devices.md#device-files-devicesdevice-idjson) in its device file. A phone
  offers changes only for an Inbox recorded by such a Mac that isn't [inactive](devices.md#activity).
- **Only a Mac with that Inbox says anything of the change.** To the others it's as if it weren't listed.
- **Names are used again** once a photo is sorted, so the photo is told by its content: its `sha256` where both are known, else its
  `size`, and by that only when no other photo can be meant. In doubt a Mac waits a day, then refuses.
- **Sorting.** A change read after its photo was sorted follows it into the library. One already waiting is carried out by sorting
  itself, and waits again after sorting is undone. A photo that sorting moved to the Trash refuses a favorite, a rating or a turn, and
  counts as `applied` for a mark for Trash.
- **Favorites and ratings** of a photo in the Inbox have no [photo record](settings.md#photo-records) until it's sorted, and no index
  has them, so a phone goes by the change and its outcome: `taken` stands while a file by that name is in the Inbox, becomes `removed`
  when the value is changed on a Mac, and `taken` again when that is undone.

## `edit-outcomes/<mac-id>.json`

Envelope kind `photoEditOutcomes`, one per Mac, named by the Mac's device ID. Made the first time the Mac does something about a
change.

```json
{
  "outcomes": [
    { "at": "2026-12-26T21:39:12Z", "device": "3F2A9C1E-5B7D-4E11-8C6A-0D9B7E54A210", "id": "0b0f6f0e-6f0a-4a53-9a55-0f8c8f3f2b11", "state": "waiting" }
  ],
  "version": 1
}
```

| `state` | Meaning |
|---|---|
| `taken` | The favorite or rating was read into the library's records. A newer value may have stood, and then nothing changed. |
| `waiting` | It is in this Mac's Pending Changes. |
| `applied` | The Mac changed the file. |
| `removed` | It was taken out of Pending Changes there, or a newer change to the photo stands. |
| `refused` | This Mac can't do it. `reason` is `changed` (the file isn't the one the phone showed), `unsupported` (it can't be turned) `readOnly` (it's in an Archive) or `missing` (this Mac has known the change for a day, and nothing is where the phone showed the photo); more may be added. `message` says it in English, in at most 200 Unicode code points. |

- `file`, only for a `taken` change to a photo in the Inbox: `{"size": integer, "sha256"?: string}`, the photo's file as it is now, since
  applying a turn there makes another.
- `at` is when that was decided. For a change that waits and that nobody has decided about, it is the change's own `changedAt`. After an Undo
  or ⌘Z, `waiting` has the time of that. **Each decision is dated later than the one before it**: a Mac whose clock says otherwise adds a
  second to the latest `at` it knows for the change, its own or another Mac's, and to `changedAt`.
- **Several Macs.** The newest `at` counts; at the same second `applied` counts before `removed`, then `taken`, then `waiting`. A
  `refused` counts only when no Mac says anything else, since another Mac may be able to.
- A change without an outcome hasn't been looked at, or can't be judged yet (the photo isn't on that Mac yet).
- A Mac keeps an outcome while the change is listed, and 30 days after `at`.
- A file has at most 20,000 outcomes and 16 MiB (16,777,216 bytes). A Mac with more leaves out those no phone lists first, then the oldest. A
  reader reads nothing of a longer file.
- A Mac never replaces its own file while it can't read it, or when a newer version wrote it.
- An entry with a `state` a reader doesn't know is skipped.

## What a phone shows

- A favorite or rating: the listed value, the newest of all phones', until a Mac says `taken` and the index it reads was written
  after that.
- A turn or a mark for Trash: while it is listed, `waiting` or without an outcome, and the photo's file still has the change's `sha256`.
- A refusal: its message.

## Reading them safely

- Take a `path` only as a name to look up among the photos you know. Never open or change a file because a list names it.
- Read nothing through a symbolic link, and nothing of a file above the size limit.
- Ignore a change dated well ahead of your own clock until its time comes.
