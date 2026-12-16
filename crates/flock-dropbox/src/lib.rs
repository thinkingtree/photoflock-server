//! A library's `.photoflock` folder in Dropbox, read and written through Dropbox's API: for a NAS helper that has the
//! photos but no synced copy of the library.
//!
//! - [`client`]: the HTTP API (download, upload, delete, list, and a folder's changes through a cursor and a long
//!   poll), with the access token refreshed as it runs out and retries when Dropbox asks for them (429, 5xx).
//! - [`oauth`]: connecting an account on a machine with no browser: the code flow with PKCE and no redirect, where the
//!   person pastes the code Dropbox shows them. The app's key is public; there's no app secret.
//! - [`watch`]: watching one folder for changes through a cursor and a long poll, with Dropbox's backoff and reset.
//! - [`store`]: `DropboxStore`, a `flock_store::Store` over a folder in Dropbox, so the helper's writers (manifested
//!   folders, leases, its device file) work on it unchanged.

pub mod client;
pub mod oauth;
pub mod store;
pub mod watch;

pub use client::{Client, Endpoints, Metadata, Poll, WriteMode};
pub use oauth::Pkce;
pub use store::DropboxStore;

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Dropbox refused the helper's access for good (the token was revoked, or the app disconnected): only connecting
    /// the account again helps.
    Unauthorized(String),
    /// Nothing at the path (or one of its folders).
    NotFound,
    /// Something is at the path already, or it's no longer the revision named (Dropbox's `conflict`, and only that).
    Conflict(String),
    /// A folder where a file was asked for, or a file where a folder was.
    WrongKind(String),
    /// Dropbox couldn't be reached, or kept asking to wait (429, 5xx) past the retries.
    Unavailable(String),
    /// Any other refusal: the status and Dropbox's summary of it.
    Refused(u16, String),
    /// An answer that isn't what Dropbox's API says it sends.
    Malformed(String),
    /// A folder's cursor is no longer valid (Dropbox's `reset`): take a fresh one, and read the folder again, since
    /// changes may have been missed.
    Reset,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unauthorized(why) => write!(f, "Dropbox refused the helper's access ({why}): connect Dropbox again"),
            Error::NotFound => write!(f, "not found in Dropbox"),
            Error::Conflict(why) => write!(f, "Dropbox: conflict ({why})"),
            Error::WrongKind(why) => write!(f, "Dropbox: not that kind of item ({why})"),
            Error::Unavailable(why) => write!(f, "Dropbox unavailable: {why}"),
            Error::Refused(status, why) => write!(f, "Dropbox refused ({status}): {why}"),
            Error::Malformed(why) => write!(f, "Dropbox answered unexpectedly: {why}"),
            Error::Reset => write!(f, "Dropbox reset the folder's cursor"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Base64 without padding, URL-safe alphabet (RFC 4648 §5), as PKCE wants.
pub(crate) fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// Percent-encodes everything but RFC 3986's unreserved characters, for a query string or a form body.
pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// JSON for an HTTP header (`Dropbox-API-Arg`): every character past `~` escaped as `\uXXXX`, as Dropbox asks.
pub(crate) fn header_json(json: &flock_format::json::Json) -> String {
    let compact = json.to_compact();
    let mut out = String::with_capacity(compact.len());
    for c in compact.chars() {
        if (c as u32) < 0x7f {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_format::json::ObjectBuilder;

    #[test]
    fn base64url_matches_rfc_4648() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(b"foob"), "Zm9vYg");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn percent_encoding_keeps_unreserved_only() {
        assert_eq!(percent_encode("a b/c~d_é"), "a%20b%2Fc~d_%C3%A9");
    }

    #[test]
    fn header_json_escapes_past_ascii() {
        let json = ObjectBuilder::new().set("path", "/Fotos/Café 📷").build();
        assert_eq!(header_json(&json), "{\"path\":\"/Fotos/Caf\\u00e9 \\ud83d\\udcf7\"}");
    }
}
