//! The browse index: month shards of rows, `PFBR` + format byte + raw-DEFLATE JSON
//! `{"rows":[...]}` sorted by path, compact with sorted keys.

use crate::compression;
use crate::json::{Json, ObjectBuilder};
use crate::manifest::{Entry, Manifest};
use crate::FormatError;
use chrono::{DateTime, Datelike, FixedOffset};
use std::collections::BTreeMap;

pub const FOLDER: &str = "index";
pub const ROWS_FOLDER: &str = "rows";
pub const ROWS_EXTENSION: &str = "rows";
pub const UNDATED: &str = "undated";
pub const ROW_FORMAT: u8 = 1;
const MAGIC: &[u8; 4] = b"PFBR";
const INFLATE_LIMIT: u64 = 1 << 30;

/// An index's folder, relative to `.photoflock`.
pub fn path(id: &str) -> String {
    format!("{FOLDER}/{id}")
}

/// The ID of `id`'s base layer: `index/<id>.base/`, beside a Mac's `index/<id>/` and never
/// inside it (the Mac's manifest would sweep it). Rows read from the bytes alone (no people or scans), written by a NAS
/// helper, for photos the Mac's index has no row for.
pub fn base_layer_id(id: &str) -> String {
    format!("{id}.base")
}

/// The ID a writer gives the base layer for another folder of the library's cloud account, such as
/// `/Camera Uploads`, by its path from the account's top: `folder-` and the first 16 hex digits of the SHA-256 of
/// that path in lower case (the cloud's names are case-insensitive), with one leading `/` and none trailing. Its rows'
/// paths are relative to the folder, its manifest's `role` is `folder` and `id` this ID, and its `folder` attribute
/// ([`FOLDER_ATTRIBUTE`]) the folder's path. Readers never derive the ID: they find the layer by that attribute.
pub fn folder_layer_id(folder: &str) -> String {
    format!("folder-{}", &crate::hashes::sha256_hex(normal_folder(folder).to_lowercase().as_bytes())[..16])
}

/// A folder's path as `folder_layer_id` reads it: one leading `/`, none trailing.
pub fn normal_folder(folder: &str) -> String {
    format!("/{}", folder.trim_matches('/'))
}

/// The manifest attribute naming the folder a `folder` layer is for: its path from the cloud account's top, one leading
/// `/` and none trailing ([`normal_folder`]), spelled as the writer was given it. Readers compare it without regard to
/// case or Unicode normalization.
pub const FOLDER_ATTRIBUTE: &str = "folder";

/// The base layer's manifest attribute, which tells it from a Mac's index.
pub const BASE_LAYER: (&str, &str) = ("layer", "base");

/// Which root a browse index describes: its manifest's `role`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Archive,
    Library,
    /// Another folder of the library's cloud account (`folder_layer_id`).
    Folder,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Archive => "archive",
            Role::Library => "library",
            Role::Folder => "folder",
        }
    }
    pub const ALL: [Role; 3] = [Role::Archive, Role::Library, Role::Folder];
    pub fn parse(text: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|role| role.as_str() == text)
    }
}

/// Which kind of file a path listed in an index's manifest is, and its month (browse-index.md, "Indexes and layers"):
/// `rows/<month>-<hash16>.rows` or `prints/<month>-<hash16>.prints`, `<month>` `yyyy-mm` or `undated`. None for any other
/// file, which readers ignore.
pub fn listed_file(path: &str) -> Option<(Listed, &str)> {
    let (folder, rest) = path.split_once('/')?;
    let name = rest.rsplit('/').next()?;
    let listed = match folder {
        ROWS_FOLDER if has_extension(name, ROWS_EXTENSION) => Listed::Rows,
        crate::prints::FOLDER if has_extension(name, crate::prints::EXTENSION) => Listed::Prints,
        _ => return None,
    };
    let month = &name[..name.rfind('-')?];
    let bytes = month.as_bytes();
    let dated = bytes.len() == 7 && bytes[4] == b'-' && bytes.iter().enumerate().all(|(i, b)| i == 4 || b.is_ascii_digit());
    (month == UNDATED || dated).then_some((listed, month))
}

