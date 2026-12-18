//! Loopback HTTP and WebSocket server.
//!
//! Browsers never see `control.sock`, `pty.sock`, or `control.token`. A remote
//! Lattice is reached by proxying to an SSH local forward (or a direct forward
//! the operator already opened). Proxy requests do not carry the browser's
//! cookies, bearer token, or forwarded headers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};

use crate::access::{Access, AccessInput, decide};
use crate::codec::{self, encode_ws_frame, encode_ws_text, read_ws_frame, ws_accept};
use crate::machines::{Machine, MachineStore, ssh_forward_args, valid_id, valid_ssh_target};
use crate::pty;

const PAGE: &str = include_str!("../static/index.html");
const READ_METHODS: &[&str] = &[
    "system.ping",
    "system.info",
    "bundle.list",
    "bundle.get",
    "bundle.graph.get",
    "registry.list",
    "seat.list",
    "seat.get",
    "seat.activity",
    "seat.transcript.list",
    "seat.transcript.query",
    "escalation.list",
    "approval.list",
    "session.get",
    "session.pane.list",
    "session.pane.get",
    "session.pane.read",
];
const DRIVE_METHODS: &[&str] = &[
    "bundle.start",
    "bundle.cancel",
    "seat.spawn_shell",
    "escalation.respond",
    "approval.resolve",
    "session.workspace.open",
    "session.workspace.rename",
    "session.workspace.move",
    "session.workspace.close",
    "session.tab.open",
    "session.tab.rename",
    "session.tab.move",
    "session.tab.close",
    "session.pane.open",
    "session.pane.rename",
    "session.pane.move",
    "session.pane.close",
    "session.pane.send_text",
    "session.pane.send_keys",
    "session.pane.run",
    "session.pane.resize",
];

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct ServeConfig {
    pub runtime_dir: PathBuf,
    pub state_dir: PathBuf,
    pub token: Option<String>,
}

struct App {
    cfg: ServeConfig,
    machines: Mutex<MachineStore>,
    ssh: Mutex<HashMap<String, Child>>,
}

pub async fn serve(bind: SocketAddr, cfg: ServeConfig) -> std::io::Result<()> {
    if !bind.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lattice-web binds a loopback address only",
        ));
    }
    let listener = TcpListener::bind(bind).await?;
    serve_listener(listener, cfg).await
}

pub async fn serve_listener(listener: TcpListener, cfg: ServeConfig) -> std::io::Result<()> {
    let store = MachineStore::load(&cfg.state_dir.join("machines.json"))?;
    let app = Arc::new(App {
        cfg,
        machines: Mutex::new(store),
        ssh: Mutex::new(HashMap::new()),
    });
    let supervisor = Arc::clone(&app);
    let supervisor = tokio::spawn(async move {
        loop {
            supervise(&supervisor).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    let _stop_supervisor = AbortOnDrop(supervisor);
    loop {
        let (stream, peer) = listener.accept().await?;
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            if let Err(err) = handle(stream, peer, app).await {
                let _ = err;
            }
        });
    }
}

async fn supervise(app: &App) {
    let machines = app.machines.lock().await.machines.clone();
    for machine in machines {
        if machine.enabled && machine.mode == "ssh" {
            let _ = ensure_ssh(app, &machine).await;
        }
    }
}

async fn ensure_ssh(app: &App, machine: &Machine) -> std::io::Result<()> {
    let mut guard = app.ssh.lock().await;
    if let Some(child) = guard.get_mut(&machine.id)
        && child.try_wait()?.is_none()
    {
        return Ok(());
    }
    let Some(args) = ssh_forward_args(machine) else {
        return Ok(());
    };
    let child = Command::new("ssh")
        .args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    guard.insert(machine.id.clone(), child);
    Ok(())
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Request> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if buf.len() > 64 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "closed before headers",
            ));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if len > 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "body too large",
        ));
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body).await?;
    }
    Ok(Request {
        method,
        path: path.to_string(),
        query: query.to_string(),
        headers,
        body,
    })
}

fn header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers.get(name).map(String::as_str)
}

fn query_flag(query: &str, name: &str) -> bool {
    query.split('&').any(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        k == name && (v.is_empty() || v == "1" || v == "true" || v == "watch")
    })
}

