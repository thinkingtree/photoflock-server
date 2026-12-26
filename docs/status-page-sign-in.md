# Signing in to the status page

The status page (port 8787 by default) shows what the helper is doing, and lets its owner manage it: remove an app's
access or allow it again, replace the connection key, and connect, change or disconnect Dropbox. Reading the status is
open to anyone who can reach the page. Every action needs a browser the owner signed in. There is nothing to set up:
no password to choose, no token to put in the container's settings.

## Who counts as the owner

Owning the helper means holding a device it allows ([connecting-apps.md](connecting-apps.md), "Allowing a device") or
being able to read its log. Being on the LAN is never enough, nor is being able to read the library, which may be shared.

The alternatives show why:

- **Trust the LAN for actions.** Anyone on the Wi-Fi could disconnect Dropbox or remove the family's phones.
- **The first browser on the LAN claims the helper.** Anyone on the Wi-Fi could claim a new helper before its owner
  and connect it to their own Dropbox, which would then receive the index and thumbnails of every photo.
- **A generated token printed in the log.** Works, but it's a long string to find and type into every browser.
- **A token the owner makes up and sets in the container's environment.** A setup step for someone who edits container
  settings, and without it the page can do nothing, not even connect Dropbox, which a Dropbox library needs before the
  helper does anything at all.

## Three ways in

- **From the apps.** "Open Helper Settings" in the Mac and iPhone apps asks the API for a one-time link
  (`POST /v1/console`, with the app's token; `ConsoleLink` in `flock-protocol`, golden
  `conformance/protocol/console-link.json`) and opens it in the browser. The ticket rides in the URL's fragment, so no
  server or proxy log sees it, and it's good once, for two minutes. Only an allowed device gets one, and the browser stays signed in
  only while that device stays allowed. The link isn't served over remote access; the page is for the LAN.
- **The log code.** Ten letters (about 50 bits, from an alphabet without look-alike characters) written to the
  helper's log at each start and again each time it's used. It's how the first browser signs in, before any app can
  connect (a Dropbox library has no apps until Dropbox is connected on this page), and the way back in when nothing
  else is at hand. Reading a container's log on a NAS takes the NAS's administrator.
- **Another browser.** A signed-in browser can show a six-digit sign-in code, good once for five minutes. The browser it
  lets in goes back to the same device, and is signed out with it.

Codes and tickets live only in memory. Wrong codes are counted per address and per kind: five rest that kind for a
minute for that address only, so guessing from one address doesn't shut out a browser at another, and guessing
sign-in codes can't shut out the log code. Addresses count whole, not grouped by IPv6 /64 as remote access groups
handshakes: on a LAN every host is in one /64. Behind something that shows every client as one address (a NAT, a
proxy) they share one count. The addresses kept are bounded; when full, the one that guessed longest ago goes, a
resting one only when all are resting.

A rest per address alone would let someone with many addresses keep guessing a six-digit code, so a sign-in code is
also dropped after 40 wrong guesses from everyone together (odds of 1 in 25,000 at most). The cost: someone guessing
from many addresses can keep dropping sign-in codes, and the owner then signs in with the log code or an app's link
instead. The log code needs no such cap: at about 50 bits, it can't be guessed from any number of addresses.

## Sessions

A signed-in browser holds a session token, kept in the page's own storage (`localStorage`) and sent as a bearer token,
not as a cookie. A cookie is scoped to the host, not the port, so the browser would hand it to every other service on
the machine's address (on a NAS, DSM and every other container), and any of them could set one of their own.
`localStorage` is scoped to the page's origin, port included.

The helper keeps only each session's SHA-256, in `/data/owner.sqlite`, at most 32 browsers (past that, the one used
longest ago is signed out), so a copy of the file signs no one in. A browser stays signed in until it signs out, or
until "Sign out every browser".

Every `POST`, signing in included, needs a JSON body and the page's own `Origin`, so another web page can't submit
actions through the owner's browser.

## Other protections

- **DNS rebinding.** The page answers only requests addressed to an IP address, `localhost`, a `.local` name, or a
  name in `PHOTOFLOCK_STATUS_HOSTS`. A web page elsewhere can't read it by pointing its own name at the helper's
  address.
- **What a stranger sees.** Paths, counts, device names and recent problems; never a photo, and not whose Dropbox
  it is. The Dropbox account's name and email show only to a signed-in browser.
- **No file serving.** The page serves itself, its script and style, the status as JSON and a health check. No request
  names a file, so none can read one.
- **Content security policy.** The page loads nothing from elsewhere, and its policy allows only its own script, style
  and connections.

## Trade-offs

- The first sign-in on a Dropbox library means reading a code from the container's log, once.
- The page is plain HTTP: codes and sessions are readable by anyone who can watch the LAN. Keep the port off the
  router's port forwarding.
- The session is readable by the page's own script (it can't be `HttpOnly`); the content security policy is what
  keeps other script off the page.
- The apps' link assumes the status page is published on the port the helper binds, at the address the app reaches
  the API at. When `PHOTOFLOCK_ADDRESSES` names the machine by a name, list that name in `PHOTOFLOCK_STATUS_HOSTS`.
