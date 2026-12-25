//! Reads what the browse index's cheap tier needs from a photo or video's bytes: the date fields, camera, GPS,
//! orientation and pixel size.
//!
//! The date fields are a port of the phone's date reader (which collects exactly the text the Mac's ImageIO and
//! AVFoundation reading hands to its date parsing); the other fields extend the same walk over EXIF IFD0, the GPS IFD
//! and QuickTime's `mdta` keys. Pixel sizes come from the `imagesize` crate, except videos, whose track header gives
//! them. Every read is bounded, so a damaged file gives fewer fields, never a hang or a huge allocation.

pub mod preview;
pub mod row;
pub mod sidecar;
#[cfg(target_os = "macos")]
pub mod system;
pub mod thumbnail;

use flock_format::dates::{self, CaptureDateFields, Clock};
use flock_format::json::{Json, ObjectBuilder};
use std::collections::HashMap;
use std::io;

/// A file's bytes by range: a local file on the NAS, or memory in tests.
pub trait Source {
    fn size(&self) -> u64;
    /// Up to `len` bytes from `offset` (fewer at the end of the file).
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>>;
}

impl Source for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let start = (offset.min(self.len() as u64)) as usize;
        let end = start.saturating_add(len).min(self.len());
        Ok(self[start..end].to_vec())
    }
}

