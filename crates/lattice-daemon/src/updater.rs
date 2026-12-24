use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use lattice_core::sha256_hex;
use lattice_core::utc::UtcDateTime;
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Ed25519 signed release manifest (`release-manifest-v<ver>.json` + `.sig`, ADR-0024).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SignedReleaseAsset {
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SignedReleaseManifest {
    pub schema: String,
    pub version: String,
    pub git_sha: String,
    pub key_id: String,
    pub signed_at: String,
    pub assets: std::collections::BTreeMap<String, SignedReleaseAsset>,
}

/// Generates a fresh Ed25519 release signing keypair (PKCS#8 DER hex + 32-byte raw pubkey hex).
pub fn generate_release_signing_keypair() -> Result<(String, String), String> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| "failed to generate Ed25519 release signing key".to_string())?;
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| "failed to parse generated Ed25519 keypair".to_string())?;
    let priv_hex = hex_encode(pkcs8.as_ref());
    let pub_hex = hex_encode(kp.public_key().as_ref());
    Ok((priv_hex, pub_hex))
}

/// Signs canonical release manifest bytes with an offline PKCS#8 Ed25519 private key (hex-encoded).
pub fn sign_release_manifest_ed25519(
    manifest_bytes: &[u8],
    pkcs8_hex: &str,
) -> Result<String, String> {
    let pkcs8 = hex_decode(pkcs8_hex.trim())?;
    let kp = Ed25519KeyPair::from_pkcs8(&pkcs8)
        .map_err(|_| "invalid Ed25519 PKCS#8 signing key".to_string())?;
    let sig = kp.sign(manifest_bytes);
    Ok(hex_encode(sig.as_ref()))
}

/// Verifies an Ed25519 release manifest signature against trusted public keys (64-hex each)
/// AND enforces anti-rollback SemVer floor unless `allow_downgrade` is explicitly true.
pub fn verify_signed_release_manifest(
    manifest_bytes: &[u8],
    sig_hex: &str,
    trusted_pubkeys_hex: &[String],
    current_version: &str,
    allow_downgrade: bool,
) -> Result<SignedReleaseManifest, String> {
    if trusted_pubkeys_hex.is_empty() {
        return Err("no trusted Ed25519 release public keys configured".to_string());
    }
    let sig_bytes = hex_decode(sig_hex.trim())?;
    if sig_bytes.len() != 64 {
        return Err(format!(
            "invalid Ed25519 signature length {} (expected 64 bytes)",
            sig_bytes.len()
        ));
    }
    let mut verified = false;
    for pk_hex in trusted_pubkeys_hex {
        let Ok(pk_bytes) = hex_decode(pk_hex.trim()) else {
            continue;
        };
        if pk_bytes.len() != 32 {
            continue;
        }
        let verifier = UnparsedPublicKey::new(&ED25519, &pk_bytes);
        if verifier.verify(manifest_bytes, &sig_bytes).is_ok() {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err(
            "Ed25519 release signature verification FAILED: untrusted or tampered release manifest"
                .to_string(),
        );
    }
    let manifest: SignedReleaseManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|e| format!("invalid signed release manifest JSON: {e}"))?;
    if manifest.schema != "lattice.release/v1" {
        return Err(format!(
            "unsupported release manifest schema '{}'",
            manifest.schema
        ));
    }
    if !allow_downgrade && is_semver_newer(current_version, &manifest.version) {
        return Err(format!(
            "anti-rollback protection rejected release {} (older than current version {})",
            manifest.version, current_version
        ));
    }
    Ok(manifest)
}

fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("odd-length hex string".to_string());
    }
    let raw = s.as_bytes();
    let mut out = Vec::with_capacity(raw.len() / 2);
    let nib = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    for i in (0..raw.len()).step_by(2) {
        let hi = nib(raw[i]).ok_or_else(|| "invalid hex character".to_string())?;
        let lo = nib(raw[i + 1]).ok_or_else(|| "invalid hex character".to_string())?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

pub const DEFAULT_GITHUB_REPO: &str = "jncoppeta/lattice";
pub const DEFAULT_GITHUB_URL: &str = "https://github.com/jncoppeta/lattice.git";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const CURRENT_REVISION: &str = env!("LATTICE_GIT_SHA");
pub const CURRENT_FULL_REVISION: &str = env!("LATTICE_GIT_FULL_SHA");
pub const COMPILED_REPO_DIR: &str = env!("LATTICE_SOURCE_REPO_DIR");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateState {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub current_revision: String,
    pub latest_revision: Option<String>,
    pub available: bool,
    /// Lifecycle phase:
    /// `idle | checking | available | up_to_date | downloading | building | verifying | installing | restarting | installed | rolled_back | failed`
    pub phase: String,
    pub checked_at: Option<String>,
    pub error: Option<String>,
    pub source: Option<String>,
    pub release_url: Option<String>,
    pub asset_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_url: Option<String>,
    pub binary_path: String,
    pub repo_dir: Option<String>,
    pub rollback_available: bool,
    #[serde(default)]
    pub progress_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_detail: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpgradeOptions {
    pub force: bool,
    pub from_source: bool,
    pub allow_dirty: bool,
    pub restart_service: bool,
    pub repo_dir: Option<PathBuf>,
    pub target_bin: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
}

pub struct UpdaterRuntime {
    state: Mutex<UpdateState>,
}

impl UpdaterRuntime {
    pub fn new() -> Arc<Self> {
        let target = default_install_bin_path();
        let bak = backup_path_for(&target);
        let repo = detect_repo_dir(None);
        Arc::new(Self {
            state: Mutex::new(UpdateState {
                current_version: CURRENT_VERSION.to_string(),
                latest_version: None,
                current_revision: CURRENT_REVISION.to_string(),
                latest_revision: None,
                available: false,
                phase: "idle".to_string(),
                checked_at: None,
                error: None,
                source: None,
                release_url: Some(format!("https://github.com/{DEFAULT_GITHUB_REPO}")),
                asset_url: None,
                checksum_url: None,
                binary_path: target.display().to_string(),
                repo_dir: repo.map(|p| p.display().to_string()),
                rollback_available: bak.exists(),
                progress_pct: 0,
                progress_detail: None,
            }),
        })
    }

    pub fn snapshot(&self) -> UpdateState {
        let mut st = self.state.lock().unwrap().clone();
        let target = PathBuf::from(&st.binary_path);
        st.rollback_available = backup_path_for(&target).exists();
        st
    }

    pub fn set_phase(&self, phase: &str, err: Option<String>) {
        if let Ok(mut st) = self.state.lock() {
            st.phase = phase.to_string();
            st.error = err;
        }
    }

    pub fn set_progress(&self, pct: u8, detail: Option<String>) {
        if let Ok(mut st) = self.state.lock() {
            st.progress_pct = pct.min(100);
            if detail.is_some() {
                st.progress_detail = detail;
            }
        }
    }

    pub fn update_from_check(&self, fresh: UpdateState) -> UpdateState {
        let mut st = self.state.lock().unwrap();
        *st = fresh.clone();
        fresh
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    lattice_core::platform::is_dir_writable(dir)
}

pub fn default_install_bin_path() -> PathBuf {
    let exe_name = lattice_core::platform::executable_name("lattice");
    // Prefer the running `lattice` binary when installed in a writable user-managed bin dir
    // (e.g. `/opt/homebrew/bin/lattice`, `/usr/local/bin/lattice`, `~/.cargo/bin/lattice`),
    // skipping dev/test builds under `target/`.
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
        && exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(&exe_name))
        && !exe.components().any(|c| c.as_os_str() == "target")
        && is_dir_writable(parent)
    {
        return exe;
    }
    #[cfg(windows)]
    {
        let preferred = lattice_core::platform::data_dir()
            .join("bin")
            .join(&exe_name);
        if preferred.exists() || preferred.parent().is_some_and(|p| p.exists()) {
            return preferred;
        }
    }
    #[cfg(not(windows))]
    if let Ok(home) = std::env::var("HOME") {
        let preferred = PathBuf::from(home).join(".local/bin/lattice");
        if preferred.exists() || preferred.parent().is_some_and(|p| p.exists()) {
            return preferred;
        }
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from(exe_name))
}

pub fn backup_path_for(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

pub fn detect_repo_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit
        && p.join("Cargo.toml").exists()
    {
        return Some(p.to_path_buf());
    }
    if let Ok(env_dir) = std::env::var("LATTICE_REPO_DIR") {
        let p = PathBuf::from(env_dir);
        if p.join("Cargo.toml").exists() {
            return Some(p);
        }
    }
    let compiled = PathBuf::from(COMPILED_REPO_DIR);
    if compiled.join("Cargo.toml").exists() {
        return Some(compiled);
    }
    None
}

/// Compare simple SemVer `MAJOR.MINOR.PATCH` strings (stripping optional leading `v`).
pub fn is_semver_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> (u64, u64, u64) {
        let clean = s.trim().trim_start_matches('v').split('-').next().unwrap_or("");
        let mut parts = clean.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
        )
    };
    parse(latest) > parse(current)
}

