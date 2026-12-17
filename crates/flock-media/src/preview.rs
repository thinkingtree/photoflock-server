//! Previews: a photo made `long_edge` pixels on its long edge (never larger than it is), upright, as a JPEG with no
//! metadata, for a device that needs more than a grid thumbnail and less than the original (face detection, a phone
//! looking at a photo away from home).
//!
//! Where one comes from, in the grid thumbnail maker's order (`thumbnail::grid`):
//! - **A JPEG**: the file decoded at the smallest DCT scale (1/8, 1/4, 1/2) whose long edge is still at least
//!   `long_edge × MIN_SCALE`, then area-averaged down to `long_edge` when it's larger. Allowing a decode a little under
//!   `long_edge` lets a 4032 px phone photo decode at half size (2016 px) instead of whole, several times faster.
//! - **A TIFF-based RAW** (CR2, NEF, ARW, RW2, DNG): its largest embedded JPEG, made the same way; none when that's
//!   under `MIN_RAW_PREVIEW` on its long edge (a camera's small thumbnail is no better than the grid's).
//! - Anything else (HEIC, PNG, CR3, videos): none ([`Skip::Format`]).
//!
//! The pixels are turned by the photo's EXIF orientation once, before the one encode.

use crate::thumbnail::{self, Pixels, Source};

/// The long edge previews are made at unless another is asked for.
pub const EDGE: u32 = 2048;
/// The JPEG quality previews are encoded at: enough for face detection, a third the bytes of 95.
pub const QUALITY: u8 = 85;
/// A RAW's largest embedded JPEG smaller than this on its long edge makes no preview.
pub const MIN_RAW_PREVIEW: u32 = 1600;
/// The smallest a JPEG may be decoded at, as a fraction of the long edge asked for: what a DCT scale may fall short.
pub const MIN_SCALE: f64 = 0.9;

/// What a preview is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Jpeg,
    /// A TIFF-based RAW: its embedded JPEGs.
    Raw,
}

/// Why a file has no preview of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// A format the helper can't decode (HEIC, PNG, CR3, a video).
    Format,
    /// A RAW whose largest embedded JPEG is under `MIN_RAW_PREVIEW`.
    SmallPreview,
    /// Bytes that don't decode, or a JPEG that isn't gray or RGB (CMYK).
    Undecodable,
    /// Larger than the most read whole.
    TooLarge,
}

impl Skip {
    pub fn as_str(self) -> &'static str {
        match self {
            Skip::Format => "format",
            Skip::SmallPreview => "small-preview",
            Skip::Undecodable => "undecodable",
            Skip::TooLarge => "too-large",
        }
    }
}

/// A preview made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub jpeg: Vec<u8>,
    /// Its pixel size, upright.
    pub width: u32,
    pub height: u32,
    /// The pixel size of what it was made from, as stored (before orientation): the JPEG's own, or the RAW's
    /// embedded JPEG's.
    pub source_width: u32,
    pub source_height: u32,
}

/// The JPEG's pixels decoded near `long_edge`: at the smallest DCT scale at least `long_edge × MIN_SCALE` (never more
/// than stored), then made `long_edge` when larger. Its stored size too.
pub fn decode_near(jpeg: &[u8], long_edge: u32) -> Option<(Pixels, (u32, u32))> {
    let (pixels, stored) = thumbnail::decode_at_least(jpeg, |_| (long_edge as f64 * MIN_SCALE).ceil() as u32)?;
    let target = long_edge.min(stored.0.max(stored.1));
    let pixels = if pixels.width.max(pixels.height) > target { thumbnail::resize(pixels, target) } else { pixels };
    Some((pixels, stored))
}

/// The embedded JPEG a RAW's preview `long_edge` on its long edge is made from: its largest, when that's at least
/// `MIN_RAW_PREVIEW` (or `long_edge`, if smaller). A few small reads; a CR3 (not TIFF-based) has none found.
pub fn raw_preview(source: &(impl Source + ?Sized), long_edge: u32) -> Result<thumbnail::Embedded, Skip> {
    thumbnail::embedded(source)
        .into_iter()
        .max_by_key(|e| (e.width.max(e.height), e.length))
        .filter(|e| e.width.max(e.height) >= MIN_RAW_PREVIEW.min(long_edge))
        .ok_or(Skip::SmallPreview)
}