#[cfg(unix)]
impl Source for std::fs::File {
    fn size(&self) -> u64 {
        self.metadata().map(|m| m.len()).unwrap_or(0)
    }
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        use std::os::unix::fs::FileExt;
        let mut buffer = vec![0u8; len];
        let mut filled = 0;
        while filled < len {
            match FileExt::read_at(self, &mut buffer[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        buffer.truncate(filled);
        Ok(buffer)
    }
}

/// Windows reads at an offset by moving the file's position (`seek_read`): it's put back after, so a reader of the same
/// file from its start (hashing after the facts are read) starts where it was.
#[cfg(windows)]
impl Source for std::fs::File {
    fn size(&self) -> u64 {
        self.metadata().map(|m| m.len()).unwrap_or(0)
    }
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        use std::io::Seek;
        use std::os::windows::fs::FileExt;
        let position = (&mut &*self).stream_position()?;
        let mut buffer = vec![0u8; len];
        let mut filled = 0;
        let result = loop {
            if filled >= len {
                break Ok(());
            }
            match FileExt::seek_read(self, &mut buffer[filled..], offset + filled as u64) {
                Ok(0) => break Ok(()),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        (&mut &*self).seek(io::SeekFrom::Start(position))?;
        result?;
        buffer.truncate(filled);
        Ok(buffer)
    }
}

/// What a file's metadata says, as text and numbers before any rule is applied.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaFacts {
    /// A photo's EXIF and XMP date fields.
    pub fields: CaptureDateFields,
    /// A video's `com.apple.quicktime.creationdate` and `©day`, as written.
    pub quick_time_creation_date: Option<String>,
    pub quick_time_day: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    /// EXIF orientation, 1 to 8.
    pub orientation: Option<u16>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// Pixel size: as stored for a photo (before orientation), as shown for a video (its track matrix applied).
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// A RAW's sidecar capture time, which wins over the RAW's own dates when it reads.
    pub sidecar_date: Option<Clock>,
}

impl MediaFacts {
    /// Whether these came from a QuickTime or MPEG-4 file's dates.
    pub fn is_quick_time(&self) -> bool {
        self.quick_time_creation_date.is_some() || self.quick_time_day.is_some()
    }

    /// The capture date these fields give, as the Mac's metadata reader reads them.
    pub fn reading(&self, fallback: dates::Zone) -> dates::CaptureDateReading {
        if self.is_quick_time() {
            return dates::CaptureDateReading {
                date: self
                    .quick_time_creation_date
                    .as_deref()
                    .and_then(dates::quick_time_date)
                    .or_else(|| self.quick_time_day.as_deref().and_then(dates::quick_time_date)),
                capture_time_zone: self.quick_time_creation_date.as_deref().and_then(dates::quick_time_offset),
                read_in_fallback: false,
            };
        }
        if let Some(clock) = &self.sidecar_date {
            if let Some(date) = dates::parse(&clock.text, clock.offset.as_deref(), fallback) {
                let offset = clock.offset.clone().filter(|o| dates::is_offset(Some(o)));
                return dates::CaptureDateReading { date: Some(date), read_in_fallback: offset.is_none(), capture_time_zone: offset };
            }
        }
        dates::resolve(&self.fields, fallback)
    }

    /// A RAW's sidecar applied, as the Mac applies one: its date, location and orientation win.
    pub fn apply(&mut self, sidecar: &sidecar::Sidecar) {
        self.sidecar_date = sidecar.date.clone();
        if let Some((latitude, longitude)) = sidecar.location {
            self.latitude = Some(latitude);
            self.longitude = Some(longitude);
        }
        if sidecar.orientation.is_some() {
            self.orientation = sidecar.orientation;
        }
    }

    /// `Make Model` as the Mac joins them, trimmed of spaces at both ends as the Camera chip keys it;
    /// nil when empty.
    pub fn camera(&self) -> Option<String> {
        let joined = [self.make.as_deref(), self.model.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" ");
        let trimmed = joined.trim_matches(' ');
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

/// `MediaFacts` as JSON, so a catalog can keep what was read and build rows again without reading the file.
impl MediaFacts {
    pub fn to_json(&self) -> Json {
        let clock = |c: &Option<Clock>| c.as_ref().map(|c| ObjectBuilder::new().set("text", &c.text).maybe("offset", c.offset.as_ref()).build());
        ObjectBuilder::new()
            .maybe("original", self.fields.original.as_ref())
            .maybe("originalOffset", self.fields.original_offset.as_ref())
            .maybe("digitized", self.fields.digitized.as_ref())
            .maybe("digitizedOffset", self.fields.digitized_offset.as_ref())
            .maybe("xmpCreated", clock(&self.fields.xmp_created))
            .maybe("creationDate", self.quick_time_creation_date.as_ref())
            .maybe("day", self.quick_time_day.as_ref())
            .maybe("make", self.make.as_ref())
            .maybe("model", self.model.as_ref())
            .maybe("orientation", self.orientation.map(i64::from))
            .maybe("latitude", self.latitude)
            .maybe("longitude", self.longitude)
            .maybe("width", self.width.map(i64::from))
            .maybe("height", self.height.map(i64::from))
            .maybe("sidecarDate", clock(&self.sidecar_date))
            .build()
    }

    pub fn from_json(json: &Json) -> MediaFacts {
        let text = |key: &str| json.get(key).and_then(Json::as_str).map(String::from);
        let number = |key: &str| json.get(key).and_then(Json::as_i64);
        let clock = |key: &str| {
            let c = json.get(key)?;
            Some(Clock { text: c.get("text")?.as_str()?.to_string(), offset: c.get("offset").and_then(Json::as_str).map(String::from) })
        };
        MediaFacts {
            fields: CaptureDateFields {
                original: text("original"),
                original_offset: text("originalOffset"),
                digitized: text("digitized"),
                digitized_offset: text("digitizedOffset"),
                xmp_created: clock("xmpCreated"),
            },
            quick_time_creation_date: text("creationDate"),
            quick_time_day: text("day"),
            make: text("make"),
            model: text("model"),
            orientation: number("orientation").and_then(|o| u16::try_from(o).ok()),
            latitude: json.get("latitude").and_then(Json::as_f64),
            longitude: json.get("longitude").and_then(Json::as_f64),
            width: number("width").and_then(|v| u32::try_from(v).ok()),
            height: number("height").and_then(|v| u32::try_from(v).ok()),
            sidecar_date: clock("sidecarDate"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Jpeg,
    Heif,
    QuickTime,
    Tiff,
}

/// Bytes past this are never read for a single structure.
const STRUCTURE_LIMIT: u64 = 4 << 20;

/// The format a file's first bytes show.
pub fn sniff(head: &[u8]) -> Option<Format> {
    if head.len() < 12 {
        return None;
    }
    if head.starts_with(&[0xFF, 0xD8]) {
        return Some(Format::Jpeg);
    }
    if head.starts_with(b"II") || head.starts_with(b"MM") {
        return Some(Format::Tiff);
    }
    let kind = &head[4..8];
    if kind != b"ftyp" {
        let movie: [&[u8; 4]; 6] = [b"wide", b"mdat", b"moov", b"free", b"skip", b"pnot"];
        return movie.iter().any(|t| kind == *t).then_some(Format::QuickTime);
    }
    let brand = &head[8..12];
    let heif: [&[u8; 4]; 10] = [b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"mif1", b"msf1", b"avif", b"avis"];
    Some(if heif.iter().any(|b| brand == *b) { Format::Heif } else { Format::QuickTime })
}

/// Reads a file's facts. A damaged structure stops the read where it is; what was read before stands.
pub fn read(source: &dyn Source) -> MediaFacts {
    let mut facts = MediaFacts::default();
    let reader = Reader { source };
    let format = sniff(&reader.bytes(0, 16));
    let _ = match format {
        Some(Format::Jpeg) => read_jpeg(&reader, &mut facts),
        Some(Format::Heif) => read_heif(&reader, &mut facts),
        Some(Format::QuickTime) => read_quick_time(&reader, &mut facts),
        Some(Format::Tiff) => read_tiff(&reader, 0, reader.size(), true, &mut facts),
        None => Ok(()),
    };
    if format != Some(Format::QuickTime) {
        if let Ok(size) = imagesize::reader_size(io::BufReader::new(SourceReader { source, position: 0 })) {
            facts.width = u32::try_from(size.width).ok();
            facts.height = u32::try_from(size.height).ok();
        }
    }
    facts
}

/// A damaged structure: no more fields from the file.
struct Damaged;
type Read<T> = Result<T, Damaged>;

struct Reader<'a> {
    source: &'a dyn Source,
}

impl Reader<'_> {
    fn size(&self) -> u64 {
        self.source.size()
    }
    /// Up to `count` bytes from `offset`; fewer at the end of the file, none past it.
    fn bytes(&self, offset: u64, count: u64) -> Vec<u8> {
        if count == 0 || offset >= self.size() {
            return vec![];
        }
        let count = count.min(self.size() - offset).min(STRUCTURE_LIMIT * 2);
        self.source.read_at(offset, count as usize).unwrap_or_default()
    }
    fn exactly(&self, offset: u64, count: u64) -> Read<Vec<u8>> {
        let data = self.bytes(offset, count);
        if data.len() as u64 == count {
            Ok(data)
        } else {
            Err(Damaged)
        }
    }
}

fn u16_at(data: &[u8], offset: usize, big: bool) -> u16 {
    let bytes = [data[offset], data[offset + 1]];
    if big {
        u16::from_be_bytes(bytes)
    } else {
        u16::from_le_bytes(bytes)
    }
}
fn u32_at(data: &[u8], offset: usize, big: bool) -> u32 {
    let bytes = [data[offset], data[offset + 1], data[offset + 2], data[offset + 3]];
    if big {
        u32::from_be_bytes(bytes)
    } else {
        u32::from_le_bytes(bytes)
    }
}
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// MARK: JPEG

const EXIF_HEADER: &[u8] = b"Exif\0\0";
const XMP_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const PHOTOSHOP_HEADER: &[u8] = b"Photoshop 3.0\0";

fn read_jpeg(reader: &Reader, facts: &mut MediaFacts) -> Read<()> {
    let mut xmp: Option<Vec<u8>> = None;
    let mut iptc: Option<Clock> = None;
    let result = jpeg_segments(reader, facts, &mut xmp, &mut iptc);
    // ImageIO shows IPTC's creation time as `photoshop:DateCreated` when the XMP has none, and the Mac tries that before
    // `xmp:CreateDate`.
    let created = |property: &str| xmp.as_deref().and_then(|x| xmp_created(x, &[property]));
    facts.fields.xmp_created = created("photoshop:DateCreated").or(iptc).or_else(|| created("xmp:CreateDate"));
    result
}

fn jpeg_segments(reader: &Reader, facts: &mut MediaFacts, xmp: &mut Option<Vec<u8>>, iptc: &mut Option<Clock>) -> Read<()> {
    let mut offset: u64 = 2;
    let mut exif_read = false;
    while offset + 4 <= reader.size() {
        let header = reader.bytes(offset, 4);
        if header.len() != 4 || header[0] != 0xFF {
            break;
        }
        let marker = header[1];
        if marker == 0xFF {
            offset += 1;
            continue;
        }
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            offset += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let length = u16_at(&header, 2, true) as u64;
        if length < 2 {
            break;
        }
        if marker == 0xE1 {
            let payload = reader.bytes(offset + 4, length - 2);
            if payload.starts_with(EXIF_HEADER) && !exif_read {
                exif_read = true;
                let base = offset + 4 + EXIF_HEADER.len() as u64;
                read_tiff(reader, base, (length - 2).saturating_sub(EXIF_HEADER.len() as u64), false, facts)?;
            } else if payload.starts_with(XMP_HEADER) && xmp.is_none() {
                *xmp = Some(payload[XMP_HEADER.len()..].to_vec());
            }
        } else if marker == 0xED && iptc.is_none() {
            let payload = reader.bytes(offset + 4, length - 2);
            if let Some(resources) = payload.strip_prefix(PHOTOSHOP_HEADER) {
                *iptc = iptc_created(resources);
            }
        }
        offset += 2 + length;
    }
    Ok(())
}

/// IPTC's `DateCreated` (2:55, `CCYYMMDD`) and `TimeCreated` (2:60, `HHMMSS±HHMM`) from Photoshop's image resources
/// (`8BIM` 0x0404), as a clock; nil without a time of day.
fn iptc_created(data: &[u8]) -> Option<Clock> {
    let mut reader = BigEndian { data, offset: 0 };
    while reader.bytes(4) == Some(b"8BIM".as_slice()) {
        let id = reader.u16()?;
        let name_length = reader.u8()? as usize;
        // A Pascal string padded to an even length, counting its length byte.
        reader.skip(name_length + if name_length.is_multiple_of(2) { 1 } else { 0 });
        let size = reader.u32()? as usize;
        let resource = reader.bytes(size)?;
        if size % 2 == 1 {
            reader.skip(1);
        }
        if id != 0x0404 {
            continue;
        }
        let mut records = BigEndian { data: resource, offset: 0 };
        let (mut date, mut time) = (None, None);
        while let (Some(0x1C), Some(record), Some(dataset), Some(length)) = (records.u8(), records.u8(), records.u8(), records.u16()) {
            let Some(value) = records.bytes(length as usize) else { break };
            if record != 2 {
                continue;
            }
            if dataset == 55 {
                date = Some(text(value));
            }
            if dataset == 60 {
                time = Some(text(value));
            }
        }
        let (date, time) = (date?, time?);
        let d: Vec<char> = date.chars().collect();
        let t: Vec<char> = time.chars().collect();
        if d.len() != 8 || t.len() < 6 || !d.iter().all(|c| c.is_numeric()) {
            return None;
        }
        let s = |v: &[char]| v.iter().collect::<String>();
        let offset = (t.len() == 11 && (t[6] == '+' || t[6] == '-')).then(|| format!("{}{}:{}", t[6], s(&t[7..9]), s(&t[9..11])));
        return Some(Clock {
            text: format!("{}:{}:{} {}:{}:{}", s(&d[0..4]), s(&d[4..6]), s(&d[6..8]), s(&t[0..2]), s(&t[2..4]), s(&t[4..6])),
            offset,
        });
    }
    None
}

// MARK: TIFF (EXIF)

struct Entry {
    kind: u16,
    count: u32,
    value: [u8; 4],
}

/// A TIFF structure starting at `base` (its offsets count from there), `limit` bytes long at most.
struct Tiff<'a, 'b> {
    reader: &'a Reader<'b>,
    base: u64,
    limit: u64,
    big: bool,
}

impl Tiff<'_, '_> {
    fn u32(&self, value: &[u8; 4]) -> u64 {
        u32_at(value, 0, self.big) as u64
    }

    fn entries(&self, ifd: u64) -> Read<HashMap<u16, Entry>> {
        let mut result = HashMap::new();
        if ifd == 0 || ifd + 2 > self.limit {
            return Ok(result);
        }
        let count_data = self.reader.bytes(self.base + ifd, 2);
        if count_data.len() != 2 {
            return Ok(result);
        }
        let count = u16_at(&count_data, 0, self.big) as u64;
        if count >= 1000 || ifd + 2 + count * 12 > self.limit {
            return Ok(result);
        }
        let table = self.reader.exactly(self.base + ifd + 2, count * 12)?;
        for e in table.as_chunks::<12>().0 {
            // A later entry for the same tag replaces an earlier one, as Swift's dictionary does.
            let value = [e[8], e[9], e[10], e[11]];
            result.insert(u16_at(e, 0, self.big), Entry { kind: u16_at(e, 2, self.big), count: u32_at(e, 4, self.big), value });
        }
        Ok(result)
    }

    fn ascii(&self, entry: Option<&Entry>) -> Option<String> {
        let entry = entry?;
        if entry.kind != 2 || entry.count == 0 || entry.count >= 256 {
            return None;
        }
        let bytes = if entry.count <= 4 {
            entry.value[..entry.count as usize].to_vec()
        } else {
            let offset = self.u32(&entry.value);
            if offset + entry.count as u64 > self.limit {
                return None;
            }
            self.reader.bytes(self.base + offset, entry.count as u64)
        };
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        let value = text(&bytes[..end]);
        (!value.is_empty()).then_some(value)
    }

    fn short(&self, entry: Option<&Entry>) -> Option<u16> {
        let entry = entry?;
        (entry.kind == 3 && entry.count >= 1).then(|| u16_at(&entry.value, 0, self.big))
    }

    /// Three unsigned rationals (degrees, minutes, seconds) as one number of degrees, as ImageIO reads GPS coordinates.
    fn degrees(&self, entry: Option<&Entry>) -> Option<f64> {
        let entry = entry?;
        if entry.kind != 5 || entry.count != 3 {
            return None;
        }
        let offset = self.u32(&entry.value);
        if offset + 24 > self.limit {
            return None;
        }
        let data = self.reader.bytes(self.base + offset, 24);
        if data.len() != 24 {
            return None;
        }
        let part = |i: usize| -> Option<f64> {
            let (n, d) = (u32_at(&data, i * 8, self.big), u32_at(&data, i * 8 + 4, self.big));
            (d != 0).then_some(n as f64 / d as f64)
        };
        Some(part(0)? + part(1).unwrap_or(0.0) / 60.0 + part(2).unwrap_or(0.0) / 3600.0)
    }

    fn pointer(&self, entry: Option<&Entry>) -> Option<u64> {
        let entry = entry?;
        (entry.kind == 4 || entry.kind == 13).then(|| self.u32(&entry.value))
    }
}

/// The tags read from a TIFF structure. With `reads_xmp`, a TIFF file's own XMP packet (tag 700), which ImageIO shows as
/// a TIFF's XMP; a JPEG or HEIF keeps its XMP elsewhere.
fn read_tiff(reader: &Reader, base: u64, limit: u64, reads_xmp: bool, facts: &mut MediaFacts) -> Read<()> {
    let header = reader.bytes(base, 8);
    if header.len() != 8 {
        return Ok(());
    }
    let big = match (header[0], header[1]) {
        (0x4D, 0x4D) => true,
        (0x49, 0x49) => false,
        _ => return Ok(()),
    };
    // 42, or a RAW maker's own: Panasonic's 0x55, Olympus's `RO` and `RS`.
    if ![42, 0x55, 0x4F52, 0x5352].contains(&u16_at(&header, 2, big)) {
        return Ok(());
    }
    let tiff = Tiff { reader, base, limit, big };
    let first = tiff.entries(u32_at(&header, 4, big) as u64)?;
    facts.make = tiff.ascii(first.get(&0x010F));
    facts.model = tiff.ascii(first.get(&0x0110));
    facts.orientation = tiff.short(first.get(&0x0112)).filter(|o| (1..=8).contains(o));
    if let Some(exif) = tiff.pointer(first.get(&0x8769)) {
        let exif = tiff.entries(exif)?;
        facts.fields.original = tiff.ascii(exif.get(&0x9003));
        facts.fields.original_offset = tiff.ascii(exif.get(&0x9011));
        facts.fields.digitized = tiff.ascii(exif.get(&0x9004));
        facts.fields.digitized_offset = tiff.ascii(exif.get(&0x9012));
    }
    if let Some(gps) = tiff.pointer(first.get(&0x8825)) {
        if let Ok(gps) = tiff.entries(gps) {
            let sign = |entry: Option<&Entry>, negative: u8| match tiff.ascii(entry) {
                Some(r) if r.as_bytes().first() == Some(&negative) => -1.0,
                _ => 1.0,
            };
            let latitude = tiff.degrees(gps.get(&2)).map(|v| v * sign(gps.get(&1), b'S'));
            let longitude = tiff.degrees(gps.get(&4)).map(|v| v * sign(gps.get(&3), b'W'));
            // Both or neither, and 0,0 is a placeholder some cameras write.
            if let (Some(latitude), Some(longitude)) = (latitude, longitude) {
                if !(latitude == 0.0 && longitude == 0.0) {
                    facts.latitude = Some(latitude);
                    facts.longitude = Some(longitude);
                }
            }
        }
    }
    if reads_xmp {
        // Bytes (type 1) or undefined (7), stored at an offset: a packet is always longer than four bytes.
        if let Some(packet) = first.get(&0x02BC) {
            if (packet.kind == 1 || packet.kind == 7) && packet.count > 4 && (packet.count as u64) <= STRUCTURE_LIMIT {
                let offset = tiff.u32(&packet.value);
                // A damaged packet leaves the EXIF fields read.
                if offset + packet.count as u64 <= limit {
                    if let Ok(data) = reader.exactly(base + offset, packet.count as u64) {
                        facts.fields.xmp_created = xmp_created(&data, &XMP_PROPERTIES);
                    }
                }
            }
        }
    }
    Ok(())
}

// MARK: XMP

/// The XMP properties that may hold a creation date, in the order the app tries them.
const XMP_PROPERTIES: [&str; 2] = ["photoshop:DateCreated", "xmp:CreateDate"];

/// The creation time an XMP packet holds, as the Mac reads it: the first property with a time of day, written as a
/// double-quoted attribute, a single-quoted one, or an element (the first of those forms present decides).
fn xmp_created(packet: &[u8], properties: &[&str]) -> Option<Clock> {
    let text = String::from_utf8_lossy(packet);
    for property in properties {
        let found =
            attribute_value(&text, property, '"').or_else(|| attribute_value(&text, property, '\'')).or_else(|| element_value(&text, property));
        if let Some(value) = found {
            let value = value.trim();
            if !value.is_empty() {
                if let Some(clock) = dates::xmp_clock(value) {
                    return Some(clock);
                }
            }
        }
    }
    None
}

/// The first `name = "value"` (spaces allowed around `=`), as the regex `name\s*=\s*"([^"]*)"` finds it.
pub(crate) fn attribute_value<'a>(text: &'a str, name: &str, quote: char) -> Option<&'a str> {
    let mut from = 0;
    while let Some(found) = text[from..].find(name) {
        let after = from + found + name.len();
        let rest = text[after..].trim_start();
        if let Some(rest) = rest.strip_prefix('=') {
            if let Some(inner) = rest.trim_start().strip_prefix(quote) {
                if let Some(end) = inner.find(quote) {
                    return Some(&inner[..end]);
                }
            }
        }
        from = from + found + 1;
    }
    None
}

/// The first `<name ...>value</name>` whose value has no markup, as the regex `<name(?:\s[^>]*)?>([^<]*)</name>` finds it.
pub(crate) fn element_value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut from = 0;
    while let Some(found) = text[from..].find(&open) {
        let start = from + found + open.len();
        let next = text[start..].chars().next()?;
        if next == '>' || next.is_whitespace() {
            if let Some(tag_end) = text[start..].find('>').map(|i| start + i) {
                let body = &text[tag_end + 1..];
                if let Some(end) = body.find('<') {
                    if body[end..].starts_with(&close) {
                        return Some(&body[..end]);
                    }
                }
            }
        }
        from = from + found + 1;
    }
    None
}

// MARK: ISO base media boxes

#[derive(Clone, Debug)]
struct BoxHeader {
    kind: [u8; 4],
    start: u64,
    contents: u64,
    end: u64,
}

/// The box whose header is at `offset`, nil past `end` or for a damaged header.
fn read_box(reader: &Reader, offset: u64, end: u64) -> Option<BoxHeader> {
    if offset + 8 > end {
        return None;
    }
    let header = reader.bytes(offset, 8);
    if header.len() != 8 {
        return None;
    }
    let mut size = u32_at(&header, 0, true) as u64;
    let mut contents = offset + 8;
    if size == 1 {
        let large = reader.bytes(offset + 8, 8);
        if large.len() != 8 {
            return None;
        }
        size = u64::from_be_bytes(large.try_into().ok()?);
        if size > i64::MAX as u64 {
            return None;
        }
        contents = offset + 16;
    } else if size == 0 {
        size = end - offset;
    }
    if size < contents - offset || size > end - offset {
        return None;
    }
    Some(BoxHeader { kind: [header[4], header[5], header[6], header[7]], start: offset, contents, end: offset + size })
}

/// The boxes from `start` to `end`, in order.
fn children(reader: &Reader, start: u64, end: u64) -> Vec<BoxHeader> {
    let mut boxes = Vec::new();
    let mut offset = start;
    while let Some(b) = read_box(reader, offset, end) {
        offset = b.end;
        boxes.push(b);
        if boxes.len() > 4096 {
            break;
        }
    }
    boxes
}

fn find<'a>(boxes: &'a [BoxHeader], kind: &[u8; 4]) -> Option<&'a BoxHeader> {
    boxes.iter().find(|b| &b.kind == kind)
}

