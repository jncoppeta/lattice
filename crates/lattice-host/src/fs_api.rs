//! Sandboxed File Explorer & Anti-Exfiltration File Transfer handlers for `lattice-host`.
//!
//! Enforces Lattice's split Mesh RBAC policy model:
//! - File Explorer: `files_read`, `files_write`
//! - File Transfer / Anti-Exfiltration: `files_download`, `files_upload` (enforced unconditionally)

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::json;

use crate::HostState;
use crate::http_ws::{HttpRequest, HttpResponse, MAX_UPLOAD_BODY_BYTES};

const MAX_DOWNLOAD_BODY_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct MkdirBody {
    path: String,
}

#[derive(Debug, Deserialize)]
struct RenameBody {
    from: String,
    to: String,
}

#[derive(Debug, Deserialize)]
struct DeleteBody {
    path: String,
    #[serde(default)]
    recursive: bool,
}

fn validate_fs_path(raw: &str) -> Result<PathBuf, HttpResponse> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(HttpResponse::json(400, &json!({ "error": "invalid filesystem path" })));
    }
    let p = if trimmed == "~" || trimmed.starts_with("~/") {
        let home = lattice_core::platform::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        if trimmed == "~" {
            home
        } else {
            home.join(&trimmed[2..])
        }
    } else {
        PathBuf::from(trimmed)
    };
    if !p.is_absolute() {
        return Err(HttpResponse::json(400, &json!({ "error": "path must be absolute" })));
    }
    // Reject any `..` traversal component outright before symlink/protected-dir checks!
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(HttpResponse::json(
            403,
            &json!({ "error": "path traversal ('..') components are forbidden" }),
        ));
    }
    Ok(p)
}

fn protected_directories(state: &HostState) -> Vec<PathBuf> {
    let mut dirs = vec![
        state.runtime_dir.clone(),
        lattice_core::platform::config_dir().join("lattice"),
        lattice_core::platform::state_dir().join("lattice"),
        lattice_core::platform::data_dir().join("lattice"),
    ];
    if let Some(home) = lattice_core::platform::home_dir() {
        for rel in [
            ".config/lattice",
            ".local/state/lattice",
            ".local/share/lattice",
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
        ] {
            dirs.push(home.join(rel));
        }
    }
    let mut expanded = Vec::with_capacity(dirs.len() * 2);
    for d in dirs {
        if let Ok(canon) = std::fs::canonicalize(&d)
            && canon != d
        {
            expanded.push(canon);
        }
        expanded.push(d);
    }
    expanded
}

/// Ensures no existing path component (nor any ancestor) is a symlink AND blocks access/writes
/// inside sensitive Lattice control/config/credential directories (including canonical aliases!).
fn validate_write_target_safe(state: &HostState, p: &Path) -> Result<(), HttpResponse> {
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(HttpResponse::json(
            403,
            &json!({ "error": "path traversal ('..') components are forbidden" }),
        ));
    }
    // Reject any symlink along the path (prevents parent-symlink escape to /etc or ~/.ssh!)
    let mut cur = PathBuf::new();
    let mut deepest_existing = PathBuf::new();
    for comp in p.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(HttpResponse::json(
                    403,
                    &json!({ "error": "refusing access through symlink path component" }),
                ));
            }
            deepest_existing = cur.clone();
        }
    }
    let mut candidate_paths = vec![p.to_path_buf()];
    if !deepest_existing.as_os_str().is_empty()
        && let Ok(canon_base) = std::fs::canonicalize(&deepest_existing)
        && let Ok(suffix) = p.strip_prefix(&deepest_existing)
    {
        candidate_paths.push(canon_base.join(suffix));
    }
    let protected = protected_directories(state);
    for cand in &candidate_paths {
        for prot in &protected {
            if cand.starts_with(prot) {
                return Err(HttpResponse::json(
                    403,
                    &json!({ "error": "refusing remote filesystem access inside protected Lattice/credential directory" }),
                ));
            }
        }
    }
    Ok(())
}

