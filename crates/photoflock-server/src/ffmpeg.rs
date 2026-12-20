//! Video frames made by an `ffmpeg` program, where the system has no frameworks for videos (a NAS, Windows): the
//! container image carries one built for this (`/ffmpeg`, see the Dockerfile); elsewhere `PHOTOFLOCK_FFMPEG` names one,
//! else the first `ffmpeg` on the `PATH` is used. Without one, videos get no picture made here, as before.
//!
//! One frame at a time, on one thread, each run stopped after [`TIME_LIMIT`]: a long or damaged video never holds up a
//! pass, and a NAS's memory is spared (one decoder at a time).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long one frame may take before the run is stopped.
const TIME_LIMIT: Duration = Duration::from_secs(60);
/// The most read back from one run: a frame's JPEG is far smaller.
const OUTPUT_LIMIT: u64 = 16 << 20;
/// Where the container image keeps its own.
const IMAGE_FFMPEG: &str = "/ffmpeg";

/// One run at a time, whichever thread asks.
static RUNNING: Mutex<()> = Mutex::new(());

/// The `ffmpeg` this server runs, if it has one (looked for once).
pub fn program() -> Option<&'static Path> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            if let Some(named) = std::env::var_os("PHOTOFLOCK_FFMPEG").filter(|n| !n.is_empty()) {
                return Some(PathBuf::from(named));
            }
            let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
            let image = Path::new(IMAGE_FFMPEG);
            if image.is_file() {
                return Some(image.to_path_buf());
            }
            std::env::split_paths(&std::env::var_os("PATH")?).map(|folder| folder.join(name)).find(|p| p.is_file())
        })
        .as_deref()
}

/// A frame of the video open as `file`: a second in (a shorter one's first, near what the Mac's gives), turned upright by
/// the video's own rotation, at most `long_edge` on its long edge, as a JPEG of about `quality`. Nil without an
/// `ffmpeg`, or when it can't read the video in time.
pub fn frame(file: &std::fs::File, long_edge: u32, quality: u8) -> Option<Vec<u8>> {
    let program = program()?;
    let _one = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
    // A second in; a clip shorter than that has no frame there, so its first.
    [Some("1"), None].into_iter().find_map(|at| run(program, file, at, long_edge, quality))
}

fn run(program: &Path, file: &std::fs::File, at: Option<&str>, long_edge: u32, quality: u8) -> Option<Vec<u8>> {
    let mut command = Command::new(program);
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-threads", "1", "-filter_threads", "1"]);
    // The key frame at or before it, as the Mac's: one frame decoded, not every frame since the last key frame.
    if let Some(at) = at {
        command.args(["-noaccurate_seek", "-ss", at]);
    }
    // On Linux the open file itself, as the child's standard input reopened (`/proc/self/fd/0`, so it can seek), never
    // a path another file could be swapped in at; elsewhere its path, checked to be the same file before and after.
    #[cfg(target_os = "linux")]
    let (input, path) = (String::from("file:/dev/stdin"), None::<PathBuf>);
    #[cfg(not(target_os = "linux"))]
    let (input, path) = {
        let path = crate::photos::path_of(file)?;
        (format!("file:{}", path.to_str()?), Some(path))
    };
    let same = || path.as_deref().is_none_or(|path| crate::photos::same_file(file, path));
    if !same() {
        return None;
    }
    // mjpeg's scale is 2 (best) to 31: JPEG quality 90 is about 4.
    let scale = (2 + 100u32.saturating_sub(quality.into()) * 29 / 200).clamp(2, 31);
    command
        .args(["-i", &input, "-frames:v", "1", "-an", "-sn", "-dn"])
        .args([
            "-vf",
            &format!(
                // Never larger than the frame (turned upright first, so `iw`, `ih` are upright).
                "scale='min({long_edge},iw)':'min({long_edge},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuvj420p"
            ),
        ])
        .args(["-c:v", "mjpeg", "-q:v", &scale.to_string(), "-f", "image2", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    command.stdin(Stdio::from(file.try_clone().ok()?));
    #[cfg(not(target_os = "linux"))]
    command.stdin(Stdio::null());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut jpeg = Vec::new();
        (&mut stdout).take(OUTPUT_LIMIT + 1).read_to_end(&mut jpeg).ok().map(|_| jpeg)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < TIME_LIMIT => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let jpeg = reader.join().ok().flatten()?;
    let fine = status.is_some_and(|s| s.success()) && !jpeg.is_empty() && jpeg.len() as u64 <= OUTPUT_LIMIT;
    (fine && same() && flock_media::thumbnail::jpeg_size(&jpeg).is_some()).then_some(jpeg)
}
