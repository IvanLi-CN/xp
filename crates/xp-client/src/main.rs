use clap::{Parser, ValueEnum};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Role {
    Core,
    Daemon,
}

#[derive(Debug, Parser)]
#[command(name = "xp-client")]
struct Args {
    #[arg(long, value_enum)]
    role: Role,
    #[arg(long, default_value = "/etc/xp-client/config.json")]
    config: PathBuf,
    #[arg(long, default_value = "/run/xp-client/core.sock")]
    control_socket: PathBuf,
    #[arg(long, default_value = "127.0.0.1:6170")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    match args.role {
        Role::Core => {
            xp_client::core::run(xp_client::core::CoreOptions {
                config_path: args.config,
                control_socket: args.control_socket,
            })
            .await
        }
        Role::Daemon => {
            xp_client::daemon::run(xp_client::daemon::DaemonOptions {
                config_path: args.config,
                control_socket: args.control_socket,
                listen: args.listen,
            })
            .await
        }
    }
}