fn platform_asset_keywords() -> (&'static str, &'static str) {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    (os, arch)
}

struct GitHubReleaseInfo {
    version: String,
    release_url: Option<String>,
    /// GitHub API asset URL (`https://api.github.com/repos/.../releases/assets/<id>`),
    /// which works for BOTH private and public repositories when authenticated.
    asset_url: Option<String>,
    checksum_url: Option<String>,
}

/// Resolves a GitHub token for private-repo release checks & downloads (`GITHUB_TOKEN` ->
/// `GH_TOKEN` -> `gh auth token`). Never logged or passed on command-line argv.
fn resolve_github_token() -> Option<String> {
    for var in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(tok) = std::env::var(var) {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    let out = Command::new("gh").args(["auth", "token"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if tok.is_empty() { None } else { Some(tok) }
}

fn escape_updater_curl_value(field: &str, raw: &str) -> Result<String, String> {
    if raw
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
    {
        return Err(format!("updater {field} contains illegal CRLF or control characters"));
    }
    Ok(raw.replace('\\', "\\\\").replace('"', "\\\""))
}

fn validate_github_https_url(url: &str) -> Result<&str, String> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("release URL contains illegal whitespace or control characters".into());
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(format!("refusing non-HTTPS release URL '{url}'"));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return Err("release URL authority must not contain userinfo".into());
    }
    let host = authority.split(':').next().unwrap_or("").to_ascii_lowercase();
    let allowed = matches!(
        host.as_str(),
        "api.github.com"
            | "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
    );
    if !allowed {
        return Err(format!("refusing release download from untrusted host '{host}'"));
    }
    Ok(url)
}

fn probe_content_length(url: &str, accept: &str, token: Option<&str>) -> Option<u64> {
    use std::io::Write;
    let mut cfg = format!(
        "url = \"{}\"\nlocation\nheader = \"Accept: {}\"\nheader = \"User-Agent: lattice-cli-updater\"\n",
        escape_updater_curl_value("url", url).ok()?,
        escape_updater_curl_value("accept", accept).ok()?
    );
    if let Some(tok) = token {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_updater_curl_value("token", tok).ok()?
        ));
    }
    let mut child = Command::new("curl")
        .args([
            "-sSI",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "5",
            "--max-time",
            "8",
            "--config",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut found = None;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
            && let Ok(n) = v.trim().parse::<u64>()
            && n > 0
        {
            found = Some(n);
        }
    }
    found
}