fn query_value<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == name).then_some(v)
    })
}

fn access_for(req: &Request, peer: SocketAddr, token: Option<&str>) -> Access {
    decide(AccessInput {
        peer_loopback: peer.ip().is_loopback(),
        host: header(req, "host").unwrap_or(""),
        forwarded_for: header(req, "x-forwarded-for"),
        authorization: header(req, "authorization"),
        watch: query_flag(&req.query, "watch")
            || header(req, "x-lattice-role").is_some_and(|v| v == "watch"),
        token,
    })
}

async fn handle(mut stream: TcpStream, peer: SocketAddr, app: Arc<App>) -> std::io::Result<()> {
    let req = read_request(&mut stream).await?;
    let token = app.cfg.token.as_deref();
    let access = access_for(&req, peer, token);
    if access == Access::Deny {
        return write_json(&mut stream, 401, &json!({"error":"unauthorized"})).await;
    }
    if req.method == "GET" && (req.path == "/" || req.path == "/index.html") {
        return write_bytes(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            PAGE.as_bytes(),
        )
        .await;
    }
    if req.method == "GET" && req.path == "/api/health" {
        return write_json(
            &mut stream,
            200,
            &json!({"ok": true, "bridge": "lattice-web", "role": role_name(access)}),
        )
        .await;
    }
    if req.method == "GET" && req.path == "/api/bridge" {
        let ping = rpc(&app.cfg.runtime_dir, "system.ping", json!({})).await;
        let daemon_ok = ping.as_ref().is_ok_and(|v| v.get("error").is_none());
        return write_json(
            &mut stream,
            if daemon_ok { 200 } else { 503 },
            &json!({
                "daemon_ok": daemon_ok,
                "runtime_dir": app.cfg.runtime_dir.display().to_string(),
                "ping": ping.unwrap_or_else(|e| json!({"error": e})),
            }),
        )
        .await;
    }
    if req.method == "POST" && req.path == "/api/rpc" {
        return rpc_route(&mut stream, &app, access, &req.body).await;
    }
    if req.path == "/api/machines" && req.method == "GET" {
        return list_machines(&mut stream, &app).await;
    }
    if req.path == "/api/machines" && req.method == "POST" {
        return add_machine(&mut stream, &app, &req.body).await;
    }
        if req.method == "GET" && (req.path == "/ws" || req.path.ends_with("/ws")) {
        if let Some((id, "ws")) = machine_suffix(&req.path) {
            let id = id.to_string();
            return proxy_ws(stream, &app, &req, &id, access).await;
        }
        if req.path == "/ws" {
            return local_ws(stream, &app, &req, access).await;
        }
    }
    if let Some((id, suffix)) = machine_suffix(&req.path) {
        if suffix.is_empty() && req.method == "DELETE" {
            return delete_machine(&mut stream, &app, id).await;
        }
        if !suffix.is_empty() {
            let path = format!("/{suffix}");
            let query = if req.query.is_empty() {
                path
            } else {
                format!("{path}?{}", req.query)
            };
            return proxy_http(&mut stream, &app, id, &req.method, &query, &req.body).await;
        }
    }
    write_json(&mut stream, 404, &json!({"error":"not found"})).await
}

fn role_name(access: Access) -> &'static str {
    match access {
        Access::Watch => "watch",
        Access::Drive => "drive",
        Access::Deny => "deny",
    }
}

fn machine_suffix(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/api/machines/")?;
    if rest.is_empty() {
        return None;
    }
    let (id, suffix) = rest.split_once('/').unwrap_or((rest, ""));
    valid_id(id).then_some((id, suffix))
}

fn method_allowed(method: &str, access: Access) -> bool {
    if READ_METHODS.contains(&method) {
        return true;
    }
    access == Access::Drive && DRIVE_METHODS.contains(&method)
}

async fn rpc(runtime_dir: &Path, method: &str, params: Value) -> Result<Value, String> {
    let mut client = lattice_ipc::ControlClient::connect_and_auth_cli(runtime_dir, "tui")
        .await
        .map_err(|e| e.to_string())?;
    client
        .call(method, params)
        .await
        .map_err(|e| e.to_string())
}

