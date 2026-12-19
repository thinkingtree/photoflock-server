//! Grid thumbnails and previews from a photo's bytes, so a device needn't read the original: an embedded preview found
//! by byte offsets (EXIF IFD1, a TIFF-based RAW's embedded JPEG), or a reduced-size JPEG decode (DCT scaling) resized
//! to the grid's long edge and re-encoded. Pixels are kept as stored: `upright` turns a thumbnail by the photo's EXIF
//! orientation.

use jpeg_decoder::{Decoder, PixelFormat};
use std::io::Cursor;

/// Bytes read by position: a file (read only where asked, so a 200 MB RAW costs a few small reads and its preview),
/// or bytes already in memory.
pub trait Source {
    fn size(&self) -> u64;
    /// `len` bytes at `offset`, or nil past the end or on a read error.
    fn read_at(&self, offset: u64, len: usize) -> Option<Vec<u8>>;
}

impl Source for [u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        let start = usize::try_from(offset).ok()?;
        self.get(start..start.checked_add(len)?).map(<[u8]>::to_vec)
    }
}

#[cfg(unix)]
impl Source for std::fs::File {
    fn size(&self) -> u64 {
        self.metadata().map(|m| m.len()).unwrap_or(0)
    }
    fn read_at(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        if offset.checked_add(len as u64)? > self.size() {
            return None;
        }
        let mut buffer = vec![0u8; len];
        self.read_exact_at(&mut buffer, offset).ok()?;
        Some(buffer)
    }
}

/// As the facts' reader (`crate::Source`): the file's position is put back after.
#[cfg(windows)]
impl Source for std::fs::File {
    fn size(&self) -> u64 {
        self.metadata().map(|m| m.len()).unwrap_or(0)
    }
    fn read_at(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        if offset.checked_add(len as u64)? > self.size() {
            return None;
        }
        let data = crate::Source::read_at(self, offset, len).ok()?;
        (data.len() == len).then_some(data)
    }
}

/// How much of a JPEG's start is read to find its EXIF block, and of an embedded JPEG's start to find its size.
const HEAD: usize = 128 * 1024;

fn u16_of(b: &[u8], le: bool) -> u16 {
    if le {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    }
}
fn u32_of(b: &[u8], le: bool) -> u32 {
    if le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    }
}

/// The JPEG streams a TIFF structure (starting at `base` in the source) points at: IFD1's thumbnail, RW2's
/// JpgFromRaw, and strips stored as JPEG (CR2's IFD0 preview). As (start, length) in the source.
fn tiff_jpegs(source: &(impl Source + ?Sized), base: u64) -> Vec<(u64, u64)> {
    let mut found = Vec::new();
    let Some(head) = source.read_at(base, 8) else { return found };
    let le = match &head[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return found,
    };
    let mut ifd = u32_of(&head[4..], le);
    let mut seen = 0;
    while ifd != 0 && seen < 8 {
        seen += 1;
        let at = base + ifd as u64;
        let Some(count) = source.read_at(at, 2).map(|b| u16_of(&b, le) as usize) else { break };
        let Some(entries) = source.read_at(at + 2, count * 12 + 4) else { break };
        let (mut thumb, mut thumb_len, mut strip, mut strip_len, mut jpeg_compression) = (None, None, None, None, false);
        for entry in entries[..count * 12].as_chunks::<12>().0 {
            let (tag, kind, n, value) = (u16_of(entry, le), u16_of(&entry[2..], le), u32_of(&entry[4..], le), u32_of(&entry[8..], le));
            let short = if kind == 3 { u16_of(&entry[8..], le) as u32 } else { value };
            match tag {
                0x0103 => jpeg_compression = matches!(short, 6 | 7),
                0x0201 => thumb = Some(value),
                0x0202 => thumb_len = Some(value),
                0x0111 if n == 1 => strip = Some(short),
                0x0117 if n == 1 => strip_len = Some(short),
                // RW2's JpgFromRaw: an undefined-type value holding a whole JPEG.
                0x002e if kind == 7 => found.push((base + value as u64, n as u64)),
                _ => {}
            }
        }
        if let (Some(o), Some(l)) = (thumb, thumb_len) {
            found.push((base + o as u64, l as u64));
        }
        if let (true, Some(o), Some(l)) = (jpeg_compression, strip, strip_len) {
            found.push((base + o as u64, l as u64));
        }
        ifd = u32_of(&entries[count * 12..], le);
    }
    let size = source.size();
    found.retain(|&(o, l)| l > 4 && o.checked_add(l).is_some_and(|end| end <= size) && source.read_at(o, 2).as_deref() == Some(&[0xff, 0xd8][..]));
    found
}

