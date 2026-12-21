//! All-in-one host supervision (ADR-0022).
//!
//! A remote Lattice Web UI reaches this machine through a Tailcat (or SSH)
//! forward to `127.0.0.1:<port>` and expects the Lattice host HTTP/WebSocket
//! API there. The `lattice` binary carries everything that needs:
//!
//! - the daemon (built in: `lattice daemon start`), and
//! - the host runtime (`web/server.mjs` compiled into one executable by
//!   `build.rs`), extracted to the user cache directory on first use.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lattice_ipc::tls::{
    MtlsDiscovery, build_mtls_client_config, load_client_pem_triplet, load_mtls_discovery,
    mtls_env_enabled, mtls_env_required,
};
use rustls_pki_types::ServerName;
use serde_json::{Value, json};

const MTLS_PROPAGATE_ENVS: &[&str] = &[
    "LATTICE_MTLS",
    "LATTICE_MTLS_REQUIRED",
    "LATTICE_MTLS_STRICT_WEB",
    "LATTICE_TLS_DIR",
    "LATTICE_TLS_CA",
    "LATTICE_TLS_CERT",
    "LATTICE_TLS_KEY",
];

fn env_is_one(name: &str) -> bool {
    std::env::var(name).map(|v| v.trim() == "1").unwrap_or(false)
}

fn propagate_mtls_env(cmd: &mut Command) {
    for key in MTLS_PROPAGATE_ENVS {
        if let Ok(val) = std::env::var(key)
            && !val.trim().is_empty()
        {
            cmd.env(key, val);
        }
    }
}

fn discovery_control_addr(disc: &MtlsDiscovery) -> Option<SocketAddr> {
    if !disc.enabled || disc.control_tls_port == 0 {
        return None;
    }
    let ip: IpAddr = disc
        .bind
        .trim()
        .parse::<IpAddr>()
        .ok()
        .filter(|ip| !ip.is_unspecified())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    Some(SocketAddr::new(ip, disc.control_tls_port))
}

fn resolve_tailcat_target_port(
    disc: Option<&MtlsDiscovery>,
    port: u16,
    env_enabled: bool,
    headless: bool,
    strict_web: bool,
) -> u16 {
    let mtls_active = env_enabled || disc.is_some_and(|d| d.enabled);
    if !mtls_active {
        return port;
    }
    if headless || strict_web {
        return port;
    }
    if let Some(p) = disc
        .filter(|d| d.enabled)
        .and_then(|d| d.web_mtls_port)
        .filter(|&p| p > 0)
    {
        return p;
    }
    port.checked_add(1).unwrap_or(port)
}

/// Resolve the internal port that `tailcat serve` should forward to so the outer
/// Tailcat tunnel carries the inner TLS 1.3 mTLS channel when mTLS is active:
/// - `port` when mTLS is disabled, or when `LATTICE_HEADLESS=1` / `LATTICE_MTLS_STRICT_WEB=1`
/// - `mtls.json.web_mtls_port` (or `port + 1`) when split-listener Web UI mTLS is active.
pub fn tailcat_target_port(runtime_dir: &Path, port: u16) -> u16 {
    let disc = load_mtls_discovery(runtime_dir);
    resolve_tailcat_target_port(
        disc.as_ref(),
        port,
        mtls_env_enabled(),
        env_is_one("LATTICE_HEADLESS"),
        env_is_one("LATTICE_MTLS_STRICT_WEB"),
    )
}

mod embed {
    include!(concat!(env!("OUT_DIR"), "/host_embed.rs"));
}

/// Set on the host process (and inherited by everything it spawns) so a
/// `lattice tailcat serve --standalone` started by the host never tries to
/// start another host.
pub const HOST_CHILD_ENV: &str = "LATTICE_HOST_CHILD";

pub type HostResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug)]
pub struct HostOptions {
    pub runtime_dir: PathBuf,
    pub data_dir: Option<PathBuf>,
    pub orchestrator_harness: Option<String>,
    pub bind: String,
    pub port: u16,
}

pub fn is_host_child() -> bool {
    std::env::var(HOST_CHILD_ENV).as_deref() == Ok("1")
}

pub fn has_embedded_host() -> bool {
    !embed::HOST_BIN.is_empty()
}

// ── Daemon ──────────────────────────────────────────────────────────────────

pub fn daemon_running(runtime_dir: &Path) -> bool {
    #[cfg(unix)]
    if UnixStream::connect(runtime_dir.join("control.sock")).is_ok() {
        return true;
    }
    #[cfg(not(unix))]
    if let Some(ep) = lattice_ipc::load_local_endpoints(runtime_dir)
        && ep.control_port > 0
    {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ep.control_port);
        if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
            return true;
        }
    }
    if let Some(disc) = load_mtls_discovery(runtime_dir)
        && let Some(addr) = discovery_control_addr(&disc)
    {
        return TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok();
    }
    false
}

/// Command that starts the daemon: this same binary (`lattice daemon start`),
/// so the daemon always matches the CLI version.
pub fn daemon_command(
    runtime_dir: &Path,
    data_dir: Option<&Path>,
    harness: Option<&str>,
    tui_only: bool,
) -> Command {
    let mut cmd = match std::env::current_exe() {
        Ok(me) => Command::new(me),
        Err(_) => Command::new("lattice"),
    };
    cmd.args(["daemon", "start"]);
    cmd.arg("--runtime-dir").arg(runtime_dir);
    if let Some(d) = data_dir {
        cmd.arg("--data-dir").arg(d);
    }
    if let Some(h) = harness {
        cmd.arg("--orchestrator-harness").arg(h);
    }
    if tui_only {
        cmd.args(["--tui-only", "--no-orchestrator-bootstrap"]);
    }
    propagate_mtls_env(&mut cmd);
    if mtls_env_enabled() {
        cmd.arg("--mtls");
    }
    if mtls_env_required() {
        cmd.arg("--mtls-required");
    }
    cmd
}

/// Start the daemon detached if it is not running. Returns true if started.
pub fn ensure_daemon(opts: &HostOptions) -> HostResult<bool> {
    if daemon_running(&opts.runtime_dir) {
        return Ok(false);
    }
    lattice_core::platform::ensure_private_dir(&opts.runtime_dir)?;
    let log_path = opts.runtime_dir.join("lattice-daemon.log");
    let log = open_private_log_append(&log_path)?;
    let _ = lattice_core::platform::set_private_file_perms(&log_path);
    // When `ensure_host` starts the daemon (for SSH `host start` or `tailcat serve`),
    // run the daemon in `--tui-only` socket mode so only one transport is active at a time.
    let mut cmd = daemon_command(
        &opts.runtime_dir,
        opts.data_dir.as_deref(),
        opts.orchestrator_harness.as_deref(),
        true,
    );
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    detach(&mut cmd);
    cmd.spawn()
        .map_err(|e| format!("failed to start the Lattice daemon: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if daemon_running(&opts.runtime_dir) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "the Lattice daemon did not come up within 10s (log: {})",
        log_path.display()
    )
    .into())
}

// ── Host runtime ────────────────────────────────────────────────────────────