fn has_extension(name: &str, extension: &str) -> bool {
    name.strip_suffix(extension).is_some_and(|stem| stem.ends_with('.'))
}

/// What a published index lists, read from its manifest: its attributes and each month's rows and prints files. It
/// reads nothing else; a reader fetches the files it needs and checks them against their entries (`Entry::verifies`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    pub info: Info,
    pub rows: BTreeMap<String, Entry>,
    pub prints: BTreeMap<String, Entry>,
}

impl Index {
    /// The index a manifest describes; None for the placeholder a writer saves before its first (nothing published
    /// yet). An error for a manifest that isn't an index's or whose rows are a newer format.
    pub fn from_manifest(manifest: &Manifest) -> Result<Option<Index>, NotAnIndex> {
        if manifest.is_placeholder() {
            return Ok(None);
        }
        let info = Info::from_attributes(manifest.attributes.as_ref().unwrap_or(&BTreeMap::new()))?;
        let (mut rows, mut prints) = (BTreeMap::new(), BTreeMap::new());
        for entry in &manifest.files {
            // A month listed twice (only in a damaged manifest: one file per month) keeps its later entry, as in the apps.
            match listed_file(&entry.path) {
                Some((Listed::Rows, month)) => rows.insert(month.to_string(), entry.clone()),
                Some((Listed::Prints, month)) => prints.insert(month.to_string(), entry.clone()),
                None => None,
            };
        }
        Ok(Some(Index { info, rows, prints }))
    }

    /// Each month's file of one kind.
    pub fn files(&self, listed: Listed) -> &BTreeMap<String, Entry> {
        match listed {
            Listed::Rows => &self.rows,
            Listed::Prints => &self.prints,
        }
    }

    /// The months whose file of `listed` a reader holding `read` (month → the `sha256` of the file it last read) must
    /// read again, in order. By content, not revision: a writer starting the folder over can never make a new file
    /// look like one already read.
    pub fn changed_months(&self, listed: Listed, read: &BTreeMap<String, String>) -> Vec<String> {
        self.files(listed).iter().filter(|(month, entry)| read.get(*month) != Some(&entry.sha256)).map(|(month, _)| month.clone()).collect()
    }

    /// The months a reader holding `read` should forget: no longer listed.
    pub fn removed_months(&self, listed: Listed, read: &BTreeMap<String, String>) -> Vec<String> {
        read.keys().filter(|month| !self.files(listed).contains_key(*month)).cloned().collect()
    }
}

/// The two kinds of file an index lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Listed {
    Rows,
    Prints,
}

/// The start of a month's rows shard name, before its hash: `rows/2024-07-`.
pub fn rows_prefix(month: &str) -> String {
    format!("{ROWS_FOLDER}/{month}-")
}

/// The month a photo goes in: its capture date read as wall-clock time at `offset` seconds from GMT, as `yyyy-mm`.
pub fn month(date: Option<f64>, offset: Option<i64>) -> String {
    let Some(date) = date else { return UNDATED.into() };
    // A zone at that offset, else GMT: the app makes no zone past 18 hours.
    let offset = offset
        .filter(|o| o.abs() <= crate::dates::MAX_ZONE_OFFSET as i64)
        .and_then(|o| FixedOffset::east_opt(o as i32))
        .unwrap_or(FixedOffset::east_opt(0).unwrap());
    // Whole seconds toward negative infinity, as the app places a moment in its second.
    let seconds = date.floor() as i64;
    match DateTime::from_timestamp(seconds, 0) {
        Some(utc) => {
            let local = utc.with_timezone(&offset);
            format!("{:04}-{:02}", local.year(), local.month())
        }
        None => UNDATED.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Photo,
    Raw,
    Video,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Photo => "photo",
            Kind::Raw => "raw",
            Kind::Video => "video",
        }
    }
    pub fn parse(text: &str) -> Option<Kind> {
        match text {
            "photo" => Some(Kind::Photo),
            "raw" => Some(Kind::Raw),
            "video" => Some(Kind::Video),
            _ => None,
        }
    }
}

