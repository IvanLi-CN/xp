use super::*;
use crate::config::{
    DnsConfig, Endpoint, LimitsConfig, ProjectedQuotaReset, ProjectionState, ServerConfig,
    TransportConfig,
};
use crate::ingress_config::{ClientIngressConfig, LocalInboundConfig, LocalInboundTarget};
use crate::packet_io::memory;
use crate::routing::{RoutingConfig, RoutingMode};
use crate::test_support::landing_group;
use std::io;
use xp_test_ports::free_port;
use xp_transport::socket_protector_fn;

fn base_config() -> ClientConfig {
    ClientConfig {
        schema_version: 1,
        wan_iface: None,
        tun: TunConfig {
            name: "xp0".into(),
            mtu: 1420,
        },
        limits: LimitsConfig {
            max_connections: 64,
            tcp_buffer_kib: 8,
        },
        dns: DnsConfig {
            upstream: "1.1.1.1:53".into(),
            bootstrap_upstream: None,
            cache_entries: 64,
        },
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: std::collections::BTreeMap::new(),
        ingress: None,
        routing: RoutingConfig {
            mode: RoutingMode::Direct,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn runtime_lifecycle_prepare_activate_and_packet_io() {
    let cfg = base_config();
    let runtime = ClientRuntime::start(
        &cfg,
        RuntimeOptions {
            profile: ResourceProfile::Soft,
            protector: None,
            local_proxy_listen: Some("127.0.0.1:0".parse().unwrap()),
            vlan_priority_cidrs: None,
            vlan_tcp_dialer: None,
        },
    )
    .await
    .expect("start runtime");
    assert!(runtime.local_proxy_addr().is_some());
    assert_eq!(runtime.status().state, RuntimeState::Active);

    let generation = runtime.prepare(&cfg).await.expect("prepare");
    assert_eq!(runtime.status().state, RuntimeState::Prepared);
    let stale = runtime
        .activate(generation + 1)
        .expect_err("stale must fail");
    assert!(stale.to_string().contains("stale"), "{stale}");
    assert_eq!(runtime.activate(generation).expect("activate"), generation);
    assert_eq!(runtime.status().state, RuntimeState::Active);

    let (io_end, _peer) = memory::pair();
    runtime
        .attach_packet_io(io_end, &cfg.tun, &cfg)
        .expect("attach packet io");
    assert!(runtime.status().tun_attached);
    runtime.detach_packet_io();
    runtime.shutdown().await;
    assert_eq!(runtime.status().state, RuntimeState::Stopped);
}

#[tokio::test]
async fn failing_protector_blocks_dns_direct_and_fetch() {
    let deny = socket_protector_fn(|_fd, _v6| Err(io::Error::other("protect refused")));

    let dns_error = crate::dns::resolve_host_protected(
        "example.com",
        "1.1.1.1:53".parse().unwrap(),
        Some(deny.as_ref()),
    )
    .await
    .expect_err("dns must fail closed");
    assert!(dns_error.to_string().contains("protect refused"));

    let direct_error = crate::dispatch::direct_connect(
        &xp_transport::Target::new("93.184.216.34", 80),
        Some(deny.as_ref()),
        "1.1.1.1:53".parse().unwrap(),
    )
    .await
    .err()
    .expect("direct must fail closed");
    assert!(direct_error.to_string().contains("protect refused"));

    let fetch_error = crate::fetch::fetch_text_with_options(
        "http://127.0.0.1:9/sub",
        &[],
        &FetchOptions {
            protector: Some(deny),
            dns_upstream: Some("1.1.1.1:53".parse().unwrap()),
            skip_builtin_external_fetch: false,
        },
    )
    .await
    .expect_err("fetch must fail closed");
    assert!(format!("{fetch_error:#}").contains("protect refused"));
}

#[tokio::test]
async fn health_probe_passes_hostname_directly_through_candidate_pool() {
    // Confirm a literal private IP is still rejected, while a hostname passes directly to pool.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(!crate::health::probe_url_is_allowed(&format!(
        "http://127.0.0.1:{port}/"
    )));
    assert!(crate::health::probe_url_is_allowed(
        "http://www.gstatic.com/generate_204"
    ));
}

