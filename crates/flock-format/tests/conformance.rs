//! `flock-format` against the golden files Swift writes (by the PhotoFlock app's conformance tests): every
//! golden parses, and the same inputs give the same bytes. Compressed files are compared by their
//! inflated bodies, which must be byte-identical; the compressed bytes themselves are checked too, and are expected to
//! match (zlib-rs at Apple's level 5).

use flock_format::browse_index::{self, Row};
use flock_format::dates::{self, CaptureDateFields, DateFallback, Zone};
use flock_format::digest_list::{self, DigestRecord};
use flock_format::envelope::Envelope;
use flock_format::hashes::{digest, hex, stable_hash, ContentHasher, QuickXorHasher};
use flock_format::json::Json;
use flock_format::lease::Lease;
use flock_format::manifest::Manifest;
use flock_format::prints::{self, Encoding};
use flock_format::{compression, paths, time};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance/format")
}
fn input(name: &str) -> Json {
    Json::parse(&std::fs::read(root().join("inputs").join(name)).unwrap()).unwrap()
}
fn golden(name: &str) -> Vec<u8> {
    std::fs::read(root().join("golden").join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}
fn golden_json(name: &str) -> Json {
    Json::parse(&golden(name)).unwrap()
}

#[test]
fn digest_lists_match_swift() {
    let records: Vec<DigestRecord> = input("digests.json")
        .get("records")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|item| DigestRecord {
            path: item.get("path").unwrap().as_str().unwrap().into(),
            size: item.get("size").unwrap().as_i64().unwrap(),
            modified: item.get("modified").unwrap().as_i64().unwrap(),
            sha256: digest(item.get("sha256").unwrap().as_str().unwrap()).unwrap(),
            dropbox: item.get("dropbox").and_then(Json::as_str).map(|h| digest(h).unwrap()),
            file_number: None,
        })
        .collect();
    let shards = golden_json("digest-shards.json");
    let mut grouped: BTreeMap<u64, Vec<DigestRecord>> = BTreeMap::new();
    for record in &records {
        let shard = digest_list::shard_of(&record.path);
        assert_eq!(Some(shard as i64), shards.get(&record.path).and_then(Json::as_i64), "shard of {}", record.path);
        grouped.entry(shard).or_default().push(record.clone());
    }
    for (shard, list) in grouped {
        let swift = golden(&format!("digests/{shard:02}.digests"));
        let mut sorted = list.clone();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(digest_list::decode(&swift).unwrap(), sorted, "Rust reads Swift's shard {shard}");
        let ours = digest_list::encode(&list);
        assert_eq!(compression::inflate(&swift[5..], 1 << 30).unwrap(), digest_list::encode_body(&list), "shard {shard} body");
        assert_eq!(ours, swift, "shard {shard} compressed bytes");
    }
}

