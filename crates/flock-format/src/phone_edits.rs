//! `edits/<device-id>.json`: the changes made on one phone, for the Macs to carry out (`docs/format/phone-edits.md`).
//! Here is the form of the list a device sends, and the file it's filed as. What a change asks for is the Macs' to judge.

use crate::envelope::{Envelope, CURRENT_FORMAT};
use crate::json::{Json, ObjectBuilder};
use crate::time::{iso8601, parse_iso8601};
use std::collections::{BTreeMap, HashSet};

pub const EDITS_FOLDER: &str = "edits";
pub const EDITS_KIND: &str = "photoEdits";
/// The value's `version`.
pub const VERSION: i64 = 1;
/// The most changes in a list; readers read nothing of a longer one.
pub const MOST_CHANGES: usize = 5000;
/// The longest file, in bytes, likewise.
pub const LONGEST_FILE: usize = 4 << 20;
const LONGEST_PATH: usize = 4096;
/// What a change can set. One this doesn't know is filed as it is, for a Mac that does.
const KINDS: [&str; 4] = ["favorite", "rating", "quarterTurns", "trash"];

/// The device IDs that can have a list: ASCII letters, digits and hyphens, so one never leaves the folder.
pub fn is_edits_device(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn edits_path(device: &str) -> String {
    format!("{EDITS_FOLDER}/{device}.json")
}

/// The device whose list is at `path`; nil for any other path.
pub fn edits_device(path: &str) -> Option<&str> {
    path.strip_prefix(EDITS_FOLDER)?.strip_prefix('/')?.strip_suffix(".json").filter(|id| is_edits_device(id))
}

fn is_change_id(id: &str) -> bool {
    crate::library::is_valid_id(id) && !id.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The changes a filed list holds, by ID, with their dates as written.
fn dates(list: &Envelope) -> BTreeMap<&str, &str> {
    let changes = list.value.get("changes").and_then(Json::as_array).map(Vec::as_slice).unwrap_or_default();
    changes.iter().filter_map(|change| Some((change.get("id")?.as_str()?, change.get("changedAt")?.as_str()?))).collect()
}

/// A device's `changes`, checked and dated for filing: a change keeps the date it was first filed with (`filed`, the
/// list there now), and a new one dated after `now` gets `now`. The error says what's wrong with the first that isn't
/// a change.
pub fn checked_changes(changes: &Json, filed: Option<&Envelope>, now: i64) -> Result<Vec<Json>, String> {
    let changes = changes.as_array().ok_or("changes must be a list")?;
    if changes.len() > MOST_CHANGES {
        return Err(format!("more than {MOST_CHANGES} changes"));
    }
    let filed = filed.map(dates).unwrap_or_default();
    let (mut ids, mut set) = (HashSet::new(), HashSet::new());
    changes
        .iter()
        .enumerate()
        .map(|(at, change)| {
            let wrong = |what: &str| format!("change {at}: {what}");
            let object = change.as_object().ok_or_else(|| wrong("not an object"))?;
            if object.values().any(|v| *v == Json::Null) {
                return Err(wrong("null: leave out a key without a value"));
            }
            let text = |key: &str| object.get(key).and_then(Json::as_str);
            let id = text("id").filter(|id| is_change_id(id)).ok_or_else(|| wrong("id must be a lowercase UUID"))?;
            if !ids.insert(id) {
                return Err(wrong("its id is in the list twice"));
            }
            let root = text("root").filter(|root| ["library", "archive"].contains(root)).ok_or_else(|| wrong("root must be library or archive"))?;
            let plain = |path: &&str| {
                path.len() <= LONGEST_PATH && !path.contains('\0') && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
            };
            let path = text("path").filter(plain).ok_or_else(|| wrong("path must be a plain path inside its root"))?;
            if object.contains_key("sha256") && !text("sha256").is_some_and(is_sha256) {
                return Err(wrong("sha256 must be 64 lowercase hex digits"));
            }
            let kinds: Vec<&str> = KINDS.into_iter().filter(|kind| object.contains_key(*kind)).collect();
            if kinds.len() > 1 {
                return Err(wrong("more than one thing to set"));
            }
            if let Some(kind) = kinds.first() {
                let value = &object[*kind];
                let whole = |from: i64, to: i64| matches!(value, Json::Int(n) if (from..=to).contains(n));
                let (valid, needs_content) = match *kind {
                    "favorite" => (value.as_bool().is_some(), false),
                    "rating" => (whole(0, 5), false),
                    "quarterTurns" => (whole(1, 3), true),
                    _ => (value.as_bool() == Some(true), true),
                };
                if !valid {
                    return Err(wrong(&format!("{kind} has no such value")));
                }
                if needs_content && !object.contains_key("sha256") {
                    return Err(wrong(&format!("{kind} needs the photo's sha256")));
                }
                if !set.insert((*kind, root, path)) {
                    return Err(wrong(&format!("a second {kind} for one photo")));
                }
            }
            let sent = text("changedAt").and_then(parse_iso8601).ok_or_else(|| wrong("changedAt must be a date in whole seconds"))?;
            let mut change = object.clone();
            change.insert("changedAt".into(), filed.get(id).map_or_else(|| iso8601(sent.min(now)), |date| date.to_string()).into());
            Ok(Json::Object(change))
        })
        .collect()
}

/// The list as it's filed: the revision after `filed`'s, written by the server `by` for the device.
pub fn edits_envelope(device: &str, name: &str, changes: Vec<Json>, filed: Option<&Envelope>, now: i64, by: &str) -> Envelope {
    let name: String = name.chars().take(80).collect();
    let value = ObjectBuilder::new().set("changes", Json::Array(changes)).set("name", name).set("version", VERSION).build();
    Envelope::new(EDITS_KIND, device, filed.map_or(0, |f| f.revision) + 1, now, by, value)
}

/// Whether a newer version wrote it than this one reads, by its envelope or its value: never to be written over.
pub fn is_newer(envelope: &Envelope) -> bool {
    envelope.format > CURRENT_FORMAT || envelope.value.get("version").and_then(Json::as_f64).is_some_and(|v| v > VERSION as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0b0f6f0e-6f0a-4a53-9a55-0f8c8f3f2b11";
    const NOW: i64 = 1_800_000_000;

    fn check(text: &str) -> Result<Vec<Json>, String> {
        checked_changes(&Json::parse(text.as_bytes()).unwrap(), None, NOW)
    }
    fn change(id: &str, rest: &str) -> String {
        format!(r#"{{"id":"{id}","root":"library","path":"2026/a.jpg","changedAt":"2026-12-26T21:39:12Z",{rest}}}"#)
    }

    #[test]
    fn a_list_is_checked_for_its_form_only() {
        let sha = "0f".repeat(32);
        for good in [
            r#""favorite":false,"replaced":true"#.to_string(),
            r#""rating":0"#.into(),
            format!(r#""quarterTurns":3,"sha256":"{sha}""#),
            format!(r#""trash":true,"sha256":"{sha}""#),
            r#""caption":"A kind this doesn't know","later":[1]"#.into(),
        ] {
            assert_eq!(check(&format!("[{}]", change(ID, &good))).map(|c| c.len()), Ok(1), "{good}");
        }
        for bad in [
            r#""favorite":1"#.to_string(),
            r#""favorite":null"#.into(),
            r#""rating":6"#.into(),
            r#""rating":2.5"#.into(),
            r#""rating":1,"favorite":true"#.into(),
            format!(r#""quarterTurns":4,"sha256":"{sha}""#),
            r#""quarterTurns":1"#.into(),
            format!(r#""trash":false,"sha256":"{sha}""#),
            r#""trash":true"#.into(),
            format!(r#""rating":1,"sha256":"{}""#, sha.to_uppercase()),
        ] {
            assert!(check(&format!("[{}]", change(ID, &bad))).is_err(), "{bad}");
        }
        let good = change(ID, r#""rating":1"#);
        for (from, to) in [
            ("2026/a.jpg", "../a.jpg"),
            ("2026/a.jpg", "/a.jpg"),
            ("2026/a.jpg", "a//b.jpg"),
            ("\"library\"", "\"elsewhere\""),
            (ID, "../../devices/x"),
            (ID, "0B0F6F0E-6F0A-4A53-9A55-0F8C8F3F2B11"),
            ("12Z", "12.5Z"),
        ] {
            assert!(check(&format!("[{}]", good.replace(from, to))).is_err(), "{to}");
        }
        let other = "5a4c2c53-9a0f-4a0e-b9c7-7f2a0c1d9e42";
        assert!(check(&format!("[{good},{good}]")).is_err(), "one id twice");
        assert!(check(&format!("[{good},{}]", good.replace(ID, other))).is_err(), "two ratings for one photo");
        assert_eq!(check(&format!("[{good},{}]", change(other, r#""favorite":true"#))).map(|c| c.len()), Ok(2));
        assert!(check("{}").is_err() && check("[1]").is_err());
        assert!(check(&format!("[{}]", vec!["1"; MOST_CHANGES + 1].join(","))).unwrap_err().contains("more than"));
    }

    #[test]
    fn a_change_from_a_clock_ahead_gets_the_servers_time_once() {
        let ahead = change(ID, r#""rating":1"#).replace("2026-12-26T21:39:12Z", "2099-01-01T00:00:00Z");
        let sent = Json::parse(format!("[{ahead}]").as_bytes()).unwrap();
        let date = |changes: &[Json]| changes[0].get("changedAt").unwrap().as_str().unwrap().to_string();
        let first = checked_changes(&sent, None, NOW).unwrap();
        assert_eq!(date(&first), iso8601(NOW));
        let filed = edits_envelope("PHONE", "Kitchen phone", first, None, NOW, "helper");
        assert_eq!((filed.revision, filed.kind.as_str()), (1, EDITS_KIND));
        let again = checked_changes(&sent, Some(&filed), NOW + 60).unwrap();
        assert_eq!(date(&again), iso8601(NOW), "not dated anew each time it's sent");
        assert_eq!(edits_envelope("PHONE", "Kitchen phone", again, Some(&filed), NOW + 60, "helper").revision, 2);
    }

    #[test]
    fn a_path_names_one_devices_list() {
        assert_eq!(edits_device("edits/A1-b2.json"), Some("A1-b2"));
        for other in ["edits/.json", "edits/a/b.json", "edits/../devices/a.json", "edits/a.json.tmp", "editsa.json", "edit-outcomes/a.json", "edits"]
        {
            assert_eq!(edits_device(other), None, "{other}");
        }
    }
}
