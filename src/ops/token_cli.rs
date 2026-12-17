//! Credential command groups stored in `/etc/xp/xp.env`.
//!
//! They live outside `cli.rs` because that module sits at its source-line budget, and both groups
//! are pure argument surface shared by the admin and scrape token commands.

use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub enum AdminTokenCommand {
    Show(AdminTokenShowArgs),
    Set(AdminTokenSetArgs),
}

#[derive(Args, Debug, Clone)]
pub struct AdminTokenShowArgs {
    #[arg(long)]
    pub redacted: bool,
}

#[derive(Args, Debug, Clone)]
pub struct AdminTokenSetArgs {
    /// Admin token hash (argon2id PHC string, e.g. `$argon2id$v=19$...`).
    #[arg(long, value_name = "HASH", conflicts_with_all = ["token", "token_stdin"])]
    pub hash: Option<String>,

    /// Admin token plaintext (will be converted to argon2id hash).
    ///
    /// Prefer `--token-stdin` to avoid leaking it via shell history.
    #[arg(long, value_name = "TOKEN", conflicts_with = "token_stdin")]
    pub token: Option<String>,

    /// Read admin token plaintext from stdin (recommended).
    #[arg(long)]
    pub token_stdin: bool,

    /// Keep any existing `XP_ADMIN_TOKEN=...` line in `/etc/xp/xp.env` (not recommended).
    #[arg(long)]
    pub keep_plaintext: bool,

    /// Only print `ok` on stdout (suppress guidance output).
    #[arg(long)]
    pub quiet: bool,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand, Debug)]
pub enum MetricsTokenCommand {
    Show(MetricsTokenShowArgs),
    Set(MetricsTokenSetArgs),
}

#[derive(Args, Debug, Clone)]
pub struct MetricsTokenShowArgs {
    #[arg(long)]
    pub redacted: bool,
}

#[derive(Args, Debug, Clone)]
pub struct MetricsTokenSetArgs {
    /// Metrics scrape token hash (argon2id PHC string, e.g. `$argon2id$v=19$...`).
    #[arg(long, value_name = "HASH", conflicts_with_all = ["token", "token_stdin"])]
    pub hash: Option<String>,

    /// Metrics scrape token plaintext (will be converted to argon2id hash).
    ///
    /// Prefer `--token-stdin` to avoid leaking it via shell history.
    #[arg(long, value_name = "TOKEN", conflicts_with = "token_stdin")]
    pub token: Option<String>,

    /// Read metrics scrape token plaintext from stdin (recommended).
    #[arg(long)]
    pub token_stdin: bool,

    /// Only print `ok` on stdout (suppress guidance output).
    #[arg(long)]
    pub quiet: bool,

    #[arg(long)]
    pub dry_run: bool,
}
