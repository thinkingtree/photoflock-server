# Connecting the apps

The helper serves its folders to the PhotoFlock apps on an HTTPS API (port 8788 by default), to read: listings,
grid thumbnails, previews, RAW previews and originals, with byte ranges, and a library's `.photoflock` when it serves
the library. The one thing an app can have written is the list of changes made on its own device
([below](#changes-made-on-a-device)). The same API is served over iroh for apps away from
home ([remote-access.md](remote-access.md)). This note covers how an app finds the helper, how it proves it may use
it, and what each app takes from it. Settings are in the README's "Connecting the apps".

## Goals

- Nothing to type. Anyone who can already open the library shouldn't need a password, an address or a certificate
  to use its helper.
- Nothing to trust by hand. The helper's certificate is self-signed; the apps must still know they're talking to it.
- Revocable per device, from the status page.

## Finding the helper

The helper's device file in `.photoflock/devices/` records `helper.connection`: the addresses apps reach it at
(`PHOTOFLOCK_ADDRESSES`, or the machine's own), its Bonjour name, and the SHA-256 of its certificate. With remote
access on, it also records its iroh endpoint ID and relays. Every device that reads the library gets that file through
the library's sync, so the apps learn where the helper is, and which certificate is its, from the library itself.

The certificate is made on first run and kept in `/data`. Apps accept exactly the certificate the device file names
and no other, so a machine answering at the helper's address with another certificate is refused and reported as such,
not as an outage. If the helper is set up again with a new certificate, apps drop the old connection and connect anew.

The helper also advertises `_photoflock._tcp` with Bonjour, which reaches the LAN only when the container uses host
networking. Today the apps use the device file's addresses.

**Which helper serves which Archive.** By the Archive's samples, the same rule Macs use to agree on an Archive's ID: a
helper serves an Archive only when the folder it reads holds that Archive's samples. A description without samples,
or of a folder on a Mac's own disk, is never matched to a helper on another machine, since a wrong match would show one
Archive's files as another's. The helper finds its Archive the same way, and publishes the folder's digest list and base
layer under that Archive's ID.

## Proving access: the connection key

The helper keeps a random key in the library, `.photoflock/helpers/<helper-id>/connect.json`. Being able to read that
file is the proof: it's exactly the people who can already read the library.

1. The app asks `/v1/hello` for a nonce.
2. It sends an enrolment: its device ID and an HMAC over the nonce with the key. The key itself never crosses the
   network.
3. The helper checks the HMAC against the current key (or the previous one, during the grace period below) and answers
   with a token of the app's own. It keeps only the token's hash (`/data/access.sqlite`).
   An app that names the certificate it's connected to in its enrolment (`EnrolRequest.certificate`, covered by the
   HMAC; offered when `hello` says `boundEnrolment`) gets a proof no other server can use: the helper refuses one made
   for another certificate. Enrolments without it are still taken, from apps made before it, so this holds only for an
   app that sends the bound form; whoever answers `hello` can say it isn't offered.
4. Every later request carries the token, which an app sends at home only to the certificate it got it from. A refused token makes the app enrol once more.

Enrolment works only from the home network or a VPN into it: from a loopback, private (RFC 1918), shared
(100.64.0.0/10, which Tailscale uses), link-local or unique local address. Over remote access, or from a public address
(a port forwarded from the internet), it's refused with `bad_request`, and a device needs the token it got at home; the
apps don't ask over remote access at all, and say to connect at home once. A library folder can be shared with people
outside the home, and reading it shouldn't let them reach the Archive from anywhere.

The helper judges by the address a connection comes from, so anything that rewrites it weakens the rule: a reverse
proxy in front of the API, or Docker's userland proxy (IPv6 to an IPv4-only container, rootless Docker or Podman),
makes every client look like the proxy's private address. Publish the API port directly to reach it from outside the
home only through remote access.

Shared addresses (100.64.0.0/10) are also carrier-grade NAT space: on an ISP that lets its subscribers reach each
other inside it, a port forwarded on a router whose own address is in that range can be reached from a neighbour's
100.x address, which the helper takes for home. Don't forward the API port on such a connection.

A device's end of all this is the `flock-client` crate: enrolling, enrolling again when its token is refused at home,
reading the key again when it's stale, pairing, and the requests below, over HTTPS pinned to the certificate at home
and over remote access away from it (`HomeOrAway` tries home first), both framed by the same HTTP code
(`flock_protocol::http1`). An app that holds the `RemoteAccess` itself can ask it (`route`) whether it goes through a relay or
straight to the server right now. `flock-reader`'s `ServerSource` (its `server` feature) reads a library through it as a folder is read: the
`.photoflock` files through the data routes and the photos through the library's listing and originals. `browse_archive` reads
the Archive the server serves beside it the same way, under the ID the server publishes that folder's digest list with. For
a library and an Archive on different servers, `ServerSource::with_archive_on` takes a client for each: both servers write
to the one `.photoflock`, which is read from the library's. An Archive the library's own server serves comes first.

The message types, the enrolment proof and their golden files exist once, in `flock-protocol` and
`conformance/protocol/`. The apps call the Rust code through their own bindings, so the HMAC is computed by the same
code on both sides, and the app hands `connect.json` over as it is.

Each device ID has one token at a time: enrolling again replaces it. So an app keeps one connection (one token, one
listing) per helper for the whole process; clients made per attempt would enrol over each other.

### The security code

The device file, which anyone who can write the library can change, is what tells an app which certificate is the
helper's. The status page shows that certificate as a security code (`flock_protocol::security_code`): the first 80 bits
of its SHA-256 as sixteen digits of Crockford's base 32 (`0123-4567-89AB-CDEF`). Making another certificate with the same
code takes about 2^80 tries.

- **Connecting for the first time** asks for nothing: the code is there for a person who wants to compare it.
- **When a helper an app already knows names another certificate**, the app asks the person to type the code before it
  connects (`flock_protocol::is_security_code`). It doesn't show the code it expects, and it asks them to open the status
  page at the address they already use: an address from the device file could be someone else's page. `Hello` doesn't
  carry the code, for the same reason.

### Key rotation

The key is replaced daily (`PHOTOFLOCK_KEY_ROTATION`). Connected apps keep their tokens, so rotation only matters to
an app enrolling for the first time. An app's copy of `connect.json` can lag the helper's by however long sync takes,
so:

- the key before a replacement stays accepted for an hour (`PHOTOFLOCK_KEY_GRACE`);
- the hour counts from when the new key reaches the library, not from when it was made, so while publishing fails the
  old key stays accepted;
- an app whose key is no longer accepted is told so (`stale-key`), reads `connect.json` again and retries.

"Replace the connection key now" on the status page ends the old key's grace at once.

### Trade-offs

- **Anyone who can open the library can view the Archive at home**, through the helper, once they've connected from the
  home network (or a VPN into it). Away from home, and to manage the helper, a device must be allowed (below).
- **Removing an app doesn't shut out a device that can still read the library.** Its token and its ID are refused, but
  device IDs are the apps' own, so a device that can still open the library can enrol again at home under a new ID. It
  then waits like any new one, and reads at home. To keep it off altogether, take away its access to the library first.
- **`PHOTOFLOCK_AUTO_CONNECT=off`** removes `connect.json` and refuses apps enrolling with it (a device pairing code
  still lets one in); apps already connected keep working until removed.
- The key is never logged, shown on the status page, or sent by the API.

### Allowing a device

A library folder can be shared with people the Archive and the helper aren't for. So the library's key alone gets a
device the home network: it reads there at once, and **waits** to be allowed for the rest.

| | Waiting (one that was removed: no to all) | Allowed |
|---|---|---|
| Read at home (listings, thumbnails, previews, originals) | yes | yes |
| Anything over remote access, or from a public address | no | yes |
| Send the changes made on it, at home or away | no | yes, unless switched off for it |
| Have the helper sign that it's allowed, for a service of the app's ([remote-access.md](remote-access.md)) | no | yes |
| Open the status page signed in, make pairing codes, list, allow or remove devices | no | yes, at home |

A waiting device is answered `403` with `{"error":"bad-request","reason":"not-approved","message":…}`. The reason is
the code (`ErrorCode::NotApproved`); `error` is one that apps made before it know, so they show the message.
`Info.approved` tells a device where it stands (absent from a helper that doesn't ask: every device is allowed), and
`Info.waiting` and `Info.review` tell an allowed one there's something to decide.

**Who allows.** An allowed device, at home (`GET /v1/devices`, `POST /v1/devices/allow`, `/remove` with
`{"id"}`, `/reviewed`; each answers with the list, `devices.json` in `conformance/protocol/`), or a browser signed in to
the status page. Allowed without asking:

- **the first device a new helper meets**, since there's none yet to allow it. Should someone else be first, the owner
  signs in to the status page with the log code, removes it and allows their own. There's one first device ever: removing
  every device doesn't make the next one first;
- **a device paired with a code** an allowed one showed, while that one is still allowed;
- **devices connected before the helper asked** (0.16). Someone who shouldn't be there may be among them, so the helper
  says to look them over (`review`), on each device until it has been done there. Browsers signed in before sign in again;
- **a device whose token's SHA-256 names a file in `/data/allow-devices/`**: whoever can write the helper's own files owns
  it. An app that runs a server on its own machine can allow itself so. The file is removed once it's used. It allows a device that waits, not one that was removed.

**Passing for another device.** Device IDs, names and kinds are a device's own words, and the library holds the Macs'
IDs. Enrolling with the library's key under an ID in use therefore takes nothing from the device that has it: only an
enrolment that carries that device's token (`Authorization: Bearer`, which the apps send when they hold one) takes its
place. Another waits beside it, marked `replaces`; so do two that both wait under one ID (marked `contested` too). (A pairing code from an allowed
device does replace the device with its ID.) A name that reads the same as another's is marked `sameName`, and characters
that don't show are dropped; lookalike letters from other alphabets aren't caught. A waiting device that enrols as
anything but itself, unchanged, gets a new `id`, so what a person looked at is what they allow. At most 64 wait, and
at most 64 removed ones are listed as trying again; past
that, those that never used their token go first (and after ten minutes anyway). When someone floods the list, or two wait under one ID,
allow none of them and pair with a code instead, which clears those waiting under the device's ID. For an app that can't
pair, allow the one that asked when the device was set up; if that isn't clear, remove them all: the device is listed again
when it's used after a day.

A device's old token works until its new one is used, so an answer lost on the way doesn't cost it its place.

**What removing ends.** The device's token, the browsers it signed in (and those they let in), its unused links and its
pairing codes. Devices it allowed stay: the list says who allowed each. The device leaves the list at once, and reads
nothing from then on, at home either: it's answered `403` with `revoked`. An app keeps its token then, since that's what
it's known by.

**When a removed device tries again**, it's listed as waiting, marked `again`, with when it first tried as `joinedAt`. It
still reads nothing. (`asksAgain` in the list says the server does this; one before 0.17 lists the removed as `removed`,
and refuses them until its status page lets them connect again.) Allowed, it goes on with the token it has; the app need do nothing. Removed once more, it isn't
listed again for a day, since apps try every few minutes by themselves. Nor is a device that was removed while it was still waiting.
What counts as a try is a request with the removed device's own token, or enrolling with the library's key under its ID,
which gets a token that reads nothing either, and using that. (The ID alone isn't proof: another passing for the device can ask in its name, as it can
wait in its name above, and only the one allowed gets in.) A pairing code from an allowed device lets a removed device in at once, like a new one.
Where two in the list have one ID, removing either leaves the other as it was, so an old entry and the device set up again
can be removed and allowed in any order.

**What this doesn't stop.** Someone at home with the library's key reads the Archive there. A device connected before the
helper asked is allowed, manages the helper like any other, and can remove the owner's devices, so look the list over soon
after updating; looking it over on a device counts for that device
only (on the status page with the log code, for all), and the log code always lets the owner
back in. The status page is plain HTTP: someone who can intercept the home network's traffic could take a signed-in
browser's session or the log code (the apps' own requests are HTTPS, pinned to the helper's certificate). A proxy or port
forward that makes devices away from home look like local ones gives them what local ones get.

**An app made before this** connects and reads at home as before, and shows the message when it's refused. It doesn't
send its token when it enrols again to change its name, so a renamed one waits until it's allowed again.

## Changes made on a device

A phone can mark favorites and ratings, turn photos and mark them for the Trash. The helper carries none of it out: it files
the device's list of changes in the library, as `edits/<device-id>.json`, and the Macs read it there, make the changes and
say what became of them in `edit-outcomes/`. [Changes made on phones](format/phone-edits.md) specifies both files and who
does what with them. So the photos stay read-only to the helper, and nothing depends on a queue only it could read.

`POST /v1/edits`, with the device's token, at home or away:

| Key | Meaning |
|---|---|
| `version` | 1, the list's `version` in the file. Another is refused. |
| `library` | The ID of the library the changes are for (`library.json`'s). When the helper writes to another, the answer is `not-found`. |
| `base` | The `revision` of the list this one was made from: the last answer's, or 0. |
| `changes` | The whole list, as the file has it: at most 5,000 changes and 4 MiB. |

The answer is `{"filed": true, "revision": 13}`, with `dates` when a change was filed with another `changedAt` than it was sent
with (its clock was ahead): the new ones by the change's `id`, which the device takes for its own.

- **`"filed": false`** means `base` isn't the revision there is, given as `revision`. The device sends its list again, as it is by now, from
  that one. A request delayed on its way is told the same, and so never brings back a change withdrawn since. The same list sent
  twice is filed once, and answered as filed both times.
- **What the helper checks** is form: IDs, dates, plain paths, the values each kind can have, one change of a kind for a photo. A list
  with anything wrong is refused whole (`bad-request`, with what and where). It doesn't look whether the photo exists. A kind of
  change it doesn't know is filed as it is.
- **Under whose name.** The file is the one of the device the token belongs to, with the name the helper knows it by. Nothing in the request names a
  device, so one can't write another's list.
- **Who may.** A device that's allowed. `Info.edits` says whether this one may; it's absent from a helper that takes no changes. A body
  longer than the 64 KB of other requests is read only from such a device; any other gets its answer without it.
- **One at a time.** While a device's list is being filed, another request with one is answered `busy`: send it a little later.
- **Switched off for one device**, on the status page or by an allowed device at home (`POST /v1/devices/edits` with `{"id", "edits"}`,
  answered with the list, where `edits` says it for each allowed device). It's then answered `403` with `{"error":"bad-request","reason":"edits-off",…}`, and
  still reads. What it sent before stays in the library, for a Mac to carry out or take out. Off stays off when the device enrols
  again, or is removed and allowed again.
- **Removing a device** withdraws what it still asked for: within a minute or so (as soon as no list is on its way) the helper empties its list, and deletes it 30 days later, so Macs
  that were away see it withdrawn. Only lists this helper filed.

A device that uses more than one helper sends its list to the one with the library.

## Pairing a device that can't read the library

A library on a server's own disks (a Mac's, or a NAS's library share) can't be read by a phone, so the phone can't
find the helper's device file or its `connect.json`. A device that is enrolled hands it on instead:

1. On the home network, when it's allowed, it asks `POST /v1/pairing` (with its token) for a one-time key (`PairingKey`). The helper keeps
   it in memory, good once, for 15 minutes; a restart forgets it.
2. It shows a `PairingCode`: the helper's ID, name, `connection` (as in its device file) and that key, as text
   (`photoflock-pair:` and the JSON in base64url) and a QR code.
   When the library and the Archive are on different helpers, the device showing the code asks each for a key and adds
   the other as `others`: a list of the same four fields, none with `others` of its own (`pairing-code-others.txt`).
   One entry at most, so the code still fits a QR code; readers leave out any after it, one they can't read, and one
   for a helper already named. The first helper is the one with the library. An app that doesn't know `others` pairs with the
   first alone.
3. The new device reads the code, connects to the certificate it names, and enrols as with `connect.json`, with the
   pairing key's ID and secret. Its proof is the same HMAC. A pairing key works from anywhere, over remote access too,
   and whether or not `PHOTOFLOCK_AUTO_CONNECT` is on: the device that asked for it was already trusted at home.
   It then enrols the same way with each of `others`; one that can't be reached doesn't undo the first.
4. From then on it reads the library through the helper: the library folder's listing and originals, and the
   `.photoflock` files (`GET /v1/library/data-listing`, `GET /v1/library/data?path=`).

A key that was used, expired or never made, or whose device was removed since, is answered `stale-key`. Unlike the library key, a pairing key can enrol under
a device ID already in use and replace that device's token. Asking for a key over remote access, or from a
public address, is refused: a token copied off a phone shouldn't let anyone add devices from anywhere.

## What each app takes

- **The iPhone app** takes the whole Archive from the helper (listing, thumbnails, files by range) when there is one,
  and falls back to reading the share itself when there isn't. A library in the cloud is read the usual way; a library
  only a helper can reach is read from the helper, `.photoflock` included.
- **The Mac app** takes only the Archive's grid thumbnails, since those are what make it read every photo over the
  network. It checks each against the photo's modification time and reads the share for anything the helper doesn't
  have. Previews, originals, sweeps and writes keep using the mounted share, which the Mac needs anyway.
- **Asking first.** Each app offers the helper once and uses it after the person agrees; Settings changes the answer
  later. Nothing is typed.

## Details of the contract

- **File names as the helper spells them.** Apps match paths in Unicode NFC, but ask for files by the helper's own
  byte spelling, since the helper matches bytes and a Mac may write NFD.
- **Upright thumbnails.** The helper turns the thumbnails it cuts from a file (a JPEG's embedded one, a RAW's preview)
  by the photo's orientation, a RAW's XMP sidecar's when there is one, and makes one again when that orientation
  changes. Thumbnails the NAS made itself (Synology Photos' `@eaDir`) are upright already. The apps show them as sent.
- **Batches.** Thumbnails are asked for in batches (the Mac asks for 64 at a time) with the answer framed in one
  response (`thumbnails-request.json` and `thumbnails-response.bin` in `conformance/protocol/`).
- **Folders.** `Info.folders` lists what the helper serves, each with its file count and listing generation:
  `archive`, `library` when the library is a folder on its own disks, and `inbox`, once for each Inbox (below). Each has its own routes,
  `/v1/<folder>/listing`, `/v1/<folder>/original?path=` and `/v1/<folder>/preview?path=`, with paths relative to that
  folder; the library's also has `data-listing` and `data` for `.photoflock`, read when asked (the Macs change it
  between passes), never its hidden files or `helpers/<id>/connect.json`. A folder it doesn't serve answers
  `not-found`. Thumbnails and previews are by content, whichever folder holds the photo (`conformance/protocol/`:
  `info.json`, `data-page.json`, `pairing-key.json`, `pairing-code.txt`, `pairing-code-others.txt`).
- **Inboxes.** The Inbox is where new photos arrive before a Mac sorts them into the library, and Macs can have different ones, so
  `Info.folders` can have several entries whose `folder` is `inbox`. Each has an `inbox` object: `id` (at most 100 ASCII letters, digits and `-`), which stays the same; `place`
  (`provider` and `path`, as the Macs' device files record it), absent for a folder no Mac records in a cloud account; and `unread`, how
  many photos there the helper hasn't read yet, absent when none. Its routes are the others' with the ID: `/v1/inbox/listing?inbox=<id>`,
  `/v1/inbox/original?inbox=<id>&path=`, `/v1/inbox/preview?inbox=<id>&path=`. Without `inbox` a request is refused, so one Inbox is
  never answered with another's photos.
  - One the helper can't reach is listed all the same, with no files and a `problem` that says why, so an app can say that rather than
    show an Inbox with nothing in it. One in Dropbox nobody has
    allowed the helper to read yet is such an entry ([dropbox.md](dropbox.md#serving-the-inbox)). `Info.servesInboxes` is `true` from a
    helper that serves Inboxes and `false` from one told to serve none; without it the helper is older than this, and an app says it needs
    an update.
  - From Dropbox, a file is passed on as it arrives and kept nowhere, a range at a time when a range is asked for, and only while
    Dropbox says it's still the content listed: a photo replaced or moved since is `not-found`, and Dropbox out of reach is `busy`.
    RAW `preview` isn't answered for one; ask for the original.
  - A photo sorted into the library is listed there after a pass over the library, which comes a few minutes after photos leave an Inbox
    (at most every 15 minutes). For a while it can be in both or neither; the `sha256` tells that two listed
    photos are the same.
  - Several entries, an entry with a `folder` it doesn't know and one without an `inbox` it can read are skipped by an app that doesn't
    know them.
- **Still reading.** A folder no pass has got through since the helper started keeping it has `"ready": false` in
  `Info.folders` (absent means ready, as from older helpers): its listing may be empty or partial, so an app says the
  helper is still reading rather than that the folder is empty, and asks again. A pass that got through but couldn't
  make the listing whole says why in `problem` (Dropbox not connected, a folder it couldn't read); for a library served
  from a Dropbox mirror, that includes not having paired the mirror with Dropbox's listing, so nothing of it is
  served. While a pass reads a served folder, `Info.reading` says which, with the files found so far (`listed`),
  those that changed and need reading (`toRead`) and those read (`read`); a pass reads the Archive before the library.
- **Previews.** Every helper answers `POST /v1/previews` with up to 16 digests (`PreviewsRequest`), answered in the same frame as thumbnails with two items
  per digest, in order: a JSON `PreviewHeader` (`sha256`; then `width`, `height`, `originalWidth`, `originalHeight`
  and `source`, `generated` or `nas`; or `"missing":true`), then the JPEG, empty when missing. The sizes are upright
  pixels, so a box found in the preview maps onto the original by proportion; the original's size is left out when
  the helper doesn't know it. Each listing entry has `preview`, the long edge of the one the helper has, absent when
  it has none, so an app chooses without asking. With previews off, every one is missing
  (`listing-page-previews.json`, `previews-request.json`, `preview-header*.json`, `previews-response.bin`).
- **Protocol versions.** The helper names every protocol it speaks, oldest first, as `protocols` in its device file's
  `connection`, in `Hello` and in `Info`; the connection and `Hello` also write the oldest as `protocol` for readers
  that know only one. A message without `protocols` speaks `[protocol]` (`Info`, which had no `protocol`: `[1]`).
  `GET /v1/hello` stays at that path in every protocol, so an app can always learn which ones a helper speaks; a later
  protocol's requests are named by its own paths (`/v2/...`), and a helper answers each protocol it lists. An app talks in the highest protocol both know
  (`match_protocols` in `flock-protocol`). With none in common it still lists the helper and says what to update: the
  helper when its highest is below the app's highest, the app otherwise. A new protocol is
  added beside the old ones, so devices on either side of an update keep talking until the old one is dropped.
- **Failing fast.** Small answers (info, a batch of thumbnails) get a few seconds. A helper that keeps failing is left
  alone longer each time (30 s, 2 min, 5 min); requests failing together count once, and any answer resets it. A
  cancelled request is a cancellation, not an outage.
- **Device identity.** The Mac enrols with its own device ID, the iPhone with its vendor ID. Tokens stay on the
  device (on Apple platforms, in the Keychain as "this device only"), so a backup restored onto another device enrols
  anew.

## Not yet

- Using Bonjour when the helper's address changed (the apps use the device file's addresses only).
- Serving a RAW's XMP sidecar, so the phone can turn a RAW the helper has no thumbnail of.
- The apps' ranged reads sending `If-Range` (the server honours it, and `flock-client` sends it), so a file changed
  between two ranges isn't stitched together.
- Previews (`/v1/previews`) of an Inbox read through the cloud, which would take a second copy of each photo; its thumbnails are there.
