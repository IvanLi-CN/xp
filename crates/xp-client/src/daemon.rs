//! `--role daemon` placeholder. The management surface lands in the packaging phase.

use anyhow::Result;
use std::net::SocketAddr;
use std::path::PathBuf;

pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub listen: SocketAddr,
}

pub async fn run(_options: DaemonOptions) -> Result<()> {
    anyhow::bail!("the daemon role is not implemented yet")
}
