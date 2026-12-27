//! What depends on the system the server runs on, decided here and only here: the kind its device file says by
//! default, whether it makes pictures with the system's own frameworks, and whether a folder is on its own disks. A NAS
//! (Linux, in a container) has none of the extras; a Mac has all of them. Another system adds its arm to each.

#[cfg(target_os = "macos")]
use crate::photos::{self, WHOLE_READ_LIMIT};
use crate::thumbs::Wanted;
use flock_format::library::HelperKind;
use flock_format::media_kind::MediaKind;
use flock_media::thumbnail;
use std::path::Path;

/// The kind a server says it is when `PHOTOFLOCK_DEVICE_KIND` doesn't say.
pub fn default_kind() -> HelperKind {
    if cfg!(target_os = "macos") {
        HelperKind::Mac
    } else if cfg!(windows) {
        HelperKind::Windows
    } else {
        HelperKind::Nas
    }
}

/// Whether previews are made (`generate`) unless `PHOTOFLOCK_PREVIEWS` says otherwise: wherever there are no NAS
/// thumbnails to reuse, a Mac (which makes pictures with its frameworks) and Windows (which makes them from JPEGs and
/// TIFF-based RAWs only, so far).
pub const GENERATES_PREVIEWS: bool = MAKES_PICTURES || cfg!(windows);

/// Whether this build makes pictures with the system's frameworks ([`picture`]): only on a Mac. Where it does, there
/// are no NAS thumbnails to reuse, so previews are made by default.
pub const MAKES_PICTURES: bool = cfg!(target_os = "macos");

/// Whether [`picture`] can make one of a `kind`: anything the Mac's frameworks read, and on Linux a video when there's
/// an `ffmpeg` to run (`crate::ffmpeg`).
pub fn makes_picture_of(kind: MediaKind) -> bool {
    MAKES_PICTURES || (kind == MediaKind::Video && crate::ffmpeg::program().is_some())
}

/// A picture made by the system's frameworks, upright as the catalog says the photo is.
#[derive(Debug)]
pub struct Picture {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// What it was made from as stored (before orientation), when known.
    pub source: Option<(u32, u32)>,
    /// The orientation it's upright by: the catalog's when it knows the photo's, else the one the frameworks applied.
    pub orientation: u16,
}

/// A picture of `wanted` (open as `file`): on a Mac by its own frameworks (`flock_media::system`), ImageIO from the
/// open file's bytes, AVFoundation from a video at the path the open file resolves to (checked to be the same file
/// before and after, so never another file through a link swapped in); on Linux a video's frame by `ffmpeg`. Upright
/// by `wanted.orientation` when the catalog read one: what was applied (the file's own) is turned by the difference, so
/// a RAW's sidecar counts. At most `long_edge` on its long edge. Nil for what can't be read here, or once `stopped`
/// says so (a video's frame takes a while).
pub fn picture(file: &std::fs::File, wanted: &Wanted, long_edge: u32, quality: u8, stopped: &dyn Fn() -> bool) -> Option<Picture> {
    // The JPEG, its size, the orientation applied making it, and what it was made from as stored.
    #[cfg(target_os = "macos")]
    let (jpeg, width, height, applied, source) = {
        use std::io::Read;
        let _ = stopped;
        let made = match wanted.kind {
            MediaKind::Video => {
                let path = photos::path_of(file)?;
                let same = || photos::same_file(file, &path);
                if !same() {
                    return None;
                }
                let made = flock_media::system::video(&path, long_edge, quality)?;
                same().then_some(made)?
            }
            _ => {
                let mut data = Vec::new();
                let mut reader = file.try_clone().ok()?;
                std::io::Seek::rewind(&mut reader).ok()?;
                reader.take(WHOLE_READ_LIMIT + 1).read_to_end(&mut data).ok()?;
                if data.len() as u64 > WHOLE_READ_LIMIT {
                    return None;
                }
                flock_media::system::image(data, long_edge, quality)?
            }
        };
        (made.jpeg, made.width, made.height, made.applied, made.source)
    };
    // A video's frame, made upright by its own rotation.
    #[cfg(not(target_os = "macos"))]
    let (jpeg, width, height, applied, source) = {
        if wanted.kind != MediaKind::Video {
            return None;
        }
        let jpeg = crate::ffmpeg::frame(file, long_edge, quality, stopped)?;
        let (width, height) = thumbnail::jpeg_size(&jpeg)?;
        (jpeg, width, height, 1, None)
    };
    // An orientation the catalog couldn't read (a CR3's or a PNG's own) leaves the one applied standing.
    let orientation = if wanted.orientation_known { wanted.orientation } else { applied };
    let turn = thumbnail::relative_orientation(applied, orientation);
    if turn == 1 {
        return Some(Picture { jpeg, width, height, source, orientation });
    }
    let jpeg = thumbnail::upright(&jpeg, turn, quality)?;
    let (width, height) = thumbnail::jpeg_size(&jpeg)?;
    Some(Picture { jpeg, width, height, source, orientation })
}

