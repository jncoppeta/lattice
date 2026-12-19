//! Command-line front end for the daemon. The daemon ships only inside the
//! `lattice` binary: `lattice daemon <command>` (or `lattice` run under the
//! name `latticed`, for old scripts) lands here.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use lattice_core::{PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION};
use lattice_ipc::{ControlClient, default_data_dir, default_runtime_dir};
use serde_json::json;

use crate::{StartOptions, run_daemon_foreground};

#[derive(Parser)]
#[command(
    name = "lattice daemon",
    version,
    about = "Lattice daemon, built into the lattice binary (run it as `lattice daemon <command>`)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Lattice background daemon on local Unix sockets (control.sock + pty.sock)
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

/// Name the process `latticed` (Linux `comm`), whichever binary runs the
/// daemon. The Web UI finds the daemon's PTY children by this name.
fn set_process_name() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"latticed".as_ptr() as libc::c_ulong, 0, 0, 0);
    }
}

/// Parse `args` (argv, starting with the program name) as `latticed` and run it.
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
        } => {
            run_daemon_foreground(StartOptions {
                data_dir: data_dir.unwrap_or_else(default_data_dir),
                runtime_dir: runtime_dir.unwrap_or_else(default_runtime_dir),
                load_examples,
                orchestrator_harness,
                no_orchestrator_bootstrap,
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
