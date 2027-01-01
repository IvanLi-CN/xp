use super::*;
use crate::policy_groups::{GroupType, HealthRegistry, PolicyContext, PolicyEndpoint, ProxyGroup};
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use xp_transport::{DialOptions, Ss2022Spec, TransportSpec};

const TEST_URL: &str = "https://www.gstatic.com/generate_204";
const TEST_SERVER_PSK: &str = "AQEBAQEBAQEBAQEBAQEBAQ==";
const TEST_USER_PSK: &str = "AgICAgICAgICAgICAgICAg==";

fn dummy_pool() -> Arc<Pool> {
    let spec = TransportSpec::Ss2022(Ss2022Spec {
        remote: "127.0.0.1:9".parse().unwrap(),
        server_psk: TEST_SERVER_PSK.to_owned(),
        user_psk: TEST_USER_PSK.to_owned(),
    });
    Arc::new(Pool::new(spec, DialOptions::default()).expect("dummy pool"))
}

fn mk_group(
    name: &str,
    kind: GroupType,
    proxies: &[&str],
    interval: Option<u64>,
    tolerance: Option<u32>,
    max_failed_times: Option<u32>,
) -> ProxyGroup {
    ProxyGroup {
        name: name.into(),
        kind,
        proxies: proxies.iter().map(|s| (*s).into()).collect(),
        url: Some(TEST_URL.to_owned()),
        interval,
        tolerance,
        timeout: Some(5_000),
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times,
        hidden: false,
        disable_udp: false,
    }
}

fn build_snapshot(
    groups: Vec<ProxyGroup>,
    selections: BTreeMap<String, String>,
    locks: BTreeMap<String, String>,
    rules: Vec<String>,
    endpoints: &[(&str, &str)],
    health: Option<Arc<HealthRegistry>>,
) -> RoutingSnapshot {
    let policy_endpoints: Vec<PolicyEndpoint> = endpoints
        .iter()
        .map(|(id, _)| PolicyEndpoint {
            id: (*id).to_owned(),
            name: (*id).to_owned(),
        })
        .collect();
    let fingerprints: BTreeMap<String, String> = endpoints
        .iter()
        .map(|(id, fp)| ((*id).to_owned(), (*fp).to_owned()))
        .collect();
    let labels: BTreeMap<String, String> = endpoints
        .iter()
        .map(|(id, _)| ((*id).to_owned(), format!("{id} (ss2022)")))
        .collect();
    let routing = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: groups,
        group_selections: selections,
        group_locks: locks,
        rules,
        ..Default::default()
    };
    let mut compiled = routing
        .compile_with_context(
            ResourceProfile::Soft.max_rules(),
            PolicyContext {
                endpoints: &policy_endpoints,
                selected_endpoint: policy_endpoints.first().map(|e| e.id.as_str()),
                legacy_server: false,
            },
        )
        .expect("compile");
    compiled
        .groups
        .set_endpoint_fingerprints(fingerprints.clone());
    if let Some(health) = health {
        compiled.groups.adopt_health(health);
    }
    let pools: HashMap<String, Arc<Pool>> = endpoints
        .iter()
        .map(|(id, _)| ((*id).to_owned(), dummy_pool()))
        .collect();
    RoutingSnapshot {
        mode: RoutingMode::Rule,
        rules: compiled,
        pools,
        selected_endpoint: policy_endpoints.first().map(|e| e.id.clone()),
        wan_iface: None,
        protector: None,
        dns_upstream: "1.1.1.1:53".parse().unwrap(),
        direct_dns_upstream: "1.1.1.1:53".parse().unwrap(),
        endpoint_key: None,
        endpoint_fingerprints: fingerprints,
        endpoint_labels: labels,
    }
}

async fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for scheduler condition"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn locked_outer_fallback_keeps_live_and_dns_pinned_during_dry_run_failover() {
    let groups = vec![
        mk_group(
            "🛬 us5",
            GroupType::Fallback,
            &["us5_r", "us5_h"],
            Some(60),
            Some(0),
            Some(3),
        ),
        mk_group(
            "🤯 落地",
            GroupType::UrlTest,
            &["us2"],
            Some(300),
            Some(50),
            None,
        ),
        mk_group(
            "🔒 高质量",
            GroupType::Select,
            &["🛬 us5"],
            None,
            None,
            None,
        ),
        mk_group(
            "💎 高质量",
            GroupType::Fallback,
            &["🔒 高质量", "🤯 落地"],
            Some(300),
            Some(0),
            Some(5),
        ),
        mk_group(
            "🚀 节点选择",
            GroupType::Select,
            &["💎 高质量"],
            None,
            None,
            None,
        ),
    ];
    let selections = BTreeMap::from([
        ("🔒 高质量".to_owned(), "🛬 us5".to_owned()),
        ("🚀 节点选择".to_owned(), "💎 高质量".to_owned()),
    ]);
    let locks = BTreeMap::from([("💎 高质量".to_owned(), "🔒 高质量".to_owned())]);
    let snapshot = build_snapshot(
        groups,
        selections,
        locks,
        vec!["MATCH,🚀 节点选择".to_owned()],
        &[("us5_r", "fp-r"), ("us5_h", "fp-h"), ("us2", "fp-2")],
        None,
    );
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let us5_up = Arc::new(AtomicBool::new(false));
    let us5_r_up = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let before_failover = snapshot_group_targets(
        &dispatcher.snapshot(),
        &BTreeSet::from(["💎 高质量".to_owned()]),
    );

    let us5_up_cb = Arc::clone(&us5_up);
    let us5_r_up_cb = Arc::clone(&us5_r_up);
    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(30),
        move |_snap, target| {
            let us5_up_cb = Arc::clone(&us5_up_cb);
            let us5_r_up_cb = Arc::clone(&us5_r_up_cb);
            let tx = tx.clone();
            async move {
                let _ = tx.send(target.endpoint_id.clone());
                let ok = match target.endpoint_id.as_str() {
                    "us5_r" => us5_r_up_cb.load(Ordering::SeqCst),
                    "us5_h" => us5_up_cb.load(Ordering::SeqCst),
                    _ => true,
                };
                (ok, if ok { 40 } else { 4_000 })
            }
        },
    ));

    // After 3 consecutive failures on both us5 endpoints, dry-run switches to us2.
    wait_for(Duration::from_secs(2), || {
        dispatcher
            .snapshot()
            .rules
            .resolve_dry_run_readonly(&PolicyTarget::Group("💎 高质量".to_owned()))
            == ResolvedTarget::Endpoint("us2".to_owned())
    })
    .await;

    let snap = dispatcher.snapshot();
    // Live path stays pinned inside 🔒 高质量 -> 🛬 us5 (us5_r) and Rule-mode DNS stays on us5_r.
    assert_eq!(
        snap.rules
            .resolve_readonly(&PolicyTarget::Group("💎 高质量".to_owned())),
        ResolvedTarget::Endpoint("us5_r".to_owned())
    );
    assert_eq!(
        snap.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("us5_r".to_owned())
    );

    let msgs = collect_group_transitions(&snap, &before_failover);
    assert!(
        msgs.iter().any(|m| {
            m.contains("group '💎 高质量'")
                && m.contains("[locked -> 🔒 高质量]")
                && m.contains("dry-run would switch:")
                && m.contains("us2 (ss2022)")
        }),
        "expected dry-run transition message, got: {msgs:?}"
    );

    // Passive dial failure on the locked group still triggers an urgent dry-run probe.
    while rx.try_recv().is_ok() {}
    let before_recovery = snapshot_group_targets(&snap, &BTreeSet::from(["💎 高质量".to_owned()]));
    us5_r_up.store(true, Ordering::SeqCst);
    let now = Instant::now();
    for _ in 0..5 {
        snap.rules
            .groups
            .on_dial_failed(&["💎 高质量".to_owned()], "boom", now);
    }
    wait_for(Duration::from_secs(2), || {
        dispatcher
            .snapshot()
            .rules
            .resolve_dry_run_readonly(&PolicyTarget::Group("💎 高质量".to_owned()))
            == ResolvedTarget::Endpoint("us5_r".to_owned())
    })
    .await;
    let recovery_msgs = collect_group_transitions(&dispatcher.snapshot(), &before_recovery);
    assert!(
        recovery_msgs
            .iter()
            .any(|m| m.contains("dry-run would switch:") && m.contains("us5_r (ss2022)")),
        "expected dry-run recovery message, got: {recovery_msgs:?}"
    );

    task.abort();
}

#[test]
fn locked_url_test_dry_run_honors_tolerance_without_mutating_live_slot() {
    let groups = vec![mk_group(
        "UT",
        GroupType::UrlTest,
        &["ep_a", "ep_b"],
        Some(60),
        Some(50),
        None,
    )];
    let locks = BTreeMap::from([("UT".to_owned(), "ep_a".to_owned())]);
    let snap = build_snapshot(
        groups,
        BTreeMap::new(),
        locks,
        vec!["MATCH,UT".to_owned()],
        &[("ep_a", "fp-a"), ("ep_b", "fp-b")],
        None,
    );
    let health = snap.rules.groups.health();
    health.record("ep_a", TEST_URL, true, 120);
    health.record("ep_b", TEST_URL, true, 100);

    // Seed dry-run baseline on ep_a by making ep_a faster first.
    health.record("ep_a", TEST_URL, true, 80);
    snap.rules.groups.advance_dry_run_url_test("UT");
    assert_eq!(
        snap.rules
            .resolve_dry_run_readonly(&PolicyTarget::Group("UT".to_owned())),
        ResolvedTarget::Endpoint("ep_a".to_owned())
    );

    // Within 50ms tolerance (120 vs 100): dry-run stays on ep_a.
    health.record("ep_a", TEST_URL, true, 120);
    health.record("ep_b", TEST_URL, true, 100);
    snap.rules.groups.advance_dry_run_url_test("UT");
    assert_eq!(
        snap.rules
            .resolve_dry_run_readonly(&PolicyTarget::Group("UT".to_owned())),
        ResolvedTarget::Endpoint("ep_a".to_owned())
    );

    // Exceeding tolerance (170 vs 100): dry-run moves to ep_b while live stays locked on ep_a.
    let before = snapshot_group_targets(&snap, &BTreeSet::from(["UT".to_owned()]));
    let mut locked_ut = before;
    locked_ut.get_mut("UT").unwrap().dry_run = ResolvedTarget::Endpoint("ep_a".to_owned());
    health.record("ep_a", TEST_URL, true, 170);
    let msgs = collect_group_transitions(&snap, &locked_ut);
    assert_eq!(
        snap.rules
            .resolve_readonly(&PolicyTarget::Group("UT".to_owned())),
        ResolvedTarget::Endpoint("ep_a".to_owned())
    );
    assert_eq!(
        snap.rules
            .resolve_dry_run_readonly(&PolicyTarget::Group("UT".to_owned())),
        ResolvedTarget::Endpoint("ep_b".to_owned())
    );
    assert!(
        msgs.iter()
            .any(|m| m.contains("dry-run would switch:") && m.contains("ep_b (ss2022)")),
        "{msgs:?}"
    );
    let _ = Mutex::new(());
}