/// Whether something is mounted at a folder itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mount {
    /// Nothing: an ordinary folder, or none.
    None,
    /// From another disk than the folder around it.
    OtherDisk,
    /// From the same disk as the folder around it, as when a container is given both a library's photos and, on its own,
    /// the `.photoflock` inside them.
    SameDisk(Mounted),
}

/// What's mounted: a folder's path on its disk, and the disk's name, which can change when the machine restarts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mounted {
    pub folder: String,
    pub disk: String,
}

/// What's mounted at `folder` itself. One from another disk shows by its device number; one from the same disk only in
/// the kernel's list of mounts (Linux). Elsewhere nothing mounts part of a disk over itself for the helper, and on
/// Windows nothing is mounted for it at all. Without that list (no `/proc`), one from the same disk isn't seen.
pub fn mount_at(folder: &Path) -> Mount {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(own), Some(Ok(around))) = (std::fs::metadata(folder), folder.parent().map(std::fs::metadata)) else { return Mount::None };
        if own.dev() != around.dev() {
            return Mount::OtherDisk;
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let listed = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        if let Some(mounted) = folder.canonicalize().ok().and_then(|full| listed_mount(&listed, full.as_os_str().as_bytes())) {
            return Mount::SameDisk(mounted);
        }
    }
    #[cfg(windows)]
    let _ = folder;
    Mount::None
}

/// What Linux's `mountinfo` lists as mounted at `folder` (the last, which is the one seen): each line's fourth field is
/// the folder on its disk, the fifth where it's mounted, with a space, tab, newline or backslash in it written as a
/// backslash and three octal digits, and the disk is the second after a lone `-`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn listed_mount(mountinfo: &[u8], folder: &[u8]) -> Option<Mounted> {
    let unescaped = |field: &[u8]| {
        let mut path = Vec::with_capacity(field.len());
        let mut rest = field;
        while let Some((&first, after)) = rest.split_first() {
            match after {
                [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', after @ ..] if first == b'\\' => {
                    path.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                    rest = after;
                }
                _ => {
                    path.push(first);
                    rest = after;
                }
            }
        }
        path
    };
    let line = mountinfo
        .split(|b| *b == b'\n')
        .map(|line| line.split(|b| *b == b' ').collect::<Vec<_>>())
        .rfind(|fields| fields.get(4).is_some_and(|at| unescaped(at) == folder))?;
    let disk = line.iter().skip(6).skip_while(|field| **field != b"-").nth(2).copied().unwrap_or_default();
    Some(Mounted { folder: String::from_utf8_lossy(line[3]).into(), disk: String::from_utf8_lossy(disk).into() })
}