/// The EXIF block in the start of a JPEG, as the offset of its TIFF header.
fn jpeg_exif(d: &[u8]) -> Option<u64> {
    let mut i = 2usize;
    while i + 4 <= d.len() && d[i] == 0xff {
        let marker = d[i + 1];
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        if marker == 0xe1 && d.get(i + 4..i + 10) == Some(b"Exif\0\0") {
            return Some(i as u64 + 10);
        }
        if marker == 0xda {
            break;
        }
        i += 2 + len;
    }
    None
}

/// An embedded JPEG: where it is, and its pixel size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Embedded {
    pub offset: u64,
    pub length: u64,
    pub width: u32,
    pub height: u32,
}

/// The embedded JPEGs of a JPEG or a TIFF-based RAW, largest first, found with a few small reads.
pub fn embedded(source: &(impl Source + ?Sized)) -> Vec<Embedded> {
    let Some(start) = source.read_at(0, HEAD.min(source.size() as usize)) else { return Vec::new() };
    let spans = if start.starts_with(&[0xff, 0xd8]) {
        jpeg_exif(&start).map(|base| tiff_jpegs(source, base)).unwrap_or_default()
    } else {
        // TIFF-based RAWs (CR2, NEF, ARW; RW2's "IIU" magic needs no special case: only the byte order is read).
        tiff_jpegs(source, 0)
    };
    let mut found: Vec<Embedded> = spans
        .into_iter()
        .filter_map(|(offset, length)| {
            let head = source.read_at(offset, (length as usize).min(HEAD))?;
            let (width, height) = jpeg_size(&head)?;
            Some(Embedded { offset, length, width, height })
        })
        .collect();
    found.sort_by_key(|e| std::cmp::Reverse(e.length));
    found
}

/// The largest embedded JPEG's bytes, if it's at most `limit` long: a RAW's preview.
pub fn preview(source: &(impl Source + ?Sized), limit: u64) -> Option<Vec<u8>> {
    let largest = embedded(source).into_iter().next().filter(|e| e.length <= limit)?;
    source.read_at(largest.offset, largest.length as usize)
}

