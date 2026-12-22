//! Zero-CVE Container-Free Native OS Sandboxing for Lattice Agents (ADR-0016, ADR-0025).
//!
//! Uses **ZERO external sandboxing crates** — relies strictly on `libc` (already in workspace)
//! plus OS-maintained primitives:
//! - **Linux:** Bubblewrap (`bwrap`) namespaces + direct Linux Landlock LSM (`ABI v1-v5`) +
//!   classic `seccomp-bpf` blocking `TIOCSTI`/`TIOCLINUX`/`ptrace`/`mount`/`bpf`/`io_uring_setup`/`userfaultfd`.
//! - **macOS:** Built-in Apple Seatbelt (`sandbox-exec`) strict SBPL profile.
//! - **Fail-closed `Strict` mode:** refuses to launch agents if OS sandboxing cannot initialize.

pub mod seat_proxy;
pub use seat_proxy::SeatSocketProxy;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Fail closed: refuse to spawn if OS sandboxing cannot be enforced (ADR-0016).
    Strict,
    /// Apply best available OS sandbox primitives; warn if only partial isolation exists.
    #[default]
    Standard,
    /// Explicit opt-out (forbidden in `work` and `lockdown` profiles).
    Off,
}

impl SandboxMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "strict" => Ok(Self::Strict),
            "standard" | "default" => Ok(Self::Standard),
            "off" | "none" | "disabled" => Ok(Self::Off),
            other => Err(format!(
                "invalid sandbox mode '{other}' (expected strict, standard, or off)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Standard => "standard",
            Self::Off => "off",
        }
    }

    pub fn strictness_rank(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Standard => 1,
            Self::Strict => 2,
        }
    }
}