#[test]
fn row_shards_match_swift() {
    let rows: Vec<Row> = input("rows.json").get("rows").unwrap().as_array().unwrap().iter().map(|r| Row::from_json(r).unwrap()).collect();
    let mut months: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for row in &rows {
        months.entry(row.month()).or_default().push(row.clone());
    }
    let goldens: Vec<String> = std::fs::read_dir(root().join("golden/rows"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "large.rows")
        .collect();
    assert_eq!(goldens.len(), months.len());
    for (month, list) in months {
        let swift = golden(&format!("rows/{month}.rows"));
        let body = compression::inflate(&swift[5..], 1 << 30).unwrap();
        assert_eq!(String::from_utf8_lossy(&browse_index::shard_body(&list)), String::from_utf8_lossy(&body), "{month} body");
        let mut sorted = list.clone();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(browse_index::decode_shard(&swift).unwrap(), sorted);
        assert_eq!(browse_index::encode_shard(&list), swift, "{month} compressed bytes");
    }
}

#[test]
fn manifests_match_swift() {
    for (index, item) in input("manifests.json").get("manifests").unwrap().as_array().unwrap().iter().enumerate() {
        let swift = golden(&format!("manifests/{index}.json"));
        let manifest = Manifest::decode(item.to_compact().as_bytes()).unwrap();
        assert_eq!(Manifest::decode(&swift).unwrap(), manifest);
        assert_eq!(String::from_utf8(manifest.encode()).unwrap(), String::from_utf8(swift).unwrap());
    }
    // A newer format is an error, never an empty folder.
    let newer = br#"{"format":2,"writtenAt":"2026-01-01T00:00:00Z","files":[],"retired":[]}"#;
    assert_eq!(Manifest::decode(newer), Err(flock_format::FormatError::NewerFormat(2)));
}

#[test]
fn envelopes_match_swift() {
    for item in input("envelopes.json").get("envelopes").unwrap().as_array().unwrap() {
        let name = item.get("name").unwrap().as_str().unwrap();
        let swift = golden(&format!("envelopes/{name}.json"));
        let envelope = Envelope::from_json(item.get("json").unwrap()).unwrap();
        assert_eq!(Envelope::decode(&swift).unwrap(), envelope);
        assert_eq!(String::from_utf8(envelope.encode()).unwrap(), String::from_utf8(swift).unwrap(), "{name}");
    }
    // A lease from the type, as the app writes one when it takes a lease.
    let at = time::parse_iso8601("2026-12-13T23:56:32Z").unwrap();
    let lease = Lease {
        device: "6f2d7c9e-3a1b-4c5d-8e9f-0a1b2c3d4e5f".into(),
        device_name: "DiskStation".into(),
        operation: "browseIndex".into(),
        started_at: at,
        heartbeat_at: at + 30,
        stale_after: 2700,
    };
    let swift = golden("envelopes/lease-from-type.json");
    assert_eq!(String::from_utf8(lease.envelope(1, at).encode()).unwrap(), String::from_utf8(swift.clone()).unwrap());
    assert_eq!(Lease::from_envelope(&Envelope::decode(&swift).unwrap()), Some(lease));
}

#[test]
fn hashes_match_swift() {
    let golden = golden_json("hashes.json");
    for item in golden.get("stable").unwrap().as_array().unwrap() {
        let text = item.get("text").unwrap().as_str().unwrap();
        assert_eq!(format!("{:x}", stable_hash(text)), item.get("fnv1a").unwrap().as_str().unwrap(), "{text:?}");
        assert_eq!(digest_list::shard_of(&format!("{text}/x")) as i64, item.get("shard").unwrap().as_i64().unwrap());
    }
    for item in golden.get("content").unwrap().as_array().unwrap() {
        let length = item.get("length").unwrap().as_i64().unwrap() as usize;
        let data: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
        // Fed in odd pieces, to cross block boundaries mid-update.
        let mut hasher = ContentHasher::new();
        for piece in data.chunks(1_000_003) {
            hasher.update(piece);
        }
        let hashes = hasher.finalize();
        assert_eq!(hex(&hashes.sha256), item.get("sha256").unwrap().as_str().unwrap());
        assert_eq!(hex(&hashes.dropbox), item.get("dropbox").unwrap().as_str().unwrap(), "dropbox hash of {length} bytes");
        let mut quick_xor = QuickXorHasher::new();
        for piece in data.chunks(1_000_003) {
            quick_xor.update(piece);
        }
        assert_eq!(hex(&quick_xor.finalize()), item.get("oneDrive").unwrap().as_str().unwrap(), "OneDrive hash of {length} bytes");
    }
}

#[test]
fn numbers_match_swift() {
    let values = input("numbers.json");
    let text = String::from_utf8(golden("numbers.json")).unwrap();
    let (compact, pretty) = text.split_once('\n').unwrap();
    let doubles = Json::Object(
        [(
            "values".to_string(),
            Json::Array(values.get("values").unwrap().as_array().unwrap().iter().map(|v| Json::Number(v.as_f64().unwrap())).collect()),
        )]
        .into(),
    );
    assert_eq!(doubles.to_compact(), compact);
    assert_eq!(doubles.to_pretty(), pretty);
}

#[test]
fn months_match_swift() {
    let cases = input("months.json");
    let expected = golden_json("months.json");
    for (case, want) in cases.get("cases").unwrap().as_array().unwrap().iter().zip(expected.as_array().unwrap()) {
        let month = browse_index::month(case.get("date").and_then(Json::as_f64), case.get("offset").and_then(Json::as_i64));
        assert_eq!(month, want.as_str().unwrap(), "{case:?}");
    }
}

#[test]
fn file_keys_match_swift() {
    let cases = input("file-keys.json");
    let expected = golden_json("file-keys.json");
    for (path, want) in cases.get("keys").unwrap().as_array().unwrap().iter().zip(expected.get("keys").unwrap().as_array().unwrap()) {
        let path = path.as_str().unwrap();
        let want = want.as_array().unwrap();
        assert_eq!(want[0].as_str().unwrap(), path);
        assert_eq!(paths::file_key(path), want[1].as_str().unwrap(), "{path:?}");
    }
    for (case, want) in cases.get("lookups").unwrap().as_array().unwrap().iter().zip(expected.get("found").unwrap().as_array().unwrap()) {
        let files: Vec<String> = case.get("files").unwrap().as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
        let keys = paths::FileKeys::new(&files, |f| f.as_str());
        let found = keys.get(case.get("path").and_then(Json::as_str).unwrap()).map(String::as_str);
        assert_eq!(found, want.as_str(), "{case:?}");
    }
}

#[test]
fn dates_match_swift() {
    let cases = input("dates.json");
    let expected = golden_json("dates.json");
    let text = |item: &Json, key: &str| item.get(key).and_then(Json::as_str).map(String::from);
    for (case, want) in cases.get("resolve").unwrap().as_array().unwrap().iter().zip(expected.get("resolve").unwrap().as_array().unwrap()) {
        let zone = Zone::named(&text(case, "zone").unwrap()).unwrap();
        let fields = CaptureDateFields {
            original: text(case, "original"),
            original_offset: text(case, "originalOffset"),
            digitized: text(case, "digitized"),
            digitized_offset: text(case, "digitizedOffset"),
            xmp_created: text(case, "xmp").and_then(|x| dates::xmp_clock(&x)),
        };
        let reading = dates::resolve(&fields, zone);
        assert_eq!(reading.date.map(|d| d as f64), want.get("date").and_then(Json::as_f64), "{case:?}");
        assert_eq!(reading.capture_time_zone, text(want, "captureTimeZone"), "{case:?}");
        assert_eq!(reading.read_in_fallback, want.get("fallbackTimeZone").is_some(), "{case:?}");
        if let Some(date) = reading.date {
            let shown = dates::zone(reading.capture_time_zone.as_deref(), None, false, zone);
            assert_eq!(Some(shown.offset_at(date) as i64), want.get("offset").and_then(Json::as_i64), "{case:?}");
        }
    }
    for (case, want) in cases.get("quickTime").unwrap().as_array().unwrap().iter().zip(expected.get("quickTime").unwrap().as_array().unwrap()) {
        let text = case.as_str().unwrap();
        assert_eq!(dates::quick_time_date(text).map(|d| d as f64), want.get("date").and_then(Json::as_f64), "{text}");
        assert_eq!(dates::quick_time_offset(text), want.get("offset").and_then(Json::as_str).map(String::from), "{text}");
    }
    let now = 1_800_000_000;
    for (case, want) in cases.get("infer").unwrap().as_array().unwrap().iter().zip(expected.get("infer").unwrap().as_array().unwrap()) {
        let zone = Zone::named(&text(case, "zone").unwrap()).unwrap();
        let mode = DateFallback::parse(&text(case, "mode").unwrap()).unwrap();
        let result = dates::infer(&text(case, "filename").unwrap(), case.get("modified").unwrap().as_f64().unwrap(), mode, zone, now);
        match (result, want) {
            (None, Json::Null) => {}
            (Some(found), Json::Object(_)) => {
                assert_eq!(Some(found.date), want.get("date").and_then(Json::as_f64), "{case:?}");
                assert_eq!(Some(found.source.as_str()), want.get("source").and_then(Json::as_str), "{case:?}");
                let shown = dates::zone(None, found.zone, true, zone);
                assert_eq!(Some(shown.offset_at(found.date as i64) as i64), want.get("offset").and_then(Json::as_i64), "{case:?}");
            }
            (found, want) => panic!("{case:?}: Rust {found:?}, Swift {want:?}"),
        }
    }
}

fn sha(text: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

/// The same 3,000 records as the app's conformance tests make for this golden.
#[test]
fn a_large_digest_list_compresses_as_swift_does() {
    let records: Vec<DigestRecord> = (0..3000i64)
        .map(|i| DigestRecord {
            path: format!("Archive {}/{}/IMG_{:05}.JPG", i % 13, 2000 + i % 25, i),
            size: i * 7919 % 50_000_000,
            modified: 1_500_000_000 + i * 3571,
            sha256: sha(&format!("s{i}")),
            dropbox: (i % 2 == 0).then(|| sha(&format!("d{i}"))),
            file_number: None,
        })
        .collect();
    let swift = golden("digests/large.digests");
    assert_eq!(digest_list::decode(&swift).unwrap().len(), 3000);
    assert_eq!(compression::inflate(&swift[5..], 1 << 30).unwrap(), digest_list::encode_body(&records));
    assert!(digest_list::encode(&records) == swift, "large digest list compressed bytes differ");
}

/// The same 2,000 rows as the app's conformance tests make for this golden.
#[test]
fn a_large_rows_shard_compresses_as_swift_does() {
    let rows: Vec<Row> = (0..2000i64)
        .map(|i| {
            let kind = if i % 10 == 0 { browse_index::Kind::Video } else { browse_index::Kind::Photo };
            let mut row = Row::new(&format!("Archive/{}/IMG_{:05}.HEIC", 2000 + i % 25, i), i * 7919 % 50_000_000, 1_500_000_000 + i * 3571, kind);
            row.sha256 = Some(hex(&sha(&format!("s{i}"))));
            row.date = Some(1_500_000_000.0 + i as f64 * 3571.5);
            row.offset = Some((i % 5 - 2) * 3600);
            if i % 3 == 0 {
                row.location = Some(vec![(i % 90) as f64 + 0.123456, -((i % 180) as f64) - 0.654321]);
            }
            if i % 4 == 0 {
                row.camera = Some(format!("Camera {}", i % 6));
                row.width = Some(4032);
                row.height = Some(3024);
            }
            row
        })
        .collect();
    let swift = golden("rows/large.rows");
    let body = compression::inflate(&swift[5..], 1 << 30).unwrap();
    assert!(browse_index::shard_body(&rows) == body, "large rows body differs");
    assert!(browse_index::encode_shard(&rows) == swift, "large rows compressed bytes differ");
}

fn future(name: &str) -> Json {
    Json::parse(&std::fs::read(root().join("future").join(name)).unwrap()).unwrap()
}

/// What a later build may write, which this one must read around: `conformance/format/future/`.
#[test]
fn a_shard_with_rows_this_build_cant_read_keeps_the_rest() {
    let fixture = future("rows.json");
    let body = rows_body(fixture.get("rows").unwrap());
    let mut shard = b"PFBR".to_vec();
    shard.push(browse_index::ROW_FORMAT);
    shard.extend(compression::deflate(&body));
    let read: Vec<String> = browse_index::decode_shard(&shard).unwrap().into_iter().map(|row| row.path).collect();
    let readable: Vec<String> = fixture.get("readable").unwrap().as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
    assert_eq!(read, readable);
}

#[test]
fn a_digest_list_with_tags_this_build_doesnt_know_reads_the_rest() {
    let fixture = future("digests.json");
    let body: Vec<u8> = {
        let text = fixture.get("body").unwrap().as_str().unwrap();
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
    };
    let mut data = digest_list::MAGIC.to_vec();
    data.push(digest_list::VERSION);
    data.extend(compression::deflate(&body));
    let expected: Vec<DigestRecord> = fixture
        .get("records")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|item| DigestRecord {
            path: item.get("path").unwrap().as_str().unwrap().into(),
            size: item.get("size").unwrap().as_i64().unwrap(),
            modified: item.get("modified").unwrap().as_i64().unwrap(),
            sha256: digest(item.get("sha256").unwrap().as_str().unwrap()).unwrap(),
            dropbox: item.get("dropbox").and_then(Json::as_str).map(|h| digest(h).unwrap()),
            file_number: None,
        })
        .collect();
    assert_eq!(digest_list::decode(&data).unwrap(), expected);
    // The previous layout (version 1) is never read as this one.
    data[4] = 1;
    assert!(digest_list::decode(&data).is_err());
}

/// The shard body `{"rows":[...]}` for rows given as JSON, compact with sorted keys.
fn rows_body(rows: &Json) -> Vec<u8> {
    Json::Object(BTreeMap::from([("rows".to_string(), rows.clone())])).to_compact().into_bytes()
}

/// Shared files whose value `version` is newer than a reader knows: each is still an envelope every reader decodes
/// (the lock is the writer's), and the files a reader may write are among them.
#[test]
fn files_with_newer_value_versions_still_decode() {
    let fixture = future("value-versions.json");
    let files = fixture.get("files").unwrap().as_object().unwrap();
    for (path, file) in files {
        let envelope = flock_format::envelope::Envelope::decode(file.to_compact().as_bytes()).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(envelope.format, flock_format::envelope::CURRENT_FORMAT, "{path}");
    }
    for path in fixture.get("writable").unwrap().as_array().unwrap() {
        assert!(files.contains_key(path.as_str().unwrap()), "{path:?} isn't one of the files");
    }
}

/// A record's file number is extension tag 2: 8 bytes, little-endian, after the Dropbox hash.
#[test]
fn a_file_number_is_tag_two() {
    let record = DigestRecord {
        path: "a.jpg".into(),
        size: 3,
        modified: 1,
        sha256: [7; 32],
        dropbox: Some([8; 32]),
        file_number: Some(0x0102_0304_0506_0708),
    };
    let body = digest_list::encode_body(std::slice::from_ref(&record));
    let tail: Vec<u8> = [&[1u8, 32][..], &[8; 32], &[2, 8], &[8, 7, 6, 5, 4, 3, 2, 1]].concat();
    assert!(body.ends_with(&tail), "{body:?}");
    assert_eq!(body[body.len() - tail.len() - 1], tail.len() as u8, "the extension area's length");
    assert_eq!(digest_list::decode(&digest_list::encode(std::slice::from_ref(&record))).unwrap(), vec![record]);
}

/// The vectors a golden prints file decodes to, as Swift read them back.
fn swift_decoded(encoding: Encoding) -> BTreeMap<String, Vec<f32>> {
    let decoded = golden_json("prints/decoded.json");
    let object = decoded.get(encoding.as_str()).unwrap().as_object().unwrap();
    object.iter().map(|(path, values)| (path.clone(), values.as_array().unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect())).collect()
}

fn input_prints() -> BTreeMap<String, Vec<f32>> {
    let input = input("prints.json");
    let object = input.get("prints").unwrap().as_object().unwrap();
    object.iter().map(|(path, values)| (path.clone(), values.as_array().unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect())).collect()
}

/// The large prints, from the formula the app's conformance tests use for this golden.
fn large_prints() -> BTreeMap<String, Vec<f32>> {
    (0..300)
        .map(|i: i64| {
            let path = format!("Archive/{}/IMG_{:05}.HEIC", 2000 + i % 25, i);
            (path, (0..512).map(|j: i64| ((i * 31 + j * 17) % 255 - 127) as f32 / 128.0).collect())
        })
        .collect()
}

#[test]
fn prints_match_swift() {
    for encoding in Encoding::ALL {
        let name = encoding.as_str();
        let swift = golden(&format!("prints/{name}.prints"));
        let read = prints::decode(&swift).unwrap();
        assert_eq!((read.encoding, read.width), (encoding, 6));
        assert_eq!(read.prints, swift_decoded(encoding), "{name}: the vectors Swift reads back");
        assert_eq!(prints::encode(&input_prints(), encoding).unwrap(), swift, "{name}: the bytes Swift writes");
        let large = golden(&format!("prints/large-{name}.prints"));
        assert_eq!(prints::encode(&large_prints(), encoding).unwrap(), large, "large {name}");
        assert_eq!(prints::decode(&large).unwrap().prints.len(), 300);
    }
}

#[test]
fn settings_read_as_swift_reads_them() {
    use flock_format::settings::{self, Category, Person, Templates};
    let input = input("settings.json");
    let swift = golden_json("settings.json");
    let check = |kind: &str, golden: &str, read: &dyn Fn(&Json) -> Option<Json>| {
        let values = input.get(kind).unwrap().as_array().unwrap();
        let expected = swift.get(golden).unwrap().as_array().unwrap();
        assert_eq!(values.len(), expected.len(), "{kind}");
        for (index, (value, expected)) in values.iter().zip(expected).enumerate() {
            assert_eq!(&read(value).unwrap_or(Json::Null), expected, "{kind} {index}");
        }
    };
    // The goldens hold values without their files' IDs, which the readers check apart.
    const ID: &str = "0f8e2c3a-5b7d-4e1f-9a2b-3c4d5e6f7a8b";
    check("person", "person", &|v| Person::from_value(ID, v).map(|p| p.to_json()));
    check("category", "category", &|v| Category::from_value(ID, v).map(|c| c.to_json()));
    check("templates", "templates", &|v| Templates::from_value(v).map(|t| t.to_json()));
    check("collection", "companionFolders", &|v| {
        settings::companion_folders_value(v).map(|folders| {
            let list = Json::Array(folders.iter().map(|f| f.to_json()).collect());
            flock_format::json::ObjectBuilder::new().set("companionFolders", list).build()
        })
    });
    // With the apps' defaults where the file has no readable list.
    check("collection", "companionFoldersInUse", &|v| {
        let envelope = flock_format::envelope::Envelope::new(settings::COLLECTION_KIND, "", 1, 0, "0123456789abcdef0123456789abcdef", v.clone());
        Some(Json::Array(settings::companion_folders(Some(&envelope)).iter().map(|f| f.to_json()).collect()))
    });
}
