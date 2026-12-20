//! A device's digest list: binary records, raw-DEFLATE compressed, sharded by folder.
//!
//! `PFDL`, version byte 2, then the compressed body: a varint count, and per record sorted by path: varint path length,
//! UTF-8 path, varint size (as unsigned bits), zigzag varint modification second, the 32-byte SHA-256, and an extension
//! area: a varint byte length, then entries of a tag byte, a varint length and that many bytes. Readers skip tags they
//! don't know, so a record gains a hash or a fact without a new version. Tag 1: the 32-byte Dropbox content hash.
//! Tag 2: the file's number on its volume (the inode), 8 bytes little-endian, for a file read from a local folder.

use crate::compression;
use crate::hashes::stable_hash;
use crate::FormatError;

pub const SHARD_COUNT: u64 = 32;
pub const MAGIC: &[u8; 4] = b"PFDL";
pub const VERSION: u8 = 2;
/// The extension entry holding a Dropbox content hash. Tag numbers are never reused.
pub const TAG_DROPBOX: u8 = 1;
/// The extension entry holding the file's number on its volume (its inode), as it was when it was read.
pub const TAG_FILE_NUMBER: u8 = 2;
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
    /// The file's number on its volume (its inode) when it was read, for a file read from a local folder: a reader on the
    /// same machine tells a file replaced in place (same size and second) from the one that was read.
    pub file_number: Option<u64>,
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
    encode_body_of(records.iter().collect())
}

/// `encode_body` of records held elsewhere: a writer grouping a whole list by shard needn't copy them.
pub fn encode_body_of(mut sorted: Vec<&DigestRecord>) -> Vec<u8> {
    sorted.sort_by(|a, b| crate::paths::path_order(&a.path, &b.path));
    let mut body = Vec::new();
    push_varint(sorted.len() as u64, &mut body);
    for record in sorted {
        push_varint(record.path.len() as u64, &mut body);
        body.extend_from_slice(record.path.as_bytes());
        push_varint(record.size as u64, &mut body);
        push_varint(((record.modified << 1) ^ (record.modified >> 63)) as u64, &mut body);
        body.extend_from_slice(&record.sha256);
        let mut extensions = Vec::new();
        if let Some(dropbox) = record.dropbox {
            extensions.push(TAG_DROPBOX);
            push_varint(dropbox.len() as u64, &mut extensions);
            extensions.extend_from_slice(&dropbox);
        }
        if let Some(number) = record.file_number {
            extensions.push(TAG_FILE_NUMBER);
            push_varint(8, &mut extensions);
            extensions.extend_from_slice(&number.to_le_bytes());
        }
        push_varint(extensions.len() as u64, &mut body);
        body.extend_from_slice(&extensions);
    }
    body
}

pub fn encode(records: &[DigestRecord]) -> Vec<u8> {
    encode_of(records.iter().collect())
}

/// `encode` of records held elsewhere (`encode_body_of`).
pub fn encode_of(records: Vec<&DigestRecord>) -> Vec<u8> {
    let mut data = MAGIC.to_vec();
    data.push(VERSION);
    data.extend(compression::deflate(&encode_body_of(records)));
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
        let length = reader.length()?;
        let path = String::from_utf8(reader.bytes(length)?.to_vec()).map_err(|_| FormatError::Malformed("digest list path"))?;
        let size = reader.varint()? as i64;
        let zigzag = reader.varint()?;
        let modified = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
        let sha256: [u8; 32] = reader.bytes(32)?.try_into().unwrap();
        let length = reader.length()?;
        let mut extensions = Reader { data: reader.bytes(length)?, offset: 0 };
        let (mut dropbox, mut file_number) = (None, None);
        while extensions.offset < extensions.data.len() {
            let tag = extensions.bytes(1)?[0];
            let length = extensions.length()?;
            let value = extensions.bytes(length)?;
            if tag == TAG_DROPBOX {
                dropbox = Some(value.try_into().map_err(|_| FormatError::Malformed("digest list Dropbox hash"))?);
            } else if tag == TAG_FILE_NUMBER {
                let bytes: [u8; 8] = value.try_into().map_err(|_| FormatError::Malformed("digest list file number"))?;
                file_number = Some(u64::from_le_bytes(bytes));
            }
        }
        records.push(DigestRecord { path, size, modified, sha256, dropbox, file_number });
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
    /// A varint that counts bytes.
    fn length(&mut self) -> Result<usize, FormatError> {
        usize::try_from(self.varint()?).map_err(|_| FormatError::Malformed("digest list length"))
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
