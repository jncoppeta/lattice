//! Isolated per-seat Unix domain socket proxy (`SeatSocketProxy`).
//!
//! Ensures sandboxed worker agents NEVER receive access to the host's `$LATTICE_RUNTIME_DIR`,
//! `control.token`, `host.token`, or raw daemon `control.sock`. Instead, the runtime binds a
//! private `0700` temp directory containing only a filtered `control.sock` (`0600`) that:
//! 1. Allows ONLY adapter/seat-scoped RPC methods (strictly blocking `policy.*`, `profile.*`,
//!    `vault.*`, `settings.*`, `system.update.*`, `security.*`, `daemon.*`, `pty.*`, `session.*`,
//!    `workspace.*`, `tailcat.*`, `audit.*`).
//! 2. Pins `auth.hello` strictly to `role = "adapter"` and the seat's ephemeral `seat_token`
//!    (rejecting any attempt to authenticate as `"cli"` or `"tui"`).
//! 3. Caps frame sizes to 1 MiB to prevent memory exhaustion from an untrusted agent.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

const MAX_PROXY_LINE_BYTES: usize = 1024 * 1024;

/// Strictly allowlisted JSON-RPC methods reachable by a sandboxed worker Seat.
const ALLOWED_SEAT_METHODS: &[&str] = &[
    "system.ping",
    "auth.hello",
    "adapter.heartbeat",
    "adapter.emit",
    "adapter.report",
    "mailbox.send",
    "mailbox.poll",
    "mailbox.ack",
    "msg.send",
    "msg.inbox",
    "msg.wait",
    "msg.ack",
    "msg.reply",
    "msg.list",
    "msg.peers",
    "msg.whoami",
    "seat.delegate",
    "dag.get",
    "dag.update",
];

static PROXY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Inspects a single NDJSON JSON-RPC request line from a sandboxed seat.
/// Returns `Ok(sanitized_line_json)` if permitted, or `Err(json_rpc_error_response)` if blocked.
pub fn filter_seat_rpc_line(
    line: &str,
    expected_seat_id: &str,
    expected_seat_token: &str,
) -> Result<String, String> {
    if line.len() > MAX_PROXY_LINE_BYTES {
        return Err(serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {
                "code": -32600,
                "message": "request exceeds seat proxy 1 MiB frame limit"
            }
        }))
        .unwrap());
    }

    let mut req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => {
            return Err(serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32700,
                    "message": "invalid JSON-RPC frame at seat socket proxy"
                }
            }))
            .unwrap());
        }
    };

    let req_id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if !ALLOWED_SEAT_METHODS.contains(&method) {
        return Err(serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32003,
                "message": format!("method '{method}' is forbidden by seat socket proxy"),
                "data": { "seat_proxy_blocked": true, "method": method }
            }
        }))
        .unwrap());
    }

    if method == "auth.hello" {
        let role = req["params"]["role"].as_str().unwrap_or("");
        if role != "adapter" {
            return Err(serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32003,
                    "message": format!("auth.hello role '{role}' forbidden by seat socket proxy (adapter role only)"),
                    "data": { "seat_proxy_blocked": true, "role": role }
                }
            }))
            .unwrap());
        }
        // Always pin seat_token + seat_id to this seat's ephemeral credentials and strip control_token
        if let Some(params) = req.get_mut("params").and_then(|v| v.as_object_mut()) {
            params.remove("control_token");
            params.remove("token");
            params.insert(
                "seat_token".to_string(),
                Value::String(expected_seat_token.to_string()),
            );
            params.insert(
                "seat_id".to_string(),
                Value::String(expected_seat_id.to_string()),
            );
        }
    }

    serde_json::to_string(&req).map_err(|_| {
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": -32603, "message": "seat proxy serialization error" }
        }))
        .unwrap()
    })
}

