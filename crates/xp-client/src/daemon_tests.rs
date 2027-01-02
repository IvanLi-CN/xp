use super::*;
use crate::config::{DnsConfig, LimitsConfig, TunConfig};
use crate::daemon_util::{REDACTED, replace_subscription_rules};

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
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: BTreeMap::new(),
        ingress: None,
        routing: crate::routing::RoutingConfig::default(),
    }
}

fn endpoint(id: &str, name: &str, address: &str) -> crate::config::Endpoint {
    crate::config::Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: address.to_owned(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    }
}

fn select_group(name: &str, proxies: &[&str]) -> crate::policy_groups::ProxyGroup {
    crate::policy_groups::ProxyGroup {
        name: name.to_owned(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: proxies.iter().map(|member| (*member).to_owned()).collect(),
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
    }
}

#[test]
fn refuses_a_document_that_hands_the_marker_back() {
    let value = json!({ "dns": { "upstream": REDACTED } });
    let error = reject_redacted(&value).expect_err("must refuse");
    assert!(format!("{error}").contains("dns.upstream"), "{error}");
}

#[test]
fn accepts_a_document_without_the_marker() {
    reject_redacted(&json!({ "dns": { "upstream": "1.1.1.1:53" } })).expect("clean");
}

#[test]
fn names_the_fields_a_restart_owns() {
    let previous = config();
    assert!(restart_required(&previous, &config()).is_empty());
    let mut next = config();
    next.tun.mtu = 1400;
    next.dns.cache_entries = 128;
    assert_eq!(restart_required(&previous, &next), vec!["tun", "dns"]);
}

#[test]
fn share_link_import_keeps_subscription_rules() {
    let mut current = config();
    current.routing.subscription_rules = vec!["DOMAIN,example.com,PROXY".into()];
    replace_subscription_rules(&mut current, None);
    assert_eq!(
        current.routing.subscription_rules,
        vec!["DOMAIN,example.com,PROXY".to_string()]
    );
    replace_subscription_rules(&mut current, Some(vec!["MATCH,DIRECT".into()]));
    assert_eq!(
        current.routing.subscription_rules,
        vec!["MATCH,DIRECT".to_string()]
    );
}

#[test]
fn remap_drops_vanished_endpoint_references() {
    let endpoint = |id: &str, name: &str, address: &str| crate::config::Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: address.to_owned(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    };
    let old = vec![
        endpoint("old-a", "A", "a.example.com:443"),
        endpoint("old-b", "B", "b.example.com:443"),
    ];
    let mut next = config();
    next.endpoints = vec![endpoint("new-a", "A", "a.example.com:443")];
    next.selected = "old-a".into();
    next.projection = Some(crate::config::ProjectionState {
        generation: "g".into(),
        interval_secs: None,
        preferred_selected: "old-b".into(),
        quota: None,
        virtual_lans: None,
    });
    let mut group = crate::policy_groups::ProxyGroup {
        name: "G".into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: vec![
            "old-a".into(),
            "old-b".into(),
            "DIRECT".into(),
            "OtherGroup".into(),
        ],
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected: Some("old-b".into()),
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    };
    group.name = "G".into();
    next.routing.proxy_groups = vec![group];
    next.routing.group_selections = std::collections::BTreeMap::from([
        ("G".to_owned(), "old-b".to_owned()),
        ("GLOBAL".to_owned(), "old-a".to_owned()),
        ("Keep".to_owned(), "OtherGroup".to_owned()),
    ]);
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(
        next.routing.proxy_groups[0].proxies,
        vec!["new-a", "DIRECT", "OtherGroup"]
    );
    assert_eq!(next.routing.proxy_groups[0].default_selected, None);
    assert_eq!(next.selected, "new-a");
    assert_eq!(
        next.projection
            .as_ref()
            .expect("projection")
            .preferred_selected,
        ""
    );
    assert_eq!(
        next.routing.group_selections,
        std::collections::BTreeMap::from([
            ("GLOBAL".to_owned(), "new-a".to_owned()),
            ("Keep".to_owned(), "OtherGroup".to_owned()),
        ])
    );
}

#[test]
fn remap_follows_same_name_and_preserves_stable_ids() {
    let endpoint = |id: &str, name: &str, address: &str| crate::config::Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: address.to_owned(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    };
    let old = vec![
        endpoint("old-hk", "HK", "a.example.com:443"),
        endpoint("stable", "Stable", "old.example.com:443"),
    ];
    let mut next = config();
    next.endpoints = vec![
        endpoint("new-hk", "HK", "b.example.com:443"),
        endpoint("stable", "Stable Renamed", "new.example.com:443"),
    ];
    next.selected = "old-hk".into();
    next.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "G".into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: vec!["HK".into(), "stable".into(), "DIRECT".into()],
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
    next.routing.group_selections =
        std::collections::BTreeMap::from([("G".to_owned(), "stable".to_owned())]);
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(
        next.routing.proxy_groups[0].proxies,
        vec!["new-hk", "stable", "DIRECT"]
    );
    assert_eq!(next.selected, "new-hk");
    assert_eq!(
        next.routing.group_selections.get("G").map(String::as_str),
        Some("stable")
    );
}

#[test]
fn remap_follows_local_inbound_access_point_targets() {
    use crate::ingress_config::{ClientIngressConfig, LocalInboundConfig, LocalInboundTarget};
    let old = vec![
        endpoint("old-a", "A", "a.example.com:443"),
        endpoint("stable", "Stable", "s.example.com:443"),
        endpoint("gone", "Gone", "g.example.com:443"),
    ];
    let mut next = config();
    next.endpoints = vec![
        endpoint("new-a", "A", "a.example.com:443"),
        endpoint("stable", "Stable Renamed", "s.example.com:443"),
    ];
    next.ingress = Some(ClientIngressConfig {
        local_inbounds: vec![
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "old-a".into(),
                    name: "A".into(),
                },
                enabled: true,
                port: Some(40001),
            },
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "stable".into(),
                    name: "Stable".into(),
                },
                enabled: true,
                port: Some(40002),
            },
            LocalInboundConfig {
                target: LocalInboundTarget::AccessPoint {
                    endpoint_id: "gone".into(),
                    name: "Gone".into(),
                },
                enabled: true,
                port: Some(40003),
            },
            LocalInboundConfig {
                target: LocalInboundTarget::LandingGroup {
                    name: "🛬 Local".into(),
                },
                enabled: true,
                port: Some(40004),
            },
        ],
        ..Default::default()
    });
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    let entries = &next.ingress.as_ref().expect("ingress").local_inbounds;
    let by_key: BTreeMap<String, &LocalInboundConfig> =
        entries.iter().map(|entry| (entry.key(), entry)).collect();
    let remapped = by_key.get("ap:new-a").expect("remapped access point");
    assert!(remapped.enabled);
    assert_eq!(remapped.port, Some(40001));
    assert_eq!(remapped.target.label(), "A");
    let renamed = by_key.get("ap:stable").expect("stable access point");
    assert_eq!(renamed.target.label(), "Stable Renamed");
    let retained = by_key.get("ap:gone").expect("retained access point");
    assert!(retained.enabled);
    assert_eq!(retained.port, Some(40003));
    assert!(by_key.contains_key("landing:🛬 Local"));

    let old_second = next.endpoints.clone();
    next.endpoints
        .push(endpoint("new-gone", "Gone", "g.example.com:443"));
    crate::daemon_util::remap_endpoint_references(&mut next, &old_second);
    let entries = &next.ingress.as_ref().expect("ingress").local_inbounds;
    let restored = entries
        .iter()
        .find(|entry| entry.key() == "ap:new-gone")
        .expect("retained access point restored by name");
    assert!(restored.enabled);
    assert_eq!(restored.port, Some(40003));
    assert!(entries.iter().all(|entry| entry.key() != "ap:gone"));
}