#[tokio::test]
async fn start_failure_on_occupied_port_does_not_leak_health_task() {
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = occupied.local_addr().unwrap();
    let cfg = base_config();
    let err = ClientRuntime::start(
        &cfg,
        RuntimeOptions {
            profile: ResourceProfile::Soft,
            protector: None,
            local_proxy_listen: Some(addr),
            vlan_priority_cidrs: None,
            vlan_tcp_dialer: None,
        },
    )
    .await
    .err()
    .expect("occupied port must fail");
    assert!(format!("{err:#}").contains("bind local proxy"), "{err:#}");
    drop(occupied);
}

fn local_inbound_endpoint(id: &str, name: &str) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address: "127.0.0.1:1".to_owned(),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
            },
            dialer_proxy: None,
        },
    }
}

fn local_inbound_entry(id: &str, name: &str, port: u16, enabled: bool) -> LocalInboundConfig {
    LocalInboundConfig {
        target: LocalInboundTarget::AccessPoint {
            endpoint_id: id.to_owned(),
            name: name.to_owned(),
        },
        enabled,
        port: Some(port),
    }
}

#[tokio::test]
async fn landing_group_local_inbound_binds_and_releases() {
    let port = free_port("127.0.0.1", &[]);
    let mut cfg = base_config();
    cfg.endpoints = vec![local_inbound_endpoint("ep-1", "us3-a")];
    cfg.selected = "ep-1".into();
    cfg.routing.proxy_groups = vec![landing_group("🛬 us3", &["ep-1"])];
    cfg.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![LocalInboundConfig {
            target: LocalInboundTarget::LandingGroup {
                name: "🛬 us3".into(),
            },
            enabled: true,
            port: Some(port),
        }],
        ..Default::default()
    });
    let options = RuntimeOptions {
        profile: ResourceProfile::Soft,
        protector: None,
        local_proxy_listen: None,
        vlan_priority_cidrs: None,
        vlan_tcp_dialer: None,
    };
    let runtime = ClientRuntime::start(&cfg, options).await.expect("start");
    assert!(matches!(
        runtime.local_inbound_statuses().get("landing:🛬 us3"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == port
    ));
    cfg.routing.proxy_groups.clear();
    runtime.reload(&cfg).await.expect("reload removed group");
    assert!(runtime.local_inbound_statuses().is_empty());
    std::net::TcpListener::bind(("127.0.0.1", port)).expect("group port released");
    runtime.shutdown().await;
}