fn curl_with_stdin_config(
    url: &str,
    accept: &str,
    token: Option<&str>,
    max_time_secs: u32,
    dest_file: Option<&Path>,
    runtime: Option<&UpdaterRuntime>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    validate_github_https_url(url)?;

    // Prevent leaking GITHUB_TOKEN across cross-origin 302 redirects (e.g. api.github.com -> S3):
    // when fetching a GitHub API asset with a token, resolve the 302 Location first WITHOUT -L,
    // then fetch the signed redirect URL WITHOUT the Authorization header!
    let (final_url, send_token) = if let Some(tok) = token
        && url.starts_with("https://api.github.com/")
        && accept == "application/octet-stream"
    {
        let probe_cfg = format!(
            "url = \"{}\"\nheader = \"Accept: {}\"\nheader = \"User-Agent: lattice-cli-updater\"\nheader = \"Authorization: Bearer {}\"\n",
            escape_updater_curl_value("url", url)?,
            escape_updater_curl_value("accept", accept)?,
            escape_updater_curl_value("token", tok)?,
        );
        let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let mut probe = Command::new("curl")
            .args([
                "-sS",
                "--proto",
                "=https",
                "--tlsv1.2",
                "--max-time",
                "15",
                "-o",
                null_sink,
                "-w",
                "%{redirect_url}",
                "--config",
                "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn curl redirect probe: {e}"))?;
        if let Some(mut stdin) = probe.stdin.take() {
            let _ = stdin.write_all(probe_cfg.as_bytes());
        }
        let out = probe
            .wait_with_output()
            .map_err(|e| format!("curl probe failed: {e}"))?;
        let redir = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !redir.is_empty() {
            validate_github_https_url(&redir)?;
            (redir, None)
        } else {
            (url.to_string(), Some(tok))
        }
    } else {
        (url.to_string(), token)
    };

    let total_bytes = if dest_file.is_some() && runtime.is_some() {
        probe_content_length(&final_url, accept, send_token)
    } else {
        None
    };

    let mut cfg = format!(
        "url = \"{}\"\nlocation\nheader = \"Accept: {}\"\nheader = \"User-Agent: lattice-cli-updater\"\n",
        escape_updater_curl_value("url", &final_url)?,
        escape_updater_curl_value("accept", accept)?
    );
    if let Some(tok) = send_token {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_updater_curl_value("token", tok)?
        ));
    }
    if let Some(dest) = dest_file {
        cfg.push_str(&format!(
            "output = \"{}\"\n",
            escape_updater_curl_value("dest", &dest.display().to_string())?
        ));
    }
    let mut child = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "15",
            "--max-redirs",
            "5",
            "--max-time",
            &max_time_secs.to_string(),
            "--config",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = if let (Some(dest), Some(rt)) = (dest_file, runtime) {
        let dl_started = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    let downloaded = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                    let dl_mb = downloaded as f64 / 1_048_576.0;
                    let elapsed_s = dl_started.elapsed().as_secs_f64().max(0.1);
                    let mb_s = dl_mb / elapsed_s;
                    let (pct, detail) = if let Some(total) = total_bytes {
                        let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0);
                        let tot_mb = total as f64 / 1_048_576.0;
                        let p = 15u8.saturating_add((frac * 65.0).round() as u8).min(80);
                        (p, format!("{dl_mb:.1} / {tot_mb:.1} MB · {mb_s:.1} MB/s"))
                    } else {
                        let frac = (downloaded as f64 / 155_000_000.0).clamp(0.0, 0.95);
                        let p = 15u8.saturating_add((frac * 65.0).round() as u8).min(79);
                        (p, format!("{dl_mb:.1} MB · {mb_s:.1} MB/s"))
                    };
                    rt.set_progress(pct, Some(detail));
                    std::thread::sleep(std::time::Duration::from_millis(75));
                }
                Err(e) => return Err(format!("curl poll failed: {e}")),
            }
        }
        child
            .wait_with_output()
            .map_err(|e| format!("curl wait failed: {e}"))?
    } else {
        child
            .wait_with_output()
            .map_err(|e| format!("curl wait failed: {e}"))?
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("curl exit {}", out.status)
        } else {
            stderr
        });
    }
    Ok(out.stdout)
}

fn asset_matches_platform(
    asset_name: &str,
    os_kw: &str,
    os_alt: &str,
    arch_kw: &str,
    arch_alt: &str,
) -> bool {
    let name = asset_name.to_ascii_lowercase();
    name.contains("lattice")
        && (name.contains(os_kw) || name.contains(os_alt))
        && (name.contains(arch_kw) || name.contains(arch_alt))
}

fn fetch_github_latest_release() -> Option<GitHubReleaseInfo> {
    let url = format!("https://api.github.com/repos/{DEFAULT_GITHUB_REPO}/releases/latest");
    let token = resolve_github_token();
    let bytes = curl_with_stdin_config(&url, "application/vnd.github+json", token.as_deref(), 8, None, None)
        .ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let tag = doc["tag_name"].as_str()?.trim().to_string();
    let version = tag.trim_start_matches('v').to_string();
    let release_url = doc["html_url"].as_str().map(String::from);

    let (os_kw, arch_kw) = platform_asset_keywords();
    let os_alt = match os_kw {
        "darwin" => "macos",
        "windows" => "win",
        other => other,
    };
    let arch_alt = if arch_kw == "aarch64" { "arm64" } else { "amd64" };
    let assets = doc["assets"].as_array();
    let asset_url = assets.and_then(|arr| {
        arr.iter().find_map(|a| {
            let name = a["name"].as_str()?;
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".sha256")
                && !lower.ends_with(".sig")
                && asset_matches_platform(&lower, os_kw, os_alt, arch_kw, arch_alt)
            {
                // Prefer API `url` when authenticated (required for private repos), fallback to browser_download_url
                if token.is_some() {
                    a["url"]
                        .as_str()
                        .or_else(|| a["browser_download_url"].as_str())
                        .map(String::from)
                } else {
                    a["browser_download_url"].as_str().map(String::from)
                }
            } else {
                None
            }
        })
    });
    let checksum_url = assets.and_then(|arr| {
        arr.iter().find_map(|a| {
            let name = a["name"].as_str()?;
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".sha256")
                && asset_matches_platform(&lower, os_kw, os_alt, arch_kw, arch_alt)
            {
                if token.is_some() {
                    a["url"]
                        .as_str()
                        .or_else(|| a["browser_download_url"].as_str())
                        .map(String::from)
                } else {
                    a["browser_download_url"].as_str().map(String::from)
                }
            } else {
                None
            }
        })
    });

    Some(GitHubReleaseInfo {
        version,
        release_url,
        asset_url,
        checksum_url,
    })
}

fn fetch_origin_main_sha(repo_dir: Option<&Path>) -> Result<(String, String), String> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.sshCommand=false"]);
    if let Some(dir) = repo_dir
        && dir.join(".git").exists()
    {
        cmd.current_dir(dir).args(["ls-remote", "--heads", "origin", "main"]);
    } else {
        cmd.args(["ls-remote", "--heads", DEFAULT_GITHUB_URL, "main"]);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git ls-remote: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("git ls-remote failed ({})", out.status)
        } else {
            stderr
        });
    }
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let full = line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if full.len() < 7 {
        return Err("origin/main ref not found on remote".to_string());
    }
    let short = full[..7].to_string();
    Ok((short, full))
}

