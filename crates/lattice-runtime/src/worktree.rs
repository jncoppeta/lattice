use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git worktree command failed: {0}")]
    Git(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionedWorktree {
    pub path: PathBuf,
    pub branch: String,
    pub base_sha: String,
    pub is_git_worktree: bool,
}

const SAFE_GIT_ARGS: [&str; 8] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.sshCommand=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "protocol.ext.allow=never",
];

/// Provisions or reuses a dedicated Git worktree on branch `lattice/<run_id>/<safe_seat>`
/// under `<data_dir>/worktrees/<run_id>/<safe_seat>` (`ADR-0016`, `AT-05`).
/// Never modifies or auto-merges into the user's checked-out branch.
pub fn provision_worktree(
    data_dir: &Path,
    repo_path: &Path,
    run_id: &str,
    seat_id: &str,
) -> Result<ProvisionedWorktree, WorktreeError> {
    let safe_seat = sanitize_segment(seat_id.rsplit(':').next().unwrap_or(seat_id));
    let wt_dir = data_dir.join("worktrees").join(run_id).join(&safe_seat);
    let branch = format!("lattice/{run_id}/{safe_seat}");

    // Verify repo_path is a valid git repository with at least one commit
    let head_check = Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args(["-C", repo_path.to_str().unwrap_or("."), "rev-parse", "HEAD"])
        .output();

    let Ok(head_out) = head_check else {
        fs::create_dir_all(&wt_dir)?;
        return Ok(ProvisionedWorktree {
            path: wt_dir,
            branch,
            base_sha: String::new(),
            is_git_worktree: false,
        });
    };

    if !head_out.status.success() {
        fs::create_dir_all(&wt_dir)?;
        return Ok(ProvisionedWorktree {
            path: wt_dir,
            branch,
            base_sha: String::new(),
            is_git_worktree: false,
        });
    }

    let base_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    // Reuse existing worktree cleanly on retries or review rejection loops
    if wt_dir.join(".git").exists() {
        return Ok(ProvisionedWorktree {
            path: wt_dir,
            branch,
            base_sha,
            is_git_worktree: true,
        });
    }

    if let Some(parent) = wt_dir.parent() {
        fs::create_dir_all(parent)?;
    }

    let add_out = Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args([
            "-C",
            repo_path.to_str().unwrap_or("."),
            "worktree",
            "add",
            "-b",
            &branch,
            "--",
            wt_dir.to_str().unwrap_or("."),
            "HEAD",
        ])
        .output()?;

    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr).trim().to_string();
        return Err(WorktreeError::Git(format!(
            "git worktree add failed for {branch}: {stderr}"
        )));
    }

    Ok(ProvisionedWorktree {
        path: wt_dir,
        branch,
        base_sha,
        is_git_worktree: true,
    })
}

/// Inspects a provisioned worktree for a commit beyond `base_sha` or uncommitted diff,
/// returning a git commit SHA or patch reference (`require_git_commit_or_patch`).
pub fn inspect_change_ref(worktree_path: &Path, base_sha: &str, artifacts_dir: &Path) -> Option<String> {
    if !worktree_path.join(".git").exists() {
        return None;
    }
    let head = Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args(["-C", worktree_path.to_str()?, "rev-parse", "HEAD"])
        .output()
        .ok()?;
    if head.status.success() {
        let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        if !sha.is_empty() && sha != base_sha {
            return Some(sha);
        }
    }

    // Fallback: capture uncommitted diff as a patch artifact if working tree is dirty
    let diff = Command::new("git")
        .args(SAFE_GIT_ARGS)
        .args(["-C", worktree_path.to_str()?, "diff", "HEAD"])
        .output()
        .ok()?;
    if diff.status.success() && !diff.stdout.is_empty() {
        let _ = fs::create_dir_all(artifacts_dir);
        let patch_path = artifacts_dir.join("worktree-changes.patch");
        if fs::write(&patch_path, &diff.stdout).is_ok() {
            return Some(format!("patch:{}", patch_path.display()));
        }
    }
    None
}

fn sanitize_segment(s: &str) -> String {
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let lowered: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if has_upper {
        let hash = lattice_core::sha256_hex(s.as_bytes());
        format!("{lowered}-{}", &hash[..8])
    } else {
        lowered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_segment_prevents_apfs_case_collisions() {
        assert_eq!(sanitize_segment("coder-1"), "coder-1");
        let a = sanitize_segment("AgentA");
        let b = sanitize_segment("agenta");
        let c = sanitize_segment("AGENTA");
        assert_eq!(b, "agenta");
        assert_eq!(a, a.to_ascii_lowercase());
        assert_eq!(c, c.to_ascii_lowercase());
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(b, c);
        // Deterministic across calls
        assert_eq!(a, sanitize_segment("AgentA"));
    }
}
