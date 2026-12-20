//! Percent-encoding (RFC 3986) for query strings and form bodies, one spelling for every crate that writes or reads
//! them.

/// Everything but the unreserved characters (`A-Z a-z 0-9 - . _ ~`) as `%XX`, so a value can stand anywhere in a query.
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `%XX` decoded; None for a bad escape or bytes that aren't UTF-8.
pub fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreserved_only_and_back() {
        assert_eq!(encode("a b/c~d_é"), "a%20b%2Fc~d_%C3%A9");
        assert_eq!(decode(&encode("2024/IMG 1+2 é.jpg")).as_deref(), Some("2024/IMG 1+2 é.jpg"));
        for bad in ["%+5", "%zz", "%ff", "%4"] {
            assert_eq!(decode(bad), None, "{bad}");
        }
    }
}
