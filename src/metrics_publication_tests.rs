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
            read_bytes_per_second: measurement(Some(1_024.0)),
            write_bytes_per_second: measurement(Some(2_048.0)),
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

fn sample_count(body: &str) -> usize {
    body.lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .count()
}

#[test]
fn every_domain_capability_row_tracks_its_own_measurement() {
    type ClearDomain = fn(&mut DomainMetrics);
    let rows: [(&str, ClearDomain); 7] = [
        ("cpu_busy_percent", |domain| {
            domain.cpu_busy_percent = measurement(None::<f64>);
        }),
        ("cpu_iowait_percent", |domain| {
            domain.cpu_iowait_percent = measurement(None::<f64>);
        }),
        ("load1", |domain| {
            domain.load1 = measurement(None::<f64>);
        }),
        ("memory_available_bytes", |domain| {
            domain.memory_available_bytes = measurement(None::<u64>);
        }),
        ("memory_bytes", |domain| {
            domain.memory_total_bytes = measurement(None::<u64>);
        }),
        ("swap_bytes", |domain| {
            domain.swap_total_bytes = measurement(None::<u64>);
        }),
        ("swap_free_bytes", |domain| {
            domain.swap_free_bytes = measurement(None::<u64>);
        }),
    ];
    for (cleared, clear) in rows {
        let mut body = snapshot();
        clear(&mut body.domain);
        let rendered = render(Some(&body), xp_test_fixtures::release_tag());
        for (metric, _) in rows {
            let expected = u8::from(metric != cleared);
            let line = format!("xp_metrics_capability{{metric=\"{metric}\"}} {expected}\n");
            assert!(
                rendered.contains(&line),
                "cleared {cleared}: missing {line}"
            );
        }
        assert!(
            !rendered.contains(&format!("# TYPE xp_resource_{cleared} ")),
            "cleared {cleared}: the value family is still declared"
        );
    }
}

#[test]
fn every_runtime_capability_row_tracks_its_own_measurement() {
    use crate::resource_monitoring::ResourceRole;
    type ClearRuntime = fn(&mut RuntimeMetrics);
    let rows: [(&str, ClearRuntime); 7] = [
        ("cpu_percent", |metrics| {
            metrics.cpu_percent = measurement(None::<f64>);
        }),
        ("fd_count", |metrics| {
            metrics.fd_count = measurement(None::<u64>);
        }),
        ("pss_bytes", |metrics| {
            metrics.pss_bytes = measurement(None::<u64>);
        }),
        ("read_bytes_per_second", |metrics| {
            metrics.read_bytes_per_second = measurement(None::<f64>);
        }),
        ("rss_bytes", |metrics| {
            metrics.rss_bytes = measurement(None::<u64>);
        }),
        ("thread_count", |metrics| {
            metrics.thread_count = measurement(None::<u64>);
        }),
        ("write_bytes_per_second", |metrics| {
            metrics.write_bytes_per_second = measurement(None::<f64>);
        }),
    ];
    for (cleared, clear) in rows {
        let mut entry = runtime(ResourceRole::Xp, Some(16_777_216));
        clear(&mut entry.metrics);
        let mut body = snapshot();
        body.runtimes = vec![entry];
        let rendered = render(Some(&body), xp_test_fixtures::release_tag());
        for (metric, _) in rows {
            let expected = u8::from(metric != cleared);
            let line =
                format!("xp_runtime_capability{{role=\"xp\",metric=\"{metric}\"}} {expected}\n");
            assert!(
                rendered.contains(&line),
                "cleared {cleared}: missing {line}"
            );
        }
        assert!(
            !rendered.contains(&format!("# TYPE xp_runtime_{cleared} ")),
            "cleared {cleared}: the value family is still declared"
        );
    }
}

