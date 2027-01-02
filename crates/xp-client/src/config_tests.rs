use super::*;
use crate::routing::PolicyTarget;
use std::sync::Arc;

fn config() -> ClientConfig {
    ClientConfig {
        schema_version: 1,
        wan_iface: Some("wan".into()),
        tun: TunConfig {
            name: "xp0".into(),
            mtu: 1420,
        },
        limits: LimitsConfig {
            max_connections: 256,
            tcp_buffer_kib: 8,
        },
        dns: DnsConfig {
            cache_max_size: 512,
            ..DnsConfig::default()
        },
        sniffer: Default::default(),
        diagnostics: Default::default(),
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: BTreeMap::new(),
        ingress: None,
        routing: RoutingConfig::default(),
    }
}

fn hysteria2(address: &str) -> ServerConfig {
    ServerConfig {
        dialer_proxy: None,
        address: address.into(),
        transport: TransportConfig::Hysteria2 {
            server_name: "hy.example.com".into(),
            auth: "secret".into(),
            cert_pin_sha256: None,
            obfs_password: None,
            allow_insecure: false,
        },
    }
}

#[test]
fn accepts_the_shipped_document() {
    config().validate().expect("defaults are valid");
}

#[test]
fn direct_mode_runs_without_an_endpoint_but_global_needs_one() {
    let mut direct = config();
    direct.routing.mode = crate::routing::RoutingMode::Direct;
    direct.wan_iface = None;
    direct.validate().expect("direct document is valid");
    assert!(direct.core_can_run());

    let mut global = direct;
    global.routing.mode = crate::routing::RoutingMode::Global;
    global
        .validate()
        .expect("empty set is still a valid document");
    assert!(!global.core_can_run());
}

#[test]
fn rejects_invalid_local_rules_but_keeps_subscription_diagnostics() {
    let mut invalid = config();
    invalid.routing.rules = vec!["GEOIP,CN,DIRECT".into()];
    assert!(invalid.validate().is_err());

    let mut lenient = config();
    lenient.routing.subscription_rules = vec!["GEOIP,CN,DIRECT".into()];
    lenient.validate().expect("subscription rule is skipped");
    let compiled = lenient.routing.compile().expect("compiles");
    assert_eq!(compiled.diagnostics.len(), 1);
}

#[test]
fn hard_profile_rejects_settings_above_its_ceiling() {
    let mut config = config();
    config.limits.max_connections = 1000;
    config
        .validate_with(ResourceProfile::Soft)
        .expect("soft allows the larger value");
    let error = config
        .validate_with(ResourceProfile::Hard)
        .expect_err("hard must refuse it");
    assert!(
        format!("{error}").contains("hard profile ceiling"),
        "{error}"
    );

    let mut rules = config;
    rules.limits.max_connections = 256;
    rules.routing.rules = vec!["DOMAIN,a.example,DIRECT".into(); 1025];
    let error = rules
        .validate_with(ResourceProfile::Hard)
        .expect_err("hard rule ceiling");
    let message = format!("{error}");
    assert!(message.contains("routing.rules"), "{message}");
    assert!(message.contains("hard profile ceiling"), "{message}");
    assert!(message.contains("1024"), "{message}");
}

#[test]
fn duplicate_endpoint_names_validate_by_unique_id() {
    let mut config = config();
    config.wan_iface = None;
    config.selected = "a".into();
    config.endpoints = vec![
        Endpoint {
            id: "a".into(),
            name: "same".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("a.example.com:443"),
        },
        Endpoint {
            id: "b".into(),
            name: "same".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("b.example.com:443"),
        },
    ];
    config
        .validate()
        .expect("duplicate display names are allowed when ids are unique");
}