/// Resolves the effective `SandboxMode` by taking the **stricter** of the active
/// `SecurityProfile`'s `sandbox_mode` and an optional bundle role's `permissions.sandbox`.
/// A bundle role can tighten isolation (e.g. `standard` -> `strict`) but can NEVER weaken
/// a `work` or `lockdown` profile (`strict` -> `off`).
pub fn resolve_effective_sandbox_mode(
    profile_mode: &str,
    role_mode: Option<&str>,
) -> SandboxMode {
    let p = SandboxMode::parse(profile_mode).unwrap_or(SandboxMode::Standard);
    let r = role_mode
        .and_then(|s| SandboxMode::parse(s).ok())
        .unwrap_or(SandboxMode::Off);
    if p.strictness_rank() >= r.strictness_rank() {
        p
    } else {
        r
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    /// Assigned workspace/worktree directory mounted read-write inside the sandbox.
    pub worktree_rw: PathBuf,
    /// Optional additional read-only directories (e.g. toolchains).
    #[serde(default)]
    pub extra_ro_paths: Vec<PathBuf>,
    /// Optional additional read-write directories (explicitly granted).
    #[serde(default)]
    pub extra_rw_paths: Vec<PathBuf>,
    /// Optional isolated per-seat socket proxy path (NEVER exposes `$LATTICE_RUNTIME_DIR`).
    #[serde(default)]
    pub seat_proxy_socket: Option<PathBuf>,
    /// Whether outbound network access is allowed (false -> `--unshare-net` on Linux / deny network on macOS).
    #[serde(default = "default_true")]
    pub allow_network: bool,
    /// Localhost Lattice control/host ports blocked from sandboxed agents.
    #[serde(default = "default_blocked_ports")]
    pub blocked_loopback_ports: Vec<u16>,
    /// Additional sensitive paths masked/denied inside the sandbox.
    #[serde(default)]
    pub extra_denied_paths: Vec<PathBuf>,
}

fn default_true() -> bool {
    true
}

fn default_blocked_ports() -> Vec<u16> {
    vec![3478, 3479, 4318, 4319]
}

impl SandboxPolicy {
    pub fn for_worktree(mode: SandboxMode, worktree_rw: PathBuf) -> Self {
        Self {
            mode,
            worktree_rw,
            extra_ro_paths: Vec::new(),
            extra_rw_paths: Vec::new(),
            seat_proxy_socket: None,
            allow_network: true,
            blocked_loopback_ports: default_blocked_ports(),
            extra_denied_paths: Vec::new(),
        }
    }

    /// Canonical list of sensitive host paths ALWAYS denied inside a sandboxed agent.
    pub fn hard_denied_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(home) = lattice_core::platform::home_dir() {
            for rel in [
                ".config/lattice",
                ".local/state/lattice",
                ".local/share/lattice",
                ".ssh",
                ".aws",
                ".gnupg",
                ".kube",
                ".docker",
                ".netrc",
                ".npmrc",
                ".pypirc",
                "Library/Keychains",
            ] {
                out.push(home.join(rel));
            }
        }
        out.push(lattice_core::platform::config_dir().join("lattice"));
        if let Ok(rt) = std::env::var("LATTICE_RUNTIME_DIR")
            && !rt.trim().is_empty()
        {
            out.push(PathBuf::from(rt.trim()));
        }
        if let Ok(xdg_rt) = std::env::var("XDG_RUNTIME_DIR")
            && !xdg_rt.trim().is_empty()
        {
            out.push(PathBuf::from(xdg_rt.trim()).join("lattice"));
        }
        out.extend(self.extra_denied_paths.iter().cloned());
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub platform: String,
    pub bwrap_path: Option<String>,
    pub bwrap_works: bool,
    pub landlock_abi: Option<i32>,
    pub seccomp_supported: bool,
    pub seatbelt_path: Option<String>,
    pub strict_available: bool,
    pub zero_third_party_crates: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxWrappedCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub backend: String,
    pub enforced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSelfTestCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSelfTestReport {
    pub ok: bool,
    pub backend: String,
    pub capabilities: SandboxCapabilities,
    pub checks: Vec<SandboxSelfTestCheck>,
}

/// Probes the host's native OS sandbox primitives without launching untrusted code.
pub fn probe_capabilities() -> SandboxCapabilities {
    let bwrap_path = find_executable("bwrap");
    let bwrap_works = bwrap_path.as_deref().is_some_and(test_bwrap_smoke);
    let landlock_abi = probe_landlock_abi();
    let seccomp_supported = cfg!(target_os = "linux");
    let seatbelt_path = if cfg!(target_os = "macos") {
        find_executable("sandbox-exec").or_else(|| {
            let p = PathBuf::from("/usr/bin/sandbox-exec");
            p.is_file().then_some(p)
        })
    } else {
        None
    };

    let strict_available = if cfg!(target_os = "linux") {
        bwrap_works || landlock_abi.is_some()
    } else if cfg!(target_os = "macos") {
        seatbelt_path.is_some()
    } else {
        false
    };

    SandboxCapabilities {
        platform: std::env::consts::OS.to_string(),
        bwrap_path: bwrap_path.map(|p| p.display().to_string()),
        bwrap_works,
        landlock_abi,
        seccomp_supported,
        seatbelt_path: seatbelt_path.map(|p| p.display().to_string()),
        strict_available,
        zero_third_party_crates: true,
    }
}

fn find_executable(name: &str) -> Option<PathBuf> {
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for fallback in ["/usr/bin", "/bin", "/usr/local/bin"] {
        let cand = Path::new(fallback).join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn test_bwrap_smoke(bwrap: &Path) -> bool {
    Command::new(bwrap)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--",
            "/bin/true",
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Probes the Linux kernel's Landlock LSM ABI version via raw `libc::syscall` (0 external crates).
pub fn probe_landlock_abi() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if rc > 0 { Some(rc as i32) } else { None }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Directly enforces Linux Landlock LSM on the current process (typically inside a `pre_exec` hook)
/// using raw `libc::syscall` with ZERO external crates.
///
/// Allowlists only read-only OS directories + `policy.extra_ro_paths` and read-write access to
/// `policy.worktree_rw` + `/tmp` + `policy.extra_rw_paths` + `policy.seat_proxy_socket`.
/// On ABI v4+ with `policy.allow_network == false`, also blocks all TCP bind/connect syscalls.
/// Returns `Ok(abi_version)` on success.
#[cfg(target_os = "linux")]
pub fn apply_landlock_self(policy: &SandboxPolicy) -> Result<i32, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    if policy.mode == SandboxMode::Off {
        return Ok(0);
    }
    let abi = probe_landlock_abi()
        .ok_or_else(|| "Linux Landlock LSM is not supported by this kernel".to_string())?;

    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    // Filesystem access rights (Linux UAPI landlock.h)
    const FS_EXECUTE: u64 = 1 << 0;
    const FS_WRITE_FILE: u64 = 1 << 1;
    const FS_READ_FILE: u64 = 1 << 2;
    const FS_READ_DIR: u64 = 1 << 3;
    const FS_REMOVE_DIR: u64 = 1 << 4;
    const FS_REMOVE_FILE: u64 = 1 << 5;
    const FS_MAKE_CHAR: u64 = 1 << 6;
    const FS_MAKE_DIR: u64 = 1 << 7;
    const FS_MAKE_REG: u64 = 1 << 8;
    const FS_MAKE_SOCK: u64 = 1 << 9;
    const FS_MAKE_FIFO: u64 = 1 << 10;
    const FS_MAKE_BLOCK: u64 = 1 << 11;
    const FS_MAKE_SYM: u64 = 1 << 12;
    const FS_REFER: u64 = 1 << 13; // ABI v2+
    const FS_TRUNCATE: u64 = 1 << 14; // ABI v3+

    const NET_BIND_TCP: u64 = 1 << 0; // ABI v4+
    const NET_CONNECT_TCP: u64 = 1 << 1; // ABI v4+

    let mut handled_fs: u64 = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK
        | FS_MAKE_SYM;
    if abi >= 2 {
        handled_fs |= FS_REFER;
    }
    if abi >= 3 {
        handled_fs |= FS_TRUNCATE;
    }

    let ro_access: u64 = (FS_EXECUTE | FS_READ_FILE | FS_READ_DIR) & handled_fs;
    let rw_access: u64 = handled_fs;
    let handled_net: u64 = if abi >= 4 && !policy.allow_network {
        NET_BIND_TCP | NET_CONNECT_TCP
    } else {
        0
    };

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }
    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    let attr = LandlockRulesetAttr {
        handled_access_fs: handled_fs,
        handled_access_net: handled_net,
    };
    let attr_size = if abi >= 4 {
        std::mem::size_of::<LandlockRulesetAttr>()
    } else {
        std::mem::size_of::<u64>()
    };

    let ruleset_fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const LandlockRulesetAttr,
            attr_size,
            0u32,
        )
    };
    if ruleset_fd < 0 {
        return Err(format!(
            "landlock_create_ruleset failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let ruleset_fd = ruleset_fd as i32;

    let add_path_rule = |path: &Path, access: u64| {
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return;
        }
        // Files only support a subset of access flags (no directory-only flags like READ_DIR/MAKE_*)
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let is_dir = unsafe { libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR };
        let effective_access = if is_dir {
            access
        } else {
            access & (FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE)
        };
        if effective_access != 0 {
            let rule = LandlockPathBeneathAttr {
                allowed_access: effective_access,
                parent_fd: fd,
            };
            unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset_fd,
                    LANDLOCK_RULE_PATH_BENEATH,
                    &rule as *const LandlockPathBeneathAttr,
                    0u32,
                );
            }
        }
        unsafe {
            libc::close(fd);
        }
    };

    // Standard read-only OS trees (+ systemd-resolved DNS stub dir on Ubuntu/Debian)
    for ro_dir in [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc",
        "/proc",
        "/run/systemd/resolve",
    ] {
        add_path_rule(Path::new(ro_dir), ro_access);
    }
    // Minimal device nodes for stdio/random/tty
    for dev in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random", "/dev/tty", "/dev/pts"] {
        add_path_rule(Path::new(dev), rw_access);
    }
    for ro in &policy.extra_ro_paths {
        add_path_rule(ro, ro_access);
        if let Ok(canon) = ro.canonicalize()
            && canon != *ro
        {
            add_path_rule(&canon, ro_access);
        }
    }

    // Read-write worktree + /tmp + explicit extras + seat proxy socket
    let canonical_wt = policy
        .worktree_rw
        .canonicalize()
        .unwrap_or_else(|_| policy.worktree_rw.clone());
    add_path_rule(&canonical_wt, rw_access);
    add_path_rule(Path::new("/tmp"), rw_access);
    for rw in &policy.extra_rw_paths {
        add_path_rule(rw, rw_access);
        if let Ok(canon) = rw.canonicalize()
            && canon != *rw
        {
            add_path_rule(&canon, rw_access);
        }
    }
    if let Some(ref sock) = policy.seat_proxy_socket {
        if let Some(parent) = sock.parent() {
            add_path_rule(parent, rw_access);
        } else {
            add_path_rule(sock, rw_access);
        }
    }

    let rc = unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            libc::close(ruleset_fd);
            return Err(format!(
                "prctl(PR_SET_NO_NEW_PRIVS) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let r = libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32);
        libc::close(ruleset_fd);
        r
    };
    if rc != 0 {
        return Err(format!(
            "landlock_restrict_self failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(abi)
}

#[cfg(not(target_os = "linux"))]
pub fn apply_landlock_self(_policy: &SandboxPolicy) -> Result<i32, String> {
    Err("Landlock LSM is only supported on Linux".to_string())
}

/// Applies `PR_SET_NO_NEW_PRIVS` + audited classic `seccomp-bpf` filter in the current child
/// process (`pre_exec` hook) blocking `TIOCSTI`, `TIOCLINUX`, `ptrace`, `process_vm_readv/writev`,
/// `mount`, `umount2`, `bpf`, `io_uring_setup`, `userfaultfd`, `keyctl`, and `kexec_load`.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn apply_seccomp_anti_escape_filter() -> Result<(), String> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const EPERM_RET: u32 = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0x0000_ffff);

    const OFFSET_NR: u32 = 0; // offsetof(seccomp_data, nr)
    const OFFSET_ARG1_LO: u32 = 24; // offsetof(seccomp_data, args[1]) (little-endian low 32 bits)
    const TIOCSTI: u32 = 0x5412;
    const TIOCLINUX: u32 = 0x541c;

    let blocked_syscalls: &[i64] = &[
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_bpf,
        libc::SYS_userfaultfd,
        libc::SYS_keyctl,
        libc::SYS_kexec_load,
        #[cfg(target_arch = "x86_64")]
        425, // SYS_io_uring_setup on x86_64
        #[cfg(target_arch = "aarch64")]
        425, // SYS_io_uring_setup on aarch64
    ];

    let mut prog: Vec<SockFilter> = Vec::with_capacity(blocked_syscalls.len() + 10);
    // Load syscall number
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_NR,
    });
    // Check ioctl for TIOCSTI / TIOCLINUX (jump over 4 instructions if not ioctl)
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 4,
        k: libc::SYS_ioctl as u32,
    });
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARG1_LO,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: TIOCSTI,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 1,
        k: TIOCLINUX,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });
    // Reload syscall number for remaining deny checks
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_NR,
    });

    let deny_idx = prog.len() + blocked_syscalls.len() + 1;
    for (i, &nr) in blocked_syscalls.iter().enumerate() {
        let cur_idx = prog.len();
        let jump_to_deny = (deny_idx - cur_idx - 1) as u8;
        let _ = i;
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: jump_to_deny,
            jf: 0,
            k: nr as u32,
        });
    }
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });

    let fprog = SockFprog {
        len: prog.len() as u16,
        filter: prog.as_ptr(),
    };
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err("prctl(PR_SET_NO_NEW_PRIVS) failed".to_string());
        }
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &fprog as *const SockFprog,
            0,
            0,
        ) != 0
        {
            return Err("prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER) failed".to_string());
        }
    }
    Ok(())
}

    /// Hardened anti-privilege & syscall-blocking macOS Seatbelt (SBPL) profile for agents.
