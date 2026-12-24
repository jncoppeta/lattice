//! Command-line front end for the daemon. The daemon ships only inside the
//! `lattice` binary: `lattice daemon <command>` lands here.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand};
use lattice_core::{PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION};
use lattice_ipc::{ControlClient, default_data_dir, default_runtime_dir};
use serde_json::json;

use crate::{
    DEFAULT_TRANSPORT_PORT, DaemonMtlsOptions, StartOptions, resolve_transport,
    run_daemon_foreground,
};

#[derive(Parser)]
#[command(
    name = "lattice daemon",
    version,
    about = "Lattice background daemon (`lattice daemon <command>`).",
    after_help = "\
TRANSPORT MODES (mutually exclusive — never auto-starts port 22):
  lattice daemon start                     Tailcat ON, SSH OFF (default; unprivileged port 3478)
  lattice daemon start --ssh               SSH ON, Tailcat OFF (loopback host API; never binds port 22)
  lattice daemon start --ssh --no-tailcat  Same as --ssh (explicitly confirms Tailcat off)
  lattice daemon start --tui-only          Local Unix sockets only (zero Tailcat/SSH/network ports)

LIFECYCLE:
  lattice daemon status                    Print JSON health, sockets, and active transport status
  lattice daemon reload                    In-place zero-disruption upgrade reload (preserves live agent panes)
  lattice daemon stop                      Gracefully stop daemon & its managed transport
  lattice daemon version                   Print daemon, protocol, and schema versions"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Lattice daemon (default: unprivileged Tailcat on port 3478; never auto-starts port 22)
    #[command(
        after_help = "\
EXAMPLES:
  lattice daemon start                                Default unprivileged Tailcat (port 3478)
  lattice daemon start --port 4000                    Tailcat targeting unprivileged port 4000
  lattice daemon start --tailcat-seed <secret>        Deterministic Tailcat key from secret (no RNG)
  lattice daemon start --tailcat-key-file <path>      Load pre-provisioned Tailcat key JSON
  lattice daemon start --ssh                          SSH loopback host API (Tailcat off)
  lattice daemon start --tui-only                     Local Unix sockets only (zero ports)