fn open_private_log_append(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

fn cache_dir() -> PathBuf {
    lattice_core::platform::cache_dir().join("host")
}

/// Resolve an executable host runtime: `LATTICE_HOST_BIN`, then the embedded
/// copy (extracted once per build with full SHA-256 + ownership verification),
/// then `lattice-host` next to `lattice`.
pub fn host_binary() -> HostResult<PathBuf> {
    if let Some(p) = std::env::var_os("LATTICE_HOST_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("LATTICE_HOST_BIN={} does not exist", p.display()).into());
    }
    let host_exe_name = lattice_core::platform::executable_name("lattice-host");
    if has_embedded_host() {
        let base_cache = cache_dir();
        let dir = base_cache.join(embed::HOST_HASH);
        let bin = dir.join(&host_exe_name);
        let expected_sha = lattice_core::sha256_hex(embed::HOST_BIN);
        let fresh = fs::symlink_metadata(&bin)
            .ok()
            .filter(|m| {
                if m.file_type().is_symlink() || !m.is_file() || m.len() != embed::HOST_BIN.len() as u64 {
                    return false;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let my_uid = unsafe { libc::geteuid() };
                    m.uid() == my_uid && (m.permissions().mode() & 0o022) == 0
                }
                #[cfg(not(unix))]
                {
                    true
                }
            })
            .and_then(|_| fs::read(&bin).ok())
            .is_some_and(|bytes| lattice_core::sha256_hex(&bytes) == expected_sha);
        if !fresh {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let my_uid = unsafe { libc::geteuid() };
                if let Ok(bm) = fs::symlink_metadata(&base_cache)
                    && (bm.file_type().is_symlink() || bm.uid() != my_uid)
                {
                    return Err(format!(
                        "refusing untrusted host cache directory {}",
                        base_cache.display()
                    )
                    .into());
                }
                if let Ok(dm) = fs::symlink_metadata(&dir)
                    && (dm.file_type().is_symlink() || dm.uid() != my_uid)
                {
                    return Err(format!(
                        "refusing untrusted host version directory {}",
                        dir.display()
                    )
                    .into());
                }
            }
            fs::create_dir_all(&dir)?;
            let _ = lattice_core::platform::set_private_dir_perms(&base_cache);
            let _ = lattice_core::platform::set_private_dir_perms(&dir);
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp = dir.join(format!("lattice-host.{}.{nonce}.tmp", std::process::id()));
            {
                let mut f = lattice_core::platform::open_private_new(&tmp)?;
                f.write_all(embed::HOST_BIN)?;
                f.sync_all()?;
            }
            let _ = lattice_core::platform::set_executable_perms(&tmp, true);
            #[cfg(windows)]
            let _ = fs::remove_file(&bin);
            fs::rename(&tmp, &bin)?;
        }
        return Ok(bin);
    }
    if let Some(sibling) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(&host_exe_name)))
        .filter(|p| p.is_file())
    {
        return Ok(sibling);
    }
    Err("this lattice build has no embedded host runtime. Rebuild with Bun installed (https://bun.sh), or place a `lattice-host` binary next to `lattice`.".into())
}

fn host_addr(opts: &HostOptions) -> HostResult<SocketAddr> {
    (opts.bind.as_str(), opts.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| format!("cannot resolve {}:{}", opts.bind, opts.port).into())
}

enum HostStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for HostStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            HostStream::Plain(s) => s.read(buf),
            HostStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for HostStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            HostStream::Plain(s) => s.write(buf),
            HostStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            HostStream::Plain(s) => s.flush(),
            HostStream::Tls(s) => s.flush(),
        }
    }
}

fn connect_plain_stream(addr: SocketAddr, timeout: Duration) -> Option<HostStream> {
    let s = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    Some(HostStream::Plain(s))
}

fn connect_mtls_stream(
    addr: SocketAddr,
    timeout: Duration,
    tls_dir_override: Option<&Path>,
) -> Result<Option<HostStream>, String> {
    let tcp = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let (ca_pem, cert_pem, key_pem) = load_client_pem_triplet(tls_dir_override, "cli")?;
    let cfg = build_mtls_client_config(&ca_pem, &cert_pem, &key_pem)?;
    let server_name =
        ServerName::try_from("localhost").map_err(|e| format!("invalid TLS server name: {e}"))?;
    let conn = rustls::ClientConnection::new(cfg, server_name)
        .map_err(|e| format!("TLS 1.3 client init failed: {e}"))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.conn
        .complete_io(&mut tls.sock)
        .map_err(|e| format!("TLS 1.3 mTLS handshake to {addr} failed: {e}"))?;
    Ok(Some(HostStream::Tls(Box::new(tls))))
}

fn decode_chunked_simple(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let Some(crlf_rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&raw[i..i + crlf_rel]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        i += crlf_rel + 2;
        if chunk_len == 0 {
            break;
        }
        let end = i.saturating_add(chunk_len).min(raw.len());
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw.get(i..i + 2) == Some(b"\r\n") {
            i += 2;
        }
    }
    out
}

fn ws_upgrade_on_stream(stream: &mut HostStream, addr: SocketAddr) -> Result<(), String> {
    let req = format!(
        "GET /ws/presence HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("WS probe write to {addr} failed: {e}"))?;
    let _ = stream.flush();
    let mut buf = [0u8; 256];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("WS probe read from {addr} failed: {e}"))?;
    let head = String::from_utf8_lossy(&buf[..n]);
    let first = head.lines().next().unwrap_or("").trim();
    if first.starts_with("HTTP/1.1 101") || first.starts_with("HTTP/1.0 101") {
        Ok(())
    } else {
        Err(format!(
            "host at {addr} answered HTTP but failed WebSocket upgrade ({first}); rebuild lattice with Bun >= 1.4.0"
        ))
    }
}

fn probe_host_ws_plain(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    let mut stream = connect_plain_stream(addr, timeout)
        .ok_or_else(|| format!("WS probe connect to {addr} failed"))?;
    ws_upgrade_on_stream(&mut stream, addr)
}

fn probe_host_ws_mtls(
    addr: SocketAddr,
    timeout: Duration,
    tls_dir_override: Option<&Path>,
) -> Result<(), String> {
    let mut stream = connect_mtls_stream(addr, timeout, tls_dir_override)?
        .ok_or_else(|| format!("mTLS WS probe connect to {addr} failed"))?;
    ws_upgrade_on_stream(&mut stream, addr)
}

fn probe_host_ws_resolved(
    addr: SocketAddr,
    tls: bool,
    tls_dir_override: Option<&Path>,
    timeout: Duration,
) -> Result<(), String> {
    if tls {
        probe_host_ws_mtls(addr, timeout, tls_dir_override)
    } else {
        probe_host_ws_plain(addr, timeout)
    }
}

fn secondary_mtls_addr(
    addr: SocketAddr,
    disc: Option<&MtlsDiscovery>,
    strict_web: bool,
) -> Option<SocketAddr> {
    disc.filter(|d| d.enabled)
        .and_then(|d| d.web_mtls_port)
        .filter(|&p| p > 0 && p != addr.port())
        .map(|p| SocketAddr::new(addr.ip(), p))
        .or_else(|| {
            if !strict_web {
                addr.port()
                    .checked_add(1)
                    .map(|p| SocketAddr::new(addr.ip(), p))
            } else {
                None
            }
        })
}