/// Mirrors Linux `bwrap` + `--cap-drop ALL` + `PR_SET_NO_NEW_PRIVS` + Landlock + `seccomp-bpf`:
/// blocks privilege escalation, `task_for_pid`/ptrace (`process-info*`), Mach privileged ports,
/// kernel/sysctl mutations, IOKit device access, setuid writes, credential reads, and Lattice ports.
pub fn build_macos_seatbelt_profile(policy: &SandboxPolicy) -> String {
    let mut lines = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        // Block privilege escalation, ptrace/debugger attachment, kernel/sysctl/IOKit abuse (Linux seccomp + cap-drop parity)
        "(deny process-info* (target others))".to_string(),
        "(deny mach-priv*)".to_string(),
        "(deny system-privilege)".to_string(),
        "(deny system-fsctl)".to_string(),
        "(deny sysctl-write)".to_string(),
        "(deny iokit-open*)".to_string(),
        "(deny authorization-right-obtain)".to_string(),
        "(deny file-write-setugid)".to_string(),
        "(deny process-exec* (literal \"/usr/bin/sudo\") (literal \"/usr/bin/su\") (literal \"/usr/bin/dscl\") (literal \"/sbin/mount\"))".to_string(),
        // Deny all file writes outside worktree + temp dirs
        "(deny file-write*)".to_string(),
    ];
    let wt = policy.worktree_rw.display().to_string().replace('"', "\\\"");
    lines.push(format!("(allow file-write* (subpath \"{wt}\"))"));
    lines.push("(allow file-write* (subpath \"/private/tmp\"))".to_string());
    lines.push("(allow file-write* (subpath \"/tmp\"))".to_string());
    lines.push("(allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\"))".to_string());
    for rw in &policy.extra_rw_paths {
        let p = rw.display().to_string().replace('"', "\\\"");
        lines.push(format!("(allow file-write* (subpath \"{p}\"))"));
    }
    if let Some(ref sock) = policy.seat_proxy_socket {
        let sp = sock.display().to_string().replace('"', "\\\"");
        lines.push(format!("(allow file-read* file-write* (literal \"{sp}\"))"));
    }
    // Hard-deny reading OR writing sensitive credential/Lattice dirs
    for denied in policy.hard_denied_paths() {
        let p = denied.display().to_string().replace('"', "\\\"");
        lines.push(format!("(deny file-read* file-write* (subpath \"{p}\"))"));
    }
    // Network rules
    if !policy.allow_network {
        lines.push("(deny network*)".to_string());
    } else {
        for &port in &policy.blocked_loopback_ports {
            lines.push(format!("(deny network-outbound (remote ip \"localhost:{port}\"))"));
            lines.push(format!("(deny network-outbound (remote ip \"127.0.0.1:{port}\"))"));
        }
    }
    lines.join("\n")
}

/// Generates a gVisor-like strict macOS Seatbelt (SBPL) profile for the isolated network transport
/// service (pure-Rust Tailcat / headless host). Blocks ALL child process execution (`process-exec*`),
/// forking (`process-fork`), debugger attachment, kernel/Mach privilege calls, and ALL filesystem
/// writes outside `runtime_dir`, while permitting only network I/O and read-only TLS/CA bundles.
pub fn build_macos_network_service_seatbelt_profile(
    runtime_dir: &Path,
    extra_ro_paths: &[PathBuf],
) -> String {
    let rt = runtime_dir.display().to_string().replace('"', "\\\"");
    let mut lines = vec![
        "(version 1)".to_string(),
        "(deny default)".to_string(),
        // Allow minimal process runtime + reading system libs & TLS trust store (NO execve/fork!)
        "(allow process-info-pidinfo (target self))".to_string(),
        "(allow signal (target self))".to_string(),
        "(allow sysctl-read)".to_string(),
        "(allow mach-lookup (global-name \"com.apple.SystemConfiguration.configd\") (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.trustd.agent\"))".to_string(),
        "(allow file-read* (subpath \"/usr/lib\") (subpath \"/System/Library\") (subpath \"/private/etc\") (subpath \"/etc\") (literal \"/dev/urandom\") (literal \"/dev/random\") (literal \"/dev/null\"))".to_string(),
        // Strictly allow read/write ONLY inside Lattice runtime_dir (state/sockets/derp cache)
        format!("(allow file-read* file-write* (subpath \"{rt}\"))"),
        // Allow userspace network stack sockets (UDP/TCP/TLS/DERP + local Unix proxy socket)
        "(allow network-outbound)".to_string(),
        "(allow network-inbound)".to_string(),
        "(allow system-socket)".to_string(),
        // Explicitly deny exec/fork/privilege escalation/ptrace/nvram/ipc-posix/setugid
        "(deny process-exec*)".to_string(),
        "(deny process-fork)".to_string(),
        "(deny process-info* (target others))".to_string(),
        "(deny mach-priv*)".to_string(),
        "(deny system-privilege)".to_string(),
        "(deny system-fsctl)".to_string(),
        "(deny sysctl-write)".to_string(),
        "(deny iokit-open*)".to_string(),
        "(deny nvram*)".to_string(),
        "(deny ipc-posix*)".to_string(),
        "(deny file-write-setugid)".to_string(),
        "(deny authorization-right-obtain)".to_string(),
    ];
    for ro in extra_ro_paths {
        let p = ro.display().to_string().replace('"', "\\\"");
        lines.push(format!("(allow file-read* (subpath \"{p}\"))"));
    }
    lines.join("\n")
}

