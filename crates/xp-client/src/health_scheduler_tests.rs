use super::*;
use crate::policy_groups::{GroupType, HealthRegistry, PolicyContext, PolicyEndpoint, ProxyGroup};
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Notify, mpsc};
use xp_transport::{DialOptions, Ss2022Spec, TransportError, TransportSpec};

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
    url: Option<&str>,
    interval: Option<u64>,
    max_failed_times: Option<u32>,
) -> ProxyGroup {
    ProxyGroup {
        name: name.into(),
        kind,
        proxies: proxies.iter().map(|s| (*s).into()).collect(),
        url: url.map(str::to_owned),
        interval,
        tolerance: Some(0),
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
    let routing = RoutingConfig {
        mode: RoutingMode::Rule,
        proxy_groups: groups,
        group_selections: selections,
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
        endpoint_labels: BTreeMap::new(),
    }
}

async fn recv_until(
    rx: &mut mpsc::UnboundedReceiver<String>,
    mut predicate: impl FnMut(&[String]) -> bool,
    timeout: Duration,
) -> Vec<String> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    while !predicate(&seen) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let item = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for probes; seen={seen:?}"))
            .expect("probe channel closed");
        seen.push(item);
    }
    seen
}

async fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for scheduler state transition"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn scheduler_runs_fast_rechecks_switches_tiered_fallback_and_clears_dns_cache() {
    let groups = vec![
        mk_group(
            "🛬 us3",
            GroupType::Fallback,
            &["us3-reality", "us3-hy2"],
            Some(TEST_URL),
            Some(300),
            Some(1),
        ),
        mk_group(
            "🔒 高质量",
            GroupType::Select,
            &["🛬 us3", "hk2-reality"],
            None,
            None,
            None,
        ),
        mk_group(
            "🤯 落地",
            GroupType::UrlTest,
            &["hk2-reality"],
            Some(TEST_URL),
            Some(300),
            None,
        ),
        mk_group(
            "💎 节点选择",
            GroupType::Fallback,
            &["🔒 高质量", "🤯 落地"],
            Some(TEST_URL),
            Some(300),
            Some(1),
        ),
    ];
    let snap = build_snapshot(
        groups,
        BTreeMap::from([("🔒 高质量".to_owned(), "🛬 us3".to_owned())]),
        vec!["MATCH,💎 节点选择".to_owned()],
        &[
            ("us3-reality", "fp-1"),
            ("us3-hy2", "fp-2"),
            ("hk2-reality", "fp-3"),
        ],
        None,
    );
    let dispatcher = Arc::new(Dispatcher::new(snap));
    assert_eq!(
        dispatcher.snapshot().dns_route(),
        crate::dispatch::DnsRoute::Endpoint("us3-reality".into())
    );
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let us3_hy2_healthy = Arc::new(AtomicBool::new(true));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let hy2_flag = Arc::clone(&us3_hy2_healthy);
    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(25),
        move |_snap, target| {
            let tx = tx.clone();
            let hy2_flag = Arc::clone(&hy2_flag);
            async move {
                let _ = tx.send(target.endpoint_id.clone());
                let ok = match target.endpoint_id.as_str() {
                    "us3-reality" => false,
                    "us3-hy2" => hy2_flag.load(Ordering::SeqCst),
                    _ => true,
                };
                (ok, if ok { 45 } else { 4_000 })
            }
        },
    ));

    // Three consecutive failures on us3-reality (1 initial + 2 fast rechecks) switch inner 🛬 us3
    // to us3-hy2 while outer 💎 节点选择 stays on 🔒 高质量 and invalidates DNS cache.
    let gen0 = resolver.cache_generation();
    let seen = recv_until(
        &mut rx,
        |items| {
            items
                .iter()
                .filter(|id| id.as_str() == "us3-reality")
                .count()
                >= 3
        },
        Duration::from_secs(2),
    )
    .await;
    assert!(seen.iter().any(|id| id == "us3-hy2"));
    assert!(seen.iter().any(|id| id == "hk2-reality"));

    wait_for(Duration::from_secs(1), || {
        let snap = dispatcher.snapshot();
        snap.rules
            .resolve_readonly(&PolicyTarget::Group("💎 节点选择".into()))
            == ResolvedTarget::Endpoint("us3-hy2".into())
            && snap.dns_route() == crate::dispatch::DnsRoute::Endpoint("us3-hy2".into())
            && resolver.cache_generation() > gen0
    })
    .await;
    let gen1 = resolver.cache_generation();

    // Ensure the fallback transition does not churn GroupScheduleKey into extra immediate probes.
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert!(
        rx.try_recv().is_err(),
        "fallback transition must not re-trigger initial probes"
    );

    // Now break us3-hy2 and report a dial failure; 3 probe failures fall back to 🤯 落地.
    us3_hy2_healthy.store(false, Ordering::SeqCst);
    let current = dispatcher.snapshot();
    let chain = vec!["💎 节点选择".to_owned(), "🛬 us3".to_owned()];
    let _ = dispatcher.handle_pool_dial_result(
        &current,
        &chain,
        Err(TransportError::Connect("reset".into())),
    );
    wait_for(Duration::from_secs(2), || {
        let snap = dispatcher.snapshot();
        snap.rules
            .resolve_readonly(&PolicyTarget::Group("💎 节点选择".into()))
            == ResolvedTarget::Endpoint("hk2-reality".into())
            && snap.dns_route() == crate::dispatch::DnsRoute::Endpoint("hk2-reality".into())
            && resolver.cache_generation() > gen1
    })
    .await;

    task.abort();
}

