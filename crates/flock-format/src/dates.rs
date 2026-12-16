//! How PhotoFlock dates a photo, ported from the apps' date reading: from the text its metadata holds to the date
//! fallback. Both sides must put a photo in the same month, so `conformance/format/inputs/dates.json` pins every rule
//! against the app's output.

use chrono::{NaiveDate, NaiveDateTime, Offset, TimeZone as _};
use chrono_tz::Tz;
use fancy_regex::Regex;
use std::sync::LazyLock;

/// A zone a clock is read in: a named zone (with its daylight-saving rules), or a fixed offset in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Named(Tz),
    Fixed(i32),
}

impl Zone {
    /// A zone from an identifier the app knows: IANA names, `UTC`, `GMT`.
    pub fn named(identifier: &str) -> Option<Zone> {
        match identifier {
            "UTC" | "GMT" => Some(Zone::Fixed(0)),
            _ => identifier.parse::<Tz>().ok().map(Zone::Named),
        }
    }

    pub const UTC: Zone = Zone::Fixed(0);

    /// Seconds from GMT at `instant` (seconds since 1970).
    pub fn offset_at(&self, instant: i64) -> i32 {
        match self {
            Zone::Fixed(seconds) => *seconds,
            Zone::Named(tz) => {
                let utc = chrono::DateTime::from_timestamp(instant, 0).unwrap_or_default().naive_utc();
                tz.offset_from_utc_datetime(&utc).fix().local_minus_utc()
            }
        }
    }

    /// The moment a clock shows in this zone: a time the zone skips (spring forward) reads as the
    /// next valid time, one it repeats (fall back) as the first.
    pub fn moment(&self, clock: NaiveDateTime) -> Option<i64> {
        match self {
            Zone::Fixed(seconds) => Some(clock.and_utc().timestamp() - *seconds as i64),
            Zone::Named(tz) => match tz.from_local_datetime(&clock) {
                chrono::LocalResult::Single(date) => Some(date.timestamp()),
                chrono::LocalResult::Ambiguous(first, _) => Some(first.timestamp()),
                chrono::LocalResult::None => {
                    // In a gap: read with the offset in force before it, which lands the same distance past the jump.
                    let before = clock.and_utc().timestamp() - 86_400;
                    Some(clock.and_utc().timestamp() - self.offset_at(before) as i64)
                }
            },
        }
    }
}

/// A date and time as EXIF writes it (`2024:03:01 12:34:56`), with an offset (`+09:00`) when one was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clock {
    pub text: String,
    pub offset: Option<String>,
}

/// The date fields a photo's metadata holds, as text (`CaptureDateFields`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureDateFields {
    pub original: Option<String>,
    pub original_offset: Option<String>,
    pub digitized: Option<String>,
    pub digitized_offset: Option<String>,
    pub xmp_created: Option<Clock>,
}

/// A photo's capture date as its metadata gives it (`CaptureDateReading`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptureDateReading {
    pub date: Option<i64>,
    /// The offset recorded with it, as written.
    pub capture_time_zone: Option<String>,
    /// Whether the clock had no offset and was read in the fallback zone.
    pub read_in_fallback: bool,
}

static OFFSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[+-][0-9]{2}:[0-9]{2}$").unwrap());
static QUICK_TIME_OFFSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[+-][0-9]{2}:[0-9]{2}$").unwrap());
static XMP_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?\s*(Z|[+-]\d{2}:\d{2})?)?\s*$").unwrap());

/// The largest offset the app makes a zone with.
pub const MAX_ZONE_OFFSET: i32 = 18 * 3600;

/// Whether `value` is an offset EXIF writes: `+09:00`.
pub fn is_offset(value: Option<&str>) -> bool {
    value.is_some_and(|v| OFFSET.is_match(v).unwrap_or(false))
}

/// Seconds from GMT of an offset written `+09:00`; nil for anything else.
pub fn offset_seconds(value: &str) -> Option<i32> {
    if !is_offset(Some(value)) {
        return None;
    }
    let hours: i32 = value[1..3].parse().ok()?;
    let minutes: i32 = value[4..6].parse().ok()?;
    if hours > 23 || minutes >= 60 {
        return None;
    }
    let seconds = hours * 3600 + minutes * 60;
    Some(if value.starts_with('-') { -seconds } else { seconds })
}