#[allow(dead_code)]
fn probe_host_ws_with_policy(
    addr: SocketAddr,
    disc: Option<&MtlsDiscovery>,
    env_enabled: bool,
    env_required: bool,
    strict_web: bool,
    tls_dir_override: Option<&Path>,
    timeout: Duration,
) -> Result<(), String> {
    let disc_required = disc.is_some_and(|d| d.required);
    let disc_enabled = disc.is_some_and(|d| d.enabled);
    if env_required || disc_required {
        match probe_host_ws_mtls(addr, timeout, tls_dir_override) {
            Ok(()) => return Ok(()),
            Err(first_err) => {
                if let Some(sec) = secondary_mtls_addr(addr, disc, strict_web)
                    && probe_host_ws_mtls(sec, timeout, tls_dir_override).is_ok()
                {
                    return Ok(());
                }
                return Err(format!(
                    "mTLS is required; refusing plaintext WebSocket probe on {addr} ({first_err})"
                ));
            }
        }
    }
    if env_enabled || disc_enabled || strict_web {
        if probe_host_ws_mtls(addr, timeout, tls_dir_override).is_ok() {
            return Ok(());
        }
        if let Some(sec) = secondary_mtls_addr(addr, disc, strict_web)
            && probe_host_ws_mtls(sec, timeout, tls_dir_override).is_ok()
        {
            return Ok(());
        }
        if strict_web {
            return Err(format!(
                "LATTICE_MTLS_STRICT_WEB=1 is set; TLS 1.3 mTLS WebSocket probe to {addr} failed"
            ));
        }
    }
    probe_host_ws_plain(addr, timeout)
}

/// Verify that a Lattice host at `addr` completes RFC 6455 WebSocket upgrades.
#[allow(dead_code)]
pub fn probe_host_ws(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    probe_host_ws_with_policy(
        addr,
        None,
        mtls_env_enabled(),
        mtls_env_required(),
        env_is_one("LATTICE_MTLS_STRICT_WEB"),
        None,
        timeout,
    )
}

fn http_get_bridge_on_stream(
    stream: &mut HostStream,
    addr: SocketAddr,
    timeout: Duration,
) -> Result<Value, String> {
    let req = format!(
        "GET /api/bridge HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return Err(format!(
            "{addr} accepted a connection but is not a Lattice host"
        ));
    }
    let _ = stream.flush();
    let mut raw = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut chunk = [0u8; 4096];
    while Instant::now() < deadline && raw.len() < 64 * 1024 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min((64usize * 1024).saturating_sub(raw.len()));
                raw.extend_from_slice(&chunk[..take]);
            }
            Err(_) => break,
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("{addr} is in use by a program that is not a Lattice host"))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    if !head.starts_with("HTTP/1.") {
        return Err(format!(
            "{addr} is in use by a program that is not a Lattice host"
        ));
    }
    let is_chunked = head.lines().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body_bytes = if is_chunked {
        decode_chunked_simple(&raw[split + 4..])
    } else {
        raw[split + 4..].to_vec()
    };
    let body = String::from_utf8_lossy(&body_bytes);
    match serde_json::from_str::<Value>(body.trim()) {
        Ok(v) if v.get("daemon_ok").is_some() || v.get("protocol").is_some() => Ok(v),
        _ => Err(format!(
            "{addr} is in use by a program that is not a Lattice host (no /api/bridge)"
        )),
    }
}

fn probe_host_plain(addr: SocketAddr, timeout: Duration) -> Result<Option<Value>, String> {
    let Some(mut stream) = connect_plain_stream(addr, timeout) else {
        return Ok(None);
    };
    http_get_bridge_on_stream(&mut stream, addr, timeout).map(Some)
}

fn probe_host_mtls(
    addr: SocketAddr,
    timeout: Duration,
    tls_dir_override: Option<&Path>,
) -> Result<Option<Value>, String> {
    let Some(mut stream) = connect_mtls_stream(addr, timeout, tls_dir_override)? else {
        return Ok(None);
    };
    http_get_bridge_on_stream(&mut stream, addr, timeout).map(Some)
}

struct ResolvedHostProbe {
    bridge: Value,
    addr: SocketAddr,
    tls: bool,
}

fn probe_host_with_policy(
    addr: SocketAddr,
    disc: Option<&MtlsDiscovery>,
    env_enabled: bool,
    env_required: bool,
    strict_web: bool,
    tls_dir_override: Option<&Path>,
    timeout: Duration,
) -> Result<Option<ResolvedHostProbe>, String> {
    let disc_required = disc.is_some_and(|d| d.required);
    let disc_enabled = disc.is_some_and(|d| d.enabled);
    let sec_addr = secondary_mtls_addr(addr, disc, strict_web);

    // Fail closed when mTLS is required: never downgrade to plaintext HTTP probe.
    if env_required || disc_required {
        match probe_host_mtls(addr, timeout, tls_dir_override) {
            Ok(Some(bridge)) => {
                return Ok(Some(ResolvedHostProbe {
                    bridge,
                    addr,
                    tls: true,
                }));
            }
            Ok(None) => {
                if let Some(sec) = sec_addr {
                    return probe_host_mtls(sec, timeout, tls_dir_override).map(|opt| {
                        opt.map(|bridge| ResolvedHostProbe {
                            bridge,
                            addr: sec,
                            tls: true,
                        })
                    });
                }
                return Ok(None);
            }
            Err(first_err) => {
                if let Some(sec) = sec_addr
                    && let Ok(Some(bridge)) = probe_host_mtls(sec, timeout, tls_dir_override)
                {
                    return Ok(Some(ResolvedHostProbe {
                        bridge,
                        addr: sec,
                        tls: true,
                    }));
                }
                return Err(format!(
                    "mTLS is required; refusing plaintext HTTP probe on {addr} ({first_err})"
                ));
            }
        }
    }

    if env_enabled || disc_enabled || strict_web {
        match probe_host_mtls(addr, timeout, tls_dir_override) {
            Ok(Some(bridge)) => {
                return Ok(Some(ResolvedHostProbe {
                    bridge,
                    addr,
                    tls: true,
                }));
            }
            Ok(None) => {
                if let Some(sec) = disc
                    .filter(|d| d.enabled)
                    .and_then(|d| d.web_mtls_port)
                    .filter(|&p| p > 0 && p != addr.port())
                    .map(|p| SocketAddr::new(addr.ip(), p))
                    && let Ok(Some(bridge)) = probe_host_mtls(sec, timeout, tls_dir_override)
                {
                    return Ok(Some(ResolvedHostProbe {
                        bridge,
                        addr: sec,
                        tls: true,
                    }));
                }
                return Ok(None);
            }
            Err(tls_err) => {
                if let Some(sec) = sec_addr
                    && let Ok(Some(bridge)) = probe_host_mtls(sec, timeout, tls_dir_override)
                {
                    return Ok(Some(ResolvedHostProbe {
                        bridge,
                        addr: sec,
                        tls: true,
                    }));
                }
                if strict_web {
                    return Err(tls_err);
                }
                return probe_host_plain(addr, timeout)
                    .map(|opt| {
                        opt.map(|bridge| ResolvedHostProbe {
                            bridge,
                            addr,
                            tls: false,
                        })
                    })
                    .map_err(|_| tls_err);
            }
        }
    }

    probe_host_plain(addr, timeout).map(|opt| {
        opt.map(|bridge| ResolvedHostProbe {
            bridge,
            addr,
            tls: false,
        })
    })
}