#[test]
fn every_filesystem_capability_row_tracks_its_own_measurement() {
    type ClearFilesystem = fn(&mut FilesystemMetrics);
    let rows: [(&str, ClearFilesystem); 4] = [
        ("filesystem_available_bytes", |filesystem| {
            filesystem.available_bytes = None;
        }),
        ("filesystem_available_inodes", |filesystem| {
            filesystem.available_inodes = None;
        }),
        ("filesystem_bytes", |filesystem| {
            filesystem.total_bytes = None;
        }),
        ("filesystem_inodes", |filesystem| {
            filesystem.total_inodes = None;
        }),
    ];
    for (cleared, clear) in rows {
        let mut filesystem = readable_filesystem("/data");
        clear(&mut filesystem);
        let mut body = snapshot();
        body.domain.filesystems = vec![filesystem];
        let rendered = render(Some(&body), xp_test_fixtures::release_tag());
        for (metric, _) in rows {
            let expected = u8::from(metric != cleared);
            let line = format!(
                "xp_metrics_capability{{metric=\"{metric}\",mount=\"/data\"}} {expected}\n"
            );
            assert!(
                rendered.contains(&line),
                "cleared {cleared}: missing {line}"
            );
        }
        assert!(
            !rendered.contains(&format!("# TYPE xp_resource_{cleared} ")),
            "cleared {cleared}: the value family is still declared"
        );
    }
}

#[test]
fn non_finite_measurements_use_the_exposition_spelling() {
    use crate::resource_monitoring::ResourceRole;
    let mut body = snapshot();
    body.domain.cpu_busy_percent = measurement(Some(f64::INFINITY));
    body.domain.cpu_iowait_percent = measurement(Some(f64::NEG_INFINITY));
    body.domain.load1 = measurement(Some(f64::NAN));
    let mut entry = runtime(ResourceRole::Xp, Some(16_777_216));
    entry.metrics.cpu_percent = measurement(Some(f64::NEG_INFINITY));
    body.runtimes = vec![entry];
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    assert!(rendered.contains("xp_resource_cpu_busy_percent +Inf\n"));
    assert!(rendered.contains("xp_resource_cpu_iowait_percent -Inf\n"));
    assert!(rendered.contains("xp_resource_load1 NaN\n"));
    assert!(rendered.contains("xp_runtime_cpu_percent{role=\"xp\"} -Inf\n"));
    assert!(!rendered.contains(" inf\n"), "Rust spelling leaked");
    assert!(!rendered.contains(" -inf\n"), "Rust spelling leaked");
}

#[test]
fn suspended_capture_is_reported_as_one() {
    let mut body = snapshot();
    body.capture_state = "suspended".to_string();
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    assert!(rendered.contains("xp_metrics_capture_suspended 1\n"));
}

