//! Cross-platform OS primitives (Linux, macOS, Windows) shared across all Lattice crates.
//!
//! Centralizes home/XDG/AppData directories, private `0600`/`0700` file permissions,
//! symlink-safe opens, `PATH` construction, process liveness/termination/detachment,
//! and process-tree inspection so individual crates stay clean and portable.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Returns the current user's home directory across Unix (`$HOME`) and Windows
/// (`%USERPROFILE%`, `%HOMEDRIVE%%HOMEPATH%`).
pub fn home_dir() -> Option<PathBuf> {
    if let Ok(h) = std::env::var("HOME") {
        let t = h.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE") {
            let t = p.trim();
            if !t.is_empty() {
                return Some(PathBuf::from(t));
            }
        }
        if let (Ok(d), Ok(p)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            let combined = format!("{}{}", d.trim(), p.trim());
            if !combined.is_empty() {
                return Some(PathBuf::from(combined));
            }
        }
    }
    None
}

/// User configuration directory (`$XDG_CONFIG_HOME` / `~/.config` on Unix; `%APPDATA%` on Windows).
pub fn config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(ad) = std::env::var("APPDATA") {
            let t = ad.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
    }
    home_dir()
        .map(|h| h.join(".config"))
        .unwrap_or_else(|| std::env::temp_dir().join("lattice-config"))
}

/// User data directory (`$XDG_DATA_HOME` / `~/.local/share` on Unix; `%LOCALAPPDATA%` on Windows).
pub fn data_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(ad) = std::env::var("LOCALAPPDATA") {
            let t = ad.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
    }
    home_dir()
        .map(|h| h.join(".local").join("share"))
        .unwrap_or_else(|| std::env::temp_dir().join("lattice-data"))
}

/// User state directory (`$XDG_STATE_HOME` / `~/.local/state` on Unix; `%LOCALAPPDATA%` on Windows).
pub fn state_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(ad) = std::env::var("LOCALAPPDATA") {
            let t = ad.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
    }
    home_dir()
        .map(|h| h.join(".local").join("state"))
        .unwrap_or_else(|| std::env::temp_dir().join("lattice-state"))
}

/// User cache directory (`$XDG_CACHE_HOME` / `~/.cache` on Unix; `%LOCALAPPDATA%` on Windows).
pub fn cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(ad) = std::env::var("LOCALAPPDATA") {
            let t = ad.trim();
            if !t.is_empty() {
                return PathBuf::from(t);
            }
        }
    }
    home_dir()
        .map(|h| h.join(".cache"))
        .unwrap_or_else(|| std::env::temp_dir().join("lattice-cache"))
}

/// Appends `.exe` on Windows; returns `stem` unchanged on Unix.
pub fn executable_name(stem: &str) -> String {
    #[cfg(windows)]
    {
        if stem.to_ascii_lowercase().ends_with(".exe") {
            stem.to_string()
        } else {
            format!("{stem}.exe")
        }
    }
    #[cfg(not(windows))]
    {
        stem.to_string()
    }
}

/// Prepends `prefix` entries to an existing `PATH` string using the OS path-list separator
/// (`:` on Unix, `;` on Windows).
pub fn prepend_to_path_env(prefixes: &[PathBuf], existing: Option<&OsStr>) -> OsString {
    let mut dirs: Vec<PathBuf> = prefixes.to_vec();
    if let Some(cur) = existing {
        dirs.extend(std::env::split_paths(cur));
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| existing.unwrap_or_default().to_os_string())
}

/// Ensures `dir` exists and sets `0o700` permissions on Unix.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    set_private_dir_perms(dir)
}