/// `GET /api/bridge` on the host port. `Ok(Some(body))` means a Lattice host
/// answered; `Ok(None)` means nothing is listening; `Err` means something
/// else owns the port.
#[allow(dead_code)]
pub fn probe_host(addr: SocketAddr, timeout: Duration) -> Result<Option<Value>, String> {
    probe_host_with_policy(
        addr,
        None,
        mtls_env_enabled(),
        mtls_env_required(),
        env_is_one("LATTICE_MTLS_STRICT_WEB"),
        None,
        timeout,
    )
    .map(|opt| opt.map(|r| r.bridge))
}

fn pid_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("host.pid")
}

fn read_pid(runtime_dir: &Path) -> Option<i32> {
    fs::read_to_string(pid_path(runtime_dir))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|pid: &i32| *pid > 0 && lattice_core::platform::pid_is_alive(*pid as u32))
}

/// Make sure the daemon and a host runtime are serving `bind:port`.
pub fn ensure_host(opts: &HostOptions) -> HostResult<Value> {
    lattice_daemon::validate_unprivileged_port(
        opts.port,
        lattice_daemon::current_process_is_root(),
    )?;
    let daemon_started = ensure_daemon(opts)?;
    let addr = host_addr(opts)?;
    let disc = load_mtls_discovery(&opts.runtime_dir);
    let env_enabled = mtls_env_enabled();
    let env_required = mtls_env_required();
    let strict_web = env_is_one("LATTICE_MTLS_STRICT_WEB");

    if let Some(res) = probe_host_with_policy(
        addr,
        disc.as_ref(),
        env_enabled,
        env_required,
        strict_web,
        None,
        Duration::from_millis(1500),
    )? {
        if probe_host_ws_resolved(res.addr, res.tls, None, Duration::from_millis(1500)).is_ok() {
            let target_port = resolve_tailcat_target_port(
                disc.as_ref(),
                opts.port,
                env_enabled,
                env_is_one("LATTICE_HEADLESS") || res.addr.port() == opts.port && res.tls,
                strict_web,
            );
            return Ok(json!({
                "host": "running",
                "started": false,
                "daemon_started": daemon_started,
                "listen": res.addr.to_string(),
                "pid": read_pid(&opts.runtime_dir),
                "bridge": res.bridge,
                "ws_ok": true,
                "mtls": res.tls,
                "tailcat_target_port": target_port,
            }));
        }
        // Existing host failed WebSocket upgrade self-check (e.g. stale pre-1.4 Bun host);
        // restart it if we own its PID, otherwise report clearly.
        if read_pid(&opts.runtime_dir).is_some() {
            let _ = stop_host(opts);
        } else {
            return Err(format!(
                "existing Lattice host on {} failed WebSocket upgrade self-check; restart it with an updated lattice binary",
                res.addr
            )
            .into());
        }
    }

    let log_path = opts.runtime_dir.join("host.log");
    let log = open_private_log_append(&log_path)?;
    let lattice_bin = std::env::current_exe()?;
    let use_legacy_external_host = std::env::var_os("LATTICE_HOST_BIN")
        .is_some_and(|v| !v.is_empty())
        || env_is_one("LATTICE_BUN_HOST");
    let (mut cmd, host_label) = if use_legacy_external_host {
        let bin = host_binary()?;
        let label = bin.display().to_string();
        (Command::new(&bin), label)
    } else {
        let mut c = Command::new(&lattice_bin);
        c.args([
            "--runtime-dir",
            &opts.runtime_dir.display().to_string(),
            "host",
            "serve-rust",
            "--bind",
            &opts.bind,
            "--port",
            &opts.port.to_string(),
        ]);
        (c, "built-in pure-Rust lattice-host".to_string())
    };
    cmd.env("PORT", opts.port.to_string())
        .env("HOST", &opts.bind)
        .env("LATTICE_HOST", &opts.bind)
        .env("LATTICE_RUNTIME_DIR", &opts.runtime_dir)
        .env("LATTICE_BIN", &lattice_bin)
        .env("LATTICE_HEADLESS", "1")
        .env(HOST_CHILD_ENV, "1")
        .env_remove("LATTICE_BUS_SOCKET")
        .env_remove("LATTICE_SOCKET")
        .env_remove("LATTICE_VAULT_MASTER_KEY")
        .env_remove("LATTICE_TAILCAT_SEED")
        .env_remove("LATTICE_TAILCAT_PRIVATE_KEY")
        .env_remove("LATTICE_TAILCAT_PSK")
        .env_remove("LATTICE_TAILCAT_KEY_FILE")
        .env_remove("LATTICE_CONTROL_TOKEN")
        .env_remove("LATTICE_SEAT_TOKEN")
        .env_remove("LATTICE_EVAL_ALLOW_SANDBOX")
        .current_dir(&opts.runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    propagate_mtls_env(&mut cmd);
    if let Some(d) = disc.as_ref() {
        if d.enabled && !env_enabled {
            cmd.env("LATTICE_MTLS", "1");
        }
        if d.required && !env_required {
            cmd.env("LATTICE_MTLS_REQUIRED", "1");
        }
    }
    detach(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start host runtime {host_label}: {e}"))?;
    let pid = child.id() as i32;
    let _ = lattice_core::platform::write_private_atomic(
        &pid_path(&opts.runtime_dir),
        format!("{pid}\n").as_bytes(),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "host runtime exited during startup ({status}); see {}",
                log_path.display()
            )
            .into());
        }
        let fresh_disc = load_mtls_discovery(&opts.runtime_dir);
        if let Ok(Some(res)) = probe_host_with_policy(
            addr,
            fresh_disc.as_ref(),
            env_enabled,
            env_required,
            strict_web,
            None,
            Duration::from_millis(800),
        ) {
            probe_host_ws_resolved(res.addr, res.tls, None, Duration::from_millis(1500))?;
            // Headless host listens directly on `opts.port` (TLS 1.3 mTLS when enabled).
            let target_port = resolve_tailcat_target_port(
                fresh_disc.as_ref(),
                opts.port,
                env_enabled,
                true,
                strict_web,
            );
            return Ok(json!({
                "host": "running",
                "started": true,
                "daemon_started": daemon_started,
                "listen": res.addr.to_string(),
                "pid": pid,
                "log": log_path.display().to_string(),
                "bridge": res.bridge,
                "ws_ok": true,
                "mtls": res.tls,
                "tailcat_target_port": target_port,
            }));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!(
        "host runtime did not answer on {addr} within 20s; see {}",
        log_path.display()
    )
    .into())
}