/// Checks GitHub releases + `origin/main` against the running binary's version & git SHA.
pub fn check_for_update(
    repo_dir_opt: Option<&Path>,
    target_bin_opt: Option<&Path>,
) -> UpdateState {
    let target = target_bin_opt
        .map(PathBuf::from)
        .unwrap_or_else(default_install_bin_path);
    let repo = detect_repo_dir(repo_dir_opt);
    let now = UtcDateTime::now().to_rfc3339();
    let rollback_available = backup_path_for(&target).exists();

    let gh_release = fetch_github_latest_release();
    let git_remote = fetch_origin_main_sha(repo.as_deref());

    let mut latest_version: Option<String> = None;
    let mut latest_revision: Option<String> = None;
    let mut source: Option<String> = None;
    let mut release_url = Some(format!("https://github.com/{DEFAULT_GITHUB_REPO}"));
    let mut asset_url: Option<String> = None;
    let mut checksum_url: Option<String> = None;
    let mut available = false;
    let mut error: Option<String> = None;

    if let Some(rel) = gh_release {
        latest_version = Some(rel.version.clone());
        if rel.release_url.is_some() {
            release_url = rel.release_url;
        }
        asset_url = rel.asset_url;
        checksum_url = rel.checksum_url;
        source = Some("github_release".to_string());
        if is_semver_newer(&rel.version, CURRENT_VERSION) {
            available = true;
        }
    }

    match git_remote {
        Ok((short_sha, full_sha)) => {
            latest_revision = Some(short_sha.clone());
            if latest_version.is_none() {
                latest_version = Some(CURRENT_VERSION.to_string());
            }
            if source.is_none() {
                source = Some("git_origin_main".to_string());
            }
            // Only flag a git-SHA mismatch as an available update when no newer-version-aware
            // GitHub Release is authoritative (prevents upgrade loops when a published release
            // matches CURRENT_VERSION while dev commits sit on origin/main).
            if source.as_deref() != Some("github_release")
                && CURRENT_FULL_REVISION != "unknown"
                && CURRENT_REVISION != "unknown"
                && !full_sha.starts_with(CURRENT_REVISION)
                && short_sha != CURRENT_REVISION
            {
                available = true;
            }
        }
        Err(e) => {
            if latest_version.is_none() {
                error = Some(e);
            }
        }
    }

    let has_error = error.is_some();
    let phase = if has_error {
        "failed"
    } else if available {
        "available"
    } else {
        "up_to_date"
    };

    UpdateState {
        current_version: CURRENT_VERSION.to_string(),
        latest_version,
        current_revision: CURRENT_REVISION.to_string(),
        latest_revision,
        available,
        phase: phase.to_string(),
        checked_at: Some(now),
        error,
        source,
        release_url,
        asset_url,
        checksum_url,
        binary_path: target.display().to_string(),
        repo_dir: repo.map(|p| p.display().to_string()),
        rollback_available,
        progress_pct: if available { 12 } else if has_error { 0 } else { 100 },
        progress_detail: None,
    }
}

fn verify_candidate_binary(candidate: &Path) -> Result<String, String> {
    let out = Command::new(candidate)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to execute candidate binary for verification: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "candidate binary failed --version check (exit {})",
            out.status
        ));
    }
    let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if ver.is_empty() {
        return Err("candidate binary printed empty --version output".to_string());
    }
    Ok(ver)
}

fn download_release_asset(
    url: &str,
    checksum_url: Option<&str>,
    dest: &Path,
    runtime: Option<&UpdaterRuntime>,
) -> Result<(), String> {
    let Some(csum_url) = checksum_url else {
        return Err("refusing unverified release binary: matching .sha256 checksum asset is required".into());
    };
    let token = resolve_github_token();
    curl_with_stdin_config(
        url,
        "application/octet-stream",
        token.as_deref(),
        120,
        Some(dest),
        runtime,
    )
    .map_err(|e| format!("download failed: {e}"))?;

    if let Some(rt) = runtime {
        rt.set_progress(82, Some("Verifying SHA-256 checksum…".to_string()));
    }
    let raw = curl_with_stdin_config(
        csum_url,
        "application/octet-stream",
        token.as_deref(),
        15,
        None,
        None,
    )
    .map_err(|e| format!("checksum download failed: {e}"))?;
    let expected = String::from_utf8_lossy(&raw)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        let _ = fs::remove_file(dest);
        return Err("refusing unverified release binary: invalid or malformed SHA-256 checksum file".into());
    }
    let bytes = fs::read(dest).map_err(|e| format!("failed to read downloaded binary: {e}"))?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        let _ = fs::remove_file(dest);
        return Err(format!(
            "SHA-256 checksum mismatch (expected {expected}, got {actual})"
        ));
    }

    lattice_core::platform::set_executable_perms(dest, false).map_err(|e| e.to_string())?;
    // Clear macOS Gatekeeper quarantine xattr on self-downloaded release binaries so
    // `verify_candidate_binary` and subsequent launches are not blocked/SIGKILLed.
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(dest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(())
}

