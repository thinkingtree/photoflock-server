//! What only Windows needs: the data folder's permissions (files there take the folder's, where Unix gives each
//! secret mode 0600), and one server per data folder.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The Windows SIDs given the data folder: SYSTEM and the Administrators group (SIDs, since names are translated).
pub const SYSTEM: &str = "*S-1-5-18";
pub const ADMINISTRATORS: &str = "*S-1-5-32-544";

/// Runs one of Windows' own tools from System32 (never one found on the path): what it said, when it fails.
pub fn run_tool(name: &str, args: &[&str]) -> Result<(), String> {
    let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let output = Command::new(system.join("System32").join(format!("{name}.exe"))).args(args).output().map_err(|e| format!("{name}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = [&output.stdout, &output.stderr].map(|o| String::from_utf8_lossy(o).trim().to_string());
    Err(format!("{name} failed: {}", said.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")))
}

/// Whether `path` is a link, junction or other reparse point (not followed).
pub fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

/// Makes `folder` (and what's in it) readable and writable only by SYSTEM, the Administrators and `others` (each
/// with full control; names or `*SID`s): inherited permissions removed, so nobody else reads the server's keys or
/// Dropbox's token. With `own`, as administrator, it's made the Administrators' too, since an owner may always change
/// permissions: whoever made the folder first is replaced. Refused for a link or junction, which would move the
/// change elsewhere.
pub fn restrict_folder(folder: &Path, others: &[&str], own: bool) -> Result<(), String> {
    if is_reparse_point(folder) {
        return Err(format!("{} is a link or junction: refusing to change its permissions", folder.display()));
    }
    let path = folder.display().to_string();
    if own {
        run_tool("icacls", &[&path, "/setowner", ADMINISTRATORS, "/T", "/C", "/L", "/Q"])?;
    }
    let grants: Vec<String> = [SYSTEM, ADMINISTRATORS].iter().chain(others).map(|who| format!("{who}:(OI)(CI)F")).collect();
    let mut args = vec![path.as_str(), "/inheritance:r", "/grant:r"];
    args.extend(grants.iter().map(String::as_str));
    args.push("/Q");
    run_tool("icacls", &args)?;
    // What's in it already takes the folder's permissions, whatever it had.
    if std::fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_some()) {
        run_tool("icacls", &[&format!("{path}\\*"), "/reset", "/T", "/C", "/L", "/Q"])?;
    }
    Ok(())
}

/// The signed-in user as icacls names them (`DOMAIN\user`), for a data folder the console makes.
pub fn current_user() -> Option<String> {
    let user = std::env::var("USERNAME").ok().filter(|u| !u.is_empty())?;
    Some(match std::env::var("USERDOMAIN").ok().filter(|d| !d.is_empty()) {
        Some(domain) => format!("{domain}\\{user}"),
        None => user,
    })
}

/// Holds `server.lock` in the data folder open, shared with nobody, for as long as the file is kept: a second server
/// with the same data folder (the same device, writing the same library) is refused. Windows locks no folder, where
/// Unix servers hold `flock` on the library's.
pub fn hold_data_folder(data: &Path) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let path = data.join("server.lock");
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(&path).map_err(|e| match e.raw_os_error() {
        // ERROR_SHARING_VIOLATION
        Some(32) => format!("another photoflock-server is running with the data folder {} (the service?): stop it first", data.display()),
        _ => format!("{}: {e}", path.display()),
    })
}