/// A JPEG's pixel size from its frame header.
pub fn jpeg_size(d: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    while i + 9 <= d.len() && d[i] == 0xff {
        let marker = d[i + 1];
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        // Baseline, extended and progressive only: a RAW's lossless JPEG (SOF3) is its sensor data, not a preview.
        if matches!(marker, 0xc3 | 0xc5..=0xc7 | 0xcb | 0xcd..=0xcf) {
            return None;
        }
        if matches!(marker, 0xc0..=0xc2 | 0xc9 | 0xca) {
            let h = u16::from_be_bytes([d[i + 5], d[i + 6]]) as u32;
            let w = u16::from_be_bytes([d[i + 7], d[i + 8]]) as u32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

/// Decoded pixels: rows of `channels` bytes a pixel (1: gray, 3: RGB).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pixels {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub channels: usize,
}

/// A JPEG's pixels, decoded at the smallest DCT scale at least the size `at_least` asks for (given the stored size),
/// or nil for one that doesn't decode or isn't gray or RGB (CMYK).
fn decode_with(jpeg: &[u8], at_least: impl FnMut(u32, u32) -> (u32, u32)) -> Option<Pixels> {
    let mut decoder = Decoder::new(Cursor::new(jpeg));
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let mut at_least = at_least;
    let (rw, rh) = at_least(info.width as u32, info.height as u32);
    let (sw, sh) = decoder.scale(rw.clamp(1, u16::MAX as u32) as u16, rh.clamp(1, u16::MAX as u32) as u16).ok()?;
    let data = decoder.decode().ok()?;
    let channels = match decoder.info()?.pixel_format {
        PixelFormat::L8 => 1,
        PixelFormat::RGB24 => 3,
        _ => return None,
    };
    Some(Pixels { data, width: sw as u32, height: sh as u32, channels })
}

/// A JPEG's pixels made `long_edge` on their long edge (never larger than stored): decoded at the smallest DCT scale
/// that still covers it, then area-averaged down.
pub fn decode_scaled(jpeg: &[u8], long_edge: u32) -> Option<Pixels> {
    let (pixels, (w, h)) = decode_at_least(jpeg, |_| long_edge)?;
    Some(resize(pixels, long_edge.min(w.max(h))))
}

/// `pixels` area-averaged down so their long edge is `target` (as they are when it already is).
pub fn resize(pixels: Pixels, target: u32) -> Pixels {
    let (sw, sh) = (pixels.width, pixels.height);
    let (ow, oh) = ((sw * target / sw.max(sh)).max(1), (sh * target / sw.max(sh)).max(1));
    let data = area_resize(&pixels.data, sw, sh, pixels.channels, ow, oh);
    Pixels { data, width: ow, height: oh, channels: pixels.channels }
}

/// A JPEG's pixels at the smallest DCT scale whose long edge is at least what `long_edge` asks for, given the stored
/// long edge (and never more than stored), as decoded: not resized. With the stored size.
pub fn decode_at_least(jpeg: &[u8], long_edge: impl Fn(u32) -> u32) -> Option<(Pixels, (u32, u32))> {
    let mut stored = (0, 0);
    let pixels = decode_with(jpeg, |w, h| {
        stored = (w, h);
        let long = w.max(h);
        let target = long_edge(long).clamp(1, long.max(1));
        ((w * target).div_ceil(long), (h * target).div_ceil(long))
    })?;
    Some((pixels, stored))
}

/// A JPEG's pixels at its full size.
pub fn decode(jpeg: &[u8]) -> Option<Pixels> {
    decode_with(jpeg, |w, h| (w, h))
}

/// Pixels encoded as a baseline JPEG at `quality`, with no metadata.
pub fn encode(pixels: &Pixels, quality: u8) -> Option<Vec<u8>> {
    let mut encoded = Vec::with_capacity(48 * 1024);
    let color = if pixels.channels == 1 { jpeg_encoder::ColorType::Luma } else { jpeg_encoder::ColorType::Rgb };
    let (w, h) = (u16::try_from(pixels.width).ok()?, u16::try_from(pixels.height).ok()?);
    jpeg_encoder::Encoder::new(&mut encoded, quality).encode(&pixels.data, w, h, color).ok()?;
    Some(encoded)
}

/// A `long_edge` thumbnail of a JPEG: decoded at the smallest DCT scale that still covers it, area-averaged down,
/// encoded at `quality`.
pub fn make(jpeg: &[u8], long_edge: u32, quality: u8) -> Option<(Vec<u8>, u32, u32)> {
    let pixels = decode_scaled(jpeg, long_edge)?;
    Some((encode(&pixels, quality)?, pixels.width, pixels.height))
}

/// A stored pixel size as EXIF `orientation` shows it: 5–8 swap width and height.
pub fn upright_size((width, height): (u32, u32), orientation: u16) -> (u32, u32) {
    if (5..=8).contains(&orientation) {
        (height, width)
    } else {
        (width, height)
    }
}

/// Pixels turned by EXIF `orientation` (2–8; anything else gives them back as they are).
pub fn turn(pixels: Pixels, orientation: u16) -> Pixels {
    if !(2..=8).contains(&orientation) {
        return pixels;
    }
    let (w, h, c) = (pixels.width as usize, pixels.height as usize, pixels.channels);
    let swaps = orientation >= 5;
    let (ow, oh) = if swaps { (h, w) } else { (w, h) };
    let mut out = vec![0u8; w * h * c];
    for y in 0..h {
        for x in 0..w {
            // Where the stored pixel (x, y) shows, as EXIF defines each orientation.
            let (dx, dy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                _ => (y, w - 1 - x),
            };
            let (from, to) = ((y * w + x) * c, (dy * ow + dx) * c);
            out[to..to + c].copy_from_slice(&pixels.data[from..from + c]);
        }
    }
    Pixels { data: out, width: ow as u32, height: oh as u32, channels: c }
}

/// The orientation that turns an image already turned by EXIF `applied` as EXIF `wanted` would turn the stored one:
/// for a picture made upright by the file's own orientation when a sidecar says otherwise.
pub fn relative_orientation(applied: u16, wanted: u16) -> u16 {
    // Each orientation as the matrix taking stored (x, y) to shown, about the centre.
    fn matrix(o: u16) -> [i8; 4] {
        match o {
            2 => [-1, 0, 0, 1],
            3 => [-1, 0, 0, -1],
            4 => [1, 0, 0, -1],
            5 => [0, 1, 1, 0],
            6 => [0, -1, 1, 0],
            7 => [0, -1, -1, 0],
            8 => [0, 1, -1, 0],
            _ => [1, 0, 0, 1],
        }
    }
    let (a, b) = (matrix(wanted), matrix(applied));
    // wanted × applied⁻¹ (an orthogonal matrix's inverse is its transpose).
    let t = [b[0], b[2], b[1], b[3]];
    let product = [a[0] * t[0] + a[1] * t[2], a[0] * t[1] + a[1] * t[3], a[2] * t[0] + a[3] * t[2], a[2] * t[1] + a[3] * t[3]];
    (1..=8).find(|&o| matrix(o) == product).unwrap_or(1)
}

/// `jpeg` turned by EXIF `orientation` (2–8; anything else gives it back as it is), encoded at `quality`.
pub fn upright(jpeg: &[u8], orientation: u16, quality: u8) -> Option<Vec<u8>> {
    if !(2..=8).contains(&orientation) {
        return Some(jpeg.to_vec());
    }
    encode(&turn(decode(jpeg)?, orientation), quality)
}

fn area_resize(src: &[u8], sw: u32, sh: u32, c: usize, ow: u32, oh: u32) -> Vec<u8> {
    if (sw, sh) == (ow, oh) {
        return src.to_vec();
    }
    let mut out = vec![0u8; (ow * oh) as usize * c];
    for y in 0..oh {
        let (y0, y1) = ((y * sh / oh) as usize, (((y + 1) * sh).div_ceil(oh)).min(sh) as usize);
        for x in 0..ow {
            let (x0, x1) = ((x * sw / ow) as usize, (((x + 1) * sw).div_ceil(ow)).min(sw) as usize);
            let mut sum = [0u32; 3];
            for yy in y0..y1 {
                let row = yy * sw as usize * c;
                for xx in x0..x1 {
                    for k in 0..c {
                        sum[k] += src[row + xx * c + k] as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)).max(1) as u32;
            let o = (y as usize * ow as usize + x as usize) * c;
            for k in 0..c {
                out[o + k] = (sum[k] / n) as u8;
            }
        }
    }
    out
}

/// The grid's long edge in pixels (the same as the Mac's grid thumbnails).
pub const GRID_EDGE: u32 = 384;
/// The JPEG quality thumbnails are made at.
pub const QUALITY: u8 = 80;

/// A grid thumbnail for a photo: an embedded preview when one is between `long_edge` and twice it (sent as it is),
/// else made from the largest embedded JPEG (a RAW's) or, for a JPEG, the file itself. Nothing over `limit` bytes is
/// read whole.
pub fn grid(source: &(impl Source + ?Sized), long_edge: u32, quality: u8, limit: u64) -> Option<Vec<u8>> {
    let previews = embedded(source);
    let read = |e: &Embedded| source.read_at(e.offset, e.length as usize);
    if let Some(fits) = previews.iter().find(|e| e.length <= limit && (long_edge..=long_edge * 2).contains(&e.width.max(e.height))) {
        return read(fits);
    }
    let whole = source.read_at(0, 2).as_deref() == Some(&[0xff, 0xd8][..]);
    let data = if whole {
        (source.size() <= limit).then(|| source.read_at(0, source.size() as usize)).flatten()?
    } else {
        previews.first().filter(|e| e.length <= limit).and_then(read)?
    };
    make(&data, long_edge, quality).map(|(b, _, _)| b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upright_turns_by_exif_orientation() {
        // 4×2, its left half dark and its right half light: orientation 6 (turn clockwise) puts the dark half on top.
        let mut pixels = Vec::new();
        for _y in 0..2 {
            for x in 0..4 {
                let v = if x < 2 { 0u8 } else { 255 };
                pixels.extend([v, v, v]);
            }
        }
        let mut stored = Vec::new();
        jpeg_encoder::Encoder::new(&mut stored, 100).encode(&pixels, 4, 2, jpeg_encoder::ColorType::Rgb).unwrap();
        assert_eq!(upright(&stored, 1, 90).unwrap(), stored);
        let turned = upright(&stored, 6, 100).unwrap();
        let mut decoder = Decoder::new(Cursor::new(&turned));
        let out = decoder.decode().unwrap();
        let info = decoder.info().unwrap();
        assert_eq!((info.width, info.height), (2, 4));
        let c = if info.pixel_format == PixelFormat::L8 { 1 } else { 3 };
        assert!(out[0] < 64, "top dark");
        assert!(out[(3 * 2) * c] > 192, "bottom light");
        // 8 (counter-clockwise) puts the light half on top.
        let turned = upright(&stored, 8, 100).unwrap();
        let out = Decoder::new(Cursor::new(&turned)).decode().unwrap();
        assert!(out[0] > 192);
    }

    #[test]
    fn the_relative_orientation_turns_one_turned_picture_into_another() {
        // 3×2 distinct pixels: turned by `applied`, then by the relative turn, it's as turned by `wanted`.
        let stored = Pixels { data: (0..6).collect(), width: 3, height: 2, channels: 1 };
        for applied in 1..=8 {
            for wanted in 1..=8 {
                let relative = relative_orientation(applied, wanted);
                assert_eq!(turn(turn(stored.clone(), applied), relative), turn(stored.clone(), wanted), "{applied} → {wanted}: {relative}");
            }
        }
        assert_eq!(relative_orientation(6, 6), 1);
        assert_eq!(relative_orientation(1, 6), 6);
    }

    fn jpeg(w: u16, h: u16) -> Vec<u8> {
        let pixels: Vec<u8> = (0..w as usize * h as usize).flat_map(|i| [(i % 251) as u8, 128, 64]).collect();
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    #[test]
    fn a_large_jpeg_is_made_small() {
        let thumb = grid(jpeg(1600, 1200).as_slice(), GRID_EDGE, QUALITY, 1 << 30).unwrap();
        assert_eq!(jpeg_size(&thumb), Some((384, 288)));
    }

    #[test]
    fn a_small_jpeg_is_not_made_larger() {
        let thumb = grid(jpeg(200, 100).as_slice(), GRID_EDGE, QUALITY, 1 << 30).unwrap();
        assert_eq!(jpeg_size(&thumb), Some((200, 100)));
    }

    #[test]
    fn junk_gives_nothing() {
        assert!(grid(b"not a photo".as_slice(), GRID_EDGE, QUALITY, 1 << 30).is_none());
        assert!(grid([0xff, 0xd8, 0xff].as_slice(), GRID_EDGE, QUALITY, 1 << 30).is_none());
        // IFD offsets past the end, or so large they'd overflow, find nothing.
        assert!(embedded(b"II*\0\xff\xff\xff\xff".as_slice()).is_empty());
        assert!(embedded(b"II*\0\x08\0\0\0\x01\0\x11\x01\x04\0\x01\0\0\0\xff\xff\xff\xff\0\0\0\0".as_slice()).is_empty());
    }

    #[test]
    fn a_raws_preview_is_read_alone_and_only_under_the_limit() {
        // A little-endian TIFF whose IFD0 points at a JPEG strip, like a CR2's preview.
        let preview = jpeg(800, 600);
        let mut tiff = b"II*\0\x08\0\0\0".to_vec();
        let at = 8 + 2 + 3 * 12 + 4;
        tiff.extend_from_slice(&3u16.to_le_bytes());
        for (tag, kind, value) in [(0x0103u16, 3u16, 6u32), (0x0111, 4, at as u32), (0x0117, 4, preview.len() as u32)] {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&kind.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&value.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&preview);
        let found = embedded(tiff.as_slice());
        assert_eq!(found, vec![Embedded { offset: at as u64, length: preview.len() as u64, width: 800, height: 600 }]);
        assert_eq!(super::preview(tiff.as_slice(), 1 << 20), Some(preview.clone()));
        assert_eq!(super::preview(tiff.as_slice(), 100), None);
        assert_eq!(jpeg_size(&grid(tiff.as_slice(), GRID_EDGE, QUALITY, 1 << 20).unwrap()), Some((384, 288)));
        assert!(grid(tiff.as_slice(), GRID_EDGE, QUALITY, 100).is_none(), "nothing over the limit is read");
    }
}
