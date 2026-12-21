//! Tamper-Evident Hash-Chained Local Security Audit Log (`audit.jsonl`, `0600`) — ADR-0024.
//!
//! Every entry chains its SHA-256 hash to the previous entry (`prev_sha256` -> `entry_sha256`)
//! so deletions, edits, or reordering are detected by `lattice audit verify`.
//! All fields pass through secret redaction prior to persistence so tokens, PEM keys,
//! and `tc...` preshared keys are never written to disk.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lattice_core::sha256_hex;
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};

const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
static AUDIT_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum AuditSeverity {
    Info,
    Warn,
    Critical,
}

impl AuditSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Critical => "CRITICAL",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditEntry {
    pub seq: u64,
    pub ts_utc: String,
    pub severity: AuditSeverity,
    pub event: String,
    pub actor_role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_peer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_cert_fp: Option<String>,
    pub target: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub prev_sha256: String,
    pub entry_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditVerifyReport {
    pub ok: bool,
    pub path: String,
    pub total_entries: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken_at_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn default_audit_log_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("LATTICE_AUDIT_LOG_PATH")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    lattice_core::platform::state_dir()
        .join("lattice")
        .join("audit.jsonl")
}

/// Scrubs secret tokens, private keys, PEM blocks, and `tc...` bearer addresses before audit logging.
pub fn redact_audit_text(input: &str) -> String {
    let mut out = input.to_string();
    if out.contains("-----BEGIN ") && out.contains("PRIVATE KEY-----") {
        return "[REDACTED_PEM_PRIVATE_KEY]".to_string();
    }
    for prefix in ["privkey:", "psk:", "Bearer ", "Device "] {
        while let Some(idx) = out.find(prefix) {
            let start = idx + prefix.len();
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ')'))
                .map(|rel| start + rel)
                .unwrap_or(out.len());
            out.replace_range(start..end, "[REDACTED]");
            if start + "[REDACTED]".len() >= out.len() {
                break;
            }
            // Avoid infinite loop if prefix appears inside replacement (it doesn't)
            if &out[start..start + "[REDACTED]".len()] == "[REDACTED]" {
                break;
            }
        }
    }
    // Redact `tc...` bearer strings (which embed WireGuard PSK)
    let mut scrubbed_tokens = Vec::new();
    for tok in out.split_whitespace() {
        let clean = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '{' | '}'));
        if clean.starts_with("tc")
            && clean.len() >= 32
            && clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            scrubbed_tokens.push(tok.replace(clean, "tc[REDACTED]"));
        } else {
            scrubbed_tokens.push(tok.to_string());
        }
    }
    scrubbed_tokens.join(" ")
}

fn compute_entry_hash(entry: &AuditEntry) -> String {
    let canonical = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        entry.seq,
        entry.ts_utc,
        entry.severity.as_str(),
        entry.event,
        entry.actor_role,
        entry.actor_peer.as_deref().unwrap_or(""),
        entry.actor_cert_fp.as_deref().unwrap_or(""),
        entry.target,
        entry.outcome,
        entry.reason.as_deref().unwrap_or(""),
        entry.prev_sha256,
    );
    sha256_hex(canonical.as_bytes())
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to touch symlinked audit log {}", path.display()));
    }
    Ok(())
}

fn read_last_chain_tip(path: &Path) -> Result<(u64, String), String> {
    reject_symlink(path)?;
    if !path.exists() {
        return Ok((0, GENESIS_HASH.to_string()));
    }
    let file = fs::File::open(path).map_err(|e| format!("open audit log: {e}"))?;
    let reader = BufReader::new(file);
    let mut last_seq = 0u64;
    let mut last_hash = GENESIS_HASH.to_string();
    for line in reader.lines() {
        let l = line.map_err(|e| format!("read audit log line: {e}"))?;
        let trimmed = l.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<AuditEntry>(trimmed) {
            last_seq = parsed.seq;
            last_hash = parsed.entry_sha256;
        }
    }
    Ok((last_seq, last_hash))
}