#[test]
fn a_cluster_preference_fills_only_an_unpinned_choice() {
    let mut projected = config();
    projected.endpoints = vec![
        Endpoint {
            id: "a".into(),
            name: "a".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("a.example.com:443"),
        },
        Endpoint {
            id: "b".into(),
            name: "b".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("b.example.com:443"),
        },
    ];
    projected.projection = Some(ProjectionState {
        generation: "g".into(),
        interval_secs: Some(1800),
        preferred_selected: "b".into(),
        quota: None,
        virtual_lans: None,
    });
    assert_eq!(
        projected.active_server().unwrap().address,
        "b.example.com:443"
    );
    assert_eq!(projected.effective_interval_secs(), Some(1800));

    // The operator's own pick and cycle always win over the cluster's.
    projected.selected = "a".into();
    assert_eq!(
        projected.active_server().unwrap().address,
        "a.example.com:443"
    );
    projected.subscription = Some(SubscriptionConfig {
        url: "https://feed.example.com/sub".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        interval_secs: Some(60),
        import_profile_network: false,
    });
    assert_eq!(projected.effective_interval_secs(), Some(60));

    // A preference the current set cannot resolve falls back to the first endpoint.
    projected.selected.clear();
    projected.projection = Some(ProjectionState {
        generation: "g".into(),
        interval_secs: None,
        preferred_selected: "gone".into(),
        quota: None,
        virtual_lans: None,
    });
    assert_eq!(
        projected.active_server().unwrap().address,
        "a.example.com:443"
    );
    assert_eq!(projected.effective_interval_secs(), Some(60));
}

#[test]
fn rejects_a_zero_mtu_and_a_zero_connection_cap() {
    let mut broken = config();
    broken.tun.mtu = 0;
    assert!(broken.validate().is_err());

    let mut broken = config();
    broken.limits.max_connections = 0;
    assert!(broken.validate().is_err());
}

#[test]
fn rejects_a_tun_name_the_kernel_cannot_take() {
    let mut broken = config();
    broken.tun.name = "x".repeat(16);
    assert!(broken.validate().is_err());

    let mut broken = config();
    broken.tun.name = "xp/0".into();
    assert!(broken.validate().is_err());
}

#[test]
fn allows_hysteria2_while_the_wan_binding_is_set() {
    let mut bound = config();
    bound.endpoints.push(Endpoint {
        id: "a".into(),
        name: "hy".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: hysteria2("hy.example.com:8443"),
    });
    bound.validate().expect("protected hysteria2 is valid");

    bound.wan_iface = None;
    bound.validate().expect("valid without the binding");
}

#[test]
fn rejects_a_selection_that_does_not_resolve() {
    let mut broken = config();
    broken.selected = "missing".into();
    broken.endpoints.push(Endpoint {
        id: "a".into(),
        name: "hy".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: hysteria2("hy.example.com:8443"),
    });
    broken.wan_iface = None;
    assert!(broken.validate().is_err());
}

/// A REALITY endpoint with decodable material, so a test changes one field at a time.
fn reality(public_key: &str) -> ServerConfig {
    ServerConfig {
        dialer_proxy: None,
        address: "edge.example.com:443".into(),
        transport: TransportConfig::Reality {
            server_name: "edge.example.com".into(),
            server_public_key: public_key.into(),
            private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            short_id: "0123456789abcdef".into(),
            path: "/xp-xhttp".into(),
            uuid: "00000000-0000-0000-0000-000000000000".into(),
        },
    }
}

#[test]
fn rejects_a_selection_with_no_set_to_resolve_in() {
    let mut broken = config();
    broken.selected = "missing".into();
    let error = broken.validate().expect_err("must reject");
    assert!(format!("{error}").contains("missing"), "{error}");
}

#[test]
fn rejects_key_material_the_core_cannot_decode() {
    // A feed stores whatever its profile carried, so the decoder - not a non-empty check -
    // is what keeps an undecodable key off disk.
    let mut broken = config();
    broken.endpoints.push(Endpoint {
        id: "a".into(),
        name: "edge".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: reality("pubkeyA"),
    });
    let error = broken.validate().expect_err("must reject the public key");
    assert!(format!("{error}").contains("edge"), "{error}");

    let mut broken = config();
    broken.endpoints.push(Endpoint {
        id: "a".into(),
        name: "ss".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: "ss.example.com:8388".into(),
            transport: TransportConfig::Ss2022 {
                server_psk: "c2hvcnQ=".into(),
                user_psk: "c2hvcnQ=".into(),
            },
        },
    });
    assert!(broken.validate().is_err());
}

