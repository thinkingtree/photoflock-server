//! The server as a Windows service: `photoflock-server service install | uninstall | start | stop`, and `service run`,
//! which only the service manager starts. The service runs what the console runs (`crate::run`), with no command line
//! or environment of its own: its settings are `settings.conf` in the data folder, and its log is
//! `photoflock-server.log` there.

use crate::{log, STOP, STOPPED};
use photoflock_server::config::{default_data, default_settings_file};
use photoflock_server::windows::{is_reparse_point, restrict_folder, run_tool};
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

const NAME: &str = "PhotoFlockServer";
/// The service's own account (a virtual account Windows makes for it): no password, no rights beyond what it's
/// given. It reaches other machines as the computer, so a NAS share needs another account (see the README).
const ACCOUNT: &str = r"NT SERVICE\PhotoFlockServer";
const DISPLAY_NAME: &str = "PhotoFlock Server";
const DESCRIPTION: &str = "Indexes a photo folder for PhotoFlock and serves it to the household's devices.";
/// The inbound rule `install` adds for the server's program: the status page, the API, remote access and Bonjour.
const FIREWALL_RULE: &str = "PhotoFlock Server";
/// The log is moved aside (to `.old`) once it's this large, checked every few minutes.
const LOG_LIMIT: u64 = 10 << 20;

const USAGE: &str = "photoflock-server service install    the PhotoFlock Server service, started with Windows; as administrator
photoflock-server service uninstall  stops and removes it (its data folder is kept)
photoflock-server service start | stop
photoflock-server service run        (only the service manager runs this)";

/// The service's status handle, for the control handler to report a stop under way.
static HANDLE: OnceLock<ServiceStatusHandle> = OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

/// `photoflock-server service …`: the process's exit code.
pub fn command(args: &[String]) -> i32 {
    let done = match args.first().map(String::as_str) {
        Some("run") => {
            return match service_dispatcher::start(NAME, ffi_service_main) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("not started by the service manager ({e}). To run in this console, run photoflock-server without `service run`.");
                    1
                }
            };
        }
        Some("install") => install(),
        Some("uninstall") => uninstall(),
        Some("start") => start(),
        Some("stop") => stop(),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match done {
        Ok(message) => {
            println!("{message}");
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn service_main(_arguments: Vec<OsString>) {
    log_to_file(&default_data());
    let handler = |control| match control {
        ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
            STOP.store(true, Ordering::SeqCst);
            if let Some(handle) = HANDLE.get() {
                let _ = handle.set_service_status(status(ServiceState::StopPending, ServiceExitCode::NO_ERROR));
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = match service_control_handler::register(NAME, handler) {
        Ok(handle) => handle,
        Err(e) => {
            log(&format!("service: can't register with the service manager: {e}"));
            return;
        }
    };
    let _ = HANDLE.set(handle);
    let _ = handle.set_service_status(status(ServiceState::Running, ServiceExitCode::NO_ERROR));
    log("service: started");
    let code = crate::run(Vec::new());
    STOPPED.store(true, Ordering::SeqCst);
    // A failure the server logged: exited with its code, so the service manager's restart (set by `install`) applies.
    let exit = if code == 0 { ServiceExitCode::NO_ERROR } else { ServiceExitCode::ServiceSpecific(code as u32) };
    let _ = handle.set_service_status(status(ServiceState::Stopped, exit));
}

fn status(state: ServiceState, exit_code: ServiceExitCode) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: match state {
            // Told before shutdown (preshutdown), which waits for a stop longer than shutdown's few seconds.
            ServiceState::Running => ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN,
            _ => ServiceControlAccept::empty(),
        },
        exit_code,
        checkpoint: 0,
        // A pass stops between files, and a file being hashed is read to its end: a minute is plenty.
        wait_hint: if state == ServiceState::StopPending { Duration::from_secs(60) } else { Duration::ZERO },
        process_id: None,
    }
}

/// Sends what the server writes to its standard error (its log, and a panic's message) to `photoflock-server.log` in
/// `folder`: a service has no console. Past `LOG_LIMIT` it's moved to `.old` and a new one started.
fn log_to_file(folder: &Path) {
    let folder = folder.to_path_buf();
    if !folder.is_dir() || !open_log(&folder) {
        return;
    }
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(300));
        if std::fs::metadata(folder.join("photoflock-server.log")).is_ok_and(|m| m.len() > LOG_LIMIT) {
            open_log(&folder);
        }
    });
}