// MARK: HEIF

struct ItemLocation {
    method: u16,
    base_offset: i64,
    extents: Vec<(i64, i64)>,
}

fn read_heif(reader: &Reader, facts: &mut MediaFacts) -> Read<()> {
    let top = children(reader, 0, reader.size());
    let Some(meta) = find(&top, b"meta") else { return Ok(()) };
    if meta.end - meta.start > STRUCTURE_LIMIT {
        return Ok(());
    }
    // `meta` is a full box: version and flags first.
    let boxes = children(reader, meta.contents + 4, meta.end);
    let (Some(iinf), Some(iloc)) = (find(&boxes, b"iinf"), find(&boxes, b"iloc")) else { return Ok(()) };
    let items = item_types(reader, iinf);
    let locations = item_locations(reader, iloc);
    let idat = find(&boxes, b"idat");
    let payload = |id: u32| -> Option<(u64, u64)> {
        let location = locations.get(&id)?;
        let [(extent_offset, length)] = location.extents[..] else { return None };
        let base = if location.method == 1 { idat?.contents as i64 } else { 0 };
        if length <= 0 || length as u64 > STRUCTURE_LIMIT {
            return None;
        }
        // Offsets past the file (or past `i64::MAX`) are damage.
        let offset = base.checked_add(location.base_offset)?.checked_add(extent_offset)?;
        (offset >= 0 && (length as u64) <= reader.size().saturating_sub(offset as u64)).then_some((offset as u64, length as u64))
    };
    // Swift picks the first matching item of an unordered dictionary; files have one, and the lowest ID is a stable choice.
    let item = |matches: &dyn Fn(&ItemType) -> bool| items.iter().filter(|(_, v)| matches(v)).map(|(id, _)| *id).min().and_then(payload);
    if let Some((offset, length)) = item(&|(kind, _)| kind == "Exif") {
        if length > 4 {
            // The payload starts with the offset of the TIFF header after these four bytes (past `Exif\0\0`).
            let skip = u32_at(&reader.exactly(offset, 4)?, 0, true) as u64;
            if 4 + skip < length {
                read_tiff(reader, offset + 4 + skip, length - 4 - skip, false, facts)?;
            }
        }
    }
    if let Some((offset, length)) = item(&|(kind, content)| kind == "mime" && content.as_deref() == Some("application/rdf+xml")) {
        facts.fields.xmp_created = xmp_created(&reader.bytes(offset, length), &XMP_PROPERTIES);
    }
    Ok(())
}

