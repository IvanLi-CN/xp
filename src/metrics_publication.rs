//! Bounded read-only publication of one node's current Resource Sample.
//!
//! The exporter serves exactly one point-in-time reading: trend, rate and retention stay with the
//! collector, while Resource Monitoring keeps owning sampling, Rollups and the History Repository.
//! Rendering reads only the in-process snapshot, so a scrape never touches SQLite, history
//! delivery, Mesh or a new sample.

use std::{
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

pub const METRICS_SCRAPE_CAPABILITY: &str = "admin.metrics-scrape-v1";
pub const METRICS_PATH: &str = "/api/metrics";
pub const METRICS_TARGETS_PATH: &str = "/api/metrics/targets";

const TARGET_PORT: u16 = 443;
const DIGEST_CACHE_TTL: Duration = Duration::from_secs(60);
const DIGEST_CACHE_CAPACITY: usize = 4;
const RENDER_CAPACITY: usize = 4096;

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
    let digest = sha256_bytes(token.as_bytes());
    if SCRAPE_CACHE.is_cached(&digest, Instant::now()) {
        return ScrapeAuthOutcome::Allowed;
    }
    match verifier.verify(token, expected.clone()).await {
        Ok(true) => {
            SCRAPE_CACHE.remember(digest, Instant::now());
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
        "Readability of one Resource Domain measurement, 0 or 1.",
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
        ("swap_free_bytes", domain.swap_free_bytes.value.is_some()),
        ("swap_bytes", domain.swap_total_bytes.value.is_some()),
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
                &[("metric", metric), ("mount", filesystem.mount.as_str())],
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
        "Whether one managed runtime role is managed on this node.",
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
    sample(out, name, &[], value);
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
            sample(out, name, &[("mount", filesystem.mount.as_str())], value);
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
            sample(out, name, &[("role", runtime.role.as_str())], value);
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

fn family(out: &mut String, name: &str, help: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} gauge");
}

fn sample<T: fmt::Display>(out: &mut String, name: &str, labels: &[(&str, &str)], value: T) {
    use std::fmt::Write as _;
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
    let _ = writeln!(out, " {value}");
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
        let mut labels = BTreeMap::new();
        labels.insert("__metrics_path__".to_string(), METRICS_PATH.to_string());
        labels.insert("__scheme__".to_string(), "https".to_string());
        labels.insert("cluster".to_string(), cluster_id.to_string());
        labels.insert("node".to_string(), node.node_id.clone());
        groups.push(ScrapeTargetGroup {
            targets: vec![address],
            labels,
        });
    }
    groups.sort_by(|left, right| left.labels["node"].cmp(&right.labels["node"]));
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
mod tests {
    use super::*;
    use crate::resource_monitoring::{Capability, DomainMetrics, ResourceDomain};

    fn measurement<T>(value: Option<T>) -> Measurement<T> {
        match value {
            Some(value) => Measurement::supported(value),
            None => Measurement::unsupported("not_sampled"),
        }
    }

    fn readable_filesystem(mount: &str) -> FilesystemMetrics {
        let total = xp_test_fixtures::traffic_bytes();
        FilesystemMetrics {
            mount: mount.to_string(),
            capability: Capability::Supported,
            total_bytes: Some(xp_test_fixtures::traffic_bytes()),
            available_bytes: Some(total / 2),
            used_percent: Some(50.0),
            total_inodes: Some(total / 4),
            available_inodes: Some(total / 8),
            used_inode_percent: Some(50.0),
            reason_code: None,
        }
    }

    fn unreadable_filesystem(mount: &str) -> FilesystemMetrics {
        FilesystemMetrics {
            mount: mount.to_string(),
            capability: Capability::Partial,
            total_bytes: xp_test_fixtures::none(),
            available_bytes: xp_test_fixtures::none(),
            used_percent: None,
            total_inodes: xp_test_fixtures::none(),
            available_inodes: xp_test_fixtures::none(),
            used_inode_percent: None,
            reason_code: Some("not_supported".to_string()),
        }
    }

    fn runtime(
        role: crate::resource_monitoring::ResourceRole,
        pss: Option<u64>,
    ) -> RuntimeSnapshot {
        RuntimeSnapshot {
            role,
            state: "managed".to_string(),
            capability: Capability::Supported,
            metrics: RuntimeMetrics {
                cpu_percent: measurement(Some(1.5)),
                rss_bytes: measurement(Some(21_495_808)),
                pss_bytes: measurement(pss),
                read_bytes_per_second: measurement(Some(0.0)),
                write_bytes_per_second: measurement(Some(0.0)),
                fd_count: measurement(Some(64)),
                thread_count: measurement(Some(9)),
            },
        }
    }

    fn snapshot() -> ResourceSnapshot {
        use crate::resource_monitoring::ResourceRole;
        ResourceSnapshot {
            node_id: xp_test_fixtures::primary_node_id().to_string(),
            observed_at: xp_test_fixtures::baseline_timestamp().to_string(),
            resource_domain: ResourceDomain::Host,
            capture_state: "active".to_string(),
            capability: Capability::Supported,
            domain: DomainMetrics {
                cpu_busy_percent: measurement(Some(3.5)),
                cpu_iowait_percent: measurement(Some(0.0)),
                load1: measurement(Some(0.5)),
                memory_total_bytes: measurement(Some(8_589_934_592)),
                memory_available_bytes: measurement(Some(4_294_967_296)),
                swap_total_bytes: measurement(Some(0)),
                swap_free_bytes: measurement(Some(0)),
                filesystems: vec![
                    readable_filesystem("/"),
                    unreadable_filesystem("/var/lib/xp"),
                ],
            },
            runtimes: vec![
                runtime(ResourceRole::Cloudflared, Some(8_388_608)),
                runtime(ResourceRole::Xp, Some(16_777_216)),
                runtime(ResourceRole::Xray, None),
            ],
        }
    }

    fn family_count(body: &str, name: &str) -> usize {
        body.lines()
            .filter(|line| line.starts_with("# TYPE ") && line.contains(name))
            .count()
    }

    #[test]
    fn missing_measurement_is_omitted_and_reported_by_capability() {
        let body = render(Some(&snapshot()), xp_test_fixtures::release_tag());
        assert!(!body.contains("xp_runtime_pss_bytes{role=\"xray\"}"));
        assert!(body.contains("xp_runtime_capability{role=\"xray\",metric=\"pss_bytes\"} 0"));
        assert!(body.contains("xp_runtime_capability{role=\"xp\",metric=\"pss_bytes\"} 1"));
    }

    #[test]
    fn readable_zero_is_published_distinct_from_absence() {
        let body = render(Some(&snapshot()), xp_test_fixtures::release_tag());
        assert!(body.contains("xp_resource_swap_bytes 0\n"));
        assert!(body.contains("xp_resource_cpu_iowait_percent 0\n"));
        // An unreadable filesystem keeps its capability series at zero and publishes no value.
        assert!(body.contains(
            "xp_metrics_capability{metric=\"filesystem_bytes\",mount=\"/var/lib/xp\"} 0"
        ));
        assert!(!body.contains("xp_resource_filesystem_bytes{mount=\"/var/lib/xp\"}"));
        assert!(body.contains(&format!(
            "xp_resource_filesystem_bytes{{mount=\"/\"}} {}\n",
            xp_test_fixtures::traffic_bytes()
        )));
    }

    #[test]
    fn submission_without_snapshot_publishes_identity_only() {
        let body = render(None, xp_test_fixtures::release_tag());
        assert!(body.contains(&format!(
            "xp_metrics_info{{version=\"{}\"}} 1",
            xp_test_fixtures::release_tag()
        )));
        assert!(body.contains("xp_metrics_capture_suspended 0\n"));
        assert!(!body.contains("xp_metrics_sample_timestamp_seconds"));
        assert!(!body.contains("xp_metrics_capability"));
        assert!(!body.contains("xp_resource_"));
        assert!(!body.contains("xp_runtime_"));
    }

    #[test]
    fn families_are_ordered_and_declared_once() {
        let body = render(Some(&snapshot()), xp_test_fixtures::release_tag());
        for name in [
            "xp_metrics_info",
            "xp_metrics_sample_timestamp_seconds",
            "xp_metrics_capture_suspended",
            "xp_metrics_capability",
            "xp_resource_cpu_busy_percent",
            "xp_runtime_capability",
            "xp_runtime_state",
            "xp_runtime_rss_bytes",
        ] {
            assert_eq!(family_count(&body, name), 1, "{name} type declarations");
        }
        let order = [
            "xp_metrics_info",
            "xp_metrics_sample_timestamp_seconds",
            "xp_metrics_capture_suspended",
            "xp_runtime_capability",
            "xp_runtime_state",
        ];
        let mut last = 0;
        for name in order {
            let at = body.find(&format!("# TYPE {name} ")).expect(name);
            assert!(at >= last, "{name} out of order");
            last = at;
        }
        let expected = DateTime::parse_from_rfc3339(xp_test_fixtures::baseline_timestamp())
            .unwrap()
            .timestamp();
        assert!(body.contains(&format!("xp_metrics_sample_timestamp_seconds {expected}\n")));
    }

    #[test]
    fn capability_names_are_family_suffixes() {
        let body = render(Some(&snapshot()), xp_test_fixtures::release_tag());
        let families: Vec<&str> = body
            .lines()
            .filter_map(|line| line.strip_prefix("# TYPE "))
            .filter_map(|line| line.split(' ').next())
            .filter(|name| !name.starts_with("xp_metrics_"))
            .collect();
        for line in body.lines().filter(|line| !line.starts_with('#')) {
            let Some((name, rest)) = line.split_once('{') else {
                continue;
            };
            if !name.ends_with("_capability") {
                continue;
            }
            let metric = rest
                .split("metric=\"")
                .nth(1)
                .and_then(|tail| tail.split('"').next())
                .expect("capability series carries a metric label");
            assert!(
                families.iter().any(|family| family.ends_with(metric)),
                "{metric} has no metric family"
            );
        }
    }

    #[test]
    fn label_values_are_escaped() {
        let mut body = snapshot();
        let mount = "/mnt/q\"uote\\path";
        body.domain.filesystems = vec![readable_filesystem(mount)];
        let rendered = render(Some(&body), xp_test_fixtures::release_tag());
        assert!(rendered.contains("mount=\"/mnt/q\\\"uote\\\\path\""));
        let mut direct = String::new();
        push_escaped(&mut direct, "a\nb");
        assert_eq!(direct, "a\\nb");
    }

    #[test]
    fn worst_case_stays_within_the_published_bound() {
        use crate::resource_monitoring::ResourceRole;
        let mut body = snapshot();
        body.runtimes = ResourceRole::ALL
            .into_iter()
            .map(|role| runtime(role, Some(1_024)))
            .collect();
        body.domain.filesystems =
            vec![readable_filesystem("/"), readable_filesystem("/var/lib/xp")];
        let rendered = render(Some(&body), xp_test_fixtures::release_tag());
        let samples = rendered
            .lines()
            .filter(|line| !line.starts_with('#') && !line.is_empty())
            .count();
        assert!(samples <= 128, "{samples} samples");
        assert!(rendered.len() <= 12 * 1024, "{} bytes", rendered.len());
    }

    fn primary_node() -> Node {
        Node {
            node_id: xp_test_fixtures::primary_node_id().to_string(),
            node_name: xp_test_fixtures::primary_node_name().to_string(),
            access_host: xp_test_fixtures::primary_host().to_string(),
            api_base_url: xp_test_fixtures::primary_api_url().to_string(),
            quota_limit_bytes: 0,
            quota_reset: crate::domain::NodeQuotaReset::default(),
        }
    }

    fn secondary_node() -> Node {
        Node {
            node_id: xp_test_fixtures::secondary_node_id().to_string(),
            node_name: xp_test_fixtures::secondary_node_name().to_string(),
            access_host: xp_test_fixtures::secondary_host().to_string(),
            api_base_url: xp_test_fixtures::secondary_api_url().to_string(),
            quota_limit_bytes: 0,
            quota_reset: crate::domain::NodeQuotaReset::default(),
        }
    }

    fn tertiary_node() -> Node {
        Node {
            node_id: xp_test_fixtures::tertiary_node_id().to_string(),
            node_name: xp_test_fixtures::tertiary_node_name().to_string(),
            access_host: xp_test_fixtures::tertiary_host().to_string(),
            api_base_url: xp_test_fixtures::tertiary_api_url().to_string(),
            quota_limit_bytes: 0,
            quota_reset: crate::domain::NodeQuotaReset::default(),
        }
    }

    fn report(capabilities: &[&str]) -> NodeCapabilityReport {
        NodeCapabilityReport::new(
            "3.48.0",
            capabilities.iter().map(|cap| cap.to_string()).collect(),
            "2026-12-15T10:00:00Z".to_string(),
        )
    }

    #[test]
    fn target_directory_filters_by_capability() {
        let nodes = vec![primary_node(), secondary_node(), tertiary_node()];
        let groups = scrape_targets(
            &nodes,
            |node_id| {
                if node_id == xp_test_fixtures::secondary_node_id() {
                    Some(report(&["admin.nodes"]))
                } else {
                    Some(report(&[METRICS_SCRAPE_CAPABILITY]))
                }
            },
            xp_test_fixtures::primary_cluster_id(),
        );
        assert_eq!(
            groups
                .iter()
                .map(|group| group.labels["node"].as_str())
                .collect::<Vec<_>>(),
            vec![
                xp_test_fixtures::primary_node_id(),
                xp_test_fixtures::tertiary_node_id()
            ]
        );
        assert_eq!(
            groups[0].targets,
            vec![format!(
                "{}:{}",
                xp_test_fixtures::primary_host(),
                TARGET_PORT
            )]
        );
        assert_eq!(groups[0].labels["__scheme__"], "https");
        assert_eq!(groups[0].labels["__metrics_path__"], METRICS_PATH);
        assert_eq!(
            groups[0].labels["cluster"],
            xp_test_fixtures::primary_cluster_id()
        );
        assert_eq!(
            groups[0].labels["node"],
            xp_test_fixtures::primary_node_id()
        );
    }

    #[test]
    fn duplicated_address_is_dropped_whole() {
        let mut duplicated = secondary_node();
        duplicated.api_base_url = xp_test_fixtures::primary_api_url().to_string();
        let nodes = vec![primary_node(), duplicated, tertiary_node()];
        let groups = scrape_targets(
            &nodes,
            |_| Some(report(&[METRICS_SCRAPE_CAPABILITY])),
            xp_test_fixtures::primary_cluster_id(),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].labels["node"],
            xp_test_fixtures::tertiary_node_id()
        );
    }

    #[test]
    fn ipv6_targets_are_bracketed() {
        assert_eq!(
            target_address("https://[2001:db8::1]:8443").as_deref(),
            Some("[2001:db8::1]:8443")
        );
        assert_eq!(
            target_address("https://example.com:8443").as_deref(),
            Some("example.com:8443")
        );
        assert_eq!(
            target_address("https://example.com").as_deref(),
            Some("example.com:443")
        );
        assert_eq!(target_address("not a url"), None);
    }

    #[test]
    fn non_https_addresses_are_not_targets() {
        let plain_http = format!("http://{}", xp_test_fixtures::primary_host());
        assert_eq!(target_address(&plain_http), None);
        let plain_port = format!("{}:62416", xp_test_fixtures::primary_host());
        assert_eq!(target_address(&plain_port), None);
    }

    #[test]
    fn digest_cache_expires_after_the_documented_window() {
        let cache = MetricsScrapeCache::default();
        let digest = sha256_bytes(b"scrape-token");
        let now = Instant::now();
        cache.remember(digest, now);
        assert!(cache.is_cached(&digest, now + Duration::from_secs(59)));
        assert!(!cache.is_cached(&digest, now + DIGEST_CACHE_TTL));
        assert!(!cache.is_cached(&sha256_bytes(b"other"), now));
    }

    #[test]
    fn digest_cache_keeps_a_fixed_capacity() {
        let cache = MetricsScrapeCache::default();
        let now = Instant::now();
        for index in 0..DIGEST_CACHE_CAPACITY + 2 {
            cache.remember(sha256_bytes(&[index as u8]), now);
        }
        let entries = cache.entries.lock().unwrap();
        assert_eq!(entries.len(), DIGEST_CACHE_CAPACITY);
        assert_eq!(
            entries.last().unwrap().digest,
            sha256_bytes(&[(DIGEST_CACHE_CAPACITY + 1) as u8])
        );
    }
}