#[test]
fn accepts_the_key_material_the_core_dials_with() {
    let mut good = config();
    good.endpoints.push(Endpoint {
        id: "a".into(),
        name: "edge".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: reality("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    });
    good.validate().expect("decodable material");
}

#[test]
fn rejects_an_xhttp_path_the_core_would_refuse() {
    let bad = TransportConfig::Reality {
        server_name: "edge.example.com".into(),
        server_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        private_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        short_id: "0123456789abcdef".into(),
        path: "xp-xhttp".into(),
        uuid: "00000000-0000-0000-0000-000000000000".into(),
    };
    let mut server = ServerConfig {
        dialer_proxy: None,
        address: "edge.example.com:443".into(),
        transport: bad,
    };
    let error = validate_server("edge", &server).expect_err("relative path");
    assert!(format!("{error}").contains("XHTTP path"), "{error}");
    if let TransportConfig::Reality { path, .. } = &mut server.transport {
        path.clear();
    }
    assert!(validate_server("edge", &server).is_err());
}

#[test]
fn splits_bracketed_and_plain_addresses() {
    assert_eq!(
        split_host_port("[2001:db8::1]:443").expect("bracketed"),
        ("2001:db8::1".to_owned(), 443)
    );
    assert_eq!(
        split_host_port("edge.example.com:8443").expect("plain"),
        ("edge.example.com".to_owned(), 8443)
    );
    assert!(split_host_port("edge.example.com").is_err());
}

#[tokio::test]
async fn dynamic_group_builds_pools_and_skips_optional_bad_endpoint() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.selected = "a".into();
    cfg.endpoints = vec![
        Endpoint {
            id: "a".into(),
            name: "A".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("not-a-host-port"),
        },
    ];
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec!["MATCH,FB".into()];
    cfg.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "FB".into(),
        kind: crate::policy_groups::GroupType::Fallback,
        proxies: vec!["DIRECT".into(), "A".into(), "B".into()],
        url: Some("https://example.test/204".into()),
        interval: Some(30),
        tolerance: None,
        timeout: Some(1000),
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }];
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("dynamic group snapshot");
    assert!(snapshot.pools.contains_key("a"));
    assert!(!snapshot.pools.contains_key("b"));
    assert_eq!(
        snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("a".into())
    );
    let health = snapshot.rules.groups.health();
    health.record("a", "https://example.test/204", true, 12);
    let next =
        build_routing_snapshot_with_health(&cfg, ResourceProfile::Soft, Some(health.clone()))
            .await
            .expect("next snapshot");
    assert!(Arc::ptr_eq(&health, &next.rules.groups.health()));
}

#[tokio::test]
async fn skipped_endpoint_is_not_selected_by_a_dynamic_group() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.selected = "a".into();
    cfg.endpoints = vec![
        Endpoint {
            id: "a".into(),
            name: "A".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("not-a-host-port"),
        },
    ];
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec!["MATCH,FB".into()];
    cfg.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "FB".into(),
        kind: crate::policy_groups::GroupType::Fallback,
        proxies: vec!["B".into(), "A".into()],
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }];
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    assert_eq!(
        snapshot.rules.resolve(&PolicyTarget::Group("FB".into())),
        crate::routing::ResolvedTarget::Endpoint("a".into())
    );
}

#[tokio::test]
async fn global_legacy_proxy_builds_the_selected_endpoint_pool() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.server = Some(hysteria2("127.0.0.1:24443"));
    cfg.routing.mode = RoutingMode::Global;
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    assert!(snapshot.pools.contains_key(""));
    assert_eq!(
        snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint(String::new())
    );
}

#[tokio::test]
async fn global_ignores_unused_selected_endpoint() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.endpoints = vec![
        Endpoint {
            id: "a".into(),
            name: "A".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("not-a-host-port"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24443"),
        },
    ];
    cfg.selected = "a".into();
    cfg.routing.mode = RoutingMode::Global;
    cfg.routing.group_selections =
        std::collections::BTreeMap::from([("GLOBAL".into(), "B".into())]);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("unused selected endpoint must not block GLOBAL");
    assert!(snapshot.pools.contains_key("b"));
    assert!(!snapshot.pools.contains_key("a"));
    assert_eq!(
        snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("b".into())
    );
}