/// One photo or video in a browse index. Optional fields are left out when unknown.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub path: String,
    pub size: i64,
    pub modified: i64,
    pub sha256: Option<String>,
    pub dropbox: Option<String>,
    pub kind: Kind,
    pub date: Option<f64>,
    pub offset: Option<i64>,
    pub date_source: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub location: Option<Vec<f64>>,
    /// Fields the helper never writes (people, places, events, results...), kept as JSON so rows round-trip.
    pub other: BTreeMap<String, Json>,
    pub camera: Option<String>,
    pub screenshot: Option<bool>,
}

const OWN_KEYS: [&str; 15] = [
    "path",
    "size",
    "modified",
    "sha256",
    "dropbox",
    "kind",
    "date",
    "offset",
    "dateSource",
    "width",
    "height",
    "location",
    "camera",
    "screenshot",
    "rows",
];

impl Row {
    pub fn new(path: &str, size: i64, modified: i64, kind: Kind) -> Row {
        Row {
            path: path.into(),
            size,
            modified,
            sha256: None,
            dropbox: None,
            kind,
            date: None,
            offset: None,
            date_source: None,
            width: None,
            height: None,
            location: None,
            other: BTreeMap::new(),
            camera: None,
            screenshot: None,
        }
    }

    pub fn month(&self) -> String {
        month(self.date, self.offset)
    }

    pub fn to_json(&self) -> Json {
        let mut object = match ObjectBuilder::new()
            .set("path", &self.path)
            .set("size", self.size)
            .set("modified", self.modified)
            .maybe("sha256", self.sha256.as_ref())
            .maybe("dropbox", self.dropbox.as_ref())
            .set("kind", self.kind.as_str())
            .maybe("date", self.date)
            .maybe("offset", self.offset)
            .maybe("dateSource", self.date_source.as_ref())
            .maybe("width", self.width)
            .maybe("height", self.height)
            .maybe("location", self.location.clone())
            .maybe("camera", self.camera.as_ref())
            .maybe("screenshot", self.screenshot)
            .build()
        {
            Json::Object(map) => map,
            _ => unreachable!(),
        };
        for (key, value) in &self.other {
            object.insert(key.clone(), value.clone());
        }
        Json::Object(object)
    }

    /// A row as both apps read it: an error for a row this build can't read (a `kind` a later build added, a missing
    /// key, or a key this build knows holding another type), which the shard then skips ([`decode_shard`]).
    pub fn from_json(json: &Json) -> Result<Row, FormatError> {
        let object = json.as_object().ok_or(FormatError::Malformed("row"))?;
        // A known key of another type is a row from a writer that means something else by it: never half-read.
        let typed = |key: &'static str, fits: fn(&Json) -> bool| match object.get(key) {
            Some(value) if !matches!(value, Json::Null) && !fits(value) => Err(FormatError::Malformed(key)),
            _ => Ok(()),
        };
        for key in ["sha256", "dropbox", "dateSource", "camera"] {
            typed(key, |v| v.as_str().is_some())?;
        }
        for key in ["offset", "width", "height"] {
            typed(key, |v| v.as_i64().is_some())?;
        }
        typed("date", |v| v.as_f64().is_some())?;
        typed("screenshot", |v| v.as_bool().is_some())?;
        typed("location", |v| v.as_array().is_some_and(|a| a.iter().all(|n| n.as_f64().is_some())))?;
        let text = |key: &str| object.get(key).and_then(Json::as_str).map(String::from);
        let int = |key: &str| object.get(key).and_then(Json::as_i64);
        let kind = text("kind").and_then(|k| Kind::parse(&k)).ok_or(FormatError::Malformed("row kind"))?;
        let mut row = Row::new(
            &text("path").ok_or(FormatError::Malformed("row path"))?,
            int("size").ok_or(FormatError::Malformed("row size"))?,
            int("modified").ok_or(FormatError::Malformed("row modified"))?,
            kind,
        );
        row.sha256 = text("sha256");
        row.dropbox = text("dropbox");
        row.date = object.get("date").and_then(Json::as_f64);
        row.offset = int("offset");
        row.date_source = text("dateSource");
        row.width = int("width");
        row.height = int("height");
        row.location = object.get("location").and_then(Json::as_array).map(|a| a.iter().filter_map(Json::as_f64).collect());
        row.camera = text("camera");
        row.screenshot = object.get("screenshot").and_then(Json::as_bool);
        row.other = object.iter().filter(|(k, _)| !OWN_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        Ok(row)
    }
}