/// Opens the log (moved to `.old` first when it's past the limit) as the standard output and error.
fn open_log(folder: &Path) -> bool {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    let path = folder.join("photoflock-server.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        // The open log shares its deletion (std's default), so it can be renamed while written. The `.old` before goes
        // first: its handle may still be open, which a replace can't pass on older Windows.
        let old = folder.join("photoflock-server.log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, &old);
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else { return false };
    // Never closed: std reads the standard handles at each write, and a write may be under way on the old one.
    let handle = file.into_raw_handle();
    // SAFETY: an open file handle this process owns from here on.
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, handle);
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
    }
    true
}

fn install() -> Result<String, String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| format!("can't reach the service manager ({e}): run this as administrator"))?;
    let program = std::env::current_exe().map_err(|e| format!("can't tell where this program is: {e}"))?;
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: program.clone(),
        launch_arguments: vec!["service".into(), "run".into()],
        dependencies: vec![],
        // To read a NAS share, the service's Log On account is changed to one with access to it.
        account_name: Some(ACCOUNT.into()),
        account_password: None,
    };
    let data = default_data();
    // The data folder (and the one holding it) must be no link someone else made, before anything is installed.
    for folder in [data.parent().unwrap_or(&data), data.as_path()] {
        if is_reparse_point(folder) {
            return Err(format!("{} is a link or junction: remove it, then install again", folder.display()));
        }
    }
    let service = manager
        .create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
        .map_err(|e| format!("can't install the service ({e}): is it installed already? `photoflock-server service uninstall` first"))?;
    let _ = service.set_description(DESCRIPTION);
    // Restarted a minute after it fails, as a container would be.
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(60) };
    let _ = service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 60 * 60)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart.clone(), restart.clone(), restart]),
    });
    let _ = service.set_failure_actions_on_non_crash_failures(true);
    let mut notes = vec![format!("Installed the service {DISPLAY_NAME} ({NAME}), running {} as {ACCOUNT}.", program.display())];
    if !in_program_files(&program) {
        notes.push(format!(
            "Warning: {} isn't under Program Files, so users who can change that folder can change what the service runs. Move it there and install again.",
            program.display()
        ));
    }
    match prepare_data(&data) {
        Ok(note) => notes.push(note),
        Err(message) => {
            // Not left installed half made.
            drop(service);
            if let Ok(service) = open_service(ServiceAccess::DELETE) {
                let _ = service.delete();
            }
            return Err(format!("{message}\nThe service wasn't installed."));
        }
    }
    notes.push(match firewall_allow(&program) {
        Ok(()) => format!("Allowed {} through Windows Firewall on private and domain networks.", program.display()),
        Err(e) => format!("Couldn't add the firewall rule ({e}): allow {} for inbound connections yourself.", program.display()),
    });
    notes.push(format!(
        "Set the photo folder and the rest in {}, then: photoflock-server service start",
        default_settings_file().map_or_else(String::new, |f| f.display().to_string())
    ));
    Ok(notes.join("\n"))
}

/// Makes the data folder, readable and writable only by the service's account, the system and administrators, and
/// the administrators' own (whoever made it before): it holds the server's keys and Dropbox's token, and its
/// settings say what the service reads and writes. The folder holding it is the same. A settings file to fill in is
/// written unless there's one.
fn prepare_data(data: &Path) -> Result<String, String> {
    std::fs::create_dir_all(data).map_err(|e| format!("can't make the data folder {}: {e}", data.display()))?;
    if let Some(parent) = data.parent() {
        restrict_folder(parent, &[], true).map_err(|e| format!("can't limit who may change {}: {e}", parent.display()))?;
    }
    restrict_folder(data, &[ACCOUNT], true).map_err(|e| format!("can't limit who may read {}: {e}", data.display()))?;
    // A settings file found there may be anyone's from before the folder was limited: it's set aside, not used.
    let settings = data.join("settings.conf");
    let mut note = format!(
        "Data folder: {} (the service's, the system's and administrators' only; an account given it before, for a NAS share, must be given it again).",
        data.display()
    );
    if settings.exists() {
        let found = data.join("settings.conf.found");
        let _ = std::fs::remove_file(&found);
        std::fs::rename(&settings, &found).map_err(|e| format!("can't set aside {}: {e}", settings.display()))?;
        note += &format!(" The settings.conf there was moved to {}: copy what you want from it back.", found.display());
    }
    std::fs::write(&settings, SETTINGS_TEMPLATE).map_err(|e| format!("can't write {}: {e}", settings.display()))?;
    Ok(note)
}