#[tokio::test]
async fn global_selected_group_fallback_builds_fallback_endpoint_pool() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.endpoints = vec![
        Endpoint {
            id: "a".into(),
            name: "A".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("not-a-host-port"),
        },
    ];
    cfg.selected = "a".into();
    cfg.routing.mode = RoutingMode::Global;
    cfg.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "S".into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: vec!["B".into(), "PROXY".into()],
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }];
    cfg.routing.group_selections =
        std::collections::BTreeMap::from([("GLOBAL".into(), "S".into()), ("S".into(), "B".into())]);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("fallback to PROXY builds the selected endpoint pool");
    assert!(snapshot.pools.contains_key("a"));
    assert!(!snapshot.pools.contains_key("b"));
    assert_eq!(
        snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("a".into())
    );
}

#[tokio::test]
async fn rule_mode_dns_route_follows_primary_group_and_failover() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.selected = "ep-a".into();
    cfg.endpoints = vec![
        Endpoint {
            id: "ep-a".into(),
            name: "A".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "ep-b".into(),
            name: "B".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24444"),
        },
    ];
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec!["MATCH,🐟 漏网之鱼".into()];
    cfg.routing.proxy_groups = vec![
        crate::policy_groups::ProxyGroup {
            name: "🚀 节点选择".into(),
            kind: crate::policy_groups::GroupType::Select,
            proxies: vec!["A".into(), "B".into()],
            url: None,
            interval: None,
            tolerance: None,
            timeout: None,
            default_selected: None,
            strategy: None,
            lazy: true,
            max_failed_times: None,
            hidden: false,
            disable_udp: false,
        },
        crate::policy_groups::ProxyGroup {
            name: "🐟 漏网之鱼".into(),
            kind: crate::policy_groups::GroupType::Select,
            proxies: vec!["🚀 节点选择".into()],
            url: None,
            interval: None,
            tolerance: None,
            timeout: None,
            default_selected: None,
            strategy: None,
            lazy: true,
            max_failed_times: None,
            hidden: false,
            disable_udp: false,
        },
    ];
    cfg.routing.group_selections =
        std::collections::BTreeMap::from([("🚀 节点选择".into(), "ep-b".into())]);
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("rule snapshot");
    assert_eq!(
        snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("ep-b".into())
    );

    // If the first endpoint cannot be resolved, Mihomo Rule mode still starts using ep-b.
    cfg.endpoints[0].server.address = "not-a-host-port".into();
    let degraded = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("degraded rule snapshot must keep starting");
    assert!(!degraded.pools.contains_key("ep-a"));
    assert!(degraded.pools.contains_key("ep-b"));
    assert_eq!(
        degraded.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("ep-b".into())
    );

    // Health-aware DNS skips an unhealthy primary selection in favor of a healthy pool.
    cfg.endpoints[0].server.address = "127.0.0.1:24443".into();
    let health_snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("healthy snapshot");
    let health = health_snapshot.rules.groups.health();
    health.record("ep-b", "https://www.gstatic.com/generate_204", false, 5000);
    health.record("ep-a", "https://www.gstatic.com/generate_204", true, 120);
    assert_eq!(
        health_snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("ep-a".into())
    );
}

fn ss2022_endpoint(id: &str, name: &str, addr: std::net::SocketAddr) -> Endpoint {
    Endpoint {
        id: id.into(),
        name: name.into(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: addr.to_string(),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".into(),
                user_psk: "AgICAgICAgICAgICAgICAg==".into(),
            },
        },
    }
}

fn basic_group(
    name: &str,
    kind: crate::policy_groups::GroupType,
    proxies: Vec<&str>,
    url: Option<&str>,
) -> crate::policy_groups::ProxyGroup {
    crate::policy_groups::ProxyGroup {
        name: name.into(),
        kind,
        proxies: proxies.into_iter().map(str::to_owned).collect(),
        url: url.map(str::to_owned),
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }
}

