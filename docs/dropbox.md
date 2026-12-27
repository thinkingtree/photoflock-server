# Writing the library through Dropbox's API

When the library lives in Dropbox, the helper reads and writes its `.photoflock` folder through Dropbox's HTTP API
(`flock-dropbox`), not through a synced copy on the machine it runs on. Setup steps are in the README's "With
Dropbox".

## Why the API, not a sync client

The first helpers wrote `.photoflock` as a mounted folder, which reached Dropbox only through a two-way sync client
such as Synology Cloud Sync. That has three problems:

- A NAS that syncs Dropbox download-only (a sensible, common setup) never uploads the helper's files, so its device
  file and connection key never leave the NAS, and no app ever sees the helper.
- A NAS that holds only the Archive has no copy of the library at all.
- A sync client brings its own temporary files, ordering and conflict copies (the README's "A library folder synced
  by Cloud Sync" lists them).

Through the API no copy of the library is needed, writes are atomic per file, conditional where the format needs it,
and checked by content hash.

## Its own Dropbox app

The helper signs in as its own Dropbox app, "PhotoFlock NAS Helper" (its key is in `dropbox.rs`;
`PHOTOFLOCK_DROPBOX_APP_KEY` overrides it), not as the iPhone app, which stays read-only. The library sits in the
person's own folders, so the app has Full Dropbox access, with `files.metadata.read`, `files.content.read` and
`files.content.write`.

What it may change is limited in the helper, not by Dropbox: `ScopedStore` (in `flock-store`) refuses any change
outside the helper's own files (its device file, `facts/<helper-id>/`, `helpers/<helper-id>/` and `index/<id>.base/`).
It sits beneath every writer and wraps a mounted folder the same way, so the rule is identical with either backend.

## Connecting without a redirect

OAuth's code flow with PKCE and no redirect URL: the status page opens Dropbox's consent page, Dropbox shows a code,
and the person pastes it back. There is no client secret; a code is useless without the PKCE verifier, which never
leaves the helper. The code is exchanged once and never retried.

- The refresh token lives in `/data/dropbox.json`, readable only by the helper's user. It is never logged, shown on
  the page or sent by the API.
- Access tokens are made from it as needed (they last a few hours) and never stored.
- "Disconnect Dropbox" revokes the token with Dropbox and removes the file.
- Connecting, choosing a folder and disconnecting need a signed-in browser ([status-page-sign-in.md](status-page-sign-in.md)).
- A folder is taken as the library only once its `.photoflock/library.json` is found.

## How writes map onto Dropbox

The format was designed for a plain file system: temporary files renamed into place, exclusive creates for leases, a
check just before replacing a lease. Each operation of the `Store` trait maps onto the API as follows:

- **`write`** uploads in overwrite mode (hash-named shards, manifests, the device file).
- **`create_exclusively`** uploads in add mode: a conflict means someone else's file is there. Leases are created this
  way, so one never replaces another's.
- **`replace_if`** changes a file only while it still holds what was read, at Dropbox's revision. A lease's heartbeat
  and release use it, so a lease another device took meanwhile is left alone. Its uploads set `strict_conflict`:
  without it, Dropbox may accept an update of a file that has since been deleted.
- A lease's file stays when it's given back, marked as ended, and the next lease replaces it at its revision
  ([Releasing](format/writing.md#writer-leases)). Dropbox notifies people of every file deleted, and only uploads can be
  muted, so a lease made and deleted for each write would keep telling them about a file they've never heard of.
- **`retire`** downloads and deletes at the revision read, for the same reason.
- Every upload's `content_hash` is checked against the bytes sent.
- No temporary files and no renames: Dropbox makes an upload visible whole. The format's ordering rule still holds:
  shards are uploaded before the manifest that lists them.

## Failures are typed, end to end

An outage must never look like "no file" or "long ago", since either could let the helper sweep a folder's files or
take a live lease.

- A 409's error union is read by its tags, matched exactly: only `conflict` is "someone else's file is there" and only
  `not_found` is "nothing there". `too_many_write_operations` is waited out like a 429. Anything else (a full Dropbox,
  a name it won't take) is a refusal and an error for the pass.
- `StoreError` keeps Unavailable, Unauthorized and Refused apart, and a file's change time can fail rather than
  default.
- 429 and 5xx answers are retried after `Retry-After` (or a doubling wait), up to a minute. A 401 refreshes the access
  token once.
- Listings follow Dropbox's cursor and build each relative path from the entries' `name`s, matched through Dropbox's
  lower-case paths, because `path_display` can keep a folder's old case, and a file taken for a stray would be swept.

## One library per unit of work

The library can change while the helper runs (another folder chosen on the page). Each pass, and each minute's lease
tick, takes the library's storage once, so a manifest and its files, or a lease and its heartbeats, never land in two
libraries.

The storage also carries a generation, bumped whenever it changes. The wait between passes ends when it moves, so
connecting Dropbox, disconnecting or choosing another folder publishes within minutes rather than after the interval.

## Watching the Inbox

Passes run hourly; the Inbox (the folder new photos arrive in, Camera Uploads often) changes far more often than the
rest. So between passes the helper watches that one folder through Dropbox, and passes over it soon after it changes.
Watching every folder would cost a long poll per folder and passes over folders that rarely change; the timed pass
covers those.

**Where the Inbox is.** Each Mac records its folders in its own device file (`devices/<mac-id>.json`, `folders`, by
role), never as an absolute path: the Archive always, and the Inbox (role `unsorted`) and Documents folder only on a
NAS or in cloud storage, where another device could reach them. A Dropbox Inbox reads
`{"kind": "cloud", "provider": "Dropbox", "path": "Camera Uploads", "samples": [...]}`, its path from the top of the
Dropbox folder. A full pass reads the device files anyway; it takes the Dropbox Inboxes of active Macs
(matched ignoring case, as Dropbox's paths do) that it's allowed to read ("Serving the Inbox", below), indexes and
serves each, and hands them to the watch. With `PHOTOFLOCK_INBOX=off`, only those also in `PHOTOFLOCK_OTHER_FOLDERS`
are indexed and watched. The status page says so of another. No format change: the helper reads what the Macs already write.

**The watch.** `flock_dropbox::watch::watch_folder` runs in a thread per folder. It takes a cursor for the folder as
it is now (`files/list_folder/get_latest_cursor`, recursive), then long polls
`notify.dropboxapi.com/2/files/list_folder/longpoll` with it: no access token (Dropbox refuses one there), a wait of 5
minutes (Dropbox takes 30 seconds to 8 minutes, and may answer up to 90 seconds late, so the call allows 2 minutes
more), tried once. When it says something changed, `files/list_folder/continue` says what and moves the cursor on; a
change only to hidden files (a sync client's own, by the same rule listings skip them) starts nothing. Dropbox's
`backoff` is waited out before the next poll, after a failure too, and no two polls start less than a second apart, so
a misbehaving answer can't make it spin. A cursor Dropbox resets (`reset`) is taken afresh, and the folder counts as
changed, since what changed meanwhile isn't known; a folder that's gone is looked for again each minute. Other failures
wait 5 seconds, then twice as long each time, up to 5 minutes, and show on the status page.

A supervising thread in the helper starts and stops the folders' watches as a pass finds them, and stops them all when
Dropbox is disconnected, its token refused, or the library's folder changed (a new library's watches start from fresh
cursors). The folders a pass found are kept with the library they were read in, so another library's never steer the
watch. A stopped watch may still be waiting on Dropbox for a while; what it reports after it was stopped is ignored.

**The pass it starts.** Changes are debounced: the pass starts once the folder has been quiet for 5 seconds, or a
minute after the first change while uploads keep coming, so a burst of uploads is one pass. That pass is scoped to the
folders that changed: each is listed (one recursive `list_folder`), the photos with no read of their content yet are
downloaded and read (newest first, kept by content hash in `/data/cloud.sqlite` as in a full pass), and its base layer
is published under its lease. Nothing else is read: not the Archive, not the library's photos, no thumbnails. Its cost
is one listing of the Inbox plus the bytes of what's unread there; the listing is whole rather than only what changed,
because the base layer is rewritten from every row and the listing is small next to the downloads.

Any listing of a folder covers the changes seen before it started, whichever pass made it: a full pass that lists the
Inbox leaves no pass of its own for those changes, while a pass that never lists it (Dropbox down, or not connected)
leaves them waiting. Changes seen after the listing started still get their pass.

**Downloads.** The passes over the Inbox between two full passes share one `PHOTOFLOCK_DROPBOX_READ_GB` budget, which
each full pass refills. So in an interval the helper downloads at most twice that budget (the full pass's and the
Inbox's), however often photos arrive; an Inbox with a backlog is worked through at most twice the full pass's pace.

**Timing.** The helper runs one pass at a time. A change during a full pass is passed over when that pass ends (if the
full pass's own listing didn't already cover it), and a pass over the Inbox that's downloading a lot can delay the
timed pass by as long as it takes. The timed pass's time doesn't move otherwise.

With the library in a mounted folder, or the Inbox on a NAS share or a Mac's own disk, nothing is watched and only the
timed passes run. `PHOTOFLOCK_WATCH_INBOX=off` turns the watch off; `--once` runs no watch either.

## Serving the Inbox

Devices read the Inboxes through the helper as they read the Archive ([connecting-apps.md](connecting-apps.md#details-of-the-contract)).

- **Which.** `PHOTOFLOCK_INBOX` unset or `auto`: every Inbox an active Mac records in the library's Dropbox account that's allowed (next). Each is its own, under
  its own ID, when Macs have different ones; one inside another lists its own photos and the outer one leaves them out. One that is the
  library's folder, inside it or around it isn't served: its photos are the library's. `off`: none. Unset with
  `PHOTOFLOCK_OTHER_FOLDERS=off` is `off` too, so a helper told to read nothing else keeps to that; `auto` serves them all the same.
- **Allowed.** Whoever can write in the library's folder can write a device file, and that folder may be shared, while the helper's access
  is to the whole account. So a folder that only a device file names isn't read. It has to be in `PHOTOFLOCK_OTHER_FOLDERS` (`/Camera Uploads`
  unless set), inside a folder that is, or allowed on the status page by someone signed in there. Until then it's listed to devices with a
  `problem` that says so, and nothing in it is listed, opened or published. Allowing one starts a pass. Taking that back, for
  every Inbox that was allowed through it, ends its listing and opening at once, and a pass under way reads no further photo of it
  and publishes nothing more. The next pass, which follows at once, removes what was published of it
  (`index/folder-<hash>.base/`) and its photos' thumbnails (after a restart in between, the next complete pass does), which until then a device that has the old listing can still ask for. A folder
  that was allowed stays on the status page while no Mac names it, since it would be served again once one did. Those not signed in
  there never see the names of such folders. What's allowed is kept in the data folder with the account
  and the library's folder, and forgotten when either changes.
- **A folder on this machine.** `PHOTOFLOCK_INBOX=/inbox` serves that folder, read by each timed pass, not watched. It must be on the
  machine's own disks, apart from the photos, the library and the data folder. When it's the synced copy of an Inbox in a cloud account (most
  of the samples a Mac recorded with that one are in it), it's served as that one and Dropbox isn't read for it. In Docker, mount it read-only.
- **Out of reach.** An Inbox on a network share, in another cloud service, or in Dropbox when the library isn't, is listed with the reason. A
  Mac doesn't record one on its own disk, so the helper knows nothing of it.
- **What it costs.** Each photo is downloaded once, to be read, within the budgets above; its content hash remembers it when it moves
  into the library. Its thumbnail is made then, while it's here. One read before that, or that this machine can't make one of, gets
  Dropbox's own, a few tens of kilobytes, asked for in batches of 25. A device opening a photo has just that file, or the range it asks
  for, passed through, up to 4 MB at a time, so a slow device keeps no connection to Dropbox waiting. Listing an Inbox to a device,
  or describing a file, asks nothing of Dropbox.
- **Leaving it.** When photos leave an Inbox and the helper reads the library's photos, the next full pass comes about 2 minutes later, but at
  least 15 minutes after the last began, so a sorted photo is soon listed in the library. A pass brought forward like this
  spends what's left of the timed pass's download budget; it isn't refilled.
- **A folder that's gone** from Dropbox lists nothing, with a `problem`. While Dropbox can't be reached, what was listed stays.

## Not connected, or down

- Until Dropbox is connected, passes still read the photos and make thumbnails, and write nothing to the library.
- Starting asks nothing of Dropbox; the library is found before each pass and every minute. A Dropbox outage at start
  costs a minute, not a failed start.
- The connection's lock is never held across a call to Dropbox, so the status page never waits on it.
- A refresh token Dropbox refuses takes the library away and says on the page to connect again.
- The device file is written once each time a library is put in place.

## Choosing the backend

`PHOTOFLOCK_LIBRARY=dropbox|folder`. Unset, it's decided once at start: the mounted folder when something is mounted
at the library path or it holds a `library.json`, otherwise Dropbox. So a compose file with a library mount keeps
working, and one without uses Dropbox. Set `folder` for a library kept on this machine, not in Dropbox, where the helper is
0.17.0: it doesn't see a mount from the same disk as the folder around it (a library's `.photoflock` beside its photos),
and takes a new library, without a `library.json` yet, for one in Dropbox.

A later helper sees that mount, and keeps in `/data` what it settled on for it. With no `library.json` there yet:

- it goes on with what it used for the same mount before (Dropbox only while it's still connected, or named by
  `PHOTOFLOCK_DROPBOX_LIBRARY`);
- else it uses Dropbox when `PHOTOFLOCK_DROPBOX_LIBRARY` names a folder there, and the folder when Dropbox isn't connected;
- coming from 0.17.0 or before, which kept nothing, it goes on with Dropbox when its last pass paired these photos with
  Dropbox's;
- with a Dropbox connection and nothing else to tell by, it uses neither: it writes nothing, and the status page asks for
  `PHOTOFLOCK_LIBRARY` to be set. A working Dropbox setup can meet this too: set `dropbox`. It happens when the library's
  folder was moved or renamed on the machine, or on the update from 0.17.0, if the library's photos aren't read there or
  Dropbox couldn't be reached in the last pass.

A disk whose name changed counts as the same while its photos are the ones paired with Dropbox's.

One case from 0.17.0 can't be told: a helper moved from Dropbox to `folder` with the same photos and the connection left.
Start the new version once with `PHOTOFLOCK_LIBRARY` still set to `folder`: it keeps that for the mount.

## Testing

`flock-dropbox` is tested against an in-memory Dropbox (`crates/flock-dropbox/tests/mock`) with its refusals,
revisions, paging, throttling and token expiry, and folder cursors with a long poll (its backoff and reset).
`crates/photoflock-server/tests/inbox.rs` runs the Inbox's watch against it: a change there starts a pass over it once
it settles, changes elsewhere don't, and nothing is watched with the watch off or Dropbox disconnected. The end-to-end test runs a pass through that mock and checks the files
it writes are byte for byte those the folder backend writes (`conformance/format/rust-output/`), and nothing else.

## Not yet

- Other providers. The store is behind `flock-store`'s `Store` trait, so each is one more backend.
- Reading the library's changes with a cursor, instead of a full listing each pass. Only the Inbox is watched, and a
  pass over it still lists it whole.
- Watching an Inbox on a NAS share (inotify): only a Dropbox Inbox is watched.