/// An item's type, and for a `mime` item its content type.
type ItemType = (String, Option<String>);

/// `iinf`: each item's type, and for `mime` items their content type.
fn item_types(reader: &Reader, iinf: &BoxHeader) -> HashMap<u32, ItemType> {
    let mut result = HashMap::new();
    let data = reader.bytes(iinf.contents, iinf.end - iinf.contents);
    if data.len() < 6 {
        return result;
    }
    let mut offset: u64 = if data[0] == 0 { 6 } else { 8 };
    while let Some(infe) = read_box(reader, iinf.contents + offset, iinf.end) {
        offset = infe.end - iinf.contents;
        if &infe.kind != b"infe" {
            continue;
        }
        let entry = reader.bytes(infe.contents, infe.end - infe.contents);
        if entry.len() < 4 || entry[0] < 2 {
            continue;
        }
        let mut cursor = 4;
        let id = if entry[0] == 2 {
            if entry.len() < cursor + 2 {
                continue;
            }
            cursor += 2;
            u16_at(&entry, cursor - 2, true) as u32
        } else {
            if entry.len() < cursor + 4 {
                continue;
            }
            cursor += 4;
            u32_at(&entry, cursor - 4, true)
        };
        cursor += 2; // protection index
        if entry.len() < cursor + 4 {
            continue;
        }
        let kind = text(&entry[cursor..cursor + 4]);
        cursor += 4;
        // Only strings ended by a zero byte count, as in Swift.
        let rest = &entry[cursor..];
        let mut strings = Vec::new();
        let mut start = 0;
        while strings.len() < 2 {
            let Some(end) = rest[start..].iter().position(|b| *b == 0) else { break };
            strings.push(text(&rest[start..start + end]));
            start += end + 1;
        }
        let content_type = (kind == "mime" && strings.len() > 1).then(|| strings[1].clone());
        result.insert(id, (kind, content_type));
    }
    result
}

