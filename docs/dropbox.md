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
  and release use it, so a lease another device took meanwhile is left alone.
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
working, one without uses Dropbox, and a mount that's briefly empty stays the folder rather than quietly switching.

## Testing

`flock-dropbox` is tested against an in-memory Dropbox (`crates/flock-dropbox/tests/mock`) with its refusals,
revisions, paging, throttling and token expiry. The end-to-end test runs a pass through that mock and checks the files
it writes are byte for byte those the folder backend writes (`conformance/format/rust-output/`), and nothing else.

## Not yet

- Other providers. The store is behind `flock-store`'s `Store` trait, so each is one more backend.
- Reading the library's changes with `list_folder/longpoll` or a cursor, instead of a full listing each pass.