#[tokio::test]
async fn local_inbounds_bind_reconcile_and_restore_across_restart() {
    let port = free_port("127.0.0.1", &[]);
    let mut cfg = base_config();
    cfg.endpoints = vec![local_inbound_endpoint("ep-1", "us3-a")];
    cfg.selected = "ep-1".into();
    cfg.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![local_inbound_entry("ep-1", "us3-a", port, true)],
        ..Default::default()
    });
    let options = || RuntimeOptions {
        profile: ResourceProfile::Soft,
        protector: None,
        local_proxy_listen: None,
        vlan_priority_cidrs: None,
        vlan_tcp_dialer: None,
    };
    let runtime = ClientRuntime::start(&cfg, options()).await.expect("start");
    assert!(runtime.local_proxy_addr().is_none());
    assert!(matches!(
        runtime.local_inbound_statuses().get("ap:ep-1"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == port
    ));

    cfg.ingress.as_mut().expect("ingress").local_inbounds[0].enabled = false;
    runtime.reload(&cfg).await.expect("reload disable");
    assert!(runtime.local_inbound_statuses().is_empty());
    std::net::TcpListener::bind(("127.0.0.1", port)).expect("disabled port must be released");

    cfg.ingress.as_mut().expect("ingress").local_inbounds[0].enabled = true;
    runtime.reload(&cfg).await.expect("reload enable");
    assert!(matches!(
        runtime.local_inbound_statuses().get("ap:ep-1"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == port
    ));
    runtime.shutdown().await;
    std::net::TcpListener::bind(("127.0.0.1", port)).expect("shutdown port must be released");

    let restarted = ClientRuntime::start(&cfg, options())
        .await
        .expect("restart");
    assert!(matches!(
        restarted.local_inbound_statuses().get("ap:ep-1"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == port
    ));
    restarted.shutdown().await;
}

#[tokio::test]
async fn global_lan_sharing_rebinds_all_enabled_local_inbounds() {
    let port_a = free_port("0.0.0.0", &[]);
    let port_b = loop {
        let candidate = free_port("0.0.0.0", &[]);
        if candidate != port_a {
            break candidate;
        }
    };
    let mut cfg = base_config();
    cfg.endpoints = vec![
        local_inbound_endpoint("ep-1", "us3-a"),
        local_inbound_endpoint("ep-2", "us3-b"),
    ];
    cfg.selected = "ep-1".into();
    cfg.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![
            local_inbound_entry("ep-1", "us3-a", port_a, true),
            local_inbound_entry("ep-2", "us3-b", port_b, true),
        ],
        ..Default::default()
    });
    let options = || RuntimeOptions {
        profile: ResourceProfile::Soft,
        protector: None,
        local_proxy_listen: None,
        vlan_priority_cidrs: None,
        vlan_tcp_dialer: None,
    };
    let runtime = ClientRuntime::start(&cfg, options()).await.expect("start");
    for (key, port) in [("ap:ep-1", port_a), ("ap:ep-2", port_b)] {
        assert!(matches!(
            runtime.local_inbound_statuses().get(key),
            Some(LocalInboundRuntimeStatus::Listening { addr })
                if addr.port() == port && addr.ip().is_loopback()
        ));
    }

    cfg.ingress.as_mut().expect("ingress").allow_lan = true;
    runtime.reload(&cfg).await.expect("reload global LAN on");
    for (key, port) in [("ap:ep-1", port_a), ("ap:ep-2", port_b)] {
        assert!(matches!(
            runtime.local_inbound_statuses().get(key),
            Some(LocalInboundRuntimeStatus::Listening { addr })
                if addr.port() == port && addr.ip().is_unspecified()
        ));
    }

    cfg.ingress.as_mut().expect("ingress").allow_lan = false;
    runtime.reload(&cfg).await.expect("reload global LAN off");
    for (key, port) in [("ap:ep-1", port_a), ("ap:ep-2", port_b)] {
        assert!(matches!(
            runtime.local_inbound_statuses().get(key),
            Some(LocalInboundRuntimeStatus::Listening { addr })
                if addr.port() == port && addr.ip().is_loopback()
        ));
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn system_proxy_lan_binding_uses_global_flag() {
    let port = free_port("0.0.0.0", &[]);
    let mut cfg = base_config();
    cfg.ingress = Some(ClientIngressConfig {
        mixed_listen: format!("127.0.0.1:{port}").parse().unwrap(),
        allow_lan: true,
        ..Default::default()
    });
    let listen = local_inbounds::mixed_listen_bind_addr(&cfg);
    assert!(listen.ip().is_unspecified());
    let runtime = ClientRuntime::start(
        &cfg,
        RuntimeOptions {
            profile: ResourceProfile::Soft,
            protector: None,
            local_proxy_listen: Some(listen),
            vlan_priority_cidrs: None,
            vlan_tcp_dialer: None,
        },
    )
    .await
    .expect("start");
    assert!(matches!(
        runtime.local_proxy_addr(),
        Some(addr) if addr.port() == port && addr.ip().is_unspecified()
    ));
    runtime.shutdown().await;
}

#[tokio::test]
async fn occupied_local_inbound_port_reports_error_without_blocking_others() {
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy");
    let occupied_port = occupied.local_addr().expect("occupied addr").port();
    let free_port = free_port("127.0.0.1", &[]);
    let mut cfg = base_config();
    cfg.endpoints = vec![
        local_inbound_endpoint("ep-1", "us3-a"),
        local_inbound_endpoint("ep-2", "us3-b"),
    ];
    cfg.selected = "ep-1".into();
    cfg.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![
            local_inbound_entry("ep-1", "us3-a", occupied_port, true),
            local_inbound_entry("ep-2", "us3-b", free_port, true),
        ],
        ..Default::default()
    });
    let runtime = ClientRuntime::start(
        &cfg,
        RuntimeOptions {
            profile: ResourceProfile::Soft,
            protector: None,
            local_proxy_listen: Some("127.0.0.1:0".parse().unwrap()),
            vlan_priority_cidrs: None,
            vlan_tcp_dialer: None,
        },
    )
    .await
    .expect("start with one occupied local inbound");
    assert!(runtime.local_proxy_addr().is_some());
    let statuses = runtime.local_inbound_statuses();
    assert!(matches!(
        statuses.get("ap:ep-1"),
        Some(LocalInboundRuntimeStatus::Error(error))
            if error.kind == LocalInboundErrorKind::PortUnavailable
                && !error.message.is_empty()
    ));
    assert!(matches!(
        statuses.get("ap:ep-2"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == free_port
    ));
    runtime.shutdown().await;
    drop(occupied);
}

#[tokio::test]
async fn unavailable_local_inbound_target_reports_error_without_blocking_others() {
    let rejected_port = free_port("127.0.0.1", &[]);
    let good_port = free_port("127.0.0.1", &[rejected_port]);
    let mut cfg = base_config();
    cfg.endpoints = vec![local_inbound_endpoint("ep-good", "us3-good")];
    cfg.selected = "ep-good".into();
    cfg.routing.proxy_groups = vec![landing_group("🛬 reject", &["REJECT"])];
    cfg.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![
            LocalInboundConfig {
                target: LocalInboundTarget::LandingGroup {
                    name: "🛬 reject".into(),
                },
                enabled: true,
                port: Some(rejected_port),
            },
            local_inbound_entry("ep-good", "us3-good", good_port, true),
        ],
        ..Default::default()
    });
    let runtime = ClientRuntime::start(
        &cfg,
        RuntimeOptions {
            profile: ResourceProfile::Soft,
            protector: None,
            local_proxy_listen: None,
            vlan_priority_cidrs: None,
            vlan_tcp_dialer: None,
        },
    )
    .await
    .expect("start with one unavailable local inbound target");
    let statuses = runtime.local_inbound_statuses();
    assert!(matches!(
        statuses.get("landing:🛬 reject"),
        Some(LocalInboundRuntimeStatus::Error(error))
            if error.kind == LocalInboundErrorKind::TargetUnavailable
                && error.message.contains("target unavailable")
    ));
    assert!(matches!(
        statuses.get("ap:ep-good"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == good_port
    ));
    runtime.shutdown().await;
}