/// `iloc`: where each item's bytes are.
fn item_locations(reader: &Reader, iloc: &BoxHeader) -> HashMap<u32, ItemLocation> {
    let mut result = HashMap::new();
    let data = reader.bytes(iloc.contents, iloc.end - iloc.contents);
    let mut r = BigEndian { data: &data, offset: 0 };
    let Some(version) = r.u8() else { return result };
    r.skip(3);
    let (Some(sizes), Some(sizes2)) = (r.u8(), r.u8()) else { return result };
    let (offset_size, length_size, base_size) = ((sizes >> 4) as usize, (sizes & 0x0F) as usize, (sizes2 >> 4) as usize);
    let index_size = if version >= 1 { (sizes2 & 0x0F) as usize } else { 0 };
    let count = if version < 2 { r.u16().map(u32::from) } else { r.u32() };
    let Some(count) = count else { return result };
    for _ in 0..count.min(10_000) {
        let id = if version < 2 { r.u16().map(u32::from) } else { r.u32() };
        let Some(id) = id else { break };
        let mut method = 0;
        if version >= 1 {
            let Some(value) = r.u16() else { break };
            method = value & 0x0F;
        }
        r.skip(2); // data reference index
        let (Some(base_offset), Some(extent_count)) = (r.sized(base_size), r.u16()) else { break };
        let mut extents = Vec::new();
        for _ in 0..extent_count {
            if index_size > 0 {
                r.sized(index_size);
            }
            let (Some(offset), Some(length)) = (r.sized(offset_size), r.sized(length_size)) else { return result };
            extents.push((offset, length));
        }
        result.insert(id, ItemLocation { method, base_offset, extents });
    }
    result
}

