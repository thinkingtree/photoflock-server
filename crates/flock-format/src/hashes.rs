//! The hashes PhotoFlock records for a file's bytes, and its stable short hash.

use sha2::{Digest, Sha256};

/// Lowercase hex of bytes.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    text
}

/// The bytes of lowercase or uppercase hex; nil for anything else.
pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// A 32-byte digest from hex.
pub fn digest(text: &str) -> Option<[u8; 32]> {
    unhex(text)?.try_into().ok()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// FNV-1a, 64-bit, over UTF-8 bytes: the apps' stable hash.
pub fn stable_hash(text: &str) -> u64 {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        value = (value ^ *byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    value
}

/// Dropbox's `content_hash`: SHA-256 of the concatenated SHA-256s of each 4 MiB block.
#[derive(Clone)]
pub struct DropboxContentHasher {
    overall: Sha256,
    block: Sha256,
    bytes_in_block: usize,
}

impl DropboxContentHasher {
    pub const BLOCK_SIZE: usize = 4 * 1024 * 1024;

    pub fn new() -> Self {
        Self { overall: Sha256::new(), block: Sha256::new(), bytes_in_block: 0 }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let take = (Self::BLOCK_SIZE - self.bytes_in_block).min(data.len());
            self.block.update(&data[..take]);
            self.bytes_in_block += take;
            data = &data[take..];
            if self.bytes_in_block == Self::BLOCK_SIZE {
                self.finish_block();
            }
        }
    }

    fn finish_block(&mut self) {
        let block = std::mem::replace(&mut self.block, Sha256::new());
        self.overall.update(block.finalize());
        self.bytes_in_block = 0;
    }

    pub fn finalize(mut self) -> [u8; 32] {
        if self.bytes_in_block > 0 {
            self.finish_block();
        }
        self.overall.finalize().into()
    }
}

impl Default for DropboxContentHasher {
    fn default() -> Self {
        Self::new()
    }
}

/// OneDrive's `quickXorHash` (docs/format/encodings.md, "OneDrive's QuickXorHash"): byte `i` is XORed into a 160-bit
/// register at bit `(11 × i) mod 160`, and the length, as 8 little-endian bytes, into its last 8 bytes.
///
/// A byte's bit position depends only on its position modulo 160 (11 × 160 is a whole number of turns), so bytes are
/// XORed into 160 columns as they arrive and shifted into the register once, at the end.
#[derive(Clone)]
pub struct QuickXorHasher {
    columns: [u8; Self::WIDTH],
    length: u64,
}

impl QuickXorHasher {
    pub const BYTE_COUNT: usize = 20;
    const WIDTH: usize = 160;
    const SHIFT: usize = 11;

    pub fn new() -> Self {
        Self { columns: [0; Self::WIDTH], length: 0 }
    }

    pub fn update(&mut self, data: &[u8]) {
        let mut column = (self.length % Self::WIDTH as u64) as usize;
        for byte in data {
            self.columns[column] ^= byte;
            column = if column + 1 == Self::WIDTH { 0 } else { column + 1 };
        }
        self.length += data.len() as u64;
    }

    pub fn finalize(&self) -> [u8; Self::BYTE_COUNT] {
        let mut register = [0u8; Self::BYTE_COUNT];
        for (column, byte) in self.columns.iter().enumerate().filter(|(_, byte)| **byte != 0) {
            let bit = column * Self::SHIFT % Self::WIDTH;
            let (index, offset) = (bit / 8, bit % 8);
            register[index] ^= byte << offset;
            if offset > 0 {
                register[(index + 1) % Self::BYTE_COUNT] ^= byte >> (8 - offset);
            }
        }
        for (i, byte) in self.length.to_le_bytes().iter().enumerate() {
            register[Self::BYTE_COUNT - 8 + i] ^= byte;
        }
        register
    }

    pub fn of(data: &[u8]) -> [u8; Self::BYTE_COUNT] {
        let mut hasher = Self::new();
        hasher.update(data);
        hasher.finalize()
    }
}

impl Default for QuickXorHasher {
    fn default() -> Self {
        Self::new()
    }
}

/// SHA-256 and Dropbox's content hash of the same bytes, in one pass.
#[derive(Clone, Default)]
pub struct ContentHasher {
    sha: Sha256,
    dropbox: DropboxContentHasher,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentHashes {
    pub sha256: [u8; 32],
    pub dropbox: [u8; 32],
}

impl ContentHasher {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn update(&mut self, data: &[u8]) {
        self.sha.update(data);
        self.dropbox.update(data);
        self.bytes += data.len() as u64;
    }
    pub fn finalize(self) -> ContentHashes {
        ContentHashes { sha256: self.sha.finalize().into(), dropbox: self.dropbox.finalize() }
    }
    pub fn of(data: &[u8]) -> ContentHashes {
        let mut hasher = Self::new();
        hasher.update(data);
        hasher.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_xor_matches_the_spec_examples() {
        let thousand: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        for (data, expected) in [
            (&b""[..], "0000000000000000000000000000000000000000"),
            (b"a", "6100000000000000000000000100000000000000"),
            (b"abc", "6110c31800000000000000000300000000000000"),
            (&thousand, "29ba617290a89576f5ff75a6f79d2f533797d5eb"),
        ] {
            assert_eq!(hex(&QuickXorHasher::of(data)), expected);
        }
        // Fed in pieces that straddle the 160 columns, it's the same hash.
        let mut hasher = QuickXorHasher::new();
        for piece in thousand.chunks(157) {
            hasher.update(piece);
        }
        assert_eq!(hex(&hasher.finalize()), "29ba617290a89576f5ff75a6f79d2f533797d5eb");
    }

    #[test]
    fn empty_file_hashes() {
        let hashes = ContentHasher::of(b"");
        assert_eq!(hex(&hashes.sha256), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        // No blocks: the SHA-256 of zero bytes, per Dropbox's definition.
        assert_eq!(hashes.dropbox, hashes.sha256);
    }
}