/// The shard's JSON before compression: what both sides must agree on byte for byte.
pub fn shard_body(rows: &[Row]) -> Vec<u8> {
    shard_body_of(rows.iter().collect())
}

/// `shard_body` of rows held elsewhere: a writer grouping a whole layer's rows by month needn't copy them.
pub fn shard_body_of(mut sorted: Vec<&Row>) -> Vec<u8> {
    sorted.sort_by(|a, b| crate::paths::path_order(&a.path, &b.path));
    // `{"rows":[…]}` compact, written a row at a time: a month of tens of thousands (or the undated) isn't built
    // whole as a tree first.
    let mut body = String::from("{\"rows\":[");
    for (index, row) in sorted.into_iter().enumerate() {
        if index > 0 {
            body.push(',');
        }
        row.to_json().write_compact(&mut body);
    }
    body.push_str("]}");
    body.into_bytes()
}

pub fn encode_shard(rows: &[Row]) -> Vec<u8> {
    encode_shard_of(rows.iter().collect())
}

/// `encode_shard` of rows held elsewhere (`shard_body_of`).
pub fn encode_shard_of(rows: Vec<&Row>) -> Vec<u8> {
    let mut data = MAGIC.to_vec();
    data.push(ROW_FORMAT);
    data.extend(compression::deflate(&shard_body_of(rows)));
    data
}

pub fn decode_shard(data: &[u8]) -> Result<Vec<Row>, FormatError> {
    if data.len() <= MAGIC.len() || &data[..4] != MAGIC {
        return Err(FormatError::Malformed("rows header"));
    }
    if data[4] > ROW_FORMAT {
        return Err(FormatError::NewerFormat(data[4] as i64));
    }
    let json = compression::inflate(&data[5..], INFLATE_LIMIT).map_err(|_| FormatError::Malformed("rows body"))?;
    let body = Json::parse(&json).map_err(|_| FormatError::Malformed("rows JSON"))?;
    // One row a later build wrote in a way this one can't read costs only that row, never the month.
    Ok(body
        .get("rows")
        .and_then(Json::as_array)
        .ok_or(FormatError::Malformed("rows array"))?
        .iter()
        .filter_map(|row| Row::from_json(row).ok())
        .collect())
}

/// What a browse index is, kept in its manifest's attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// `archive`, `library` or `folder` (`Role`).
    pub role: String,
    pub id: String,
    pub writer: String,
    pub writer_name: Option<String>,
    pub includes_people: bool,
    pub calendar_time_zone: Option<String>,
    /// Attributes beyond the ones above (`layer`), which readers that don't know them ignore.
    pub extra: BTreeMap<String, String>,
}

/// The attributes `Info` reads itself or always writes; the rest go in `extra`.
const INFO_KEYS: [&str; 8] = ["kind", "role", "id", "writer", "writerName", "rowFormat", "people", "calendarTimeZone"];

/// The `rowFormat` attribute as a number; None when it's missing or isn't one. Readers refuse an index without one or
/// above `ROW_FORMAT`; writers leave an index above it alone.
pub fn row_format(attributes: &BTreeMap<String, String>) -> Option<i64> {
    attributes.get("rowFormat")?.parse().ok()
}

/// Why a manifest's attributes aren't an index this build reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotAnIndex {
    /// No `kind` `browseIndex`, known `role`, `id` or `writer`: not a browse index at all.
    Incomplete,
    /// `rowFormat` missing, not a number, or above `ROW_FORMAT`: a newer app's index, refused whole.
    RowFormat,
    /// An index, but not the one asked for: its `id` isn't the one its folder's name says.
    OtherIndex,
}

impl std::fmt::Display for NotAnIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            NotAnIndex::Incomplete => "not a browse index",
            NotAnIndex::RowFormat => "a browse index in a row format this build doesn't read",
            NotAnIndex::OtherIndex => "another browse index's manifest",
        })
    }
}

