# Security policy

## Reporting a vulnerability

Please report security problems privately, not in a public issue: open the repository's **Security** tab and choose
**Report a vulnerability** (GitHub's private vulnerability reporting). Include what you found, the version or commit,
and the steps to reproduce it if you can.

We aim to acknowledge a report within a week and will keep you informed as we look into it. This is a small project,
so a fix may take longer; we'll agree on disclosure timing with you, and credit you in the advisory if you'd like.

## Supported versions

Only the latest version (the newest tag and its `ghcr.io/thinkingtree/photoflock-server` image) gets security fixes.
Pre-1.0, settings, files and the API may change between versions, so a fix lands in a new version rather than a patch
to an older one.

## Scope

- The `photoflock-server` daemon: its HTTPS API, status page and sign-in, enrolment and device tokens, remote access
  (iroh), and its handling of the library and Dropbox.
- The `flock-*` crates in this repository (`flock-format`, `flock-media`, `flock-protocol`, `flock-remote`,
  `flock-store`, `flock-dropbox`).
- The access control of PhotoFlock's relay (`relay.photoflock.app`) as far as this daemon relies on it: which keys it
  admits and how it fails ([docs/remote-access.md](docs/remote-access.md)).
- The container image built from this repository's `Dockerfile`.

Out of scope: the PhotoFlock apps themselves, relays other than PhotoFlock's (including ones you run yourself), and the
NAS, OS or Dropbox account the daemon runs on, unless the problem is in how this code uses them. The known gaps listed
in [docs/remote-access.md](docs/remote-access.md#known-gaps) are already tracked; reports that go further are welcome.