PORT SAFETY:
  Port 22 is always rejected (privileged SSH port). Ports < 1024 are rejected when non-root.
  Only one remote transport (--tailcat or --ssh) can be active at a time."
    )]
    Start {
        /// Persistent data directory (Fjall LSM state, runs, worktrees)
        #[arg(long, help_heading = "Daemon Runtime")]
        data_dir: Option<PathBuf>,
        /// Runtime directory for daemon Unix sockets and PID file (control.sock, pty.sock)
        #[arg(long, help_heading = "Daemon Runtime")]
        runtime_dir: Option<PathBuf>,
        /// Automatically register built-in starter Agent Bundles on startup
        #[arg(long, help_heading = "Daemon Runtime")]
        load_examples: bool,
        /// Coding harness backing the default Orchestrator Seat (codex | opencode | claude | agy | grok | cursor-agent | mock | <profile>)
        #[arg(long, help_heading = "Daemon Runtime")]
        orchestrator_harness: Option<String>,
        /// Skip immediately priming the Orchestrator Seat on daemon startup
        #[arg(long, help_heading = "Daemon Runtime")]
        no_orchestrator_bootstrap: bool,
        /// Use the Tailcat transport plane (default; SSH off; unprivileged, never binds port 22)
        #[arg(long, conflicts_with_all = ["ssh", "no_tailcat", "tui_only"], help_heading = "Transport (mutually exclusive — default: Tailcat)")]
        tailcat: bool,
        /// Enable SSH loopback host API and turn off Tailcat (only one active; never binds port 22)
        #[arg(long, conflicts_with_all = ["tailcat", "tui_only"], help_heading = "Transport (mutually exclusive — default: Tailcat)")]
        ssh: bool,
        /// Turn off Tailcat (pair with --ssh for SSH-only, or pass alone for local Unix sockets only)
        #[arg(long, conflicts_with = "tailcat", help_heading = "Transport (mutually exclusive — default: Tailcat)")]
        no_tailcat: bool,
        /// Pure local TUI mode: start ONLY Unix sockets (control.sock + pty.sock), zero network ports
        #[arg(long, alias = "local-only", conflicts_with_all = ["tailcat", "ssh"], help_heading = "Transport (mutually exclusive — default: Tailcat)")]
        tui_only: bool,
        /// Unprivileged port for the active transport/host API (default 3478; rejects port 22 & < 1024)
        #[arg(long, env = "LATTICE_PORT", default_value_t = DEFAULT_TRANSPORT_PORT, help_heading = "Network & Port Selection")]
        port: u16,
        /// Loopback bind address for SSH host API mode (default 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1", help_heading = "Network & Port Selection")]
        bind: String,
        /// Named persistent Tailcat identity (`~/.config/lattice/tailcat/<name>.json`)
        #[arg(long, default_value = "lattice", help_heading = "Tailcat Key Provisioning (Optional — Skips Random Generation)")]
        tailcat_key: String,
        /// Explicit path to a pre-provisioned Tailcat key JSON file
        #[arg(long, env = "LATTICE_TAILCAT_KEY_FILE", help_heading = "Tailcat Key Provisioning (Optional — Skips Random Generation)")]
        tailcat_key_file: Option<PathBuf>,
        /// Secret/passphrase to deterministically derive Tailcat private + preshared keys
        #[arg(long, env = "LATTICE_TAILCAT_SEED", help_heading = "Tailcat Key Provisioning (Optional — Skips Random Generation)")]
        tailcat_seed: Option<String>,
        /// Explicit Tailcat WireGuard private key (`privkey:<64-hex>` or 64-char hex)
        #[arg(long, env = "LATTICE_TAILCAT_PRIVATE_KEY", help_heading = "Tailcat Key Provisioning (Optional — Skips Random Generation)")]
        tailcat_private_key: Option<String>,
        /// Explicit Tailcat WireGuard preshared key (`psk:<64-hex>` or 64-char hex)
        #[arg(long, env = "LATTICE_TAILCAT_PSK", help_heading = "Tailcat Key Provisioning (Optional — Skips Random Generation)")]
        tailcat_preshared_key: Option<String>,
        /// Enable strict TLS 1.3 mTLS listener for daemon control & PTY (fail-shut by default unless --mtls-allow-fallback)
        #[arg(long, env = "LATTICE_MTLS", help_heading = "mTLS Transport (Optional)")]
        mtls: bool,
        /// Require strict TLS 1.3 mTLS and fail shut with no plaintext fallback (default whenever --mtls is enabled)
        #[arg(long, env = "LATTICE_MTLS_REQUIRED", help_heading = "mTLS Transport (Optional)")]
        mtls_required: bool,
        /// Explicitly disable fail-shut and allow fallback to plain Unix sockets / primary transport when --mtls is enabled
        #[arg(long, conflicts_with = "mtls_required", help_heading = "mTLS Transport (Optional)")]
        mtls_allow_fallback: bool,
        /// PKI directory containing ca.crt, daemon.crt, daemon.key (default ~/.config/lattice/tls)
        #[arg(long, env = "LATTICE_TLS_DIR", help_heading = "mTLS Transport (Optional)")]
        tls_dir: Option<PathBuf>,
        /// Explicit CA certificate PEM file path
        #[arg(long, env = "LATTICE_TLS_CA", help_heading = "mTLS Transport (Optional)")]
        tls_ca: Option<PathBuf>,
        /// Explicit daemon server certificate PEM file path
        #[arg(long, env = "LATTICE_TLS_CERT", help_heading = "mTLS Transport (Optional)")]
        tls_cert: Option<PathBuf>,
        /// Explicit daemon server private key PEM file path
        #[arg(long, env = "LATTICE_TLS_KEY", help_heading = "mTLS Transport (Optional)")]
        tls_key: Option<PathBuf>,
        /// Optional Lattice Vault secret name holding the CA certificate PEM
        #[arg(long, help_heading = "mTLS Transport (Optional)")]
        tls_vault_ca: Option<String>,
        /// Optional Lattice Vault secret name holding the daemon certificate PEM
        #[arg(long, help_heading = "mTLS Transport (Optional)")]
        tls_vault_cert: Option<String>,
        /// Optional Lattice Vault secret name holding the daemon private key PEM
        #[arg(long, help_heading = "mTLS Transport (Optional)")]
        tls_vault_key: Option<String>,
        /// Loopback TCP port for TLS 1.3 mTLS control JSON-RPC listener (0 = ephemeral loopback)
        #[arg(long, env = "LATTICE_CONTROL_TLS_PORT", default_value_t = 0, help_heading = "mTLS Transport (Optional)")]
        control_tls_port: u16,
        /// Loopback TCP port for TLS 1.3 mTLS PTY binary stream listener (0 = ephemeral loopback)
        #[arg(long, env = "LATTICE_PTY_TLS_PORT", default_value_t = 0, help_heading = "mTLS Transport (Optional)")]
        pty_tls_port: u16,
        /// Optional loopback HTTP port override for inbound webhook receiver (default 4319)
        #[arg(long, env = "LATTICE_WEBHOOK_PORT", help_heading = "Inbound Webhooks")]
        webhook_port: Option<u16>,
        /// Disable built-in inbound HTTP webhook receiver
        #[arg(long, env = "LATTICE_NO_WEBHOOKS", help_heading = "Inbound Webhooks")]
        no_webhooks: bool,
        /// Apply a named security & permission profile on startup (full | homelab | pair-coding | observer | ci-runner | work | lockdown | custom:<name>)
        #[arg(long, env = "LATTICE_PROFILE", help_heading = "Security Profile & Access Control (ADR-0024)")]
        profile: Option<String>,
        /// Time-boxed pairing window for the first remote UI (default 5m; 0 disables auto-pairing)
        #[arg(long, default_value = "5m", help_heading = "Security Profile & Access Control (ADR-0024)")]
        pair_window: String,
        /// Allow pairing multiple trusted UIs (default OFF: strict 1-UI pair-once; still enforces single active controller)
        #[arg(long, help_heading = "Security Profile & Access Control (ADR-0024)")]
        allow_multi_pair: bool,
        /// Maximum concurrent active remote UI controllers (default 1 = strict single-controller lock)
        #[arg(long, default_value_t = 1, help_heading = "Security Profile & Access Control (ADR-0024)")]
        max_remote_controllers: u32,
        /// DERP relay mode for Tailcat (public | private | hybrid | off)
        #[arg(long, env = "LATTICE_TAILCAT_DERP_MODE", help_heading = "Security Profile & Access Control (ADR-0024)")]
        derp_mode: Option<String>,
        /// Saved private DERP server name/id to use when --derp-mode is private or hybrid
        #[arg(long, env = "LATTICE_TAILCAT_DERP_SERVER", help_heading = "Security Profile & Access Control (ADR-0024)")]
        derp_server: Option<String>,
        /// Optional ephemeral TTL for remote exposure (e.g. 2h, 30m)
        #[arg(long, help_heading = "Security Profile & Access Control (ADR-0024)")]
        ttl: Option<String>,
    },
    /// Stop the running daemon using runtime_dir/daemon.pid
    Stop {
        /// Runtime directory holding daemon.pid and sockets
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// Check daemon health over control.sock
    Status {
        /// Runtime directory holding control.sock
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// In-place zero-disruption daemon reload (execv preserving PID & all live agent panes)
    Reload {
        /// Runtime directory holding control.sock
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        /// Optional path to the upgraded lattice binary to exec into (defaults to current exe)
        #[arg(long)]
        binary: Option<PathBuf>,
    },
    /// Print daemon, IPC protocol, and storage schema versions
    Version,
}

/// Name the process `lattice-daemon` (Linux `comm`) when running the daemon
/// subcommand inside the `lattice` CLI binary.
fn set_process_name() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(
            libc::PR_SET_NAME,
            c"lattice-daemon".as_ptr() as libc::c_ulong,
            0,
            0,
            0,
        );
    }
}