impl std::error::Error for NotAnIndex {}

impl Info {
    /// A manifest's attributes as an index (browse-index.md, "The manifest's attributes"): `kind` `browseIndex`, a
    /// known `role` (`archive`, `library` or `folder`), an `id`, a `writer`, and a `rowFormat` this build reads.
    pub fn from_attributes(attributes: &BTreeMap<String, String>) -> Result<Info, NotAnIndex> {
        let known_role = attributes.get("role").filter(|role| Role::parse(role).is_some());
        let (Some("browseIndex"), Some(role), Some(id), Some(writer)) =
            (attributes.get("kind").map(String::as_str), known_role, attributes.get("id"), attributes.get("writer"))
        else {
            return Err(NotAnIndex::Incomplete);
        };
        if !row_format(attributes).is_some_and(|format| format <= i64::from(ROW_FORMAT)) {
            return Err(NotAnIndex::RowFormat);
        }
        Ok(Info {
            role: role.clone(),
            id: id.clone(),
            writer: writer.clone(),
            writer_name: attributes.get("writerName").cloned(),
            includes_people: attributes.get("people").is_some_and(|people| people == "1"),
            calendar_time_zone: attributes.get("calendarTimeZone").cloned(),
            extra: attributes.iter().filter(|(key, _)| !INFO_KEYS.contains(&key.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect(),
        })
    }

    /// An attribute `Info` doesn't read itself (`printModel`, `printEncoding`, `folder`, `layer`…).
    pub fn attribute(&self, key: &str) -> Option<&str> {
        self.extra.get(key).map(String::as_str)
    }

    /// The attributes to publish: `rowFormat` is always this build's, and `people` always written.
    pub fn attributes(&self) -> BTreeMap<String, String> {
        let mut result = self.extra.clone();
        for (key, value) in [
            ("kind", "browseIndex".to_string()),
            ("role", self.role.clone()),
            ("id", self.id.clone()),
            ("writer", self.writer.clone()),
            ("rowFormat", ROW_FORMAT.to_string()),
            ("people", if self.includes_people { "1" } else { "0" }.to_string()),
        ] {
            result.insert(key.into(), value);
        }
        if let Some(name) = &self.writer_name {
            result.insert("writerName".into(), name.clone());
        }
        if let Some(zone) = &self.calendar_time_zone {
            result.insert("calendarTimeZone".into(), zone.clone());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_files_are_told_by_folder_extension_and_month() {
        assert_eq!(listed_file("rows/2024-07-0123456789abcdef.rows"), Some((Listed::Rows, "2024-07")));
        assert_eq!(listed_file("prints/undated-0123456789abcdef.prints"), Some((Listed::Prints, "undated")));
        // The month comes from the last path component.
        assert_eq!(listed_file("rows/x/2024-07-0123456789abcdef.rows"), Some((Listed::Rows, "2024-07")));
        for other in [
            "rows/2024-7-0123.rows",
            "rows/notes.rows",
            "rows/undated.rows",
            "rows/2024-07.rows",
            "rows/2024-07-abc.rows.tmp",
            "prints/2024-07-01.rows",
            "rows/2024-07-01.prints",
            "rows/2024-07-01rows",
            "lease.json",
        ] {
            assert_eq!(listed_file(other), None, "{other}");
        }
    }

    #[test]
    fn an_index_lists_its_months_and_what_changed() {
        let info = Info {
            role: "library".into(),
            id: "L".into(),
            writer: "W".into(),
            writer_name: None,
            includes_people: false,
            calendar_time_zone: None,
            extra: BTreeMap::new(),
        };
        let mut manifest = Manifest::placeholder(0);
        assert_eq!(Index::from_manifest(&manifest), Ok(None));
        manifest.fresh = None;
        assert_eq!(Index::from_manifest(&manifest), Err(NotAnIndex::Incomplete));
        manifest.attributes = Some(info.attributes());
        manifest.files = ["rows/2024-07-aaaa.rows", "rows/undated-bbbb.rows", "prints/2024-07-cccc.prints", "notes.txt"]
            .iter()
            .map(|path| Entry::of(path, path.as_bytes()))
            .collect();
        let index = Index::from_manifest(&manifest).unwrap().unwrap();
        assert_eq!(index.info, info);
        assert_eq!(index.rows.keys().collect::<Vec<_>>(), ["2024-07", "undated"]);
        assert_eq!(index.prints.keys().collect::<Vec<_>>(), ["2024-07"]);
        let read = BTreeMap::from([
            ("2024-07".to_string(), index.rows["2024-07"].sha256.clone()),
            ("2023-01".to_string(), "gone".to_string()),
            ("undated".to_string(), "old".to_string()),
        ]);
        assert_eq!(index.changed_months(Listed::Rows, &read), ["undated"]);
        assert_eq!(index.removed_months(Listed::Rows, &read), ["2023-01"]);
        assert_eq!(index.changed_months(Listed::Prints, &BTreeMap::new()), ["2024-07"]);
        assert_eq!(index.removed_months(Listed::Prints, &read), ["2023-01", "undated"]);
        // A month listed twice keeps its later entry.
        manifest.files.push(Entry::of("rows/2024-07-dddd.rows", b"later"));
        assert_eq!(Index::from_manifest(&manifest).unwrap().unwrap().rows["2024-07"].path, "rows/2024-07-dddd.rows");
        // A manifest that isn't fresh is read, and one without attributes isn't an index.
        manifest.fresh = Some(false);
        assert!(Index::from_manifest(&manifest).unwrap().is_some());
        manifest.attributes = None;
        assert_eq!(Index::from_manifest(&manifest), Err(NotAnIndex::Incomplete));
    }

    #[test]
    fn attributes_read_as_an_index_only_when_complete_and_readable() {
        let info = Info {
            role: "archive".into(),
            id: "A".into(),
            writer: "W".into(),
            writer_name: Some("Mac".into()),
            includes_people: true,
            calendar_time_zone: None,
            extra: BTreeMap::from([("printModel".to_string(), "m".to_string())]),
        };
        assert_eq!(Info::from_attributes(&info.attributes()), Ok(info.clone()));
        assert_eq!(Info::from_attributes(&info.attributes()).unwrap().attribute("printModel"), Some("m"));
        for (key, value) in [("kind", Some("other")), ("kind", None), ("role", Some("photos")), ("id", None), ("writer", None)] {
            let mut attributes = info.attributes();
            match value {
                Some(value) => attributes.insert(key.into(), value.into()),
                None => attributes.remove(key),
            };
            assert_eq!(Info::from_attributes(&attributes), Err(NotAnIndex::Incomplete), "{key}");
        }
        // As the apps parse it: an integer, optionally signed or zero-padded, and nothing around it.
        for format in ["1", "+1", "01", "0", "-1"] {
            let mut attributes = info.attributes();
            attributes.insert("rowFormat".into(), format.into());
            assert!(Info::from_attributes(&attributes).is_ok(), "{format}");
        }
        for format in [None, Some("x"), Some("2"), Some(" 1"), Some("256"), Some("")] {
            let mut attributes = info.attributes();
            match format {
                Some(format) => attributes.insert("rowFormat".into(), format.into()),
                None => attributes.remove("rowFormat"),
            };
            assert_eq!(Info::from_attributes(&attributes), Err(NotAnIndex::RowFormat), "{format:?}");
        }
    }

    #[test]
    fn a_folders_layer_is_named_by_its_path_in_any_case() {
        // The app's own tests check its layer IDs against the same value.
        let id = folder_layer_id("/Camera Uploads");
        assert_eq!(id, "folder-5174f90db635878f");
        for same in ["/camera uploads", "Camera Uploads/", "//CAMERA UPLOADS//"] {
            assert_eq!(folder_layer_id(same), id, "{same:?}");
        }
        assert_ne!(folder_layer_id("/Camera Uploads/2026"), id);
        // Where it's written, as every base layer: the phone syncs this folder.
        assert_eq!(path(&base_layer_id(&id)), "index/folder-5174f90db635878f.base");
    }
}