#[tokio::test]
async fn scheduler_clears_pending_rechecks_when_reloaded_during_sleep() {
    let old_snap = build_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_old"],
            Some(TEST_URL),
            Some(300),
            None,
        )],
        BTreeMap::new(),
        vec!["MATCH,FB".to_owned()],
        &[("ep_old", "fp-old")],
        None,
    );
    let new_snap = build_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_new"],
            Some(TEST_URL),
            Some(300),
            None,
        )],
        BTreeMap::new(),
        vec!["MATCH,FB".to_owned()],
        &[("ep_new", "fp-new")],
        None,
    );

    let dispatcher = Arc::new(Dispatcher::new(old_snap));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(600),
        move |_snap, target| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(target.endpoint_id.clone());
                let ok = target.endpoint_id != "ep_old";
                (ok, 20)
            }
        },
    ));

    // Wait for initial failure on ep_old so a recheck is queued and the loop enters sleep.
    let first = recv_until(&mut rx, |items| !items.is_empty(), Duration::from_secs(1)).await;
    assert_eq!(first, vec!["ep_old"]);
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Reload during the recheck sleep; loop must wake immediately for ep_new and drop ep_old.
    let reload_at = Instant::now();
    dispatcher.replace(new_snap);
    let second = recv_until(&mut rx, |items| !items.is_empty(), Duration::from_secs(1)).await;
    assert_eq!(second, vec!["ep_new"]);
    assert!(
        reload_at.elapsed() < Duration::from_millis(450),
        "reload must wake the scheduler before the old recheck delay expires"
    );

    // Past the old 600ms recheck deadline, ep_old must never be probed again.
    tokio::time::sleep(Duration::from_millis(750)).await;
    let mut stray = Vec::new();
    while let Ok(id) = rx.try_recv() {
        stray.push(id);
    }
    assert!(
        stray.is_empty(),
        "stale recheck for ep_old leaked across reload: {stray:?}"
    );

    task.abort();
}

