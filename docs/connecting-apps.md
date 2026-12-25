# Connecting the apps

The helper serves its folders to the PhotoFlock apps on an HTTPS API (port 8788 by default), read-only: listings,
grid thumbnails, previews, RAW previews and originals, with byte ranges, and a library's `.photoflock` when it serves
the library. The same API is served over iroh for apps away from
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
4. Every later request carries the token. A refused token makes the app enrol once more.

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
the Archive the server serves beside it the same way, under the ID the server publishes that folder's digest list with.

The message types, the enrolment proof and their golden files exist once, in `flock-protocol` and
`conformance/protocol/`. The apps call the Rust code through their own bindings, so the HMAC is computed by the same
code on both sides, and the app hands `connect.json` over as it is.

Each device ID has one token at a time: enrolling again replaces it. So an app keeps one connection (one token, one
listing) per helper for the whole process; clients made per attempt would enrol over each other.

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

- **Anyone who can open the library can view the Archive** through the helper, once they've connected from the home
  network (or a VPN into it); after that, with remote access on, from anywhere. That's the point of the design, and the reason the key is replaced and per-device tokens
  can be revoked.
- **Removing an app doesn't shut out a device that can still read the library.** Removing it on the status page
  takes its token, but device IDs are the apps' own, so a device that can still open the library reads the current
  key from `connect.json` and enrols again under a new ID; replacing the key doesn't stop it either, since it reads
  the new one the same way. Revoking a token is for a device that has lost the library (a phone given away, a person
  removed from a shared folder): take away its access to the library first, then remove it and replace the key.
- **`PHOTOFLOCK_AUTO_CONNECT=off`** removes `connect.json` and refuses apps enrolling with it (a device pairing code still lets one in); apps already connected keep working
  until removed on the status page. Approving apps one by one isn't built.
- **A key holder can enrol under another app's device ID** and replace its token (that app then enrols again). This is
  accepted: the key already grants the same access.
- The key is never logged, shown on the status page, or sent by the API.

## Pairing a device that can't read the library

A library on a server's own disks (a Mac's, or a NAS's library share) can't be read by a phone, so the phone can't
find the helper's device file or its `connect.json`. A device that is enrolled hands it on instead:

1. On the home network, it asks `POST /v1/pairing` (with its token) for a one-time key (`PairingKey`). The helper keeps
   it in memory, good once, for 15 minutes; a restart forgets it.
2. It shows a `PairingCode`: the helper's ID, name, `connection` (as in its device file) and that key, as text
   (`photoflock-pair:` and the JSON in base64url) and a QR code.
3. The new device reads the code, connects to the certificate it names, and enrols as with `connect.json`, with the
   pairing key's ID and secret. Its proof is the same HMAC. A pairing key works from anywhere, over remote access too,
   and whether or not `PHOTOFLOCK_AUTO_CONNECT` is on: the device that asked for it was already trusted at home.
4. From then on it reads the library through the helper: the library folder's listing and originals, and the
   `.photoflock` files (`GET /v1/library/data-listing`, `GET /v1/library/data?path=`).

A key that was used, expired or never made is answered `stale-key`. Like the library key, a pairing key can enrol under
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
  `archive`, and `library` when the library is a folder on its own disks. Each has its own routes,
  `/v1/<folder>/listing`, `/v1/<folder>/original?path=` and `/v1/<folder>/preview?path=`, with paths relative to that
  folder; the library's also has `data-listing` and `data` for `.photoflock`, read when asked (the Macs change it
  between passes), never its hidden files or `helpers/<id>/connect.json`. A folder it doesn't serve answers
  `not-found`. Thumbnails and previews are by content, whichever folder holds the photo (`conformance/protocol/`:
  `info.json`, `data-page.json`, `pairing-key.json`, `pairing-code.txt`).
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

- Approving each app when automatic connection is off.
- Using Bonjour when the helper's address changed (the apps use the device file's addresses only).
- Serving a RAW's XMP sidecar, so the phone can turn a RAW the helper has no thumbnail of.
- The apps' ranged reads sending `If-Range` (the server honours it, and `flock-client` sends it), so a file changed
  between two ranges isn't stitched together.
- Previews of Camera Uploads and other folders read only through the cloud.
- Writing through the API: a device that reads the library through a helper can't change it yet.
