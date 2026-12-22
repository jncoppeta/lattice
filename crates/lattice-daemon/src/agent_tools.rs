//! Native pure-Rust daemon agent productivity tools (`fs.write_file`, `service.probe`,
//! `code.exec`, `benchmark.run`) requested directly by multi-node agent swarms via
//! `tool_request.json` and controller `tooling-wishlist` traces.
//!
//! Zero new third-party crates (uses `tokio`, `ring::digest::SHA256`, `serde_json`).

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use ring::digest::{Context, SHA256};
use serde_json::{Value, json};

const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    let dig = ctx.finish();
    let mut out = String::with_capacity(64);
    for b in dig.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn encode_base64_bytes(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// Reads `local_path` / `source_path` from the local filesystem and returns base64 + sha256
/// so `fs.write_file` / `file_sync` can transfer files directly across mesh machines in 1 call.
pub fn read_local_file_for_sync(raw_path: &str) -> Result<(String, String, usize), String> {
    let path = validate_write_path(raw_path)?;
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("failed to read local_path '{}': {e}", path.display()))?;
    if bytes.len() > MAX_WRITE_BYTES {
        return Err(format!("local_path exceeds max transfer size ({} bytes)", MAX_WRITE_BYTES));
    }
    let sha = sha256_hex(&bytes);
    let b64 = encode_base64_bytes(&bytes);
    Ok((b64, sha, bytes.len()))
}

/// Unified diff & SHA-256 comparison between two file paths or git diff in a repo (`code.diff`).
pub async fn diff_review(params: &Value) -> Result<Value, String> {
    if let (Some(a), Some(b)) = (
        params.get("path_a").or_else(|| params.get("from_path")).and_then(|v| v.as_str()),
        params.get("path_b").or_else(|| params.get("to_path")).and_then(|v| v.as_str()),
    ) {
        let sha_a = std::fs::read(a).ok().map(|x| sha256_hex(&x));
        let sha_b = std::fs::read(b).ok().map(|x| sha256_hex(&x));
        let identical = sha_a.is_some() && sha_a == sha_b;
        let out = tokio::process::Command::new("diff")
            .args(["-u", a, b])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("diff failed: {e}"))?;
        return Ok(json!({
            "ok": true,
            "mode": "files",
            "path_a": a,
            "path_b": b,
            "sha256_a": sha_a,
            "sha256_b": sha_b,
            "identical": identical,
            "diff": truncate_bytes_utf8(&out.stdout, MAX_OUTPUT_BYTES),
        }));
    }
    let repo = params
        .get("repo")
        .or_else(|| params.get("cwd"))
        .and_then(|v| v.as_str())
        .unwrap_or(".");
    let rev = params
        .get("rev")
        .or_else(|| params.get("base"))
        .and_then(|v| v.as_str())
        .unwrap_or("HEAD");
    let out = tokio::process::Command::new("git")
        .args(["-C", repo, "diff", rev])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("git diff failed: {e}"))?;
    Ok(json!({
        "ok": out.status.success(),
        "mode": "git",
        "repo": repo,
        "base": rev,
        "diff": truncate_bytes_utf8(&out.stdout, MAX_OUTPUT_BYTES),
        "stderr": truncate_bytes_utf8(&out.stderr, 4096),
    }))
}

fn decode_base64_str(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in clean {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => continue,
            _ => return Err(format!("invalid base64 byte: 0x{b:02x}")),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn validate_write_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("invalid path".to_string());
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(format!("path '{trimmed}' must be absolute"));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err("path traversal ('..') is forbidden".to_string());
        }
    }
    let low = trimmed.to_ascii_lowercase();
    for forbidden_prefix in [
        "/etc/",
        "/proc/",
        "/sys/",
        "/boot/",
        "/dev/",
        "/root/",
        "/usr/",
        "/bin/",
        "/sbin/",
        "/lib/",
    ] {
        if low.starts_with(forbidden_prefix) || low == forbidden_prefix.trim_end_matches('/') {
            return Err(format!("refusing to write protected system path '{trimmed}'"));
        }
    }
    for forbidden_seg in [
        "/.ssh/",
        "/.aws/",
        "/.gnupg/",
        "control.token",
        "mcp.token",
        "host.token",
        "auth.json",
    ] {
        if low.contains(forbidden_seg) {
            return Err(format!("refusing to write protected credential path '{trimmed}'"));
        }
    }
    Ok(path)
}