#[test]
fn remap_keeps_duplicate_endpoint_name_references() {
    let endpoint = |id: &str, name: &str, address: &str| crate::config::Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: address.to_owned(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    };
    let old = vec![
        endpoint("a1", "HK", "x.example.com:443"),
        endpoint("a2", "HK", "y.example.com:443"),
    ];
    let mut next = config();
    next.endpoints = vec![
        endpoint("n1", "HK", "x.example.com:443"),
        endpoint("n2", "HK", "y.example.com:443"),
    ];
    next.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "G".into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: vec!["HK".into(), "DIRECT".into()],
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
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(next.routing.proxy_groups[0].proxies, vec!["n1", "DIRECT"]);
}

#[test]
fn remap_rewrites_local_rule_endpoint_targets() {
    let endpoint = |id: &str, name: &str, address: &str| crate::config::Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: address.to_owned(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    };
    let old = vec![
        endpoint("old-hk", "HK", "a.example.com:443"),
        endpoint("gone", "Gone", "g.example.com:443"),
    ];
    let mut next = config();
    next.endpoints = vec![endpoint("new-hk", "HK", "b.example.com:443")];
    next.routing.rules = vec![
        "DOMAIN,example.com,HK".into(),
        "DOMAIN-REGEX,^a,b$,HK".into(),
        "MATCH,Gone".into(),
        "MATCH,DIRECT".into(),
    ];
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(
        next.routing.rules,
        vec![
            "DOMAIN,example.com,new-hk",
            "DOMAIN-REGEX,^a,b$,new-hk",
            "MATCH,REJECT",
            "MATCH,DIRECT",
        ]
    );
}

