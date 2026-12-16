//! A manifested folder's `manifest.json`: every file the folder holds for readers, with its
//! size and SHA-256, saved after all of them.

use crate::hashes::sha256_hex;
use crate::json::{Json, ObjectBuilder};
use crate::time::{iso8601, parse_iso8601};
use crate::FormatError;
use std::collections::BTreeMap;

pub const NAME: &str = "manifest.json";
pub const FORMAT: i64 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the folder.
    pub path: String,
    pub size: i64,
    /// Lowercase hex.
    pub sha256: String,
    pub items: Option<i64>,
    /// The manifest revision that first listed these bytes under this path.
    pub revision: Option<i64>,
}

impl Entry {
    /// The entry describing `data` at `path`.
    pub fn of(path: &str, data: &[u8]) -> Entry {
        Entry { path: path.to_string(), size: data.len() as i64, sha256: sha256_hex(data), items: None, revision: None }
    }
    /// The same file: path, size and hash, not the bookkeeping.
    pub fn is_same_file(&self, other: &Entry) -> bool {
        self.path == other.path && self.size == other.size && self.sha256 == other.sha256
    }
    /// Whether `data` is the file this entry lists.
    pub fn verifies(&self, data: &[u8]) -> bool {
        data.len() as i64 == self.size && sha256_hex(data) == self.sha256
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retired {
    pub path: String,
    pub retired_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub format: i64,
    pub written_at: i64,
    pub files: Vec<Entry>,
    pub retired: Vec<Retired>,
    /// The placeholder a writer saves in a new folder before its first real manifest.
    pub fresh: Option<bool>,
    pub revision: Option<i64>,
    pub attributes: Option<BTreeMap<String, String>>,
}

impl Manifest {
    pub fn placeholder(now: i64) -> Manifest {
        Manifest { format: FORMAT, written_at: now, files: vec![], retired: vec![], fresh: Some(true), revision: None, attributes: None }
    }

    pub fn entry(&self, path: &str) -> Option<&Entry> {
        self.files.iter().find(|e| e.path == path)
    }

    pub fn is_placeholder(&self) -> bool {
        self.fresh == Some(true)
    }

    /// The items the files under `prefix` hold, as their entries count them; nil
    /// for a placeholder, whose files may be gone.
    pub fn listed_items(&self, prefix: &str) -> Option<usize> {
        if self.is_placeholder() {
            return None;
        }
        Some(self.files.iter().filter(|e| e.path.starts_with(prefix)).map(|e| e.items.unwrap_or(0).max(0) as usize).sum())
    }

    pub fn to_json(&self) -> Json {
        let files: Vec<Json> = self
            .files
            .iter()
            .map(|e| {
                ObjectBuilder::new()
                    .set("path", &e.path)
                    .set("size", e.size)
                    .set("sha256", &e.sha256)
                    .maybe("items", e.items)
                    .maybe("revision", e.revision)
                    .build()
            })
            .collect();
        let retired: Vec<Json> =
            self.retired.iter().map(|r| ObjectBuilder::new().set("path", &r.path).set("retiredAt", iso8601(r.retired_at)).build()).collect();
        ObjectBuilder::new()
            .set("format", self.format)
            .set("writtenAt", iso8601(self.written_at))
            .set("files", Json::Array(files))
            .set("retired", Json::Array(retired))
            .maybe("fresh", self.fresh)
            .maybe("revision", self.revision)
            .maybe(
                "attributes",
                self.attributes.as_ref().map(|a| Json::Object(a.iter().map(|(k, v)| (k.clone(), Json::String(v.clone()))).collect())),
            )
            .build()
    }

    /// The file's bytes: pretty JSON with sorted keys, dates as ISO 8601, no final newline (as the app writes a manifest).
    pub fn encode(&self) -> Vec<u8> {
        self.to_json().to_pretty().into_bytes()
    }

    /// Throws for damaged bytes and for a newer format, so a reader never takes either for an empty folder.
    pub fn decode(data: &[u8]) -> Result<Manifest, FormatError> {
        let json = Json::parse(data).map_err(|_| FormatError::Malformed("manifest JSON"))?;
        let format = json.get("format").and_then(Json::as_i64).ok_or(FormatError::Malformed("manifest format"))?;
        if format > FORMAT {
            return Err(FormatError::NewerFormat(format));
        }
        let date = |value: Option<&Json>| value.and_then(Json::as_str).and_then(parse_iso8601);
        let written_at = date(json.get("writtenAt")).ok_or(FormatError::Malformed("manifest writtenAt"))?;
        let mut files = Vec::new();
        for item in json.get("files").and_then(Json::as_array).ok_or(FormatError::Malformed("manifest files"))? {
            let path = item.get("path").and_then(Json::as_str).ok_or(FormatError::Malformed("manifest entry path"))?;
            let sha256 = item.get("sha256").and_then(Json::as_str).ok_or(FormatError::Malformed("manifest entry sha256"))?;
            files.push(Entry {
                path: path.to_string(),
                size: item.get("size").and_then(Json::as_i64).ok_or(FormatError::Malformed("manifest entry size"))?,
                sha256: sha256.to_string(),
                items: item.get("items").and_then(Json::as_i64),
                revision: item.get("revision").and_then(Json::as_i64),
            });
        }
        let mut retired = Vec::new();
        for item in json.get("retired").and_then(Json::as_array).ok_or(FormatError::Malformed("manifest retired"))? {
            retired.push(Retired {
                path: item.get("path").and_then(Json::as_str).ok_or(FormatError::Malformed("retired path"))?.to_string(),
                retired_at: date(item.get("retiredAt")).ok_or(FormatError::Malformed("retired date"))?,
            });
        }
        let attributes = match json.get("attributes") {
            None | Some(Json::Null) => None,
            Some(Json::Object(map)) => Some(
                map.iter()
                    .map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())).ok_or(FormatError::Malformed("manifest attribute")))
                    .collect::<Result<_, _>>()?,
            ),
            Some(_) => return Err(FormatError::Malformed("manifest attributes")),
        };
        Ok(Manifest {
            format,
            written_at,
            files,
            retired,
            fresh: json.get("fresh").and_then(Json::as_bool),
            revision: json.get("revision").and_then(Json::as_i64),
            attributes,
        })
    }
}