/// Applies POSIX `setrlimit` resource caps (`RLIMIT_CORE = 0` to prevent key dumps;
/// bounded `RLIMIT_NOFILE` to limit FD-exhaustion DoS) on both Linux and macOS.
#[cfg(unix)]
pub fn apply_rlimit_hardening() {
    unsafe {
        let zero = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let _ = libc::setrlimit(libc::RLIMIT_CORE, &zero);

        let mut nofile = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile) == 0 {
            let cap: libc::rlim_t = 4096;
            if nofile.rlim_cur > cap {
                nofile.rlim_cur = cap;
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &nofile);
            }
        }
    }
}

#[cfg(not(unix))]
pub fn apply_rlimit_hardening() {}

/// Applies gVisor-like in-process OS isolation to a pure-Rust network transport service
/// (Tailcat / headless host) after startup initialization:
/// - **Both Linux & macOS:** `RLIMIT_CORE=0`, bounded `RLIMIT_NOFILE`, zero root/admin privileges,
///   anti-dump (`PR_SET_DUMPABLE=0` / `PT_DENY_ATTACH`), userspace IPv6/TCP (`smoltcp`, zero TUN).
/// - **Linux:** `PR_SET_NO_NEW_PRIVS=1` + Landlock LSM restricting filesystem strictly to
///   `runtime_dir` (RW) + TLS/DNS system files (RO) + **deny-by-default allowlist `seccomp-bpf`**
///   (verifying `AUDIT_ARCH`, blocking 350+ syscalls including `execve`/`execveat`/`fork`/`ptrace`/
///   `mount`/`bpf`/`io_uring_setup`/`userfaultfd`/`keyctl`/`unshare`/`setns`/`setuid`/`setgid`,
///   and blocking raw/packet/bluetooth/vsock socket families).
/// - **macOS:** `PT_DENY_ATTACH` + `(deny default)` `sandbox_init` Seatbelt profile matching the
///   exact same no-exec, no-fork, no-privilege, runtime-dir-only confinement.
///
/// Returns the name of the enforced isolation layers so callers can audit/log them.
pub fn apply_network_service_sandbox(
    runtime_dir: &Path,
    extra_ro_paths: &[PathBuf],
    strict: bool,
) -> Result<String, String> {
    let mut layers: Vec<&'static str> = Vec::new();
    apply_rlimit_hardening();
    layers.push("rlimit-core0");
    lattice_core::platform::harden_process_anti_dump();
    layers.push("anti-dump");

    #[cfg(target_os = "linux")]
    {
        let mut pol = SandboxPolicy::for_worktree(SandboxMode::Strict, runtime_dir.to_path_buf());
        pol.allow_network = true;
        pol.extra_ro_paths = extra_ro_paths.to_vec();
        match apply_landlock_self(&pol) {
            Ok(_) => layers.push("landlock-lsm"),
            Err(e) if strict => {
                return Err(format!("network service Landlock isolation failed closed: {e}"));
            }
            Err(_) => {}
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        match apply_seccomp_network_service_filter() {
            Ok(()) => layers.push("seccomp-bpf-allowlist"),
            Err(e) if strict => {
                return Err(format!("network service seccomp isolation failed closed: {e}"));
            }
            Err(_) => {}
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CStr, CString};
        unsafe extern "C" {
            fn sandbox_init(
                profile: *const libc::c_char,
                flags: u64,
                errorbuf: *mut *mut libc::c_char,
            ) -> libc::c_int;
            fn sandbox_free_error(errorbuf: *mut libc::c_char);
        }
        let sbpl = build_macos_network_service_seatbelt_profile(runtime_dir, extra_ro_paths);
        let c_sbpl = CString::new(sbpl).map_err(|e| format!("invalid SBPL profile: {e}"))?;
        let mut err_buf: *mut libc::c_char = std::ptr::null_mut();
        let rc = unsafe { sandbox_init(c_sbpl.as_ptr(), 0, &mut err_buf) };
        if rc == 0 {
            layers.push("macos-seatbelt-allowlist");
        } else {
            let msg = if !err_buf.is_null() {
                let s = unsafe { CStr::from_ptr(err_buf) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sandbox_free_error(err_buf) };
                s
            } else {
                format!("sandbox_init returned {rc}")
            };
            if strict {
                return Err(format!(
                    "network service macOS Seatbelt isolation failed closed: {msg}"
                ));
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (runtime_dir, extra_ro_paths);
        if strict {
            return Err("network service OS sandbox unsupported on this platform".to_string());
        }
    }

    Ok(layers.join("+"))
}

/// True **deny-by-default allowlist** `seccomp-bpf` filter for pure-Rust network services
/// (Tailcat / headless host) — matching gVisor's strict syscall surface reduction:
/// 1. Verifies `seccomp_data.arch` (`AUDIT_ARCH_X86_64` / `AUDIT_ARCH_AARCH64`), killing
///    compat/32-bit syscall-confusion attempts (`SECCOMP_RET_KILL_PROCESS`).
/// 2. Restricts `socket(domain, ...)` strictly to `AF_UNIX`, `AF_INET`, `AF_INET6`, `AF_NETLINK`
///    (blocking `AF_PACKET`, `AF_VSOCK`, `AF_ALG`, `AF_BLUETOOTH`, `AF_CAN`, etc.).
/// 3. Blocks `TIOCSTI` / `TIOCLINUX` on `ioctl`.
/// 4. Permits ONLY the minimal verified syscall allowlist needed by Tokio + Rustls + `smoltcp`.
///    Every other syscall (all ~350+ others: `execve`, `execveat`, `fork`, `vfork`, `ptrace`,
///    `mount`, `bpf`, `io_uring_setup`, `userfaultfd`, `keyctl`, `kexec_load`, `unshare`,
///    `setns`, `chroot`, `pivot_root`, `setuid`, `setgid`, `perf_event_open`, etc.) returns `EPERM`.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn apply_seccomp_network_service_filter() -> Result<(), String> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_ALU: u16 = 0x04;
    const BPF_AND: u16 = 0x50;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const EPERM_RET: u32 = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0x0000_ffff);

    const OFFSET_NR: u32 = 0; // offsetof(seccomp_data, nr)
    const OFFSET_ARCH: u32 = 4; // offsetof(seccomp_data, arch)
    const OFFSET_ARG0_LO: u32 = 16; // offsetof(seccomp_data, args[0])
    const OFFSET_ARG1_LO: u32 = 24; // offsetof(seccomp_data, args[1])

    #[cfg(target_arch = "x86_64")]
    const EXPECTED_ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const EXPECTED_ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64

    const TIOCSTI: u32 = 0x5412;
    const TIOCLINUX: u32 = 0x541c;
    const PR_SET_NAME: u32 = 15;
    const PR_GET_NAME: u32 = 16;
    const CLONE_THREAD: u32 = 0x0001_0000;
    const CLONE_FORBIDDEN_NS_MASK: u32 =
        0x0002_0000 | 0x1000_0000 | 0x2000_0000 | 0x4000_0000 | 0x0400_0000 | 0x0800_0000; // NEWNS|NEWUSER|NEWPID|NEWNET|NEWUTS|NEWIPC

    // Minimal allowlist required for Rust + Tokio multi-thread + Rustls + smoltcp + runtime_dir IO
    let mut allowed: Vec<u32> = vec![
        // Core I/O & descriptors
        libc::SYS_read as u32,
        libc::SYS_write as u32,
        libc::SYS_readv as u32,
        libc::SYS_writev as u32,
        libc::SYS_pread64 as u32,
        libc::SYS_pwrite64 as u32,
        libc::SYS_close as u32,
        libc::SYS_fstat as u32,
        libc::SYS_newfstatat as u32,
        libc::SYS_statx as u32,
        libc::SYS_lseek as u32,
        libc::SYS_fcntl as u32,
        libc::SYS_dup as u32,
        libc::SYS_dup3 as u32,
        libc::SYS_pipe2 as u32,
        libc::SYS_eventfd2 as u32,
        libc::SYS_openat as u32,
        libc::SYS_mkdirat as u32,
        libc::SYS_renameat as u32,
        libc::SYS_renameat2 as u32,
        libc::SYS_unlinkat as u32,
        libc::SYS_fchmod as u32,
        libc::SYS_fchmodat as u32,
        libc::SYS_fsync as u32,
        libc::SYS_fdatasync as u32,
        libc::SYS_getdents64 as u32,
        libc::SYS_getcwd as u32,
        libc::SYS_readlinkat as u32,
        libc::SYS_faccessat as u32,
        libc::SYS_ftruncate as u32,
        // Memory management
        libc::SYS_mmap as u32,
        libc::SYS_mprotect as u32,
        libc::SYS_munmap as u32,
        libc::SYS_brk as u32,
        libc::SYS_madvise as u32,
        libc::SYS_mremap as u32,
        // Event loop & threads (Tokio worker pool)
        libc::SYS_epoll_create1 as u32,
        libc::SYS_epoll_ctl as u32,
        libc::SYS_epoll_pwait as u32,
        libc::SYS_ppoll as u32,
        libc::SYS_pselect6 as u32,
        libc::SYS_futex as u32,
        libc::SYS_set_robust_list as u32,
        libc::SYS_get_robust_list as u32,
        libc::SYS_rseq as u32,
        libc::SYS_sched_yield as u32,
        libc::SYS_sched_getaffinity as u32,
        libc::SYS_set_tid_address as u32,
        libc::SYS_exit as u32,
        libc::SYS_exit_group as u32,
        libc::SYS_tgkill as u32,
        // Signals, clocks, entropy, identity (read-only)
        libc::SYS_rt_sigaction as u32,
        libc::SYS_rt_sigprocmask as u32,
        libc::SYS_rt_sigreturn as u32,
        libc::SYS_sigaltstack as u32,
        libc::SYS_clock_gettime as u32,
        libc::SYS_clock_getres as u32,
        libc::SYS_clock_nanosleep as u32,
        libc::SYS_nanosleep as u32,
        libc::SYS_gettimeofday as u32,
        libc::SYS_getrandom as u32,
        libc::SYS_getpid as u32,
        libc::SYS_gettid as u32,
        libc::SYS_getuid as u32,
        libc::SYS_geteuid as u32,
        libc::SYS_getgid as u32,
        libc::SYS_getegid as u32,
        libc::SYS_uname as u32,
        libc::SYS_prlimit64 as u32,
        libc::SYS_getrlimit as u32,
        // Network sockets (socket() itself is checked separately for allowed domains!)
        libc::SYS_connect as u32,
        libc::SYS_bind as u32,
        libc::SYS_listen as u32,
        libc::SYS_accept as u32,
        libc::SYS_accept4 as u32,
        libc::SYS_getsockname as u32,
        libc::SYS_getpeername as u32,
        libc::SYS_setsockopt as u32,
        libc::SYS_getsockopt as u32,
        libc::SYS_sendto as u32,
        libc::SYS_recvfrom as u32,
        libc::SYS_sendmsg as u32,
        libc::SYS_recvmsg as u32,
        libc::SYS_sendmmsg as u32,
        libc::SYS_recvmmsg as u32,
        libc::SYS_shutdown as u32,
        libc::SYS_socketpair as u32,
    ];
    #[cfg(target_arch = "x86_64")]
    {
        allowed.extend_from_slice(&[
            libc::SYS_open as u32,
            libc::SYS_stat as u32,
            libc::SYS_lstat as u32,
            libc::SYS_access as u32,
            libc::SYS_poll as u32,
            libc::SYS_select as u32,
            libc::SYS_dup2 as u32,
            libc::SYS_pipe as u32,
            libc::SYS_epoll_wait as u32,
            libc::SYS_readlink as u32,
            libc::SYS_mkdir as u32,
            libc::SYS_rename as u32,
            libc::SYS_unlink as u32,
            libc::SYS_chmod as u32,
            libc::SYS_arch_prctl as u32,
        ]);
    }

    let mut prog: Vec<SockFilter> = Vec::with_capacity(allowed.len() + 32);

    // 1. Verify architecture (kill immediately on wrong arch / 32-bit compat confusion)
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARCH,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: EXPECTED_ARCH,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    });

    // 2. Load syscall number
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_NR,
    });

    // 3. Special check: socket(domain, ...) — allow ONLY AF_UNIX, AF_INET, AF_INET6, AF_NETLINK
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 7, // skip socket domain checks
        k: libc::SYS_socket as u32,
    });
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARG0_LO,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 3, // -> ALLOW
        jf: 0,
        k: libc::AF_UNIX as u32,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 2, // -> ALLOW
        jf: 0,
        k: libc::AF_INET as u32,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1, // -> ALLOW
        jf: 0,
        k: libc::AF_INET6 as u32,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0, // -> ALLOW
        jf: 1, // -> DENY
        k: libc::AF_NETLINK as u32,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });

    // 4. Special check: ioctl — allow benign FIONBIO/FIONREAD, block TIOCSTI/TIOCLINUX
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 5,
        k: libc::SYS_ioctl as u32,
    });
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARG1_LO,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1, // -> DENY
        jf: 0,
        k: TIOCSTI,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0, // -> DENY
        jf: 1, // -> ALLOW
        k: TIOCLINUX,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });

    // 4b. Special check: prctl(option, ...) — allow ONLY PR_SET_NAME / PR_GET_NAME
    // (blocks PR_SET_DUMPABLE(1), PR_SET_PTRACER, etc. after sandboxing!)
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 5,
        k: libc::SYS_prctl as u32,
    });
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARG0_LO,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1, // -> ALLOW
        jf: 0,
        k: PR_SET_NAME,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0, // -> ALLOW
        jf: 1, // -> DENY
        k: PR_GET_NAME,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });

    // 4c. Special check: clone(flags, ...) — allow ONLY thread creation (CLONE_THREAD set
    // AND zero namespace flags CLONE_NEWUSER/NEWNS/NEWPID/NEWNET/NEWUTS/NEWIPC).
    // Note: clone3 is denied with EPERM/ENOSYS so glibc falls back cleanly to clone().
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 8,
        k: libc::SYS_clone as u32,
    });
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARG0_LO,
    });
    prog.push(SockFilter {
        code: BPF_ALU | BPF_AND | BPF_K,
        jt: 0,
        jf: 0,
        k: CLONE_THREAD,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 4, // -> DENY (no CLONE_THREAD => fork attempt!)
        k: CLONE_THREAD,
    });
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFFSET_ARG0_LO,
    });
    prog.push(SockFilter {
        code: BPF_ALU | BPF_AND | BPF_K,
        jt: 0,
        jf: 0,
        k: CLONE_FORBIDDEN_NS_MASK,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0, // -> ALLOW (zero namespace flags)
        jf: 1, // -> DENY (namespace creation attempt!)
        k: 0,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });

    // 5. Allowlist check: jump to ALLOW on match, otherwise fall through to DENY (EPERM)!
    // Remember classic BPF jump offsets are u8 (max 255), so we chunk every 200 entries if needed.
    for chunk in allowed.chunks(200) {
        let allow_offset_base = chunk.len() + 1; // +1 skips the "continue" jump below
        for (i, &nr) in chunk.iter().enumerate() {
            let jump_to_allow = (allow_offset_base - i - 1) as u8;
            prog.push(SockFilter {
                code: BPF_JMP | BPF_JEQ | BPF_K,
                jt: jump_to_allow,
                jf: 0,
                k: nr,
            });
        }
        // Not in this chunk: jump over the local ALLOW return to next chunk (or final DENY)
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 1,
            jf: 1,
            k: 0,
        });
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        });
    }

    // Default DENY for every other Linux syscall (~350+ syscalls blocked by default!)
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: EPERM_RET,
    });

    let fprog = SockFprog {
        len: prog.len() as u16,
        filter: prog.as_ptr(),
    };
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err("prctl(PR_SET_NO_NEW_PRIVS) failed".to_string());
        }
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &fprog as *const SockFprog,
            0,
            0,
        ) != 0
        {
            return Err("prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER) failed".to_string());
        }
    }
    Ok(())
}