#[tokio::test]
async fn rule_mode_connect_dns_fails_over_to_backup_pool() {
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind dead port");
    let dead_addr = dead_listener.local_addr().expect("dead local addr");
    drop(dead_listener);

    let live_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind live port");
    let live_addr = live_listener.local_addr().expect("live local addr");
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted_flag = accepted.clone();
    let server_task = tokio::spawn(async move {
        let (stream, _) = live_listener.accept().await.expect("accept backup dns");
        accepted_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let server_cfg = xp_proxy_core::ss2022::ServerConfig {
            server_psk: xp_proxy_core::ss2022::decode_psk_b64("AQEBAQEBAQEBAQEBAQEBAQ==")
                .expect("server psk"),
            users: vec![xp_proxy_core::ss2022::ServerUser {
                user_id: "u1".into(),
                psk: xp_proxy_core::ss2022::decode_psk_b64("AgICAgICAgICAgICAgICAg==")
                    .expect("user psk"),
            }],
        };
        let replay =
            xp_proxy_core::ss2022::ReplayCache::new(64, std::time::Duration::from_secs(60));
        let _ = xp_proxy_core::ss2022::accept_tcp(stream, &server_cfg, &replay).await;
    });

    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.selected = "ep-dead".into();
    cfg.endpoints = vec![
        ss2022_endpoint("ep-dead", "Dead", dead_addr),
        ss2022_endpoint("ep-live", "Live", live_addr),
    ];
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec!["MATCH,🚀 节点选择".into()];
    cfg.routing.proxy_groups = vec![basic_group(
        "🚀 节点选择",
        crate::policy_groups::GroupType::Select,
        vec!["Dead", "Live"],
        None,
    )];
    let snapshot = build_routing_snapshot(&cfg, ResourceProfile::Soft)
        .await
        .expect("rule snapshot");
    assert_eq!(
        snapshot.dns_route(),
        crate::dispatch::DnsRoute::Endpoint("ep-dead".into())
    );
    let dispatcher = crate::dispatch::Dispatcher::new(snapshot);
    let flow = dispatcher
        .connect_dns(&xp_transport::Target::new("1.1.1.1", 53))
        .await
        .expect("connect_dns should fail over to live backup pool");
    drop(flow);
    server_task.await.expect("server task");
    assert!(accepted.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn session_view_uses_live_routing_and_https_latency() {
    let mut cfg = config();
    cfg.wan_iface = None;
    cfg.selected = "ep-a".into();
    cfg.endpoints = vec![
        Endpoint {
            id: "ep-a".into(),
            name: "A".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "ep-b".into(),
            name: "B".into(),
            node_id: None,
            node_name: None,
            region: None,
            server: hysteria2("127.0.0.1:24444"),
        },
    ];
    cfg.routing.mode = RoutingMode::Rule;
    cfg.routing.rules = vec!["MATCH,🐟 自动".into()];
    cfg.routing.proxy_groups = vec![
        basic_group(
            "🚀 节点选择",
            crate::policy_groups::GroupType::Select,
            vec!["A", "B"],
            None,
        ),
        basic_group(
            "🐟 自动",
            crate::policy_groups::GroupType::Fallback,
            vec!["A", "B"],
            Some("https://www.gstatic.com/generate_204"),
        ),
    ];
    let policy_endpoints: Vec<crate::policy_groups::PolicyEndpoint> = cfg
        .endpoints
        .iter()
        .map(|ep| crate::policy_groups::PolicyEndpoint {
            id: ep.id.clone(),
            name: ep.name.clone(),
        })
        .collect();
    let live_routing = cfg
        .routing
        .compile_with_context(
            ResourceProfile::Soft.max_rules(),
            crate::policy_groups::PolicyContext {
                endpoints: &policy_endpoints,
                selected_endpoint: Some("ep-a"),
                legacy_server: false,
            },
        )
        .expect("compile live routing");
    let health = live_routing.groups.health();
    health.record("ep-a", "https://www.gstatic.com/generate_204", false, 5000);
    health.record("ep-b", "https://www.gstatic.com/generate_204", true, 123);

    let view = crate::session_view::build_session_view(crate::session_view::ViewInputs {
        config: &cfg,
        profile: ResourceProfile::Soft,
        connected: true,
        connecting: false,
        connected_seconds: 10,
        live_routing: Some(&live_routing),
        health: Some(health.as_ref()),
        last_sync_error: None,
        metrics: crate::metrics::Metrics::new().snapshot(),
        vlan_statuses: &[],
        vlan_peer_public_key: None,
    });
    let fallback = view
        .groups
        .iter()
        .find(|g| g.name == "🐟 自动")
        .expect("fallback group");
    assert_eq!(fallback.resolution_text, "B");
    assert!(fallback.has_latency);
    assert_eq!(fallback.latency_text, "123 ms");

    let select = view
        .groups
        .iter()
        .find(|g| g.name == "🚀 节点选择")
        .expect("select group");
    let member_b = select
        .members
        .iter()
        .find(|m| m.name == "B")
        .expect("member B");
    assert!(member_b.has_latency);
    assert_eq!(member_b.latency_text, "123 ms");
}

#[test]
fn validate_rejects_dialer_proxy_cycles_and_hysteria2_chaining() {
    let mut cfg = config();
    let mut hy2 = hysteria2("198.51.100.10:443");
    hy2.dialer_proxy = Some("DIRECT".to_owned());
    cfg.endpoints = vec![Endpoint {
        id: "h1".into(),
        name: "h1".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: hy2,
    }];
    cfg.selected = "h1".into();
    let err = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("hy2 dialer_proxy must fail");
    assert!(err.to_string().contains("hysteria2"), "{err}");

    let mk_ss = |id: &str, dp: Option<&str>| Endpoint {
        id: id.into(),
        name: id.into(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address: "198.51.100.10:8388".into(),
            dialer_proxy: dp.map(str::to_owned),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".into(),
                user_psk: "AgICAgICAgICAgICAgICAg==".into(),
            },
        },
    };
    cfg.endpoints = vec![mk_ss("ep-a", Some("ep-b")), mk_ss("ep-b", Some("ep-a"))];
    cfg.selected = "ep-a".into();
    let err = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("direct A<->B cycle must fail");
    assert!(err.to_string().contains("cycle"), "{err}");

    cfg.endpoints = vec![mk_ss("ep-a", Some("Relay"))];
    cfg.routing.proxy_groups = vec![basic_group(
        "Relay",
        crate::policy_groups::GroupType::UrlTest,
        vec!["ep-a"],
        None,
    )];
    let err = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("group cycle must fail");
    assert!(err.to_string().contains("cycle"), "{err}");
}

#[test]
fn validate_catches_depth_five_chain_regardless_of_endpoint_order() {
    let mk_ss = |id: &str, dp: Option<&str>| Endpoint {
        id: id.into(),
        name: id.into(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address: "198.51.100.10:8388".into(),
            dialer_proxy: dp.map(str::to_owned),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".into(),
                user_psk: "AgICAgICAgICAgICAgICAg==".into(),
            },
        },
    };
    let mut cfg = config();
    // Ordered so B..F are memoized before A is visited (A -> B -> C -> D -> E -> F, depth 5).
    cfg.endpoints = vec![
        mk_ss("B", Some("C")),
        mk_ss("C", Some("D")),
        mk_ss("D", Some("E")),
        mk_ss("E", Some("F")),
        mk_ss("F", None),
        mk_ss("A", Some("B")),
    ];
    cfg.selected = "A".into();
    let err = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("depth-5 chain must fail even when suffix is validated first");
    assert!(err.to_string().contains("maximum depth"), "{err}");
}

#[test]
fn endpoint_fingerprints_change_when_relay_hop_changes() {
    let mk_ss = |id: &str, addr: &str, dp: Option<&str>| Endpoint {
        id: id.into(),
        name: id.into(),
        node_id: None,
        node_name: None,
        region: None,
        server: ServerConfig {
            address: addr.into(),
            dialer_proxy: dp.map(str::to_owned),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".into(),
                user_psk: "AgICAgICAgICAgICAgICAg==".into(),
            },
        },
    };
    let mut cfg = config();
    cfg.endpoints = vec![
        mk_ss("hop", "198.51.100.10:8388", None),
        mk_ss("chain", "198.51.100.11:8388", Some("  Relay  ")),
    ];
    cfg.routing.proxy_groups = vec![basic_group(
        "Relay",
        crate::policy_groups::GroupType::UrlTest,
        vec!["  hop  "],
        None,
    )];
    let before = cfg.endpoint_fingerprints();
    cfg.endpoints[0].server.address = "198.51.100.99:8388".into();
    let after = cfg.endpoint_fingerprints();
    assert_ne!(before.get("chain"), after.get("chain"));
}
