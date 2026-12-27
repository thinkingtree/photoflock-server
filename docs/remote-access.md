# Remote access

With `PHOTOFLOCK_REMOTE=on`, the helper serves its API over [iroh](https://iroh.computer), so the PhotoFlock apps can
reach it away from home with nothing to set up: no VPN, no port forwarding, no domain, no account on the helper. It's
off by default. The settings are in the README's "Settings" and "Remote access".

## How a device reaches the helper

- **The helper's identity.** On first start with remote access on, the helper makes an Ed25519 key and keeps it in
  `/data/iroh-secret-key`, so its endpoint ID (the public key) never changes.
- **The device file says where.** The helper writes its endpoint ID, its relay URLs and the protocol's ALPN into its
  device file (`connection.remote`; golden `conformance/protocol/connection-remote.json`). Apps read that file from the
  library like any other device file. No address lookup service (n0's DNS or pkarr) is asked or published to.
- **Dialing.** An app dials the endpoint ID through the helper's relays, with its own endpoint homed on those same
  relays so the two meet on one they share (`flock-remote`). iroh then hole-punches and moves the connection to a
  direct UDP path when the two networks allow one, and stays on the relay when they don't. It also moves a connection
  between networks (Wi-Fi to mobile data).
- **What's served.** Each bidirectional QUIC stream is one HTTP/1.1 exchange, handled by the same `Api` the HTTPS port
  serves: every route, limit and token check is the same code. There is no TLS inside the stream, since the QUIC
  connection is already TLS 1.3 to the helper's key. The status page's sign-in link (`/v1/console`) isn't served over
  iroh; the status page is for the LAN.
- **Ports.** The helper binds UDP 8789 by default (`PHOTOFLOCK_REMOTE_PORT`). Publishing it from a container makes
  direct paths likelier. `PHOTOFLOCK_REMOTE_PORTMAP=on` asks the router for a mapping (UPnP, NAT-PMP, PCP); it's off
  unless asked for, because it opens a port on the user's router, and from a container on a bridge network it reaches
  Docker's gateway, not the router.

The apps look for the helper both ways at once: every home address, and iroh after a half-second head start. At home
an address wins in milliseconds; away, nothing waits out a LAN timeout.

## Relays

A relay forwards encrypted QUIC packets between two endpoints that can't reach each other directly, and helps them
find a direct path. It can't read the traffic: the connection is end-to-end TLS between the device's key and the
helper's.

**PhotoFlock's relay** is the default: `PHOTOFLOCK_REMOTE_RELAYS` unset means `https://relay.photoflock.app`. It runs
iroh's relay server and admits only endpoint IDs registered with it. The apps register their own key and the helper's
(which they read from the helper's device file). The helper never talks to that registration service, so it needs no
account, secret or setup, and a helper stays unknown to the relay until an app that can read its library registers it.
The relay asks for each connecting key, so removing a key takes effect at its next connection; if the relay can't get
an answer, it refuses (it fails closed).

**Your own relay.** Self-hosters can run iroh's relay server, n0's `iroh-relay` binary, and set
`PHOTOFLOCK_REMOTE_RELAYS` to its URL (or a comma separated list, most preferred first). The apps take the relay URLs
from the helper's device file and home their own endpoint on them, so nothing else needs configuring. Who your relay
admits is up to its own configuration; the helper's limits below hold either way.

The setting always names at least one relay: devices dial the helper through its relays, since the device file lists
no direct addresses. It takes URLs only, with no shorthand for n0's public relays, which are rate-limited and meant
for development.

## Knowing the endpoint is the server's

The device file says which endpoint ID to dial, and anyone who can write the library can change that file. So at home,
over HTTPS pinned to the certificate, an app asks the server to prove its endpoint: `POST /v1/remote-proof` with its
token and 32 random bytes of its own (`{"nonce": "<64 hex digits>"}`). The answer is
`{"endpoint": "<ID>", "signature": "<128 hex digits>"}`, an Ed25519 signature by the endpoint's key over
`photoflock-remote-proof-v1`, the helper's ID, the SHA-256 of the server's certificate and the nonce, each on its own
line. With remote access off the answer is `not-found`.

A server that answers this says `boundEnrolment` in `hello`. Once an app has seen that at home, over the pinned connection,
it should ask whatever the device file says, keep the proven ID beside its token, and from then on dial no endpoint the
server hasn't proven, nor any while the server says remote access is off. What this doesn't cover: a server too old to
answer, and an app that hasn't been home since the server learned to, still go by the device file.

## Saying which devices are allowed

A service that lets devices through to the server (a relay's admission, say) has its own list of keys to keep, and the
server already knows which devices are allowed. So the server says so in writing, and the device carries it to the
service: `POST /v1/device-proof` with its token, `{"key": "<its endpoint ID>", "nonce": "<64 hex digits>"}`. The service
chooses the nonce, so a proof is for that service and for now. The answer is `{"device": "<its ID here>", "endpoint":
"<the server's ID>", "from": "home", "signature": "<128 hex digits>"}`, an Ed25519 signature by the endpoint's key over
`photoflock-device-proof-v1`, the device's ID, the key, `from` and the nonce, each on its own line.

`from` is `home` on the home network or a VPN into it. Over remote access it's `away`, and the key must be the one the
connection was made with, so a token copied off a device gets no proof for the device's key; at home, `key` is what the
device says it is, and a service should have it sign something with it too. Without `key` the answer has no `from`, and the
signature is over `photoflock-server-proof-v1`, the device's ID and the nonce: an allowed device asked, at home.

Only an allowed device gets either (`not-approved` for one that waits, at home too); from a public address nobody does, nor
for the server's own endpoint ID. `hello` says `deviceProof` when the server answers this, which it does with remote access on. The
server contacts no service and keeps nothing about this: how long a proof is good for is up to whoever checks it.

## Security model

Remote access is the same API with the same proof of access as on the LAN ([connecting-apps.md](connecting-apps.md)):
an app needs the library's connection key to enrol, and a token for everything else. Enrolment itself is refused over
remote access: a device enrols on the home network and brings its token, which works away only once the device is
allowed (connecting-apps.md, "Allowing a device"). What remote access adds is
exposure to anyone who can reach the helper's key, which a relay or a forwarded port makes possible. Making a key costs
nothing, so the helper doesn't rely on keys being scarce:

- **Strangers get few places.** A connection that hasn't shown it's a device's (a request with a token the helper
  knows, checked before the work it asks for, or an enrolment) has 5 seconds to do so, and until then holds one of four
  strangers' places for its path.
- **Each path has its own strangers' places**, relay and direct. A relay admits only keys registered with it, so
  strangers reaching the helper directly (a forwarded or mapped port, inbound IPv6) can't take the places of devices
  coming through the relay. On a direct path, at most two strangers come from one network; on either path, at most one
  from one key.
- **Known devices skip the queue.** A key that has shown a token once is remembered, so its later connections don't
  need a stranger's place, and strangers filling them can't keep a device out. Every connection, a known key's too,
  must still show it's a device's within the grace period, and one key may have only three connections open.
- **Overall limits.** Sixteen connections at once, eight streams on each, each stream on a blocking thread with the
  HTTP server's deadlines, so a client trickling bytes can't hold a thread. A connection with no stream open is closed
  after the HTTP server's head deadline (before its first request) or idle time (after).
- **Handshakes** take places of their own, not connection slots, with a short time limit; on a direct path, at most
  two at once from one sender (an IPv4 address or an IPv6 /64), and a client whose address QUIC hasn't validated is
  asked to retry first, so a spoofed source holds nothing.
- **Post-quantum key exchange.** iroh's TLS offers the hybrid X25519MLKEM768 first (ring with a pure-Rust ML-KEM).
  Every connection between these builds negotiates it, and a test asserts it.

### Known gaps

- Remembered device keys live only in memory. After a restart, strangers reaching the helper directly can hold the
  direct path's strangers' places until each device has shown its token once, which can shut out devices whose dial
  arrives direct. The relay path, where the PhotoFlock relay admits only registered keys, is unaffected.
- Tokens aren't bound to the device's iroh key. A device proof says `away` for one used from another key, over remote
  access, for a service to weigh.
- The status page doesn't show remote access yet.

## Performance

Through a relay alone, from a home connection to a relay in the same region, connecting took about a third of a
second, a 200-thumbnail grid under a second, and originals downloaded at tens of Mbit/s. On the same LAN, iroh moves
to the direct path.

## Options not taken

- **n0's public relays**: rate-limited and for development only.
- **A relay on a serverless edge platform**: none tried could run one, or offered UDP for QUIC address discovery and
  direct paths.
- **A VPN, or port forwarding with a domain**: setup the person has to do.
