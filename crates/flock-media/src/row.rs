//! A file's cheap-tier browse index row, built as the Mac builds one from what its metadata reader and date fallback
//! give it: path facts, content hashes, capture date and offset, size turned by orientation, rounded location, camera
//! and the screenshot hint. People, places, events and scan results are left out: the helper doesn't have them.

use crate::MediaFacts;
use flock_format::browse_index::{Kind, Row};
use flock_format::dates::{self, DateFallback, Zone};
use flock_format::hashes::{hex, ContentHashes};
use flock_format::media_kind::MediaKind;

/// The library's settings a row depends on.
#[derive(Clone, Copy, Debug)]
pub struct RowRules {
    /// The library's calendar time zone: a date with no zone of its own reads in it.
    pub zone: Zone,
    /// How a photo without a camera date is dated.
    pub fallback: DateFallback,
    /// Now, in seconds: a modification time past tomorrow dates nothing.
    pub now: i64,
}

/// A file as the walk found it.
pub struct FileFacts<'a> {
    /// Relative to the root, `/`-separated.
    pub path: &'a str,
    pub size: i64,
    /// Seconds since 1970, with the file system's fraction.
    pub modified: f64,
    pub kind: MediaKind,
}

/// `value` to `digits` decimals, as the Mac rounds a location.
pub fn rounded(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// Whether a file name marks a screenshot, by the app's rule.
pub fn is_screenshot(filename: &str) -> bool {
    let name = filename.to_lowercase();
    name.starts_with("screenshot") || name.starts_with("screen shot")
}

/// The row for a photo, RAW or video (a sidecar has none).
pub fn row(file: &FileFacts, hashes: Option<&ContentHashes>, facts: &MediaFacts, rules: &RowRules) -> Option<Row> {
    let kind = match file.kind {
        MediaKind::Image => Kind::Photo,
        MediaKind::Raw => Kind::Raw,
        MediaKind::Video => Kind::Video,
        MediaKind::Sidecar => return None,
    };
    let mut row = Row::new(file.path, file.size, file.modified.floor() as i64, kind);
    if let Some(hashes) = hashes {
        row.sha256 = Some(hex(&hashes.sha256));
        row.dropbox = Some(hex(&hashes.dropbox));
    }
    let filename = flock_format::paths::last_component(file.path);
    let reading = facts.reading(rules.zone);
    let dated = match reading.date {
        Some(date) => Some((date as f64, None, dates::zone(reading.capture_time_zone.as_deref(), None, false, rules.zone))),
        None => dates::infer(filename, file.modified, rules.fallback, rules.zone, rules.now)
            .map(|inferred| (inferred.date, Some(inferred.source), dates::zone(None, inferred.zone, true, rules.zone))),
    };
    if let Some((date, source, zone)) = dated {
        row.date = Some(date);
        row.offset = Some(zone.offset_at(date.floor() as i64) as i64);
        row.date_source = source.map(|s| s.as_str().to_string());
    }
    // A RAW's own TIFF structure gives its embedded preview's size, not the sensor's that ImageIO reports: left out.
    if let (Some(width), Some(height), false) = (facts.width, facts.height, file.kind == MediaKind::Raw) {
        let turned = (5..=8).contains(&facts.orientation.unwrap_or(1));
        let (width, height) = if turned { (height, width) } else { (width, height) };
        row.width = Some(width as i64);
        row.height = Some(height as i64);
    }
    if let (Some(latitude), Some(longitude)) = (facts.latitude, facts.longitude) {
        row.location = Some(vec![rounded(latitude, 6), rounded(longitude, 6)]);
    }
    row.camera = facts.camera();
    row.screenshot = is_screenshot(filename).then_some(true);
    Some(row)
}
