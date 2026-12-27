//! The helper's connection protocol: what the helper publishes in the library for devices to find and enrol with,
//! and the messages of its HTTPS API. Shared by the helper and the PhotoFlock apps, so both ends encode
//! and check every message the same way. `conformance/protocol/` holds golden files both sides test against.
//!
//! JSON uses `flock_format::json`: sorted keys, compact, integers as integers.
//!
//! **Enrolment.** The helper keeps a random secret in `helpers/<helper-id>/connect.json` (`ConnectKey`), which every
//! device that reads the library gets through its sync. A device asks the helper for a nonce (`Hello`), answers with
//! an HMAC-SHA256 of the nonce and its own ID under that secret (`enrol_proof`), and gets a token of its own back
//! (`Enrolled`). The secret itself never crosses the network. The helper replaces the secret daily and accepts the
//! one before for a grace period, so a device whose copy of `connect.json` is a sync behind still enrols.

pub mod frame;
pub mod hmac;
pub mod http1;
pub mod messages;

pub use messages::*;

/// The protocol versions this build speaks, oldest first. A helper publishes them as `protocols` (in `Hello`, `Info`
/// and its device file's `connection`), and both ends talk in the highest one they share (`match_protocols`).
pub const PROTOCOLS: &[i64] = &[1];

/// The oldest protocol this build speaks: what it writes in the single `protocol` field, for readers that predate
/// `protocols` and accept only an exact match.
pub const PROTOCOL: i64 = PROTOCOLS[0];

/// How two lists of protocols meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolMatch {
    /// The highest protocol both sides speak.
    Common(i64),
    /// None in common, and the other side's are older: it needs updating.
    TheirsOlder,
    /// None in common, and the other side's are newer: this side needs updating.
    TheirsNewer,
}

/// The highest protocol in both lists, or which side is behind when there's none. With no common protocol, the side
/// whose highest protocol is lower is the older one (an empty list counts as older).
pub fn match_protocols(ours: &[i64], theirs: &[i64]) -> ProtocolMatch {
    match theirs.iter().filter(|p| ours.contains(p)).max() {
        Some(&common) => ProtocolMatch::Common(common),
        None if theirs.iter().max() < ours.iter().max() => ProtocolMatch::TheirsOlder,
        None => ProtocolMatch::TheirsNewer,
    }
}

/// The digits of a security code: Crockford's base 32, with no I, L, O or U to misread.
const CODE_DIGITS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A certificate's fingerprint (`Connection.fingerprint`) as a code for a person to compare or type: the server's status
/// page shows it. Its first 80 bits, in four groups of four. Someone who wants a certificate of their own with the same
/// code has to try about 2^80 (1.2 * 10^24) of them, one SHA-256 each at the least: 10^13 a
/// second, a fast machine's worth, takes some 4,000 years.
/// None when it isn't a fingerprint.
pub fn security_code(fingerprint: &str) -> Option<String> {
    let bytes = flock_format::hashes::unhex(fingerprint).filter(|bytes| bytes.len() == 32)?;
    let bits = bytes[..10].iter().fold(0u128, |bits, byte| bits << 8 | u128::from(*byte));
    let code: String = (0..16).rev().map(|digit| char::from(CODE_DIGITS[(bits >> (digit * 5) & 31) as usize])).collect();
    Some((0..4).map(|group| &code[group * 4..group * 4 + 4]).collect::<Vec<_>>().join("-"))
}

/// Whether what a person typed is the security code of the certificate with `fingerprint`: letters in either case, with
/// or without its dashes or spaces, and the letters it never has read as the digits they look like.
pub fn is_security_code(typed: &str, fingerprint: &str) -> bool {
    let digits: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    security_code(fingerprint).is_some_and(|code| code.replace('-', "") == digits)
}

/// The folder under `.photoflock` the helper writes its connection files to.
pub const HELPERS_FOLDER: &str = "helpers";