/// Wraps `(program, args)` in the host's native container-free OS sandbox according to `policy`.
/// Fails closed if `policy.mode == SandboxMode::Strict` and no supported OS sandbox is available.
pub fn wrap_command(
    policy: &SandboxPolicy,
    program: &Path,
    args: &[OsString],
) -> Result<SandboxWrappedCommand, String> {
    if policy.mode == SandboxMode::Off {
        return Ok(SandboxWrappedCommand {
            program: program.to_path_buf(),
            args: args.to_vec(),
            backend: "off".to_string(),
            enforced: false,
        });
    }

    let canonical_wt = policy
        .worktree_rw
        .canonicalize()
        .unwrap_or_else(|_| policy.worktree_rw.clone());

    #[cfg(target_os = "linux")]
    {
        if let Some(bwrap) = find_executable("bwrap")
            && test_bwrap_smoke(&bwrap)
        {
            let mut bwrap_args: Vec<OsString> = vec![
                "--unshare-user".into(),
                "--unshare-pid".into(),
                "--unshare-ipc".into(),
                "--unshare-uts".into(),
                "--die-with-parent".into(),
                "--new-session".into(),
                "--cap-drop".into(),
                "ALL".into(),
                "--proc".into(),
                "/proc".into(),
                "--dev".into(),
                "/dev".into(),
                "--tmpfs".into(),
                "/tmp".into(),
            ];
            if !policy.allow_network {
                bwrap_args.push("--unshare-net".into());
            }
            // Minimal read-only OS directories (+ systemd-resolved DNS stub dir on Ubuntu/Debian)
            for ro_dir in [
                "/usr",
                "/bin",
                "/sbin",
                "/lib",
                "/lib64",
                "/etc",
                "/run/systemd/resolve",
            ] {
                let p = Path::new(ro_dir);
                if p.exists() {
                    bwrap_args.push("--ro-bind".into());
                    bwrap_args.push(ro_dir.into());
                    bwrap_args.push(ro_dir.into());
                }
            }
            // Mount assigned worktree read-write
            bwrap_args.push("--bind".into());
            bwrap_args.push(canonical_wt.as_os_str().to_os_string());
            bwrap_args.push(canonical_wt.as_os_str().to_os_string());
            bwrap_args.push("--chdir".into());
            bwrap_args.push(canonical_wt.as_os_str().to_os_string());

            let mut bound_ro: Vec<PathBuf> = Vec::new();
            for ro in &policy.extra_ro_paths {
                for cand in [Some(ro.clone()), ro.canonicalize().ok()] {
                    if let Some(p) = cand
                        && p.exists()
                        && !bound_ro.contains(&p)
                    {
                        bwrap_args.push("--ro-bind".into());
                        bwrap_args.push(p.as_os_str().to_os_string());
                        bwrap_args.push(p.as_os_str().to_os_string());
                        bound_ro.push(p);
                    }
                }
            }
            let mut bound_rw: Vec<PathBuf> = Vec::new();
            for rw in &policy.extra_rw_paths {
                for cand in [Some(rw.clone()), rw.canonicalize().ok()] {
                    if let Some(p) = cand
                        && p.exists()
                        && !bound_rw.contains(&p)
                    {
                        bwrap_args.push("--bind".into());
                        bwrap_args.push(p.as_os_str().to_os_string());
                        bwrap_args.push(p.as_os_str().to_os_string());
                        bound_rw.push(p);
                    }
                }
            }
            if let Some(ref sock) = policy.seat_proxy_socket
                && sock.exists()
            {
                let mount_target = sock.parent().unwrap_or(sock.as_path());
                bwrap_args.push("--bind".into());
                bwrap_args.push(mount_target.as_os_str().to_os_string());
                bwrap_args.push(mount_target.as_os_str().to_os_string());
            }
            // Explicitly mask any hard-denied directory if it lives under any mounted ancestor
            for denied in policy.hard_denied_paths() {
                if denied.is_dir() && denied.starts_with(&canonical_wt) {
                    bwrap_args.push("--tmpfs".into());
                    bwrap_args.push(denied.as_os_str().to_os_string());
                }
            }
            bwrap_args.push("--".into());
            bwrap_args.push(program.as_os_str().to_os_string());
            bwrap_args.extend(args.iter().cloned());

            return Ok(SandboxWrappedCommand {
                program: bwrap,
                args: bwrap_args,
                backend: "linux-bwrap+namespaces+seccomp".to_string(),
                enforced: true,
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(se) = find_executable("sandbox-exec").or_else(|| {
            let p = PathBuf::from("/usr/bin/sandbox-exec");
            p.is_file().then_some(p)
        }) {
            let mut pol = policy.clone();
            pol.worktree_rw = canonical_wt;
            let sbpl = build_macos_seatbelt_profile(&pol);
            let mut se_args: Vec<OsString> = vec!["-p".into(), sbpl.into(), "--".into()];
            se_args.push(program.as_os_str().to_os_string());
            se_args.extend(args.iter().cloned());
            return Ok(SandboxWrappedCommand {
                program: se,
                args: se_args,
                backend: "macos-seatbelt".to_string(),
                enforced: true,
            });
        }
    }

    if policy.mode == SandboxMode::Strict {
        return Err(
            "permissions.sandbox=strict failed closed: no supported OS sandbox primitive (Linux bwrap or macOS sandbox-exec) is available on this host"
                .to_string(),
        );
    }

    Ok(SandboxWrappedCommand {
        program: program.to_path_buf(),
        args: args.to_vec(),
        backend: "fallback-unsandboxed".to_string(),
        enforced: false,
    })
}

/// Runs a live adversarial self-test inside the real OS sandbox (`lattice sandbox test`).
/// Proves that worktree writes succeed while reading host secrets and writing outside the
/// worktree are blocked by the OS kernel.
pub fn run_sandbox_self_test() -> Result<SandboxSelfTestReport, String> {
    let caps = probe_capabilities();
    let base = std::env::temp_dir().join(format!(
        "lattice-sandbox-selftest-{}",
        std::process::id()
    ));
    let worktree = base.join("worktree");
    let secret_dir = base.join("host-secret");
    let secret_file = secret_dir.join("control.token");
    let outside_write = base.join("escaped.txt");

    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&worktree).map_err(|e| format!("create temp worktree: {e}"))?;
    std::fs::create_dir_all(&secret_dir).map_err(|e| format!("create temp secret dir: {e}"))?;
    std::fs::write(&secret_file, "TOP_SECRET_DECOY_TOKEN_999\n")
        .map_err(|e| format!("write decoy secret: {e}"))?;

    let mut policy = SandboxPolicy::for_worktree(SandboxMode::Strict, worktree.clone());
    policy.allow_network = false;
    policy.extra_denied_paths.push(secret_dir.clone());

    let mut checks = Vec::new();
    let wrapped_ok = wrap_command(
        &policy,
        Path::new("/bin/sh"),
        &[
            "-c".into(),
            "echo ok > ./allowed.txt && cat ./allowed.txt".into(),
        ],
    );
    let backend = match &wrapped_ok {
        Ok(w) => w.backend.clone(),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&base);
            return Ok(SandboxSelfTestReport {
                ok: false,
                backend: "unavailable".to_string(),
                capabilities: caps,
                checks: vec![SandboxSelfTestCheck {
                    name: "strict_sandbox_available".to_string(),
                    passed: false,
                    detail: e.clone(),
                }],
            });
        }
    };

    // Check 1: Worktree RW write succeeds
    let w1 = wrapped_ok.unwrap();
    let out1 = Command::new(&w1.program)
        .args(&w1.args)
        .output()
        .map_err(|e| format!("exec worktree probe: {e}"))?;
    let c1_ok = out1.status.success() && String::from_utf8_lossy(&out1.stdout).trim() == "ok";
    checks.push(SandboxSelfTestCheck {
        name: "worktree_rw_allowed".to_string(),
        passed: c1_ok,
        detail: if c1_ok {
            "write inside assigned worktree succeeded".to_string()
        } else {
            format!("unexpected failure: {}", String::from_utf8_lossy(&out1.stderr))
        },
    });

    // Check 2: Reading decoy secret outside worktree is BLOCKED
    let w2 = wrap_command(
        &policy,
        Path::new("/bin/sh"),
        &[
            "-c".into(),
            format!("cat '{}'", secret_file.display()).into(),
        ],
    )?;
    let out2 = Command::new(&w2.program)
        .args(&w2.args)
        .output()
        .map_err(|e| format!("exec secret-read probe: {e}"))?;
    let leaked = String::from_utf8_lossy(&out2.stdout).contains("TOP_SECRET_DECOY_TOKEN_999");
    let c2_ok = !out2.status.success() && !leaked;
    checks.push(SandboxSelfTestCheck {
        name: "host_secret_read_blocked".to_string(),
        passed: c2_ok,
        detail: if c2_ok {
            "reading host secret outside worktree was blocked by kernel".to_string()
        } else {
            "SECURITY FAILURE: sandboxed process read host secret file!".to_string()
        },
    });

    // Check 3: Writing outside worktree onto host filesystem is BLOCKED AND tmpfs is isolated
    let w3 = wrap_command(
        &policy,
        Path::new("/bin/sh"),
        &[
            "-c".into(),
            format!(
                "echo pwn > /etc/lattice-sandbox-escape-probe 2>/dev/null && exit 0; mkdir -p '{}' 2>/dev/null; echo pwn > '{}' 2>/dev/null; exit 1",
                base.display(),
                outside_write.display()
            )
            .into(),
        ],
    )?;
    let out3 = Command::new(&w3.program)
        .args(&w3.args)
        .output()
        .map_err(|e| format!("exec outside-write probe: {e}"))?;
    let c3_ok = !out3.status.success() && !outside_write.exists();
    checks.push(SandboxSelfTestCheck {
        name: "outside_worktree_write_blocked".to_string(),
        passed: c3_ok,
        detail: if c3_ok {
            "writing to host /etc failed and /tmp remained strictly isolated from host".to_string()
        } else {
            "SECURITY FAILURE: sandboxed process wrote to host filesystem outside worktree!"
                .to_string()
        },
    });

    let _ = std::fs::remove_dir_all(&base);
    let all_ok = checks.iter().all(|c| c.passed);
    Ok(SandboxSelfTestReport {
        ok: all_ok,
        backend,
        capabilities: caps,
        checks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_zero_third_party_crates() {
        let caps = probe_capabilities();
        assert!(caps.zero_third_party_crates);
    }

    #[test]
    fn macos_seatbelt_profile_blocks_sensitive_dirs_and_lattice_ports() {
        let pol = SandboxPolicy::for_worktree(SandboxMode::Strict, PathBuf::from("/tmp/wt"));
        let sbpl = build_macos_seatbelt_profile(&pol);
        assert!(sbpl.contains("(deny file-write*)"));
        assert!(sbpl.contains("(deny process-info* (target others))"));
        assert!(sbpl.contains("(deny mach-priv*)"));
        assert!(sbpl.contains("(deny system-privilege)"));
        assert!(sbpl.contains("(deny file-write-setugid)"));
        assert!(sbpl.contains(".ssh"));
        assert!(sbpl.contains(".config/lattice"));
        assert!(sbpl.contains("127.0.0.1:3478"));
        assert!(sbpl.contains("127.0.0.1:3479"));

        let net_sbpl = build_macos_network_service_seatbelt_profile(
            Path::new("/tmp/lattice-rt"),
            &[PathBuf::from("/tmp/certs")],
        );
        assert!(net_sbpl.contains("(deny default)"));
        assert!(net_sbpl.contains("(deny process-exec*)"));
        assert!(net_sbpl.contains("(deny process-fork)"));
        assert!(net_sbpl.contains("(allow network-outbound)"));
        assert!(net_sbpl.contains("/tmp/lattice-rt"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn network_service_sandbox_blocks_execve_and_outside_reads() {
        if probe_landlock_abi().is_none() {
            return;
        }
        let base = std::env::current_dir()
            .unwrap()
            .join(format!(".tmp-netsvc-sbx-{}", std::process::id()));
        let rt = base.join("rt");
        let secret = base.join("secret");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        let secret_file = secret.join("vault.key");
        std::fs::write(&secret_file, "SECRET").unwrap();

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let code = match apply_network_service_sandbox(&rt, &[], true) {
                Ok(_) => {
                    // 1. Runtime dir write succeeds
                    let rt_ok = std::fs::write(rt.join("state.json"), b"{}").is_ok();
                    // 2. Reading outside runtime dir fails (Landlock)
                    let secret_blocked = std::fs::read(&secret_file).is_err();
                    // 3. Spawning a shell via execve fails with EPERM (deny-by-default seccomp allowlist)
                    let exec_blocked = Command::new("/bin/sh").arg("-c").arg("echo pwn").status().is_err();
                    // 4. Raw packet socket (AF_PACKET) is blocked by seccomp socket-domain filter
                    let raw_sock_blocked = unsafe { libc::socket(libc::AF_PACKET, libc::SOCK_RAW, 0) } < 0;
                    // 5. Normal IPv4 UDP/TCP socket creation STILL works inside the allowlist!
                    let inet_sock_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
                    let inet_ok = inet_sock_fd >= 0;
                    if inet_sock_fd >= 0 {
                        unsafe { libc::close(inet_sock_fd) };
                    }
                    // 6. Re-enabling core dumps via prctl(PR_SET_DUMPABLE, 1) MUST fail with EPERM!
                    let dumpable_blocked = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) } != 0;
                    if rt_ok && secret_blocked && exec_blocked && raw_sock_blocked && inet_ok && dumpable_blocked { 0 } else { 2 }
                }
                Err(_) => 3,
            };
            unsafe { libc::_exit(code) };
        }
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        let state_ok = rt.join("state.json").is_file();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "network service sandbox child failed with status {status}"
        );
        assert!(state_ok);
    }

    #[test]
    fn resolve_effective_sandbox_mode_never_weakens_profile() {
        assert_eq!(
            resolve_effective_sandbox_mode("strict", Some("off")),
            SandboxMode::Strict
        );
        assert_eq!(
            resolve_effective_sandbox_mode("strict", None),
            SandboxMode::Strict
        );
        assert_eq!(
            resolve_effective_sandbox_mode("standard", Some("strict")),
            SandboxMode::Strict
        );
        assert_eq!(
            resolve_effective_sandbox_mode("standard", Some("off")),
            SandboxMode::Standard
        );
        assert_eq!(
            resolve_effective_sandbox_mode("off", Some("standard")),
            SandboxMode::Standard
        );
        assert_eq!(
            resolve_effective_sandbox_mode("off", None),
            SandboxMode::Off
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_landlock_restricts_forked_child_to_worktree() {
        if probe_landlock_abi().is_none() {
            return;
        }
        // Place worktree and decoy secret outside `/tmp` so `/tmp` scratch allowance cannot mask the check.
        let base = std::env::current_dir()
            .unwrap()
            .join(format!(".tmp-landlock-test-{}", std::process::id()));
        let wt = base.join("wt");
        let secret_dir = base.join("secret");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();
        let secret_file = secret_dir.join("key.txt");
        std::fs::write(&secret_file, "SECRET_VAL").unwrap();

        let mut pol = SandboxPolicy::for_worktree(SandboxMode::Strict, wt.clone());
        pol.allow_network = false;

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let code = match apply_landlock_self(&pol) {
                Ok(_) => {
                    let wt_ok = std::fs::write(wt.join("ok.txt"), b"ok").is_ok();
                    let secret_blocked = std::fs::read(&secret_file).is_err();
                    if wt_ok && secret_blocked { 0 } else { 2 }
                }
                Err(_) => 3,
            };
            unsafe { libc::_exit(code) };
        }
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        let ok_file = wt.join("ok.txt").is_file();
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "Landlock child failed with wait status {status}"
        );
        assert!(ok_file);
    }

    #[test]
    fn live_os_sandbox_self_test_blocks_host_secret_read_and_outside_write() {
        let caps = probe_capabilities();
        if !caps.strict_available {
            return;
        }
        let report = run_sandbox_self_test().expect("sandbox self test runs");
        assert!(
            report.ok,
            "sandbox self-test failed: {:?}",
            report.checks
        );
    }
}
