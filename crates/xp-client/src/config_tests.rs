use super::*;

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
            upstream: "1.1.1.1:53".into(),
            bootstrap_upstream: None,
            cache_entries: 512,
        },
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        ingress: None,
        routing: RoutingConfig::default(),
    }
}

fn hysteria2(address: &str) -> ServerConfig {
    ServerConfig {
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
            server: hysteria2("a.example.com:443"),
        },
        Endpoint {
            id: "b".into(),
            name: "same".into(),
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
            server: hysteria2("a.example.com:443"),
        },
        Endpoint {
            id: "b".into(),
            name: "b".into(),
            server: hysteria2("b.example.com:443"),
        },
    ];
    projected.projection = Some(ProjectionState {
        generation: "g".into(),
        interval_secs: Some(1800),
        preferred_selected: "b".into(),
        quota: None,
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
    });
    assert_eq!(projected.effective_interval_secs(), Some(60));

    // A preference the current set cannot resolve falls back to the first endpoint.
    projected.selected.clear();
    projected.projection = Some(ProjectionState {
        generation: "g".into(),
        interval_secs: None,
        preferred_selected: "gone".into(),
        quota: None,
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
        server: hysteria2("hy.example.com:8443"),
    });
    broken.wan_iface = None;
    assert!(broken.validate().is_err());
}

/// A REALITY endpoint with decodable material, so a test changes one field at a time.
fn reality(public_key: &str) -> ServerConfig {
    ServerConfig {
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
        server: reality("pubkeyA"),
    });
    let error = broken.validate().expect_err("must reject the public key");
    assert!(format!("{error}").contains("edge"), "{error}");

    let mut broken = config();
    broken.endpoints.push(Endpoint {
        id: "a".into(),
        name: "ss".into(),
        server: ServerConfig {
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
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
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
        lazy: false,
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
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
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
        lazy: false,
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
            server: hysteria2("not-a-host-port"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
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
            server: hysteria2("127.0.0.1:24443"),
        },
        Endpoint {
            id: "b".into(),
            name: "B".into(),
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
        lazy: false,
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
