//! Binary answers that carry many items (`/v1/thumbnails`, `/v1/previews`): each item is a 4-byte big-endian length and its bytes, in
//! the order asked; length 0 means the helper has none for it.

use crate::{ProtocolError, Result};

/// The largest item a frame may carry (a grid thumbnail is tens of KB).
pub const MAX_ITEM: usize = 16 << 20;

pub fn encode<T: AsRef<[u8]>>(items: &[Option<T>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.iter().map(|i| 4 + i.as_ref().map_or(0, |b| b.as_ref().len())).sum());
    for item in items {
        let bytes = item.as_ref().map_or(&[][..], |b| b.as_ref());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

/// The items of a frame: None where the helper had nothing.
pub fn decode(data: &[u8]) -> Result<Vec<Option<Vec<u8>>>> {
    let mut items = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let head = data.get(at..at + 4).ok_or_else(|| ProtocolError("frame: cut off in a length".into()))?;
        let length = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        at += 4;
        if length > MAX_ITEM {
            return Err(ProtocolError("frame: item too large".into()));
        }
        let body = data.get(at..at + length).ok_or_else(|| ProtocolError("frame: cut off in an item".into()))?;
        items.push((length > 0).then(|| body.to_vec()));
        at += length;
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let items = vec![Some(b"ab".to_vec()), None, Some(vec![1u8; 5])];
        assert_eq!(decode(&encode(&items)).unwrap(), items);
        assert_eq!(decode(&[]).unwrap(), Vec::<Option<Vec<u8>>>::new());
    }

    #[test]
    fn refuses_cut_off_frames() {
        assert!(decode(&[0, 0, 0]).is_err());
        assert!(decode(&[0, 0, 0, 3, 1]).is_err());
        assert!(decode(&[0xff, 0xff, 0xff, 0xff]).is_err());
    }
}
