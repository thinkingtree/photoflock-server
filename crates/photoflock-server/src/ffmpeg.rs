//! Video frames made by an `ffmpeg` program on Linux (a NAS), which has no frameworks for videos: the container image
//! carries one built for this (`/ffmpeg`, see the Dockerfile); elsewhere on Linux `PHOTOFLOCK_FFMPEG` names one, else
//! the first `ffmpeg` in an absolute folder of the `PATH` is used (`off`: none). Without one, videos get no picture
//! made here. A Mac uses its own frameworks; Windows has none yet.
//!
//! One frame at a time, on one thread, each run stopped after [`TIME_LIMIT`] or as soon as the caller stops: a long or
//! damaged video never holds up a pass, and a NAS's memory is spared (one decoder at a time). HDR videos aren't
//! tone-mapped, so their frames look flatter than the Mac's.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
#[cfg(target_os = "linux")]
use std::{
    io::Read,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// How long one frame may take before the run is stopped.
#[cfg(target_os = "linux")]
const TIME_LIMIT: Duration = Duration::from_secs(60);
/// The most read back from one run: a frame's JPEG is far smaller.
#[cfg(target_os = "linux")]
const OUTPUT_LIMIT: u64 = 16 << 20;
/// Where the container image keeps its own.
const IMAGE_FFMPEG: &str = "/ffmpeg";

/// One run at a time, whichever thread asks.
static RUNNING: Mutex<()> = Mutex::new(());
/// The program the server's settings chose (`set`); unset, the default is looked for.
static CHOSEN: RwLock<Option<Option<PathBuf>>> = RwLock::new(None);

/// The `ffmpeg` the setting names (`PHOTOFLOCK_FFMPEG`: an absolute path, or `off` for none), else the image's, else one on the
/// `PATH`. Always none off Linux.
pub fn configured(setting: Option<&str>) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    match setting {
        Some("off") => None,
        // Only an absolute path: the child runs with no environment, so a bare name has no PATH to be found on.
        Some(named) => Some(PathBuf::from(named)).filter(|p| p.is_absolute()),
        None => {
            let image = Path::new(IMAGE_FFMPEG);
            if image.is_file() {
                return Some(image.to_path_buf());
            }
            // Only absolute folders: a relative one would be wherever the server was started.
            std::env::split_paths(&std::env::var_os("PATH")?)
                .filter(|folder| folder.is_absolute())
                .map(|folder| folder.join("ffmpeg"))
                .find(|p| p.is_file())
        }
    }
}

/// Sets the program runs use (`Config::ffmpeg`), as the server opens.
pub fn set(program: Option<PathBuf>) {
    *CHOSEN.write().unwrap_or_else(|p| p.into_inner()) = Some(program);
}

/// The `ffmpeg` this server runs, if it has one.
pub fn program() -> Option<PathBuf> {
    if let Some(chosen) = CHOSEN.read().unwrap_or_else(|p| p.into_inner()).clone() {
        return chosen;
    }
    configured(std::env::var("PHOTOFLOCK_FFMPEG").ok().filter(|v| !v.is_empty()).as_deref())
}

/// A frame of the video open as `file`: the key frame a second in (a shorter clip's first, near what the Mac's gives),
/// turned upright by the video's own rotation, at most `long_edge` on its long edge, as a JPEG of about `quality`. Nil
/// without an `ffmpeg`, off Linux, when it can't read the video in time, or once `stopped` says so.
pub fn frame(file: &std::fs::File, long_edge: u32, quality: u8, stopped: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        let program = program()?;
        let _one = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
        if stopped() {
            return None;
        }
        match run(&program, file, Some("1"), long_edge, quality, stopped) {
            Run::Made(jpeg) => Some(jpeg),
            // Shorter than a second: nothing there, so its first frame.
            Run::Empty => match run(&program, file, None, long_edge, quality, stopped) {
                Run::Made(jpeg) => Some(jpeg),
                _ => None,
            },
            Run::Failed => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, long_edge, quality, stopped, &RUNNING);
        None
    }
}

#[cfg(target_os = "linux")]
enum Run {
    Made(Vec<u8>),
    /// Ran to its end and made nothing: no frame at that time.
    Empty,
    /// Failed, timed out, or stopped.
    Failed,
}

/// One run, reading the open file itself as its standard input reopened (`/proc/self/fd/0`, so it can seek), never a
/// path another file could be swapped in at.
#[cfg(target_os = "linux")]
fn run(program: &Path, file: &std::fs::File, at: Option<&str>, long_edge: u32, quality: u8, stopped: &dyn Fn() -> bool) -> Run {
    let Ok(input) = file.try_clone() else { return Run::Failed };
    let mut command = Command::new(program);
    // Nothing from the server's environment (`FFREPORT`, proxies) reaches it.
    command.env_clear();
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-threads", "1", "-filter_threads", "1"]);
    // The key frame at or before it, as the Mac's: one frame decoded, not every frame since the last key frame.
    if let Some(at) = at {
        command.args(["-noaccurate_seek", "-ss", at]);
    }
    // mjpeg's scale is 2 (best) to 31: JPEG quality 90 is 3, 80 is 4.
    let scale = (2 + 100u32.saturating_sub(quality.into()) * 29 / 200).clamp(2, 31);
    // Square pixels first (DV's aren't), then never larger than the frame (turned upright already, so `iw`, `ih` are
    // upright).
    let filters = format!(
        "scale='iw*sar':'ih',setsar=1,scale='min({long_edge},iw)':'min({long_edge},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuvj420p"
    );
    command
        .args(["-protocol_whitelist", "file,pipe", "-i", "file:/dev/stdin", "-frames:v", "1", "-an", "-sn", "-dn", "-vf", &filters])
        .args(["-threads", "1", "-c:v", "mjpeg", "-q:v", &scale.to_string(), "-f", "image2", "pipe:1"])
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else { return Run::Failed };
    let stop = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let Some(mut stdout) = child.stdout.take() else {
        stop(&mut child);
        return Run::Failed;
    };
    let reader = std::thread::Builder::new().name("ffmpeg output".into()).spawn(move || {
        let mut jpeg = Vec::new();
        (&mut stdout).take(OUTPUT_LIMIT + 1).read_to_end(&mut jpeg).ok().map(|_| jpeg)
    });
    let Ok(reader) = reader else {
        stop(&mut child);
        return Run::Failed;
    };
    let started = Instant::now();
    let finished = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if started.elapsed() < TIME_LIMIT && !stopped() => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                stop(&mut child);
                break false;
            }
        }
    };
    let Some(jpeg) = reader.join().ok().flatten() else { return Run::Failed };
    if !finished || jpeg.len() as u64 > OUTPUT_LIMIT {
        Run::Failed
    } else if jpeg.is_empty() {
        Run::Empty
    } else if flock_media::thumbnail::jpeg_size(&jpeg).is_some() {
        Run::Made(jpeg)
    } else {
        Run::Failed
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_named_program_or_none() {
        assert_eq!(configured(Some("off")), None);
        assert_eq!(configured(Some("/opt/ffmpeg")), Some(PathBuf::from("/opt/ffmpeg")));
        assert_eq!(configured(Some("ffmpeg")), None);
    }
}
