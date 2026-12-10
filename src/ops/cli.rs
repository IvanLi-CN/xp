use crate::ops::admin_token;
use crate::ops::cloudflare;
use crate::ops::container;
use crate::ops::deploy;
use crate::ops::history_quota;
use crate::ops::history_recovery;
use crate::ops::ingress_guard;
use crate::ops::init;
use crate::ops::install;
use crate::ops::membership_lifecycle;
use crate::ops::membership_lifecycle::XpRejoinNodeArgs;
use crate::ops::mihomo;
use crate::ops::paths::Paths;
use crate::ops::preflight;
use crate::ops::runtime;
use crate::ops::status;
use crate::ops::tui;
use crate::ops::upgrade;
pub use crate::ops::xp::{XpBootstrapArgs, XpRestartArgs, XpSyncNodeMetaArgs};
use crate::ops::xp_elect;
use crate::ops::xp_elect::XpTransferLeaderArgs;
use crate::ops::{raft_recovery, xp};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "xp-ops",
    version = crate::version::VERSION,
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Redirect all filesystem writes under this root (test-only).
    #[arg(long, global = true, hide = true, default_value = "/")]
    pub root: PathBuf,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum Command {
    Install(InstallArgs),
    Init(InitArgs),
    #[command(subcommand)]
    Container(ContainerCommand),

    Upgrade(UpgradeArgs),

    #[command(name = "_upgrade-runner", hide = true)]
    UpgradeRunner(UpgradeRunnerArgs),

    #[command(subcommand)]
    IngressGuard(IngressGuardCommand),

    #[command(name = "_ingress-guard-prepare", hide = true)]
    IngressGuardPrepare,

    #[command(name = "_ingress-guard-exec", hide = true)]
    IngressGuardExec,

    #[command(subcommand)]
    Xp(XpCommand),

    Deploy(DeployArgs),

    #[command(subcommand)]
    AdminToken(AdminTokenCommand),

    #[command(subcommand)]
    Cloudflare(CloudflareCommand),

    #[command(subcommand)]
    Mihomo(MihomoCommand),

    Status(StatusArgs),
    Tui(TuiArgs),
    #[command(subcommand)]
    Runtime(RuntimeCommand),
}

#[derive(Subcommand, Debug)]
pub enum RuntimeCommand {
    Switch(RuntimeSwitchArgs),
    Status(RuntimeStatusArgs),
}

pub use crate::ops::runtime::{
    DeployRuntimeArg, RuntimeStatusArgs, RuntimeSwitchArgs, RuntimeTargetArg,
};

#[derive(Args, Debug, Clone)]
pub struct InstallArgs {
    #[arg(long, value_name = "NAME")]
    pub only: Option<InstallOnly>,

    #[arg(long, value_name = "SEMVER|latest", default_value = "latest")]
    pub xray_version: String,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand, Debug)]