// MARK: QuickTime and MPEG-4

const CREATION_DATE: &str = "com.apple.quicktime.creationdate";
const MAKE: &str = "com.apple.quicktime.make";
const MODEL: &str = "com.apple.quicktime.model";
const LOCATION: &str = "com.apple.quicktime.location.ISO6709";

fn read_quick_time(reader: &Reader, facts: &mut MediaFacts) -> Read<()> {
    let mut offset = 0;
    let mut moov = None;
    while let Some(b) = read_box(reader, offset, reader.size()) {
        if &b.kind == b"moov" {
            moov = Some(b);
            break;
        }
        offset = b.end;
    }
    let Some(moov) = moov else { return Ok(()) };
    let boxes = children(reader, moov.contents, moov.end);
    if let Some(meta) = find(&boxes, b"meta") {
        let [creation, make, model, location] = metadata_values(reader, meta, [CREATION_DATE, MAKE, MODEL, LOCATION]);
        facts.quick_time_creation_date = creation;
        facts.make = make;
        facts.model = model;
        if let Some((latitude, longitude)) = location.as_deref().and_then(parse_iso6709) {
            if !(latitude == 0.0 && longitude == 0.0) {
                facts.latitude = Some(latitude);
                facts.longitude = Some(longitude);
            }
        }
    }
    if let Some(udta) = find(&boxes, b"udta") {
        facts.quick_time_day = user_data_day(reader, udta);
    }
    if let Some((width, height)) = boxes.iter().filter(|b| &b.kind == b"trak").find_map(|trak| video_size(reader, trak)) {
        facts.width = Some(width);
        facts.height = Some(height);
    }
    Ok(())
}