#[tokio::test]
async fn network_change_downgrades_running_local_inbound_when_target_pool_disappears() {
    let port = free_port("127.0.0.1", &[]);
    let mut cfg = base_config();
    cfg.endpoints = vec![local_inbound_endpoint("ep-1", "us3-a")];
    cfg.selected = "ep-1".into();
    cfg.routing.proxy_groups = vec![landing_group("🛬 test", &["ep-1"])];
    cfg.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![LocalInboundConfig {
            target: LocalInboundTarget::LandingGroup {
                name: "🛬 test".into(),
            },
            enabled: true,
            port: Some(port),
        }],
        ..Default::default()
    });
    let options = RuntimeOptions {
        profile: ResourceProfile::Soft,
        protector: None,
        local_proxy_listen: None,
        vlan_priority_cidrs: None,
        vlan_tcp_dialer: None,
    };
    let runtime = ClientRuntime::start(&cfg, options)
        .await
        .expect("start with running local inbound");
    assert!(matches!(
        runtime.local_inbound_statuses().get("landing:🛬 test"),
        Some(LocalInboundRuntimeStatus::Listening { addr }) if addr.port() == port
    ));

    let mut unavailable = cfg.clone();
    unavailable.routing.proxy_groups[0].proxies = vec!["REJECT".into()];
    runtime
        .notify_network_changed(&unavailable, None)
        .await
        .expect("network change with unavailable target");
    assert!(matches!(
        runtime.local_inbound_statuses().get("landing:🛬 test"),
        Some(LocalInboundRuntimeStatus::Error(error))
            if error.kind == LocalInboundErrorKind::TargetUnavailable
                && error.message.contains("target unavailable")
    ));
    runtime.shutdown().await;
}

