//! Path text as the apps treat it: names split at their last dot, and the order shards list paths in.

use std::cmp::Ordering;

/// A file name's stem and extension, split at its last dot; a leading dot starts no extension (`.hidden`).
pub fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot + 1..]),
        _ => (name, ""),
    }
}

/// The last component of a `/`-separated path.
pub fn last_component(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The extension of a path's last component, without its dot; empty when it has none.
pub fn extension(path: &str) -> &str {
    split_name(last_component(path)).1
}

/// The order shards list paths in: by UTF-8 bytes. The app sorts Swift strings, which compare in canonical
/// (NFC) order, so a shard with decomposed names may list them in another order than the Mac's would. Readers never
/// depend on the order; only byte-for-byte equality with the Mac's shards differs for such names.
pub fn path_order(a: &str, b: &str) -> Ordering {
    a.cmp(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_split_at_their_last_dot() {
        assert_eq!(split_name("IMG_1.CR2.xmp"), ("IMG_1.CR2", "xmp"));
        assert_eq!(split_name(".hidden"), (".hidden", ""));
        assert_eq!(split_name("plain"), ("plain", ""));
        assert_eq!(extension("a.b/c"), "");
        assert_eq!(extension("a/c.JPG"), "JPG");
    }
}
