//! A `.photoflock` settings file's envelope: what it holds, who changed it last, and its value.
//! Top-level keys this build doesn't know are kept and written back unchanged.

use crate::json::Json;
use crate::time::{iso8601, parse_iso8601, DISTANT_PAST};
use crate::FormatError;
use std::collections::BTreeMap;

pub const CURRENT_FORMAT: i64 = 2;
const KNOWN_KEYS: [&str; 7] = ["format", "kind", "id", "revision", "modifiedAt", "modifiedBy", "value"];

#[derive(Clone, Debug, PartialEq)]
pub struct Envelope {
    pub format: i64,
    pub kind: String,
    pub id: String,
    pub revision: i64,
    pub modified_at: i64,
    pub modified_by: String,
    pub value: Json,
    pub extra: BTreeMap<String, Json>,
}

impl Envelope {
    pub fn new(kind: &str, id: &str, revision: i64, modified_at: i64, modified_by: &str, value: Json) -> Envelope {
        Envelope {
            format: CURRENT_FORMAT,
            kind: kind.into(),
            id: id.into(),
            revision,
            modified_at,
            modified_by: modified_by.into(),
            value,
            extra: BTreeMap::new(),
        }
    }

    pub fn from_json(json: &Json) -> Result<Envelope, FormatError> {
        let object = json.as_object().ok_or(FormatError::Malformed("envelope"))?;
        let number = |key: &str| object.get(key).and_then(Json::as_f64);
        let text = |key: &str| object.get(key).and_then(Json::as_str);
        let (Some(format), Some(kind), Some(id), Some(revision)) = (number("format"), text("kind"), text("id"), number("revision")) else {
            return Err(FormatError::Malformed("envelope fields"));
        };
        Ok(Envelope {
            format: format as i64,
            kind: kind.into(),
            id: id.into(),
            revision: revision as i64,
            modified_at: text("modifiedAt").and_then(parse_iso8601).unwrap_or(DISTANT_PAST),
            modified_by: text("modifiedBy").unwrap_or("").into(),
            value: object.get("value").cloned().unwrap_or(Json::Null),
            extra: object.iter().filter(|(k, _)| !KNOWN_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect(),
        })
    }

    pub fn to_json(&self) -> Json {
        let mut object = self.extra.clone();
        object.insert("format".into(), Json::Int(self.format));
        object.insert("kind".into(), Json::String(self.kind.clone()));
        object.insert("id".into(), Json::String(self.id.clone()));
        object.insert("revision".into(), Json::Int(self.revision));
        object.insert("modifiedAt".into(), Json::String(iso8601(self.modified_at)));
        object.insert("modifiedBy".into(), Json::String(self.modified_by.clone()));
        object.insert("value".into(), self.value.clone());
        Json::Object(object)
    }

    /// The file's bytes: pretty JSON and a final newline.
    pub fn encode(&self) -> Vec<u8> {
        let mut text = self.to_json().to_pretty();
        text.push('\n');
        text.into_bytes()
    }

    /// Whether a newer version wrote it than one that knows its kind's value up to `version`: never to be written over.
    pub fn is_newer_than(&self, version: i64) -> bool {
        self.format > CURRENT_FORMAT || self.value.get("version").and_then(Json::as_f64).is_some_and(|v| v > version as f64)
    }

    pub fn decode(data: &[u8]) -> Result<Envelope, FormatError> {
        Self::from_json(&Json::parse(data).map_err(|_| FormatError::Malformed("envelope JSON"))?)
    }
}