pub fn host_status(opts: &HostOptions) -> HostResult<Value> {
    let addr = host_addr(opts)?;
    let disc = load_mtls_discovery(&opts.runtime_dir);
    let probe = probe_host_with_policy(
        addr,
        disc.as_ref(),
        mtls_env_enabled(),
        mtls_env_required(),
        env_is_one("LATTICE_MTLS_STRICT_WEB"),
        None,
        Duration::from_millis(1500),
    );
    let resolved_tls = probe
        .as_ref()
        .ok()
        .and_then(|o| o.as_ref())
        .is_some_and(|r| r.tls);
    Ok(json!({
        "listen": addr.to_string(),
        "daemon_running": daemon_running(&opts.runtime_dir),
        "host": match &probe {
            Ok(Some(_)) => "running",
            Ok(None) => "stopped",
            Err(_) => "port_in_use",
        },
        "mtls": resolved_tls,
        "tailcat_target_port": tailcat_target_port(&opts.runtime_dir, opts.port),
        "bridge": probe.as_ref().ok().and_then(|o| o.as_ref().map(|r| r.bridge.clone())),
        "error": probe.err(),
        "pid": read_pid(&opts.runtime_dir),
        "embedded_runtime": has_embedded_host(),
    }))
}

pub fn stop_host(opts: &HostOptions) -> HostResult<Value> {
    stop_host_with_force(opts, false)
}