async fn rpc_route(
    mut stream: &mut TcpStream,
    app: &App,
    access: Access,
    body: &[u8],
) -> std::io::Result<()> {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return write_json(&mut stream, 400, &json!({"error":"expected json"})).await,
    };
    let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
    if !method_allowed(method, access) {
        return write_json(&mut stream, 403, &json!({"error":"method not allowed"})).await;
    }
    let params = parsed.get("params").cloned().unwrap_or_else(|| json!({}));
    match rpc(&app.cfg.runtime_dir, method, params).await {
        Ok(value) => write_json(&mut stream, 200, &value).await,
        Err(err) => write_json(&mut stream, 503, &json!({"error": err})).await,
    }
}

async fn list_machines(mut stream: &mut TcpStream, app: &App) -> std::io::Result<()> {
    let machines = app.machines.lock().await.machines.clone();
    let mut out = Vec::new();
    for machine in machines {
        let tunnel_open = port_open(machine.local_port).await;
        out.push(json!({
            "id": machine.id,
            "label": machine.label,
            "mode": machine.mode,
            "ssh": machine.ssh,
            "remote_port": machine.remote_port,
            "local_port": machine.local_port,
            "enabled": machine.enabled,
            "tunnel_open": tunnel_open,
        }));
    }
    write_json(&mut stream, 200, &json!({"machines": out})).await
}

async fn add_machine(mut stream: &mut TcpStream, app: &App, body: &[u8]) -> std::io::Result<()> {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return write_json(&mut stream, 400, &json!({"error":"expected json"})).await,
    };
    let mode = parsed
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("ssh");
    let label = parsed
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("remote")
        .trim();
    if label.is_empty() || label.len() > 80 {
        return write_json(&mut stream, 400, &json!({"error":"label is required"})).await;
    }
    let ssh = parsed
        .get("ssh")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let remote_port = parsed
        .get("remote_port")
        .and_then(|v| v.as_u64())
        .unwrap_or(7327) as u16;
    let local_port = parsed.get("local_port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    if mode == "ssh" {
        let Some(target) = ssh.as_deref() else {
            return write_json(&mut stream, 400, &json!({"error":"ssh target is required"})).await;
        };
        if !valid_ssh_target(target) {
            return write_json(&mut stream, 400, &json!({"error":"ssh target is not a host"})).await;
        }
    } else if mode != "direct" {
        return write_json(&mut stream, 400, &json!({"error":"mode must be ssh or direct"})).await;
    }
    let machine = {
        let mut store = app.machines.lock().await;
        match store.insert(Machine {
            id: String::new(),
            label: label.to_string(),
            mode: mode.to_string(),
            ssh,
            remote_port,
            local_port,
            enabled: true,
        }) {
            Ok(machine) => machine,
            Err(err) => return write_json(&mut stream, 500, &json!({"error": err.to_string()})).await,
        }
    };
    if machine.mode == "ssh" {
        let _ = ensure_ssh(app, &machine).await;
    }
    write_json(&mut stream, 201, &serde_json::to_value(&machine).unwrap_or(json!({}))).await
}

async fn delete_machine(mut stream: &mut TcpStream, app: &App, id: &str) -> std::io::Result<()> {
    let removed = app
        .machines
        .lock()
        .await
        .remove(id)
        .unwrap_or(false);
    if let Some(mut child) = app.ssh.lock().await.remove(id) {
        let _ = child.kill().await;
    }
    write_json(&mut stream, 200, &json!({"removed": removed})).await
}

async fn port_open(port: u16) -> bool {
    let Ok(addr) = format!("127.0.0.1:{port}").parse::<SocketAddr>() else {
        return false;
    };
    tokio::time::timeout(Duration::from_millis(200), TcpStream::connect(addr))
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_some()
}

