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
    // Every explicit entry anyone put on the folder goes first (`/reset`), then what it inherits: only what's granted
    // here is left.
    run_tool("icacls", &[&path, "/reset", "/Q"])?;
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

/// This process's own user, as a SID icacls takes (`*S-1-5-…`): whatever account the console runs as, SYSTEM's
/// included, with no name to translate.
pub fn current_user() -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: the token is this process's, closed below; the buffer is sized by the first call and holds a TOKEN_USER;
    // the string the SID is converted to is freed with LocalFree.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        let ok = GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), needed, &mut needed);
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut text: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return None;
        }
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Some(format!("*{sid}"))
    }
}

/// Holds an exclusive lock on `server.lock` in the data folder for as long as the file is kept: a second server with
/// the same data folder (the same device, writing the same library) is refused. Windows locks no folder, where Unix
/// servers hold `flock` on the library's. The file itself is shared, so a scanner or backup opening it is no matter.
pub fn hold_data_folder(data: &Path) -> Result<File, String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let path = data.join("server.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: a lock on the first byte of a file this function opened; released when the handle is closed.
    let locked = unsafe { LockFileEx(file.as_raw_handle(), LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut overlapped) } != 0;
    if !locked {
        let error = std::io::Error::last_os_error();
        // ERROR_LOCK_VIOLATION: another process holds it.
        return Err(match error.raw_os_error() {
            Some(33) => format!("another photoflock-server is running with the data folder {} (the service?): stop it first", data.display()),
            _ => format!("{}: can't lock it: {error}", path.display()),
        });
    }
    Ok(file)
}
