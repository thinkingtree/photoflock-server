//! The sample photos' rows, read here, match the rows the Mac's own reading (ImageIO, AVFoundation) gives them
//! (`golden/photo-rows.json`, made by the app's conformance tests), byte for byte once encoded.

use flock_format::dates::{DateFallback, Zone};
use flock_format::hashes::ContentHasher;
use flock_format::json::Json;
use flock_format::media_kind::{kind_of_path, path_is_ignored};
use flock_media::row::{row, FileFacts, RowRules};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format")
}

fn files(folder: &Path, relative: &str, into: &mut Vec<String>) {
    for entry in std::fs::read_dir(folder.join(relative)).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let path = if relative.is_empty() { name } else { format!("{relative}/{name}") };
        if entry.file_type().unwrap().is_dir() {
            files(folder, &path, into);
        } else {
            into.push(path);
        }
    }
}

#[test]
fn photo_rows_match_the_macs() {
    let photos = root().join("photos");
    let mut paths = Vec::new();
    files(&photos, "", &mut paths);
    paths.sort();
    // The sample settings the app's conformance tests use; the files' modification times are set to `modified` there.
    let rules = RowRules { zone: Zone::named("America/Los_Angeles").unwrap(), fallback: DateFallback::Filename, now: 1_800_000_000 };
    let mut rows = Vec::new();
    for path in paths.iter().filter(|p| !path_is_ignored(p)) {
        let Some(kind) = kind_of_path(path) else { continue };
        let data = std::fs::read(photos.join(path)).unwrap();
        let facts = flock_media::read(&data);
        // What a catalog keeps gives the same row.
        let facts = flock_media::MediaFacts::from_json(&Json::parse(facts.to_json().to_compact().as_bytes()).unwrap());
        let file = FileFacts { path, size: data.len() as i64, modified: 1_700_000_000.0, kind };
        if let Some(row) = row(&file, Some(&ContentHasher::of(&data)), &facts, &rules) {
            rows.push(row.to_json());
        }
    }
    let made = Json::Array(rows).to_pretty() + "\n";
    let golden = std::fs::read_to_string(root().join("golden/photo-rows.json")).unwrap();
    if made != golden {
        for (a, b) in made.lines().zip(golden.lines()) {
            if a != b {
                eprintln!("first difference:\n  rust:  {a}\n  swift: {b}");
                break;
            }
        }
        std::fs::write(std::env::temp_dir().join("photo-rows.rust.json"), &made).unwrap();
        panic!("rows differ from the Mac's; Rust's are in the temp folder as photo-rows.rust.json");
    }
}