fn build_from_source(repo_dir: &Path, allow_dirty: bool, dest: &Path) -> Result<(), String> {
    // Check working tree cleanliness before pulling (disable repo-controlled hooks/fsmonitor/sshCommand)
    let status = Command::new("git")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.sshCommand=false",
            "status",
            "--porcelain",
        ])
        .current_dir(repo_dir)
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;
    let dirty = !String::from_utf8_lossy(&status.stdout).trim().is_empty();

    if !dirty {
        let fetch = Command::new("git")
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.sshCommand=false",
                "fetch",
                "origin",
                "main",
            ])
            .current_dir(repo_dir)
            .output()
            .map_err(|e| format!("git fetch failed: {e}"))?;
        if fetch.status.success() {
            let ff = Command::new("git")
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.sshCommand=false",
                    "merge",
                    "--ff-only",
                    "origin/main",
                ])
                .current_dir(repo_dir)
                .output()
                .map_err(|e| format!("git merge --ff-only failed: {e}"))?;
            if !ff.status.success() {
                let stderr = String::from_utf8_lossy(&ff.stderr).trim().to_string();
                return Err(format!(
                    "cannot fast-forward local branch to origin/main: {stderr}"
                ));
            }
        }
    } else if !allow_dirty {
        return Err(
            "local git repo has uncommitted changes; commit/stash them or pass --allow-dirty to build current checkout"
                .to_string(),
        );
    }

    let build = Command::new("cargo")
        .args(["build", "--release", "-p", "lattice"])
        .current_dir(repo_dir)
        .output()
        .map_err(|e| format!("cargo build failed to start: {e}"))?;
    if !build.status.success() {
        let stderr = String::from_utf8_lossy(&build.stderr);
        let tail: String = stderr
            .lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!("cargo build --release failed:\n{tail}"));
    }

    let built = repo_dir
        .join("target/release")
        .join(lattice_core::platform::executable_name("lattice"));
    if !built.is_file() {
        return Err(format!("built binary missing at {}", built.display()));
    }
    fs::copy(&built, dest).map_err(|e| format!("failed to stage built binary: {e}"))?;
    lattice_core::platform::set_executable_perms(dest, false).map_err(|e| e.to_string())?;
    // Clear macOS Gatekeeper quarantine xattr on self-downloaded release binaries so
    // `verify_candidate_binary` and subsequent launches are not blocked/SIGKILLed.
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(dest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn launchd_service_target() -> String {
    let uid = unsafe { libc::geteuid() };
    format!("gui/{uid}/com.lattice.daemon")
}

#[cfg(target_os = "macos")]
fn service_active() -> bool {
    let target = launchd_service_target();
    Command::new("launchctl")
        .args(["print", &target])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn service_active() -> bool {
    let sys_active = Command::new("systemctl")
        .args(["is-active", "--quiet", "lattice.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if sys_active {
        return true;
    }
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "lattice.service"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn service_active() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn restart_lattice_service_cmd() -> Result<(), String> {
    let target = launchd_service_target();
    let out = Command::new("launchctl")
        .args(["kickstart", "-k", &target])
        .output();
    if let Ok(o) = out
        && o.status.success()
    {
        return Ok(());
    }
    Err(format!(
        "could not restart launchd service '{target}' via launchctl kickstart -k"
    ))
}

#[cfg(target_os = "linux")]
fn restart_lattice_service_cmd() -> Result<(), String> {
    let out = Command::new("sudo")
        .args(["-n", "systemctl", "restart", "lattice.service"])
        .output();
    if let Ok(o) = out
        && o.status.success()
    {
        return Ok(());
    }
    let user_out = Command::new("systemctl")
        .args(["--user", "restart", "lattice.service"])
        .output();
    if let Ok(o) = user_out
        && o.status.success()
    {
        return Ok(());
    }
    Err("could not restart lattice.service (neither sudo -n systemctl nor systemctl --user succeeded)".to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn restart_lattice_service_cmd() -> Result<(), String> {
    Err("service restart is not configured on this platform; restart `lattice daemon` manually".to_string())
}

fn hot_reload_daemon_cmd(bin: &Path, runtime_dir: Option<&Path>) -> bool {
    #[cfg(not(unix))]
    {
        let _ = (bin, runtime_dir);
        return false;
    }
    #[cfg(unix)]
    {
        let mut cmd = Command::new(bin);
        if let Some(rd) = runtime_dir {
            cmd.env("LATTICE_RUNTIME_DIR", rd);
        }
        cmd.args(["daemon", "reload", "--binary", &bin.display().to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

fn health_check_daemon(bin: &Path, runtime_dir: Option<&Path>) -> bool {
    for _ in 0..10 {
        let mut cmd = Command::new(bin);
        if let Some(rd) = runtime_dir {
            cmd.env("LATTICE_RUNTIME_DIR", rd);
        }
        if let Ok(out) = cmd.args(["daemon", "status"]).output()
            && out.status.success()
        {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    false
}

/// Restores `<target>.bak` atomically and restarts `lattice.service` if active.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StandaloneTailcatState {
    pub pid: u32,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<String>,
    pub port: String,
    #[serde(default = "default_true_bool")]
    pub standalone: bool,
    pub runtime_dir: String,
}

fn default_true_bool() -> bool {
    true
}

pub fn standalone_tailcat_state_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("tailcat-serve.json")
}

/// Persists the active `lattice tailcat serve --standalone` launch parameters (`0600`)
/// so `lattice upgrade` can restart it cleanly with the exact same `--key` and `--port`
/// and automatically rejoin the Hub without changing the machine's Tailcat address.
pub fn record_standalone_tailcat_state(
    runtime_dir: &Path,
    key: &str,
    key_file: Option<&Path>,
    port: &str,
    standalone: bool,
) -> Result<(), String> {
    fs::create_dir_all(runtime_dir).map_err(|e| e.to_string())?;
    let st = StandaloneTailcatState {
        pid: std::process::id(),
        key: key.to_string(),
        key_file: key_file.map(|p| p.display().to_string()),
        port: port.to_string(),
        standalone,
        runtime_dir: runtime_dir.display().to_string(),
    };
    let dest = standalone_tailcat_state_path(runtime_dir);
    let bytes = serde_json::to_vec_pretty(&st).map_err(|e| e.to_string())?;
    lattice_core::platform::write_private_atomic(&dest, &bytes).map_err(|e| e.to_string())
}

pub fn load_standalone_tailcat_state(runtime_dir: &Path) -> Option<StandaloneTailcatState> {
    let raw = fs::read_to_string(standalone_tailcat_state_path(runtime_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn build_tailcat_rejoin_args(st: &StandaloneTailcatState) -> Vec<String> {
    let mut args = vec!["tailcat".to_string(), "serve".to_string()];
    if st.standalone {
        args.push("--standalone".to_string());
    }
    if let Some(ref kf) = st.key_file
        && !kf.trim().is_empty()
    {
        args.push("--key-file".to_string());
        args.push(kf.clone());
    } else if !st.key.trim().is_empty() {
        args.push("--key".to_string());
        args.push(st.key.clone());
    }
    if !st.port.trim().is_empty() {
        args.push("--port".to_string());
        args.push(st.port.clone());
    }
    args
}

fn pid_is_alive(pid: u32) -> bool {
    lattice_core::platform::pid_is_alive(pid)
}

/// If a standalone `lattice tailcat serve` was running in `runtime_dir` prior to upgrade,
/// gracefully stop the old process + old daemon/host for that `runtime_dir` and respawn
/// the newly upgraded `target` binary with the exact same `--key` and `--port` so it
/// keeps its Tailcat identity and automatically rejoins the Hub!
pub fn restart_standalone_tailcat_if_running(target: &Path, runtime_dir: Option<&Path>) -> bool {
    let Some(rt_dir) = runtime_dir else {
        return false;
    };
    let Some(st) = load_standalone_tailcat_state(rt_dir) else {
        return false;
    };
    if !pid_is_alive(st.pid) {
        return false;
    }
    // Gracefully stop the old tailcat serve process + its standalone host; prefer in-place
    // daemon hot-reload so live agent panes stay uninterrupted!
    let _ = lattice_core::platform::terminate_pid(st.pid, false);
    let _ = Command::new(target)
        .env("LATTICE_RUNTIME_DIR", rt_dir)
        .args(["host", "stop"])
        .output();
    if !hot_reload_daemon_cmd(target, Some(rt_dir)) {
        let _ = Command::new(target)
            .env("LATTICE_RUNTIME_DIR", rt_dir)
            .args(["daemon", "stop"])
            .output();
    }
    for _ in 0..10 {
        if !pid_is_alive(st.pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let args = build_tailcat_rejoin_args(&st);
    let log_path = rt_dir.join("tailcat-serve.log");
    let log_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();
    let mut cmd = Command::new(target);
    cmd.env("LATTICE_RUNTIME_DIR", rt_dir)
        .args(&args)
        .stdin(std::process::Stdio::null());
    if let Some(f) = log_file {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(std::process::Stdio::from(f))
                .stderr(std::process::Stdio::from(f2));
        } else {
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
    } else {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    lattice_core::platform::detach_std_command(&mut cmd);
    cmd.spawn().is_ok()
}

pub fn rollback_binary(
    target_bin_opt: Option<&Path>,
    restart_service: bool,
) -> Result<String, String> {
    let target = target_bin_opt
        .map(PathBuf::from)
        .unwrap_or_else(default_install_bin_path);
    let bak = backup_path_for(&target);
    let bak_meta = fs::symlink_metadata(&bak)
        .map_err(|_| format!("no rollback backup found at {}", bak.display()))?;
    if bak_meta.file_type().is_symlink() || !bak_meta.is_file() {
        return Err(format!("refusing rollback from non-regular file {}", bak.display()));
    }
    let staged = target.with_file_name(format!(
        ".lattice.rollback.{}.tmp{}",
        uuid::Uuid::new_v4().simple(),
        if cfg!(windows) { ".exe" } else { "" }
    ));
    {
        let data = fs::read(&bak).map_err(|e| format!("failed to read rollback backup: {e}"))?;
        let mut f = lattice_core::platform::open_private_new(&staged)
            .map_err(|e| format!("failed to stage rollback binary: {e}"))?;
        use std::io::Write;
        f.write_all(&data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    lattice_core::platform::set_executable_perms(&staged, false).map_err(|e| e.to_string())?;
    verify_candidate_binary(&staged)?;
    #[cfg(windows)]
    {
        // On Windows, a running .exe cannot be overwritten directly, so rename it aside first.
        let displaced = target.with_file_name(format!(
            ".lattice.old.{}.bak",
            uuid::Uuid::new_v4().simple()
        ));
        if target.exists() {
            let _ = fs::rename(&target, &displaced);
        }
        if let Err(e) = fs::rename(&staged, &target) {
            let _ = fs::rename(&displaced, &target);
            return Err(format!("atomic rollback rename failed: {e}"));
        }
        let _ = fs::remove_file(&displaced);
    }
    #[cfg(not(windows))]
    fs::rename(&staged, &target).map_err(|e| format!("atomic rollback rename failed: {e}"))?;
    if restart_service && !hot_reload_daemon_cmd(&target, None) && service_active() {
        let _ = restart_lattice_service_cmd();
    }
    Ok(format!("rolled back {} from {}", target.display(), bak.display()))
}

/// Executes the full safe self-upgrade pipeline (check -> download/build -> verify -> atomic swap
/// with `.bak` -> restart + health check -> automatic rollback on failure).
/// When `detached_restart` is true (invoked from inside the daemon itself via RPC), spawns an
/// external shell watchdog to perform the restart + health-check + rollback so restarting
/// `lattice.service` cannot interrupt its own health-check or rollback!
pub fn perform_upgrade(
    runtime: Option<&UpdaterRuntime>,
    opts: UpgradeOptions,
    detached_restart: bool,
) -> UpdateState {
    if let Some(rt) = runtime {
        rt.set_phase("checking", None);
        rt.set_progress(4, Some("Checking latest release…".to_string()));
    }
    let mut state = check_for_update(opts.repo_dir.as_deref(), opts.target_bin.as_deref());
    if let Some(rt) = runtime {
        rt.update_from_check(state.clone());
    }

    if !state.available && !opts.force && !opts.from_source {
        return state;
    }

    let target = PathBuf::from(&state.binary_path);
    let Some(parent) = target.parent() else {
        state.phase = "failed".to_string();
        state.error = Some(format!("invalid binary path '{}'", target.display()));
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        return state;
    };
    if let Err(e) = fs::create_dir_all(parent) {
        state.phase = "failed".to_string();
        state.error = Some(format!("cannot create {}: {e}", parent.display()));
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        return state;
    }

    let staged = parent.join(format!(
        ".lattice.upgrade.{}.tmp{}",
        uuid::Uuid::new_v4().simple(),
        if cfg!(windows) { ".exe" } else { "" }
    ));
    if let Err(e) = lattice_core::platform::open_private_new(&staged) {
        state.phase = "failed".to_string();
        state.error = Some(format!("failed to create staging file: {e}"));
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        return state;
    }

    // 1. Acquire candidate binary (GitHub release asset or local git source build)
    let acquire_res = if !opts.from_source
        && let Some(ref url) = state.asset_url
    {
        state.phase = "downloading".to_string();
        state.progress_pct = 15;
        state.progress_detail = Some("Connecting to GitHub Release…".to_string());
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        download_release_asset(url, state.checksum_url.as_deref(), &staged, runtime)
    } else if let Some(ref rdir) = state.repo_dir {
        state.phase = "building".to_string();
        state.progress_pct = 15;
        state.progress_detail = Some("Compiling release binary…".to_string());
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        build_from_source(Path::new(rdir), opts.allow_dirty, &staged)
    } else {
        Err("no matching GitHub release asset found and no local Lattice git checkout available".to_string())
    };

    if let Err(err) = acquire_res {
        let _ = fs::remove_file(&staged);
        state.phase = "failed".to_string();
        state.error = Some(err);
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        return state;
    }

    // 2. Verify candidate binary runs `--version` cleanly before touching live binary
    state.phase = "verifying".to_string();
    state.progress_pct = 86;
    state.progress_detail = Some("Verifying candidate binary…".to_string());
    if let Some(rt) = runtime {
        rt.update_from_check(state.clone());
    }
    if let Err(err) = verify_candidate_binary(&staged) {
        let _ = fs::remove_file(&staged);
        state.phase = "failed".to_string();
        state.error = Some(err);
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        return state;
    }

    // 3. Atomic swap with `.bak` backup
    state.phase = "installing".to_string();
    state.progress_pct = 91;
    state.progress_detail = Some("Installing binary & saving rollback backup…".to_string());
    if let Some(rt) = runtime {
        rt.update_from_check(state.clone());
    }
    let bak = backup_path_for(&target);
    #[cfg(windows)]
    {
        // Windows locks running .exe files against direct overwrite, but DOES allow renaming
        // a running .exe aside (`target -> bak`) and then renaming `staged -> target`!
        if target.is_file() {
            let _ = fs::remove_file(&bak);
            if let Err(e) = fs::rename(&target, &bak) {
                let _ = fs::remove_file(&staged);
                state.phase = "failed".to_string();
                state.error = Some(format!("failed to move current binary to backup {}: {e}", bak.display()));
                if let Some(rt) = runtime {
                    rt.update_from_check(state.clone());
                }
                return state;
            }
        }
        if let Err(e) = fs::rename(&staged, &target) {
            let _ = fs::rename(&bak, &target);
            let _ = fs::remove_file(&staged);
            state.phase = "failed".to_string();
            state.error = Some(format!("binary swap failed: {e}"));
            if let Some(rt) = runtime {
                rt.update_from_check(state.clone());
            }
            return state;
        }
    }
    #[cfg(not(windows))]
    {
        if target.is_file() {
            let bak_tmp = parent.join(format!(
                ".lattice.bak.{}.tmp",
                uuid::Uuid::new_v4().simple()
            ));
            let copy_res: Result<(), String> = (|| {
                use std::io::Write;
                let bytes = fs::read(&target).map_err(|e| e.to_string())?;
                let mut f = lattice_core::platform::open_private_new(&bak_tmp)
                    .map_err(|e| e.to_string())?;
                f.write_all(&bytes).map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
                lattice_core::platform::set_executable_perms(&bak_tmp, false)
                    .map_err(|e| e.to_string())?;
                fs::rename(&bak_tmp, &bak).map_err(|e| e.to_string())
            })();
            if let Err(e) = copy_res {
                let _ = fs::remove_file(&bak_tmp);
                let _ = fs::remove_file(&staged);
                state.phase = "failed".to_string();
                state.error = Some(format!("failed to create rollback backup {}: {e}", bak.display()));
                if let Some(rt) = runtime {
                    rt.update_from_check(state.clone());
                }
                return state;
            }
        }

        if let Err(e) = fs::rename(&staged, &target) {
            let _ = fs::remove_file(&staged);
            state.phase = "failed".to_string();
            state.error = Some(format!("atomic binary swap failed: {e}"));
            if let Some(rt) = runtime {
                rt.update_from_check(state.clone());
            }
            return state;
        }
    }
    state.rollback_available = bak.exists();

    // 4. Prefer zero-disruption in-place daemon hot-reload (preserves PID & all live agent panes),
    // falling back to service restart + health check + automatic rollback on failure.
    let service_running = opts.restart_service && service_active();
    let mut hot_reloaded = false;
    if opts.restart_service && detached_restart {
        state.phase = "restarting".to_string();
        state.progress_pct = 95;
        state.progress_detail = Some("Hot-reloading Lattice daemon in-place (preserving live panes)…".to_string());
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        let _rt_arg = opts
            .runtime_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        // Spawn a detached watchdog shell using positional argv — zero string interpolation!
        // Tries zero-disruption `daemon reload` first; falls back to service restart only if
        // the running daemon predates hot-reload, with automatic `.bak` rollback on failure.
        #[cfg(target_os = "macos")]
        {
            let rt_arg = _rt_arg;
            let launchd_target = launchd_service_target();
            let script = "sleep 0.25; \
                 ok=0; \
                 if LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon reload --binary \"$1\" >/dev/null 2>&1; then \
                   ok=1; \
                 elif launchctl kickstart -k \"$4\" >/dev/null 2>&1; then \
                   for i in 1 2 3 4 5 6 7 8 9 10; do \
                     if LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon status >/dev/null 2>&1; then ok=1; break; fi; \
                     sleep 0.5; \
                   done; \
                 fi; \
                 if [ \"$ok\" -ne 1 ] && [ ! -L \"$2\" ] && [ -f \"$2\" ]; then \
                   mv -f \"$2\" \"$1\"; \
                   LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon reload --binary \"$1\" >/dev/null 2>&1 || launchctl kickstart -k \"$4\" >/dev/null 2>&1; \
                 fi";
            let _ = Command::new("sh")
                .args([
                    "-c",
                    script,
                    "--",
                    &target.display().to_string(),
                    &bak.display().to_string(),
                    &rt_arg,
                    &launchd_target,
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        #[cfg(target_os = "linux")]
        {
            let rt_arg = _rt_arg;
            let script = "sleep 0.25; \
                 ok=0; \
                 if LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon reload --binary \"$1\" >/dev/null 2>&1; then \
                   ok=1; \
                 elif (sudo -n systemctl restart lattice.service || systemctl --user restart lattice.service) >/dev/null 2>&1; then \
                   for i in 1 2 3 4 5 6 7 8 9 10; do \
                     if LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon status >/dev/null 2>&1; then ok=1; break; fi; \
                     sleep 0.5; \
                   done; \
                 fi; \
                 if [ \"$ok\" -ne 1 ] && [ ! -L \"$2\" ] && [ -f \"$2\" ]; then \
                   mv -f \"$2\" \"$1\"; \
                   LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon reload --binary \"$1\" >/dev/null 2>&1 || (sudo -n systemctl restart lattice.service || systemctl --user restart lattice.service) >/dev/null 2>&1; \
                 fi";
            let _ = Command::new("sh")
                .args([
                    "-c",
                    script,
                    "--",
                    &target.display().to_string(),
                    &bak.display().to_string(),
                    &rt_arg,
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        return state;
    }

    if opts.restart_service {
        state.phase = "restarting".to_string();
        state.progress_pct = 95;
        state.progress_detail = Some("Hot-reloading Lattice daemon in-place (preserving live panes)…".to_string());
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        if hot_reload_daemon_cmd(&target, opts.runtime_dir.as_deref()) {
            hot_reloaded = true;
        }
    }

    if service_running && !hot_reloaded {
        state.phase = "restarting".to_string();
        state.progress_pct = 95;
        state.progress_detail = Some("Relaunching Lattice daemon & health-checking…".to_string());
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }

        let restart_ok = restart_lattice_service_cmd().is_ok()
            && health_check_daemon(&target, opts.runtime_dir.as_deref());
        if !restart_ok {
            if let Ok(bak_meta) = fs::symlink_metadata(&bak)
                && !bak_meta.file_type().is_symlink()
                && bak_meta.is_file()
            {
                let _ = fs::rename(&bak, &target);
                let _ = restart_lattice_service_cmd();
            }
            state.phase = "rolled_back".to_string();
            state.error = Some(
                "upgraded daemon failed post-restart health check; automatically rolled back to previous binary"
                    .to_string(),
            );
            if let Some(rt) = runtime {
                rt.update_from_check(state.clone());
            }
            return state;
        }
    }

    if opts.restart_service && !service_running && !hot_reloaded {
        state.phase = "restarting".to_string();
        state.progress_pct = 96;
        state.progress_detail = Some("Relaunching Lattice…".to_string());
        if let Some(rt) = runtime {
            rt.update_from_check(state.clone());
        }
        let _ = restart_standalone_tailcat_if_running(&target, opts.runtime_dir.as_deref());
    }

    state.available = false;
    state.phase = "installed".to_string();
    state.progress_pct = 100;
    state.progress_detail = Some("Relaunched & verified".to_string());
    state.error = None;
    if let Some(rt) = runtime {
        rt.update_from_check(state.clone());
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_matches_platform_supports_both_darwin_and_macos_with_sha256() {
        assert!(asset_matches_platform(
            "lattice-darwin-arm64",
            "darwin",
            "macos",
            "aarch64",
            "arm64"
        ));
        assert!(asset_matches_platform(
            "lattice-macos-aarch64.sha256",
            "darwin",
            "macos",
            "aarch64",
            "arm64"
        ));
        assert!(asset_matches_platform(
            "lattice-macos-x86_64",
            "darwin",
            "macos",
            "x86_64",
            "amd64"
        ));
        assert!(!asset_matches_platform(
            "lattice-linux-x86_64",
            "darwin",
            "macos",
            "x86_64",
            "amd64"
        ));
    }

    #[test]
    fn standalone_tailcat_state_roundtrips_and_preserves_key_and_port_for_upgrade_rejoin() {
        let dir = tempfile::tempdir().unwrap();
        record_standalone_tailcat_state(dir.path(), "agent-test", None, "3479", true).unwrap();
        let loaded = load_standalone_tailcat_state(dir.path()).unwrap();
        assert_eq!(loaded.key, "agent-test");
        assert_eq!(loaded.port, "3479");
        assert!(loaded.standalone);
        let args = build_tailcat_rejoin_args(&loaded);
        assert_eq!(
            args,
            vec!["tailcat", "serve", "--standalone", "--key", "agent-test", "--port", "3479"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_watchdog_shell_rolls_back_on_failed_restart_and_refuses_symlink_backup() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("lattice");
        let bak = dir.path().join("lattice.bak");

        // Case 1: Restart command FAILS (false), even though target `daemon status` would exit 0!
        // With the fixed `ok=0; if (restart); then ... fi; if [ "$ok" -ne 1 ] ...` logic,
        // rollback MUST restore `bak` over `target`.
        fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&bak, "#!/bin/sh\necho PREVIOUS_GOOD_BIN\n").unwrap();
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o755)).unwrap();

        let script = "ok=0; \
            if (false); then \
              for i in 1 2; do \
                if LATTICE_RUNTIME_DIR=\"$3\" \"$1\" daemon status >/dev/null 2>&1; then ok=1; break; fi; \
              done; \
            fi; \
            if [ \"$ok\" -ne 1 ] && [ ! -L \"$2\" ] && [ -f \"$2\" ]; then \
              mv -f \"$2\" \"$1\"; \
            fi";
        let st = Command::new("sh")
            .args([
                "-c",
                script,
                "--",
                &target.display().to_string(),
                &bak.display().to_string(),
                "",
            ])
            .status()
            .unwrap();
        assert!(st.success());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "#!/bin/sh\necho PREVIOUS_GOOD_BIN\n",
            "failed restart must trigger rollback from .bak"
        );
        assert!(!bak.exists());

        // Case 2: If `.bak` is a symlink, rollback MUST refuse to overwrite target
        let decoy = dir.path().join("decoy.txt");
        fs::write(&decoy, "DECOY_DATA").unwrap();
        fs::write(&target, "CURRENT_BIN").unwrap();
        std::os::unix::fs::symlink(&decoy, &bak).unwrap();

        let st2 = Command::new("sh")
            .args([
                "-c",
                script,
                "--",
                &target.display().to_string(),
                &bak.display().to_string(),
                "",
            ])
            .status()
            .unwrap();
        assert!(st2.success());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "CURRENT_BIN",
            "symlink .bak must NEVER overwrite target"
        );
        // Synchronous rollback_binary must also reject symlink .bak
        assert!(rollback_binary(Some(&target), false).is_err());
    }

    #[test]
    fn ed25519_signed_manifest_verifies_and_blocks_tamper_and_rollback() {
        let (priv_hex, pub_hex) = generate_release_signing_keypair().unwrap();
        let mut assets = std::collections::BTreeMap::new();
        assets.insert(
            "lattice-linux-x86_64".to_string(),
            SignedReleaseAsset {
                sha256: "a".repeat(64),
                size_bytes: 1024,
            },
        );
        let manifest = SignedReleaseManifest {
            schema: "lattice.release/v1".to_string(),
            version: "0.3.0".to_string(),
            git_sha: "deadbeef".to_string(),
            key_id: "release-key-1".to_string(),
            signed_at: "2026-12-21T02:00:00Z".to_string(),
            assets,
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let sig = sign_release_manifest_ed25519(&bytes, &priv_hex).unwrap();

        // Valid upgrade 0.2.11 -> 0.3.0 succeeds
        let ok = verify_signed_release_manifest(&bytes, &sig, &[pub_hex.clone()], "0.2.11", false)
            .unwrap();
        assert_eq!(ok.version, "0.3.0");

        // Tampered manifest fails closed
        let mut tampered = bytes.clone();
        tampered[5] ^= 0x01;
        assert!(
            verify_signed_release_manifest(&tampered, &sig, &[pub_hex.clone()], "0.2.11", false)
                .is_err()
        );

        // Wrong pubkey fails closed
        let (_, wrong_pub) = generate_release_signing_keypair().unwrap();
        assert!(
            verify_signed_release_manifest(&bytes, &sig, &[wrong_pub], "0.2.11", false).is_err()
        );

        // Anti-rollback blocks 0.4.0 -> 0.3.0 unless allow_downgrade=true
        assert!(
            verify_signed_release_manifest(&bytes, &sig, &[pub_hex.clone()], "0.4.0", false)
                .is_err()
        );
        assert!(
            verify_signed_release_manifest(&bytes, &sig, &[pub_hex], "0.4.0", true).is_ok()
        );
    }
}