/// Pure-Rust direct file write / cross-machine upload handler (`fs.write_file`).
pub fn fs_write_file(params: &Value) -> Result<Value, String> {
    let raw_path = params
        .get("path")
        .or_else(|| params.get("dest_path"))
        .or_else(|| params.get("target_path"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing params.path".to_string())?;
    let path = validate_write_path(raw_path)?;

    let bytes: Vec<u8> = if let Some(b64) = params
        .get("content_base64")
        .or_else(|| params.get("base64"))
        .and_then(|v| v.as_str())
    {
        decode_base64_str(b64)?
    } else if let Some(txt) = params
        .get("content")
        .or_else(|| params.get("text"))
        .and_then(|v| v.as_str())
    {
        txt.as_bytes().to_vec()
    } else {
        return Err("missing params.content or params.content_base64".to_string());
    };

    if bytes.len() > MAX_WRITE_BYTES {
        return Err(format!(
            "payload exceeds max write size ({} > {} bytes)",
            bytes.len(),
            MAX_WRITE_BYTES
        ));
    }

    let create_dirs = params
        .get("create_dirs")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let append = params
        .get("append")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if create_dirs
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create parent directory: {e}"))?;
    }

    if append {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open '{}' for append: {e}", path.display()))?;
        f.write_all(&bytes)
            .map_err(|e| format!("failed to append '{}': {e}", path.display()))?;
    } else {
        let tmp = path.with_extension(format!(
            "ltmp.{}",
            uuid::Uuid::now_v7().simple()
        ));
        std::fs::write(&tmp, &bytes)
            .map_err(|e| format!("failed to write temp file: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("failed to move file into place: {e}")
        })?;
    }

    let digest = sha256_hex(&bytes);
    Ok(json!({
        "ok": true,
        "path": path.display().to_string(),
        "bytes": bytes.len(),
        "sha256": digest,
        "append": append,
    }))
}

/// Pure-Rust async HTTP/1.1 or TCP service health probe (`service.probe`).
pub async fn service_probe(params: &Value) -> Result<Value, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let timeout_ms = params
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(3000)
        .clamp(100, 15_000);
    let t0 = Instant::now();

    if let Some(raw_url) = params
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (is_https, rest) = if let Some(r) = raw_url.strip_prefix("http://") {
            (false, r)
        } else if let Some(r) = raw_url.strip_prefix("https://") {
            (true, r)
        } else {
            return Err("url must start with http:// or https://".to_string());
        };
        if is_https {
            return Err("service_probe currently supports http:// URLs or TCP host+port probes".to_string());
        }
        let (host_port, req_path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if host_port.contains('\r') || host_port.contains('\n') || req_path.contains('\r') || req_path.contains('\n') {
            return Err("invalid characters in URL".to_string());
        }
        let addr_str = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:80")
        };
        let method = params
            .get("method")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|m| matches!(m.as_str(), "GET" | "POST" | "PUT" | "DELETE" | "HEAD" | "PATCH"))
            .unwrap_or_else(|| "GET".to_string());
        let body_bytes = params
            .get("body")
            .map(|v| {
                if let Some(s) = v.as_str() {
                    s.as_bytes().to_vec()
                } else {
                    serde_json::to_vec(v).unwrap_or_default()
                }
            })
            .unwrap_or_default();

        let fut = async {
            let mut stream = tokio::net::TcpStream::connect(&addr_str)
                .await
                .map_err(|e| format!("connect {addr_str} failed: {e}"))?;
            let mut req = format!(
                "{method} {req_path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\nUser-Agent: lattice-probe/1.0\r\n"
            );
            if let Some(hdrs) = params.get("headers").and_then(|v| v.as_object()) {
                for (k, v) in hdrs {
                    if let Some(vs) = v.as_str()
                        && !k.contains('\r')
                        && !k.contains('\n')
                        && !vs.contains('\r')
                        && !vs.contains('\n')
                    {
                        req.push_str(&format!("{k}: {vs}\r\n"));
                    }
                }
            }
            if !body_bytes.is_empty() {
                if !req.to_ascii_lowercase().contains("content-type:") {
                    req.push_str("Content-Type: application/json\r\n");
                }
                req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
            }
            req.push_str("\r\n");
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| format!("write failed: {e}"))?;
            if !body_bytes.is_empty() {
                stream
                    .write_all(&body_bytes)
                    .await
                    .map_err(|e| format!("write body failed: {e}"))?;
            }
            let mut resp_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            while resp_buf.len() < 32 * 1024 {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => resp_buf.extend_from_slice(&tmp[..n]),
                    Err(e) => return Err(format!("read failed: {e}")),
                }
            }
            let text = String::from_utf8_lossy(&resp_buf);
            let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let status_code = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            let preview: String = body.chars().take(2048).collect();
            Ok::<(u16, String), String>((status_code, preview))
        };

        match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
            Ok(Ok((status_code, body_preview))) => Ok(json!({
                "ok": (200..400).contains(&status_code),
                "protocol": "http",
                "target": raw_url,
                "status_code": status_code,
                "latency_ms": (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                "body_preview": body_preview,
                "error": Value::Null,
            })),
            Ok(Err(e)) => Ok(json!({
                "ok": false,
                "protocol": "http",
                "target": raw_url,
                "status_code": 0,
                "latency_ms": (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                "body_preview": "",
                "error": e,
            })),
            Err(_) => Ok(json!({
                "ok": false,
                "protocol": "http",
                "target": raw_url,
                "status_code": 0,
                "latency_ms": timeout_ms,
                "body_preview": "",
                "error": format!("probe timed out after {timeout_ms}ms"),
            })),
        }
    } else {
        let host = params
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("127.0.0.1")
            .trim();
        let port = params
            .get("port")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "missing params.url or params.port".to_string())?;
        let target = format!("{host}:{port}");
        match tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            tokio::net::TcpStream::connect(&target),
        )
        .await
        {
            Ok(Ok(_)) => Ok(json!({
                "ok": true,
                "protocol": "tcp",
                "target": target,
                "status_code": 200,
                "latency_ms": (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                "error": Value::Null,
            })),
            Ok(Err(e)) => Ok(json!({
                "ok": false,
                "protocol": "tcp",
                "target": target,
                "status_code": 0,
                "latency_ms": (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                "error": e.to_string(),
            })),
            Err(_) => Ok(json!({
                "ok": false,
                "protocol": "tcp",
                "target": target,
                "status_code": 0,
                "latency_ms": timeout_ms,
                "error": format!("TCP probe timed out after {timeout_ms}ms"),
            })),
        }
    }
}

