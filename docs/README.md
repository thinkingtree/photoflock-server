# Design notes

How PhotoFlock's helper works and why it's built the way it is. The [README](../README.md) is the reference for
setting it up and for every setting; these notes explain the reasoning, the trade-offs and the security model.

- [Overview](overview.md): what the helper is for, the setups it supports, and the rules it never breaks.
- [Connecting the apps](connecting-apps.md): how the Mac and iPhone apps find the helper, prove they may use it, and
  what each takes from it.
- [Signing in to the status page](status-page-sign-in.md): who may manage the helper, and how a browser proves it.
- [Writing the library through Dropbox's API](dropbox.md): the helper as its own Dropbox app, how its writes map
  onto Dropbox, and watching the Inbox for changes between passes.
- [Indexing the library from a mirror](library-mirror.md): base layers for the library and other Dropbox folders,
  with Dropbox's listing as the truth.
- [Remote access](remote-access.md): the API over iroh for apps away from home, relays (PhotoFlock's or your own), and
  how strangers are kept from crowding out devices.

The `.photoflock` library format itself, every file the PhotoFlock apps write there, is specified in
[`format/`](format/README.md), so anyone can read or write a library without the apps.