/// Makes a preview `long_edge` on its long edge, turned by `orientation`, from `source`. Nothing over `limit` bytes is
/// read whole.
pub fn make(source: &(impl Source + ?Sized), input: Input, long_edge: u32, quality: u8, orientation: u16, limit: u64) -> Result<Preview, Skip> {
    let jpeg = match input {
        Input::Jpeg => {
            if source.read_at(0, 2).as_deref() != Some(&[0xff, 0xd8][..]) {
                return Err(Skip::Undecodable);
            }
            if source.size() > limit {
                return Err(Skip::TooLarge);
            }
            source.read_at(0, source.size() as usize).ok_or(Skip::Undecodable)?
        }
        Input::Raw => {
            let largest = raw_preview(source, long_edge)?;
            if largest.length > limit {
                return Err(Skip::TooLarge);
            }
            source.read_at(largest.offset, largest.length as usize).ok_or(Skip::Undecodable)?
        }
    };
    let (pixels, (source_width, source_height)) = decode_near(&jpeg, long_edge).ok_or(Skip::Undecodable)?;
    drop(jpeg);
    let pixels = thumbnail::turn(pixels, orientation);
    let jpeg = thumbnail::encode(&pixels, quality).ok_or(Skip::Undecodable)?;
    Ok(Preview { jpeg, width: pixels.width, height: pixels.height, source_width, source_height })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thumbnail::jpeg_size;

    fn jpeg(w: u16, h: u16) -> Vec<u8> {
        let pixels: Vec<u8> = (0..w as usize * h as usize).flat_map(|i| [(i % 251) as u8, 128, 64]).collect();
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    /// A little-endian TIFF whose IFD0 points at `preview` as a JPEG strip (a CR2's), and IFD1 at `thumb`.
    fn raw(preview: &[u8], thumb: &[u8]) -> Vec<u8> {
        let mut tiff = b"II*\0\x08\0\0\0".to_vec();
        let ifd0 = 8;
        let ifd1 = ifd0 + 2 + 3 * 12 + 4;
        let data = ifd1 + 2 + 2 * 12 + 4;
        let entry = |tiff: &mut Vec<u8>, tag: u16, kind: u16, value: u32| {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&kind.to_le_bytes());
            tiff.extend_from_slice(&1u32.to_le_bytes());
            tiff.extend_from_slice(&value.to_le_bytes());
        };
        tiff.extend_from_slice(&3u16.to_le_bytes());
        entry(&mut tiff, 0x0103, 3, 6);
        entry(&mut tiff, 0x0111, 4, data as u32);
        entry(&mut tiff, 0x0117, 4, preview.len() as u32);
        tiff.extend_from_slice(&(ifd1 as u32).to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        entry(&mut tiff, 0x0201, 4, (data + preview.len()) as u32);
        entry(&mut tiff, 0x0202, 4, thumb.len() as u32);
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(preview);
        tiff.extend_from_slice(thumb);
        tiff
    }

    #[test]
    fn a_large_jpeg_is_made_the_long_edge_and_a_small_one_kept_its_size() {
        let made = make(jpeg(3000, 2000).as_slice(), Input::Jpeg, 2048, QUALITY, 1, 1 << 30).unwrap();
        assert_eq!((made.width, made.height, made.source_width, made.source_height), (2048, 1365, 3000, 2000));
        assert_eq!(jpeg_size(&made.jpeg), Some((2048, 1365)));
        let small = make(jpeg(1200, 900).as_slice(), Input::Jpeg, 2048, QUALITY, 1, 1 << 30).unwrap();
        assert_eq!((small.width, small.height), (1200, 900), "never made larger");
    }

    #[test]
    fn a_dct_scale_just_under_the_edge_is_kept_as_decoded() {
        // 4032 at half scale is 2016: within MIN_SCALE of 2048, so decoded at half and not resized.
        let made = make(jpeg(4032, 3024).as_slice(), Input::Jpeg, 2048, QUALITY, 1, 1 << 30).unwrap();
        assert_eq!((made.width, made.height), (2016, 1512));
        // 3600 at half is 1800: too small, so decoded whole and made 2048.
        let made = make(jpeg(3600, 2400).as_slice(), Input::Jpeg, 2048, QUALITY, 1, 1 << 30).unwrap();
        assert_eq!((made.width, made.height), (2048, 1365));
    }

    #[test]
    fn it_comes_upright() {
        let made = make(jpeg(3000, 2000).as_slice(), Input::Jpeg, 2048, QUALITY, 6, 1 << 30).unwrap();
        assert_eq!((made.width, made.height), (1365, 2048));
        assert_eq!((made.source_width, made.source_height), (3000, 2000), "the source's size as stored");
        assert_eq!(jpeg_size(&made.jpeg), Some((1365, 2048)));
    }

    #[test]
    fn a_raw_uses_its_largest_preview_and_none_when_that_is_small() {
        let file = raw(&jpeg(2400, 1600), &jpeg(160, 120));
        let made = make(file.as_slice(), Input::Raw, 2048, QUALITY, 8, 1 << 30).unwrap();
        assert_eq!((made.width, made.height, made.source_width), (1365, 2048, 2400));
        // A preview between MIN_RAW_PREVIEW and the edge is used at its size.
        let file = raw(&jpeg(1920, 1440), &jpeg(160, 120));
        assert_eq!(make(file.as_slice(), Input::Raw, 2048, QUALITY, 1, 1 << 30).map(|p| (p.width, p.height)), Ok((1920, 1440)));
        let file = raw(&jpeg(1280, 960), &jpeg(160, 120));
        assert_eq!(make(file.as_slice(), Input::Raw, 2048, QUALITY, 1, 1 << 30), Err(Skip::SmallPreview));
        // Asked for a smaller edge, a smaller preview will do.
        assert_eq!(make(file.as_slice(), Input::Raw, 1024, QUALITY, 1, 1 << 30).map(|p| (p.width, p.height)), Ok((1024, 768)));
        let file = raw(&jpeg(2400, 1600), &jpeg(160, 120));
        assert_eq!(make(file.as_slice(), Input::Raw, 2048, QUALITY, 1, 1000), Err(Skip::TooLarge));
    }

    #[test]
    fn junk_and_limits() {
        assert_eq!(make(b"not a photo".as_slice(), Input::Jpeg, 2048, QUALITY, 1, 1 << 30), Err(Skip::Undecodable));
        assert_eq!(make(b"not a photo".as_slice(), Input::Raw, 2048, QUALITY, 1, 1 << 30), Err(Skip::SmallPreview));
        assert_eq!(make(jpeg(100, 100).as_slice(), Input::Jpeg, 2048, QUALITY, 1, 10), Err(Skip::TooLarge));
    }
}