#[test]
fn an_active_capture_is_reported_as_zero() {
    // The fixture's capture state is active. A regression that reported "has a snapshot" would
    // still answer 1 for the suspended case and 0 for no snapshot at all, so only this pins the
    // active reading.
    let rendered = render(Some(&snapshot()), xp_test_fixtures::release_tag());
    assert!(rendered.contains("xp_metrics_capture_suspended 0\n"));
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
fn runtime_and_filesystem_samples_carry_their_own_measurement() {
    let body = render(Some(&snapshot()), xp_test_fixtures::release_tag());
    for expected in [
        "xp_runtime_rss_bytes{role=\"xp\"} 21495808\n",
        "xp_runtime_pss_bytes{role=\"xp\"} 16777216\n",
        "xp_runtime_cpu_percent{role=\"xp\"} 1.5\n",
        "xp_runtime_read_bytes_per_second{role=\"xp\"} 1024\n",
        "xp_runtime_write_bytes_per_second{role=\"xp\"} 2048\n",
        "xp_runtime_fd_count{role=\"xp\"} 64\n",
        "xp_runtime_thread_count{role=\"xp\"} 9\n",
    ] {
        assert!(body.contains(expected), "missing {expected}");
    }
    let total = xp_test_fixtures::traffic_bytes();
    for expected in [
        format!("xp_resource_filesystem_bytes{{mount=\"/\"}} {total}\n"),
        format!(
            "xp_resource_filesystem_available_bytes{{mount=\"/\"}} {}\n",
            total / 2
        ),
        format!(
            "xp_resource_filesystem_inodes{{mount=\"/\"}} {}\n",
            total / 4
        ),
        format!(
            "xp_resource_filesystem_available_inodes{{mount=\"/\"}} {}\n",
            total / 8
        ),
    ] {
        assert!(body.contains(&expected), "missing {expected}");
    }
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
    // The contract freezes the whole order, so the declared names are compared in sequence: a
    // reordering or a duplicated `# TYPE` fails here rather than passing on a subset.
    let declared: Vec<&str> = body
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE "))
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(
        declared,
        [
            "xp_metrics_info",
            "xp_metrics_sample_timestamp_seconds",
            "xp_metrics_capture_suspended",
            "xp_metrics_capability",
            "xp_resource_cpu_busy_percent",
            "xp_resource_cpu_iowait_percent",
            "xp_resource_load1",
            "xp_resource_memory_bytes",
            "xp_resource_memory_available_bytes",
            "xp_resource_swap_bytes",
            "xp_resource_swap_free_bytes",
            "xp_resource_filesystem_bytes",
            "xp_resource_filesystem_available_bytes",
            "xp_resource_filesystem_inodes",
            "xp_resource_filesystem_available_inodes",
            "xp_runtime_capability",
            "xp_runtime_state",
            "xp_runtime_cpu_percent",
            "xp_runtime_rss_bytes",
            "xp_runtime_pss_bytes",
            "xp_runtime_read_bytes_per_second",
            "xp_runtime_write_bytes_per_second",
            "xp_runtime_fd_count",
            "xp_runtime_thread_count",
        ]
    );
    let expected = DateTime::parse_from_rfc3339(xp_test_fixtures::baseline_timestamp())
        .unwrap()
        .timestamp();
    assert!(body.contains(&format!("xp_metrics_sample_timestamp_seconds {expected}\n")));
    for role in ["cloudflared", "xray", "xp"] {
        let line = format!("xp_runtime_state{{role=\"{role}\",state=\"managed\"}} 1\n");
        assert!(body.contains(&line), "missing {line}");
    }
}

#[test]
fn a_not_managed_runtime_reports_its_own_state() {
    let mut body = snapshot();
    body.runtimes = vec![RuntimeSnapshot {
        state: "not_managed".to_string(),
        ..runtime(crate::resource_monitoring::ResourceRole::Xp, Some(1_024))
    }];
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    assert!(rendered.contains("xp_runtime_state{role=\"xp\",state=\"not_managed\"} 1\n"));
    assert!(!rendered.contains("state=\"managed\""));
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
    // Below the frozen cap, so the label is the path itself and the body tracks its length.
    let long_mount = format!("/{}", "x".repeat(120));
    // Same shape on both sides: one readable filesystem each, so only the mount string differs.
    let mut control = snapshot();
    control.domain.filesystems = vec![readable_filesystem("/"), readable_filesystem("/data")];
    control.runtimes.clear();
    let mut long = snapshot();
    long.domain.filesystems = vec![readable_filesystem("/"), readable_filesystem(&long_mount)];
    long.runtimes.clear();
    let control_body = render(Some(&control), xp_test_fixtures::release_tag());
    let long_body = render(Some(&long), xp_test_fixtures::release_tag());

    // The contract bounds the series count structurally and the body by the mount path, so a long
    // data directory must not change cardinality while it does grow the response.
    assert_eq!(sample_count(&control_body), sample_count(&long_body));
    // Eight rows carry the label (four capability, four value), so growth tracks its length.
    assert!(
        long_body.len() > control_body.len() + 8 * 100,
        "{} vs {} bytes",
        long_body.len(),
        control_body.len()
    );
}

#[test]
fn a_mount_longer_than_the_cap_is_capped_and_still_distinct() {
    let shared = "x".repeat(400);
    let first = format!("/{shared}-one");
    let second = format!("/{shared}-two");
    let mut body = snapshot();
    body.runtimes.clear();
    body.domain.filesystems = vec![readable_filesystem(&first), readable_filesystem(&second)];
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());

    // Expected label built here from the frozen rule, not from `mount_label`: the first 128 path
    // bytes, a digest marker, then the first four digest bytes as hex.
    let digest = sha256_bytes(first.as_bytes());
    let mut expected = first[..crate::metrics_publication::MOUNT_LABEL_MAX_BYTES].to_string();
    expected.push('#');
    for byte in &digest[..4] {
        expected.push_str(&format!("{byte:02x}"));
    }
    assert_eq!(
        crate::metrics_publication::MOUNT_LABEL_RENDERED_MAX_BYTES,
        265
    );
    assert_eq!(expected.len(), 137);
    assert!(rendered.contains(&format!("mount=\"{expected}\"")));
    assert!(
        !rendered.contains(&"x".repeat(200)),
        "the uncapped path leaked into the body"
    );

    // Escaping can double a byte, so the cap applies to the raw path: 128 escaped quote bytes plus
    // the digest marker stay inside the rendered ceiling. A cap applied after escaping would let
    // the label, and therefore the body, grow past the frozen bound.
    let escapes = "\"".repeat(400);
    let mut rendered_label = String::new();
    push_escaped(
        &mut rendered_label,
        &crate::metrics_publication::mount_label(&escapes),
    );
    assert_eq!(rendered_label.len(), 128 * 2 + 9);
    assert!(rendered_label.len() <= crate::metrics_publication::MOUNT_LABEL_RENDERED_MAX_BYTES);
    // The renderer must cap before escaping: a cap applied to the escaped text would emit a
    // 128-byte slice of quotes and share a prefix with every other long mount.
    let mut escaped_body = snapshot();
    escaped_body.domain.filesystems = vec![readable_filesystem(&escapes)];
    let escaped_rendered = render(Some(&escaped_body), xp_test_fixtures::release_tag());
    assert!(
        escaped_rendered.contains(&format!("mount=\"{rendered_label}\"")),
        "the body does not carry the capped-then-escaped label"
    );

    // Two mounts sharing a long prefix must stay distinct series.
    let mut second_expected =
        second[..crate::metrics_publication::MOUNT_LABEL_MAX_BYTES].to_string();
    second_expected.push('#');
    for byte in &sha256_bytes(second.as_bytes())[..4] {
        second_expected.push_str(&format!("{byte:02x}"));
    }
    assert_ne!(second_expected, expected);
    assert!(rendered.contains(&format!("mount=\"{second_expected}\"")));
}