/// Whether `folder` is on one of this machine's own disks rather than a network share; an error when it can't be
/// told. Told apart on a Mac (`MNT_LOCAL`) and on Windows (a UNC path, or a network drive by `GetDriveTypeW`); a NAS's
/// container sees its own volumes as whatever Docker mounts.
pub fn on_local_disk(folder: &Path) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(folder.as_os_str().as_bytes()).map_err(|_| format!("{}: not a path", folder.display()))?;
        let mut stats: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: statfs fills the struct passed for a NUL-terminated path.
        if unsafe { libc::statfs(path.as_ptr(), &mut stats) } != 0 {
            return Err(format!("{}: {}", folder.display(), std::io::Error::last_os_error()));
        }
        Ok(stats.f_flags & libc::MNT_LOCAL as u32 != 0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let text = folder.to_string_lossy();
        if is_unc(&text) {
            return Ok(false);
        }
        let root = drive_root(&text).ok_or_else(|| format!("{}: no drive letter", folder.display()))?;
        let wide: Vec<u16> = std::ffi::OsStr::new(&root).encode_wide().chain([0]).collect();
        // SAFETY: a NUL-terminated root path.
        match unsafe { GetDriveTypeW(wide.as_ptr()) } {
            // DRIVE_UNKNOWN, DRIVE_NO_ROOT_DIR
            0 | 1 => Err(format!("{}: can't tell what drive {root} is", folder.display())),
            // DRIVE_REMOTE: a network drive (`Z:` mapped to a share).
            4 => Ok(false),
            _ => Ok(true),
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = folder;
        Ok(true)
    }
}

/// Whether a Windows path names a network share by its UNC path: `\\server\share`, or the `\\?\UNC\` form
/// `canonicalize` gives (also for a network drive). Not `\\?\C:\` or a device path (`\\.\`).
#[cfg_attr(not(windows), allow(dead_code))]
fn is_unc(path: &str) -> bool {
    let path = path.replace('/', "\\");
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        return rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\"));
    }
    path.starts_with(r"\\") && !path.starts_with(r"\\.\")
}

/// The drive a Windows path is on, as `C:\` (from `C:\…` or `\\?\C:\…`).
#[cfg_attr(not(windows), allow(dead_code))]
fn drive_root(path: &str) -> Option<String> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let mut chars = path.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => Some(format!("{letter}:\\")),
        _ => None,
    }
}

#[cfg(test)]
mod windows_paths {
    use super::{drive_root, is_unc};