pub fn stop_host_with_force(opts: &HostOptions, force: bool) -> HostResult<Value> {
    let Some(pid) = read_pid(&opts.runtime_dir) else {
        let _ = fs::remove_file(pid_path(&opts.runtime_dir));
        return Ok(json!({ "stopped": false, "reason": "no host started by lattice is running" }));
    };
    if pid <= 1 || pid as u32 == std::process::id() {
        let _ = fs::remove_file(pid_path(&opts.runtime_dir));
        return Ok(json!({ "stopped": false, "reason": "invalid host pid" }));
    }
    #[cfg(target_os = "linux")]
    if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
        let cmd_str = String::from_utf8_lossy(&cmdline);
        if !cmd_str.contains("lattice-host")
            && !cmd_str.contains("serve-rust")
            && !cmd_str.contains("server.mjs")
        {
            let _ = fs::remove_file(pid_path(&opts.runtime_dir));
            return Ok(json!({
                "stopped": false,
                "reason": format!("pid {pid} is no longer a lattice-host process (stale host.pid cleaned)")
            }));
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        && out.status.success()
    {
        let cmd_str = String::from_utf8_lossy(&out.stdout);
        if !cmd_str.trim().is_empty()
            && !cmd_str.contains("lattice-host")
            && !cmd_str.contains("serve-rust")
            && !cmd_str.contains("server.mjs")
        {
            let _ = fs::remove_file(pid_path(&opts.runtime_dir));
            return Ok(json!({
                "stopped": false,
                "reason": format!("pid {pid} is no longer a lattice-host process (stale host.pid cleaned)")
            }));
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(comm) = lattice_core::platform::process_image_name(pid as u32) {
        let lower = comm.to_ascii_lowercase();
        if !lower.is_empty()
            && !lower.contains("lattice")
            && !lower.contains("bun")
            && !lower.contains("node")
        {
            let _ = fs::remove_file(pid_path(&opts.runtime_dir));
            return Ok(json!({
                "stopped": false,
                "reason": format!("pid {pid} ({comm}) is no longer a lattice-host process (stale host.pid cleaned)")
            }));
        }
    }
    let _ = lattice_core::platform::terminate_pid(pid as u32, force);
    if !force {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && lattice_core::platform::pid_is_alive(pid as u32) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if lattice_core::platform::pid_is_alive(pid as u32) {
            let _ = lattice_core::platform::terminate_pid(pid as u32, true);
        }
    }
    let _ = fs::remove_file(pid_path(&opts.runtime_dir));
    Ok(json!({ "stopped": true, "pid": pid }))
}

fn is_lattice_process_pid(pid: u32) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    if let Some(comm) = lattice_core::platform::process_image_name(pid) {
        let base = Path::new(&comm)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&comm);
        let lower = base.to_ascii_lowercase();
        return !lower.is_empty() && lower.starts_with("lattice");
    }
    false
}

fn terminate_verified_lattice_pid(pid: u32, force: bool, wait_secs: u64) -> bool {
    if !lattice_core::platform::pid_is_alive(pid) || !is_lattice_process_pid(pid) {
        return false;
    }
    let _ = lattice_core::platform::terminate_pid(pid, force);
    if !force {
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        while Instant::now() < deadline && lattice_core::platform::pid_is_alive(pid) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if lattice_core::platform::pid_is_alive(pid) {
            let _ = lattice_core::platform::terminate_pid(pid, true);
            let kill_deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < kill_deadline && lattice_core::platform::pid_is_alive(pid) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    true
}

fn stop_standalone_tailcat(runtime_dir: &Path, force: bool) -> Value {
    let state_path = lattice_daemon::updater::standalone_tailcat_state_path(runtime_dir);
    let Some(st) = lattice_daemon::updater::load_standalone_tailcat_state(runtime_dir) else {
        return json!({ "stopped": false, "pid": Value::Null });
    };
    let pid = st.pid;
    let stopped = terminate_verified_lattice_pid(pid, force, 3);
    let _ = fs::remove_file(&state_path);
    if stopped {
        json!({ "stopped": true, "pid": pid })
    } else {
        json!({ "stopped": false, "pid": Value::Null, "reason": "stale tailcat-serve.json cleaned" })
    }
}

fn extract_tailcat_listen_addr_from_log(log_text: &str) -> Option<String> {
    for line in log_text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{')
            && let Ok(v) = serde_json::from_str::<Value>(trimmed)
            && let Some(addr) = v.get("listenAddr").and_then(Value::as_str)
            && addr.starts_with("tc")
        {
            return Some(addr.to_string());
        }
    }
    None
}

/// Returns the active standalone Tailcat `tc...` listen address if a detached
/// `lattice tailcat serve` process is running in `runtime_dir`.
pub fn current_standalone_tailcat_addr(runtime_dir: &Path) -> Option<String> {
    let st = lattice_daemon::updater::load_standalone_tailcat_state(runtime_dir)?;
    if st.pid <= 1
        || !lattice_core::platform::pid_is_alive(st.pid)
        || !is_lattice_process_pid(st.pid)
    {
        return None;
    }
    let raw = fs::read_to_string(runtime_dir.join("tailcat-serve.log")).ok()?;
    extract_tailcat_listen_addr_from_log(&raw)
}

/// Ensures a detached standalone `lattice tailcat serve` process is running for `target_port`
/// and returns its live `tc...` listen address. Used by `lattice up` on pure-Rust headless
/// hosts (where `web/server.mjs`'s `machines.tailcat.start` bus RPC is not running).
pub fn ensure_detached_tailcat_serve(
    runtime_dir: &Path,
    key_name: &str,
    target_port: u16,
    regenerate: bool,
    force_restart: bool,
) -> HostResult<String> {
    let port_str = target_port.to_string();

    if !regenerate
        && !force_restart
        && let Some(st) = lattice_daemon::updater::load_standalone_tailcat_state(runtime_dir)
        && st.pid > 1
        && lattice_core::platform::pid_is_alive(st.pid)
        && is_lattice_process_pid(st.pid)
        && st.key == key_name
        && st.port.trim() == port_str
        && let Some(addr) = current_standalone_tailcat_addr(runtime_dir)
    {
        return Ok(addr);
    }

    let _ = stop_standalone_tailcat(runtime_dir, false);
    lattice_core::platform::ensure_private_dir(runtime_dir)?;

    let log_path = runtime_dir.join("tailcat-serve.log");
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    #[cfg(unix)]
    let _ = fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600));

    let lattice_bin = std::env::current_exe()?;
    let mut cmd = Command::new(&lattice_bin);
    cmd.args([
        "--runtime-dir",
        &runtime_dir.display().to_string(),
        "tailcat",
        "serve",
        "--standalone",
        "--no-host",
        "--key",
        key_name,
        "--port",
        &port_str,
    ]);
    if regenerate {
        cmd.arg("--regenerate");
    }
    cmd.env("LATTICE_RUNTIME_DIR", runtime_dir)
        .current_dir(runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    propagate_mtls_env(&mut cmd);
    detach(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start detached tailcat serve: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(&log_path)
            && let Some(addr) = extract_tailcat_listen_addr_from_log(&raw)
        {
            return Ok(addr);
        }
        if let Ok(Some(status)) = child.try_wait() {
            let tail = fs::read_to_string(&log_path).unwrap_or_default();
            let detail = tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("see tailcat-serve.log");
            return Err(format!("tailcat serve exited during startup ({status}): {detail}").into());
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    Err(format!(
        "timed out waiting for tailcat serve to connect to DERP; see {}",
        log_path.display()
    )
    .into())
}

fn stop_daemon_in_runtime(runtime_dir: &Path, force: bool) -> Value {
    let pid_file = runtime_dir.join("daemon.pid");
    let raw = match fs::read_to_string(&pid_file) {
        Ok(s) => s,
        Err(_) => {
            return json!({ "stopped": false, "pid": Value::Null, "reason": "no daemon running in runtime_dir" });
        }
    };
    let Ok(pid_i32) = raw.trim().parse::<i32>() else {
        let _ = fs::remove_file(&pid_file);
        return json!({ "stopped": false, "pid": Value::Null, "reason": "invalid daemon.pid cleaned" });
    };
    if pid_i32 <= 1 || pid_i32 as u32 == std::process::id() {
        let _ = fs::remove_file(&pid_file);
        return json!({ "stopped": false, "pid": Value::Null, "reason": "invalid daemon pid" });
    }
    let pid = pid_i32 as u32;
    let stopped = if lattice_core::platform::pid_is_alive(pid) {
        if !is_lattice_process_pid(pid) {
            let _ = fs::remove_file(&pid_file);
            return json!({
                "stopped": false,
                "pid": Value::Null,
                "reason": format!("pid {pid} is not a lattice process (stale daemon.pid cleaned)")
            });
        }
        terminate_verified_lattice_pid(pid, force, 5)
    } else {
        false
    };
    if !lattice_core::platform::pid_is_alive(pid) {
        let _ = fs::remove_file(&pid_file);
        for sock in ["control.sock", "pty.sock", "bus.sock", "web.sock"] {
            let _ = fs::remove_file(runtime_dir.join(sock));
        }
    }
    if stopped {
        json!({ "stopped": true, "pid": pid })
    } else {
        json!({ "stopped": false, "pid": Value::Null, "reason": "daemon was not running (stale state cleaned)" })
    }
}

#[cfg(target_os = "linux")]
fn stop_system_services() -> (Vec<String>, Vec<String>) {
    let mut stopped = Vec::new();
    let mut warnings = Vec::new();
    let units = ["lattice-ui.service", "lattice.service"];

    // 1. Check system-level systemd units (stop UI first, then daemon so Requires= stays clean)
    let active_sys: Vec<&str> = units
        .iter()
        .copied()
        .filter(|u| {
            Command::new("systemctl")
                .args(["is-active", "--quiet", u])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
        .collect();

    if !active_sys.is_empty() {
        let is_root = lattice_daemon::current_process_is_root();
        let res = if is_root {
            Command::new("systemctl")
                .arg("stop")
                .args(&active_sys)
                .stdin(Stdio::null())
                .output()
        } else {
            Command::new("sudo")
                .args(["-n", "systemctl", "stop"])
                .args(&active_sys)
                .stdin(Stdio::null())
                .output()
        };
        match res {
            Ok(out) if out.status.success() => {
                for u in active_sys {
                    stopped.push(u.to_string());
                }
            }
            _ => {
                warnings.push(format!(
                    "Active systemd unit(s) ({}) require sudo to stop: run `sudo systemctl stop {}`",
                    active_sys.join(", "),
                    active_sys.join(" ")
                ));
            }
        }
    }

    // 2. Check user-level systemd units
    let active_user: Vec<&str> = units
        .iter()
        .copied()
        .filter(|u| {
            Command::new("systemctl")
                .args(["--user", "is-active", "--quiet", u])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
        .collect();

    if !active_user.is_empty() {
        match Command::new("systemctl")
            .args(["--user", "stop"])
            .args(&active_user)
            .stdin(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                for u in active_user {
                    stopped.push(format!("user:{u}"));
                }
            }
            _ => {
                warnings.push(format!(
                    "Could not stop user systemd unit(s): run `systemctl --user stop {}`",
                    active_user.join(" ")
                ));
            }
        }
    }

    (stopped, warnings)
}

#[cfg(target_os = "macos")]
fn stop_system_services() -> (Vec<String>, Vec<String>) {
    let mut stopped = Vec::new();
    let mut warnings = Vec::new();
    let Ok(out) = Command::new("launchctl")
        .arg("list")
        .stdin(Stdio::null())
        .output()
    else {
        return (stopped, warnings);
    };
    if !out.status.success() {
        return (stopped, warnings);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut labels: Vec<String> = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if let Some(label) = cols.last() {
            let lower = label.to_ascii_lowercase();
            if lower.starts_with("com.lattice.") || lower == "lattice" || lower == "lattice-ui" {
                labels.push((*label).to_string());
            }
        }
    }
    for label in labels {
        match Command::new("launchctl")
            .args(["stop", &label])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => stopped.push(format!("launchd:{label}")),
            _ => warnings.push(format!("Could not stop launchd agent '{label}'")),
        }
    }
    (stopped, warnings)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stop_system_services() -> (Vec<String>, Vec<String>) {
    (Vec::new(), Vec::new())
}

/// Detect whether `runtime_dir` corresponds to the host's default/systemd Lattice installation
/// (as opposed to an isolated `--runtime-dir` / custom `LATTICE_RUNTIME_DIR`).
pub fn is_system_default_runtime(explicit_cli_runtime_dir: bool, runtime_dir: &Path) -> bool {
    if explicit_cli_runtime_dir {
        return false;
    }
    let Some(env_rt) = std::env::var_os("LATTICE_RUNTIME_DIR") else {
        return true;
    };
    let env_path = PathBuf::from(&env_rt);
    if env_path == lattice_ipc::default_runtime_dir() {
        return true;
    }
    // Also match standard systemd unit runtime dir (~/.local/state/lattice/run)
    if let Some(home) = std::env::var_os("HOME") {
        let systemd_default = PathBuf::from(home).join(".local/state/lattice/run");
        if env_path == systemd_default || runtime_dir == systemd_default {
            return true;
        }
    }
    false
}

/// Shut down everything Lattice on this system:
/// 1. System/user services (`lattice-ui.service`, `lattice.service` / launchd) when targeting default runtime
/// 2. Standalone `lattice tailcat serve` process in `runtime_dir`
/// 3. Host API (`lattice-host`) in `runtime_dir`
/// 4. Lattice daemon (`lattice-daemon`) in `runtime_dir`
pub fn stop_all_local(
    opts: &HostOptions,
    include_system_services: bool,
    force: bool,
) -> HostResult<Value> {
    let (svc_stopped, svc_warnings) = if include_system_services {
        stop_system_services()
    } else {
        (Vec::new(), Vec::new())
    };

    let tailcat = stop_standalone_tailcat(&opts.runtime_dir, force);
    let host = stop_host_with_force(opts, force)?;
    let daemon = stop_daemon_in_runtime(&opts.runtime_dir, force);

    let any_stopped = !svc_stopped.is_empty()
        || tailcat["stopped"].as_bool() == Some(true)
        || host["stopped"].as_bool() == Some(true)
        || daemon["stopped"].as_bool() == Some(true);

    Ok(json!({
        "stopped": any_stopped,
        "runtime_dir": opts.runtime_dir.display().to_string(),
        "services": {
            "checked": include_system_services,
            "stopped": svc_stopped,
            "warnings": svc_warnings,
        },
        "tailcat": tailcat,
        "host": host,
        "daemon": daemon,
    }))
}

#[cfg(target_os = "linux")]
fn resume_installed_system_services() -> Option<(Vec<String>, Vec<String>, Vec<String>)> {
    let units = ["lattice.service", "lattice-ui.service"];
    let mut installed_sys = Vec::new();
    let mut active_sys = Vec::new();
    let mut inactive_sys = Vec::new();
    for u in units {
        let exists = Command::new("systemctl")
            .args(["cat", u])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if exists {
            installed_sys.push(u);
            let active = Command::new("systemctl")
                .args(["is-active", "--quiet", u])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if active {
                active_sys.push(u.to_string());
            } else {
                inactive_sys.push(u);
            }
        }
    }

    let mut installed_user = Vec::new();
    let mut active_user = Vec::new();
    let mut inactive_user = Vec::new();
    for u in units {
        let exists = Command::new("systemctl")
            .args(["--user", "cat", u])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if exists {
            installed_user.push(u);
            let active = Command::new("systemctl")
                .args(["--user", "is-active", "--quiet", u])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if active {
                active_user.push(format!("user:{u}"));
            } else {
                inactive_user.push(u);
            }
        }
    }

    if installed_sys.is_empty() && installed_user.is_empty() {
        return None;
    }

    let mut started = Vec::new();
    let mut already_active = active_sys;
    already_active.extend(active_user);
    let mut warnings = Vec::new();

    if !inactive_sys.is_empty() {
        let is_root = lattice_daemon::current_process_is_root();
        let res = if is_root {
            Command::new("systemctl")
                .arg("start")
                .args(&inactive_sys)
                .stdin(Stdio::null())
                .output()
        } else {
            Command::new("sudo")
                .args(["-n", "systemctl", "start"])
                .args(&inactive_sys)
                .stdin(Stdio::null())
                .output()
        };
        match res {
            Ok(out) if out.status.success() => {
                for u in inactive_sys {
                    started.push(u.to_string());
                }
            }
            _ => {
                warnings.push(format!(
                    "Installed systemd unit(s) ({}) require sudo to start: run `sudo systemctl start {}`",
                    inactive_sys.join(", "),
                    inactive_sys.join(" ")
                ));
            }
        }
    }

    if !inactive_user.is_empty() {
        match Command::new("systemctl")
            .args(["--user", "start"])
            .args(&inactive_user)
            .stdin(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                for u in inactive_user {
                    started.push(format!("user:{u}"));
                }
            }
            _ => {
                warnings.push(format!(
                    "Could not start user systemd unit(s): run `systemctl --user start {}`",
                    inactive_user.join(" ")
                ));
            }
        }
    }

    Some((started, already_active, warnings))
}

#[cfg(target_os = "macos")]
fn resume_installed_system_services() -> Option<(Vec<String>, Vec<String>, Vec<String>)> {
    let home = std::env::var_os("HOME")?;
    let agents_dir = PathBuf::from(home).join("Library/LaunchAgents");
    let mut plists: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = fs::read_dir(&agents_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".plist")
                && (lower.starts_with("com.lattice.") || lower.starts_with("lattice"))
            {
                let label = name.trim_end_matches(".plist").to_string();
                plists.push((label, entry.path()));
            }
        }
    }
    if plists.is_empty() {
        return None;
    }
    let mut started = Vec::new();
    let mut already_active = Vec::new();
    let mut warnings = Vec::new();
    let list_text = Command::new("launchctl")
        .arg("list")
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    for (label, plist) in plists {
        let running = list_text.lines().any(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            cols.last().copied() == Some(label.as_str())
                && cols.first().is_some_and(|pid| *pid != "-")
        });
        if running {
            already_active.push(format!("launchd:{label}"));
            continue;
        }
        let _ = Command::new("launchctl")
            .args(["load", "-w"])
            .arg(&plist)
            .stdin(Stdio::null())
            .output();
        match Command::new("launchctl")
            .args(["start", &label])
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => started.push(format!("launchd:{label}")),
            _ => warnings.push(format!("Could not start launchd agent '{label}'")),
        }
    }
    Some((started, already_active, warnings))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resume_installed_system_services() -> Option<(Vec<String>, Vec<String>, Vec<String>)> {
    None
}

/// Start or resume Lattice on this system.
/// - If an established system service (systemd/launchd) is installed and `include_system_services`
///   is true, resumes that service and waits briefly for the host bridge to come up.
/// - Otherwise starts a standalone local Lattice service (daemon + embedded host API) so the
///   caller can bring up Tailcat and print the tunnel token.
pub fn up_local(opts: &HostOptions, include_system_services: bool) -> HostResult<Value> {
    if include_system_services
        && let Some((started, already_active, warnings)) = resume_installed_system_services()
    {
        let listen_addr: SocketAddr = format!("{}:{}", opts.bind, opts.port)
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], opts.port)));
        if warnings.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(probe_host(listen_addr, Duration::from_millis(250)), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        return Ok(json!({
            "mode": "service",
            "started": !started.is_empty(),
            "already_running": started.is_empty() && !already_active.is_empty(),
            "listen": format!("{}:{}", opts.bind, opts.port),
            "port": opts.port,
            "runtime_dir": opts.runtime_dir.display().to_string(),
            "services": {
                "started": started,
                "already_active": already_active,
                "warnings": warnings,
            }
        }));
    }

    let status = ensure_host(opts)?;
    let host_started = status["started"].as_bool() == Some(true)
        || status["daemon_started"].as_bool() == Some(true);
    Ok(json!({
        "mode": "standalone",
        "started": host_started,
        "already_running": !host_started,
        "listen": status["listen"].as_str().unwrap_or(&format!("{}:{}", opts.bind, opts.port)),
        "port": opts.port,
        "runtime_dir": opts.runtime_dir.display().to_string(),
        "host": status,
    }))
}