/// Sets `0o700` permissions on a directory on Unix (no-op on Windows where user profile ACLs apply).
pub fn set_private_dir_perms(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Sets `0o600` permissions on a file on Unix.
pub fn set_private_file_perms(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Sets `0o700` or `0o755` executable permissions on Unix.
pub fn set_executable_perms(path: &Path, private_only: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if private_only { 0o700 } else { 0o755 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, private_only);
    }
    Ok(())
}

/// Opens a brand-new file (`create_new(true)`) with `0o600` mode on Unix (`O_NOFOLLOW`).
pub fn open_private_new(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Opens a file for read without following a final-component symlink.
pub fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to follow symlink: {}", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Atomically writes `bytes` to `dest` with private (`0o600`) permissions, rejecting symlinks.
pub fn write_private_atomic(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        ensure_private_dir(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to overwrite symlink: {}", dest.display()),
        ));
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let stem = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("lattice");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{stem}.tmp.{pid}.{nanos}"));
    let mut f = open_private_new(&tmp)?;
    if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    let _ = set_private_file_perms(&tmp);
    #[cfg(windows)]
    {
        if fs::rename(&tmp, dest).is_err() {
            let _ = fs::remove_file(dest);
            if let Err(e) = fs::rename(&tmp, dest) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Err(e) = fs::rename(&tmp, dest) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(())
}

/// Cross-platform writability probe for an existing directory (safe across POSIX & NTFS ACLs).
pub fn is_dir_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(c) = CString::new(dir.as_os_str().as_bytes()) {
            return unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let probe = dir.join(format!(".lattice-write-probe-{}-{nanos}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(f) => {
                drop(f);
                let _ = fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }
}

/// Returns `true` if `pid` refers to a currently running process.
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(raw, 0) };
        if rc == 0 {
            return true;
        }
        matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        )
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == (STILL_ACTIVE as u32)
        }
    }
}

/// Terminates a process by PID (`SIGTERM`/`SIGKILL` on Unix; `TerminateProcess` on Windows).
pub fn terminate_pid(pid: u32, force: bool) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        unsafe { libc::kill(raw, sig) == 0 }
    }
    #[cfg(windows)]
    {
        let _ = force;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = TerminateProcess(h, 1) != 0;
            CloseHandle(h);
            ok
        }
    }
}

/// Returns the executable image path/name for `pid` when inspectable.
pub fn process_image_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
            return Some(exe.to_string_lossy().to_string());
        }
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        };
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            if !ok || len == 0 {
                return None;
            }
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}

/// Returns the current process's parent PID (`0` if unavailable).
pub fn parent_pid() -> u32 {
    #[cfg(unix)]
    {
        std::os::unix::process::parent_id()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        let me = std::process::id();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE || snap.is_null() {
                return 0;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ppid = 0u32;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    if entry.th32ProcessID == me {
                        ppid = entry.th32ParentProcessID;
                        break;
                    }
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            ppid
        }
    }
}

/// Returns lowercase executable basenames of `root_pid` and all its descendant processes.
#[cfg(windows)]
pub fn descendant_process_names(root_pid: u32) -> Vec<String> {
    use std::collections::{HashMap, VecDeque};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut names: HashMap<u32, String> = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..end]).to_ascii_lowercase();
                let pid = entry.th32ProcessID;
                let ppid = entry.th32ParentProcessID;
                names.insert(pid, exe);
                children.entry(ppid).or_default().push(pid);
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    let mut out = Vec::new();
    let mut q = VecDeque::from([root_pid]);
    let mut seen = std::collections::HashSet::from([root_pid]);
    while let Some(pid) = q.pop_front() {
        if let Some(name) = names.get(&pid) {
            out.push(name.clone());
        }
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if seen.insert(kid) {
                    q.push_back(kid);
                }
            }
        }
    }
    out
}

/// Configures a `std::process::Command` to detach cleanly from the parent's session/console.
pub fn detach_std_command(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
}

/// Hardens the current process against same-UID `ptrace` attachment, `/proc/<pid>/mem`
/// scraping, and core-dump secret leakage (ADR-0024).
///
/// Opt-out for local debugging only via `LATTICE_ALLOW_DEBUG_DUMP=1`.
pub fn harden_process_anti_dump() -> bool {
    if std::env::var("LATTICE_ALLOW_DEBUG_DUMP")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        rc == 0
    }
    #[cfg(all(target_os = "macos", not(debug_assertions)))]
    {
        const PT_DENY_ATTACH: libc::c_int = 31;
        let rc = unsafe { libc::ptrace(PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) };
        rc == 0
    }
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", not(debug_assertions)))))]
    {
        false
    }
}