#[test]
fn worst_case_stays_within_the_published_bound() {
    use crate::resource_monitoring::{ResourceRole, RuntimeMetrics};
    // The bound is a claim over any input the renderer accepts, so this fixture maximizes both
    // dimensions at once: every mount label at the rendered ceiling (paths whose bytes all need
    // escaping) and every value at the widest form it can take. Maximizing only the mounts would
    // leave the numeric digits unmeasured, and those grow the body just as much. Both float tails
    // are covered: plain decimal would spend 309 digits on a huge gauge and 300-odd zeros on a
    // tiny one at the smallest positive normal.
    let widest_u64 = u64::MAX;
    let widest_f64_high = f64::MAX;
    let widest_f64_low = f64::MIN_POSITIVE;
    let widest_f64_low_negative = -f64::MIN_POSITIVE;
    let mut body = snapshot();
    body.domain = DomainMetrics {
        cpu_busy_percent: measurement(Some(widest_f64_low_negative)),
        cpu_iowait_percent: measurement(Some(widest_f64_low)),
        load1: measurement(Some(widest_f64_high)),
        memory_total_bytes: measurement(Some(widest_u64)),
        memory_available_bytes: measurement(Some(widest_u64)),
        swap_total_bytes: measurement(Some(widest_u64)),
        swap_free_bytes: measurement(Some(widest_u64)),
        filesystems: vec![],
    };
    let widest_filesystem = |mount: &str| {
        let mut filesystem = readable_filesystem(mount);
        filesystem.total_bytes = Some(widest_u64);
        filesystem.available_bytes = Some(widest_u64);
        filesystem.total_inodes = Some(widest_u64);
        filesystem.available_inodes = Some(widest_u64);
        filesystem
    };
    let quotes = "\"".repeat(400);
    let backslashes = "\\".repeat(400);
    body.domain.filesystems = vec![widest_filesystem(&quotes), widest_filesystem(&backslashes)];
    body.runtimes = ResourceRole::ALL
        .into_iter()
        .map(|role| {
            let mut entry = runtime(role, Some(widest_u64));
            // `not_managed` is four bytes longer than `managed`, and no value sample is withheld
            // for it, so this is the wider state label for the same series.
            entry.state = "not_managed".to_string();
            entry.metrics = RuntimeMetrics {
                cpu_percent: measurement(Some(widest_f64_low_negative)),
                rss_bytes: measurement(Some(widest_u64)),
                pss_bytes: measurement(Some(widest_u64)),
                read_bytes_per_second: measurement(Some(widest_f64_low)),
                write_bytes_per_second: measurement(Some(widest_f64_low_negative)),
                fd_count: measurement(Some(widest_u64)),
                thread_count: measurement(Some(widest_u64)),
            };
            entry
        })
        .collect();
    let rendered = render(Some(&body), xp_test_fixtures::release_tag());
    let samples = sample_count(&rendered);
    assert!(samples <= 128, "{samples} samples");
    // Both tails would spend hundreds of bytes on digits in plain decimal. The renderer switches to
    // the exponent form instead, which the exposition grammar also accepts.
    assert!(rendered.contains("e308"), "the far tail is missing");
    assert!(rendered.contains("e-308"), "the near-zero tail is missing");
    // The contract publishes one number, so the constant is pinned rather than only compared with
    // itself: raising it to make this test pass has to change the published bound too.
    assert_eq!(
        crate::metrics_publication::FROZEN_BODY_BOUND_BYTES,
        13_824,
        "the published bound is frozen at 13.5 KiB"
    );
    assert!(
        rendered.len() <= crate::metrics_publication::FROZEN_BODY_BOUND_BYTES,
        "{} bytes",
        rendered.len()
    );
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
                Some(report(&[
                    METRICS_SCRAPE_CAPABILITY,
                    HISTORY_METRICS_SCRAPE_CAPABILITY,
                ]))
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
            xp_test_fixtures::primary_node_id(),
            xp_test_fixtures::primary_node_id(),
            xp_test_fixtures::tertiary_node_id(),
            xp_test_fixtures::tertiary_node_id(),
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
    // Literal, so a changed `METRICS_PATH` that the router does not serve fails here.
    assert_eq!(groups[0].labels["__metrics_path__"], "/api/metrics");
    assert_eq!(groups[0].labels["metrics_path"], "/api/metrics");
    assert_eq!(
        groups[0].labels["cluster"],
        xp_test_fixtures::primary_cluster_id()
    );
    assert_eq!(
        groups[0].labels["node"],
        xp_test_fixtures::primary_node_id()
    );
    assert_eq!(
        groups[0].labels["node_name"],
        xp_test_fixtures::primary_node_name()
    );
    let primary_paths = groups
        .iter()
        .filter(|group| group.labels["node"] == xp_test_fixtures::primary_node_id())
        .map(|group| group.labels["__metrics_path__"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        primary_paths,
        vec![
            "/api/metrics",
            "/api/metrics/endpoints",
            "/api/metrics/monitors"
        ]
    );
}

#[test]
fn legacy_scrape_capability_only_advertises_the_base_metrics_path() {
    let groups = scrape_targets(
        &[primary_node()],
        |_| Some(report(&[METRICS_SCRAPE_CAPABILITY])),
        xp_test_fixtures::primary_cluster_id(),
    );
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].labels["__metrics_path__"], "/api/metrics");
    assert_eq!(groups[0].labels["metrics_path"], "/api/metrics");
}