/// A video track's presentation size, turned by its matrix (the header's size with the track's
/// transform applied, as the Mac reads it); nil for other tracks.
fn video_size(reader: &Reader, trak: &BoxHeader) -> Option<(u32, u32)> {
    let parts = children(reader, trak.contents, trak.end);
    let mdia = find(&parts, b"mdia")?;
    let hdlr = children(reader, mdia.contents, mdia.end).into_iter().find(|b| &b.kind == b"hdlr")?;
    // Version and flags, pre-defined, then the handler type.
    if reader.bytes(hdlr.contents + 8, 4) != b"vide" {
        return None;
    }
    let tkhd = find(&parts, b"tkhd")?;
    let data = reader.bytes(tkhd.contents, tkhd.end - tkhd.contents);
    // Version and flags; creation and modification times, track ID, reserved, duration (64-bit times in version 1).
    let times = if data.first() == Some(&1) { 8 + 8 + 4 + 4 + 8 } else { 4 + 4 + 4 + 4 + 4 };
    // Then reserved (8), layer, group, volume and reserved (8), the matrix (36), width and height (16.16 each).
    let matrix = 4 + times + 8 + 8;
    let size = matrix + 36;
    if data.len() < size + 8 {
        return None;
    }
    let fixed = |o: usize| u32_at(&data, o, true) as i32 as f64 / 65536.0;
    let (width, height) = (fixed(size), fixed(size + 4));
    let (a, b, c, d) = (fixed(matrix), fixed(matrix + 4), fixed(matrix + 12), fixed(matrix + 16));
    // The magnitude, truncated toward zero, as the Mac takes it.
    Some(((width * a + height * c).abs() as u32, (width * b + height * d).abs() as u32))
}

/// The children of a `meta` box: QuickTime's has none of the full box's version and flags, ISO's does.
fn meta_children(reader: &Reader, meta: &BoxHeader) -> Vec<BoxHeader> {
    let start = if reader.bytes(meta.contents + 4, 4) == b"hdlr" { meta.contents } else { meta.contents + 4 };
    children(reader, start, meta.end)
}

/// Values in an `mdta` metadata box (`keys` names each item of `ilst` by its index), as text, for each wanted key.
fn metadata_values<const N: usize>(reader: &Reader, meta: &BoxHeader, wanted: [&str; N]) -> [Option<String>; N] {
    // Each key's first item, whose text may be nil.
    let mut found: [Option<Option<String>>; N] = std::array::from_fn(|_| None);
    let boxes = meta_children(reader, meta);
    let (Some(keys), Some(ilst)) = (find(&boxes, b"keys"), find(&boxes, b"ilst")) else { return found.map(Option::flatten) };
    let data = reader.bytes(keys.contents, keys.end - keys.contents);
    let mut r = BigEndian { data: &data, offset: 0 };
    r.skip(4);
    let Some(count) = r.u32() else { return found.map(Option::flatten) };
    let mut indexes: [Option<u32>; N] = [None; N];
    for number in 1..=count.min(1000) {
        let Some(size) = r.u32() else { break };
        if size < 8 || r.bytes(4).is_none() {
            break;
        }
        let Some(name) = r.bytes(size as usize - 8) else { break };
        let name = text(name);
        if let Some(position) = wanted.iter().position(|w| *w == name) {
            indexes[position].get_or_insert(number);
        }
    }
    for item in children(reader, ilst.contents, ilst.end) {
        let Ok(id) = reader.exactly(item.start + 4, 4) else { break };
        let id = u32_at(&id, 0, true);
        for (position, index) in indexes.iter().enumerate() {
            // The first item for a key, as Swift returns on the first.
            if *index == Some(id) && found[position].is_none() {
                found[position] = Some(data_text(reader, &item));
            }
        }
    }
    found.map(Option::flatten)
}

