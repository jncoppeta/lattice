use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use lattice_ipc::default_runtime_dir;
use lattice_web::{ServeConfig, default_state_dir, serve};

#[derive(Parser)]
#[command(
    name = "lattice-web",
    version,
    about = "Optional loopback web bridge for a running latticed"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Listen on loopback and attach to the local latticed sockets
    Serve {
        #[arg(long, default_value = "127.0.0.1:7327")]
        bind: SocketAddr,
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Required for requests that arrive through a reverse proxy
        #[arg(long, env = "LATTICE_WEB_TOKEN")]
        token: Option<String>,
    },
    /// Saved SSH forwards to other computers running lattice-web
    Machine {
        #[command(subcommand)]
        action: MachineAction,
    },
}

#[derive(Subcommand)]
enum MachineAction {
    List,
    Add {
        #[arg(long)]
        label: String,
        #[arg(long)]
        ssh: String,
        #[arg(long, default_value_t = 7327)]
        remote_port: u16,
    },
    Remove {
        id: String,
    },
}

fn config(runtime_dir: Option<PathBuf>, state_dir: Option<PathBuf>, token: Option<String>) -> ServeConfig {
    ServeConfig {
        runtime_dir: runtime_dir.unwrap_or_else(default_runtime_dir),
        state_dir: state_dir.unwrap_or_else(default_state_dir),
        token: token.filter(|value| !value.is_empty()),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Serve {
        bind: "127.0.0.1:7327".parse().unwrap(),
        runtime_dir: None,
        state_dir: None,
        token: std::env::var("LATTICE_WEB_TOKEN").ok(),
    }) {
        Commands::Serve {
            bind,
            runtime_dir,
            state_dir,
            token,
        } => {
            let cfg = config(runtime_dir, state_dir, token);
            eprintln!(
                "lattice-web listening on http://{bind} for {}",
                cfg.runtime_dir.display()
            );
            serve(bind, cfg).await?;
        }
        Commands::Machine { action } => {
            let cfg = config(None, None, None);
            let path = cfg.state_dir.join("machines.json");
            let mut store = lattice_web::machines::MachineStore::load(&path)?;
            match action {
                MachineAction::List => {
                    println!("{}", serde_json::to_string_pretty(&store.machines)?);
                }
                MachineAction::Add {
                    label,
                    ssh,
                    remote_port,
                } => {
                    if !lattice_web::machines::valid_ssh_target(&ssh) {
                        return Err("ssh target must be a host, not a shell command".into());
                    }
                    let machine = store.insert(lattice_web::machines::Machine {
                        id: String::new(),
                        label,
                        mode: "ssh".into(),
                        ssh: Some(ssh),
                        remote_port,
                        local_port: 0,
                        enabled: true,
                    })?;
                    println!("{}", serde_json::to_string_pretty(&machine)?);
                }
                MachineAction::Remove { id } => {
                    let removed = store.remove(&id)?;
                    println!("{{\"removed\":{removed}}}");
                }
            }
        }
    }
    Ok(())
}
