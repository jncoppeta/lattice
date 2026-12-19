//! Command-line front end for the daemon. The daemon ships only inside the
//! `lattice` binary: `lattice daemon <command>` lands here.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use lattice_core::{PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION};
use lattice_ipc::{ControlClient, default_data_dir, default_runtime_dir};
use serde_json::json;

use crate::{
    DEFAULT_TRANSPORT_PORT, StartOptions, resolve_transport, run_daemon_foreground,
};

#[derive(Parser)]
#[command(
    name = "lattice daemon",
    version,
    about = "Lattice background daemon (`lattice daemon <command>`)."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Lattice background daemon (defaults to unprivileged Tailcat transport on port 3478; never auto-starts port 22)
    Start {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        /// Automatically register built-in starter Agent Bundles on startup
        #[arg(long)]
        load_examples: bool,
        /// Coding harness backing the default Orchestrator Seat (codex | opencode | mock; defaults to saved settings or codex)
        #[arg(long)]
        orchestrator_harness: Option<String>,
        /// Skip immediately priming the Orchestrator Seat on daemon startup
        #[arg(long)]
        no_orchestrator_bootstrap: bool,
        /// Use the Tailcat transport plane (default; disables SSH; unprivileged, never uses port 22)
        #[arg(long, conflicts_with_all = ["ssh", "no_tailcat", "tui_only"])]
        tailcat: bool,
        /// Enable the SSH loopback transport plane and disable Tailcat (only one transport active at a time; never binds port 22)
        #[arg(long, conflicts_with_all = ["tailcat", "tui_only"])]
        ssh: bool,
        /// Disable the default Tailcat transport (combine with --ssh for SSH-only, or pass alone for TUI-only Unix sockets)
        #[arg(long, conflicts_with = "tailcat")]
        no_tailcat: bool,
        /// TUI-only local mode: start ONLY local Unix sockets (control.sock + pty.sock) with zero Tailcat/SSH/network listeners
        #[arg(long, alias = "local-only", conflicts_with_all = ["tailcat", "ssh"])]
        tui_only: bool,
        /// Unprivileged port for the active transport/host API (default 3478; rejects privileged port 22 and ports < 1024 when non-root)
        #[arg(long, env = "LATTICE_PORT", default_value_t = DEFAULT_TRANSPORT_PORT)]
        port: u16,
        /// Loopback bind address for SSH host API mode (default 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
        /// Persistent Tailcat identity key name (default: lattice)
        #[arg(long, default_value = "lattice")]
        tailcat_key: String,
    },
    /// Stop the running daemon using runtime_dir/daemon.pid
    Stop {
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
    /// Check daemon health over control.sock
    Status {
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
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
            })
            .await?;
        }
        Commands::Stop { runtime_dir } => {
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let pid_path = run.join("daemon.pid");
            let raw = fs::read_to_string(&pid_path)?;
            let pid: i32 = raw.trim().parse()?;
            let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
            if rc == 0 {
                println!("sent SIGTERM to the Lattice daemon (pid={pid})");
            } else {
                eprintln!("failed to signal the Lattice daemon (pid={pid})");
            }
        }
        Commands::Status { runtime_dir } => {
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let mut client = ControlClient::connect_and_auth_cli(&run, "cli").await?;
            let resp = client.call("system.info", json!({})).await?;
            println!("{}", serde_json::to_string_pretty(&resp)?);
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
    }
}