/// `helpers/<id>/connect.json`: the enrolment key, present only while automatic connection is on.
pub fn connect_path(helper: &str) -> String {
    format!("{HELPERS_FOLDER}/{helper}/connect.json")
}

/// The folders a helper serves, by their role in the library: what `<folder>` names in a folder's paths. A helper
/// serves those it can reach, on its own disks or in the library's cloud account, and lists them in `Info.folders`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Folder {
    /// The Archive.
    Archive,
    /// The library's own folder, the one holding `.photoflock`.
    Library,
    /// A folder new photos arrive in, before a Mac sorts them into the library. Macs can have different ones, so there
    /// can be several: each is listed on its own, and requests name it (`paths::INBOX_QUERY`).
    Inbox,
}

impl Folder {
    pub const ALL: [Folder; 3] = [Folder::Archive, Folder::Library, Folder::Inbox];

    pub fn as_str(self) -> &'static str {
        match self {
            Folder::Archive => "archive",
            Folder::Library => "library",
            Folder::Inbox => "inbox",
        }
    }

    pub fn parse(text: &str) -> Option<Folder> {
        Folder::ALL.into_iter().find(|f| f.as_str() == text)
    }
}

/// API paths.
pub mod paths {
    use crate::Folder;

    pub const HELLO: &str = "/v1/hello";
    pub const ENROL: &str = "/v1/enrol";
    /// The devices the server knows, for an allowed one on the home network; the actions are `POST`s beside it.
    pub const DEVICES: &str = "/v1/devices";
    pub const DEVICES_ALLOW: &str = "/v1/devices/allow";
    pub const DEVICES_REMOVE: &str = "/v1/devices/remove";
    pub const DEVICES_REVIEWED: &str = "/v1/devices/reviewed";
    /// Whether a device may make changes (`DeviceEdits`).
    pub const DEVICES_EDITS: &str = "/v1/devices/edits";
    pub const INFO: &str = "/v1/info";
    /// The device's own list of the changes made on it (`EditsRequest`).
    pub const EDITS: &str = "/v1/edits";
    /// `POST /v1/thumbnails`: grid thumbnails by content (`ThumbnailsRequest`), whichever folder holds the photo.
    pub const THUMBNAILS: &str = "/v1/thumbnails";
    /// `POST /v1/previews`: previews by content (`PreviewsRequest`), whichever folder holds the photo.
    pub const PREVIEWS: &str = "/v1/previews";
    /// `POST /v1/console`: a one-time link that opens the helper's status page signed in (`ConsoleLink`).
    pub const CONSOLE: &str = "/v1/console";
    /// `POST /v1/pairing`: a one-time key another device enrols with (`PairingKey`), for a device already enrolled on
    /// the home network to pass on in a `PairingCode`.
    pub const PAIRING: &str = "/v1/pairing";
    /// `POST /v1/remote-proof`: the server's signature with its remote access key over the device's nonce
    /// (`RemoteProofRequest`, `RemoteProof`), for a device at home to learn which endpoint is the server's.
    pub const REMOTE_PROOF: &str = "/v1/remote-proof";
    /// `POST /v1/device-proof`: the server's signature, with the same key, that the device asking is allowed
    /// (`DeviceProofRequest`, `DeviceProof`), for the device to show a service that knows the endpoint.
    pub const DEVICE_PROOF: &str = "/v1/device-proof";
    /// The query item that says which Inbox a request to `/v1/inbox/…` means: its `ServedInbox.id`. Required there.
    pub const INBOX_QUERY: &str = "inbox";

