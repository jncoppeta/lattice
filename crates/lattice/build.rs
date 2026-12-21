//! Embeds the Lattice host runtime (`web/server.mjs` compiled to one
//! self-contained executable) into the `lattice` binary, so a machine that
//! only has the CLI can still serve remote Web UIs (ADR-0022).
//!
//! Sources, in order:
//! 1. `LATTICE_HOST_BIN=/path/to/lattice-host`: embed a prebuilt host.
//! 2. `LATTICE_EMBED_HOST=0`: embed nothing (the CLI then looks for a
//!    `lattice-host` next to itself at runtime).
//! 3. Otherwise compile `web/server.mjs` with `bun build --compile`. If Bun is
//!    missing or the compile fails, embed nothing and print a cargo warning.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let web_dir = manifest_dir.join("../../web");
    let out_bin = out_dir.join("lattice-host");

    println!("cargo:rerun-if-env-changed=LATTICE_HOST_BIN");
    println!("cargo:rerun-if-env-changed=LATTICE_EMBED_HOST");
    println!("cargo:rerun-if-env-changed=BUN");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ARCH");
    println!("cargo:rerun-if-changed=build.rs");
    if let Ok(entries) = fs::read_dir(&web_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "mjs") {
                println!("cargo:rerun-if-changed={}", p.display());
            }
        }
    }

    // Native pure-Rust `crates/lattice-host` is now linked directly inside `lattice`!
    // Only embed a legacy Bun-compiled `web/server.mjs` host when explicitly requested via
    // `LATTICE_HOST_BIN=...` or `LATTICE_EMBED_HOST=1`.
    let bytes = if let Some(prebuilt) = env::var_os("LATTICE_HOST_BIN").filter(|v| !v.is_empty()) {
        match fs::read(&prebuilt) {
            Ok(b) => b,
            Err(e) => {
                println!(
                    "cargo:warning=LATTICE_HOST_BIN={} unreadable ({e}); using built-in pure-Rust lattice-host",
                    PathBuf::from(&prebuilt).display()
                );
                Vec::new()
            }
        }
    } else if env::var("LATTICE_EMBED_HOST").as_deref() == Ok("1") {
        compile_with_bun(&web_dir, &out_bin).unwrap_or_else(|why| {
            println!(
                "cargo:warning=lattice: LATTICE_EMBED_HOST=1 requested but Bun embed failed ({why}); using built-in pure-Rust lattice-host"
            );
            Vec::new()
        })
    } else {
        Vec::new()
    };

    fs::write(&out_bin, &bytes).expect("write embedded host");
    let hash = fnv1a64(&bytes);
    fs::write(
        out_dir.join("host_embed.rs"),
        format!(
            "pub const HOST_BIN: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/lattice-host\"));\npub const HOST_HASH: &str = \"{hash:016x}\";\n"
        ),
    )
    .expect("write host_embed.rs");
}

fn find_bun() -> Option<PathBuf> {
    if let Some(b) = env::var_os("BUN").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(b));
    }
    let bin_name = if cfg!(windows) { "bun.exe" } else { "bun" };
    let mut candidates: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).map(|d| d.join(bin_name)).collect())
        .unwrap_or_default();
    if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        candidates.push(PathBuf::from(home).join(".bun").join("bin").join(bin_name));
    }
    if !cfg!(windows) {
        candidates.push(PathBuf::from("/opt/homebrew/bin/bun"));
        candidates.push(PathBuf::from("/usr/local/bin/bun"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn bun_compile_target() -> Option<&'static str> {
    let os = env::var("CARGO_CFG_TARGET_OS").ok()?;
    let arch = env::var("CARGO_CFG_TARGET_ARCH").ok()?;
    match (os.as_str(), arch.as_str()) {
        ("macos", "aarch64") => Some("bun-darwin-arm64"),
        ("macos", "x86_64") => Some("bun-darwin-x64"),
        ("linux", "x86_64") => Some("bun-linux-x64"),
        ("linux", "aarch64") => Some("bun-linux-arm64"),
        ("windows", "x86_64") => Some("bun-windows-x64"),
        ("windows", "aarch64") => Some("bun-windows-arm64"),
        _ => None,
    }
}

fn check_bun_version(bun: &Path) -> Result<(), String> {
    let out = Command::new(bun)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to check {} --version: {e}", bun.display()))?;
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut parts = raw.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty());
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if major < 1 || (major == 1 && minor < 4) {
        return Err(format!(
            "bun {raw} is too old (need >= 1.4.0 so node:http WebSocket upgrades flush properly); run `bun upgrade` and rebuild"
        ));
    }
    Ok(())
}

fn compile_with_bun(web_dir: &Path, out_bin: &Path) -> Result<Vec<u8>, String> {
    let entry = web_dir.join("server.mjs");
    if !entry.is_file() {
        return Err(format!("{} not found", entry.display()));
    }
    let bun = find_bun().ok_or_else(|| "bun not found".to_string())?;
    check_bun_version(&bun)?;
    let target_is_windows = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let tmp = if target_is_windows {
        out_bin.with_extension("tmp.exe")
    } else {
        out_bin.with_extension("tmp")
    };
    let mut cmd = Command::new(&bun);
    cmd.current_dir(web_dir)
        .args(["build", "--compile", "--minify"]);
    if let Some(target) = bun_compile_target() {
        cmd.args(["--target", target]);
    }
    let output = cmd
        .args(["server.mjs", "--outfile"])
        .arg(&tmp)
        .output()
        .map_err(|e| format!("failed to run {}: {e}", bun.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "bun build failed: {}",
            stderr.lines().last().unwrap_or("unknown error")
        ));
    }
    let bytes = fs::read(&tmp)
        .or_else(|_| fs::read(tmp.with_extension("exe")))
        .map_err(|e| format!("read compiled host: {e}"))?;
    let _ = fs::remove_file(&tmp);
    let _ = fs::remove_file(tmp.with_extension("exe"));
    Ok(bytes)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
