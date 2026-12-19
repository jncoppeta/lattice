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
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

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
    UnixStream::connect(runtime_dir.join("control.sock")).is_ok()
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
    cmd
}

/// Start the daemon detached if it is not running. Returns true if started.
pub fn ensure_daemon(opts: &HostOptions) -> HostResult<bool> {
    if daemon_running(&opts.runtime_dir) {
        return Ok(false);
    }
    fs::create_dir_all(&opts.runtime_dir)?;
    let _ = fs::set_permissions(&opts.runtime_dir, fs::Permissions::from_mode(0o700));
    let log_path = opts.runtime_dir.join("lattice-daemon.log");
    let log = OpenOptions::new().create(true).append(true).open(&log_path)?;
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

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into())).join(".cache")
        })
        .join("lattice/host")
}

/// Resolve an executable host runtime: `LATTICE_HOST_BIN`, then the embedded
/// copy (extracted once per build), then `lattice-host` next to `lattice`.
pub fn host_binary() -> HostResult<PathBuf> {
    if let Some(p) = std::env::var_os("LATTICE_HOST_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("LATTICE_HOST_BIN={} does not exist", p.display()).into());
    }
    if has_embedded_host() {
        let dir = cache_dir().join(embed::HOST_HASH);
        let bin = dir.join("lattice-host");
        let fresh = fs::metadata(&bin)
            .map(|m| m.len() == embed::HOST_BIN.len() as u64)
            .unwrap_or(false);
        if !fresh {
            fs::create_dir_all(&dir)?;
            let tmp = dir.join(format!("lattice-host.{}.tmp", std::process::id()));
            {
                let mut f = fs::File::create(&tmp)?;
                f.write_all(embed::HOST_BIN)?;
                f.sync_all()?;
            }
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
            fs::rename(&tmp, &bin)?;
        }
        return Ok(bin);
    }
    if let Some(sibling) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("lattice-host")))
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

/// Verify that a Lattice host at `addr` completes RFC 6455 WebSocket upgrades.
pub fn probe_host_ws(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("WS probe connect to {addr} failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET /ws/presence HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("WS probe write to {addr} failed: {e}"))?;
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

/// `GET /api/bridge` on the host port. `Ok(Some(body))` means a Lattice host
/// answered; `Ok(None)` means nothing is listening; `Err` means something
/// else owns the port.
pub fn probe_host(addr: SocketAddr, timeout: Duration) -> Result<Option<Value>, String> {
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET /api/bridge HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return Err(format!("{addr} accepted a connection but is not a Lattice host"));
    }
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Err(format!("{addr} is in use by a program that is not a Lattice host"));
    };
    if !head.starts_with("HTTP/1.") {
        return Err(format!("{addr} is in use by a program that is not a Lattice host"));
    }
    match serde_json::from_str::<Value>(body.trim()) {
        Ok(v) if v.get("daemon_ok").is_some() || v.get("protocol").is_some() => Ok(Some(v)),
        _ => Err(format!(
            "{addr} is in use by a program that is not a Lattice host (no /api/bridge)"
        )),
    }
}

fn pid_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("host.pid")
}

fn read_pid(runtime_dir: &Path) -> Option<i32> {
    fs::read_to_string(pid_path(runtime_dir))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .filter(|pid: &i32| *pid > 0 && unsafe { libc::kill(*pid, 0) } == 0)
}

/// Make sure the daemon and a host runtime are serving `bind:port`.
pub fn ensure_host(opts: &HostOptions) -> HostResult<Value> {
    lattice_daemon::validate_unprivileged_port(
        opts.port,
        lattice_daemon::current_process_is_root(),
    )?;
    let daemon_started = ensure_daemon(opts)?;
    let addr = host_addr(opts)?;
    if let Some(bridge) = probe_host(addr, Duration::from_millis(1500))? {
        if probe_host_ws(addr, Duration::from_millis(1500)).is_ok() {
            return Ok(json!({
                "host": "running",
                "started": false,
                "daemon_started": daemon_started,
                "listen": addr.to_string(),
                "pid": read_pid(&opts.runtime_dir),
                "bridge": bridge,
                "ws_ok": true,
            }));
        }
        // Existing host failed WebSocket upgrade self-check (e.g. stale pre-1.4 Bun host);
        // restart it if we own its PID, otherwise report clearly.
        if read_pid(&opts.runtime_dir).is_some() {
            let _ = stop_host(opts);
        } else {
            return Err(format!(
                "existing Lattice host on {addr} failed WebSocket upgrade self-check; restart it with an updated lattice binary"
            )
            .into());
        }
    }

    let bin = host_binary()?;
    let log_path = opts.runtime_dir.join("host.log");
    let log = OpenOptions::new().create(true).append(true).open(&log_path)?;
    let lattice_bin = std::env::current_exe()?;
    let mut cmd = Command::new(&bin);
    cmd.env("PORT", opts.port.to_string())
        .env("HOST", &opts.bind)
        .env("LATTICE_HOST", &opts.bind)
        .env("LATTICE_RUNTIME_DIR", &opts.runtime_dir)
        .env("LATTICE_BIN", &lattice_bin)
        .env("LATTICE_HEADLESS", "1")
        .env(HOST_CHILD_ENV, "1")
        .env_remove("LATTICE_BUS_SOCKET")
        .env_remove("LATTICE_SOCKET")
        .current_dir(&opts.runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    detach(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start host runtime {}: {e}", bin.display()))?;
    let pid = child.id() as i32;
    let _ = fs::write(pid_path(&opts.runtime_dir), format!("{pid}\n"));

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "host runtime exited during startup ({status}); see {}",
                log_path.display()
            )
            .into());
        }
        if let Ok(Some(bridge)) = probe_host(addr, Duration::from_millis(800)) {
            probe_host_ws(addr, Duration::from_millis(1500))?;
            return Ok(json!({
                "host": "running",
                "started": true,
                "daemon_started": daemon_started,
                "listen": addr.to_string(),
                "pid": pid,
                "log": log_path.display().to_string(),
                "bridge": bridge,
                "ws_ok": true,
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
    let probe = probe_host(addr, Duration::from_millis(1500));
    Ok(json!({
        "listen": addr.to_string(),
        "daemon_running": daemon_running(&opts.runtime_dir),
        "host": match &probe {
            Ok(Some(_)) => "running",
            Ok(None) => "stopped",
            Err(_) => "port_in_use",
        },
        "bridge": probe.as_ref().ok().cloned().flatten(),
        "error": probe.err(),
        "pid": read_pid(&opts.runtime_dir),
        "embedded_runtime": has_embedded_host(),
    }))
}

pub fn stop_host(opts: &HostOptions) -> HostResult<Value> {
    let Some(pid) = read_pid(&opts.runtime_dir) else {
        let _ = fs::remove_file(pid_path(&opts.runtime_dir));
        return Ok(json!({ "stopped": false, "reason": "no host started by lattice is running" }));
    };
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && unsafe { libc::kill(pid, 0) } == 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
    let _ = fs::remove_file(pid_path(&opts.runtime_dir));
    Ok(json!({ "stopped": true, "pid": pid }))
}

fn detach(cmd: &mut Command) {
    // Own session: the host/daemon outlive the terminal that started them.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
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
}