    #[test]
    fn network_shares_are_told_by_their_paths() {
        for unc in [r"\\nas\photo", r"\\nas\photo\2024", r"\\?\UNC\nas\photo", r"\\?\unc\nas\photo", "//nas/photo"] {
            assert!(is_unc(unc), "{unc}");
        }
        for local in [r"C:\Photos", r"\\?\C:\Photos", r"\\.\PhysicalDrive0", r"D:\", "relative"] {
            assert!(!is_unc(local), "{local}");
        }
        assert_eq!(drive_root(r"\\?\D:\Photos").as_deref(), Some(r"D:\"));
        assert_eq!(drive_root(r"e:\x").as_deref(), Some(r"e:\"));
        assert_eq!(drive_root(r"\\nas\photo"), None);
    }
}

#[cfg(test)]
mod mounts {
    use super::*;

    #[test]
    fn a_mount_is_found_in_the_kernels_list_whatever_its_name() {
        let list = b"145 136 0:52 /share/li\\040b /library ro,relatime - btrfs /dev/x rw\n149 145 0:52 /share/li\\040b/.photoflock /library/.photoflock rw - btrfs /dev/x rw\n150 145 0:52 /a /my\\040photos\\134x/\xc3\xa9 rw - btrfs /dev/x rw\n";
        let named = |m: Mounted| format!("{} on {}", m.folder, m.disk);
        let at = |folder: &str| listed_mount(list, folder.as_bytes()).map(named);
        assert_eq!(at("/library/.photoflock").as_deref(), Some("/share/li\\040b/.photoflock on /dev/x"));
        assert_eq!(at("/library").as_deref(), Some("/share/li\\040b on /dev/x"));
        assert_eq!(at("/my photos\\x/\u{e9}").as_deref(), Some("/a on /dev/x"));
        // Not a source, a part of a path, or anything in an empty list.
        for other in ["/share/li b", "/library/.photo", "/library/", "/", "/dev/x", ""] {
            assert_eq!(at(other), None, "{other}");
        }
        assert_eq!(listed_mount(b"", b"/library"), None);
        // Mounted over: the last is the one seen. Any number of tags come before the `-`.
        let over = b"1 0 0:1 /old /library rw - ext4 /dev/a rw\n2 1 0:2 /new /library rw shared:3 master:4 - btrfs /dev/b rw";
        assert_eq!(listed_mount(over, b"/library").map(named).as_deref(), Some("/new on /dev/b"));
    }

    #[test]
    fn an_ordinary_folder_is_no_mount() {
        let folder = std::env::temp_dir().join(format!("photoflock-mount-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("library/.photoflock")).unwrap();
        assert_eq!(mount_at(&folder.join("library/.photoflock")), Mount::None);
        assert_eq!(mount_at(&folder.join("missing")), Mount::None);
        let _ = std::fs::remove_dir_all(&folder);
        #[cfg(target_os = "linux")]
        assert_eq!(mount_at(Path::new("/proc")), Mount::OtherDisk);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    use flock_format::media_kind::MediaKind;

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let pixels = vec![120u8; width as usize * height as usize * 3];
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    /// `jpeg` with an EXIF orientation (a big-endian TIFF with one IFD entry).
    fn oriented(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut app1 = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
        app1.extend_from_slice(&orientation.to_be_bytes());
        app1.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn made(name: &str, bytes: &[u8], kind: MediaKind, orientation: Option<u16>) -> Picture {
        let folder = std::env::temp_dir().join(format!("platform-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        let file = photos::open(&path).unwrap();
        let wanted = Wanted {
            folder: flock_protocol::Folder::Archive,
            path: name.into(),
            sha256: [0; 32],
            kind,
            size: 0,
            modified_ns: 0,
            orientation: orientation.unwrap_or(1),
            orientation_known: orientation.is_some(),
            width: None,
            height: None,
        };
        let picture = picture(&file, &wanted, 400, 80, &|| false).expect("a picture");
        let _ = std::fs::remove_dir_all(folder);
        picture
    }

    #[test]
    fn a_picture_is_upright_as_the_catalog_says_the_photo_is() {
        // Its own orientation, as the catalog read it: turned once.
        let own = made("own.jpg", &oriented(&jpeg(800, 600), 6), MediaKind::Image, Some(6));
        assert_eq!((own.width, own.height, own.source), (300, 400, Some((800, 600))));
        // A sidecar that says upright, over a file that says turned (a RAW's case): left as stored.
        let sidecar = made("sidecar.jpg", &oriented(&jpeg(800, 600), 6), MediaKind::Raw, Some(1));
        assert_eq!((sidecar.width, sidecar.height), (400, 300));
        // And the reverse: a sidecar turning a file that says upright.
        let turned = made("turned.jpg", &jpeg(800, 600), MediaKind::Raw, Some(6));
        assert_eq!((turned.width, turned.height), (300, 400));
        // An orientation the catalog couldn't read (a CR3's own): the frameworks' reading stands.
        let unknown = made("unknown.jpg", &oriented(&jpeg(800, 600), 6), MediaKind::Raw, None);
        assert_eq!((unknown.width, unknown.height, unknown.orientation), (300, 400, 6));
    }

    #[test]
    fn a_temporary_folder_is_on_a_local_disk_and_a_missing_one_cant_be_told() {
        assert_eq!(on_local_disk(&std::env::temp_dir()), Ok(true));
        assert!(on_local_disk(Path::new("/nonexistent/folder")).is_err());
    }
}
