//! A device's digest list: binary records, raw-DEFLATE compressed, sharded by folder.
//!
//! `PFDL`, version byte 1, then the compressed body: a varint count, and per record sorted by path: varint path length,
//! UTF-8 path, varint size (as unsigned bits), zigzag varint modification second, a flags byte (bit 0: a Dropbox hash
//! follows), the 32-byte SHA-256, and the 32-byte Dropbox hash when flagged.

use crate::compression;
use crate::hashes::stable_hash;
use crate::FormatError;

pub const SHARD_COUNT: u64 = 32;
pub const MAGIC: &[u8; 4] = b"PFDL";
pub const VERSION: u8 = 1;
pub const EXTENSION: &str = "digests";
/// Inflated bodies past this are damage (a shard of a million records is about 80 MB).
const INFLATE_LIMIT: u64 = 512 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DigestRecord {
    /// Relative to the folder the list is for (an Archive, or the Organized library), `/` between folders.
    pub path: String,
    pub size: i64,
    /// Modification time, whole seconds since 1970, rounded down.
    pub modified: i64,
    pub sha256: [u8; 32],
    pub dropbox: Option<[u8; 32]>,
}

/// The shard a path's record goes in: FNV-1a of its folder (everything before the last `/`), mod 32.
pub fn shard_of(path: &str) -> u64 {
    let folder = path.rfind('/').map(|i| &path[..i]).unwrap_or("");
    stable_hash(folder) % SHARD_COUNT
}

fn push_varint(value: u64, out: &mut Vec<u8>) {
    let mut value = value;
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The body before compression: what both sides must agree on byte for byte.
pub fn encode_body(records: &[DigestRecord]) -> Vec<u8> {
    let mut sorted: Vec<&DigestRecord> = records.iter().collect();
    sorted.sort_by(|a, b| crate::paths::path_order(&a.path, &b.path));
    let mut body = Vec::new();
    push_varint(sorted.len() as u64, &mut body);
    for record in sorted {
        push_varint(record.path.len() as u64, &mut body);
        body.extend_from_slice(record.path.as_bytes());
        push_varint(record.size as u64, &mut body);
        push_varint(((record.modified << 1) ^ (record.modified >> 63)) as u64, &mut body);
        body.push(record.dropbox.is_some() as u8);
        body.extend_from_slice(&record.sha256);
        if let Some(dropbox) = record.dropbox {
            body.extend_from_slice(&dropbox);
        }
    }
    body
}

pub fn encode(records: &[DigestRecord]) -> Vec<u8> {
    let mut data = MAGIC.to_vec();
    data.push(VERSION);
    data.extend(compression::deflate(&encode_body(records)));
    data
}

pub fn decode(data: &[u8]) -> Result<Vec<DigestRecord>, FormatError> {
    if data.len() <= MAGIC.len() || &data[..4] != MAGIC || data[4] != VERSION {
        return Err(FormatError::Malformed("digest list header"));
    }
    let body = compression::inflate(&data[5..], INFLATE_LIMIT).map_err(|_| FormatError::Malformed("digest list body"))?;
    let mut reader = Reader { data: &body, offset: 0 };
    let count = reader.varint()?;
    let mut records = Vec::with_capacity(count.min(1_000_000) as usize);
    for _ in 0..count {
        let length = reader.varint()? as usize;
        let path = String::from_utf8(reader.bytes(length)?.to_vec()).map_err(|_| FormatError::Malformed("digest list path"))?;
        let size = reader.varint()? as i64;
        let zigzag = reader.varint()?;
        let modified = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
        let flags = reader.bytes(1)?[0];
        let sha256: [u8; 32] = reader.bytes(32)?.try_into().unwrap();
        let dropbox = if flags & 1 == 1 { Some(reader.bytes(32)?.try_into().unwrap()) } else { None };
        records.push(DigestRecord { path, size, modified, sha256, dropbox });
    }
    Ok(records)
}

struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> Result<&'a [u8], FormatError> {
        let end = self.offset.checked_add(count).filter(|end| *end <= self.data.len()).ok_or(FormatError::Malformed("digest list"))?;
        let slice = &self.data[self.offset..end];
        self.offset = end;
        Ok(slice)
    }
    fn varint(&mut self) -> Result<u64, FormatError> {
        let mut value: u64 = 0;
        let mut shift = 0;
        loop {
            if shift >= 64 {
                return Err(FormatError::Malformed("digest list varint"));
            }
            let byte = self.bytes(1)?[0];
            value |= ((byte & 0x7f) as u64) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
            shift += 7;
        }
    }
}