#[allow(clippy::too_many_arguments)]
pub fn append_audit_event_to(
    path: &Path,
    severity: AuditSeverity,
    event: &str,
    actor_role: &str,
    actor_peer: Option<&str>,
    actor_cert_fp: Option<&str>,
    target: &str,
    outcome: &str,
    reason: Option<&str>,
) -> Result<AuditEntry, String> {
    let _guard = AUDIT_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reject_symlink(path)?;
    if let Some(parent) = path.parent() {
        lattice_core::platform::ensure_private_dir(parent)
            .map_err(|e| format!("create audit dir {}: {e}", parent.display()))?;
    }
    let (prev_seq, prev_hash) = read_last_chain_tip(path)?;
    let mut entry = AuditEntry {
        seq: prev_seq.saturating_add(1),
        ts_utc: UtcDateTime::now().to_rfc3339(),
        severity,
        event: redact_audit_text(event),
        actor_role: redact_audit_text(actor_role),
        actor_peer: actor_peer.map(redact_audit_text),
        actor_cert_fp: actor_cert_fp.map(redact_audit_text),
        target: redact_audit_text(target),
        outcome: redact_audit_text(outcome),
        reason: reason.map(redact_audit_text),
        prev_sha256: prev_hash,
        entry_sha256: String::new(),
    };
    entry.entry_sha256 = compute_entry_hash(&entry);

    let line = serde_json::to_string(&entry).map_err(|e| format!("serialize audit entry: {e}"))?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("open audit log {}: {e}", path.display()))?;
    // Re-check symlink after open/create on Unix (TOCTOU hardening without extra crate deps)
    reject_symlink(path)?;
    writeln!(file, "{line}").map_err(|e| format!("write audit log: {e}"))?;
    let _ = file.flush();
    let _ = lattice_core::platform::set_private_file_perms(path);
    Ok(entry)
}

#[allow(clippy::too_many_arguments)]
pub fn append_audit_event(
    severity: AuditSeverity,
    event: &str,
    actor_role: &str,
    actor_peer: Option<&str>,
    actor_cert_fp: Option<&str>,
    target: &str,
    outcome: &str,
    reason: Option<&str>,
) -> Result<AuditEntry, String> {
    append_audit_event_to(
        &default_audit_log_path(),
        severity,
        event,
        actor_role,
        actor_peer,
        actor_cert_fp,
        target,
        outcome,
        reason,
    )
}

pub fn read_audit_tail(
    path: &Path,
    limit: usize,
    min_severity: Option<AuditSeverity>,
    event_prefix: Option<&str>,
) -> Result<Vec<AuditEntry>, String> {
    reject_symlink(path)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = fs::File::open(path).map_err(|e| format!("open audit log: {e}"))?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line in reader.lines() {
        let l = line.map_err(|e| format!("read audit log: {e}"))?;
        let trimmed = l.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: AuditEntry =
            serde_json::from_str(trimmed).map_err(|e| format!("parse audit line: {e}"))?;
        if let Some(min_sev) = min_severity {
            let ok = match (min_sev, parsed.severity) {
                (AuditSeverity::Info, _) => true,
                (AuditSeverity::Warn, AuditSeverity::Warn | AuditSeverity::Critical) => true,
                (AuditSeverity::Critical, AuditSeverity::Critical) => true,
                _ => false,
            };
            if !ok {
                continue;
            }
        }
        if let Some(pfx) = event_prefix
            && !parsed.event.starts_with(pfx)
        {
            continue;
        }
        entries.push(parsed);
    }
    if limit > 0 && entries.len() > limit {
        let drop_n = entries.len() - limit;
        entries.drain(0..drop_n);
    }
    Ok(entries)
}