async fn proxy_http(
    mut stream: &mut TcpStream,
    app: &App,
    id: &str,
    method: &str,
    path_and_query: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let Some(port) = app.machines.lock().await.get(id).map(|m| m.local_port) else {
        return write_json(&mut stream, 404, &json!({"error":"unknown machine"})).await;
    };
    let addr: SocketAddr = match format!("127.0.0.1:{port}").parse() {
        Ok(addr) => addr,
        Err(_) => return write_json(&mut stream, 500, &json!({"error":"bad forward"})).await,
    };
    let mut remote = match TcpStream::connect(addr).await {
        Ok(remote) => remote,
        Err(_) => {
            return write_json(&mut stream, 502, &json!({"error":"remote bridge unreachable"})).await;
        }
    };
    let req = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    remote.write_all(req.as_bytes()).await?;
    remote.write_all(body).await?;
    remote.flush().await?;
    let mut raw = Vec::new();
    remote.read_to_end(&mut raw).await?;
    let (status, content_type, payload) = split_response(&raw);
    write_bytes(stream, status, &content_type, &payload).await
}

fn split_response(raw: &[u8]) -> (u16, String, Vec<u8>) {
    let Some(split_at) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return (502, "application/json".into(), br#"{"error":"bad remote response"}"#.to_vec());
    };
    let head = String::from_utf8_lossy(&raw[..split_at]);
    let body = raw[split_at + 4..].to_vec();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(502);
    let content_type = head
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-type")
                .then(|| value.trim().to_string())
        })
        .unwrap_or_else(|| "application/json".into());
    (status, content_type, body)
}

async fn local_ws(
    mut stream: TcpStream,
    app: &App,
    req: &Request,
    access: Access,
) -> std::io::Result<()> {
    let Some(key) = header(req, "sec-websocket-key") else {
        return write_json(&mut stream, 400, &json!({"error":"missing websocket key"})).await;
    };
    let seat = query_value(&req.query, "seat_id").unwrap_or("").to_string();
    if seat.is_empty() {
        return write_json(&mut stream, 400, &json!({"error":"seat_id is required"})).await;
    }
    accept_ws(&mut stream, key).await?;
    let (outbound_tx, outbound_rx) = mpsc::channel::<String>(32);
    let (inbound_tx, inbound_rx) = mpsc::channel::<Value>(32);
    let runtime = app.cfg.runtime_dir.clone();
    let seat_for_pty = seat.clone();
    let watch = access == Access::Watch;
    tokio::spawn(async move {
        let _ = pty::attach(
            &runtime,
            &seat_for_pty,
            100,
            30,
            watch,
            inbound_rx,
            outbound_tx,
        )
        .await;
    });
    relay_ws(stream, inbound_tx, outbound_rx, watch).await
}