#[test]
fn prune_keeps_local_rule_group_fail_closed() {
    let mut next = config();
    next.routing.rules = vec!["MATCH,G".into()];
    next.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "G".into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: Vec::new(),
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
    crate::daemon_util::prune_empty_groups(&mut next);
    assert_eq!(next.routing.proxy_groups.len(), 1);
    assert_eq!(next.routing.proxy_groups[0].proxies, vec!["REJECT"]);
}

#[test]
fn prune_removes_groups_left_empty_after_endpoint_removal() {
    let mut next = config();
    let old = vec![crate::config::Endpoint {
        id: "old-a".into(),
        name: "A".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: "a.example.com:443".into(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    }];
    let group = |name: &str, members: &[&str]| crate::policy_groups::ProxyGroup {
        name: name.into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: members.iter().map(|member| (*member).to_owned()).collect(),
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
    };
    next.routing.proxy_groups = vec![group("G", &["old-a"]), group("H", &["G", "DIRECT"])];
    next.routing.group_selections = std::collections::BTreeMap::from([
        ("G".to_owned(), "old-a".to_owned()),
        ("H".to_owned(), "G".to_owned()),
    ]);
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    crate::daemon_util::prune_empty_groups(&mut next);
    assert_eq!(next.routing.proxy_groups.len(), 1);
    assert_eq!(next.routing.proxy_groups[0].name, "H");
    assert_eq!(next.routing.proxy_groups[0].proxies, vec!["DIRECT"]);
    assert!(!next.routing.group_selections.contains_key("G"));
    assert!(!next.routing.group_selections.contains_key("H"));
}

#[test]
fn prune_drops_group_selections_for_removed_members() {
    let mut next = config();
    next.endpoints = vec![crate::config::Endpoint {
        id: "a".into(),
        name: "A".into(),
        node_id: None,
        node_name: None,
        region: None,
        server: crate::config::ServerConfig {
            dialer_proxy: None,
            address: "a.example.com:443".into(),
            transport: crate::config::TransportConfig::Hysteria2 {
                server_name: "hy.example.com".into(),
                auth: "secret".into(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    }];
    next.routing.proxy_groups = vec![crate::policy_groups::ProxyGroup {
        name: "G".into(),
        kind: crate::policy_groups::GroupType::Select,
        proxies: vec!["a".into(), "DIRECT".into()],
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
    next.routing.group_selections = std::collections::BTreeMap::from([
        ("G".to_owned(), "old".to_owned()),
        ("GLOBAL".to_owned(), "a".to_owned()),
    ]);
    crate::daemon_util::prune_invalid_group_selections(&mut next);
    assert_eq!(
        next.routing.group_selections,
        std::collections::BTreeMap::from([("GLOBAL".to_owned(), "a".to_owned())])
    );
}

#[test]
fn remap_preserves_group_names_that_were_old_endpoint_names() {
    let old = vec![endpoint("old-hk", "HK", "a.example.com:443")];
    let mut next = config();
    next.routing.proxy_groups = vec![select_group("HK", &["DIRECT"]), select_group("G", &["HK"])];
    next.routing.group_selections =
        std::collections::BTreeMap::from([("G".to_owned(), "HK".to_owned())]);
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(next.routing.proxy_groups[1].proxies, vec!["HK"]);
    assert_eq!(
        next.routing.group_selections.get("G").map(String::as_str),
        Some("HK")
    );
}

#[test]
fn prune_accepts_canonical_reject_selection() {
    let mut next = config();
    next.endpoints = vec![endpoint("a", "A", "a.example.com:443")];
    next.routing.proxy_groups = vec![select_group("G", &["REJECT-DROP", "a"])];
    next.routing.group_selections =
        std::collections::BTreeMap::from([("G".to_owned(), "REJECT".to_owned())]);
    crate::daemon_util::prune_invalid_group_selections(&mut next);
    assert_eq!(
        next.routing.group_selections.get("G").map(String::as_str),
        Some("REJECT")
    );
}

#[test]
fn remap_logic_rule_handles_escaped_parentheses() {
    let old = vec![endpoint("old-hk", "HK", "a.example.com:443")];
    let mut next = config();
    next.endpoints = vec![endpoint("new-hk", "HK", "b.example.com:443")];
    next.routing.rules = vec!["AND,((DOMAIN-REGEX,^foo\\)bar$),(DST-PORT,443)),old-hk".into()];
    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(
        next.routing.rules,
        vec!["AND,((DOMAIN-REGEX,^foo\\)bar$),(DST-PORT,443)),new-hk"]
    );
}

#[test]
fn routing_update_selected_syncs_global_selection() {
    let mut next = config();
    next.endpoints = vec![
        endpoint("a", "A", "a.example.com:443"),
        endpoint("b", "B", "b.example.com:443"),
    ];
    crate::daemon_util::sync_routing_selection(&mut next, Some("b".into()), None)
        .expect("selected update");
    assert_eq!(next.selected, "b");
    assert_eq!(
        next.routing
            .group_selections
            .get("GLOBAL")
            .map(String::as_str),
        Some("b")
    );
}

#[test]
fn routing_update_global_endpoint_syncs_selected() {
    let mut next = config();
    next.endpoints = vec![
        endpoint("a", "A", "a.example.com:443"),
        endpoint("b", "B", "b.example.com:443"),
    ];
    crate::daemon_util::sync_routing_selection(&mut next, None, Some("B".into()))
        .expect("global update");
    assert_eq!(next.selected, "b");
    assert_eq!(
        next.routing
            .group_selections
            .get("GLOBAL")
            .map(String::as_str),
        Some("B")
    );
}

#[test]
fn routing_update_rejects_conflicting_selected_and_global() {
    let mut next = config();
    next.endpoints = vec![
        endpoint("a", "A", "a.example.com:443"),
        endpoint("b", "B", "b.example.com:443"),
    ];
    let error =
        crate::daemon_util::sync_routing_selection(&mut next, Some("a".into()), Some("b".into()))
            .expect_err("conflict must be rejected");
    assert!(format!("{error}").contains("disagree"), "{error}");
}

#[test]
fn routing_update_global_group_keeps_selected_endpoint() {
    let mut next = config();
    next.endpoints = vec![endpoint("a", "A", "a.example.com:443")];
    next.selected = "a".into();
    crate::daemon_util::sync_routing_selection(&mut next, None, Some("G".into()))
        .expect("group global");
    assert_eq!(next.selected, "a");
    assert_eq!(
        next.routing
            .group_selections
            .get("GLOBAL")
            .map(String::as_str),
        Some("G")
    );
}

#[test]
fn remap_and_prune_drop_chained_endpoint_when_hop_vanishes() {
    let old_hop = endpoint("old-hop", "Hop", "hop.example.com:443");
    let mut chained = endpoint("land-chain", "Land-chain", "land.example.com:443");
    chained.server.dialer_proxy = Some("old-hop".to_owned());
    let keep = endpoint("keep", "Keep", "keep.example.com:443");
    let old = vec![old_hop, chained.clone(), keep.clone()];

    let mut next = config();
    next.endpoints = vec![chained, keep];
    next.selected = "land-chain".to_owned();
    next.routing.proxy_groups = vec![select_group("G", &["land-chain", "keep"])];
    next.routing.group_selections =
        std::collections::BTreeMap::from([("G".to_owned(), "land-chain".to_owned())]);

    crate::daemon_util::remap_endpoint_references(&mut next, &old);
    assert_eq!(
        next.endpoints[0].server.dialer_proxy.as_deref(),
        Some("old-hop"),
        "remap must not clear dialer_proxy to direct when hop disappears"
    );

    crate::daemon_util::prune_empty_groups(&mut next);
    let ids: Vec<&str> = next.endpoints.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec!["keep"]);
    assert_eq!(next.routing.proxy_groups[0].proxies, vec!["keep"]);
    assert!(next.selected.is_empty());
    assert!(!next.routing.group_selections.contains_key("G"));
}

#[test]
fn prune_empty_groups_remaps_rules_and_keeps_duplicate_surviving_name() {
    let mut bad_chain = endpoint("bad-chain", "HK", "bad.example.com:443");
    bad_chain.server.dialer_proxy = Some("missing-hop".to_owned());
    let surviving_hk = endpoint("live-hk", "HK", "live.example.com:443");

    let mut next = config();
    next.endpoints = vec![surviving_hk, bad_chain];
    next.selected = "bad-chain".to_owned();
    next.routing.proxy_groups = vec![select_group("G", &["HK"])];
    next.routing.group_selections =
        std::collections::BTreeMap::from([("G".to_owned(), "HK".into())]);
    next.routing.rules = vec!["DOMAIN-SUFFIX,example.test,bad-chain".to_owned()];

    crate::daemon_util::prune_empty_groups(&mut next);
    assert_eq!(next.endpoints.len(), 1);
    assert_eq!(next.endpoints[0].id, "live-hk");
    assert_eq!(next.routing.proxy_groups[0].proxies, vec!["HK"]);
    assert_eq!(
        next.routing.group_selections.get("G").map(String::as_str),
        Some("HK")
    );
    assert_eq!(
        next.routing.rules,
        vec!["DOMAIN-SUFFIX,example.test,REJECT"]
    );
    next.validate_with(crate::profile::ResourceProfile::Soft)
        .expect("pruned config with remapped rule must validate");
}