#[tokio::test]
async fn scheduler_cancels_inflight_probe_clears_rechecks_and_releases_urgent_on_reload() {
    let old_snap = build_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_old_fast", "ep_old_slow"],
            Some(TEST_URL),
            Some(300),
            Some(1),
        )],
        BTreeMap::new(),
        vec!["MATCH,FB".to_owned()],
        &[("ep_old_fast", "fp-1"), ("ep_old_slow", "fp-2")],
        None,
    );
    // Mark FB urgent before starting so the first batch records it in urgent_groups.
    old_snap
        .rules
        .groups
        .on_dial_failed(&["FB".to_owned()], "timeout", Instant::now());
    let old_groups = Arc::new(old_snap.rules.groups.health());
    assert!(
        !old_groups.take_urgent_groups().is_empty(),
        "sanity: urgent flag set before re-arming"
    );
    // Re-arm urgent cleanly after finishing the sanity check.
    old_snap.rules.groups.finish_urgent_group("FB");
    old_snap
        .rules
        .groups
        .on_dial_failed(&["FB".to_owned()], "timeout", Instant::now());

    let new_snap = build_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_new"],
            Some(TEST_URL),
            Some(300),
            Some(1),
        )],
        BTreeMap::new(),
        vec!["MATCH,FB".to_owned()],
        &[("ep_new", "fp-new")],
        None,
    );

    let dispatcher = Arc::new(Dispatcher::new(old_snap));
    let old_ref = dispatcher.snapshot();
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let slow_started = Arc::new(Notify::new());
    let slow_gate = Arc::new(Notify::new());
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let started = Arc::clone(&slow_started);
    let gate = Arc::clone(&slow_gate);
    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(25),
        move |_snap, target| {
            let tx = tx.clone();
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            async move {
                let _ = tx.send(target.endpoint_id.clone());
                if target.endpoint_id == "ep_old_slow" {
                    started.notify_one();
                    gate.notified().await;
                    return (false, 5_000);
                }
                if target.endpoint_id == "ep_old_fast" {
                    return (false, 50);
                }
                (true, 15)
            }
        },
    ));

    // Wait until ep_old_slow is actively in-flight, then replace the snapshot.
    tokio::time::timeout(Duration::from_secs(1), slow_started.notified())
        .await
        .expect("ep_old_slow should start probing");
    dispatcher.replace(new_snap);

    // Loop must cancel the old batch and immediately probe ep_new.
    recv_until(
        &mut rx,
        |items| items.iter().any(|id| id == "ep_new"),
        Duration::from_secs(1),
    )
    .await;

    // finish_urgent_group must have cleared the old group's in-flight urgent lock so a new
    // failure can re-arm it.
    old_ref
        .rules
        .groups
        .on_dial_failed(&["FB".to_owned()], "timeout", Instant::now());
    assert_eq!(
        old_ref.rules.groups.health().take_urgent_groups(),
        BTreeSet::from(["FB".to_owned()]),
        "cancelled reload must release urgent_groups lock"
    );

    // Release gate and wait past recheck_delay: neither old target may be rechecked.
    slow_gate.notify_waiters();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut stray = Vec::new();
    while let Ok(id) = rx.try_recv() {
        stray.push(id);
    }
    assert!(
        stray.is_empty(),
        "cancelled batch must not schedule rechecks after reload: {stray:?}"
    );

    task.abort();
}

#[tokio::test]
async fn scheduler_wakes_from_long_sleep_on_dial_failure_and_ignores_target_rejected() {
    let snap = build_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_a", "ep_b"],
            Some(TEST_URL),
            Some(300),
            Some(2),
        )],
        BTreeMap::new(),
        vec!["MATCH,FB".to_owned()],
        &[("ep_a", "fp-a"), ("ep_b", "fp-b")],
        None,
    );
    let dispatcher = Arc::new(Dispatcher::new(snap));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(25),
        move |_snap, target| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(target.endpoint_id.clone());
                (true, 10)
            }
        },
    ));

    // Drain initial probe of both endpoints; scheduler now sleeps for 300s.
    recv_until(&mut rx, |items| items.len() >= 2, Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // TargetRejected is a healthy tunnel and must not wake the scheduler.
    let current = dispatcher.snapshot();
    let chain = vec!["FB".to_owned()];
    for _ in 0..4 {
        let _ = dispatcher.handle_pool_dial_result(
            &current,
            &chain,
            Err(TransportError::TargetRejected("connection refused".into())),
        );
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        rx.try_recv().is_err(),
        "TargetRejected must not trigger urgent health probes"
    );

    // Two real Connect failures reach max_failed_times=2 and wake the 300s sleep immediately.
    for _ in 0..2 {
        let _ = dispatcher.handle_pool_dial_result(
            &current,
            &chain,
            Err(TransportError::Connect("timed out".into())),
        );
    }
    let woken = recv_until(&mut rx, |items| items.len() >= 2, Duration::from_secs(1)).await;
    assert!(woken.iter().any(|id| id == "ep_a"));
    assert!(woken.iter().any(|id| id == "ep_b"));

    task.abort();
}