fn detach(cmd: &mut Command) {
    // Own session: the host/daemon outlive the terminal that started them.
    lattice_core::platform::detach_std_command(cmd);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn probe_reports_nothing_listening() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        assert_eq!(probe_host(addr, Duration::from_millis(300)), Ok(None));
    }

    #[test]
    fn probe_rejects_foreign_http_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi");
        });
        assert!(probe_host(addr, Duration::from_millis(500)).is_err());
        t.join().unwrap();
    }

    #[test]
    fn probe_accepts_lattice_bridge() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let body = r#"{"ok":true,"protocol":"lattice.ipc/v1","daemon_ok":true}"#;
            let _ = s.write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes(),
            );
        });
        let got = probe_host(addr, Duration::from_millis(500)).unwrap().unwrap();
        assert_eq!(got["daemon_ok"], json!(true));
        t.join().unwrap();
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "lattice-host-test-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_discovery(control_tls_port: u16, web_mtls_port: Option<u16>, required: bool) -> MtlsDiscovery {
        MtlsDiscovery {
            version: 1,
            enabled: true,
            required,
            pqc_required: false,
            min_tls_version: "TLSv1.3".into(),
            bind: "127.0.0.1".into(),
            control_tls_port,
            pty_tls_port: control_tls_port.saturating_add(1),
            web_mtls_port,
            unix_sockets_enabled: !required,
            ca_fingerprint_sha256: "test-ca".into(),
            daemon_cert_fingerprint_sha256: "test-daemon".into(),
            daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
            pid: std::process::id(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn daemon_running_detects_mtls_discovery_tcp() {
        let rt_dir = temp_test_dir("daemon-running");
        assert!(!daemon_running(&rt_dir));

        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let disc = sample_discovery(port, None, true);
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc).unwrap();

        assert!(daemon_running(&rt_dir));
        drop(l);
        assert!(!daemon_running(&rt_dir));
        let _ = fs::remove_dir_all(&rt_dir);
    }

    #[test]
    fn tailcat_target_port_selects_internal_mtls_port() {
        let disc = sample_discovery(14001, Some(3479), false);
        assert_eq!(resolve_tailcat_target_port(None, 3478, false, false, false), 3478);
        assert_eq!(resolve_tailcat_target_port(Some(&disc), 3478, false, false, false), 3479);
        assert_eq!(resolve_tailcat_target_port(None, 3478, true, false, false), 3479);
        assert_eq!(resolve_tailcat_target_port(Some(&disc), 3478, true, true, false), 3478);
        assert_eq!(resolve_tailcat_target_port(Some(&disc), 3478, true, false, true), 3478);
    }

    #[test]
    fn probe_host_mtls_roundtrip_and_fail_closed() {
        let tls_dir = temp_test_dir("mtls-probe");
        lattice_ipc::x509::init_pki_dir(
            &tls_dir,
            "test-host",
            365,
            90,
            lattice_ipc::x509::KeyAlg::P256,
            true,
        )
        .unwrap();
        let (ca, cert, key) = lattice_ipc::tls::load_server_pem_triplet(Some(&tls_dir), "ui").unwrap();
        let server_cfg = lattice_ipc::tls::build_mtls_server_config(&ca, &cert, &key).unwrap();

        // 1. TLS 1.3 mTLS server handling /api/bridge and /ws/presence
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let srv_cfg_c = server_cfg.clone();
        let t = std::thread::spawn(move || {
            for _ in 0..2 {
                let (tcp, _) = l.accept().unwrap();
                let conn = rustls::ServerConnection::new(srv_cfg_c.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut buf = [0u8; 1024];
                let n = tls.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /ws/presence") {
                    let _ = tls.write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                    );
                } else {
                    let body = r#"{"ok":true,"protocol":"lattice.ipc/v1","daemon_ok":true}"#;
                    let _ = tls.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                }
                let _ = tls.flush();
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }
        });

        let disc = sample_discovery(14001, Some(addr.port()), true);
        let res = probe_host_with_policy(
            addr,
            Some(&disc),
            true,
            true,
            true,
            Some(&tls_dir),
            Duration::from_secs(2),
        )
        .unwrap()
        .unwrap();
        assert!(res.tls);
        assert_eq!(res.bridge["daemon_ok"], json!(true));
        probe_host_ws_with_policy(
            addr,
            Some(&disc),
            true,
            true,
            true,
            Some(&tls_dir),
            Duration::from_secs(2),
        )
        .unwrap();
        t.join().unwrap();

        // 2. Fail-closed: plaintext HTTP server MUST be rejected when required == true
        let plain_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let plain_addr = plain_l.local_addr().unwrap();
        let pt = std::thread::spawn(move || {
            if let Ok((mut s, _)) = plain_l.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\n\r\n{\"daemon_ok\":true}");
            }
        });
        let strict_disc = sample_discovery(14001, Some(plain_addr.port()), true);
        let err = probe_host_with_policy(
            plain_addr,
            Some(&strict_disc),
            true,
            true,
            true,
            Some(&tls_dir),
            Duration::from_millis(800),
        );
        assert!(err.is_err(), "mtls required must fail closed against plaintext HTTP");
        let _ = pt.join();
        let _ = fs::remove_dir_all(&tls_dir);
    }

    #[test]
    fn stop_all_local_is_idempotent_and_cleans_stale_non_lattice_pids() {
        let dir = std::env::temp_dir().join(format!(
            "lattice-stop-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        // Write stale/invalid PID files (self PID must NEVER be signaled!)
        fs::write(dir.join("daemon.pid"), format!("{}\n", std::process::id())).unwrap();
        fs::write(dir.join("host.pid"), "1\n").unwrap();
        fs::write(dir.join("control.sock"), "").unwrap();

        let opts = HostOptions {
            runtime_dir: dir.clone(),
            data_dir: None,
            orchestrator_harness: None,
            bind: "127.0.0.1".into(),
            port: 3478,
        };
        let out = stop_all_local(&opts, false, false).unwrap();
        assert_eq!(out["stopped"], json!(false));
        assert_eq!(out["services"]["checked"], json!(false));
        assert!(!dir.join("daemon.pid").exists(), "stale daemon.pid cleaned");
        assert!(!dir.join("host.pid").exists(), "stale host.pid cleaned");

        // Second call on empty dir is cleanly idempotent
        let out2 = stop_all_local(&opts, false, false).unwrap();
        assert_eq!(out2["stopped"], json!(false));

        // Explicit --runtime-dir must never touch system services
        assert!(!is_system_default_runtime(true, &dir));
        let _ = fs::remove_dir_all(&dir);
    }
}
