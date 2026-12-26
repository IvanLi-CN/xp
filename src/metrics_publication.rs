//! Bounded read-only publication of one node's current Resource Sample.
//!
//! The exporter serves exactly one point-in-time reading: trend, rate and retention stay with the
//! collector, while Resource Monitoring keeps owning sampling, Rollups and the History Repository.
//! Rendering reads only the in-process snapshot, so a scrape never touches SQLite, history
//! delivery, Mesh or a new sample.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};

use chrono::DateTime;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    admin_token::{AdminTokenHash, AdminTokenVerifier, AdminTokenVerifyError},
    capability_evidence::NodeCapabilityReport,
    domain::Node,
    resource_monitoring::{
        DomainMetrics, FilesystemMetrics, Measurement, ResourceSnapshot, RuntimeMetrics,
        RuntimeSnapshot,
    },
};

mod history;
pub use history::*;

pub const METRICS_SCRAPE_CAPABILITY: &str = "admin.metrics-scrape-v1";
pub const HISTORY_METRICS_SCRAPE_CAPABILITY: &str = "admin.metrics-scrape-history-v1";
pub const METRICS_PATH: &str = "/api/metrics";
pub const ENDPOINT_METRICS_PATH: &str = "/api/metrics/endpoints";
pub const MONITOR_METRICS_PATH: &str = "/api/metrics/monitors";
pub const METRICS_TARGETS_PATH: &str = "/api/metrics/targets";

const TARGET_PORT: u16 = 443;
const DIGEST_CACHE_TTL: Duration = Duration::from_secs(60);
const DIGEST_CACHE_CAPACITY: usize = 4;
const RENDER_CAPACITY: usize = 4096;
/// The largest magnitude printed in plain decimal.
///
/// Rust never uses an exponent for a finite `f64`, so a huge gauge would spend hundreds of bytes on
/// digits and break the frozen body bound. Values at or above this threshold use the exponent form
/// the exposition grammar also accepts, which keeps one sample's value within 24 bytes.
const MAX_PLAIN_F64: f64 = 1e18;
/// The smallest non-zero magnitude printed in plain decimal.
///
/// The near-zero tail is as wide as the far one: `f64::MIN_POSITIVE` prints as more than 300 bytes
/// of leading zeros. Non-zero values below this threshold take the exponent form as well.
const MIN_PLAIN_F64: f64 = 1e-4;
/// The frozen ceiling of one rendered body: five runtime roles, two readable filesystems, both
/// mount labels at their cap and every value at the widest form the renderer accepts (measured at
/// 13543 bytes).
pub const FROZEN_BODY_BOUND_BYTES: usize = 13_824;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachedDigest {
    digest: [u8; 32],
    verified_at: Instant,
}

/// Node-local digest cache for verified scrape credentials.
///
/// A verification result is remembered as `SHA-256(token)` for a fixed 60 seconds and at most four
/// entries, so repeated scrapes never pay Argon2 twice. The cache lives in the process, so a
/// restarted process starts empty: rotation needs the restart the CLI guidance already asks for.
#[derive(Debug, Default)]
pub struct MetricsScrapeCache {
    entries: StdMutex<Vec<CachedDigest>>,
}

impl MetricsScrapeCache {
    fn is_cached(&self, digest: &[u8; 32], now: Instant) -> bool {
        self.entries.lock().is_ok_and(|entries| {
            entries.iter().any(|entry| {
                entry.digest == *digest
                    && now.saturating_duration_since(entry.verified_at) < DIGEST_CACHE_TTL
            })
        })
    }

    fn remember(&self, digest: [u8; 32], now: Instant) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        entries.retain(|entry| entry.digest != digest);
        if entries.len() >= DIGEST_CACHE_CAPACITY {
            entries.remove(0);
        }
        entries.push(CachedDigest {
            digest,
            verified_at: now,
        });
    }
}

