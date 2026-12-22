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

/// Removes all provisioned git worktrees, `lattice/<run_id>/*` branches, and run artifact dirs
/// (`<data_dir>/worktrees/<run_id>`, `<data_dir>/runs/<run_id>`) when a bundle run is deleted.
pub fn cleanup_run_worktrees(data_dir: &Path, run_id: &str) {
    let rid = run_id.trim();
    if rid.is_empty()
        || rid.contains('/')
        || rid.contains('\\')
        || rid.contains("..")
    {
        return;
    }
    let run_wt_root = data_dir.join("worktrees").join(rid);
    if run_wt_root.is_dir() {
        let mut repos_to_prune: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&run_wt_root) {
            for entry in entries.flatten() {
                let seat_dir = entry.path();
                if !seat_dir.is_dir() {
                    continue;
                }
                let seat_seg = entry.file_name().to_string_lossy().to_string();
                let branch = format!("lattice/{rid}/{seat_seg}");
                // Parse `<seat_dir>/.git` (`gitdir: <repo>/.git/worktrees/<name>`) to locate the parent repo
                if let Some(repo_root) = resolve_worktree_parent_repo(&seat_dir) {
                    let _ = Command::new("git")
                        .args(SAFE_GIT_ARGS)
                        .args([
                            "-C",
                            repo_root.to_str().unwrap_or("."),
                            "worktree",
                            "remove",
                            "--force",
                            "--",
                            seat_dir.to_str().unwrap_or("."),
                        ])
                        .output();
                    let _ = Command::new("git")
                        .args(SAFE_GIT_ARGS)
                        .args([
                            "-C",
                            repo_root.to_str().unwrap_or("."),
                            "branch",
                            "-D",
                            "--",
                            &branch,
                        ])
                        .output();
                    if !repos_to_prune.contains(&repo_root) {
                        repos_to_prune.push(repo_root);
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&run_wt_root);
        for repo_root in repos_to_prune {
            let _ = Command::new("git")
                .args(SAFE_GIT_ARGS)
                .args(["-C", repo_root.to_str().unwrap_or("."), "worktree", "prune"])
                .output();
        }
    }
    let run_artifacts_dir = data_dir.join("runs").join(rid);
    if run_artifacts_dir.exists() {
        let _ = fs::remove_dir_all(&run_artifacts_dir);
    }
}

fn resolve_worktree_parent_repo(worktree_dir: &Path) -> Option<PathBuf> {
    let dot_git = worktree_dir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let content = fs::read_to_string(&dot_git).ok()?;
    let gitdir_line = content
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))?
        .trim();
    let gitdir_path = Path::new(gitdir_line);
    // Expected: <repo>/.git/worktrees/<worktree_name>
    let worktrees_dir = gitdir_path.parent()?;
    if worktrees_dir.file_name().and_then(|n| n.to_str()) != Some("worktrees") {
        return None;
    }
    let dot_git_dir = worktrees_dir.parent()?;
    if dot_git_dir.file_name().and_then(|n| n.to_str()) != Some(".git") {
        return None;
    }
    dot_git_dir.parent().map(Path::to_path_buf)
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

    #[test]
    fn provision_and_cleanup_removes_worktree_and_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let data = tmp.path().join("data");
        fs::create_dir_all(&repo).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap().success());
        assert!(Command::new("git").args(["config", "user.email", "test@lattice.local"]).current_dir(&repo).status().unwrap().success());
        assert!(Command::new("git").args(["config", "user.name", "Lattice Test"]).current_dir(&repo).status().unwrap().success());
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        assert!(Command::new("git").args(["add", "."]).current_dir(&repo).status().unwrap().success());
        assert!(Command::new("git").args(["commit", "-q", "-m", "init"]).current_dir(&repo).status().unwrap().success());

        let wt = provision_worktree(&data, &repo, "run_test_cleanup", "coder-backend").unwrap();
        assert!(wt.is_git_worktree);
        assert!(wt.path.exists());
        fs::create_dir_all(data.join("runs").join("run_test_cleanup")).unwrap();

        cleanup_run_worktrees(&data, "run_test_cleanup");
        assert!(!data.join("worktrees").join("run_test_cleanup").exists());
        assert!(!data.join("runs").join("run_test_cleanup").exists());

        let branches = Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "branch", "--list", "lattice/run_test_cleanup/*"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&branches.stdout).trim().is_empty());
    }
}