#[tokio::test]
async fn scheduler_reprobes_only_changed_groups_when_reload_alters_members_or_fingerprints() {
    let make_snap = |fp_a: &str, extra_rule: Option<&str>, health: Option<Arc<HealthRegistry>>| {
        let mut rules = Vec::new();
        if let Some(r) = extra_rule {
            rules.push(r.to_owned());
        }
        rules.push("MATCH,GroupA".to_owned());
        build_snapshot(
            vec![
                mk_group(
                    "GroupA",
                    GroupType::Fallback,
                    &["ep_a"],
                    Some(TEST_URL),
                    Some(300),
                    None,
                ),
                mk_group(
                    "GroupB",
                    GroupType::Fallback,
                    &["ep_b"],
                    Some(TEST_URL),
                    Some(300),
                    None,
                ),
            ],
            BTreeMap::new(),
            rules,
            &[("ep_a", fp_a), ("ep_b", "fp-b-v1")],
            health,
        )
    };

    let initial = make_snap("fp-a-v1", None, None);
    let shared_health = initial.rules.groups.health();
    let dispatcher = Arc::new(Dispatcher::new(initial));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let seen_cb = Arc::clone(&seen);
    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(25),
        move |_snap, target| {
            let tx = tx.clone();
            let seen_cb = Arc::clone(&seen_cb);
            async move {
                seen_cb
                    .lock()
                    .expect("seen")
                    .push(target.endpoint_id.clone());
                let _ = tx.send(target.endpoint_id.clone());
                (true, 10)
            }
        },
    ));

    // Initial pass probes both GroupA and GroupB.
    recv_until(&mut rx, |items| items.len() >= 2, Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Rule-only reload keeping identical members and fingerprints must NOT reprobe either group.
    dispatcher.replace(make_snap(
        "fp-a-v1",
        Some("DOMAIN,example.com,DIRECT"),
        Some(Arc::clone(&shared_health)),
    ));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        rx.try_recv().is_err(),
        "rule-only reload must preserve periodic timers for unchanged groups"
    );

    // Fingerprint change on ep_a resets only GroupA's schedule key; GroupB stays quiet.
    dispatcher.replace(make_snap(
        "fp-a-v2",
        Some("DOMAIN,example.com,DIRECT"),
        Some(shared_health),
    ));
    let reprobed = recv_until(&mut rx, |items| !items.is_empty(), Duration::from_secs(1)).await;
    assert_eq!(reprobed, vec!["ep_a"]);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        rx.try_recv().is_err(),
        "unchanged GroupB must not be reprobed when only GroupA changed"
    );
    assert_eq!(
        seen.lock()
            .expect("seen")
            .iter()
            .filter(|id| id.as_str() == "ep_b")
            .count(),
        1
    );

    task.abort();
}

#[tokio::test]
async fn scheduler_keeps_pending_rechecks_for_unchanged_groups_across_rule_reload() {
    let make_snap = |fp_a: &str, extra_rule: Option<&str>, health: Option<Arc<HealthRegistry>>| {
        let mut rules = Vec::new();
        if let Some(r) = extra_rule {
            rules.push(r.to_owned());
        }
        rules.push("MATCH,FB".to_owned());
        build_snapshot(
            vec![mk_group(
                "FB",
                GroupType::Fallback,
                &["ep_a"],
                Some(TEST_URL),
                Some(300),
                None,
            )],
            BTreeMap::new(),
            rules,
            &[("ep_a", fp_a)],
            health,
        )
    };
    let initial = make_snap("fp-a-v1", None, None);
    let shared_health = initial.rules.groups.health();
    let dispatcher = Arc::new(Dispatcher::new(initial));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(60),
        move |_snap, target| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(target.endpoint_id.clone());
                (false, 4_000)
            }
        },
    ));

    // Wait for failure #1 so ep_a has a pending fast recheck queued.
    let first = recv_until(&mut rx, |items| !items.is_empty(), Duration::from_secs(1)).await;
    assert_eq!(first, vec!["ep_a"]);
    assert!(
        shared_health.alive_for_url("ep_a", Some(TEST_URL)),
        "first failure must stay healthy during debounce"
    );

    // An unrelated rule-only reload with matching fingerprint keeps ep_a's fast rechecks alive.
    dispatcher.replace(make_snap(
        "fp-a-v1",
        Some("DOMAIN,unrelated.example,DIRECT"),
        Some(Arc::clone(&shared_health)),
    ));
    let all = recv_until(&mut rx, |items| items.len() >= 2, Duration::from_secs(1)).await;
    assert_eq!(all, vec!["ep_a", "ep_a"]);
    wait_for(Duration::from_secs(1), || {
        !shared_health.alive_for_url("ep_a", Some(TEST_URL))
    })
    .await;

    task.abort();
}

