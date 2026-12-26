use clap::{Parser, ValueEnum};
use std::net::SocketAddr;
use std::path::PathBuf;
use xp_client::profile::ProfileArg;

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
    /// Resource profile: auto, soft (ample RAM/disk) or hard (memory-constrained router).
    #[arg(long, value_enum, default_value = "auto")]
    profile: ProfileArg,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let profile = args.profile.resolve();
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    if let Some(threads) = profile.worker_threads() {
        runtime.worker_threads(threads);
    }
    runtime.build()?.block_on(async move {
        match args.role {
            Role::Core => {
                xp_client::core::run(xp_client::core::CoreOptions {
                    config_path: args.config,
                    control_socket: args.control_socket,
                    profile,
                })
                .await
            }
            Role::Daemon => {
                xp_client::daemon::run(xp_client::daemon::DaemonOptions {
                    config_path: args.config,
                    control_socket: args.control_socket,
                    listen: args.listen,
                    profile,
                })
                .await
            }
        }
    })
}