fn reject_symlink_or_canonicalize(p: &Path) -> Result<PathBuf, HttpResponse> {
    if let Ok(meta) = std::fs::symlink_metadata(p)
        && meta.file_type().is_symlink()
    {
        return Err(HttpResponse::json(403, &json!({ "error": "symlink access denied" })));
    }
    std::fs::canonicalize(p).map_err(|e| {
        let code = if e.kind() == std::io::ErrorKind::NotFound { 404 } else { 400 };
        HttpResponse::json(code, &json!({ "error": e.to_string() }))
    })
}

async fn require_policy_flag(state: &HostState, feature: &'static str) -> Result<(), HttpResponse> {
    let policy = state.load_mesh_policy().await;
    if !policy.get_feature(feature).unwrap_or(false) {
        return Err(HttpResponse::json(
            403,
            &json!({
                "error": format!("Mesh RBAC policy '{feature}' is disabled on this machine"),
                "policy_key": feature,
            }),
        ));
    }
    Ok(())
}

pub async fn handle_fs_route(state: &HostState, req: &HttpRequest) -> Option<HttpResponse> {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/fs/cwd") => {
            if let Err(e) = require_policy_flag(state, "files_read").await {
                return Some(e);
            }
            let cwd = std::env::current_dir()
                .or_else(|_| {
                    lattice_core::platform::home_dir()
                        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no home"))
                })
                .unwrap_or_else(|_| PathBuf::from("/"));
            Some(HttpResponse::json(200, &json!({ "cwd": cwd.display().to_string() })))
        }
        ("GET", "/api/fs/list") => {
            if let Err(e) = require_policy_flag(state, "files_read").await {
                return Some(e);
            }
            let target = match req.query_param("path") {
                Some(ref s) if !s.trim().is_empty() => match validate_fs_path(s) {
                    Ok(p) => p,
                    Err(e) => return Some(e),
                },
                _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            };
            let canonical = match reject_symlink_or_canonicalize(&target) {
                Ok(c) => c,
                Err(e) => return Some(e),
            };
            let rd = match std::fs::read_dir(&canonical) {
                Ok(rd) => rd,
                Err(e) => return Some(HttpResponse::json(400, &json!({ "error": e.to_string() }))),
            };
            let mut entries = Vec::new();
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                let Ok(meta) = ent.metadata() else {
                    continue;
                };
                let is_dir = meta.is_dir();
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                entries.push(json!({
                    "name": name,
                    "path": ent.path().display().to_string(),
                    "is_dir": is_dir,
                    "size": if is_dir { 0 } else { meta.len() },
                    "mtime_ms": mtime_ms,
                }));
            }
            entries.sort_by(|a, b| {
                let da = a["is_dir"].as_bool().unwrap_or(false);
                let db = b["is_dir"].as_bool().unwrap_or(false);
                db.cmp(&da).then_with(|| {
                    a["name"]
                        .as_str()
                        .unwrap_or("")
                        .cmp(b["name"].as_str().unwrap_or(""))
                })
            });
            Some(HttpResponse::json(
                200,
                &json!({ "path": canonical.display().to_string(), "entries": entries }),
            ))
        }
        ("GET", "/api/fs/download") => {
            if let Err(e) = require_policy_flag(state, "files_download").await {
                return Some(e);
            }
            let Some(raw) = req.query_param("path") else {
                return Some(HttpResponse::json(400, &json!({ "error": "missing path parameter" })));
            };
            let p = match validate_fs_path(&raw) {
                Ok(p) => p,
                Err(e) => return Some(e),
            };
            let canonical = match reject_symlink_or_canonicalize(&p) {
                Ok(c) => c,
                Err(e) => return Some(e),
            };
            if let Err(e) = validate_write_target_safe(state, &canonical) {
                return Some(e);
            }
            let Ok(meta) = std::fs::symlink_metadata(&canonical) else {
                return Some(HttpResponse::json(404, &json!({ "error": "file not found" })));
            };
            if !meta.file_type().is_file() {
                return Some(HttpResponse::json(400, &json!({ "error": "not a regular file" })));
            }
            if meta.len() > MAX_DOWNLOAD_BODY_BYTES {
                return Some(HttpResponse::json(
                    413,
                    &json!({ "error": "file exceeds 100 MiB download limit" }),
                ));
            }
            let p_clone = canonical.clone();
            match tokio::task::spawn_blocking(move || {
                use std::io::Read;
                let f = std::fs::File::open(&p_clone)?;
                let mut out = Vec::new();
                f.take(MAX_DOWNLOAD_BODY_BYTES + 1).read_to_end(&mut out)?;
                if out.len() as u64 > MAX_DOWNLOAD_BODY_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::FileTooLarge,
                        "file grew past 100 MiB download limit",
                    ));
                }
                Ok(out)
            })
            .await
            {
                Ok(Ok(bytes)) => {
                    let fname: String = canonical
                        .file_name()
                        .map(|n| {
                            n.to_string_lossy()
                                .chars()
                                .filter(|&c| c >= ' ' && c != '\x7f' && c != '"' && c != '\\' && c != ';')
                                .take(180)
                                .collect()
                        })
                        .filter(|s: &String| !s.is_empty())
                        .unwrap_or_else(|| "download.bin".to_string());
                    Some(
                        HttpResponse::bytes(200, "application/octet-stream", bytes)
                            .with_header("Content-Disposition", format!("attachment; filename=\"{fname}\"")),
                    )
                }
                Ok(Err(e)) => Some(HttpResponse::json(500, &json!({ "error": e.to_string() }))),
                Err(e) => Some(HttpResponse::json(500, &json!({ "error": e.to_string() }))),
            }
        }
        ("POST", "/api/fs/mkdir") => {
            if let Err(e) = require_policy_flag(state, "files_write").await {
                return Some(e);
            }
            let Ok(body) = serde_json::from_slice::<MkdirBody>(&req.body) else {
                return Some(HttpResponse::json(400, &json!({ "error": "invalid JSON body" })));
            };
            let p = match validate_fs_path(&body.path) {
                Ok(p) => p,
                Err(e) => return Some(e),
            };
            if let Err(e) = validate_write_target_safe(state, &p) {
                return Some(e);
            }
            match std::fs::create_dir_all(&p) {
                Ok(()) => Some(HttpResponse::json(200, &json!({ "ok": true, "path": p.display().to_string() }))),
                Err(e) => Some(HttpResponse::json(400, &json!({ "error": e.to_string() }))),
            }
        }
        ("POST", "/api/fs/rename") => {
            if let Err(e) = require_policy_flag(state, "files_write").await {
                return Some(e);
            }
            let Ok(body) = serde_json::from_slice::<RenameBody>(&req.body) else {
                return Some(HttpResponse::json(400, &json!({ "error": "invalid JSON body" })));
            };
            let from = match validate_fs_path(&body.from) {
                Ok(p) => p,
                Err(e) => return Some(e),
            };
            let to = match validate_fs_path(&body.to) {
                Ok(p) => p,
                Err(e) => return Some(e),
            };
            let canonical_from = match reject_symlink_or_canonicalize(&from) {
                Ok(c) => c,
                Err(e) => return Some(e),
            };
            if let Err(e) = validate_write_target_safe(state, &canonical_from) {
                return Some(e);
            }
            if let Err(e) = validate_write_target_safe(state, &to) {
                return Some(e);
            }
            match std::fs::rename(&canonical_from, &to) {
                Ok(()) => Some(HttpResponse::json(200, &json!({ "ok": true }))),
                Err(e) => Some(HttpResponse::json(400, &json!({ "error": e.to_string() }))),
            }
        }
        ("POST", "/api/fs/delete") => {
            if let Err(e) = require_policy_flag(state, "files_write").await {
                return Some(e);
            }
            let Ok(body) = serde_json::from_slice::<DeleteBody>(&req.body) else {
                return Some(HttpResponse::json(400, &json!({ "error": "invalid JSON body" })));
            };
            let p = match validate_fs_path(&body.path) {
                Ok(p) => p,
                Err(e) => return Some(e),
            };
            let canonical = match reject_symlink_or_canonicalize(&p) {
                Ok(c) => c,
                Err(e) => return Some(e),
            };
            if let Err(e) = validate_write_target_safe(state, &canonical) {
                return Some(e);
            }
            if canonical == Path::new("/") {
                return Some(HttpResponse::json(403, &json!({ "error": "refusing to delete root directory" })));
            }
            let res = if canonical.is_dir() {
                if body.recursive {
                    std::fs::remove_dir_all(&canonical)
                } else {
                    std::fs::remove_dir(&canonical)
                }
            } else {
                std::fs::remove_file(&canonical)
            };
            match res {
                Ok(()) => Some(HttpResponse::json(200, &json!({ "ok": true }))),
                Err(e) => Some(HttpResponse::json(400, &json!({ "error": e.to_string() }))),
            }
        }
        ("POST", "/api/fs/upload/raw") => {
            if let Err(e) = require_policy_flag(state, "files_upload").await {
                return Some(e);
            }
            if req.body.len() > MAX_UPLOAD_BODY_BYTES {
                return Some(HttpResponse::json(413, &json!({ "error": "upload exceeds 100 MiB limit" })));
            }
            let raw = if let Some(p) = req.query_param("path") {
                p
            } else if let (Some(dir), Some(name)) = (req.query_param("dir"), req.query_param("name")) {
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || name.contains('\\')
                    || name.contains('\0')
                {
                    return Some(HttpResponse::json(400, &json!({ "error": "invalid upload filename" })));
                }
                PathBuf::from(dir).join(name).to_string_lossy().into_owned()
            } else {
                return Some(HttpResponse::json(400, &json!({ "error": "missing path (or dir+name) parameter" })));
            };
            let p = match validate_fs_path(&raw) {
                Ok(p) => p,
                Err(e) => return Some(e),
            };
            if let Err(e) = validate_write_target_safe(state, &p) {
                return Some(e);
            }
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let body_clone = req.body.clone();
            let p_clone = p.clone();
            match tokio::task::spawn_blocking(move || std::fs::write(&p_clone, &body_clone)).await {
                Ok(Ok(())) => Some(HttpResponse::json(
                    200,
                    &json!({ "ok": true, "path": p.display().to_string(), "bytes": req.body.len() }),
                )),
                Ok(Err(e)) => Some(HttpResponse::json(500, &json!({ "error": e.to_string() }))),
                Err(e) => Some(HttpResponse::json(500, &json!({ "error": e.to_string() }))),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostServeConfig;

    #[test]
    fn fs_path_guards_block_dotdot_traversal_and_protected_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = HostServeConfig {
            runtime_dir: tmp.path().to_path_buf(),
            ..HostServeConfig::default()
        };
        let state = HostState::new(&cfg, false);

        // `..` traversal MUST be rejected outright even before protected-dir checks
        assert!(validate_fs_path("/tmp/../etc/passwd").is_err());
        assert!(validate_fs_path("/tmp/../home/user/.config/lattice/tailcat/peers.json").is_err());

        // Direct writes into runtime_dir or ~/.config/lattice MUST be rejected
        let tok = tmp.path().join("control.token");
        assert!(validate_write_target_safe(&state, &tok).is_err());
        let peers = lattice_core::platform::config_dir()
            .join("lattice")
            .join("tailcat")
            .join("peers.json");
        assert!(validate_write_target_safe(&state, &peers).is_err());
    }
}