fn parse_test_counts(stdout: &str, stderr: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let combined = format!("{stdout}\n{stderr}");
    // Python unittest: "Ran 12 tests in 0.002s" + "OK" or "FAILED (failures=2, errors=1)"
    for line in combined.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Ran ")
            && let Some(num_s) = rest.split_whitespace().next()
            && let Ok(total) = num_s.parse::<u64>()
        {
            if combined.contains("\nOK") || combined.trim_end().ends_with("OK") {
                return (Some(total), Some(total), Some(0));
            }
            let mut failed = 0u64;
            for pat in ["failures=", "errors="] {
                if let Some(idx) = combined.find(pat) {
                    let tail = &combined[idx + pat.len()..];
                    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(n) = digits.parse::<u64>() {
                        failed += n;
                    }
                }
            }
            return (Some(total), Some(total.saturating_sub(failed)), Some(failed));
        }
    }
    (None, None, None)
}

fn truncate_bytes_utf8(bytes: &[u8], max_bytes: usize) -> String {
    if bytes.len() <= max_bytes {
        String::from_utf8_lossy(bytes).to_string()
    } else {
        let mut s = String::from_utf8_lossy(&bytes[..max_bytes]).to_string();
        s.push_str("\n...[truncated]");
        s
    }
}

/// Structured headless script/command/unittest executor (`code.exec` / `test_run`).
pub async fn code_exec(params: &Value) -> Result<Value, String> {
    let timeout_ms = params
        .get("timeout_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(15_000)
        .clamp(250, 60_000);
    let cwd = params
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("/tmp");

    let (program, args): (String, Vec<String>) = if let Some(script_path) = params
        .get("script_path")
        .or_else(|| params.get("path"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let lang = params
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| {
                if script_path.ends_with(".mjs") || script_path.ends_with(".js") {
                    "node"
                } else if script_path.ends_with(".sh") {
                    "sh"
                } else {
                    "python3"
                }
            });
        match lang {
            "node" | "js" | "javascript" => ("node".to_string(), vec![script_path.to_string()]),
            "sh" | "bash" => ("sh".to_string(), vec![script_path.to_string()]),
            _ => ("python3".to_string(), vec![script_path.to_string()]),
        }
    } else if let Some(cmd_str) = params
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ("sh".to_string(), vec!["-c".to_string(), cmd_str.to_string()])
    } else if let Some(code) = params.get("code").and_then(|v| v.as_str()) {
        let lang = params
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("python3");
        match lang {
            "node" | "js" | "javascript" => ("node".to_string(), vec!["-e".to_string(), code.to_string()]),
            "sh" | "bash" => ("sh".to_string(), vec!["-c".to_string(), code.to_string()]),
            _ => ("python3".to_string(), vec!["-c".to_string(), code.to_string()]),
        }
    } else {
        return Err("missing params.command, params.code, or params.script_path".to_string());
    };

    let t0 = Instant::now();
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&args)
        .current_dir(cwd)
        .env_remove("LATTICE_CONTROL_TOKEN")
        .env_remove("LATTICE_MCP_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn '{program}': {e}"))?;
    match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let duration_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            let stdout = truncate_bytes_utf8(&out.stdout, MAX_OUTPUT_BYTES);
            let stderr = truncate_bytes_utf8(&out.stderr, MAX_OUTPUT_BYTES);
            let code = out.status.code().unwrap_or(-1);
            let (tests_run, tests_passed, tests_failed) = parse_test_counts(&stdout, &stderr);
            Ok(json!({
                "ok": out.status.success(),
                "exit_code": code,
                "duration_ms": duration_ms,
                "stdout": stdout,
                "stderr": stderr,
                "tests_run": tests_run,
                "tests_passed": tests_passed,
                "tests_failed": tests_failed,
            }))
        }
        Ok(Err(e)) => Err(format!("wait failed: {e}")),
        Err(_) => Ok(json!({
            "ok": false,
            "exit_code": -1,
            "timed_out": true,
            "duration_ms": timeout_ms,
            "stdout": "",
            "stderr": format!("execution timed out after {timeout_ms}ms"),
        })),
    }
}

