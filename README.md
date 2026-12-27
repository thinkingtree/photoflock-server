# photoflock-server: PhotoFlock's helper

A small Rust daemon that runs next to a PhotoFlock library's photos and keeps the cheap tier of the library's shared
facts up to date: what a Mac would otherwise have to read over the network. It also serves those photos to the
PhotoFlock apps, on the LAN and, optionally, away from home. No face detection, no image analysis.

Today it runs in a container on a NAS, and a Synology (Container Manager) is the documented target. The daemon itself
isn't tied to a NAS: the same binary is meant to run natively on a Mac or Windows PC later.

Version 0.19.0. Pre-1.0: settings, files in `/data` and the API may still change between versions. The design notes
are in [`docs/`](docs/README.md).

The `.photoflock` library format is documented in full in [`docs/format/`](docs/format/README.md): every file the
PhotoFlock apps write, byte for byte, free for anyone to read, write and implement.

## What a pass does

Each pass (hourly by default) it:

1. Records itself in `.photoflock/devices/<helper-id>.json` as a helper (`"helper": {"kind": "nas"}`), with no
   `folders` or `archiveIDs`, so it never leads Archive ID agreement and no phone takes it for an Archive.
2. Walks the read-only photo folder (`/photos`), reading EXIF/XMP/IPTC/QuickTime dates, GPS, camera, orientation
   and size (a RAW's XMP sidecar wins for date, GPS and orientation, as on the Mac), and streaming each file through
   SHA-256 and the Dropbox content hash. It lists the folder first, then reads only what changed. Its catalog
   (`/data/catalog.sqlite`) keeps what it read, committed every few seconds, so a rerun or a restart part way reads
   only files whose size, modification time, inode or sidecar changed. A file it can't read keeps what was read of it
   before: an unreadable file never reads as a deleted photo.
3. If the scan was complete and an active Mac records an Archive whose samples this folder holds, publishes under
   that Archive ID:
   - `facts/<helper-id>/digests/<archive-id>/NN-<hash>.digests`: the digest list a Mac adopts from (as unchecked
     digests, never as its own).
   - `index/<archive-id>.base/`: the browse index's base layer (rows by month, `layer=base` in its manifest), under
     that folder's `lease.json`, which it takes for the write, heartbeats while writing, and gives back after it.
4. With the library's own photos mounted beside its `.photoflock` (a Cloud Sync mirror at `/library`: "With a Cloud
   Sync mirror", below), reads them the same way (its own catalog, `/data/library.sqlite`) and publishes, under the
   library's ID (`library.json`'s `libraryID`), its digest list (`facts/<helper-id>/digests/<library-id>/`) and the
   library's base layer (`index/<library-id>.base/`), for the photos whose copy matches Dropbox's. Photos the mirror
   lacks, and other Dropbox folders such as Camera Uploads, are read through Dropbox's API within a budget per pass.
5. Makes a 384 px grid thumbnail for each Archive file that lacks one, kept in `/data/thumbs.sqlite` by content
   (SHA-256).
6. Then, at a lower priority, decides each Archive photo's preview (`PHOTOFLOCK_PREVIEWS`, "Previews" below): finds
   the NAS's own larger thumbnail, or makes one and keeps it. This phase gives way to a pass over the Inbox and to the
   next pass after 30 minutes, which goes on where it stopped.

