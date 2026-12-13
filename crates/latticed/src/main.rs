use std::fs;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use lattice_core::{PROTOCOL_VERSION, STORAGE_SCHEMA_VERSION};
use lattice_ipc::{ControlClient, default_data_dir, default_runtime_dir};
use latticed::RunningDaemon;
use serde_json::json;

#[derive(Parser)]
#[command(name = "latticed", version, about = "Lattice authoritative local daemon")]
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
    /// Stop a running latticed daemon using runtime_dir/daemon.pid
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Start {
            data_dir,
            runtime_dir,
            load_examples,
            orchestrator_harness,
            no_orchestrator_bootstrap,
        } => {
            let data = data_dir.unwrap_or_else(default_data_dir);
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let daemon = RunningDaemon::start(&data, &run)?;
            if load_examples {
                let loaded = daemon.register_starter_bundles();
                if !loaded.is_empty() {
                    println!("loaded starter bundles: {}", loaded.join(", "));
                }
            }
            let effective_harness = orchestrator_harness.unwrap_or_else(|| {
                daemon
                    .state
                    .store
                    .lock()
                    .unwrap()
                    .load_settings()
                    .ok()
                    .and_then(|s| s["orchestrator_harness"].as_str().map(String::from))
                    .unwrap_or_else(|| "codex".to_string())
            });
            if effective_harness != daemon.state.orchestrator.harness() {
                daemon
                    .state
                    .orchestrator
                    .switch_harness(&effective_harness, false);
            }
            if !no_orchestrator_bootstrap {
                match daemon.state.orchestrator.spawn_interactive_pty(120, 34) {
                    Ok(v) => println!(
                        "started live Orchestrator PTY (harness={effective_harness}, pid={:?})",
                        v["pid"]
                    ),
                    Err(e) => eprintln!("warning: failed to start Orchestrator PTY ({effective_harness}): {e}"),
                }
            }
            println!(
                "latticed listening on {} and {} (data_dir={}, pid={})",
                run.join("control.sock").display(),
                run.join("pty.sock").display(),
                data.display(),
                std::process::id()
            );

            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            daemon.state.pty.kill_all();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                daemon.shutdown(),
            )
            .await;
        }
        Commands::Stop { runtime_dir } => {
            let run = runtime_dir.unwrap_or_else(default_runtime_dir);
            let pid_path = run.join("daemon.pid");
            let raw = fs::read_to_string(&pid_path)?;
            let pid: i32 = raw.trim().parse()?;
            let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
            if rc == 0 {
                println!("sent SIGTERM to latticed (pid={pid})");
            } else {
                eprintln!("failed to signal latticed pid={pid}");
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
                "latticed {} (protocol={}, storage_schema={})",
                env!("CARGO_PKG_VERSION"),
                PROTOCOL_VERSION,
                STORAGE_SCHEMA_VERSION
            );
        }
    }
    Ok(())
}
