//! Privileged macOS `utun` helper daemon (`launchd`) speaking `SCM_RIGHTS` (ADR 0057).

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use xp_client_macos::system_proxy::OsCommandRunner;
#[cfg(target_os = "macos")]
use xp_client_macos::tun_helper::MacosKernelUtunAllocator;
use xp_client_macos::tun_helper::{DEFAULT_HELPER_SOCKET, OsRouteDnsOps, run_helper_server};

#[derive(Parser, Debug)]
#[command(name = "xp-tun-helper", about = "XP privileged macOS utun helper")]
struct Args {
    /// Unix domain socket path to listen on.
    #[arg(long, default_value = DEFAULT_HELPER_SOCKET)]
    socket: PathBuf,
    /// Only peers running with this effective UID are allowed to request a utun fd.
    #[arg(long)]
    allowed_uid: u32,
}

#[cfg(target_os = "macos")]
fn main() -> Result<()> {
    let args = Args::parse();
    let allocator = Arc::new(MacosKernelUtunAllocator);
    let route_ops = Arc::new(OsRouteDnsOps::new(Arc::new(OsCommandRunner)));
    run_helper_server(&args.socket, args.allowed_uid, allocator, route_ops)
}

#[cfg(not(target_os = "macos"))]
fn main() -> Result<()> {
    let _ = Args::parse();
    anyhow::bail!("xp-tun-helper runs only on macOS");
}