    /// What a folder's own paths ask for: `/v1/<folder>/<route>`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FolderRoute {
        /// `GET /v1/<folder>/listing?after=<cursor>&limit=<n>`: a page of its photos (`ListingPage`).
        Listing,
        /// `GET|HEAD /v1/<folder>/original?path=<percent-encoded relative path>`, with `Range` honoured.
        Original,
        /// `GET /v1/<folder>/preview?path=<percent-encoded relative path>`: a RAW's largest embedded JPEG.
        Preview,
        /// `GET /v1/library/data-listing?after=<cursor>&limit=<n>`: a page of the library's `.photoflock` files
        /// (`DataPage`). The library folder only.
        DataListing,
        /// `GET /v1/library/data?path=<percent-encoded path in .photoflock>`: one of them, as it is now. The library
        /// folder only.
        Data,
    }

    impl FolderRoute {
        pub const ALL: [FolderRoute; 5] =
            [FolderRoute::Listing, FolderRoute::Original, FolderRoute::Preview, FolderRoute::DataListing, FolderRoute::Data];

        pub fn as_str(self) -> &'static str {
            match self {
                FolderRoute::Listing => "listing",
                FolderRoute::Original => "original",
                FolderRoute::Preview => "preview",
                FolderRoute::DataListing => "data-listing",
                FolderRoute::Data => "data",
            }
        }

        /// Whether a folder has this route: `.photoflock` is the library's only.
        pub fn serves(self, folder: Folder) -> bool {
            folder == Folder::Library || !matches!(self, FolderRoute::DataListing | FolderRoute::Data)
        }
    }

    /// The path of a folder's route.
    pub fn folder(folder: Folder, route: FolderRoute) -> String {
        format!("/v1/{}/{}", folder.as_str(), route.as_str())
    }

    /// The folder and route a path names, if it names one of a folder's routes.
    pub fn parse_folder(path: &str) -> Option<(Folder, FolderRoute)> {
        let (folder, route) = path.strip_prefix("/v1/")?.split_once('/')?;
        let folder = Folder::parse(folder)?;
        let route = FolderRoute::ALL.into_iter().find(|r| r.as_str() == route)?;
        route.serves(folder).then_some((folder, route))
    }
}

/// Why a message couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(pub String);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

pub type Result<T> = std::result::Result<T, ProtocolError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_highest_shared_protocol_wins() {
        assert_eq!(match_protocols(&[1, 2, 3], &[2, 3, 4]), ProtocolMatch::Common(3));
        assert_eq!(match_protocols(&[1], &[1]), ProtocolMatch::Common(1));
        assert_eq!(match_protocols(&[2, 3], &[3, 1]), ProtocolMatch::Common(3), "order doesn't matter");
    }

    #[test]
    fn with_none_shared_the_side_with_the_lower_highest_is_behind() {
        assert_eq!(match_protocols(&[2, 3], &[1]), ProtocolMatch::TheirsOlder);
        assert_eq!(match_protocols(&[1], &[2, 3]), ProtocolMatch::TheirsNewer);
        assert_eq!(match_protocols(&[1, 3], &[2]), ProtocolMatch::TheirsOlder, "a gap: their highest is below ours");
        assert_eq!(match_protocols(&[2], &[1, 3]), ProtocolMatch::TheirsNewer);
        assert_eq!(match_protocols(&[1], &[]), ProtocolMatch::TheirsOlder);
    }

    #[test]
    fn folder_paths_round_trip() {
        for folder in Folder::ALL {
            for route in paths::FolderRoute::ALL {
                let path = paths::folder(folder, route);
                assert_eq!(paths::parse_folder(&path), route.serves(folder).then_some((folder, route)), "{path}");
            }
        }
        assert_eq!(paths::folder(Folder::Archive, paths::FolderRoute::Listing), "/v1/archive/listing");
        assert_eq!(paths::parse_folder("/v1/archive/data"), None, "the Archive has no .photoflock");
        assert_eq!(paths::parse_folder("/v1/inbox/data"), None, "nor has an Inbox");
        assert_eq!(paths::parse_folder("/v1/other/listing"), None);
        assert_eq!(paths::parse_folder("/v1/listing"), None);
        assert_eq!(paths::parse_folder("/v1/archive/listing/more"), None);
    }

    #[test]
    fn the_single_field_is_the_oldest() {
        assert_eq!(PROTOCOL, *PROTOCOLS.iter().min().unwrap());
        assert!(PROTOCOLS.windows(2).all(|w| w[0] < w[1]), "oldest first, no repeats");
    }
}
