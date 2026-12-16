//! Dates as `.photoflock` JSON writes them: ISO 8601 to the second, in UTC, as internet date-time
//! (`2026-12-13T23:56:32Z`). Times are whole seconds since 1970.

use chrono::{DateTime, SecondsFormat, Utc};

pub fn iso8601(seconds: i64) -> String {
    DateTime::<Utc>::from_timestamp(seconds, 0).unwrap_or(DateTime::<Utc>::MIN_UTC).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Reads `2026-12-13T23:56:32Z` or `2026-12-13T23:56:32+01:00`; fractional seconds aren't internet date-time as the app
/// reads it, so they're refused.
pub fn parse_iso8601(text: &str) -> Option<i64> {
    if text.contains('.') || text.contains(' ') {
        return None;
    }
    DateTime::parse_from_rfc3339(text).ok().map(|date| date.timestamp())
}

/// The app's distant-past date (0000-12-30T00:00:00Z), for envelopes without a readable `modifiedAt`.
pub const DISTANT_PAST: i64 = -62_135_769_600;

pub fn now() -> i64 {
    Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        assert_eq!(super::iso8601(1_765_670_192), "2025-12-13T23:56:32Z");
        assert_eq!(super::parse_iso8601("2025-12-13T23:56:32Z"), Some(1_765_670_192));
        assert_eq!(super::parse_iso8601("2025-12-14T00:56:32+01:00"), Some(1_765_670_192));
        assert_eq!(super::parse_iso8601("2025-12-13T23:56:32.5Z"), None);
    }
}
