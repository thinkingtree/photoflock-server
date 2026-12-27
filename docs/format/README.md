# The `.photoflock` library format

A PhotoFlock library is a folder of photos with a `.photoflock` folder at its top. Every device that uses the library
reads and writes that folder: what it knows about each photo, the library's settings, and what each device has
published for the others. Nothing in it is hidden behind an app. These pages describe every file the PhotoFlock apps
write there, byte for byte, so anyone can read a library, or write a tool that works beside the apps, without them.

PhotoFlock promises that the data is yours. This reference is how that promise is kept: your photos are plain files in
plain folders, and everything PhotoFlock adds to them is described here.

## License

Anyone may read, write and implement this format, freely, for any purpose. These pages are covered by this
repository's license (MIT OR Apache-2.0, at your choice). The format itself carries no restrictions: no patents are
claimed on it, and no permission is needed to use it. The test files in `conformance/` are under the same license.

## Pages

1. [Folder layout](layout.md): every file and folder under `.photoflock/`, and who writes it.
2. [JSON, envelopes and dates](envelopes.md): how JSON is spelled, the envelope every settings file is wrapped in,
   dates and time zones, conflicted copies and the trash.
3. [Library, collection and devices](devices.md): `library.json`, `collection.json`, device files, IDs, how devices
   agree on an Archive ID, activity, batch claims and the helper's connection files.
4. [Settings and records](settings.md): templates, categories, places, people, faces, photo metadata (ratings,
   captions, keywords, favorites), photo boxes, saved searches, books, cards, links to
   shared boxes, books and cards, print orders, snapshots and designs. Changes made on phones have
   [a page of their own](phone-edits.md).
5. [Manifests, writing and leases](writing.md): manifested folders, hash-named and numbered files, write-then-rename,
   the manifest-last rule, writer leases.
6. [Facts](facts.md): each device's `facts/` folder: digest lists and scan result packs (faces, subjects, image
   prints, aesthetics, captions, OCR text, perceptual hashes).
7. [The browse index](browse-index.md): month shards of rows, every row field, image prints, layers.
8. [Encodings and hashes](encodings.md): varints, raw DEFLATE, float16 and int8 vectors, SHA-256, Dropbox's content
   hash, OneDrive's QuickXorHash, the stable short hash, and how a photo's date is read.
9. [Versions and compatibility](versions.md): every format number, and what a reader must ignore or tolerate.
10. [Read a library in 10 minutes](walkthrough.md): a worked example using the files in `conformance/format/`,
    decoding real shards byte by byte.

## Who writes what

- **The Mac app** writes nearly everything: settings, records, its own device file, its facts, and the browse indexes
  `index/<id>/`.
- **The iPhone app** reads. It writes nothing in `.photoflock` that this reference describes.
- **The helper** in this repository writes its own device file, its own `facts/<helper-id>/` (digest lists only),
  `helpers/<helper-id>/`, and browse index base layers `index/<id>.base/`. Nothing else.

The Mac app is the reference: where this repository's Rust and the Mac app differ, these pages say what is on disk and
note the difference.

## Reference code and test files

- `crates/flock-format` reads and writes the format's files, with no I/O: manifests, envelopes, leases,
  digest lists, row shards, image prints, float16 and int8 vectors, dates, hashes (OneDrive's QuickXorHash included)
  and PhotoFlock's JSON spelling; and the settings values a reader needs to show a library (people, folder templates,
  categories, companion folders), and a browse index's listing: its attributes and which months changed since a
  reader last read them.
- `crates/flock-store` holds the writing rules (write-then-rename, manifests, leases).
- `crates/flock-media` holds the rules for making a row from a photo's bytes.
- `conformance/format/golden/` holds files the Mac app wrote from the values in `conformance/format/inputs/`.
  `conformance/format/rust-output/` is a whole `.photoflock` the helper wrote from the photos in
  `conformance/format/photos/`, which the Mac app's tests read back. `cargo test -p flock-format` checks the Rust
  against the goldens byte for byte.

## Words used here

- **Device**: a Mac, a phone or a helper using the library. Each has a device ID.
- **The library** (or **the Organized library**): the folder that holds `.photoflock`, and the photos under it.
- **An Archive**: a second photo folder a Mac keeps outside the library, typically on a NAS. It has its own Archive
  ID, which Macs agree on through samples of its files.
- **A root**: a folder whose photos a file describes: the library, an Archive, or another folder of the library's
  cloud account. Photo paths are relative to their root, `/` between folders, with no leading `/`.
- **Must, should, may**: as in RFC 2119. A rule a reader breaks makes it misread a library; a rule a writer breaks
  makes the apps misread what it wrote.
- **Not verified**: marks a statement these pages couldn't confirm against both the code and the test files.
