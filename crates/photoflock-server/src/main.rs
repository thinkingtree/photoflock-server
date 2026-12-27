use photoflock_server::config::{Config, LibrarySource, UNDECIDED};
use photoflock_server::server::{check_health, Server};
use photoflock_server::status::{Finished, Phase};
use photoflock_server::{Helper, Next};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod service;

/// On the static Linux build (the Docker image), mimalloc rather than musl's allocator: see Cargo.toml.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn log(message: &str) {
    eprintln!("{} {message}", flock_format::time::iso8601(flock_format::time::now()));
}

/// Set to stop: by SIGTERM or SIGINT, Ctrl-C or the console closing, or the service manager.
static STOP: AtomicBool = AtomicBool::new(false);
/// Set once the server has stopped, for a Windows console closing, which ends the process when its handler returns.
static STOPPED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn stop_on_signals() {
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

/// Ctrl-C and Ctrl-Break stop the server; so do the console closing and the system shutting down, which end the
/// process once the handler returns: it waits a few seconds for the server to stop first. A user signing out is
/// ignored: a console started outside a sign-in (by Task Scheduler) is told when anyone signs out.
#[cfg(windows)]
fn stop_on_signals() {
    use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT};
    unsafe extern "system" fn on_control(event: u32) -> windows_sys::core::BOOL {
        if event == CTRL_LOGOFF_EVENT {
            return 1;
        }
        STOP.store(true, Ordering::SeqCst);
        if event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT {
            for _ in 0..45 {
                if STOPPED.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        1
    }
    // SAFETY: a handler with the signature the system calls.
    unsafe { SetConsoleCtrlHandler(Some(on_control), 1) };
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    if args.first().map(String::as_str) == Some("service") {
        std::process::exit(service::command(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--health") {
        // The same settings the daemon reads (environment and the rest of the command line): with the page off there
        // is nothing to ask, and the container counts as healthy while it runs.
        let healthy = match Config::from_args(args.into_iter().skip(1)) {
            Ok(config) => config.status.is_none_or(check_health),
            Err(_) => false,
        };
        std::process::exit(if healthy { 0 } else { 1 });
    }
    stop_on_signals();
    let code = run(args);
    STOPPED.store(true, Ordering::SeqCst);
    std::process::exit(code);
}

/// The server, until it's stopped (`STOP`) or has run its one pass: the process's exit code.
fn run(args: Vec<String>) -> i32 {
    let config = match Config::from_args(args.into_iter()) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    // Windows has no container to make the data folder: the default one is made here, its own user's and the
    // administrators' only (files there take the folder's permissions). And one server at a time uses it.
    #[cfg(windows)]
    let _held = {
        use photoflock_server::windows::{current_user, hold_data_folder, restrict_folder};
        if config.data == photoflock_server::config::default_data() && !config.data.exists() {
            if let Err(e) = std::fs::create_dir_all(&config.data) {
                log(&format!("can't start: data {}: {e}", config.data.display()));
                return 1;
            }
            // Never left readable by every user: without its permissions limited, it's removed and nothing starts.
            let limited = current_user()
                .ok_or_else(|| "this process's user couldn't be told".to_string())
                .and_then(|user| restrict_folder(&config.data, &[&user], false));
            if let Err(e) = limited {
                let _ = std::fs::remove_dir(&config.data);
                log(&format!("can't start: the data folder {}'s permissions couldn't be limited: {e}", config.data.display()));
                return 1;
            }
        }
        match config.data.is_dir().then(|| hold_data_folder(&config.data)).transpose() {
            Ok(held) => held,
            Err(message) => {
                log(&format!("can't start: {message}"));
                return 1;
            }
        }
    };
    let mut helper = match Helper::open(config) {
        Ok(helper) => helper,
        Err(message) => {
            log(&format!("can't start: {message}"));
            if let Some(file) = photoflock_server::config::default_settings_file() {
                log(&format!("(settings are read from {} when it's there, under the environment's)", file.display()));
            }
            return 1;
        }
    };
    log(&format!("photoflock-server {} as device {} (\"{}\")", photoflock_server::VERSION, helper.id, helper.config.name));
    match &helper.link {
        Some(link) => {
            let state = link.snapshot();
            let text = |key: &str| state.get(key).and_then(flock_format::json::Json::as_str).map(String::from);
            let connected = state.get("connected").and_then(flock_format::json::Json::as_bool) == Some(true);
            log(&match (helper.library.is_ready(), connected, text("folder"), text("problem")) {
                (true, _, Some(folder), _) => format!("library: Dropbox, {folder}/.photoflock"),
                (_, _, _, Some(problem)) => format!("library: Dropbox, not ready: {problem}"),
                // Signed in: the library is opened in the background, and the status page says when it's ready.
                (false, true, Some(folder), None) => format!("library: Dropbox, opening {folder}/.photoflock"),
                (false, true, None, None) => "library: Dropbox, connected: choose the library's folder on the status page".into(),
                _ => "library: Dropbox, not connected yet: connect it on the status page".into(),
            });
        }
        None if helper.config.library_source == LibrarySource::Undecided => log(&format!("library: {UNDECIDED}")),
        None => log(&format!("library: the folder {}", helper.config.library.display())),
    }
    log(&match &helper.config.library_photos {
        Some(folder) => format!("library's photos: {} (read-only)", folder.display()),
        None => "library's photos: not read (nothing mounted beside the library's .photoflock)".into(),
    });
    if cfg!(target_os = "linux") {
        log(&match &helper.config.ffmpeg {
            Some(program) => format!("videos' thumbnails: made by {}", program.display()),
            None => "videos' thumbnails: none made here (no ffmpeg)".into(),
        });
    }
    // Kept for as long as the process runs: dropping it would end the advertisement.
    let mut _bonjour = None;
    let mut _remote = None;
    // Who may manage the helper from its status page: opened before the API, which signs apps' browsers in.
    let owner = match helper.config.status {
        Some(_) => match photoflock_server::owner::Owner::open(&helper.config.data.join("owner.sqlite"), helper.clock(), log) {
            Ok(owner) => Some(std::sync::Arc::new(owner)),
            Err(message) => {
                log(&format!("status page not started: {message}"));
                None
            }
        },
        None => None,
    };
    let console = helper.config.status.zip(owner.clone()).map(|(address, owner)| photoflock_server::api::Console { owner, port: address.port() });
    let (access, keys) = match helper.config.api {
        Some(address) => match photoflock_server::api::start_for(&mut helper, address, console, log) {
            Ok(running) => {
                _bonjour = running.bonjour;
                _remote = running.remote;
                (Some(running.access), Some(running.keys))
            }
            Err(message) => {
                log(&format!("API not started: {message}"));
                (None, None)
            }
        },
        None => (None, None),
    };
    if let (Some(address), Some(owner)) = (helper.config.status, owner) {
        let server = Server {
            status: helper.status.clone(),
            owner,
            hosts: helper.config.status_hosts.clone(),
            clock: helper.clock(),
            access,
            keys,
            link: helper.link.clone(),
            undecided: helper.config.library_source == LibrarySource::Undecided,
            inboxes: Some(helper.inboxes.clone()),
        };
        match server.start(address) {
            Ok(bound) => log(&format!("status page on http://{bound}/")),
            Err(e) => log(&format!("status page not started: {address}: {e}")),
        }
    }
    // The signal handler sets STOP; a pass watches the helper's own flag, so it's copied there as it changes.
    let stop = helper.stop.clone();
    std::thread::spawn(move || loop {
        if STOP.load(Ordering::SeqCst) {
            stop.store(true, Ordering::SeqCst);
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    });
    if helper.config.interval.is_some() {
        helper.watch_inbox(log);
    }
    // The first pass starts at once; then each waits for the next full pass, or a change in the Inbox.
    let mut next = Next::Pass;
    let mut due: Option<Instant> = None;
    loop {
        match next {
            Next::Stop => break,
            Next::Pass => due = full_pass(&mut helper),
            Next::Folders(folders) => inbox_pass(&mut helper, &folders),
        }
        let (Some(until), false) = (due, helper.stop.load(Ordering::SeqCst)) else { break };
        helper.status.phase(Phase::Idle);
        next = helper.wait(until);
        if next == Next::Pass && helper.library_changed() && !helper.stop.load(Ordering::SeqCst) {
            log("the library changed (connected or chosen on the page): passing now");
        }
    }
    helper.status.phase(Phase::Stopping);
    log("stopped");
    0
}

/// A pass over everything, logged and shown on the page: when the next is due, unless the helper runs one pass only.
fn full_pass(helper: &mut Helper) -> Option<Instant> {
    let started = Instant::now();
    let outcome = helper.pass();
    // With the library changed meanwhile, the next pass is now (the wait ends at once).
    let next = helper.config.interval.map(|interval| helper.now() + if helper.library_changed() { 0 } else { interval as i64 });
    let mut finished = Finished { at: helper.now(), seconds: started.elapsed().as_secs_f64(), ..Default::default() };
    match outcome {
        Ok(report) => {
            report_problems(helper, &report.problems);
            let describe = |o: &Option<photoflock_server::publish::Outcome>| o.as_ref().map(|o| o.describe());
            log(&format!(
                "pass: {} files ({} read, {} unchanged, {} unreadable, {} changing), {:.1} MB hashed in {:.1}s; archive {}; facts {}; browse index {}; thumbnails {}; previews {}{}",
                report.files,
                report.read,
                report.reused,
                report.unreadable,
                report.in_flux,
                report.bytes_hashed as f64 / 1e6,
                finished.seconds,
                report.archive.as_deref().unwrap_or("none"),
                describe(&report.facts).unwrap_or_else(|| "-".into()),
                describe(&report.base).unwrap_or_else(|| "-".into()),
                report.thumbnails.as_ref().map(|t| format!("{} made, {} with none, {} forgotten", t.made, t.missing, t.forgotten)).unwrap_or_else(|| "-".into()),
                report
                    .previews
                    .as_ref()
                    .map(|p| format!(
                        "{} made, {} the NAS's, {} with none, {} evicted, {} forgotten, {} left for the next pass",
                        p.made, p.nas, p.missing, p.evicted, p.forgotten, p.left
                    ))
                    .unwrap_or_else(|| "-".into()),
                report.note.as_ref().map(|n| format!("; {n}")).unwrap_or_default()
            ));
            // Windows makes pictures only from JPEGs and TIFF-based RAWs so far: said, so "with none" is explained.
            if cfg!(windows) {
                let thumbnails = report.thumbnails.as_ref().map_or(0, |t| t.missing);
                let previews = report.previews.as_ref().map_or(0, |p| p.missing);
                if thumbnails + previews > 0 {
                    log(&format!(
                        "{thumbnails} thumbnails and {previews} previews weren't made: on Windows they're made only from JPEGs and TIFF-based RAWs; HEIC, PNG, CR3 and videos get none yet"
                    ));
                }
            }
            if let Some(library) = &report.library {
                log(&format!(
                    "library: {} {} files ({} read), {} photos indexed from it, {} through Dropbox ({} downloaded), {} not read yet; facts {}; browse index {}{}",
                    library.id.as_deref().unwrap_or("-"),
                    library.files,
                    library.read,
                    library.mirrored,
                    library.from_dropbox,
                    library.downloaded.as_ref().map_or(0, |d| d.read),
                    library.not_read,
                    describe(&library.facts).unwrap_or_else(|| "-".into()),
                    describe(&library.base).unwrap_or_else(|| "-".into()),
                    library.note.as_ref().map(|n| format!("; {n}")).unwrap_or_default()
                ));
            }
            finished.files = report.files;
            finished.read = report.read;
            finished.complete = report.complete;
            finished.archive = report.archive;
            finished.facts = describe(&report.facts);
            finished.base = describe(&report.base);
            log_folders(&report.folders);
            finished.library = report.library.as_ref().map(|l| l.finished());
            finished.folders = report.folders.iter().map(|f| f.finished()).collect();
            finished.note = report.note;
        }
        Err(message) => {
            log(&format!("pass failed: {message}"));
            helper.status.problem(helper.now(), format!("pass failed: {message}"));
            finished.note = Some(format!("pass failed: {message}"));
        }
    }
    let stopping = helper.stop.load(Ordering::SeqCst);
    helper.status.finish_pass(finished, helper.catalog.count(false).ok(), if stopping { None } else { next });
    helper.config.interval.map(|interval| Instant::now() + Duration::from_secs(interval))
}

/// A pass over only the folders Dropbox said changed (the Inbox). The timed pass's time stands.
fn inbox_pass(helper: &mut Helper, folders: &[String]) {
    log(&format!("the Inbox changed in Dropbox ({}): passing over it", folders.join(", ")));
    let started = Instant::now();
    let report = helper.pass_folders(folders);
    report_problems(helper, &report.problems);
    log_folders(&report.folders);
    log(&format!("inbox pass: {:.1}s", started.elapsed().as_secs_f64()));
    helper.status.finish_folders(report.folders.iter().map(|f| f.finished()).collect());
}

/// A pass's problems on the page, and the first few in the log.
fn report_problems(helper: &Helper, problems: &[String]) {
    for problem in problems {
        helper.status.problem(helper.now(), problem.clone());
    }
    for problem in problems.iter().take(20) {
        log(&format!("problem: {problem}"));
    }
}

fn log_folders(folders: &[photoflock_server::FolderReport]) {
    let describe = |o: &Option<photoflock_server::publish::Outcome>| o.as_ref().map(|o| o.describe());
    for folder in folders {
        log(&format!(
            "{}: {} of {} photos indexed ({} downloaded); browse index {}{}",
            folder.folder,
            folder.indexed,
            folder.listed,
            folder.downloaded.as_ref().map_or(0, |d| d.read),
            describe(&folder.base).unwrap_or_else(|| "-".into()),
            folder.note.as_ref().map(|n| format!("; {n}")).unwrap_or_default()
        ));
    }
}
