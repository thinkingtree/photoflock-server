# Overview

PhotoFlock's helper is a small daemon that sits next to a library's photos, reads them where they're stored, and
publishes what it read into the library's shared `.photoflock` folder for the PhotoFlock apps to use. It also serves
those photos to the apps. It does the cheap, always-on part of indexing: dates, places, cameras, sizes, content hashes
and grid thumbnails. Face detection, image analysis and everything that changes photos stay with the Mac app.

## Terms

- **The library**: a folder of photos, usually in Dropbox, with a `.photoflock` folder at its top that every device
  reads and writes. `.photoflock` holds a device file per device (`devices/`), each device's published facts
  (`facts/<device-id>/`), and browse indexes (`index/`), among other things.
- **An Archive**: a second photo folder a Mac keeps outside the library, typically on a NAS, for photos that don't
  need to be in the cloud. Macs agree on an Archive's ID through samples of its files recorded in their device files.
- **A base layer**: a browse index (`index/<id>.base/`) that holds only cheap rows (path, dates, GPS, camera, size,
  hash) by month. A Mac's own index (`index/<id>/`) holds much more (people, scans, captions, events); the base layer
  fills in only where it has no row.
- **A digest list**: hash-named shards listing each file's SHA-256 and Dropbox content hash, which a Mac adopts as
  unchecked digests so it can key shared results to photos it hasn't downloaded.

## Why a helper

Without one, a Mac reads every Archive photo over SMB to index it and make its grid copies, and only while the app is
open. A phone needs the NAS's SMB password and lists the share itself. A library's browse index is written only by a
Mac with the app open, so photos added while every Mac is closed (Camera Uploads sorted on another device, a Mac
asleep for days) have no row, and the phone reads their dates itself, one ranged download each.

The machine that holds the photos is usually always on, so the reading belongs there.

## What it does

Each pass, hourly by default:

1. Writes its own device file, marked as a helper (`"helper": {"kind": "nas"}`) with no folders or Archive IDs, so it
   never leads Archive ID agreement and no app takes it for an Archive.
2. Reads the Archive folder, read-only, keeping what it read in its own catalog so later passes read only what
   changed.
3. Once a Mac records an Archive whose samples this folder holds, publishes that Archive's digest list and base layer.
4. With the library's photos available (a mirror on the same machine, or Dropbox's API), publishes the library's digest
   list and base layer, and base layers for other Dropbox folders such as Camera Uploads
   ([library-mirror.md](library-mirror.md)).
5. Makes grid thumbnails for the folders it serves: the Archive, and the library's photos when the library is a folder
   on its own disks.
6. Decides their previews: the NAS's own larger thumbnails, or ones it makes (`PHOTOFLOCK_PREVIEWS`).

Between passes, with the library in Dropbox, it watches a Mac's Inbox there and passes over that folder alone soon
after photos arrive ([dropbox.md](dropbox.md#watching-the-inbox)).

Alongside, it serves those folders, and the Macs' Inboxes ([dropbox.md](dropbox.md#serving-the-inbox)), to the apps over HTTPS on the LAN ([connecting-apps.md](connecting-apps.md)) and,
when turned on, over iroh from anywhere ([remote-access.md](remote-access.md)). A status page shows what it's doing
and lets its owner manage it ([status-page-sign-in.md](status-page-sign-in.md)).

## Rules it never breaks

- **Read-only on the photos.** The photo folders are mounted read-only. Moves, sweeps and imports stay with the Mac,
  which keeps its own access to the share for anything that changes photos.
- **Only its own files in `.photoflock`.** Every write goes through one gate (`ScopedStore` in `flock-store`, allowed
  paths in `library::writable`) that refuses anything but the helper's device file, `facts/<helper-id>/`,
  `helpers/<helper-id>/`, base layers `index/<id>.base/` and phones' lists of changes `edits/<device-id>.json`. It wraps a mounted folder and Dropbox alike, beneath
  every writer, so no code path can reach past it.
- **It files changes, and makes none.** An allowed device can have its own list of changes put in the library
  ([connecting-apps.md](connecting-apps.md#changes-made-on-a-device)). What a change asks for is a Mac's to judge and carry out.
- **Never a Mac's index.** A Mac writes `index/<id>/`; the helper writes `index/<id>.base/` beside it. The helper
  can't produce people, scans, captions or events, so taking over a Mac's index would either drop them from the phone
  or require merging another writer's rows. Separate files mean there's no lease to contend for between a Mac and a
  helper; the base layer's own lease keeps two helpers apart.
- **The Mac adopts, never trusts.** Digests the helper publishes are an unchecked source: a Mac uses them to key
  shared results to photos it holds only in the cloud, and never takes them as its own.
- **Facts come from bytes.** A row is published only for a file whose bytes the helper read. Nothing is guessed from a
  filename or an upload time, since a guessed row would stop the phone reading the photo's real date.
- **Byte-compatible with the app.** The formats live in `flock-format`; the PhotoFlock Swift app is the reference, and
  the fixtures in `conformance/` pin both sides (see the README's "Conformance fixtures").

## Supported setups

1. **A cloud library with no Archive.** No helper needed.
2. **A cloud library and an Archive on a NAS.** The helper indexes and serves the Archive, and writes its files into
   the library through Dropbox's API ([dropbox.md](dropbox.md)), so the NAS needs no copy of the library.
3. **Everything on the NAS (or a Mac).** The library's `.photoflock` is a folder on the server's own disks, mounted
   read-write, with its photos beside it; the folder's own walk is the truth. The helper serves the library's photos
   and its `.photoflock` to the apps, which can't read that folder themselves, and a device connects with a pairing
   code ([connecting-apps.md](connecting-apps.md#pairing-a-device-that-cant-read-the-library)). With no Archive,
   `PHOTOFLOCK_PHOTOS=off`.
4. **A cloud library with a read-only mirror on the NAS.** As 2, plus the library's photos read from the mirror, with
   Dropbox's listing deciding what exists ([library-mirror.md](library-mirror.md)).

## How it's built

- **Rust**, so the format code can be shared with the apps. The apps already use `flock-protocol` and `flock-remote`
  through their own bindings.
- **One static binary in a `scratch` image**, so it runs on any NAS with Docker and no per-vendor packaging. The
  container runs as a non-root user with a read-only root, all capabilities dropped, a memory cap and low CPU shares,
  so the NAS's own services come first.
- **Disposable state.** Everything in `/data` (catalogs, thumbnails, previews, the cache of what was read through Dropbox) can be
  rebuilt by reading the photos again. The exceptions worth keeping are the helper's identity, its TLS certificate, its
  connection key and access list, and its iroh key: lose them and every app has to connect again.
- **Not tied to a NAS.** Nothing in the daemon depends on the NAS; the same binary could run natively on a Mac or PC
  next to the photos.

## Open questions

- **A snapshot of `.photoflock` on a writable Archive**, so a NAS-only setup could start from the Archive alone.
- **Writes through the helper**, so the Mac wouldn't need its own access to the share.
- **Reading Dropbox's changes with a cursor** instead of a full listing each pass (only the Inbox is watched today).