async fn proxy_ws(
    mut stream: TcpStream,
    app: &App,
    req: &Request,
    id: &str,
    access: Access,
) -> std::io::Result<()> {
    let Some(key) = header(req, "sec-websocket-key") else {
        return write_json(&mut stream, 400, &json!({"error":"missing websocket key"})).await;
    };
    let Some(port) = app.machines.lock().await.get(id).map(|m| m.local_port) else {
        return write_json(&mut stream, 404, &json!({"error":"unknown machine"})).await;
    };
    let query = if req.query.is_empty() {
        "/ws".to_string()
    } else {
        format!("/ws?{}", req.query)
    };
    let mut remote = match TcpStream::connect(format!("127.0.0.1:{port}").parse::<SocketAddr>().unwrap()).await {
        Ok(remote) => remote,
        Err(_) => return write_json(&mut stream, 502, &json!({"error":"remote bridge unreachable"})).await,
    };
    let remote_key = codec::b64(&codec::sha1(format!("lattice-web-{port}").as_bytes())[..16]);
    let upgrade = format!(
        "GET {query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {remote_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    remote.write_all(upgrade.as_bytes()).await?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = remote.read(&mut byte).await?;
        if n == 0 {
            return write_json(&mut stream, 502, &json!({"error":"remote closed the upgrade"})).await;
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > 8192 {
            return write_json(&mut stream, 502, &json!({"error":"remote upgrade too large"})).await;
        }
    }
    if !String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101") {
        return write_json(&mut stream, 502, &json!({"error":"remote refused the terminal"})).await;
    }
    accept_ws(&mut stream, key).await?;
    let (mut remote_read, remote_write) = remote.into_split();
    let remote_write = Arc::new(Mutex::new(remote_write));
    let (mut local_read, local_write) = stream.into_split();
    let local_write = Arc::new(Mutex::new(local_write));
    let watch = access == Access::Watch;
    let remote_for_client = Arc::clone(&remote_write);
    let local_for_ping = Arc::clone(&local_write);
    let to_remote = async move {
        loop {
            let Some(frame) = read_ws_frame(&mut local_read, 1024 * 1024).await? else {
                break;
            };
            if frame.opcode == 0x8 {
                break;
            }
            if frame.opcode == 0x9 {
                let mut guard = local_for_ping.lock().await;
                codec::write_all(&mut *guard, &encode_ws_frame(0xA, &frame.payload)).await?;
                continue;
            }
            if watch && frame.opcode == 0x1 && frame_is_drive(&frame.payload) {
                continue;
            }
            let masked = mask_frame(frame.opcode, &frame.payload);
            let mut guard = remote_for_client.lock().await;
            guard.write_all(&masked).await?;
            guard.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let remote_for_pong = Arc::clone(&remote_write);
    let local_for_server = Arc::clone(&local_write);
    let to_local = async move {
        loop {
            let Some(frame) = read_ws_frame(&mut remote_read, 1024 * 1024).await? else {
                break;
            };
            if frame.opcode == 0x8 {
                break;
            }
            if frame.opcode == 0x9 {
                let pong = mask_frame(0xA, &frame.payload);
                let mut guard = remote_for_pong.lock().await;
                guard.write_all(&pong).await?;
                continue;
            }
            if frame.opcode == 0x1 || frame.opcode == 0x2 {
                let mut guard = local_for_server.lock().await;
                codec::write_all(&mut *guard, &encode_ws_frame(frame.opcode, &frame.payload)).await?;
            }
        }
        Ok::<(), std::io::Error>(())
    };
    let _ = tokio::join!(to_remote, to_local);
    Ok(())
}

fn frame_is_drive(payload: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    matches!(
        value.get("type").and_then(|v| v.as_str()).unwrap_or(""),
        "input" | "resize" | "keys"
    )
}

fn mask_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [0x21, 0x43, 0x65, 0x87];
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0F));
    let len_mark = |out: &mut Vec<u8>| {
        if payload.len() < 126 {
            out.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            out.push(0x80 | 126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            out.push(0x80 | 127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
    };
    len_mark(&mut out);
    out.extend_from_slice(&mask);
    for (i, byte) in payload.iter().enumerate() {
        out.push(byte ^ mask[i % 4]);
    }
    out
}

async fn accept_ws(stream: &mut TcpStream, key: &str) -> std::io::Result<()> {
    let accept = ws_accept(key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await
}

async fn relay_ws(
    stream: TcpStream,
    inbound: mpsc::Sender<Value>,
    mut outbound: mpsc::Receiver<String>,
    watch: bool,
) -> std::io::Result<()> {
    let (mut read, write) = stream.into_split();
    let writer = Arc::new(Mutex::new(write));
    let writer_for_out = Arc::clone(&writer);
    let pump = tokio::spawn(async move {
        while let Some(text) = outbound.recv().await {
            let frame = encode_ws_text(&text);
            let mut guard = writer_for_out.lock().await;
            if codec::write_all(&mut *guard, &frame).await.is_err() {
                break;
            }
        }
    });
    loop {
        let Some(frame) = read_ws_frame(&mut read, 1024 * 1024).await? else {
            break;
        };
        if frame.opcode == 0x8 {
            break;
        }
        if frame.opcode == 0x9 {
            let mut guard = writer.lock().await;
            codec::write_all(&mut *guard, &encode_ws_frame(0xA, &frame.payload)).await?;
            continue;
        }
        if frame.opcode != 0x1 {
            continue;
        }
        if watch {
            continue;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&frame.payload) {
            let _ = inbound.send(value).await;
        }
    }
    pump.abort();
    Ok(())
}

async fn write_json(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_bytes(stream, status, "application/json", &body).await
}

async fn write_bytes(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

pub fn default_state_dir() -> PathBuf {
    if let Ok(value) = std::env::var("LATTICE_WEB_STATE")
        && !value.is_empty()
    {
        return PathBuf::from(value);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config").join("lattice-web");
    }
    std::env::temp_dir().join("lattice-web")
}