pub enum IngressGuardCommand {
    Enable(IngressGuardEnableArgs),
    Observe(IngressGuardObserveArgs),
    SetLimits(IngressGuardSetLimitsArgs),
    Status(IngressGuardStatusArgs),
    Disable(IngressGuardDisableArgs),
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressGuardProfileArg {
    SmallVps,
}

#[derive(Args, Debug, Clone)]
pub struct IngressGuardEnableArgs {
    #[arg(long, value_enum, default_value = "small-vps")]
    pub profile: IngressGuardProfileArg,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct IngressGuardObserveArgs {
    #[arg(long, value_enum, default_value = "small-vps")]
    pub profile: IngressGuardProfileArg,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct IngressGuardSetLimitsArgs {
    #[arg(long, value_name = "N")]
    pub global_rate: u32,
    #[arg(long, value_name = "N")]
    pub global_burst: u32,
    #[arg(long, value_name = "N")]
    pub source_rate: u32,
    #[arg(long, value_name = "N")]
    pub source_burst: u32,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct IngressGuardStatusArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct IngressGuardDisableArgs {
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum InstallOnly {
    Cloudflared,
    Xray,
    XpProxy,
}

#[derive(Args, Debug, Clone)]
pub struct InitArgs {
    #[arg(long, value_name = "PATH", default_value = "/var/lib/xp")]
    pub xp_work_dir: PathBuf,

    #[arg(long, value_name = "PATH", default_value = "/var/lib/xp/data")]
    pub xp_data_dir: PathBuf,

    #[arg(long, value_name = "PATH", default_value = "/var/lib/xray")]
    pub xray_work_dir: PathBuf,

    #[arg(long, value_enum, value_name = "INIT", default_value = "auto")]
    pub init_system: InitSystemArg,

    #[arg(long)]
    pub enable_services: bool,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum InitSystemArg {
    Auto,
    Systemd,
    Openrc,
    None,
}

#[derive(Subcommand, Debug)]
pub enum XpCommand {
    Install(XpInstallArgs),
    Bootstrap(XpBootstrapArgs),
    Restart(XpRestartArgs),
    SyncNodeMeta(XpSyncNodeMetaArgs),
    RepairOrphanVoter(XpRepairOrphanVoterArgs),
    /// Re-admit a DesiredState node that lost its Raft identity, keeping its endpoints.
    RejoinNode(XpRejoinNodeArgs),
    EvictUnreachableVoter(XpEvictUnreachableVoterArgs),
    RetireStaleLearner(XpRetireStaleLearnerArgs),
    RestoreStaleLearner(XpRestoreStaleLearnerArgs),
    /// Request this local voter to become the Raft leader.
    TransferLeader(XpTransferLeaderArgs),
    #[command(subcommand)]
    MembershipOperation(MembershipOperationCommand),
    HistoryRepositoryRecover(XpHistoryRepositoryRecoverArgs),
    HistoryRepositoryQuota(XpHistoryRepositoryQuotaArgs),
    PrepareHysteria2Downgrade(super::hysteria2_downgrade::PrepareArgs),
    /// Abandon a quarantined source stream and resume it at a new epoch.
    HistoryStreamReset(XpHistoryStreamResetArgs),
    /// Preview or acknowledge an original outbox page after verified collector storage.
    HistoryOriginalSource(XpHistoryOriginalArgs),
    /// Import unchanged signed history from an absent source identity.
    HistoryOriginalImport(XpHistoryOriginalArgs),
    /// Preserve source aggregates and explicitly recover an unrecoverable signed prefix.
    HistoryPrefixRecovery(XpHistoryPrefixArgs),
    /// Disaster recovery: force this node to become the only Raft voter.
    ///
    /// This is only meant for cases where quorum is permanently lost (e.g. a voter node is wiped).
    RecoverSingleNode(XpRecoverSingleNodeArgs),
}

#[derive(Subcommand, Debug)]
pub enum ContainerCommand {
    Run(ContainerRunArgs),
    /// Write the one-shot internal-auth v2 cutover marker into the persistent data volume.
    MarkInternalAuthV2Cutover(InternalAuthV2CutoverMarkerArgs),
    /// Cancel a prepared but not yet consumed internal-auth v2 cutover marker.
    CancelInternalAuthV2Cutover(InternalAuthV2CutoverMarkerArgs),
}

#[derive(Args, Debug, Clone)]
pub struct ContainerRunArgs {
    #[arg(long)]
    pub dry_run: bool,

    #[arg(long)]
    pub allow_internal_auth_v2_cutover: bool,
}

#[derive(Args, Debug, Clone)]
pub struct InternalAuthV2CutoverMarkerArgs {
    #[arg(long, env = "XP_DATA_DIR", default_value = "/var/lib/xp/data")]
    pub data_dir: PathBuf,

    #[arg(long)]
    pub dry_run: bool,
}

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

#[derive(Args, Debug, Clone)]
pub struct XpInstallArgs {
    #[arg(long, value_name = "PATH")]
    pub xp_bin: PathBuf,

    #[arg(long)]
    pub enable: bool,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct UpgradeReleaseArgs {
    #[arg(long, value_name = "SEMVER|latest", default_value = "latest")]
    pub version: String,

    #[arg(long)]
    pub prerelease: bool,

    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct UpgradeArgs {
    #[command(flatten)]
    pub release: UpgradeReleaseArgs,

    #[arg(long)]
    pub dry_run: bool,

    #[arg(
        long,
        value_name = "PATH",
        env = "XP_DATA_DIR",
        default_value = "/var/lib/xp/data"
    )]
    pub data_dir: PathBuf,

    #[arg(long)]
    pub allow_internal_auth_v2_cutover: bool,
}

#[derive(Args, Debug, Clone)]
pub struct UpgradeRunnerArgs {
    #[arg(
        long,
        value_name = "PATH",
        env = "XP_DATA_DIR",
        default_value = "/var/lib/xp/data"
    )]
    pub data_dir: PathBuf,
}

#[derive(Args, Debug, Clone)]
pub struct XpRepairOrphanVoterArgs {
    /// Local xp API base URL. This command must be run on the current Raft leader.
    #[arg(long, value_name = "ORIGIN", default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,

    /// Exact numeric Raft id of the one orphan voter to inspect or remove.
    #[arg(long)]
    pub raft_node_id: u64,

    /// Perform the removal. Omit for the default no-write preview.
    #[arg(long)]
    pub apply: bool,

    /// Opaque membership fingerprint returned by the dry-run preview. Required with --apply.
    #[arg(long, value_name = "FINGERPRINT")]
    pub expected_membership: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct XpEvictUnreachableVoterArgs {
    /// Local xp API base URL. This command must be run on the current Raft leader.
    #[arg(long, value_name = "ORIGIN", default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,

    /// Exact DesiredState node id of the unreachable, non-leader voter to remove.
    #[arg(long, value_name = "NODE_ID")]
    pub node_id: String,

    /// Perform the removal. Omit for the default no-write preview.
    #[arg(long)]
    pub apply: bool,

    /// Opaque membership fingerprint returned by the dry-run preview. Required with --apply.
    #[arg(long, value_name = "FINGERPRINT")]
    pub expected_membership: Option<String>,

    /// Confirm deletion of every endpoint returned by the preview.
    #[arg(long)]
    pub delete_endpoints: bool,

    /// Exact comma-separated endpoint ids returned by the preview; empty when none exist.
    #[arg(long, value_delimiter = ',', value_name = "ID[,ID]")]
    pub expected_endpoint_ids: Vec<String>,

    /// Declare the target permanently absent.
    ///
    /// The target must hold no Raft identity. Use this to clean up a DesiredState node left behind
    /// by a single-node quorum recovery; a node that still holds a Raft identity is rejected.
    #[arg(long)]
    pub confirmed_absent: bool,

    /// Additional retained raft node ids that are also permanently gone. The leader re-probes
    /// each one and refuses the request unless every entry answers with no verified signed
    /// response.
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "RAFT_NODE_ID[,RAFT_NODE_ID]"
    )]
    pub confirmed_unreachable: Vec<u64>,
}

#[derive(Args, Debug, Clone)]
pub struct XpRetireStaleLearnerArgs {
    /// Local xp API base URL. This command must be run on the current Raft leader.
    #[arg(long, value_name = "ORIGIN", default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,

    /// Exact DesiredState node id of the learner whose server was permanently decommissioned.
    #[arg(long, value_name = "NODE_ID")]
    pub node_id: String,

    /// Perform the retirement. Omit for the default no-write preview.
    #[arg(long)]
    pub apply: bool,

    /// Opaque membership fingerprint returned by the dry-run preview. Required with --apply.
    #[arg(long, value_name = "FINGERPRINT")]
    pub expected_membership: Option<String>,

    /// Confirm deletion of every endpoint returned by the preview.
    #[arg(long)]
    pub delete_endpoints: bool,

    /// Exact comma-separated endpoint ids returned by the preview; empty when none exist.
    #[arg(long, value_delimiter = ',', value_name = "ID[,ID]")]
    pub expected_endpoint_ids: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct XpRestoreStaleLearnerArgs {
    /// Local xp API base URL. This command must be run on the current Raft leader.
    #[arg(long, value_name = "ORIGIN", default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,

    /// Exact DesiredState node id of the learner to recover.
    #[arg(long, value_name = "NODE_ID")]
    pub node_id: String,

    /// Perform the recovery. Omit for the default no-write preview.
    #[arg(long)]
    pub apply: bool,

    /// Opaque membership fingerprint returned by the dry-run preview. Required with --apply.
    #[arg(long, value_name = "FINGERPRINT")]
    pub expected_membership: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum MembershipOperationCommand {
    Status(XpMembershipOperationStatusArgs),
}

#[derive(Args, Debug, Clone)]
pub struct XpMembershipOperationStatusArgs {
    /// Local xp API base URL.
    #[arg(long, value_name = "ORIGIN", default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,

    #[arg(long, value_name = "UUID")]
    pub operation_id: String,
}

#[derive(Args, Debug, Clone)]
pub struct XpRecoverSingleNodeArgs {
    /// Skip interactive prompts (required).
    ///
    /// This command performs unsafe changes to the local Raft state.
    #[arg(short = 'y', long)]
    pub yes: bool,

    /// Do not create a backup copy of the local Raft directory.
    ///
    /// Not recommended; the backup is useful if recovery fails or you need to inspect history.
    #[arg(long)]
    pub no_backup: bool,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct XpHistoryOriginalArgs {
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,
    /// Configured Ready collector (source operation only).
    #[arg(long)]
    pub collector_node_id: Option<String>,
    /// Bounded JSON source-preview file (import operation only).
    #[arg(long)]
    pub page_file: Option<PathBuf>,
    #[arg(long)]
    pub apply: bool,
    #[arg(long, requires = "apply")]
    pub yes: bool,
    #[arg(long, requires = "apply")]
    pub expected_fingerprint: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct XpHistoryPrefixArgs {
    #[arg(long)]
    pub data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,
    /// Export a source-signed bundle using a collector/plans JSON file.
    #[arg(long, conflicts_with = "bundle_file")]
    pub source_plan: Option<PathBuf>,
    /// Preview or apply an exported source-signed bundle on its collector.
    #[arg(long)]
    pub bundle_file: Option<PathBuf>,
    #[arg(long)]
    pub apply: bool,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub expected_fingerprint: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct XpHistoryRepositoryRecoverArgs {
    /// Existing local XP data directory (required for containers without xp.env).
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,

    /// Local xp API base URL.
    #[arg(long, value_name = "ORIGIN", default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,

    /// Exact ready-peer node id whose retained-anchor checkpoint is stale.
    #[arg(long, value_name = "NODE_ID")]
    pub peer_node_id: String,

    /// Apply the one-time recovery generation. Omit for a zero-write preview.
    #[arg(long)]
    pub apply: bool,

    /// Explicitly request the zero-write preview mode.
    #[arg(long, conflicts_with = "apply")]
    pub dry_run: bool,

    /// Confirm the in-place recovery mutation.
    #[arg(long)]
    pub yes: bool,

    /// Fingerprint returned by the dry-run preview. Required with --apply.
    #[arg(long, value_name = "FINGERPRINT")]
    pub expected_recovery_fingerprint: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct XpHistoryRepositoryQuotaArgs {
    /// Existing local XP data directory (required for containers without xp.env).
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,
    /// Physical database/WAL admission quota in bytes; reserve space below any external limit.
    #[arg(long, value_name = "BYTES", value_parser = clap::value_parser!(u64).range(1..))]
    pub quota_bytes: u64,
    /// Persist the new quota. Omit for a read-only preview.
    #[arg(long)]
    pub apply: bool,
    #[arg(long, conflicts_with = "apply")]
    pub dry_run: bool,
    #[arg(long)]
    pub yes: bool,
}

#[derive(Args, Debug, Clone)]
pub struct XpHistoryStreamResetArgs {
    /// Existing local XP data directory (required for containers without xp.env).
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
    #[arg(long, default_value = "http://127.0.0.1:62416")]
    pub api_base_url: String,
    /// Live source stream name (for example `runtime` or `traffic`).
    #[arg(long, value_name = "STREAM")]
    pub stream: String,
    /// Drop the abandoned epoch and resume the stream. Omit for a read-only preview.
    #[arg(long)]
    pub apply: bool,
    #[arg(long)]
    pub yes: bool,
    /// Fingerprint returned by the preview; required to apply.
    #[arg(long, value_name = "FINGERPRINT")]
    pub expected_fingerprint: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct DeployArgs {
    #[arg(long, value_name = "PATH")]
    pub xp_bin: Option<PathBuf>,

    #[arg(long, value_name = "NAME")]
    pub node_name: String,

    #[arg(long = "access-host", value_name = "HOST")]
    pub access_host: String,

    #[command(flatten)]
    pub cloudflare_toggle: CloudflareToggle,

    #[command(flatten)]
    pub ddns_toggle: DdnsToggle,

    /// Enable inbound IP Geo enrichment through the default country.is origin.
    ///
    /// When omitted, deploy preserves an existing XP_IP_GEO_ENABLED value and
    /// leaves a new node on XP's default (disabled) behavior.
    #[arg(long = "ip-geo")]
    pub ip_geo_enabled: bool,

    #[arg(long, value_name = "ID")]
    pub account_id: Option<String>,

    #[arg(long, value_name = "ID")]
    pub zone_id: Option<String>,

    #[arg(long, value_name = "FQDN")]
    pub hostname: Option<String>,

    #[arg(long, value_name = "NAME")]
    pub tunnel_name: Option<String>,

    #[arg(long, value_name = "URL")]
    pub origin_url: Option<String>,

    /// Deprecated compatibility option. Verified Tunnel migrations are automatic.
    #[arg(long)]
    pub migrate_existing_tunnel: bool,

    #[arg(long, value_name = "ID")]
    pub ddns_zone_id: Option<String>,

    #[arg(long, value_name = "EMAIL")]
    pub vless_canary_acme_contact_email: Option<String>,

    #[arg(long, value_name = "PORT")]
    pub default_vless_port: Option<u16>,

    #[arg(long, value_name = "HOSTS")]
    pub default_vless_server_names: Option<String>,

    #[arg(long, value_name = "FINGERPRINT")]
    pub default_vless_fingerprint: Option<String>,

    #[arg(long, value_name = "PORT")]
    pub default_ss_port: Option<u16>,

    #[arg(long, value_name = "TOKEN", conflicts_with = "join_token_stdin")]
    pub join_token: Option<String>,

    #[arg(long, conflicts_with = "join_token")]
    pub join_token_stdin: bool,

    #[arg(skip)]
    pub join_token_stdin_value: Option<String>,

    #[arg(long, value_name = "TOKEN", conflicts_with = "cloudflare_token_stdin")]
    pub cloudflare_token: Option<String>,

    #[arg(long, conflicts_with = "cloudflare_token")]
    pub cloudflare_token_stdin: bool,

    #[arg(skip)]
    pub cloudflare_token_stdin_value: Option<String>,

    #[arg(long, value_name = "ORIGIN")]
    pub api_base_url: Option<String>,

    #[arg(long, value_name = "SEMVER|latest", default_value = "latest")]
    pub xray_version: String,

    /// Ingress runtime; `auto` preserves a persisted choice, fresh nodes default to xp-proxy.
    #[arg(long, value_enum, default_value = "auto")]
    pub runtime: crate::ops::runtime::DeployRuntimeArg,

    #[command(flatten)]
    pub enable_services_toggle: EnableServicesToggle,

    #[arg(short = 'y', long)]
    pub yes: bool,

    #[arg(long)]
    pub overwrite_existing: bool,

    #[arg(long, alias = "no-prompt")]
    pub non_interactive: bool,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct CloudflareToggle {
    #[arg(long, conflicts_with = "no_cloudflare")]
    pub cloudflare: bool,

    #[arg(long, conflicts_with = "cloudflare")]
    pub no_cloudflare: bool,
}

impl CloudflareToggle {
    pub fn enabled(&self) -> bool {
        !self.no_cloudflare
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct DdnsToggle {
    #[arg(long, conflicts_with = "no_ddns")]
    pub ddns: bool,

    #[arg(long, conflicts_with = "ddns")]
    pub no_ddns: bool,
}

impl DdnsToggle {
    pub fn enabled(&self) -> bool {
        self.ddns && !self.no_ddns
    }
}

#[derive(Args, Debug, Clone)]
pub struct EnableServicesToggle {
    #[arg(long, conflicts_with = "no_enable_services")]
    pub enable_services: bool,

    #[arg(long, conflicts_with = "enable_services")]
    pub no_enable_services: bool,
}

impl EnableServicesToggle {
    pub fn enabled(&self) -> bool {
        !self.no_enable_services
    }
}

#[derive(Subcommand, Debug)]
pub enum CloudflareCommand {
    Token(CloudflareTokenArgs),
    Provision(CloudflareProvisionArgs),
}

#[derive(Subcommand, Debug)]
pub enum MihomoCommand {
    Redact(MihomoRedactArgs),
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MihomoRedactionLevelArg {
    Minimal,
    Credentials,
    CredentialsAndAddress,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MihomoSourceFormatArg {
    Auto,
    Raw,
    Base64,
    Yaml,
}

#[derive(Args, Debug, Clone)]
pub struct MihomoRedactArgs {
    /// Mihomo source (subscription URL or local config path). Use '-' or omit SOURCE to read stdin.
    #[arg(value_name = "SOURCE")]
    pub source: Option<String>,

    /// Redaction level.
    #[arg(long, value_enum, default_value = "credentials")]
    pub level: MihomoRedactionLevelArg,

    /// Input format hint.
    #[arg(long, value_enum, default_value = "auto")]
    pub source_format: MihomoSourceFormatArg,

    /// HTTP timeout in seconds (only when SOURCE is a URL).
    #[arg(long, default_value_t = 15, value_name = "N")]
    pub timeout_secs: u64,
}

#[derive(Args, Debug)]
pub struct CloudflareTokenArgs {
    #[command(subcommand)]
    pub command: CloudflareTokenCommand,
}

#[derive(Subcommand, Debug)]
pub enum CloudflareTokenCommand {
    Set(CloudflareTokenSetArgs),
}

#[derive(Args, Debug, Clone)]
pub struct CloudflareTokenSetArgs {
    #[arg(long)]
    pub from_stdin: bool,

    #[arg(long, value_name = "NAME")]
    pub from_env: Option<String>,

    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CloudflareProvisionArgs {
    #[arg(long, value_name = "NAME")]
    pub tunnel_name: Option<String>,

    #[arg(long, value_name = "ID")]
    pub account_id: String,

    #[arg(long, value_name = "ID")]
    pub zone_id: String,

    #[arg(long, value_name = "FQDN")]
    pub hostname: String,

    #[arg(long, value_name = "URL")]
    pub origin_url: String,

    #[arg(long, hide = true, value_name = "ID")]
    pub dns_record_id_override: Option<String>,

    /// Target an existing Tunnel. A verified persisted XP hostname migrates automatically.
    #[arg(long = "tunnel-id", value_name = "ID")]
    pub tunnel_id_override: Option<String>,

    /// Deprecated compatibility option. Verified Tunnel migrations are automatic.
    #[arg(long)]
    pub migrate_existing_tunnel: bool,

    #[arg(long, conflicts_with = "no_enable")]
    pub enable: bool,

    #[arg(long, conflicts_with = "enable")]
    pub no_enable: bool,

    #[arg(long)]
    pub dry_run: bool,
}

impl CloudflareProvisionArgs {
    pub fn enabled(&self) -> bool {
        !self.no_enable
    }
}

#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, Clone)]
pub struct TuiArgs {}

#[derive(Debug)]
pub struct ExitError {
    pub code: i32,
    pub message: String,
}

impl ExitError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub async fn run() -> i32 {
    let cli = Cli::parse();
    let paths = Paths::new(cli.root.clone());

    if let Err(e) = preflight::preflight(&paths, &cli.command) {
        eprintln!("{}", e.message);
        return e.code;
    }

    let res: Result<(), ExitError> = match cli.command {
        Some(Command::Install(args)) => install::cmd_install(paths, args).await,
        Some(Command::Init(args)) => init::cmd_init(paths, args).await,
        Some(Command::Container(cmd)) => match cmd {
            ContainerCommand::Run(args) => container::cmd_container_run(paths, args).await,
            ContainerCommand::MarkInternalAuthV2Cutover(args) => {
                container::cmd_mark_internal_auth_v2_cutover(paths, args).await
            }
            ContainerCommand::CancelInternalAuthV2Cutover(args) => {
                container::cmd_cancel_internal_auth_v2_cutover(paths, args).await
            }
        },
        Some(Command::Upgrade(args)) => upgrade::cmd_upgrade(paths, args).await,
        Some(Command::UpgradeRunner(args)) => upgrade::cmd_upgrade_runner(paths, args).await,
        Some(Command::IngressGuard(command)) => ingress_guard::cmd_ingress_guard(paths, command),
        Some(Command::IngressGuardPrepare) => ingress_guard::cmd_ingress_guard_prepare(paths),
        Some(Command::IngressGuardExec) => ingress_guard::cmd_ingress_guard_exec(paths),
        Some(Command::Xp(cmd)) => match cmd {
            XpCommand::Install(args) => xp::cmd_xp_install(paths, args).await,
            XpCommand::Bootstrap(args) => xp::cmd_xp_bootstrap(paths, args).await,
            XpCommand::Restart(args) => xp::cmd_xp_restart(paths, args).await,
            XpCommand::SyncNodeMeta(args) => xp::cmd_xp_sync_node_meta(paths, args).await,
            XpCommand::RepairOrphanVoter(args) => {
                membership_lifecycle::cmd_xp_repair_orphan_voter(paths, args).await
            }
            XpCommand::RejoinNode(args) => {
                membership_lifecycle::cmd_xp_rejoin_node(paths, args).await
            }
            XpCommand::EvictUnreachableVoter(args) => {
                membership_lifecycle::cmd_xp_evict_unreachable_voter(paths, args).await
            }
            XpCommand::RetireStaleLearner(args) => {
                membership_lifecycle::cmd_xp_retire_stale_learner(paths, args).await
            }
            XpCommand::RestoreStaleLearner(args) => {
                membership_lifecycle::cmd_xp_restore_stale_learner(paths, args).await
            }
            XpCommand::TransferLeader(args) => xp_elect::cmd_xp_transfer_leader(paths, args).await,
            XpCommand::MembershipOperation(MembershipOperationCommand::Status(args)) => {
                membership_lifecycle::cmd_xp_membership_operation_status(paths, args).await
            }
            XpCommand::HistoryRepositoryRecover(args) => {
                history_recovery::cmd_xp_history_repository_recover(paths, args).await
            }
            XpCommand::HistoryOriginalSource(args) => {
                super::history_original::run(paths, args, false).await
            }
            XpCommand::HistoryOriginalImport(args) => {
                super::history_original::run(paths, args, true).await
            }
            XpCommand::HistoryPrefixRecovery(args) => super::history_prefix::run(paths, args).await,
            XpCommand::HistoryRepositoryQuota(args) => {
                history_quota::cmd_xp_history_repository_quota(paths, args).await
            }
            XpCommand::PrepareHysteria2Downgrade(args) => args.run(paths).await,
            XpCommand::HistoryStreamReset(args) => {
                super::history_stream::cmd_xp_history_stream_reset(paths, args).await
            }
            XpCommand::RecoverSingleNode(args) => raft_recovery::run(paths, args).await,
        },
        Some(Command::Deploy(args)) => deploy::cmd_deploy(paths, args).await,
        Some(Command::AdminToken(cmd)) => match cmd {
            AdminTokenCommand::Show(args) => admin_token::cmd_admin_token_show(paths, args).await,
            AdminTokenCommand::Set(args) => admin_token::cmd_admin_token_set(paths, args).await,
        },
        Some(Command::Cloudflare(cmd)) => match cmd {
            CloudflareCommand::Token(token) => match token.command {
                CloudflareTokenCommand::Set(args) => {
                    cloudflare::cmd_cloudflare_token_set(paths, args).await
                }
            },
            CloudflareCommand::Provision(args) => {
                cloudflare::cmd_cloudflare_provision(paths, args).await
            }
        },
        Some(Command::Mihomo(cmd)) => match cmd {
            MihomoCommand::Redact(args) => mihomo::cmd_mihomo_redact(paths, args).await,
        },
        Some(Command::Runtime(cmd)) => match cmd {
            RuntimeCommand::Switch(args) => runtime::cmd_runtime_switch(paths, args).await,
            RuntimeCommand::Status(args) => runtime::cmd_runtime_status(paths, args),
        },
        Some(Command::Status(args)) => status::cmd_status(paths, args).await,
        Some(Command::Tui(_)) | None => tui::cmd_tui(paths).await,
    };

    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{}", e.message);
            e.code
        }
    }
}
