//! Times the preview maker over real photos, read only: `cargo run --release -p flock-media --example preview_bench --
//! LIST [EDGE]`, where LIST is a file of paths, one a line. Each file is read into memory first, so the times are the
//! maker's alone (decode, resize, turn, encode), apart from the read. Prints a line per kind: files, previews made,
//! skips, average read, average make with `preview::make` (DCT scale down to `MIN_SCALE` of the edge) and with
//! `thumbnail::make` (a DCT scale at least the edge), and average output sizes.

use flock_media::preview::{self, Input, QUALITY};
use flock_media::thumbnail;
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Default)]
struct Totals {
    files: usize,
    made: usize,
    skipped: BTreeMap<&'static str, usize>,
    read_s: f64,
    read_bytes: u64,
    preview_s: f64,
    preview_bytes: u64,
    exact_s: f64,
    exact_bytes: u64,
    exact_made: usize,
    edges: BTreeMap<u32, usize>,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let list = args.next().expect("a file listing paths");
    let edge: u32 = args.next().map(|e| e.parse().expect("an edge")).unwrap_or(preview::EDGE);
    let mut totals: BTreeMap<&'static str, Totals> = BTreeMap::new();
    for path in std::fs::read_to_string(list).unwrap().lines().filter(|l| !l.is_empty()) {
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let (kind, input) = match ext.as_str() {
            "jpg" | "jpeg" => ("jpeg", Input::Jpeg),
            "cr2" | "nef" | "arw" | "rw2" | "dng" => ("raw", Input::Raw),
            _ => continue,
        };
        let t = totals.entry(kind).or_default();
        let started = Instant::now();
        let Ok(bytes) = std::fs::read(path) else { continue };
        t.read_s += started.elapsed().as_secs_f64();
        t.read_bytes += bytes.len() as u64;
        t.files += 1;
        let started = Instant::now();
        let made = preview::make(bytes.as_slice(), input, edge, QUALITY, 1, 1 << 30);
        t.preview_s += started.elapsed().as_secs_f64();
        match made {
            Ok(p) => {
                t.made += 1;
                t.preview_bytes += p.jpeg.len() as u64;
                *t.edges.entry(p.width.max(p.height)).or_default() += 1;
            }
            Err(skip) => *t.skipped.entry(skip.as_str()).or_default() += 1,
        }
        // The same at a DCT scale at least the edge (`thumbnail::make`), for comparison.
        let source = match input {
            Input::Jpeg => Some(bytes.clone()),
            Input::Raw => thumbnail::embedded(bytes.as_slice())
                .into_iter()
                .max_by_key(|e| (e.width.max(e.height), e.length))
                .filter(|e| e.width.max(e.height) >= preview::MIN_RAW_PREVIEW)
                .map(|e| bytes[e.offset as usize..(e.offset + e.length) as usize].to_vec()),
        };
        if let Some(source) = source {
            let started = Instant::now();
            if let Some((jpeg, _, _)) = thumbnail::make(&source, edge, QUALITY) {
                t.exact_s += started.elapsed().as_secs_f64();
                t.exact_bytes += jpeg.len() as u64;
                t.exact_made += 1;
            }
        }
    }
    for (kind, t) in totals {
        let per = |s: f64, n: usize| if n == 0 { 0.0 } else { s * 1000.0 / n as f64 };
        let kb = |b: u64, n: usize| if n == 0 { 0.0 } else { b as f64 / 1024.0 / n as f64 };
        println!(
            "{kind}: {} files ({:.1} MB avg), {} made, skipped {:?}; read {:.0} ms avg; preview::make {:.0} ms avg, {:.0} KB avg; \
             thumbnail::make (exact) {:.0} ms avg, {:.0} KB avg over {}",
            t.files,
            t.read_bytes as f64 / 1e6 / t.files.max(1) as f64,
            t.made,
            t.skipped,
            per(t.read_s, t.files),
            per(t.preview_s, t.files),
            kb(t.preview_bytes, t.made),
            per(t.exact_s, t.exact_made),
            kb(t.exact_bytes, t.exact_made),
            t.exact_made,
        );
        let top: Vec<String> = {
            let mut edges: Vec<_> = t.edges.into_iter().collect();
            edges.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            edges.into_iter().take(6).map(|(e, n)| format!("{e}px×{n}")).collect()
        };
        println!("  long edges made: {}", top.join(", "));
    }
}