/// A clock of fixed-width digits with separators, checked as the app's strict date parsing checks it.
fn clock(year: &str, month: &str, day: &str, hour: &str, minute: &str, second: &str) -> Option<NaiveDateTime> {
    let all = [year, month, day, hour, minute, second];
    if !all.iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)?;
    if date.year_ce().1 == 0 {
        return None;
    }
    date.and_hms_opt(hour.parse().ok()?, minute.parse().ok()?, second.parse().ok()?)
}

use chrono::Datelike as _;

/// `yyyy:MM:dd HH:mm:ss`, exactly.
fn exif_clock(text: &str) -> Option<NaiveDateTime> {
    let bytes = text.as_bytes();
    if !text.is_ascii() || bytes.len() != 19 || bytes[4] != b':' || bytes[7] != b':' || bytes[10] != b' ' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    clock(&text[0..4], &text[5..7], &text[8..10], &text[11..13], &text[14..16], &text[17..19])
}

/// The moment EXIF date text names: at its offset when it has one, else as a camera clock read in `fallback`.
pub fn parse(text: &str, offset: Option<&str>, fallback: Zone) -> Option<i64> {
    let clock = exif_clock(text)?;
    if is_offset(offset) {
        // A non-lenient `XXXXX` refuses an offset no clock has (`+99:99`): no date, not the fallback zone's.
        let seconds = offset_seconds(offset?)?;
        return Some(clock.and_utc().timestamp() - seconds as i64);
    }
    fallback.moment(clock)
}

/// Which field dates the photo, and how.
pub fn resolve(fields: &CaptureDateFields, fallback: Zone) -> CaptureDateReading {
    let mut reading = CaptureDateReading { capture_time_zone: fields.original_offset.clone(), ..Default::default() };
    let mut offset: Option<String> = None;
    let mut date_text: Option<&str> = None;
    if let Some(text) = &fields.original {
        offset = fields.original_offset.clone();
        reading.date = parse(text, offset.as_deref(), fallback);
        if reading.date.is_some() {
            date_text = Some(text);
        }
    }
    if reading.date.is_none() {
        if let Some(text) = &fields.digitized {
            offset = fields.digitized_offset.clone();
            reading.date = parse(text, offset.as_deref(), fallback);
            if reading.date.is_some() {
                date_text = Some(text);
            }
        }
    }
    if !is_offset(offset.as_deref()) {
        if let Some(created) = &fields.xmp_created {
            if reading.date.is_none() || Some(created.text.as_str()) == date_text {
                if let Some(date) = parse(&created.text, created.offset.as_deref(), fallback) {
                    offset = created.offset.clone();
                    reading.date = Some(date);
                    if is_offset(offset.as_deref()) {
                        reading.capture_time_zone = offset.clone();
                    }
                }
            }
        }
    }
    reading.read_in_fallback = reading.date.is_some() && !is_offset(offset.as_deref());
    reading
}

/// An XMP date (`2024-05-06T07:08:09+02:00`, `2024-05-06`) as EXIF-style text and offset.
pub fn xmp_date(text: &str) -> Option<Clock> {
    let captures = XMP_DATE.captures(text).ok()??;
    let group = |i: usize| captures.get(i).map(|m| m.as_str());
    let (year, month, day) = (group(1)?, group(2)?, group(3)?);
    let time = format!("{}:{}:{}", group(4).unwrap_or("00"), group(5).unwrap_or("00"), group(6).unwrap_or("00"));
    let offset = group(7).map(|z| if z == "Z" { "+00:00".to_string() } else { z.to_string() });
    Some(Clock { text: format!("{year}:{month}:{day} {time}"), offset })
}

/// An XMP creation time with a time of day.
pub fn xmp_clock(text: &str) -> Option<Clock> {
    if !text.contains('T') && !text.contains(' ') {
        return None;
    }
    xmp_date(text)
}