pub fn verify_audit_chain(path: &Path) -> AuditVerifyReport {
    if let Err(e) = reject_symlink(path) {
        return AuditVerifyReport {
            ok: false,
            path: path.display().to_string(),
            total_entries: 0,
            last_seq: None,
            last_sha256: None,
            broken_at_seq: None,
            error: Some(e),
        };
    }
    if !path.exists() {
        return AuditVerifyReport {
            ok: true,
            path: path.display().to_string(),
            total_entries: 0,
            last_seq: None,
            last_sha256: None,
            broken_at_seq: None,
            error: None,
        };
    }
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            return AuditVerifyReport {
                ok: false,
                path: path.display().to_string(),
                total_entries: 0,
                last_seq: None,
                last_sha256: None,
                broken_at_seq: None,
                error: Some(format!("open audit log: {e}")),
            };
        }
    };
    let reader = BufReader::new(file);
    let mut expected_seq = 1u64;
    let mut expected_prev = GENESIS_HASH.to_string();
    let mut count = 0u64;

    for (line_idx, line) in reader.lines().enumerate() {
        let l = match line {
            Ok(s) => s,
            Err(e) => {
                return AuditVerifyReport {
                    ok: false,
                    path: path.display().to_string(),
                    total_entries: count,
                    last_seq: if count > 0 { Some(expected_seq - 1) } else { None },
                    last_sha256: Some(expected_prev),
                    broken_at_seq: Some(expected_seq),
                    error: Some(format!("read error at line {}: {e}", line_idx + 1)),
                };
            }
        };
        let trimmed = l.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: AuditEntry = match serde_json::from_str(trimmed) {
            Ok(p) => p,
            Err(e) => {
                return AuditVerifyReport {
                    ok: false,
                    path: path.display().to_string(),
                    total_entries: count,
                    last_seq: if count > 0 { Some(expected_seq - 1) } else { None },
                    last_sha256: Some(expected_prev),
                    broken_at_seq: Some(expected_seq),
                    error: Some(format!("corrupted JSON at line {}: {e}", line_idx + 1)),
                };
            }
        };
        if parsed.seq != expected_seq {
            return AuditVerifyReport {
                ok: false,
                path: path.display().to_string(),
                total_entries: count,
                last_seq: if count > 0 { Some(expected_seq - 1) } else { None },
                last_sha256: Some(expected_prev),
                broken_at_seq: Some(parsed.seq),
                error: Some(format!(
                    "sequence gap/tampering: expected seq {expected_seq}, got {}",
                    parsed.seq
                )),
            };
        }
        if parsed.prev_sha256 != expected_prev {
            return AuditVerifyReport {
                ok: false,
                path: path.display().to_string(),
                total_entries: count,
                last_seq: if count > 0 { Some(expected_seq - 1) } else { None },
                last_sha256: Some(expected_prev),
                broken_at_seq: Some(parsed.seq),
                error: Some(format!("prev_sha256 chain mismatch at seq {}", parsed.seq)),
            };
        }
        let recomputed = compute_entry_hash(&parsed);
        if parsed.entry_sha256 != recomputed {
            return AuditVerifyReport {
                ok: false,
                path: path.display().to_string(),
                total_entries: count,
                last_seq: if count > 0 { Some(expected_seq - 1) } else { None },
                last_sha256: Some(expected_prev),
                broken_at_seq: Some(parsed.seq),
                error: Some(format!("entry_sha256 digest mismatch at seq {}", parsed.seq)),
            };
        }
        expected_prev = parsed.entry_sha256;
        expected_seq += 1;
        count += 1;
    }

    AuditVerifyReport {
        ok: true,
        path: path.display().to_string(),
        total_entries: count,
        last_seq: if count > 0 { Some(expected_seq - 1) } else { None },
        last_sha256: if count > 0 { Some(expected_prev) } else { None },
        broken_at_seq: None,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_chained_audit_detects_tampering_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");

        let e1 = append_audit_event_to(
            &path,
            AuditSeverity::Info,
            "profile.applied",
            "cli",
            None,
            None,
            "local",
            "ok",
            Some("applied work profile with psk:1234567890abcdef and tcABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890"),
        )
        .unwrap();
        assert!(!e1.reason.as_deref().unwrap().contains("1234567890abcdef"));
        assert!(!e1.reason.as_deref().unwrap().contains("ABCDEFGHIJKLMNOPQRSTUVWXYZ"));

        let _e2 = append_audit_event_to(
            &path,
            AuditSeverity::Critical,
            "security.lockdown",
            "cli",
            None,
            None,
            "local",
            "ok",
            Some("operator lockdown"),
        )
        .unwrap();

        let ok_rep = verify_audit_chain(&path);
        assert!(ok_rep.ok);
        assert_eq!(ok_rep.total_entries, 2);

        // Tamper with entry 1 outcome -> verify MUST detect it!
        let tampered = fs::read_to_string(&path)
            .unwrap()
            .replace("\"outcome\":\"ok\"", "\"outcome\":\"bypassed\"");
        fs::write(&path, tampered).unwrap();
        let bad_rep = verify_audit_chain(&path);
        assert!(!bad_rep.ok);
        assert_eq!(bad_rep.broken_at_seq, Some(1));
    }
}