/// The text of the first `data` box in `item`: well-known type 1 (UTF-8).
fn data_text(reader: &Reader, item: &BoxHeader) -> Option<String> {
    let data = children(reader, item.contents, item.end).into_iter().find(|b| &b.kind == b"data")?;
    if data.end - data.contents < 8 {
        return None;
    }
    let bytes = reader.exactly(data.contents, data.end - data.contents).ok()?;
    (u32_at(&bytes, 0, true) & 0x00FF_FFFF == 1).then(|| text(&bytes[8..]))
}

/// `udta`'s `©day`: QuickTime's text item (length, language, text), or an iTunes-style `meta`/`ilst` one.
fn user_data_day(reader: &Reader, udta: &BoxHeader) -> Option<String> {
    let day: [u8; 4] = [0xA9, b'd', b'a', b'y'];
    for b in children(reader, udta.contents, udta.end) {
        if &b.kind == b"meta" {
            for child in meta_children(reader, &b).into_iter().filter(|c| &c.kind == b"ilst") {
                for item in children(reader, child.contents, child.end).into_iter().filter(|i| i.kind == day) {
                    if let Some(text) = data_text(reader, &item) {
                        return Some(text);
                    }
                }
            }
        }
        if b.kind != day {
            continue;
        }
        let bytes = reader.bytes(b.contents, b.end - b.contents);
        if bytes.len() < 4 {
            continue;
        }
        let length = u16_at(&bytes, 0, true) as usize;
        if 4 + length > bytes.len() {
            continue;
        }
        return Some(text(&bytes[4..4 + length]));
    }
    None
}

/// `+37.7749-122.4194+010.000/`: latitude and longitude, an optional altitude, then `/`.
pub fn parse_iso6709(value: &str) -> Option<(f64, f64)> {
    let body = value.strip_suffix('/')?;
    let bytes = body.as_bytes();
    // A signed number with `whole` digits before an optional fraction (any count of whole digits when nil): its end.
    let number = |start: usize, whole: Option<usize>| -> Option<usize> {
        if !matches!(bytes.get(start), Some(b'+' | b'-')) {
            return None;
        }
        let mut i = start + 1;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start + 1 || whole.is_some_and(|w| i - start - 1 != w) {
            return None;
        }
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            let fraction = i;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            if i == fraction {
                return None;
            }
        }
        Some(i)
    };
    let latitude_end = number(0, Some(2))?;
    let longitude_end = number(latitude_end, Some(3))?;
    if longitude_end != bytes.len() && number(longitude_end, None)? != bytes.len() {
        return None;
    }
    Some((body[..latitude_end].parse().ok()?, body[latitude_end..longitude_end].parse().ok()?))
}

// MARK: Readers

struct BigEndian<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> BigEndian<'a> {
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.offset.checked_add(count).filter(|e| *e <= self.data.len())?;
        let slice = &self.data[self.offset..end];
        self.offset = end;
        Some(slice)
    }
    fn skip(&mut self, count: usize) {
        self.offset = self.offset.saturating_add(count);
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16_at(b, 0, true))
    }
    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).map(|b| u32_at(b, 0, true))
    }
    fn sized(&mut self, size: usize) -> Option<i64> {
        match size {
            0 => Some(0),
            4 => self.u32().map(i64::from),
            8 => self.bytes(8).and_then(|b| i64::try_from(u64::from_be_bytes(b.try_into().ok()?)).ok()),
            _ => None,
        }
    }
}

/// `Read + Seek` over a `Source`, for `imagesize`.
struct SourceReader<'a> {
    source: &'a dyn Source,
    position: u64,
}

impl io::Read for SourceReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let data = self.source.read_at(self.position, buf.len())?;
        buf[..data.len()].copy_from_slice(&data);
        self.position += data.len() as u64;
        Ok(data.len())
    }
}

impl io::Seek for SourceReader<'_> {
    fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
        let target = match position {
            io::SeekFrom::Start(o) => o as i128,
            io::SeekFrom::End(o) => self.source.size() as i128 + o as i128,
            io::SeekFrom::Current(o) => self.position as i128 + o as i128,
        };
        if target < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.position = target as u64;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso6709() {
        assert_eq!(parse_iso6709("+37.7749-122.4194+010.000/"), Some((37.7749, -122.4194)));
        assert_eq!(parse_iso6709("+37.7749-122.4194/"), Some((37.7749, -122.4194)));
        assert_eq!(parse_iso6709("+37.7749-122.4194"), None);
        assert_eq!(parse_iso6709("+3.7749-122.4194/"), None);
    }

    #[test]
    fn xmp_forms() {
        let attribute = br#"<rdf:Description xmp:CreateDate = '2021-05-06T07:08:09+02:00'/>"#;
        assert_eq!(xmp_created(attribute, &XMP_PROPERTIES).map(|c| c.offset), Some(Some("+02:00".into())));
        let element = b"<xmp:CreateDate x='1'>2021-05-06T07:08:09</xmp:CreateDate>";
        assert!(xmp_created(element, &XMP_PROPERTIES).is_some());
        assert!(xmp_created(b"<xmp:CreateDate>2021</xmp:CreateDate>", &XMP_PROPERTIES).is_none());
    }

    #[test]
    fn damaged_files_give_no_fields() {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xFF];
        jpeg.extend_from_slice(b"Exif\0\0MM\0\x2a\xff\xff\xff\xff");
        assert_eq!(read(&jpeg).fields, CaptureDateFields::default());
        let mov = [0u8, 0, 0, 1, b'm', b'o', b'o', b'v', 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(read(&mov.to_vec()), MediaFacts::default());
        assert_eq!(read(&vec![0u8; 3]), MediaFacts::default());
    }
}
