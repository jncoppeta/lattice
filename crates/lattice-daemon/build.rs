use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let repo_root = manifest_dir
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| manifest_dir.clone());

    println!("cargo:rerun-if-changed=build.rs");
    let git_head = repo_root.join(".git/HEAD");
    if git_head.exists() {
        println!("cargo:rerun-if-changed={}", git_head.display());
        if let Ok(head_contents) = std::fs::read_to_string(&git_head)
            && let Some(ref_rel) = head_contents.trim().strip_prefix("ref: ")
        {
            let ref_path = repo_root.join(".git").join(ref_rel.trim());
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
        let packed_refs = repo_root.join(".git/packed-refs");
        if packed_refs.exists() {
            println!("cargo:rerun-if-changed={}", packed_refs.display());
        }
    }

    let short_sha = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .current_dir(&repo_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let full_sha = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&repo_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| short_sha.clone());

    println!("cargo:rustc-env=LATTICE_GIT_SHA={short_sha}");
    println!("cargo:rustc-env=LATTICE_GIT_FULL_SHA={full_sha}");
    println!(
        "cargo:rustc-env=LATTICE_SOURCE_REPO_DIR={}",
        repo_root.display()
    );
}