#[test]
fn duplicated_address_is_dropped_whole() {
    let mut duplicated = secondary_node();
    duplicated.api_base_url = xp_test_fixtures::primary_api_url().to_string();
    let nodes = vec![primary_node(), duplicated, tertiary_node()];
    let groups = scrape_targets(
        &nodes,
        |_| {
            Some(report(&[
                METRICS_SCRAPE_CAPABILITY,
                HISTORY_METRICS_SCRAPE_CAPABILITY,
            ]))
        },
        xp_test_fixtures::primary_cluster_id(),
    );
    assert_eq!(groups.len(), 3);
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

    // The skip itself lives in scrape_targets, so a capable node with no origin has to be dropped
    // there too: otherwise removing the address check would still pass the two assertions above.
    let mut originless = primary_node();
    originless.api_base_url = String::new();
    let nodes = vec![originless, tertiary_node()];
    let groups = scrape_targets(
        &nodes,
        |_| {
            Some(report(&[
                METRICS_SCRAPE_CAPABILITY,
                HISTORY_METRICS_SCRAPE_CAPABILITY,
            ]))
        },
        xp_test_fixtures::primary_cluster_id(),
    );
    assert_eq!(groups.len(), 3);
    assert_eq!(
        groups[0].labels["node"],
        xp_test_fixtures::tertiary_node_id()
    );
}