/// Warn once at startup when the configured hash cannot enable publication, so a typo or a copied
/// admin hash is not mistaken for an unconfigured node.
pub fn warn_if_scrape_hash_unusable(config: &crate::config::Config) {
    // An unusable hash disables the surface silently: the node answers 404 and stays out of every
    // target directory, which reads exactly like "nobody configured it".
    if config.metrics_scrape_token_hash().is_some() || config.metrics_scrape_token_hash.is_empty() {
        return;
    }
    if crate::config::duplicates_admin_hash(
        &config.metrics_scrape_token_hash,
        &config.admin_token_hash,
    ) {
        tracing::warn!(
            "XP_METRICS_SCRAPE_TOKEN_HASH repeats XP_ADMIN_TOKEN_HASH; publication stays off"
        );
    } else {
        tracing::warn!(
            "XP_METRICS_SCRAPE_TOKEN_HASH is set but this build cannot verify it: it must be an \
             argon2id PHC this build accepts (m<=4096, t<=3, p=1, version v=19 or v=16, a valid \
             salt and digest); publication stays off"
        );
    }
}

/// The process-wide digest cache. It is node-local runtime state and never enters Raft.
static SCRAPE_CACHE: MetricsScrapeCache = MetricsScrapeCache {
    entries: StdMutex::new(Vec::new()),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrapeAuthOutcome {
    Allowed,
    Rejected,
    Busy,
}

/// Authorize one scrape request against the read-only credential.
///
/// `Busy` is a fail-closed answer: it never falls back to another authentication path.
pub async fn authorize_scrape(
    expected: &AdminTokenHash,
    token: String,
    verifier: &AdminTokenVerifier,
) -> ScrapeAuthOutcome {
    authorize_scrape_with(&SCRAPE_CACHE, expected, token, verifier).await
}

/// The same decision against an explicit cache, so tests never share process state.
async fn authorize_scrape_with(
    cache: &MetricsScrapeCache,
    expected: &AdminTokenHash,
    token: String,
    verifier: &AdminTokenVerifier,
) -> ScrapeAuthOutcome {
    let digest = sha256_bytes(token.as_bytes());
    if cache.is_cached(&digest, Instant::now()) {
        return ScrapeAuthOutcome::Allowed;
    }
    match verifier.verify(token, expected.clone()).await {
        Ok(true) => {
            cache.remember(digest, Instant::now());
            ScrapeAuthOutcome::Allowed
        }
        Ok(false) => ScrapeAuthOutcome::Rejected,
        Err(AdminTokenVerifyError::Busy | AdminTokenVerifyError::Unavailable) => {
            ScrapeAuthOutcome::Busy
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut digest = [0_u8; 32];
    digest.copy_from_slice(&Sha256::digest(bytes));
    digest
}

/// The longest raw path prefix a `mount` label keeps.
///
/// The contract freezes this so the response stays bounded even when an operator registers a data
/// directory near the kernel path limit, and a truncated label keeps a digest suffix so two mounts
/// that share a long prefix stay distinct series. Presentation escaping can double a byte, so the
/// cap applies to the raw path and the rendered label is bounded by
/// [`MOUNT_LABEL_RENDERED_MAX_BYTES`].
pub const MOUNT_LABEL_MAX_BYTES: usize = 128;

/// The most bytes a rendered `mount` label occupies: two per kept path byte, plus `#` and eight hex
/// digits. The frozen body bound depends on this number, not on the raw cap.
pub const MOUNT_LABEL_RENDERED_MAX_BYTES: usize = 2 * MOUNT_LABEL_MAX_BYTES + 9;

/// The label rendered for one mount: the path itself, or a capped form with a digest suffix.
pub fn mount_label(mount: &str) -> Cow<'_, str> {
    use std::fmt::Write as _;
    if mount.len() <= MOUNT_LABEL_MAX_BYTES {
        return Cow::Borrowed(mount);
    }
    let digest = sha256_bytes(mount.as_bytes());
    let mut capped = String::with_capacity(MOUNT_LABEL_MAX_BYTES + 9);
    let mut taken = 0;
    for character in mount.chars() {
        let width = character.len_utf8();
        if taken + width > MOUNT_LABEL_MAX_BYTES {
            break;
        }
        capped.push(character);
        taken += width;
    }
    capped.push('#');
    for byte in &digest[..4] {
        let _ = write!(capped, "{byte:02x}");
    }
    Cow::Owned(capped)
}

/// Render one node's current Resource Sample as Prometheus text exposition 0.0.4.
///
/// Families appear in a fixed order, each `# TYPE` exactly once, and each family keeps its samples
/// in label order. An unreadable measurement contributes no sample at all; its capability series
/// reports `0` instead, so absence never reads as a zero utilization.
pub fn render(snapshot: Option<&ResourceSnapshot>, version: &str) -> String {
    let mut out = String::with_capacity(RENDER_CAPACITY);
    render_identity(&mut out, snapshot, version);
    if let Some(snapshot) = snapshot {
        render_capabilities(&mut out, snapshot);
        render_domain(&mut out, &snapshot.domain);
        render_runtimes(&mut out, &snapshot.runtimes);
    }
    out
}

fn render_identity(out: &mut String, snapshot: Option<&ResourceSnapshot>, version: &str) {
    family(
        out,
        "xp_metrics_info",
        "Build version of the exporting node.",
    );
    sample(out, "xp_metrics_info", &[("version", version)], 1);

    if let Some(observed_at) =
        snapshot.and_then(|snapshot| DateTime::parse_from_rfc3339(&snapshot.observed_at).ok())
    {
        family(
            out,
            "xp_metrics_sample_timestamp_seconds",
            "Unix time of the published Resource Sample.",
        );
        sample(
            out,
            "xp_metrics_sample_timestamp_seconds",
            &[],
            observed_at.timestamp(),
        );
    }

    let suspended = snapshot.is_some_and(|snapshot| snapshot.capture_state != "active");
    family(
        out,
        "xp_metrics_capture_suspended",
        "Whether durable Resource Rollup capture is suspended.",
    );
    sample(
        out,
        "xp_metrics_capture_suspended",
        &[],
        u8::from(suspended),
    );
}

fn render_capabilities(out: &mut String, snapshot: &ResourceSnapshot) {
    family(
        out,
        "xp_metrics_capability",
        "Readability of one node measurement, 0 or 1.",
    );
    let domain = &snapshot.domain;
    let readability = [
        ("cpu_busy_percent", domain.cpu_busy_percent.value.is_some()),
        (
            "cpu_iowait_percent",
            domain.cpu_iowait_percent.value.is_some(),
        ),
        ("load1", domain.load1.value.is_some()),
        (
            "memory_available_bytes",
            domain.memory_available_bytes.value.is_some(),
        ),
        ("memory_bytes", domain.memory_total_bytes.value.is_some()),
        ("swap_bytes", domain.swap_total_bytes.value.is_some()),
        ("swap_free_bytes", domain.swap_free_bytes.value.is_some()),
    ];
    for (metric, present) in readability {
        sample(
            out,
            "xp_metrics_capability",
            &[("metric", metric)],
            u8::from(present),
        );
    }
    for filesystem in ordered_filesystems(&snapshot.domain.filesystems) {
        for (metric, present) in filesystem_readability(filesystem) {
            sample(
                out,
                "xp_metrics_capability",
                &[
                    ("metric", metric),
                    ("mount", mount_label(&filesystem.mount).as_ref()),
                ],
                u8::from(present),
            );
        }
    }
}

fn render_domain(out: &mut String, domain: &DomainMetrics) {
    emit_f64(
        out,
        "xp_resource_cpu_busy_percent",
        "CPU busy percent of the Resource Domain.",
        &domain.cpu_busy_percent,
    );
    emit_f64(
        out,
        "xp_resource_cpu_iowait_percent",
        "CPU I/O wait percent of the Resource Domain.",
        &domain.cpu_iowait_percent,
    );
    emit_f64(
        out,
        "xp_resource_load1",
        "One-minute load average of the Resource Domain.",
        &domain.load1,
    );
    emit_u64(
        out,
        "xp_resource_memory_bytes",
        "Total memory of the Resource Domain.",
        &domain.memory_total_bytes,
    );
    emit_u64(
        out,
        "xp_resource_memory_available_bytes",
        "Available memory of the Resource Domain.",
        &domain.memory_available_bytes,
    );
    emit_u64(
        out,
        "xp_resource_swap_bytes",
        "Total swap of the Resource Domain.",
        &domain.swap_total_bytes,
    );
    emit_u64(
        out,
        "xp_resource_swap_free_bytes",
        "Free swap of the Resource Domain.",
        &domain.swap_free_bytes,
    );

    let filesystems = ordered_filesystems(&domain.filesystems);
    emit_filesystem_u64(
        out,
        &filesystems,
        "xp_resource_filesystem_bytes",
        "Total capacity of one filesystem.",
        |filesystem| filesystem.total_bytes,
    );
    emit_filesystem_u64(
        out,
        &filesystems,
        "xp_resource_filesystem_available_bytes",
        "Available capacity of one filesystem.",
        |filesystem| filesystem.available_bytes,
    );
    emit_filesystem_u64(
        out,
        &filesystems,
        "xp_resource_filesystem_inodes",
        "Total inodes of one filesystem.",
        |filesystem| filesystem.total_inodes,
    );
    emit_filesystem_u64(
        out,
        &filesystems,
        "xp_resource_filesystem_available_inodes",
        "Available inodes of one filesystem.",
        |filesystem| filesystem.available_inodes,
    );
}

fn render_runtimes(out: &mut String, runtimes: &[RuntimeSnapshot]) {
    let runtimes = ordered_runtimes(runtimes);

    family(
        out,
        "xp_runtime_capability",
        "Readability of one managed runtime measurement, 0 or 1.",
    );
    for runtime in &runtimes {
        for (metric, present) in runtime_readability(&runtime.metrics) {
            sample(
                out,
                "xp_runtime_capability",
                &[("role", runtime.role.as_str()), ("metric", metric)],
                u8::from(present),
            );
        }
    }

    family(
        out,
        "xp_runtime_state",
        "Managed state of one runtime role; the state label carries managed or not_managed.",
    );
    for runtime in &runtimes {
        sample(
            out,
            "xp_runtime_state",
            &[
                ("role", runtime.role.as_str()),
                ("state", runtime.state.as_str()),
            ],
            1,
        );
    }

    emit_runtime_f64(
        out,
        &runtimes,
        "xp_runtime_cpu_percent",
        "CPU percent of one managed runtime.",
        |metrics| &metrics.cpu_percent,
    );
    emit_runtime_u64(
        out,
        &runtimes,
        "xp_runtime_rss_bytes",
        "Resident set size of one managed runtime.",
        |metrics| &metrics.rss_bytes,
    );
    emit_runtime_u64(
        out,
        &runtimes,
        "xp_runtime_pss_bytes",
        "Proportional set size of one managed runtime.",
        |metrics| &metrics.pss_bytes,
    );
    emit_runtime_f64(
        out,
        &runtimes,
        "xp_runtime_read_bytes_per_second",
        "Read throughput of one managed runtime.",
        |metrics| &metrics.read_bytes_per_second,
    );
    emit_runtime_f64(
        out,
        &runtimes,
        "xp_runtime_write_bytes_per_second",
        "Write throughput of one managed runtime.",
        |metrics| &metrics.write_bytes_per_second,
    );
    emit_runtime_u64(
        out,
        &runtimes,
        "xp_runtime_fd_count",
        "Open file descriptors of one managed runtime.",
        |metrics| &metrics.fd_count,
    );
    emit_runtime_u64(
        out,
        &runtimes,
        "xp_runtime_thread_count",
        "Thread count of one managed runtime.",
        |metrics| &metrics.thread_count,
    );
}

fn filesystem_readability(filesystem: &FilesystemMetrics) -> [(&'static str, bool); 4] {
    [
        (
            "filesystem_available_bytes",
            filesystem.available_bytes.is_some(),
        ),
        (
            "filesystem_available_inodes",
            filesystem.available_inodes.is_some(),
        ),
        ("filesystem_bytes", filesystem.total_bytes.is_some()),
        ("filesystem_inodes", filesystem.total_inodes.is_some()),
    ]
}

fn runtime_readability(metrics: &RuntimeMetrics) -> [(&'static str, bool); 7] {
    [
        ("cpu_percent", metrics.cpu_percent.value.is_some()),
        ("fd_count", metrics.fd_count.value.is_some()),
        ("pss_bytes", metrics.pss_bytes.value.is_some()),
        (
            "read_bytes_per_second",
            metrics.read_bytes_per_second.value.is_some(),
        ),
        ("rss_bytes", metrics.rss_bytes.value.is_some()),
        ("thread_count", metrics.thread_count.value.is_some()),
        (
            "write_bytes_per_second",
            metrics.write_bytes_per_second.value.is_some(),
        ),
    ]
}

fn ordered_filesystems(filesystems: &[FilesystemMetrics]) -> Vec<&FilesystemMetrics> {
    let mut ordered: Vec<&FilesystemMetrics> = filesystems.iter().collect();
    ordered.sort_by(|left, right| left.mount.cmp(&right.mount));
    ordered
}

fn ordered_runtimes(runtimes: &[RuntimeSnapshot]) -> Vec<&RuntimeSnapshot> {
    let mut ordered: Vec<&RuntimeSnapshot> = runtimes.iter().collect();
    ordered.sort_by(|left, right| left.role.as_str().cmp(right.role.as_str()));
    ordered
}

fn emit_f64(out: &mut String, name: &str, help: &str, measurement: &Measurement<f64>) {
    let Some(value) = measurement.value else {
        return;
    };
    family(out, name, help);
    sample_f64(out, name, &[], value);
}

fn emit_u64(out: &mut String, name: &str, help: &str, measurement: &Measurement<u64>) {
    let Some(value) = measurement.value else {
        return;
    };
    family(out, name, help);
    sample(out, name, &[], value);
}

fn emit_filesystem_u64(
    out: &mut String,
    filesystems: &[&FilesystemMetrics],
    name: &str,
    help: &str,
    pick: impl Fn(&FilesystemMetrics) -> Option<u64>,
) {
    if !filesystems
        .iter()
        .any(|filesystem| pick(filesystem).is_some())
    {
        return;
    }
    family(out, name, help);
    for filesystem in filesystems {
        if let Some(value) = pick(filesystem) {
            sample(
                out,
                name,
                &[("mount", mount_label(&filesystem.mount).as_ref())],
                value,
            );
        }
    }
}

fn emit_runtime_f64(
    out: &mut String,
    runtimes: &[&RuntimeSnapshot],
    name: &str,
    help: &str,
    pick: impl Fn(&RuntimeMetrics) -> &Measurement<f64>,
) {
    if !runtimes
        .iter()
        .any(|runtime| pick(&runtime.metrics).value.is_some())
    {
        return;
    }
    family(out, name, help);
    for runtime in runtimes {
        if let Some(value) = pick(&runtime.metrics).value {
            sample_f64(out, name, &[("role", runtime.role.as_str())], value);
        }
    }
}

fn emit_runtime_u64(
    out: &mut String,
    runtimes: &[&RuntimeSnapshot],
    name: &str,
    help: &str,
    pick: impl Fn(&RuntimeMetrics) -> &Measurement<u64>,
) {
    if !runtimes
        .iter()
        .any(|runtime| pick(&runtime.metrics).value.is_some())
    {
        return;
    }
    family(out, name, help);
    for runtime in runtimes {
        if let Some(value) = pick(&runtime.metrics).value {
            sample(out, name, &[("role", runtime.role.as_str())], value);
        }
    }
}

pub(crate) const NODE_NAME_LABEL_MAX_BYTES: usize = 64;

pub(crate) fn bounded_node_name(value: &str) -> String {
    let mut name = String::new();
    for character in value.trim().chars() {
        if name.len() + character.len_utf8() > NODE_NAME_LABEL_MAX_BYTES {
            break;
        }
        name.push(character);
    }
    if name.is_empty() {
        "node".to_string()
    } else {
        name
    }
}

pub(crate) fn family(out: &mut String, name: &str, help: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} gauge");
}

pub(crate) fn sample<T: fmt::Display>(
    out: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    value: T,
) {
    use std::fmt::Write as _;
    sample_prefix(out, name, labels);
    let _ = writeln!(out, " {value}");
}

/// The exposition grammar spells non-finite values `NaN`, `+Inf` and `-Inf`, while Rust's
/// `Display` emits `inf`, `-inf` and `NaN`; a strict parser rejects the whole body over it.
fn sample_f64(out: &mut String, name: &str, labels: &[(&str, &str)], value: f64) {
    sample_prefix(out, name, labels);
    out.push(' ');
    push_f64(out, value);
    out.push('\n');
}

fn sample_with_timestamp<T: fmt::Display>(
    out: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    value: T,
    timestamp_ms: i64,
) {
    use std::fmt::Write as _;
    sample_prefix(out, name, labels);
    let _ = writeln!(out, " {value} {timestamp_ms}");
}

fn sample_f64_with_timestamp(
    out: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    value: f64,
    timestamp_ms: i64,
) {
    use std::fmt::Write as _;
    sample_prefix(out, name, labels);
    out.push(' ');
    push_f64(out, value);
    let _ = writeln!(out, " {timestamp_ms}");
}

fn push_f64(out: &mut String, value: f64) {
    use std::fmt::Write as _;
    if value.is_nan() {
        out.push_str("NaN");
    } else if value.is_infinite() {
        out.push_str(if value.is_sign_positive() {
            "+Inf"
        } else {
            "-Inf"
        });
    } else if value.abs() >= MAX_PLAIN_F64 || (value != 0.0 && value.abs() < MIN_PLAIN_F64) {
        // Plain decimal would print up to 309 digits in either tail and blow the body bound.
        let _ = write!(out, "{value:e}");
    } else {
        let _ = write!(out, "{value}");
    }
}

fn sample_prefix(out: &mut String, name: &str, labels: &[(&str, &str)]) {
    out.push_str(name);
    if !labels.is_empty() {
        out.push('{');
        for (index, (key, label)) in labels.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(key);
            out.push_str("=\"");
            push_escaped(out, label);
            out.push('"');
        }
        out.push('}');
    }
}

fn push_escaped(out: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
}

/// One scrape target group as consumed by Prometheus `http_sd_configs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScrapeTargetGroup {
    pub targets: Vec<String>,
    pub labels: BTreeMap<String, String>,
}

/// Build the cluster scrape target directory from membership facts only.
///
/// A node is advertised when it has a DesiredState record, a registered HTTPS `api_base_url` and
/// the publication capability. Eligibility is never a liveness claim: no probe runs here. An
/// address shared by two nodes is dropped whole, because silently merging them would attribute one
/// node's samples to the other.
pub fn scrape_targets(
    nodes: &[Node],
    capability_report: impl Fn(&str) -> Option<NodeCapabilityReport>,
    cluster_id: &str,
) -> Vec<ScrapeTargetGroup> {
    let mut addresses: BTreeMap<String, Vec<&Node>> = BTreeMap::new();
    for node in nodes {
        if !capability_report(&node.node_id)
            .is_some_and(|report| report.supports(METRICS_SCRAPE_CAPABILITY))
        {
            continue;
        }
        let Some(address) = target_address(&node.api_base_url) else {
            continue;
        };
        addresses.entry(address).or_default().push(node);
    }

    let mut groups = Vec::with_capacity(addresses.len());
    for (address, node_refs) in addresses {
        if node_refs.len() > 1 {
            tracing::warn!(
                address = %address,
                nodes = node_refs.len(),
                "dropping duplicated metrics scrape address"
            );
            continue;
        }
        let node = node_refs[0];
        let report = capability_report(&node.node_id);
        let supports_history = report
            .as_ref()
            .is_some_and(|report| report.supports(HISTORY_METRICS_SCRAPE_CAPABILITY));
        let mut paths = vec![METRICS_PATH];
        if supports_history {
            paths.extend([ENDPOINT_METRICS_PATH, MONITOR_METRICS_PATH]);
        }
        for path in paths {
            let mut labels = BTreeMap::new();
            labels.insert("__metrics_path__".to_string(), path.to_string());
            labels.insert("__scheme__".to_string(), "https".to_string());
            labels.insert("cluster".to_string(), cluster_id.to_string());
            labels.insert("metrics_path".to_string(), path.to_string());
            labels.insert("node".to_string(), node.node_id.clone());
            labels.insert("node_name".to_string(), bounded_node_name(&node.node_name));
            groups.push(ScrapeTargetGroup {
                targets: vec![address.clone()],
                labels,
            });
        }
    }
    groups.sort_by(|left, right| {
        left.labels["node"]
            .cmp(&right.labels["node"])
            .then_with(|| left.labels["__metrics_path__"].cmp(&right.labels["__metrics_path__"]))
    });
    groups
}

fn target_address(api_base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(api_base_url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    let rendered = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let port = url.port().unwrap_or(TARGET_PORT);
    Some(format!("{rendered}:{port}"))
}

#[cfg(test)]
#[path = "metrics_publication_tests.rs"]
mod tests;