/// Running per-seat Unix socket proxy handle. Dropping this handle stops the proxy and deletes
/// its private temporary directory.
pub struct SeatSocketProxy {
    proxy_dir: PathBuf,
    socket_path: PathBuf,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl SeatSocketProxy {
    /// Directory suitable for mounting as `$LATTICE_RUNTIME_DIR` inside a sandboxed worker.
    /// Contains ONLY `control.sock` — never `control.token`, `host.token`, or `pty.sock`.
    pub fn runtime_dir(&self) -> &Path {
        &self.proxy_dir
    }

    /// Path to the filtered Unix domain socket (`<proxy_dir>/control.sock`).
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Spawns a new filtered Unix socket proxy forwarding strictly allowed seat RPCs to
    /// `upstream_control_sock`.
    #[cfg(unix)]
    pub fn spawn(
        upstream_control_sock: PathBuf,
        seat_id: String,
        seat_token: String,
    ) -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;

        let seq = PROXY_SEQ.fetch_add(1, Ordering::Relaxed);
        let proxy_dir = std::env::temp_dir().join(format!(
            "lattice-seat-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&proxy_dir);
        std::fs::create_dir_all(&proxy_dir)
            .map_err(|e| format!("create seat proxy dir: {e}"))?;
        std::fs::set_permissions(&proxy_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod seat proxy dir: {e}"))?;

        let socket_path = proxy_dir.join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path)
            .map_err(|e| format!("bind seat proxy socket {}: {e}", socket_path.display()))?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod seat proxy socket: {e}"))?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    accept_res = listener.accept() => {
                        let Ok((client_stream, _)) = accept_res else {
                            break;
                        };
                        let upstream_path = upstream_control_sock.clone();
                        let sid = seat_id.clone();
                        let stoken = seat_token.clone();
                        tokio::spawn(async move {
                            let _ = handle_proxy_connection(client_stream, upstream_path, sid, stoken).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            proxy_dir,
            socket_path,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    #[cfg(not(unix))]
    pub fn spawn(
        _upstream_control_sock: PathBuf,
        _seat_id: String,
        _seat_token: String,
    ) -> Result<Self, String> {
        Err("SeatSocketProxy requires Unix domain sockets".to_string())
    }
}

impl Drop for SeatSocketProxy {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.proxy_dir);
    }
}

#[cfg(unix)]
async fn handle_proxy_connection(
    client_stream: tokio::net::UnixStream,
    upstream_path: PathBuf,
    seat_id: String,
    seat_token: String,
) -> std::io::Result<()> {
    let (client_r, mut client_w) = client_stream.into_split();
    let mut client_lines = BufReader::new(client_r).lines();

    // Full-duplex response multiplexer so long-running RPCs (e.g. `msg.wait`) never stall
    // concurrent `msg.send` / `adapter.heartbeat` frames on the same persistent seat connection.
    let (resp_tx, mut resp_rx) = tokio::sync::mpsc::channel::<String>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(resp_line) = resp_rx.recv().await {
            if client_w.write_all(resp_line.as_bytes()).await.is_err() {
                break;
            }
            if client_w.write_all(b"\n").await.is_err() {
                break;
            }
            if client_w.flush().await.is_err() {
                break;
            }
        }
    });

    let mut upstream_w: Option<tokio::net::unix::OwnedWriteHalf> = None;
    let mut upstream_reader_task: Option<tokio::task::JoinHandle<()>> = None;

    while let Some(line) = client_lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match filter_seat_rpc_line(trimmed, &seat_id, &seat_token) {
            Err(err_json) => {
                if resp_tx.send(err_json).await.is_err() {
                    break;
                }
            }
            Ok(sanitized) => {
                if upstream_w.is_none() {
                    match tokio::net::UnixStream::connect(&upstream_path).await {
                        Ok(u) => {
                            let (ur, uw) = u.into_split();
                            let tx_clone = resp_tx.clone();
                            upstream_reader_task = Some(tokio::spawn(async move {
                                let mut ur_lines = BufReader::new(ur).lines();
                                while let Ok(Some(resp)) = ur_lines.next_line().await {
                                    if tx_clone.send(resp).await.is_err() {
                                        break;
                                    }
                                }
                            }));
                            upstream_w = Some(uw);
                        }
                        Err(e) => {
                            let err = json!({
                                "jsonrpc": "2.0",
                                "id": Value::Null,
                                "error": {
                                    "code": -32000,
                                    "message": format!("upstream daemon unreachable: {e}")
                                }
                            });
                            if resp_tx.send(err.to_string()).await.is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                }
                if let Some(ref mut uw) = upstream_w {
                    if uw.write_all(sanitized.as_bytes()).await.is_err()
                        || uw.write_all(b"\n").await.is_err()
                        || uw.flush().await.is_err()
                    {
                        break;
                    }
                }
            }
        }
    }

    drop(upstream_w);
    if let Some(handle) = upstream_reader_task {
        let _ = handle.await;
    }
    drop(resp_tx);
    let _ = writer_task.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_blocks_privileged_rpcs_and_cli_role() {
        let blocked = filter_seat_rpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"policy.set","params":{"feature":"files_read","enabled":true}}"#,
            "seat-1",
            "st_secret",
        );
        assert!(blocked.is_err());
        let err_val: Value = serde_json::from_str(&blocked.unwrap_err()).unwrap();
        assert_eq!(err_val["error"]["code"], -32003);

        let cli_auth = filter_seat_rpc_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"auth.hello","params":{"role":"cli","token":"stolen"}}"#,
            "seat-1",
            "st_secret",
        );
        assert!(cli_auth.is_err());

        let adapter_auth = filter_seat_rpc_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"auth.hello","params":{"role":"adapter","seat_token":"wrong","control_token":"stolen"}}"#,
            "seat-1",
            "st_secret",
        )
        .expect("adapter auth allowed and pinned");
        let parsed: Value = serde_json::from_str(&adapter_auth).unwrap();
        assert_eq!(parsed["params"]["seat_token"], "st_secret");
        assert_eq!(parsed["params"]["seat_id"], "seat-1");
        assert!(parsed["params"].get("control_token").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn seat_socket_proxy_forwards_ping_and_rejects_policy_set() {
        let tmp = tempfile::tempdir().unwrap();
        let upstream_sock = tmp.path().join("upstream.sock");
        let upstream = tokio::net::UnixListener::bind(&upstream_sock).unwrap();
        let upstream_task = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "pong": true, "method": req["method"] }
                });
                w.write_all(resp.to_string().as_bytes()).await.unwrap();
                w.write_all(b"\n").await.unwrap();
                w.flush().await.unwrap();
            }
        });

        let proxy = SeatSocketProxy::spawn(
            upstream_sock.clone(),
            "seat-42".to_string(),
            "st_tok42".to_string(),
        )
        .expect("spawn proxy");
        let sock_path = proxy.socket_path().to_path_buf();
        let dir_path = proxy.runtime_dir().to_path_buf();

        let client = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        let (cr, mut cw) = client.into_split();
        let mut clines = BufReader::new(cr).lines();

        // 1. Blocked admin method never reaches upstream
        cw.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"policy.set\",\"params\":{}}\n",
        )
        .await
        .unwrap();
        let r1: Value = serde_json::from_str(&clines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r1["error"]["code"], -32003);

        // 2. Allowed method forwards cleanly
        cw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"system.ping\",\"params\":{}}\n")
            .await
            .unwrap();
        let r2: Value = serde_json::from_str(&clines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(r2["result"]["pong"], true);

        drop(proxy);
        upstream_task.abort();
        assert!(!dir_path.exists(), "proxy dir should be cleaned up on drop");
    }
}