#[test]
fn projection_quota_persists_roundtrip_and_clears_on_mihomo() {
    let fixture = include_str!("../../../docs/specs/managed-client/fixtures/projection-v1.json");
    let report = crate::subscription::import_text(fixture, "client-key").expect("import fixture");
    let policy = report.policy.expect("policy");
    let quota = policy.quota.clone().expect("quota must be retained");
    assert!(quota.read_only);
    assert!(!quota.usage_included);
    assert_eq!(quota.limits.len(), 1);
    assert_eq!(quota.limits[0].node_id, "node-a");
    assert!(matches!(
        quota.limits[0].quota_reset,
        ProjectedQuotaReset::Monthly {
            day_of_month: 1,
            tz_offset_minutes: None
        }
    ));

    let mut cfg = base_config();
    cfg.projection = Some(ProjectionState {
        generation: policy.generation,
        interval_secs: policy.interval_secs,
        preferred_selected: policy.preferred_selected,
        quota: Some(quota),
        virtual_lans: None,
    });
    let dir = std::env::temp_dir().join(format!("xp-client-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    crate::store::save(&path, &cfg).expect("save config");
    let loaded = ClientConfig::load(&path).expect("reload config");
    assert_eq!(
        loaded
            .projection
            .as_ref()
            .and_then(|p| p.quota.as_ref())
            .map(|q| q.limits.len()),
        Some(1)
    );
    let device_id = crate::store::ensure_device_id(&path).expect("device id");
    assert!(!device_id.is_empty());
    assert_eq!(
        crate::store::ensure_device_id(&path).expect("reuse device id"),
        device_id
    );
    // Legacy router JSON without `ingress` or `quota` loads cleanly.
    let legacy = serde_json::json!({
        "schema_version": 1,
        "tun": { "name": "xp0", "mtu": 1420 },
        "limits": { "max_connections": 256, "tcp_buffer_kib": 8 },
        "dns": { "upstream": "1.1.1.1:53", "cache_entries": 512 }
    });
    let parsed: ClientConfig = serde_json::from_value(legacy).expect("legacy loads");
    assert!(parsed.ingress.is_none());
    assert!(parsed.projection.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn notify_network_changed_resets_stale_health_and_keeps_active_on_error() {
    let mut cfg = base_config();
    cfg.endpoints.push(crate::config::Endpoint {
        id: "ep-a".to_owned(),
        name: "node-a".to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            address: "127.0.0.1:1".to_owned(),
            transport: crate::config::TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
            },
            dialer_proxy: None,
        },
    });
    cfg.selected = "ep-a".to_owned();
    let runtime = ClientRuntime::start(
        &cfg,
        RuntimeOptions {
            profile: ResourceProfile::Soft,
            protector: None,
            local_proxy_listen: None,
            vlan_priority_cidrs: None,
            vlan_tcp_dialer: None,
        },
    )
    .await
    .expect("start runtime");
    let gen_before = runtime.status().generation;
    runtime
        .dispatcher()
        .snapshot()
        .rules
        .groups
        .health()
        .record("ep-a", "https://example.test/204", false, 4_000);
    assert!(
        runtime
            .dispatcher()
            .snapshot()
            .rules
            .groups
            .health()
            .is_known_unhealthy("ep-a")
    );

    let gen_after = runtime
        .notify_network_changed(&cfg, None)
        .await
        .expect("network reset");
    assert!(gen_after > gen_before);
    assert!(
        !runtime
            .dispatcher()
            .snapshot()
            .rules
            .groups
            .health()
            .is_known_unhealthy("ep-a"),
        "network change must clear stale unhealthy marks"
    );

    // Invalid config during network reset must leave runtime Active and protector unchanged.
    let mut bad_cfg = cfg.clone();
    bad_cfg.limits.max_connections = 0;
    let unused_protector = socket_protector_fn(|_fd, _v6| Err(io::Error::other("unused")));
    assert!(
        runtime
            .notify_network_changed(&bad_cfg, Some(unused_protector))
            .await
            .is_err()
    );
    assert_eq!(runtime.status().state, RuntimeState::Active);
    assert!(
        runtime.fetch_options().protector.is_none(),
        "rejected network reset must not overwrite active protector"
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn direct_connect_addresses_fails_over_to_second_address() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed");
    let closed_addr = closed.local_addr().expect("addr");
    drop(closed);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind open");
    let open_addr = listener.local_addr().expect("addr");
    let accept_task = tokio::spawn(async move { listener.accept().await });

    let stream = crate::dispatch::direct_connect_addresses_with_timeout(
        &[closed_addr, open_addr],
        "multi.test",
        None,
        std::time::Duration::from_millis(200),
        Some(std::time::Duration::from_secs(1)),
    )
    .await
    .expect("must fail over to second address");
    drop(stream);
    accept_task.await.expect("join").expect("accepted");

    let exhausted = crate::dispatch::direct_connect_addresses_with_timeout(
        &[closed_addr],
        "multi.test",
        None,
        std::time::Duration::from_millis(200),
        Some(std::time::Duration::ZERO),
    )
    .await
    .err()
    .expect("zero total budget must fail immediately");
    assert_eq!(exhausted.kind(), io::ErrorKind::TimedOut);
}
