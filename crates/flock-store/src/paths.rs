//! Between the format's paths and the system's. A path in a `.photoflock` file, a catalog row or the API is relative,
//! `/`-separated and the same on every platform; only where a file is opened does it become a path of this system's,
//! one name at a time, so a Windows root (`C:\Photos`, `\\nas\photo`, or the `\\?\` form `canonicalize` gives, where
//! `/` is no separator) is joined the same as a Unix one.

use std::path::{Path, PathBuf};

/// `relative` (`/`-separated) under `root`, a name at a time. Empty parts are skipped; the caller has already refused
/// `..` and the like where the path came from outside.
pub fn native_join(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in relative.split('/').filter(|p| !p.is_empty()) {
        path.push(part);
    }
    path
}

/// The format's form of `path` under `root`: its names joined with `/`, whatever the system's separator. Nil when
/// `path` isn't under `root` or a name isn't UTF-8.
pub fn format_relative(root: &Path, path: &Path) -> Option<String> {
    use std::path::Component;
    let rest = path.strip_prefix(root).ok()?;
    // A root that is only a verbatim prefix (`\\?\UNC\nas\photo`, `\\?\C:`) has no root folder of its own, so the
    // separator after it is left over as `rest`'s first component. Any other root (empty, relative, a bare `C:`) gets
    // no such pass.
    let mut parts_of_root = root.components();
    let bare_prefix = matches!(
        (parts_of_root.next(), parts_of_root.next()),
        (Some(Component::Prefix(prefix)), None) if prefix.kind().is_verbatim()
    );
    let mut parts = Vec::new();
    for (i, component) in rest.components().enumerate() {
        match component {
            Component::Normal(name) => parts.push(name.to_str()?),
            Component::RootDir if i == 0 && bare_prefix => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Device names Windows reserves in every folder, with or without an extension (`NUL`, `con.json`).
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²",
    "COM³", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// Whether `name` (one name, no separator) names a file of its own on Windows: not a reserved device name, nothing
/// Win32 drops or reads otherwise (a trailing dot or space, `:` for an alternate stream, `\`, `<>"|?*`, control
/// characters). Such a name is refused where a path from elsewhere is opened on Windows: `a.json:x` would write a
/// stream of `a.json`, and `x.` would be `x`.
pub fn is_windows_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.ends_with(['.', ' ']) {
        return false;
    }
    if name.chars().any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    !RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem))
}

/// Whether every name of `relative` (`/`-separated) is one this system opens as itself: always on Unix, where any
/// name but an empty one is, and by [`is_windows_name`] on Windows.
pub fn is_native_relative(relative: &str) -> bool {
    relative.split('/').all(|name| !name.is_empty() && (cfg!(not(windows)) || is_windows_name(name)))
}

/// Whether a path relative to a folder is hidden (a dot name, or inside a dot folder: a sync client's own files, the
/// store's temporary files). Neither a listing nor a watch counts these.
pub fn is_hidden(relative: &str) -> bool {
    relative.split('/').any(|c| c.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_a_name_at_a_time() {
        let root = Path::new("root");
        assert_eq!(native_join(root, "a/b/c.jpg"), root.join("a").join("b").join("c.jpg"));
        assert_eq!(native_join(root, ""), root.to_path_buf());
        assert_eq!(native_join(root, "a//b/"), root.join("a").join("b"));
    }

    #[test]
    fn the_format_form_is_slash_separated_on_every_system() {
        let root = Path::new("root");
        let path = root.join("Camera").join("2024").join("IMG_1.HEIC");
        assert_eq!(format_relative(root, &path).as_deref(), Some("Camera/2024/IMG_1.HEIC"));
        assert_eq!(format_relative(root, &native_join(root, "x/y.jpg")).as_deref(), Some("x/y.jpg"));
        assert_eq!(format_relative(root, Path::new("elsewhere/y.jpg")), None);
        assert_eq!(format_relative(root, root).as_deref(), Some(""));
    }

    #[test]
    fn windows_names() {
        for good in ["a.json", "IMG_0001.JPG", ".photoflock", "CONSOLE.txt", "com10", "Ünïcødé.jpg", "a b", "nul-not"] {
            assert!(is_windows_name(good), "{good}");
        }
        for bad in
            ["", ".", "..", "CON", "con.json", "Nul", "COM1.txt", "LPT9", "a.", "a ", "a:b", "a\\b", "a/b", "a?", "a*", "a|b", "<a>", "\"", "a\u{1}"]
        {
            assert!(!is_windows_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn only_paths_under_the_root_have_a_format_form() {
        assert_eq!(format_relative(Path::new(""), Path::new("/a/b")), None);
        assert_eq!(format_relative(Path::new("root"), Path::new("other/a")), None);
        assert_eq!(format_relative(Path::new("root"), Path::new("root/../a")), None);
    }

    #[test]
    fn native_relative_paths() {
        assert!(is_native_relative("a/b.jpg"));
        assert!(!is_native_relative("a//b.jpg"));
        assert_eq!(is_native_relative("a/con.json"), cfg!(not(windows)));
        assert_eq!(is_native_relative("a/b.jpg:stream"), cfg!(not(windows)));
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_roots_join() {
        let root = Path::new(r"\\?\C:\Photos");
        assert_eq!(native_join(root, "a/b.jpg"), PathBuf::from(r"\\?\C:\Photos\a\b.jpg"));
        let unc = Path::new(r"\\?\UNC\nas\photo");
        assert_eq!(native_join(unc, "a/b.jpg"), PathBuf::from(r"\\?\UNC\nas\photo\a\b.jpg"));
        assert_eq!(format_relative(unc, Path::new(r"\\?\UNC\nas\photo\a\b.jpg")).as_deref(), Some("a/b.jpg"));
        let drive = Path::new(r"\\?\C:");
        assert_eq!(format_relative(drive, Path::new(r"\\?\C:\a\b.jpg")).as_deref(), Some("a/b.jpg"));
        // `C:` alone is the drive's current folder, not its root: no pass for it.
        assert_eq!(format_relative(Path::new("C:"), Path::new(r"C:\a")), None);
    }
}