/// Export the clap `Command` definition for `lattice daemon` so shell completion generators
/// (`lattice completions <shell>`) provide full tab completion for daemon subcommands and flags.
pub fn build_command() -> clap::Command {
    Cli::command()
}

/// Parse `args` (argv, starting with the program name) as `lattice daemon` and run it.
pub fn run_cli<I, T>(args: I) -> Result<(), Box<dyn std::error::Error>>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    if matches!(cli.command, Commands::Start { .. }) {
        // Before the runtime spawns worker threads, so they inherit the name.
        set_process_name();
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run(cli))
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Commands::Start {
            data_dir,
            runtime_dir,
            load_examples,
            orchestrator_harness,
            no_orchestrator_bootstrap,
            tailcat,
            ssh,
            no_tailcat,
            tui_only,
            port,
            bind,
            tailcat_key,
            tailcat_key_file,
            tailcat_seed,
            tailcat_private_key,
            tailcat_preshared_key,
            mtls,
            mtls_required,
            mtls_allow_fallback,
            tls_dir,
            tls_ca,
            tls_cert,
            tls_key,
            tls_vault_ca,
            tls_vault_cert,
            tls_vault_key,
            control_tls_port,
            pty_tls_port,
            webhook_port,
            no_webhooks,
            profile,
            pair_window,
            allow_multi_pair,
            max_remote_controllers,
            derp_mode,
            derp_server,
            ttl,
        } => {
            let transport = resolve_transport(tailcat, ssh, no_tailcat, tui_only)?;
            run_daemon_foreground(StartOptions {
                data_dir: data_dir.unwrap_or_else(default_data_dir),
                runtime_dir: runtime_dir.unwrap_or_else(default_runtime_dir),
                load_examples,
                orchestrator_harness,
                no_orchestrator_bootstrap,
                transport,
                port,
                bind,
                tailcat_key,
                tailcat_key_file,
                tailcat_seed,
                tailcat_private_key,
                tailcat_preshared_key,
                mtls: DaemonMtlsOptions {
                    enabled: mtls || mtls_required,
                    required: lattice_ipc::tls::resolve_mtls_required_default(
                        mtls || mtls_required,
                        mtls_required,
                        mtls_allow_fallback || lattice_ipc::tls::mtls_env_required_explicit_false(),
                    ),
                    allow_fallback: mtls_allow_fallback,
                    tls_dir,
                    tls_ca,
                    tls_cert,
                    tls_key,
                    tls_vault_ca,
                    tls_vault_cert,
                    tls_vault_key,
                    control_tls_port,
                    pty_tls_port,
                },
                webhook_port,
                disable_webhooks: no_webhooks,
                profile,
                pair_window,
                allow_multi_pair,
                max_remote_controllers,
                derp_mode,
                derp_server,
                remote_ttl: ttl,
            })
            .await?;
        }
        Commands::Stop { runtime_dir } => {
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let pid_path = run.join("daemon.pid");
            let raw = match fs::read_to_string(&pid_path) {
                Ok(s) => s,
                Err(_) => {
                    println!("Lattice daemon is not running");
                    return Ok(());
                }
            };
            let Ok(pid) = raw.trim().parse::<i32>() else {
                let _ = fs::remove_file(&pid_path);
                println!("Lattice daemon is not running");
                return Ok(());
            };
            if pid <= 1 || pid as u32 == std::process::id() {
                let _ = fs::remove_file(&pid_path);
                println!("Lattice daemon is not running");
                return Ok(());
            }
            if !lattice_core::platform::pid_is_alive(pid as u32) {
                let _ = fs::remove_file(&pid_path);
                println!("Lattice daemon is not running");
                return Ok(());
            }
            if let Some(comm) = lattice_core::platform::process_image_name(pid as u32) {
                let base = std::path::Path::new(&comm)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&comm);
                let lower = base.to_ascii_lowercase();
                if !lower.is_empty() && !lower.starts_with("lattice") {
                    let _ = fs::remove_file(&pid_path);
                    println!("Lattice daemon is not running");
                    return Ok(());
                }
            }
            if lattice_core::platform::terminate_pid(pid as u32, false) {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::time::Instant::now() < deadline
                    && lattice_core::platform::pid_is_alive(pid as u32)
                {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                if !lattice_core::platform::pid_is_alive(pid as u32) {
                    let _ = fs::remove_file(&pid_path);
                }
                println!("Lattice daemon has stopped");
            } else {
                return Err("Could not stop Lattice daemon".into());
            }
        }
        Commands::Status { runtime_dir } => {
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let mut client = ControlClient::connect_and_auth_cli(&run, "cli").await?;
            let resp = client.call("system.info", json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
        }
        Commands::Reload {
            runtime_dir,
            binary,
        } => {
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let mut client = ControlClient::connect_and_auth_cli(&run, "cli").await?;
            let bin_str = binary
                .or_else(|| std::env::current_exe().ok())
                .map(|p| p.display().to_string());
            let mut params = json!({});
            if let Some(b) = bin_str {
                params["binary_path"] = json!(b);
            }
            let resp = client.call("daemon.hot_reload", params).await?;
            if let Some(err) = resp.get("error") {
                return Err(format!("daemon.hot_reload failed: {err}").into());
            }
            let old_pid = resp["result"]["pid"].as_u64();
            drop(client);
            // Poll until the reloaded daemon is back up and serving RPCs on control.sock
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let mut healthy_info = None;
            while std::time::Instant::now() < deadline {
                if let Ok(mut c) = ControlClient::connect_and_auth_cli(&run, "cli").await
                    && let Ok(info) = c.call("system.info", json!({})).await
                    && info.get("result").is_some()
                {
                    healthy_info = Some(info["result"].clone());
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let Some(info) = healthy_info else {
                return Err("daemon did not come back healthy within 10s after hot-reload".into());
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "reloaded": true,
                    "pid": old_pid,
                    "live_ptys": resp["result"]["live_ptys"],
                    "daemon_version": info["daemon_version"],
                    "git_revision": info["git_revision"],
                }))?
            );
        }
        Commands::Version => {
            println!(
                "lattice daemon {} (protocol={}, storage_schema={})",
                env!("CARGO_PKG_VERSION"),
                PROTOCOL_VERSION,
                STORAGE_SCHEMA_VERSION
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonTransport;

    #[test]
    fn daemon_start_cli_defaults_to_tailcat_and_enforces_exclusive_transport_flags() {
        // Default: Tailcat, port 3478 (never port 22!)
        let parsed = Cli::try_parse_from(["lattice daemon", "start"]).unwrap();
        let Commands::Start {
            tailcat,
            ssh,
            no_tailcat,
            tui_only,
            port,
            ..
        } = parsed.command
        else {
            panic!("expected Start");
        };
        assert_eq!(
            resolve_transport(tailcat, ssh, no_tailcat, tui_only).unwrap(),
            DaemonTransport::Tailcat
        );
        assert_eq!(port, DEFAULT_TRANSPORT_PORT);
        assert_ne!(port, 22);

        // --ssh turns on SSH and turns off Tailcat
        let parsed_ssh =
            Cli::try_parse_from(["lattice daemon", "start", "--ssh", "--no-tailcat"]).unwrap();
        let Commands::Start {
            tailcat,
            ssh,
            no_tailcat,
            tui_only,
            ..
        } = parsed_ssh.command
        else {
            panic!("expected Start");
        };
        assert_eq!(
            resolve_transport(tailcat, ssh, no_tailcat, tui_only).unwrap(),
            DaemonTransport::Ssh
        );

        // --tui-only / --local-only starts zero remote services
        for flag in ["--tui-only", "--local-only"] {
            let p = Cli::try_parse_from(["lattice daemon", "start", flag]).unwrap();
            let Commands::Start {
                tailcat,
                ssh,
                no_tailcat,
                tui_only,
                ..
            } = p.command
            else {
                panic!("expected Start");
            };
            assert_eq!(
                resolve_transport(tailcat, ssh, no_tailcat, tui_only).unwrap(),
                DaemonTransport::TuiOnly
            );
        }

        // Combining --tailcat and --ssh must fail at CLI parse time!
        assert!(Cli::try_parse_from(["lattice daemon", "start", "--tailcat", "--ssh"]).is_err());
        assert!(
            Cli::try_parse_from(["lattice daemon", "start", "--tailcat", "--tui-only"]).is_err()
        );
        assert!(Cli::try_parse_from(["lattice daemon", "start", "--ssh", "--tui-only"]).is_err());

        // mTLS and webhook flags parse cleanly and default to mTLS off / webhooks on
        let parsed_mtls = Cli::try_parse_from([
            "lattice daemon",
            "start",
            "--mtls-required",
            "--tls-dir",
            "/tmp/test-tls",
            "--control-tls-port",
            "9443",
            "--pty-tls-port",
            "9444",
            "--webhook-port",
            "14320",
            "--no-webhooks",
        ])
        .unwrap();
        let Commands::Start {
            mtls,
            mtls_required,
            mtls_allow_fallback: _,
            tls_dir,
            control_tls_port,
            pty_tls_port,
            webhook_port,
            no_webhooks,
            ..
        } = parsed_mtls.command
        else {
            panic!("expected Start");
        };
        assert!(!mtls);
        assert!(mtls_required);
        assert_eq!(tls_dir, Some(PathBuf::from("/tmp/test-tls")));
        assert_eq!(control_tls_port, 9443);
        assert_eq!(pty_tls_port, 9444);
        assert_eq!(webhook_port, Some(14320));
        assert!(no_webhooks);
    }
}
