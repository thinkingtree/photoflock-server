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
    kCGImageDestinationLossyCompressionQuality, kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailWithTransform,
    kCGImageSourceShouldCache, kCGImageSourceThumbnailMaxPixelSize, CGImageDestination, CGImageSource,
};
use std::path::Path;

/// A picture made here: an upright JPEG and its size.
#[derive(Debug)]
pub struct Picture {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// A picture of the image in `bytes` (any format ImageIO reads: HEIC, PNG, RAWs…), upright, at most `long_edge` on its
/// long edge (never larger than the image), as a JPEG of `quality` (0–100). Nil when ImageIO can't read it.
pub fn image(bytes: &[u8], long_edge: u32, quality: u8) -> Option<Picture> {
    objc2::rc::autoreleasepool(|_| {
        let data = CFData::from_bytes(bytes);
        let no_cache = dictionary(&[(unsafe { kCGImageSourceShouldCache }, CFBoolean::new(false).as_ref())]);
        let source = unsafe { CGImageSource::with_data(&data, Some(no_cache.as_opaque())) }?;
        if unsafe { source.count() } == 0 {
            return None;
        }
        let edge = CFNumber::new_i32(long_edge.min(i32::MAX as u32) as i32);
        let options = dictionary(&[
            (unsafe { kCGImageSourceCreateThumbnailFromImageAlways }, CFBoolean::new(true).as_ref()),
            (unsafe { kCGImageSourceCreateThumbnailWithTransform }, CFBoolean::new(true).as_ref()),
            (unsafe { kCGImageSourceShouldCache }, CFBoolean::new(false).as_ref()),
            (unsafe { kCGImageSourceThumbnailMaxPixelSize }, edge.as_ref()),
        ]);
        let image = unsafe { source.thumbnail_at_index(0, Some(options.as_opaque())) }?;
        jpeg(&image, quality)
    })
}

/// A picture of the video at `path`: its frame a second in (or halfway through a shorter one), turned by its track's
/// transform, at most `long_edge` on its long edge, as a JPEG of `quality`. Nil when AVFoundation can't read it.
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
        jpeg(&image, quality)
    })
}

/// `image` as a JPEG of `quality`, with its size.
fn jpeg(image: &CGImage, quality: u8) -> Option<Picture> {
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
    Some(Picture { jpeg, width: u32::try_from(width).ok()?, height: u32::try_from(height).ok()? })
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

    #[test]
    fn makes_a_picture_no_larger_than_asked_or_than_the_image() {
        let picture = image(&jpeg_of(800, 600), 384, 80).expect("a picture");
        assert_eq!((picture.width, picture.height), (384, 288));
        assert_eq!(crate::thumbnail::jpeg_size(&picture.jpeg), Some((384, 288)));
        let small = image(&jpeg_of(200, 100), 384, 80).expect("a picture");
        assert_eq!((small.width, small.height), (200, 100));
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format/photos").join(name)
    }

    #[test]
    fn makes_pictures_of_heic_png_and_video() {
        for name in ["offset.heic", "undated.png"] {
            let picture = image(&std::fs::read(fixture(name)).unwrap(), 64, 80).unwrap_or_else(|| panic!("{name}"));
            assert!(picture.width.max(picture.height) <= 64, "{name}");
            assert_eq!(crate::thumbnail::jpeg_size(&picture.jpeg), Some((picture.width, picture.height)), "{name}");
        }
        let picture = video(&fixture("creationdate.mov"), 64, 80).expect("a frame");
        assert!(picture.width.max(picture.height) <= 64 && picture.width > 0);
    }

    #[test]
    fn reads_nothing_from_what_isnt_a_picture() {
        assert!(image(b"not a picture at all", 384, 80).is_none());
        assert!(video(Path::new("/nonexistent/clip.mov"), 384, 80).is_none());
    }
}