/// Timed N-iteration command benchmark (`benchmark.run`) returning min/p50/p95/p99/max
/// and optionally attaching the result artifact straight onto a live DAG node.
pub async fn benchmark_run(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let iterations = params
        .get("iterations")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .clamp(1, 50) as usize;
    let warmup = params
        .get("warmup")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .clamp(0, 5) as usize;

    for _ in 0..warmup {
        let _ = code_exec(params).await;
    }

    let mut samples: Vec<f64> = Vec::with_capacity(iterations);
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut last_stdout = String::new();
    let mut last_stderr = String::new();

    for _ in 0..iterations {
        let res = code_exec(params).await?;
        let d = res["duration_ms"].as_f64().unwrap_or(0.0);
        samples.push(d);
        if res["ok"].as_bool() == Some(true) {
            passed += 1;
        } else {
            failed += 1;
        }
        last_stdout = res["stdout"].as_str().unwrap_or("").chars().take(1024).collect();
        last_stderr = res["stderr"].as_str().unwrap_or("").chars().take(512).collect();
    }

    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pick = |q: f64| -> f64 {
        let idx = ((samples.len() as f64 * q).floor() as usize).min(samples.len().saturating_sub(1));
        (samples[idx] * 100.0).round() / 100.0
    };
    let min_ms = (samples.first().copied().unwrap_or(0.0) * 100.0).round() / 100.0;
    let max_ms = (samples.last().copied().unwrap_or(0.0) * 100.0).round() / 100.0;
    let metrics = json!({
        "iterations": iterations,
        "passed": passed,
        "failed": failed,
        "min_ms": min_ms,
        "p50_ms": pick(0.50),
        "p95_ms": pick(0.95),
        "p99_ms": pick(0.99),
        "max_ms": max_ms,
    });

    let mut attached_to: Option<Value> = None;
    if let Some(node_id) = params
        .get("attach_node_id")
        .or_else(|| params.get("node_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let attach_params = json!({
            "dag_id": params.get("attach_dag_id").or_else(|| params.get("dag_id")),
            "node_id": node_id,
            "name": params.get("name").and_then(|v| v.as_str()).unwrap_or("benchmark"),
            "summary": format!("benchmark {}x: p50={}ms p95={}ms max={}ms ({}/{})", iterations, pick(0.50), pick(0.95), max_ms, passed, iterations),
            "metrics": metrics,
        });
        if let Ok(att) = crate::dag_engine::attach_dag_artifact(data_dir, &attach_params) {
            attached_to = Some(att);
        }
    }

    Ok(json!({
        "ok": failed == 0,
        "iterations": iterations,
        "passed": passed,
        "failed": failed,
        "min_ms": min_ms,
        "p50_ms": pick(0.50),
        "p95_ms": pick(0.95),
        "p99_ms": pick(0.99),
        "max_ms": max_ms,
        "last_stdout": last_stdout,
        "last_stderr": last_stderr,
        "attached_to": attached_to,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_tools_write_probe_exec_and_benchmark_work() {
        let tmp = std::env::temp_dir().join(format!("lattice_at_{}", uuid::Uuid::new_v4().simple()));
        let script = tmp.join("sample_test.py");

        // 1) fs_write_file rejects traversal & protected dirs, writes UTF-8 + computes SHA256
        assert!(fs_write_file(&json!({ "path": "/etc/evil.txt", "content": "x" })).is_err());
        assert!(fs_write_file(&json!({ "path": "/tmp/../etc/evil", "content": "x" })).is_err());
        let w = fs_write_file(&json!({
            "path": script.display().to_string(),
            "content": "import unittest\nclass T(unittest.TestCase):\n    def test_ok(self): self.assertEqual(2+2, 4)\nif __name__ == '__main__': unittest.main()\n"
        })).unwrap();
        assert_eq!(w["ok"], true);
        assert_eq!(w["sha256"].as_str().unwrap().len(), 64);

        // 2) code_exec runs unittest and parses structured pass counts
        let ex = code_exec(&json!({ "script_path": script.display().to_string() })).await.unwrap();
        assert_eq!(ex["ok"], true);
        assert_eq!(ex["tests_run"], 1);
        assert_eq!(ex["tests_passed"], 1);
        assert_eq!(ex["tests_failed"], 0);

        // 3) benchmark_run returns percentiles
        let bm = benchmark_run(&tmp, &json!({ "command": "true", "iterations": 3 })).await.unwrap();
        assert_eq!(bm["ok"], true);
        assert_eq!(bm["passed"], 3);
        assert!(bm["p95_ms"].as_f64().unwrap() >= 0.0);

        // 4) service_probe verifies closed port cleanly without crashing
        let pr = service_probe(&json!({ "host": "127.0.0.1", "port": 1, "timeout_ms": 200 })).await.unwrap();
        assert_eq!(pr["ok"], false);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
