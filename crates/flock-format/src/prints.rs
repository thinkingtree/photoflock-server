//! A month's image prints (`PFBP`, docs/format/browse-index.md, "Prints"): the vectors text search compares, keyed by
//! the rows' paths.

use crate::{compression, paths, vectors, FormatError};
use std::collections::BTreeMap;

pub const MAGIC: &[u8; 4] = b"PFBP";
pub const FORMAT: u8 = 1;
pub const FOLDER: &str = "prints";
pub const EXTENSION: &str = "prints";
const HEADER: usize = 8;
const INFLATE_LIMIT: u64 = 1 << 30;

/// How a file stores its vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// A float32 scale, then one signed byte per value (`vectors::encode_i8`).
    Int8,
    /// float16 values (`vectors::encode_f16`).
    Float16,
}

impl Encoding {
    pub const ALL: [Encoding; 2] = [Encoding::Int8, Encoding::Float16];

    /// The name the manifest's `printEncoding` attribute uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Encoding::Int8 => "int8",
            Encoding::Float16 => "float16",
        }
    }
    pub fn parse(text: &str) -> Option<Encoding> {
        Encoding::ALL.into_iter().find(|encoding| encoding.as_str() == text)
    }
    fn code(self) -> u8 {
        match self {
            Encoding::Int8 => 1,
            Encoding::Float16 => 2,
        }
    }
    fn from_code(code: u8) -> Option<Encoding> {
        Encoding::ALL.into_iter().find(|encoding| encoding.code() == code)
    }
    /// The bytes of one vector of `width` values.
    pub fn vector_size(self, width: usize) -> usize {
        match self {
            Encoding::Int8 => 4 + width,
            Encoding::Float16 => 2 * width,
        }
    }
    fn encode(self, values: &[f32]) -> Vec<u8> {
        match self {
            Encoding::Int8 => vectors::encode_i8(values),
            Encoding::Float16 => vectors::encode_f16(values),
        }
    }
    fn decode(self, bytes: &[u8], width: usize) -> Option<Vec<f32>> {
        match self {
            Encoding::Int8 => vectors::decode_i8(bytes, width),
            Encoding::Float16 => vectors::decode_f16(bytes).filter(|values| values.len() == width),
        }
    }
}

/// A decoded prints file.
#[derive(Clone, Debug, PartialEq)]
pub struct Prints {
    pub encoding: Encoding,
    /// Values per vector.
    pub width: usize,
    pub prints: BTreeMap<String, Vec<f32>>,
}

/// The file's bytes. Every vector must have the same width, at most 65,535 values, and no path may be longer than
/// 65,535 bytes.
pub fn encode(prints: &BTreeMap<String, Vec<f32>>, encoding: Encoding) -> Result<Vec<u8>, FormatError> {
    let width = prints.values().next().map_or(0, Vec::len);
    if width > u16::MAX as usize || prints.values().any(|vector| vector.len() != width) {
        return Err(FormatError::Malformed("prints width"));
    }
    let mut sorted: Vec<(&String, &Vec<f32>)> = prints.iter().collect();
    sorted.sort_by(|a, b| paths::path_order(a.0, b.0));
    let mut body = Vec::new();
    for (path, vector) in sorted {
        let length = u16::try_from(path.len()).map_err(|_| FormatError::Malformed("prints path"))?;
        body.extend(length.to_le_bytes());
        body.extend(path.as_bytes());
        body.extend(encoding.encode(vector));
    }
    let mut data = MAGIC.to_vec();
    data.push(FORMAT);
    data.push(encoding.code());
    data.extend((width as u16).to_le_bytes());
    data.extend(compression::deflate(&body));
    Ok(data)
}

/// Reads a prints file. A format above 1 is a newer app's and is not read; an unknown encoding or a record cut short
/// makes the file malformed.
pub fn decode(data: &[u8]) -> Result<Prints, FormatError> {
    if data.len() < HEADER || &data[..4] != MAGIC {
        return Err(FormatError::Malformed("prints header"));
    }
    if data[4] > FORMAT {
        return Err(FormatError::NewerFormat(data[4] as i64));
    }
    let encoding = Encoding::from_code(data[5]).ok_or(FormatError::Malformed("prints encoding"))?;
    let width = u16::from_le_bytes([data[6], data[7]]) as usize;
    let body = compression::inflate(&data[HEADER..], INFLATE_LIMIT).map_err(|_| FormatError::Malformed("prints body"))?;
    let size = encoding.vector_size(width);
    let mut prints = BTreeMap::new();
    let mut offset = 0;
    while offset < body.len() {
        let cut = FormatError::Malformed("prints record");
        let length = u16::from_le_bytes(body.get(offset..offset + 2).ok_or(cut.clone())?.try_into().unwrap()) as usize;
        offset += 2;
        let path = body.get(offset..offset + length).ok_or(cut.clone())?;
        offset += length;
        let bytes = body.get(offset..offset + size).ok_or(cut.clone())?;
        offset += size;
        let vector = encoding.decode(bytes, width).ok_or(cut)?;
        prints.insert(String::from_utf8_lossy(path).into_owned(), vector);
    }
    Ok(Prints { encoding, width, prints })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> BTreeMap<String, Vec<f32>> {
        BTreeMap::from([("b.jpg".to_string(), vec![0.5, -1.0]), ("a.jpg".to_string(), vec![0.0, 0.25])])
    }

    #[test]
    fn round_trips_in_both_encodings() {
        for encoding in Encoding::ALL {
            let decoded = decode(&encode(&sample(), encoding).unwrap()).unwrap();
            assert_eq!((decoded.encoding, decoded.width), (encoding, 2));
            assert_eq!(decoded.prints.keys().collect::<Vec<_>>(), ["a.jpg", "b.jpg"]);
            // float16 holds these exactly; int8 to within one step of its scale (1 / 127 here).
            for (value, expected) in decoded.prints["b.jpg"].iter().zip([0.5, -1.0]) {
                assert!((value - expected).abs() <= 1.0 / 127.0, "{encoding:?}: {value} for {expected}");
            }
        }
    }

    #[test]
    fn refuses_what_it_cant_read() {
        let mut data = encode(&sample(), Encoding::Int8).unwrap();
        assert_eq!(decode(&data[..7]), Err(FormatError::Malformed("prints header")));
        data[5] = 9;
        assert_eq!(decode(&data), Err(FormatError::Malformed("prints encoding")));
        data[4] = 2;
        assert_eq!(decode(&data), Err(FormatError::NewerFormat(2)));
        let mut short = MAGIC.to_vec();
        short.extend([1, 1, 2, 0]);
        short.extend(compression::deflate(&[3, 0, b'a', b'.', b'j', 0, 0]));
        assert_eq!(decode(&short), Err(FormatError::Malformed("prints record")));
        let uneven = BTreeMap::from([("a".to_string(), vec![1.0]), ("b".to_string(), vec![1.0, 2.0])]);
        assert_eq!(encode(&uneven, Encoding::Float16), Err(FormatError::Malformed("prints width")));
    }
}