#[tokio::test]
async fn scheduler_ignores_stale_notify_permit_for_already_loaded_snapshot() {
    let snap = build_snapshot(
        vec![mk_group(
            "FB",
            GroupType::Fallback,
            &["ep_a"],
            Some(TEST_URL),
            Some(300),
            Some(1),
        )],
        BTreeMap::new(),
        vec!["MATCH,FB".to_owned()],
        &[("ep_a", "fp-a")],
        None,
    );
    snap.rules
        .groups
        .on_dial_failed(&["FB".to_owned()], "timeout", Instant::now());
    let dispatcher = Arc::new(Dispatcher::new(snap));
    let snap_ref = dispatcher.snapshot();
    // Simulate a leftover Notify permit from a reload that was already loaded.
    dispatcher.change_notify().notify_one();

    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let probe_started = Arc::new(Notify::new());
    let probe_gate = Arc::new(Notify::new());
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let started = Arc::clone(&probe_started);
    let gate = Arc::clone(&probe_gate);
    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(25),
        move |_snap, target| {
            let tx = tx.clone();
            let started = Arc::clone(&started);
            let gate = Arc::clone(&gate);
            async move {
                started.notify_one();
                gate.notified().await;
                let _ = tx.send(target.endpoint_id.clone());
                (true, 15)
            }
        },
    ));

    tokio::time::timeout(Duration::from_secs(1), probe_started.notified())
        .await
        .expect("probe must start");
    tokio::time::sleep(Duration::from_millis(40)).await;
    probe_gate.notify_waiters();

    let seen = recv_until(&mut rx, |items| !items.is_empty(), Duration::from_secs(1)).await;
    assert_eq!(
        seen,
        vec!["ep_a"],
        "stale Notify permit must not cancel the already-loaded snapshot's probe batch"
    );
    wait_for(Duration::from_secs(1), || {
        snap_ref.rules.groups.health().is_known_healthy("ep_a")
    })
    .await;

    task.abort();
}

#[tokio::test]
async fn scheduler_retries_interrupted_recheck_after_unrelated_reload() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let make_snap = |extra_rule: Option<&str>, health: Option<Arc<HealthRegistry>>| {
        let mut rules = Vec::new();
        if let Some(r) = extra_rule {
            rules.push(r.to_owned());
        }
        rules.push("MATCH,FB".to_owned());
        build_snapshot(
            vec![mk_group(
                "FB",
                GroupType::Fallback,
                &["ep_a"],
                Some(TEST_URL),
                Some(300),
                None,
            )],
            BTreeMap::new(),
            rules,
            &[("ep_a", "fp-a")],
            health,
        )
    };
    let initial = make_snap(None, None);
    let shared_health = initial.rules.groups.health();
    let dispatcher = Arc::new(Dispatcher::new(initial));
    let resolver = Arc::new(Resolver::new("1.1.1.1:53".parse().unwrap(), 32));
    let calls = Arc::new(AtomicUsize::new(0));
    let second_started = Arc::new(Notify::new());
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    let calls_cb = Arc::clone(&calls);
    let started_cb = Arc::clone(&second_started);
    let task = tokio::spawn(run_with_prober(
        Arc::clone(&dispatcher),
        Arc::clone(&resolver),
        Duration::from_millis(40),
        move |_snap, _target| {
            let calls_cb = Arc::clone(&calls_cb);
            let started_cb = Arc::clone(&started_cb);
            let tx = tx.clone();
            async move {
                let n = calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = tx.send(n.to_string());
                if n == 2 {
                    started_cb.notify_one();
                    std::future::pending::<(bool, u64)>().await
                } else {
                    (false, 4_000)
                }
            }
        },
    ));

    // Wait for probe #2 (fast recheck) to start and hang in-flight.
    tokio::time::timeout(Duration::from_secs(1), second_started.notified())
        .await
        .expect("recheck #2 must start");
    assert!(shared_health.alive_for_url("ep_a", Some(TEST_URL)));

    // Unrelated rule-only reload cancels probe #2 mid-flight.
    dispatcher.replace(make_snap(
        Some("DOMAIN,unrelated.example,DIRECT"),
        Some(Arc::clone(&shared_health)),
    ));

    // Cancelled recheck #2 must stay queued and finish as probes #3 and #4.
    let seen = recv_until(&mut rx, |items| items.len() >= 4, Duration::from_secs(1)).await;
    assert_eq!(seen, vec!["1", "2", "3", "4"]);
    wait_for(Duration::from_secs(1), || {
        !shared_health.alive_for_url("ep_a", Some(TEST_URL))
    })
    .await;

    task.abort();
}