#[test]
fn digest_cache_expires_after_the_documented_window() {
    let cache = MetricsScrapeCache::default();
    let digest = sha256_bytes(b"scrape-token");
    let now = Instant::now();
    cache.remember(digest, now);
    assert!(cache.is_cached(&digest, now + Duration::from_secs(59)));
    assert!(!cache.is_cached(&digest, now + DIGEST_CACHE_TTL));
    // Literal values, so the frozen window cannot drift with the constant it is derived from.
    assert!(!cache.is_cached(&digest, now + Duration::from_secs(61)));
    assert_eq!(DIGEST_CACHE_TTL, Duration::from_secs(60));
    assert!(!cache.is_cached(&sha256_bytes(b"other"), now));
}

#[test]
fn digest_cache_keeps_a_fixed_capacity() {
    let cache = MetricsScrapeCache::default();
    let now = Instant::now();
    assert_eq!(DIGEST_CACHE_CAPACITY, 4);
    for index in 0..DIGEST_CACHE_CAPACITY + 2 {
        cache.remember(sha256_bytes(&[index as u8]), now);
    }
    // Six inserts keep the four newest: evicting the newest instead would keep the oldest four and
    // leave the most recently verified credential to re-run Argon2 on every scrape.
    assert!(!cache.is_cached(&sha256_bytes(&[0]), now));
    assert!(!cache.is_cached(&sha256_bytes(&[1]), now));
    for index in 2..DIGEST_CACHE_CAPACITY + 2 {
        assert!(
            cache.is_cached(&sha256_bytes(&[index as u8]), now),
            "digest {index} must survive eviction"
        );
    }
}

#[test]
fn digest_cache_refreshes_a_repeated_digest_instead_of_duplicating_it() {
    let cache = MetricsScrapeCache::default();
    let now = Instant::now();
    for digest in [b"repeat".as_slice(), b"a", b"b"] {
        cache.remember(sha256_bytes(digest), now);
    }
    // Without the dedupe, the extra copies of `repeat` would push `a` and `b` out when `c` lands.
    for _ in 0..3 {
        cache.remember(sha256_bytes(b"repeat"), now);
    }
    cache.remember(sha256_bytes(b"c"), now);
    for digest in [b"repeat".as_slice(), b"a", b"b", b"c"] {
        assert!(
            cache.is_cached(&sha256_bytes(digest), now),
            "{}",
            String::from_utf8_lossy(digest)
        );
    }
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
    drop(_held);
    // Replayed with the same token and a free gate: a refused token that was remembered anyway
    // would come back `Allowed` here, which is the fail-open the contract forbids.
    assert_eq!(
        authorize_scrape_with(
            &cache,
            &expected,
            "uncached-token-0123456789abcdef".to_owned(),
            &verifier
        )
        .await,
        ScrapeAuthOutcome::Rejected,
        "a busy gate must not remember the token it refused"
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
