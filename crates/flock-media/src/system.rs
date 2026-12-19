//! Pictures made by the Mac's own frameworks, for what this crate can't cut a JPEG from: HEIC, PNG, CR3 and other RAWs
//! with no TIFF structure, and videos. ImageIO reads pictures (the bytes the caller read, so a file is opened only as
//! the caller opens it) and AVFoundation reads a video's frame from its path. Each comes out upright (the file's own
//! orientation, or a video's track transform, applied) and no larger than asked, as a JPEG.
//!
//! Only built on macOS: on Linux the NAS's own thumbnails stand in (`photoflock-server`'s `thumbs.rs`).

use objc2_av_foundation::{AVAssetImageGenerator, AVURLAsset};
use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFMutableData, CFNumber, CFRetained, CFString, CFType, CGSize};
use objc2_core_graphics::CGImage;
use objc2_core_media::CMTime;
use objc2_foundation::{NSString, NSURL};
use objc2_image_io::{
    kCGImageDestinationLossyCompressionQuality, kCGImagePropertyOrientation, kCGImagePropertyPixelHeight, kCGImagePropertyPixelWidth,
    kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailFromImageIfAbsent, kCGImageSourceCreateThumbnailWithTransform,
    kCGImageSourceShouldCache, kCGImageSourceThumbnailMaxPixelSize, CGImageDestination, CGImageSource,
};
use std::path::Path;

/// A picture made here: an upright JPEG and its size, the orientation that made it upright (the file's own, which a
/// caller whose photo is turned otherwise, by a sidecar, turns by the difference), and the size of what it was made
/// from as stored, when known.
#[derive(Debug)]
pub struct Picture {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The EXIF orientation applied, 1 when none was.
    pub applied: u16,
    /// The image's own pixel size, before orientation: nil for a video.
    pub source: Option<(u32, u32)>,
}

/// A picture of the image in `bytes` (any format ImageIO reads: HEIC, PNG, RAWs…), upright by its own orientation, at
/// most `long_edge` on its long edge (never larger than the image), as a JPEG of `quality` (0–100). An embedded preview
/// at least that large is used when there is one (a RAW's), so a RAW isn't decoded whole for a thumbnail. Nil when
/// ImageIO can't read it.
pub fn image(bytes: Vec<u8>, long_edge: u32, quality: u8) -> Option<Picture> {
    objc2::rc::autoreleasepool(|_| {
        // ImageIO keeps its own copy for as long as it needs it (its sources and images may outlive this call's view of
        // them); the caller's is let go at once, so the bytes are held once.
        let data = CFData::from_bytes(&bytes);
        drop(bytes);
        let no_cache = dictionary(&[(unsafe { kCGImageSourceShouldCache }, CFBoolean::new(false).as_ref())]);
        let source = unsafe { CGImageSource::with_data(&data, Some(no_cache.as_opaque())) }?;
        if unsafe { source.count() } == 0 {
            return None;
        }
        let properties = unsafe { source.properties_at_index(0, Some(no_cache.as_opaque())) };
        let property = |key: &CFString| -> Option<i64> {
            let properties = properties.as_ref()?;
            // SAFETY: ImageIO's properties are keyed by strings.
            let properties: &CFDictionary<CFString, CFType> = unsafe { properties.cast_unchecked() };
            properties.get(key)?.downcast::<CFNumber>().ok()?.as_i64()
        };
        let applied = property(unsafe { kCGImagePropertyOrientation }).and_then(|o| u16::try_from(o).ok()).filter(|o| (1..=8).contains(o));
        let source_size = property(unsafe { kCGImagePropertyPixelWidth })
            .zip(property(unsafe { kCGImagePropertyPixelHeight }))
            .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)));
        let edge = CFNumber::new_i32(long_edge.min(i32::MAX as u32) as i32);
        let thumbnail = |from_image: &CFString| {
            let options = dictionary(&[
                (from_image, CFBoolean::new(true).as_ref()),
                (unsafe { kCGImageSourceCreateThumbnailWithTransform }, CFBoolean::new(true).as_ref()),
                (unsafe { kCGImageSourceShouldCache }, CFBoolean::new(false).as_ref()),
                (unsafe { kCGImageSourceThumbnailMaxPixelSize }, edge.as_ref()),
            ]);
            unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }
        };
        // An embedded preview large enough (or the whole image when it isn't larger): else the image decoded.
        let wanted = |image: &CGImage| {
            let long = CGImage::width(Some(image)).max(CGImage::height(Some(image)));
            long >= long_edge as usize || source_size.is_some_and(|(w, h)| long >= w.max(h) as usize)
        };
        let image = thumbnail(unsafe { kCGImageSourceCreateThumbnailFromImageIfAbsent })
            .filter(|i| wanted(i))
            .or_else(|| thumbnail(unsafe { kCGImageSourceCreateThumbnailFromImageAlways }))?;
        let (jpeg, width, height) = jpeg(&image, quality)?;
        Some(Picture { jpeg, width, height, applied: applied.unwrap_or(1), source: source_size })
    })
}