/// A QuickTime creation date as the app's ISO 8601 reader reads it: exactly
/// `yyyy-MM-ddTHH:mm:ss` then `Z`, `±HH`, `±HHMM` or `±HH:MM`; no fraction, no space or lowercase `t`. Trailing NULs
/// (left by some writers) are dropped. Never panics on damaged text: anything not ASCII is refused first.
pub fn quick_time_date(value: &str) -> Option<i64> {
    let value = value.trim_end_matches('\0');
    if !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let digits = |from: usize, to: usize| -> Option<i64> {
        let part = value.get(from..to)?;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    // Lenient as the app's ISO 8601 reader is: a day past the month's end, or hour 24, rolls over.
    let (year, month) = (digits(0, 4)?, digits(5, 7)?);
    let (day, hour, minute, second) = (digits(8, 10)?, digits(11, 13)?, digits(14, 16)?, digits(17, 19)?);
    if !(1..=31).contains(&day) || hour > 24 || minute > 59 || second > 59 {
        return None;
    }
    let first = NaiveDate::from_ymd_opt(year as i32, month as u32, 1)?;
    let clock = first.and_hms_opt(0, 0, 0)? + chrono::Duration::seconds((day - 1) * 86_400 + hour * 3600 + minute * 60 + second);
    let zone = &value[19..];
    let offset = if zone == "Z" {
        0
    } else {
        let sign = match zone.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let (hours, minutes) = match zone.len() {
            3 => (digits(20, 22)?, 0),
            5 => (digits(20, 22)?, digits(22, 24)?),
            6 if zone.as_bytes()[3] == b':' => (digits(20, 22)?, digits(23, 25)?),
            _ => return None,
        };
        sign * (hours * 3600 + minutes * 60)
    };
    Some(clock.and_utc().timestamp() - offset)
}

/// A QuickTime creation date's offset, when written with a colon.
pub fn quick_time_offset(value: &str) -> Option<String> {
    QUICK_TIME_OFFSET.find(value).ok()?.map(|m| m.as_str().to_string())
}

/// The zone a capture date reads as wall-clock time in.
pub fn zone(capture_time_zone: Option<&str>, inferred_zone: Option<Zone>, inferred: bool, fallback: Zone) -> Zone {
    let mut zone = inferred_zone.unwrap_or(fallback);
    if let (Some(offset), false) = (capture_time_zone, inferred) {
        if offset == "Z" {
            zone = Zone::Fixed(0);
        } else if let Some(seconds) = offset_seconds(offset).filter(|s| s.abs() <= MAX_ZONE_OFFSET) {
            // The app makes no zone past 18 hours: the fallback stays.
            zone = Zone::Fixed(seconds);
        }
    }
    zone
}

// MARK: The date fallback

/// How a photo without a camera date is dated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateFallback {
    None,
    Filename,
    FilenameThenFileTimestamps,
}

impl DateFallback {
    pub fn parse(text: &str) -> Option<DateFallback> {
        match text {
            "none" => Some(DateFallback::None),
            "filename" => Some(DateFallback::Filename),
            "filenameThenFileTimestamps" => Some(DateFallback::FilenameThenFileTimestamps),
            _ => None,
        }
    }
    pub const DEFAULT: DateFallback = DateFallback::Filename;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateSource {
    FilenameDate,
    FilenameDateTime,
    FileModification,
}

impl DateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DateSource::FilenameDate => "filenameDate",
            DateSource::FilenameDateTime => "filenameDateTime",
            DateSource::FileModification => "fileModification",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Inferred {
    /// Seconds since 1970: a whole second from a file name, the modification time as the file system gives it.
    pub date: f64,
    pub source: DateSource,
    /// The zone a filename clock was read in.
    pub zone: Option<Zone>,
}

const TIME: &str = r"(?:(?<j>[T_ -])(?<H>[0-9]{2})(?:(?<ts>[:.-])[0-9]{2}\k<ts>[0-9]{2}|[0-9]{4}))?(?![0-9])";
static SEPARATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&(r"(?<![0-9])(?:18|19|20|21)[0-9]{2}(?<ds>[-_.])[0-9]{2}\k<ds>[0-9]{2}".to_string() + TIME)).unwrap());
static COMPACT: LazyLock<Regex> = LazyLock::new(|| Regex::new(&(r"(?<![0-9])(?:18|19|20|21)[0-9]{2}[0-9]{2}[0-9]{2}".to_string() + TIME)).unwrap());
static NAME_OFFSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[+-][0-9]{2}:?[0-9]{2}(?![0-9])").unwrap());

/// A date or date-time written in a file name stem (`FilenameTimestamp`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilenameTimestamp {
    pub text: String,
    pub location: usize,
    pub has_time: bool,
    pub offset: Option<i32>,
}

