//! What kind of file a name's extension says, and the names a scan skips.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Raw,
    Video,
    Sidecar,
}

const SIDECARS: [&str; 3] = ["xmp", "aae", "thm"];
const IMAGES: [&str; 12] = ["jpg", "jpeg", "heic", "heif", "png", "tif", "tiff", "gif", "bmp", "webp", "avif", "jxl"];
const VIDEOS: [&str; 7] = ["mov", "mp4", "m4v", "3gp", "avi", "mpeg", "mpg"];
pub const RAWS: [&str; 11] = ["cr2", "cr3", "nef", "nrw", "arw", "raf", "rw2", "orf", "dng", "pef", "srw"];

/// The kind of a file with this extension, from the list the Mac and the phone share. The Mac also asks the system's type
/// registry about extensions not on the list; Linux has no such registry, so those files are skipped here.
pub fn kind_of_extension(ext: &str) -> Option<MediaKind> {
    let ext = ext.to_ascii_lowercase();
    let ext = ext.as_str();
    if SIDECARS.contains(&ext) {
        Some(MediaKind::Sidecar)
    } else if IMAGES.contains(&ext) {
        Some(MediaKind::Image)
    } else if VIDEOS.contains(&ext) {
        Some(MediaKind::Video)
    } else if RAWS.contains(&ext) {
        Some(MediaKind::Raw)
    } else {
        None
    }
}

/// The kind of the file at a path, by its extension; nil without one.
pub fn kind_of_path(path: &str) -> Option<MediaKind> {
    match crate::paths::extension(path) {
        "" => None,
        ext => kind_of_extension(ext),
    }
}

/// The kind of a photo or video at a path; nil for a sidecar or anything else.
pub fn photo_kind_of_path(path: &str) -> Option<MediaKind> {
    kind_of_path(path).filter(|kind| *kind != MediaKind::Sidecar)
}

/// Names a system or NAS adds, lowercased.
const SYSTEM_NAMES: [&str; 12] = [
    ".ds_store",
    "thumbs.db",
    "ehthumbs.db",
    "ehthumbs_vista.db",
    "desktop.ini",
    ".localized",
    "icon\r",
    "__macosx",
    "@eadir",
    "#recycle",
    "#snapshot",
    "@recycle",
];

/// Whether a scan skips a file or folder of this name: hidden, or added by a system or NAS.
pub fn is_ignored_name(name: &str) -> bool {
    name.starts_with('.') || SYSTEM_NAMES.contains(&name.to_lowercase().as_str())
}

/// Whether a `/`-separated relative path is, or is inside, an ignored name.
pub fn path_is_ignored(path: &str) -> bool {
    path.split('/').any(|part| !part.is_empty() && is_ignored_name(part))
}
