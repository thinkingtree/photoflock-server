//! The compression the apps write: raw DEFLATE (RFC 1951), no zlib header or checksum.

use flate2::read::{DeflateDecoder, DeflateEncoder};
use flate2::Compression;
use std::io::Read;

/// The settings that reproduce the Mac's bytes: zlib's level 5 with its default window, memory level and strategy (Apple
/// documents `COMPRESSION_ZLIB` as zlib level 5, and the golden files confirm it, the large ones included). C zlib, linked statically, writes the
/// same bytes, so the helper's shards are byte-identical to the Mac's for the same rows, which the conformance tests check.
pub const LEVEL: u32 = 5;

pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    DeflateEncoder::new(data, Compression::new(LEVEL)).read_to_end(&mut out).expect("deflating memory can't fail");
    out
}

/// Inflates at most `limit` bytes, so a damaged or hostile file can't exhaust memory.
pub fn inflate(data: &[u8], limit: u64) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    DeflateDecoder::new(data).take(limit + 1).read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "inflated past the limit"));
    }
    Ok(out)
}
