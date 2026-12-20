use std::path::Path;
use std::sync::OnceLock;

pub mod domain;
pub mod platform;
pub mod sha256;
pub mod terminal;
pub mod utc;
pub mod validate;

pub const PROTOCOL_VERSION: &str = "lattice.ipc/v1";
pub const BUNDLE_API_VERSION: &str = "lattice.dev/v1";
pub const STORAGE_SCHEMA_VERSION: i64 = 3;

pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256::sha256_hex(bytes)
}

pub use sha256::{constant_time_eq, hmac_sha256, hmac_sha256_hex};

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Cross-platform system hostname lookup cached once per process.
/// Reads `/etc/hostname` when available (zero-spawn on Linux), falls back to
/// `hostname` CLI (macOS/BSD), and finally `$HOSTNAME`.
pub fn system_hostname() -> Option<String> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            #[cfg(windows)]
            {
                if let Ok(name) = std::env::var("COMPUTERNAME") {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
            if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            if let Ok(out) = std::process::Command::new("hostname").output()
                && out.status.success()
            {
                let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
            std::env::var("HOSTNAME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .clone()
}

/// Returns a portable path to `bash` on Unix, or `cmd.exe` / Git Bash on Windows.
pub fn default_bash_path() -> &'static str {
    static CACHED: OnceLock<&'static str> = OnceLock::new();
    CACHED.get_or_init(|| {
        #[cfg(windows)]
        {
            const WIN_CANDIDATES: &[&str] = &[
                r"C:\Program Files\Git\bin\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
                r"C:\Windows\System32\cmd.exe",
            ];
            for &candidate in WIN_CANDIDATES {
                if is_executable_file(Path::new(candidate)) {
                    return candidate;
                }
            }
            "cmd.exe"
        }
        #[cfg(not(windows))]
        {
            const CANDIDATES: &[&str] = &[
                "/bin/bash",
                "/usr/bin/bash",
                "/opt/homebrew/bin/bash",
                "/usr/local/bin/bash",
            ];
            for &candidate in CANDIDATES {
                if is_executable_file(Path::new(candidate)) {
                    return candidate;
                }
            }
            "/bin/sh"
        }
    })
}

/// Returns the user's preferred interactive shell (`$SHELL` -> `/bin/zsh` on macOS or
/// `/bin/bash` -> `/bin/sh` on Unix; `pwsh.exe` -> `powershell.exe` -> `%COMSPEC%` on Windows).
pub fn default_shell_path() -> String {
    if let Ok(shell) = std::env::var("SHELL") {
        let trimmed = shell.trim();
        if !trimmed.is_empty() && is_executable_file(Path::new(trimmed)) {
            return trimmed.to_string();
        }
    }
    #[cfg(windows)]
    {
        for candidate in [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        ] {
            if is_executable_file(Path::new(candidate)) {
                return candidate.to_string();
            }
        }
        if let Ok(comspec) = std::env::var("COMSPEC") {
            let trimmed = comspec.trim();
            if !trimmed.is_empty() && is_executable_file(Path::new(trimmed)) {
                return trimmed.to_string();
            }
        }
        return "powershell.exe".to_string();
    }
    #[cfg(target_os = "macos")]
    {
        if is_executable_file(Path::new("/bin/zsh")) {
            return "/bin/zsh".to_string();
        }
    }
    #[cfg(not(windows))]
    {
        default_bash_path().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bash_path_resolves_to_existing_shell() {
        let bash = default_bash_path();
        #[cfg(unix)]
        {
            assert!(
                matches!(
                    bash,
                    "/bin/bash"
                        | "/usr/bin/bash"
                        | "/opt/homebrew/bin/bash"
                        | "/usr/local/bin/bash"
                        | "/bin/sh"
                ),
                "unexpected bash path: {bash}"
            );
            assert!(Path::new(bash).exists());
        }
        #[cfg(windows)]
        {
            assert!(!bash.is_empty());
        }
    }

    #[test]
    fn default_shell_path_is_non_empty_executable() {
        let sh = default_shell_path();
        assert!(!sh.is_empty());
        assert!(is_executable_file(Path::new(&sh)));
    }

    #[test]
    fn system_hostname_returns_clean_value_when_available() {
        if let Some(h) = system_hostname() {
            assert!(!h.trim().is_empty());
            assert!(!h.contains('\n'));
        }
    }
}