Between passes, with the library in Dropbox, it watches the Inbox (the folder new photos arrive in; the apps also call
it Unsorted) for changes, through Dropbox's long poll. A Mac records where its Inbox is in its device file; the helper
watches and reads those in the library's Dropbox account, whatever they're called. When photos
arrive there, a pass over that folder alone starts a few seconds after the uploads settle (or when a full pass under
way ends): it lists the folder, downloads what's unread (step 4's cache, with one budget shared by such passes until
the next full pass) and publishes its base layer. The Archive, the library's photos and thumbnails wait for the timed
pass, whose time is unchanged. With the Inbox anywhere else (a NAS folder, the Mac's own
disk), or `PHOTOFLOCK_WATCH_INBOX=off`, only the timed passes run. The status page says what's watched
([docs/dropbox.md](docs/dropbox.md#watching-the-inbox)).

Alongside, it serves the Archive to the PhotoFlock apps over HTTPS ("Connecting the apps", below), to read, and the
library's own photos and `.photoflock` too when the library is a folder on this machine's disks, and the Macs' Inboxes:
those in the library's Dropbox account that it's allowed to read (Camera Uploads, or one allowed on the status page), or a folder here that `PHOTOFLOCK_INBOX` names
([docs/dropbox.md](docs/dropbox.md#serving-the-inbox)).

The library's `.photoflock` is either a folder mounted at `/library/.photoflock` (a library that lives on the same
machine), or a folder in Dropbox the helper reads and writes through Dropbox's API, with no local copy at all ("With
Dropbox", below). Either way, everything the helper changes in `.photoflock` goes through one gate that allows only its
own files: `devices/<helper-id>.json`, `facts/<helper-id>/`, `helpers/<helper-id>/` and `index/<id>.base/` (an
Archive's, the library's, or another folder's); and `edits/<device-id>.json`, the list of changes made on a phone, which
it files for that phone ("Changes made on a phone", below).

It never writes the photos, a Mac's `index/<id>/`, or any other device's files but those lists. The output is byte-compatible with the
PhotoFlock app's Swift writers ("Conformance fixtures", below).

See [docs/overview.md](docs/overview.md) for why the helper exists and how its pieces fit.

## Crates

| Crate | What |
|---|---|
| `flock-format` | The portable on-disk formats (manifests, envelopes, leases, digest lists, row shards, dates): no I/O. |
| `flock-media` | Reads dates, camera, GPS and size from photo and video bytes; builds a file's row; cuts grid thumbnails. |
| `flock-store` | A `Store` trait and `LocalStore`; `ScopedStore`, `ManifestedFolder`, `LeaseFile`, the device file; walking a photo folder. |
| `flock-reader` | Reads a library without changing it: a read-only `Source` (`FolderSource` for a folder, `ServerSource` through a server with the `server` feature), its Archives, a local copy of each browse index kept current month by month, pairing listed files with index rows, and browsing: a library's photos with their rows, by month, and those of the Archive a server serves beside it. |
| `flock-dropbox` | Dropbox's API as a `Store`: the HTTP client, OAuth with PKCE, `DropboxStore`. |
| `flock-protocol` | The app/helper protocol: `connect.json`, the device file's `connection`, enrolment (HMAC), API messages. |
| `flock-client` | A device's end of the server's API: enrolment (the library's key or a pairing code), listings, `.photoflock`, thumbnails and previews by content, originals by range, over HTTPS pinned to the server's certificate at home and over `flock-remote` away from it. |
| `flock-remote` | A device's end of remote access over iroh: dialing the helper and HTTP/1.1 exchanges over QUIC streams. |
| `photoflock-server` | The daemon: config, catalogs, scan, Archive ID, publishing, the API, remote access, the status page. |

The PhotoFlock apps use `flock-protocol` and `flock-remote` through their own bindings.

## Build and test

```
cargo test --workspace                      # includes the conformance and protocol goldens
cargo clippy --all-targets -- -D warnings
cargo fmt --check
docker buildx build --platform linux/amd64 -t photoflock-server:0.19.0 --load .         # an Intel NAS
docker buildx build --platform linux/arm64 -t photoflock-server:0.19.0-arm64 --load .
```

Windows is checked from a Mac or Linux by cross-compiling (`rustup target add x86_64-pc-windows-gnu`, and MinGW-w64:
`brew install mingw-w64`). Optimized, because a debug build of iroh's libraries exports more symbols than MinGW's
linker can number:

```
cargo build --release --target x86_64-pc-windows-gnu
cargo test --release --no-run --target x86_64-pc-windows-gnu    # compiles the tests; running them needs Windows
```

On Windows itself `cargo build` and `cargo test` work as anywhere (the MSVC toolchain); CI
(`.github/workflows/ci.yml`) runs them on `windows-latest` for every push to `main` and every pull request. On an ARM64
PC the TLS library (ring) is compiled with Clang: add **C++ Clang Compiler for Windows** to the Visual Studio Build
Tools and put its `VC\Tools\Llvm\ARM64\bin` folder on `PATH`. `.gitattributes` keeps the conformance fixtures' LF
line endings, which Git for Windows would otherwise turn into CRLF (a clone made before it needs
`git rm -r --cached -q conformance && git checkout HEAD -- conformance` once).

The build cross-compiles with zig on the builder's platform, so an Apple Silicon Mac builds the amd64 image without
emulation. The image is the static binary on `scratch`, a few megabytes, run as a non-root user, with a read-only root
file system. Prebuilt images, for Intel and AMD (`linux/amd64`) only, are published as `ghcr.io/thinkingtree/photoflock-server`,
tagged by version.

## Conformance fixtures

This repository is the canonical home of the fixtures that pin the helper's output to the PhotoFlock apps'. The apps
take them from a tagged release of this one.

- **`conformance/format/`**: the on-disk format of `.photoflock` ([specification](docs/format/README.md)).
  - `inputs/`: the values each golden is made from.
  - `golden/`: the files the PhotoFlock Swift app writes from those inputs. Swift is the reference: `flock-format`
    and `flock-media` must read them and write the same bytes.
  - `photos/`: sample photos and videos (dates in each place a camera puts them, sidecars, a Synology `@eaDir`)
    that the readers are tested against.
  - `rust-output/`: a `.photoflock` the end-to-end test (`crates/photoflock-server/tests/end_to_end.rs`) writes
    from those photos. The Swift app reads it back through its own readers, so a Mac is shown to read what the helper
    writes. After a format change, write it again with `FORMAT_CONFORMANCE_REGENERATE=1 cargo test --workspace`;
    otherwise the test fails when its output differs from what's stored.
- **`conformance/protocol/`**: golden messages of the app/helper protocol (`hello`, enrolment, listings, thumbnails, previews,
  the device file's `connection`, the status page link). `flock-protocol` tests against them, and so does the Swift
  client.

When the Swift side regenerates its goldens, they're copied here, and the Rust tests must pass against them before a
release.

## On a Synology (Container Manager)

1. Get the image: pull `ghcr.io/thinkingtree/photoflock-server:0.19.0`, or build it (above, after
   `git checkout v0.19.0`, since `main` can be ahead of the version it names; then `git checkout main` for the
   `docker-compose.yml` described here) and copy it over:
   `docker save photoflock-server:0.19.0 | gzip > photoflock-server.tar.gz`, then Container Manager → Image → Import →
   from file. With your own build, change `image:` in `docker-compose.yml` to `photoflock-server:0.19.0`.
   The prebuilt image is for Intel and AMD only: for a 64-bit ARM NAS, build the `linux/arm64` one and use its tag,
   `photoflock-server:0.19.0-arm64`, in `docker save` and in `image:`.
2. Make a folder for its data, e.g. `/volume1/docker/photoflock-server`, owned by the user that will run it.
3. Find that user's IDs: Control Panel → User; or `id <user>` over SSH (the first user DSM made is usually 1026, group
   `users` is 100). Put them in `user:` in `docker-compose.yml`.
4. Set the paths in `docker-compose.yml`: the photo shared folder (mounted read-only), the library (nothing for one in
   Dropbox; for a mirror of it or a library on the NAS, the lines given there, with `PHOTOFLOCK_LIBRARY`), and the data
   folder. Replace `192.168.1.10` with the NAS's own LAN address in all three places (`PHOTOFLOCK_ADDRESSES` and both
   `ports:`), and give the NAS a fixed address, or the container stops starting when it changes.
5. Container Manager → Project → Create → choose the folder holding `docker-compose.yml` → Done. The log shows one
   line per pass, e.g. `pass: 52113 files (12 read, 52101 unchanged), 41.0 MB hashed in 9.3s; archive …`.

Then open `http://<nas-address>:8787/` for the status page, and sign in with the code in the container's log
("Status page", below). For a library in Dropbox, connect it there ("With Dropbox", below): no app can connect before.

The first device to connect is allowed. Each one after it reads at home only, until you allow it on a device that already
is or on the status page, unless it's paired with an allowed device's code ("Allowing a device", under "Connecting the
apps"). Check there that the first was yours.

Until a Mac with this folder as its Archive has opened the library (so its device file records the folder's samples),
the helper only records itself and logs that it's waiting.

## On a Mac

The same server runs on a Mac (PhotoFlock's Mac app bundles it as a login agent, turned on in its Settings). There it:

- says `"kind": "mac"` in its device file (`PHOTOFLOCK_DEVICE_KIND=mac`), so the apps can name it as a Mac;
- makes thumbnails and previews of HEIC, PNG, CR3 and videos with the Mac's own ImageIO and AVFoundation, where a NAS
  uses Synology Photos' (previews default to `generate`: there are no NAS thumbnails to reuse);
- serves only folders on the Mac's own disks: a photo folder on a network share is refused, since the NAS's own server
  serves it. A library kept on the Mac (not in Dropbox) is served with its `.photoflock`: point
  `PHOTOFLOCK_LIBRARY_FOLDER` at its `.photoflock` and `PHOTOFLOCK_LIBRARY_PHOTOS` at the library's folder, and set
  `PHOTOFLOCK_PHOTOS=off` when there's no Archive;
- says `mac` and makes previews by default (`PHOTOFLOCK_DEVICE_KIND` and `PHOTOFLOCK_PREVIEWS` say otherwise).

To run one you built yourself, put the settings in a file and point a `launchd` agent at it, e.g.
`~/Library/Application Support/photoflock-server/settings`:

```
PHOTOFLOCK_DEVICE_KIND=mac
PHOTOFLOCK_NAME=Mac mini
PHOTOFLOCK_PHOTOS=/Volumes/Photos/Archive
PHOTOFLOCK_LIBRARY_FOLDER=~/Dropbox/Photos/.photoflock
PHOTOFLOCK_LIBRARY_PHOTOS=off
PHOTOFLOCK_OTHER_FOLDERS=off
PHOTOFLOCK_DATA=~/Library/Application Support/photoflock-server/data
PHOTOFLOCK_STATUS=127.0.0.1:8787
```

and `photoflock-server --config "~/Library/Application Support/photoflock-server/settings"` as the agent's program. A
login agent runs only while you're signed in: after a restart with FileVault on, nothing runs until someone signs in.

## On Windows

The same server runs on Windows, as a service started with Windows, or in a console to try it. There it says
`"kind": "windows"` in its device file (so the apps can name it as a PC; `PHOTOFLOCK_DEVICE_KIND` says otherwise), is
named `PC` unless `PHOTOFLOCK_NAME` says, and makes previews by default (`generate`: there are no NAS thumbnails to
reuse). A packaged Windows installer will come separately; this section covers building and installing the server by hand.

**Build.** On a Windows PC with Rust (`rustup`, the default MSVC toolchain; on ARM64 also Clang, see
[Build and test](#build-and-test)): `cargo build --release`, which makes
`target\release\photoflock-server.exe`. Copy it to `C:\Program Files\PhotoFlock\`: the service runs it from where it
was when it was installed, and only administrators may change what's under Program Files (`install` warns otherwise).

**Install the service.** In a terminal run as administrator:

```
"C:\Program Files\PhotoFlock\photoflock-server.exe" service install
```

This installs **PhotoFlock Server** (`PhotoFlockServer`), started with Windows and restarted a minute after it fails,
running as its own virtual account `NT SERVICE\PhotoFlockServer`; makes its data folder
`C:\ProgramData\PhotoFlock\Server`, owned by the administrators and readable only by the service, the system and
administrators (it holds the server's keys and Dropbox's token; files there take the folder's permissions, where Unix
gives each secret mode 0600); writes a `settings.conf` there to fill in (one already there is moved to `settings.conf.found`); and allows the program through Windows
Firewall on private and domain networks (not public ones: set your home network to Private). `service start`,
`service stop` and `service uninstall` (which keeps the data folder) do the rest; so do Services and Task Manager.

**Settings.** `C:\ProgramData\PhotoFlock\Server\settings.conf` holds the settings, one `KEY=value` to a line with the
environment's names ([Settings](#settings)), no quotes. A service has no environment of its own to set, so this file
is where they go; a variable set in the environment still wins. The console reads the same file. At least:

```
PHOTOFLOCK_PHOTOS=D:\Photos
PHOTOFLOCK_NAME=Study PC
```

and either `PHOTOFLOCK_LIBRARY_FOLDER` (a `.photoflock` synced to this PC) or nothing, to connect Dropbox on the status
page. Then `service stop` and `service start` to read it again. The service's log is `photoflock-server.log` beside it
(moved to `.old` past 10 MB).

**Which account.** The service's account may read only what it's given. Give it the photo folder to read, and the
library's `.photoflock` folder (when it's a folder) to change, as administrator:

```
icacls "D:\Photos" /grant "NT SERVICE\PhotoFlockServer:(OI)(CI)RX"
icacls "C:\Users\you\Dropbox\Photos\.photoflock" /grant "NT SERVICE\PhotoFlockServer:(OI)(CI)M"
icacls "C:\Users\you\Dropbox\Photos" /grant "NT SERVICE\PhotoFlockServer:(OI)(CI)RX"
```

The last is the library's own photos, the folder holding `.photoflock`, which are indexed too unless
`PHOTOFLOCK_LIBRARY_PHOTOS=off`.

**Only this PC's own disks.** As on a Mac, a photo folder (or the library's photos) on a network share is refused: a
UNC path (`\\nas\photo`) or a network drive (`Z:`); the NAS's own server serves those. An external disk counts as
this PC's.

The server only ever reads the photo folder. Paths in the library stay `/`-separated as on every other server, so a
library written on Windows reads the same everywhere.

**Firewall.** In a console, Windows asks the first time whether to let `photoflock-server.exe` accept connections:
allow it on private networks. The service's rule is added by `service install`. The ports are the same as elsewhere:
8787 (status page), 8788 (API), UDP 8789 (remote access, when on) and Bonjour's UDP 5353.

**In a console.** `photoflock-server.exe` with no arguments runs in the foreground with the same settings file and data
folder, logging to the console; Ctrl-C stops it after the file it's on. Made by the console, the data folder is the
signed-in user's and the administrators' only; once the service is installed it's the service's, and the console
needs an administrator's terminal (or `--data` another folder, which should be private to you). One server at a time
uses a data folder: stop the service before running it in a console.

**Not yet on Windows.** Thumbnails and previews of HEIC, PNG, CR3 and videos (a NAS uses Synology Photos' and makes
videos' with ffmpeg, a Mac uses its own frameworks): JPEGs and TIFF-based RAWs get them, other files are listed as having none, and each pass's log says
how many. A drive's
`$RECYCLE.BIN`, `System Volume Information` and other hidden system entries are never read.

## Settings

| Flag | Environment | Default |
|---|---|---|
| `--config FILE` | `PHOTOFLOCK_CONFIG` | none: a file of these settings as `KEY=value` lines (`#` comments), read after the environment, which wins |
| `--photos DIR` / `--no-photos` | `PHOTOFLOCK_PHOTOS` (a folder, or `off` for no Archive) | `/photos` (on Windows none) |
| `--library DIR` | `PHOTOFLOCK_LIBRARY_FOLDER` | `/library/.photoflock` (on Windows none: Dropbox unless one is named) |
| `--dropbox` | `PHOTOFLOCK_LIBRARY` (`dropbox`, `folder`, `auto`) | unset: the folder at `--library` when something is mounted there or it holds a `library.json`, else Dropbox. Set `folder` for a library kept on this machine, not in Dropbox: 0.17.0 needs it said when the library's photos are mounted too. A later one that can't tell uses neither and says so on the status page ([the rules](docs/dropbox.md#choosing-the-backend)) |
| `--library-photos DIR` / `--no-library-photos` | `PHOTOFLOCK_LIBRARY_PHOTOS` (a folder, or `off`) | unset: the folder holding `--library` (`/library`) when it holds more than hidden names |
| `--other-folders A,B` / `--no-other-folders` | `PHOTOFLOCK_OTHER_FOLDERS` (comma separated, or `off`) | `/Camera Uploads`: Dropbox folders indexed beside the library, read through Dropbox (none for a library in a folder on disk) |
| `--dropbox-read-gb GB` | `PHOTOFLOCK_DROPBOX_READ_GB` | `10`: gigabytes a pass may download to read photos no local folder holds (`0`: none) |
| `--inbox DIR` / `--no-inbox` | `PHOTOFLOCK_INBOX` (a folder, `auto` or `off`) | `auto`: the Macs' Inboxes in the library's Dropbox account are read and served to devices, if they're among the other folders above or allowed on the status page. A folder: that one on this machine too. Unset with `PHOTOFLOCK_OTHER_FOLDERS=off`: `off` |
| | `PHOTOFLOCK_WATCH_INBOX` | `on`: with the library in Dropbox, a change in a Mac's Inbox there starts a pass over it within seconds of the uploads settling |
| | `PHOTOFLOCK_DROPBOX_LIBRARY` | the library's folder in Dropbox to start with (`/Photos`), until one is chosen on the status page |
| | `PHOTOFLOCK_DROPBOX_APP_KEY` | the helper's own Dropbox app ("PhotoFlock NAS Helper") |
| `--data DIR` | `PHOTOFLOCK_DATA` | `/data` (on Windows `%ProgramData%\PhotoFlock\Server`) |
| `--name NAME` | `PHOTOFLOCK_NAME` | `NAS` (`Mac` on a Mac, `PC` on Windows) |
| | `PHOTOFLOCK_DEVICE_KIND` | `nas` (`mac` on a Mac, `windows` on Windows): what the device file says it runs on |
| `--interval SECONDS` / `--once` | `PHOTOFLOCK_INTERVAL` | `3600` |
| | `TZ` | dates' zone when `collection.json` names none (else UTC) |
| `--status ADDR:PORT` / `--no-status` | `PHOTOFLOCK_STATUS` (`off` turns it off) | `0.0.0.0:8787` |
| | `PHOTOFLOCK_STATUS_HOSTS` | names the page answers to besides IP addresses, `localhost` and `.local` names |
| `--api ADDR:PORT` / `--no-api` | `PHOTOFLOCK_API` (`off` turns it off) | `0.0.0.0:8788` |
| | `PHOTOFLOCK_ADDRESSES` | `host:port` list apps reach the API at; this machine's own addresses when unset (Docker's, on a bridge network: set it there) |
| | `PHOTOFLOCK_AUTO_CONNECT` | `on`: apps that can read the library connect with the key in `connect.json` |
| | `PHOTOFLOCK_KEY_ROTATION` | `86400`: seconds between key replacements |
| | `PHOTOFLOCK_KEY_GRACE` | `3600`: seconds the key before a replacement is still accepted |
| | `PHOTOFLOCK_BONJOUR` | `on`: advertise `_photoflock._tcp` (reaches the LAN only with host networking) |
| | `PHOTOFLOCK_THUMBNAILS` | `on`: make grid thumbnails each pass |
| | `PHOTOFLOCK_FFMPEG` | Linux only, an absolute path: the image's own `/ffmpeg`, else `ffmpeg` on the `PATH`; the program that makes a video's thumbnail from its frame where Synology Photos has none (`off`: none) |
| | `PHOTOFLOCK_PREVIEWS` | `reuse` (`generate` on a Mac and on Windows): `reuse` serves the NAS's own larger thumbnails as previews, storing nothing; `generate`: make and keep previews; `off` ("Previews", below) |
| | `PHOTOFLOCK_PREVIEW_SIZE` | `2048`: with `generate`, the previews' long edge in pixels (512 to 4096; never larger than the photo) |
| | `PHOTOFLOCK_PREVIEW_LIMIT_GB` | unset (no limit): with `generate`, the most gigabytes of previews kept |
| | `PHOTOFLOCK_REMOTE` | `off`: `on` serves the API over iroh for apps away from home ([docs/remote-access.md](docs/remote-access.md)) |
| | `PHOTOFLOCK_REMOTE_RELAYS` | `https://relay.photoflock.app`: relay URLs, comma separated |
| | `PHOTOFLOCK_REMOTE_PORT` | `8789`: the UDP port (`0` for any) |
| | `PHOTOFLOCK_REMOTE_PORTMAP` | `off`: `on` asks the router (UPnP, NAT-PMP, PCP) to forward that port; reaches the router only with host networking |

Paths in the environment and the settings file may start with `~/` for the home folder.

`--now` and `--device-id` fix the clock and identity, for tests. `photoflock-server --health` exits 0 when the status
page answers (the image's `HEALTHCHECK`).

## Previews

A preview is a picture of a photo larger than its grid thumbnail (the Mac's face detection works on it, and a phone
away from home shows it instead of fetching the original), upright, served by content like thumbnails
(`POST /v1/previews`), for every served folder's photos. The listing tells the apps which photos have one and its
long edge.

- **`reuse`** (the default) stores nothing new. A pass notes which photos have Synology Photos' own 1280 px thumbnail
  (`@eaDir/<name>/SYNOPHOTO_THUMB_XL.jpg`) newer than the photo, with its size, and the API reads it from there when
  asked. Synology's thumbnails are upright by the photo's own orientation; a RAW whose XMP sidecar turns it otherwise
  is turned by the difference. A NAS without Synology Photos (or a folder it doesn't index) has none: the apps read
  the originals as before.
- **`generate`** makes previews `PHOTOFLOCK_PREVIEW_SIZE` (2048) px on the long edge, JPEG quality 85, from JPEGs
  (decoded at a reduced DCT scale) and from TIFF-based RAWs' largest embedded JPEG (CR2, NEF, ARW, RW2, DNG; none
  from one under 1600 px). They're kept in `/data/previews/` (one file each, about 0.5 MB, so 100,000 photos take
  about 50 GB), indexed in `/data/previews.sqlite`. HEIC, PNG, CR3, videos and RAWs with only a small preview are made
  by the system's own frameworks on a Mac, and get the NAS's thumbnail as with `reuse` elsewhere (videos with none: a
  frame by ffmpeg). With `PHOTOFLOCK_PREVIEW_LIMIT_GB`, the previews used least lately (served or
  made before this pass) are removed to make room; when nothing is left to remove, the rest aren't made. Either way
  the photo is held out: it gets the NAS's thumbnail (on a Mac, none) and isn't made again until the limit is raised. Lowering the
  limit removes what's over it at the next pass.
- **`off`**: none, and `/data/previews*` is left as it is.

Going from `generate` to `reuse` keeps the previews already made and serves them, makes no more, and still removes
those whose photo left the folder. To take the space back, delete `/data/previews/` (with the helper running or not):
the next pass forgets them. The previews phase works on two threads, niced on Linux. On a Celeron NAS (a DS916+) expect
`generate` to make about 4 previews a second from JPEGs (more from RAWs), so a 70,000-photo Archive takes about 5 hours
of previews phases, spread over the passes of a day or so; `reuse` decides thousands a minute.

The status page shows the mode, how many photos have a preview by source (made, or the NAS's), the bytes kept, how
many have none and why (no NAS thumbnail, a format the helper can't decode, a RAW's small preview, the limit), how
many are held out by the size limit, and the phase's progress. The count of the NAS's own thumbnails is what the helper found in
`@eaDir` (hidden over SMB, so it's the only place to see it).

## Video thumbnails on a NAS

Off a Mac, a video Synology Photos has no thumbnail of (a folder it doesn't index, such as a Cloud Sync copy of
Dropbox) gets one from its frame a second in, made by ffmpeg: one video at a time, on one thread, stopped after a
minute. The container image carries a small static ffmpeg built for this alone (FFmpeg's own release, the version and
configuration in the `Dockerfile`), under the LGPL 2.1 or later: its license and source are named in `/licenses/ffmpeg`.
HDR videos aren't tone-mapped, so their thumbnails look flatter than a Mac's.

## Status page

A page on port 8787: what the helper is doing now (listing, reading, publishing, making thumbnails or previews, or idle), this pass's
progress (files listed, changed files read of those to read, bytes hashed, the hashing rate and time left), the last
pass and what it wrote to `.photoflock`, whether the Inbox is watched for changes (and when it last changed), the
lease, the devices in `devices/` (Macs and helpers, when each was last
seen, how many digests each lists, which Mac records this Archive), recent problems, the catalog's size, and the
previews ("Previews", above).

`GET /` is the page, `GET /api/status` the same as JSON, `GET /healthz` the health check. Those, and the page's own
script and style, are all it serves: no request names a file, so none can read one. Its only actions manage the devices
connected to the helper (below): allow a new one or one that wants to connect again, remove one, stop or take changes made on a phone, and replace the connection key now; and,
with the library in Dropbox, the connection to Dropbox (connect, choose the library's folder, disconnect). Anyone who
can reach the page sees the status (paths, counts and device names, never a photo, and not whose Dropbox it is); the
actions need a browser the owner signed in, and are refused from any other page.

**Signing in** (nothing to set up; [docs/status-page-sign-in.md](docs/status-page-sign-in.md)). Being on the LAN
isn't enough: a browser signs in from an allowed device, or with proof of reading the helper's log.
- **The first time:** the helper's log (on a Synology: Container Manager › the container › Log) carries a sign-in
  code, written at each start and again each time it's used. Enter it on the page. A Dropbox library needs this:
  until Dropbox is connected on the page, no app can connect.
- **From the apps:** Settings › NAS Helper › **Open Helper Settings** (the Mac: Settings › Storage) opens the page
  signed in, on a device that's allowed ("Allowing a device", below). The app asks the API for a one-time link
  (`POST /v1/console`, good for two minutes) and opens it. Being able to read the library isn't enough, and the browser is
  signed out when that device's access is removed.
- **Another browser:** a signed-in browser's **Sign in another browser** shows a six-digit code, good once for five
  minutes.
- Wrong codes are counted for each address: five wrong log codes rest log-code sign-in for a minute for that
  address, and five wrong six-digit codes do the same for sign-in codes, so guessing from one address doesn't shut out
  a browser at another, and neither kind shuts out the other. A sign-in code is also dropped after 40 wrong guesses
  from everyone together, so someone guessing from many addresses can make you show a new one; the log code and an
  app's link still sign in.
- A browser stays signed in until it signs out or **Sign out every browser**. Its session lives in the page's own
  storage and goes as a bearer token, not as a cookie, which the browser would also send to every other service on
  the machine's address. The helper keeps only its hash, in `/data/owner.sqlite`. Updating to 0.16 signs every browser out
  once.
- The apps open the page at the address they reach the API at, on the status page's own port: publish 8787 on the
  same port (`docker-compose.yml`), and when `PHOTOFLOCK_ADDRESSES` names the machine by a name rather than an
  address, list that name in `PHOTOFLOCK_STATUS_HOSTS` too.

It answers only requests addressed to an IP address, `localhost`, a `.local` name or a name in
`PHOTOFLOCK_STATUS_HOSTS`, so a web page elsewhere can't read it by pointing its own name at the helper's address (DNS
rebinding). It's plain HTTP, so codes and sessions cross the network readable by anyone who can watch it: keep the
port on the LAN.

## Connecting the apps

The helper serves its folders to the PhotoFlock apps on its HTTPS API (port 8788), to read: the Archive, and the
library's own photos with its `.photoflock` when this machine has them (the library's folder, or a library in
Dropbox's mirror: only the photos paired with Dropbox's listing, and the mirror's copy of `.photoflock`, which can trail
Dropbox by the mirror's sync), so a device that can't reach the library's storage reads it all here. For each: listings, grid thumbnails, previews, RAW previews and originals (with ranges). The protocol is the `flock-protocol` crate; its golden files
are in `conformance/protocol/`. [docs/connecting-apps.md](docs/connecting-apps.md) explains the design.

- **Finding it.** The helper's device file records `helper.connection`: the addresses apps reach it at
  (`PHOTOFLOCK_ADDRESSES`), its Bonjour name, and its certificate's SHA-256. Its certificate is self-signed and made on
  first run (`/data/tls-*.pem`); apps accept exactly the one the device file names, so there's nothing to trust by
  hand. It also advertises `_photoflock._tcp` with Bonjour, which reaches the LAN only with host networking.
- **Connecting.** The helper keeps a random key in the library, `helpers/<helper-id>/connect.json`, which every
  device that reads the library gets through Dropbox. An app proves it has the key (an HMAC over a nonce from
  `/v1/hello`; the key never crosses the network) and gets a token of its own, kept only hashed in
  `/data/access.sqlite`. The status page lists connected apps and removes access per app. Removing an app takes its
  token, not its ability to read the library. The app is refused, at home too, and is listed again, to allow or remove,
  if it tries to connect again; but one that can still read the library can read the key there and connect under another
  device ID. To shut a device out, take away its access to the library first, then
  remove it here and replace the connection key.
- **Allowing a device.** A device that connects with the library's key reads at home only. To be used away from home, to
  open the status page signed in, to make pairing codes or to manage devices, it's allowed first: on a device that
  already is, or on the status page. The first device a new helper meets is allowed, and so is one paired with an allowed
  device's code; those connected before 0.16 stay allowed, and the list asks to be looked over. Whoever can write the
  helper's own files can allow a device through `/data/allow-devices/`. The log's sign-in code always opens the status
  page, so the owner can't be shut out.
- **Changes made on a phone.** An allowed phone can send the favorites, ratings, turns and marks for the Trash made on it. The helper puts them in
  the library as a list of that phone's own and changes no photo: the Macs carry them out. The status page has a button for each phone to stop
  taking its changes, and removing a phone withdraws those still waiting.
  [docs/connecting-apps.md](docs/connecting-apps.md#changes-made-on-a-device) says how.
- **The key is replaced daily** (`PHOTOFLOCK_KEY_ROTATION`). Apps already connected keep their tokens, so a
  replacement only matters for an app connecting for the first time. Its copy of `connect.json` can lag the helper's
  by however long sync takes, so the key before stays accepted for an hour (`PHOTOFLOCK_KEY_GRACE`), and an app whose
  key is no longer accepted is told so (`stale-key`), reads `connect.json` again and retries. The hour counts from when
  the new key reaches the library: while publishing fails, the old key stays accepted. "Replace the connection key
  now" on the status page accepts the old one no longer.
- **The trade-off.** Anyone who can open the library folder can view the Archive through the helper from the LAN or a
  VPN; over remote access, only once their device is allowed. `PHOTOFLOCK_AUTO_CONNECT=off` removes `connect.json` and refuses
  apps enrolling with it. The key is never logged, shown on the status page, or sent by the API. Anyone holding the key
  can also enrol under another device's ID, which takes nothing from that device: the newcomer waits beside it, marked.
- **Device pairing codes.** An allowed device can, on the home network, ask for a one-time key to show as
  a pairing code (`POST /v1/pairing`), and the device that reads it is let in, from anywhere, even with
  `PHOTOFLOCK_AUTO_CONNECT=off`: a device the helper trusts vouches for it. A key is good once, for 15 minutes, and a
  restart forgets every one; one asked for by a device whose access is then removed stops working. Unlike the
  library key, a pairing key can enrol under another device's ID and replace its token. There's no switch that turns
  pairing off: any allowed device can vouch for another, so remove the devices you don't trust.
- **Ports and Bonjour on a Synology.** On Docker's bridge network, publish 8788 on the NAS's LAN address and set
  `PHOTOFLOCK_ADDRESSES` to that address and port (`docker-compose.yml`). For Bonjour, use `network_mode: host`
  instead of `ports:` (then the helper binds the NAS's own ports and finds its own addresses); DSM's own Bonjour
  service runs beside it.

## Remote access

Off by default. With `PHOTOFLOCK_REMOTE=on`, the helper serves the same API over [iroh](https://iroh.computer): a
device dials the helper's public key through a relay, and iroh moves the connection to a direct UDP path when the two
networks allow one. There's nothing to forward or type in: the helper's endpoint ID and relays go in its device file,
which the apps already read. Each QUIC stream is one HTTP/1.1 exchange served by the same handler, limits and token
check as the HTTPS port. From a container, publish the UDP port (`8789/udp`) for direct paths.

`PHOTOFLOCK_REMOTE_RELAYS` defaults to PhotoFlock's relay, `https://relay.photoflock.app`, which admits only keys
registered with it. Self-hosters can point it at their own relay instead: iroh's relay server, n0's `iroh-relay`
binary. The apps dial through whichever relays the helper's device file lists, so nothing else needs configuring; who
your relay admits is up to its own configuration.

[docs/remote-access.md](docs/remote-access.md) covers how it works and its security model.

## With Dropbox

When the library lives in Dropbox, the helper reads and writes its `.photoflock` through Dropbox's API: no sync client
and no synced copy needed. That's the default when nothing is mounted at `/library/.photoflock`. With a folder mounted
(a mirror of the library, say), set `PHOTOFLOCK_LIBRARY=dropbox`: unset, a mounted library is taken as the library's
folder (set `folder` for one kept on this machine, not in Dropbox: see [Settings](#settings)). With Dropbox chosen, the
helper never reads or writes the mounted `.photoflock` itself: the photos beside it are read, read-only, as the
library's ("With a Cloud Sync mirror"), and the API serves the mirror's `.photoflock` to devices only while it names the
library the helper reads through Dropbox.

1. Open the status page, signed in (above), and, under **Library in Dropbox**, choose **Open Dropbox to allow the
   helper**. Dropbox asks you to sign in and allow "PhotoFlock NAS Helper", then shows a code.
2. Paste the code on the status page and choose **Connect**.
3. Enter the Dropbox folder that holds the library's `.photoflock` (e.g. `/Photos`) and choose **Use this folder**.
   The helper checks a `library.json` is there before taking it.

The helper keeps the connection in `/data/dropbox.json`, readable only by its own user. It holds a refresh token,
never shown on the page or written to the log; the access tokens made from it last a few hours and aren't stored.
**Disconnect Dropbox** gives the token back to Dropbox and removes the file. Until Dropbox is connected, passes still
read the photos and make thumbnails, and write nothing to the library. The helper asks nothing of Dropbox as it
starts: it finds the library before each pass and every minute, so a Dropbox outage at boot costs a minute, and a
token revoked on Dropbox's side shows on the page as "connect Dropbox again". When Dropbox is connected, disconnected
or another folder chosen, the next pass starts at once rather than after the interval (a pass under way finishes on
the library it started with).

The helper's Dropbox app has Full Dropbox access, because the library sits in your own folders; what it may change is
limited in the helper, beneath every writer, to its own files listed above. How writes map onto Dropbox:

- A lease is created in **add** mode, so it never replaces one that's there; everything else (hash-named shards,
  manifests, the device file) is uploaded in **overwrite** mode. Each upload's content hash is checked against what
  Dropbox stored.
- A lease given back stays in its file, marked as ended, because Dropbox notifies you of deleted files.
- A lease's heartbeat, its release, and taking over an ended or stale one all act only at the revision just read, so
  another device's lease written meanwhile is left alone.
- Only Dropbox's `conflict` reads as "someone else's file is there" and only `not_found` as "nothing there". Anything
  else (a full Dropbox, a name it won't take) is an error for the pass, and too many writes at once is waited out.
- Listings follow Dropbox's cursor; calls Dropbox asks to slow down (429) or that fail on its side are retried after
  the wait it names, up to a minute; an expired access token is refreshed once.
- No temporary files or renames: Dropbox makes each upload visible whole. The format's ordering rule still holds:
  shards are uploaded before the manifest that lists them.

Apart from remote access's relays, this is the only network connection the helper makes: to `api.dropboxapi.com`,
`content.dropboxapi.com`, `notify.dropboxapi.com` (the Inbox's long poll, which carries a folder cursor and no token),
and Dropbox's sign-in page in your browser. [docs/dropbox.md](docs/dropbox.md) explains the
design.

## With a Cloud Sync mirror

If Synology Cloud Sync (or another provider's client) already mirrors the library onto the NAS, mount the mirror
read-only at `/library` and set `PHOTOFLOCK_LIBRARY=dropbox`, so the helper writes through Dropbox's API as above. The
task can stay download-only. The helper then keeps the library's index current with no Mac running
([docs/library-mirror.md](docs/library-mirror.md)):

- **Dropbox's listing is the truth.** Each pass lists the library's folder through the API (one recursive
  `list_folder`, with content hashes), and pairs each photo with the mirror's file at the same path when their Dropbox
  content hashes agree. Those, and only those, get a row (dates, GPS, camera and size read from the bytes) and a
  digest record, under Dropbox's path and client time (which the Macs' synced copies carry).
- **What the mirror lacks comes through Dropbox.** A photo the mirror hasn't caught up with, or whose copy there
  differs, is downloaded through the API, read and hashed the same way, and published once read. What was read is kept
  in `/data/cloud.sqlite` by Dropbox content hash, so a photo is downloaded once: moved or renamed in Dropbox it's found
  again, and once the mirror has it the mirror's copy is used. A pass (hourly) downloads up to
  `PHOTOFLOCK_DROPBOX_READ_GB` (10 GB), newest photos first, each content once, so a backlog is worked through over
  several passes; what's still waiting is left to the phone, which dates it itself. A file that fails to download
  waits a day.
- **Camera Uploads gets a base layer of its own.** Each folder in `PHOTOFLOCK_OTHER_FOLDERS` (`/Camera Uploads` by
  default) is listed through the API and read entirely through Dropbox, by the same budget and cache, into
  `index/folder-<hash>.base/` (`role` `folder`). The phone dates that folder's photos from it, as it does the
  library's. A folder Dropbox doesn't have is a note on the status page.
- **A folder that isn't the mirror** publishes nothing wrong (nothing in it matches Dropbox), and the status page says
  when the folder holds under half of what the library lists.
- **What it writes:** the library's digest list beside the Archive's in `facts/<helper-id>/`, and
  `index/<library-id>.base/` under its own lease. The Mac adopts the digests as unchecked ones (photos only in Dropbox
  get keys without a download), and the phone fills in from the base layer wherever the Mac's index has no row.
- **The first pass** reads and hashes the whole mirror (at the Archive's rate, about 19 MB/s on an older Intel NAS); after
  that, only what changed. The library's thumbnails aren't made from the mirror yet; an Inbox's are ([docs/dropbox.md](docs/dropbox.md#serving-the-inbox)).
- **The Inbox doesn't wait for the hour.** When a Mac's Inbox is in Dropbox, the helper watches it and passes
  over it soon after photos arrive ("What a pass does", above).

Never write under the mirror on the NAS, by hand or from a container. Even a download-only Cloud Sync task has been
seen to carry changes made there up to Dropbox: when the NAS's own copy of a file differed from Dropbox's, Cloud Sync
kept it as a `…_DownloadConflict` copy and that copy reached Dropbox, and removing it on the NAS removed it from
Dropbox too.

## A library folder synced by Cloud Sync (not recommended)

Mounting a synced copy of `.photoflock` read-write, and letting Cloud Sync carry the helper's writes to Dropbox, also
works, and is how helpers before 0.3.0 ran. Use Dropbox's API instead (above). If you do run it this way:

- **Two-way sync, deletions included.** The Cloud Sync task must be bidirectional, so Macs' device files reach the
  helper and its files reach Dropbox. Keep deletions syncing ("don't remove files in the destination" off), or the
  shards the helper retires pile up in Dropbox. Make sure the task syncs hidden folders, since `.photoflock` is one.
- **Temporary files.** Every file is written as `.tmp-<id>.photoflock-tmp` at the top of `.photoflock`, then
  renamed into place whole, so nobody ever sees a file half written. The temporary file has to be inside the synced
  folder, because a rename between two mounts fails. Now and then Cloud Sync may catch one before its rename. Two
  things can follow:
  - A stray `.tmp-` file reaches Dropbox. Other clients ignore it, and a Mac that writes the library deletes it once
    it's an hour old.
  - The rename is recorded as a move over the real file, so for a sync or so that file looks deleted on other devices.

  The helper writes only when something changed, plus a daily refresh, so this has few chances to happen. Phones
  read the base layers, so stop Cloud Sync uploading these files: open the Dropbox task, choose Edit → Filter, and
  exclude the file extension `photoflock-tmp`.
- **Order and lag.** Cloud Sync uploads files in no promised order, minutes apart. A Mac may see the helper's new
  manifest before the shards it lists. Shards are named by their hash, so a Mac never reads wrong bytes; it reads the
  missing ones once they arrive, as it does for another Mac's writes through Dropbox. A Mac's device file can also
  reach the helper a pass late: the helper waits for the Archive until it does.
- **Conflict copies.** Cloud Sync renames conflicts (`name_<host>_Conflict.ext`). The helper writes only its own files,
  so the only shared file it changes is the base layer's `lease.json`. A conflict copy in a folder that has a
  manifest is swept at the next save. In `devices/`, a copy is never read as a device, because its envelope's ID
  doesn't match its name. One gap: a `lease_<host>_Conflict.json` in a base-layer folder that has no manifest yet
  isn't recognised as a sync copy (only the Dropbox form `lease (… conflicted copy).json` is, on the Mac as here),
  so it delays that folder's first manifest by up to a day.
- **Clocks.** Leases go stale by wall-clock time (5 minutes without a heartbeat). Keep the NAS on network time (DSM →
  Control Panel → Regional Options → NTP), since a clock minutes off can make a live lease look stale to another
  writer. Only helpers write `index/<id>.base/`, so this matters only with two helpers on one Archive. The lease is
  checked again just before each write, but through a sync client two writers can't see each other's lease instantly.
  Two helpers on one Archive through Cloud Sync are not protected from racing each other: run one helper per
  Archive.

A file that stays unreadable keeps its last row for as long as it's listed; one that's gone from the folder is
dropped at the next complete pass.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as
defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

The container image also carries FFmpeg (`/ffmpeg`), under the LGPL 2.1 or later: see `/licenses/ffmpeg` in the image
and "Video thumbnails on a NAS" above.
