//! Tests for the bounded metrics publication renderer and scrape authorization.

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

fn runtime(role: crate::resource_monitoring::ResourceRole, pss: Option<u64>) -> RuntimeSnapshot {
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
            swap_total_bytes: measurement(Some(2_147_483_648)),
            swap_free_bytes: measurement(Some(1_073_741_824)),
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
fn suspended_capture_is_reported_as_one() {
    let mut body = snapshot();
    body.capture_state = "suspended".to_string();
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    assert!(rendered.contains("xp_metrics_capture_suspended 1\n"));
}

#[test]
fn an_unreadable_domain_measurement_publishes_no_family() {
    let mut body = snapshot();
    body.domain.memory_available_bytes = measurement(xp_test_fixtures::none());
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    assert!(rendered.contains("xp_metrics_capability{metric=\"memory_available_bytes\"} 0"));
    assert!(!rendered.contains("xp_resource_memory_available_bytes"));
    // The sibling measurement stays readable, so the family list is not simply dropped.
    assert!(rendered.contains("xp_resource_memory_bytes 8589934592\n"));
}

#[test]
fn a_padded_copy_of_the_admin_hash_is_still_a_copy() {
    let hash = xp_test_fixtures::tertiary_endpoint_tag();
    assert!(crate::config::duplicates_admin_hash(
        &format!("  {hash}\n"),
        hash
    ));
    assert!(crate::config::duplicates_admin_hash(
        hash,
        &format!(" {hash} ")
    ));
    assert!(!crate::config::duplicates_admin_hash("", ""));
    assert!(!crate::config::duplicates_admin_hash(hash, ""));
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
    // Distinct swap values, so a swapped pair cannot pass unnoticed.
    assert!(body.contains("xp_resource_swap_bytes 2147483648\n"));
    assert!(body.contains("xp_resource_swap_free_bytes 1073741824\n"));
    assert!(body.contains("xp_resource_cpu_iowait_percent 0\n"));
    // An unreadable filesystem keeps its capability series at zero and publishes no value.
    assert!(
        body.contains("xp_metrics_capability{metric=\"filesystem_bytes\",mount=\"/var/lib/xp\"} 0")
    );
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
fn series_count_is_bounded_whatever_the_mount_length() {
    let short = render(Some(&snapshot()), xp_test_fixtures::release_tag());
    let long_mount = format!("/{}", "x".repeat(512));
    let mut body = snapshot();
    body.domain.filesystems = vec![readable_filesystem("/"), readable_filesystem(&long_mount)];
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());

    // The contract bounds the series count structurally and the body by the mount path, so a long
    // data directory must not change cardinality while it does grow the response.
    let samples = rendered
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .count();
    assert!(samples <= 128, "{samples} samples");
    // Eight rows carry the label (four capability, four value), so growth tracks its length.
    assert!(
        rendered.len() > short.len() + 8 * 500,
        "{} vs {} bytes",
        rendered.len(),
        short.len()
    );
}

#[test]
fn worst_case_stays_within_the_published_bound() {
    use crate::resource_monitoring::ResourceRole;
    let mut body = snapshot();
    body.runtimes = ResourceRole::ALL
        .into_iter()
        .map(|role| runtime(role, Some(1_024)))
        .collect();
    body.domain.filesystems = vec![readable_filesystem("/"), readable_filesystem("/var/lib/xp")];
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
fn a_node_without_an_origin_is_not_a_target() {
    // A node with no registered api_base_url has no scrape address, so scrape_targets skips it
    // here rather than advertising an unreachable target.
    assert_eq!(target_address(""), None);
    assert_eq!(target_address("   "), None);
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

#[test]
fn label_names_stay_within_the_bounded_set() {
    use crate::resource_monitoring::ResourceRole;

    const ALLOWED: [&str; 5] = ["version", "role", "mount", "state", "metric"];
    let mut body = snapshot();
    body.runtimes = ResourceRole::ALL
        .into_iter()
        .map(|role| runtime(role, Some(1_024)))
        .collect();
    body.domain.filesystems = vec![readable_filesystem("/"), readable_filesystem("/var/lib/xp")];
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    for line in rendered.lines().filter(|line| !line.starts_with('#')) {
        let Some((_, rest)) = line.split_once('{') else {
            continue;
        };
        let labels = rest.split('}').next().expect("label block");
        for pair in labels.split(',') {
            let key = pair.split('=').next().expect("label key");
            assert!(ALLOWED.contains(&key), "unbounded label {key} in {line}");
        }
    }
}

#[tokio::test]
async fn a_cached_token_short_circuits_and_a_busy_gate_never_allows() {
    use crate::admin_token::hash_admin_token_argon2id;

    let cache = MetricsScrapeCache::default();
    let token = "scrape-cache-probe-0123456789abcdef";
    let expected = hash_admin_token_argon2id(token).expect("hash");
    let verifier = AdminTokenVerifier::with_wait_timeout(Duration::from_millis(20));

    assert_eq!(
        authorize_scrape_with(&cache, &expected, token.to_owned(), &verifier).await,
        ScrapeAuthOutcome::Allowed
    );

    let _held = verifier.hold_permit().await;
    assert_eq!(
        authorize_scrape_with(&cache, &expected, token.to_owned(), &verifier).await,
        ScrapeAuthOutcome::Allowed,
        "a cached digest must not wait on the gate"
    );
    assert_eq!(
        authorize_scrape_with(
            &cache,
            &expected,
            "uncached-token-0123456789abcdef".to_owned(),
            &verifier
        )
        .await,
        ScrapeAuthOutcome::Busy,
        "a busy gate must fail closed"
    );
}

#[tokio::test]
async fn a_rejected_token_is_never_remembered() {
    use crate::admin_token::hash_admin_token_argon2id;

    let cache = MetricsScrapeCache::default();
    let expected = hash_admin_token_argon2id("scrape-cache-probe-0123456789abcdef").expect("hash");
    let verifier = AdminTokenVerifier::with_wait_timeout(Duration::from_millis(50));
    let wrong = "wrong-token-0123456789abcdef".to_owned();

    // Caching a failure would allowlist the wrong token for the whole TTL.
    for attempt in 0..2 {
        assert_eq!(
            authorize_scrape_with(&cache, &expected, wrong.clone(), &verifier).await,
            ScrapeAuthOutcome::Rejected,
            "attempt {attempt}"
        );
    }
}