/// A picture of the video at `path`: its frame a second in (or halfway through a shorter one; the nearest key frame,
/// so a short clip's may be its first), turned by its track's transform, at most `long_edge` on its long edge, as a
/// JPEG of `quality`. Nil when AVFoundation can't read it.
///
/// AVFoundation's synchronous calls block the calling thread until the frame is made: call this only from a worker
/// thread, never the main thread or an async executor.
pub fn video(path: &Path, long_edge: u32, quality: u8) -> Option<Picture> {
    objc2::rc::autoreleasepool(|_| {
        let path = NSString::from_str(path.to_str()?);
        let url = NSURL::fileURLWithPath(&path);
        let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) };
        let generator = unsafe { AVAssetImageGenerator::assetImageGeneratorWithAsset(&asset) };
        let edge = long_edge as f64;
        unsafe {
            generator.setAppliesPreferredTrackTransform(true);
            generator.setMaximumSize(CGSize { width: edge, height: edge });
        }
        #[allow(deprecated)]
        let duration = unsafe { asset.duration() };
        let seconds = if duration.timescale > 0 { duration.value as f64 / duration.timescale as f64 } else { 0.0 };
        let at = unsafe { CMTime::with_seconds((seconds / 2.0).clamp(0.0, 1.0), 600) };
        #[allow(deprecated)]
        let image = unsafe { generator.copyCGImageAtTime_actualTime_error(at, std::ptr::null_mut()) }.ok()?;
        let (jpeg, width, height) = jpeg(&image, quality)?;
        Some(Picture { jpeg, width, height, applied: 1, source: None })
    })
}

/// `image` as a JPEG of `quality`, with its size.
fn jpeg(image: &CGImage, quality: u8) -> Option<(Vec<u8>, u32, u32)> {
    let (width, height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    if width == 0 || height == 0 {
        return None;
    }
    let out = CFMutableData::new(None, 0)?;
    let kind = CFString::from_static_str("public.jpeg");
    let destination = unsafe { CGImageDestination::with_data(&out, &kind, 1, None) }?;
    let quality = CFNumber::new_f64(f64::from(quality.min(100)) / 100.0);
    let properties = dictionary(&[(unsafe { kCGImageDestinationLossyCompressionQuality }, quality.as_ref())]);
    unsafe { destination.add_image(image, Some(properties.as_opaque())) };
    if !unsafe { destination.finalize() } {
        return None;
    }
    let jpeg = CFData::to_vec(&out);
    Some((jpeg, u32::try_from(width).ok()?, u32::try_from(height).ok()?))
}

fn dictionary(pairs: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
    let keys: Vec<&CFString> = pairs.iter().map(|(k, _)| *k).collect();
    let values: Vec<&CFType> = pairs.iter().map(|(_, v)| *v).collect();
    CFDictionary::from_slices(&keys, &values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg_of(width: u32, height: u32) -> Vec<u8> {
        let pixels = vec![120u8; (width * height * 3) as usize];
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, width as u16, height as u16, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    /// `jpeg` with an EXIF orientation.
    pub(crate) fn oriented(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut tiff = b"MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
        tiff.extend_from_slice(&orientation.to_be_bytes());
        tiff.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn makes_a_picture_upright_and_says_by_what() {
        let picture = image(oriented(&jpeg_of(800, 600), 6), 400, 80).expect("a picture");
        assert_eq!((picture.width, picture.height), (300, 400), "turned a quarter");
        assert_eq!(picture.applied, 6);
        assert_eq!(picture.source, Some((800, 600)), "as stored");
        let plain = image(jpeg_of(800, 600), 400, 80).expect("a picture");
        assert_eq!((plain.applied, plain.source), (1, Some((800, 600))));
    }

    #[test]
    fn makes_a_picture_no_larger_than_asked_or_than_the_image() {
        let picture = image(jpeg_of(800, 600), 384, 80).expect("a picture");
        assert_eq!((picture.width, picture.height), (384, 288));
        assert_eq!(crate::thumbnail::jpeg_size(&picture.jpeg), Some((384, 288)));
        let small = image(jpeg_of(200, 100), 384, 80).expect("a picture");
        assert_eq!((small.width, small.height), (200, 100));
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format/photos").join(name)
    }

    #[test]
    fn makes_pictures_of_heic_png_and_video() {
        for name in ["offset.heic", "undated.png"] {
            let picture = image(std::fs::read(fixture(name)).unwrap(), 64, 80).unwrap_or_else(|| panic!("{name}"));
            assert!(picture.width.max(picture.height) <= 64, "{name}");
            assert_eq!(crate::thumbnail::jpeg_size(&picture.jpeg), Some((picture.width, picture.height)), "{name}");
        }
        let picture = video(&fixture("creationdate.mov"), 64, 80).expect("a frame");
        assert!(picture.width.max(picture.height) <= 64 && picture.width > 0);
    }

    #[test]
    fn reads_nothing_from_what_isnt_a_picture() {
        assert!(image(b"not a picture at all".to_vec(), 384, 80).is_none());
        assert!(video(Path::new("/nonexistent/clip.mov"), 384, 80).is_none());
    }
}