/// Whether `program` is under Program Files, which only administrators may change.
fn in_program_files(program: &Path) -> bool {
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .iter()
        .filter_map(std::env::var_os)
        .filter_map(|folder| Path::new(&folder).canonicalize().ok())
        .any(|folder| program.canonicalize().is_ok_and(|p| p.starts_with(&folder)))
}

const SETTINGS_TEMPLATE: &str = "# PhotoFlock Server's settings: KEY=value, one to a line, no quotes. Lines starting with # are skipped.
# A setting in the environment wins over this file. They take effect when the service starts again:
#   photoflock-server service stop, then photoflock-server service start (as administrator).

# The photo folder, read and never written. A NAS share is named by its UNC path (\\\\nas\\photo): a service doesn't
# see drive letters mapped at sign-in. Its account must be able to read the share (see the docs).
#PHOTOFLOCK_PHOTOS=D:\\Photos

# The library's .photoflock folder on this PC (a Dropbox folder synced here, say). Unset: connect Dropbox on the
# status page, http://localhost:8787/
#PHOTOFLOCK_LIBRARY_FOLDER=C:\\Users\\you\\Dropbox\\Photos\\.photoflock

# The name devices show for this server (PC unless set).
#PHOTOFLOCK_NAME=Study PC

# Every other setting of `photoflock-server --help` works here too, such as:
#PHOTOFLOCK_INTERVAL=3600
";

fn firewall_allow(program: &Path) -> Result<(), String> {
    let _ = firewall_remove();
    run_tool(
        "netsh",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={FIREWALL_RULE}"),
            "dir=in",
            "action=allow",
            &format!("program={}", program.display()),
            "enable=yes",
            "profile=private,domain",
        ],
    )
}

fn firewall_remove() -> Result<(), String> {
    run_tool("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={FIREWALL_RULE}")])
}

fn open_service(access: ServiceAccess) -> Result<windows_service::service::Service, String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| format!("can't reach the service manager ({e}): run this as administrator"))?;
    manager.open_service(NAME, access).map_err(|e| format!("can't open the service {NAME} ({e}): is it installed, and is this run as administrator?"))
}

/// Asks the service to stop and waits for it (a minute at most).
fn stop_and_wait(service: &windows_service::service::Service) -> Result<(), String> {
    let state = service.query_status().map_err(|e| e.to_string())?.current_state;
    if state == ServiceState::Stopped {
        return Ok(());
    }
    if state != ServiceState::StopPending {
        service.stop().map_err(|e| format!("can't stop the service: {e}"))?;
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        if service.query_status().map_err(|e| e.to_string())?.current_state == ServiceState::Stopped {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("the service didn't stop within a minute".into())
}

fn uninstall() -> Result<String, String> {
    let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?;
    stop_and_wait(&service)?;
    service.delete().map_err(|e| format!("can't remove the service: {e}"))?;
    let _ = firewall_remove();
    Ok(format!("Removed the service {DISPLAY_NAME} and its firewall rule. Its data folder {} is kept.", default_data().display()))
}

fn start() -> Result<String, String> {
    let service = open_service(ServiceAccess::START | ServiceAccess::QUERY_STATUS)?;
    service.start::<&str>(&[]).map_err(|e| format!("can't start the service: {e}"))?;
    Ok(format!("Started. Its log: {}", default_data().join("photoflock-server.log").display()))
}

fn stop() -> Result<String, String> {
    let service = open_service(ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)?;
    stop_and_wait(&service)?;
    Ok("Stopped.".into())
}