impl FilenameTimestamp {
    /// Every token in `stem`, in order, and whether any date-like text failed to read.
    pub fn all(stem: &str) -> (Vec<FilenameTimestamp>, bool) {
        let mut found = Vec::new();
        let mut invalid = false;
        for expression in [&*SEPARATED, &*COMPACT] {
            for captures in expression.captures_iter(stem).flatten() {
                let whole = captures.get(0).unwrap();
                let has_time = captures.name("j").is_some();
                let mut offset = None;
                if has_time {
                    let rest = &stem[whole.end()..];
                    if rest.starts_with('Z') || rest.starts_with('z') {
                        offset = Some(0);
                    } else if let Ok(Some(m)) = NAME_OFFSET.find(rest) {
                        let digits: String = m.as_str().chars().filter(|c| *c != ':').collect();
                        let hours: i32 = digits[1..3].parse().unwrap();
                        let minutes: i32 = digits[3..5].parse().unwrap();
                        if hours > 14 || minutes >= 60 {
                            invalid = true;
                            continue;
                        }
                        offset = Some(if digits.starts_with('-') { -1 } else { 1 } * (hours * 3600 + minutes * 60));
                    }
                }
                let token = FilenameTimestamp { text: whole.as_str().to_string(), location: whole.start(), has_time, offset };
                if token.clock().is_none() {
                    invalid = true;
                    continue;
                }
                found.push(token);
            }
        }
        found.sort_by_key(|t| t.location);
        (found, invalid)
    }

    /// The token's clock: its digits read as `yyyyMMdd` and `HHmmss`, checked.
    fn clock(&self) -> Option<NaiveDateTime> {
        let digits: String = self.text.chars().filter(|c| c.is_ascii_digit()).collect();
        let part = |from: usize, to: usize| digits.get(from..to);
        let time = if self.has_time { (part(8, 10)?, part(10, 12)?, part(12, 14)?) } else { ("00", "00", "00") };
        clock(part(0, 4)?, part(4, 6)?, part(6, 8)?, time.0, time.1, time.2)
    }

    pub fn zone(&self, fallback: Zone) -> Zone {
        self.offset.map(Zone::Fixed).unwrap_or(fallback)
    }

    /// The moment the token names (midnight for a date alone), in its own offset or `fallback`.
    pub fn date(&self, fallback: Zone) -> Option<i64> {
        self.zone(fallback).moment(self.clock()?)
    }
}

/// A file name without its last extension (a leading dot starts no extension).
pub fn stem(filename: &str) -> &str {
    crate::paths::split_name(filename).0
}

/// The date `mode` gives a file named `filename` last modified at `modified`.
pub fn infer(filename: &str, modified: f64, mode: DateFallback, zone: Zone, now: i64) -> Option<Inferred> {
    if mode == DateFallback::None {
        return None;
    }
    let (tokens, mut invalid) = FilenameTimestamp::all(stem(filename));
    let mut dates: Vec<(i64, bool, Zone)> = Vec::new();
    for token in &tokens {
        match token.date(zone) {
            Some(date) => dates.push((date, token.has_time, token.zone(zone))),
            None => invalid = true,
        }
    }
    let mut distinct: Vec<i64> = dates.iter().map(|d| d.0).collect();
    distinct.sort();
    distinct.dedup();
    if invalid || distinct.len() > 1 {
        return None;
    }
    if let Some((date, has_time, zone)) = dates.first() {
        let source = if *has_time { DateSource::FilenameDateTime } else { DateSource::FilenameDate };
        return Some(Inferred { date: *date as f64, source, zone: Some(*zone) });
    }
    if mode != DateFallback::FilenameThenFileTimestamps || !modified.is_finite() || modified <= 0.0 || modified > (now + 86_400) as f64 {
        return None;
    }
    Some(Inferred { date: modified, source: DateSource::FileModification, zone: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_quick_time_dates_never_panic() {
        // Text from a damaged file: non-ASCII where digits or an offset should be. The app reads some of these in
        // ways of its own (`+1é1` as +01:00); they're refused here, and none may panic.
        for text in
            ["2024-03-01T12:34:56+1\u{e9}1", "2024-03-01T12:\u{e9}4:56Z", "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}", ""]
        {
            assert_eq!(quick_time_date(text), None, "{text}");
        }
        for len in 0..30 {
            let text: String = "2024-03-01T12:34:56+08:00".chars().take(len).chain(std::iter::once('\u{e9}')).collect();
            let _ = quick_time_date(&text);
        }
        assert_eq!(quick_time_date("2024-03-01T12:34:56-08:00\0"), quick_time_date("2024-03-01T12:34:56-08:00"));
        assert_eq!(parse("2024:03:01 12:3\u{e9}6", None, Zone::Fixed(0)), None);
    }
}
