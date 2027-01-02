use super::*;
use crate::config::{ServerConfig, TransportConfig};
use crate::policy_groups::{PolicyContext, PolicyEndpoint};
use crate::profile::ResourceProfile;
use crate::routing::{RoutingConfig, RoutingMode};

fn reality_ep(
    id: &str,
    name: &str,
    node_id: Option<&str>,
    node_name: Option<&str>,
    addr: &str,
) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: node_id.map(str::to_owned),
        node_name: node_name.map(str::to_owned),
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: addr.to_owned(),
            transport: TransportConfig::Reality {
                server_name: "sni.example.com".to_owned(),
                server_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned(),
                private_key: base64::Engine::encode(
                    &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                    [2u8; 32],
                ),
                short_id: "0102".to_owned(),
                path: "/xp-xhttp".to_owned(),
                uuid: "11111111-2222-3333-4444-555555555555".to_owned(),
            },
        },
    }
}

fn hy2_ep(
    id: &str,
    name: &str,
    node_id: Option<&str>,
    node_name: Option<&str>,
    addr: &str,
) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: node_id.map(str::to_owned),
        node_name: node_name.map(str::to_owned),
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: addr.to_owned(),
            transport: TransportConfig::Hysteria2 {
                server_name: "edge.example.com".to_owned(),
                auth: "u:p".to_owned(),
                cert_pin_sha256: None,
                obfs_password: None,
                allow_insecure: false,
            },
        },
    }
}

fn ss_ep(
    id: &str,
    name: &str,
    node_id: Option<&str>,
    node_name: Option<&str>,
    addr: &str,
) -> Endpoint {
    Endpoint {
        id: id.to_owned(),
        name: name.to_owned(),
        node_id: node_id.map(str::to_owned),
        node_name: node_name.map(str::to_owned),
        region: None,
        server: ServerConfig {
            dialer_proxy: None,
            address: addr.to_owned(),
            transport: TransportConfig::Ss2022 {
                server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
            },
        },
    }
}

#[test]
fn blueprint_contains_exact_public_counts_and_zero_private_rules() {
    assert_eq!(PUBLIC_BLUEPRINT_RULES.len(), 46);
    assert_eq!(PUBLIC_RULE_PROVIDERS.len(), 31);
    assert_eq!(
        PUBLIC_BLUEPRINT_RULES.last().copied(),
        Some("MATCH,🐟 漏网之鱼")
    );
    for rule in PUBLIC_BLUEPRINT_RULES {
        assert!(!rule.contains("Ivan"), "private rule leaked: {rule}");
    }
    for spec in PUBLIC_RULE_PROVIDERS {
        let url = provider_url(spec);
        assert!(
            url.starts_with("https://raw.githubusercontent.com/"),
            "{url}"
        );
        assert!(!spec.name.starts_with("Ivan"), "private provider leaked");
    }
}

#[test]
fn groups_by_node_id_and_orders_protocols_reality_hy2_ss2022() {
    let endpoints = vec![
        ss_ep(
            "ep-ss",
            "us3-ss",
            Some("n3"),
            Some("us3"),
            "us3.example:8388",
        ),
        hy2_ep(
            "ep-hy2",
            "us3-hy2",
            Some("n3"),
            Some("us3"),
            "us3.example:8443",
        ),
        reality_ep(
            "ep-rel",
            "us3-reality",
            Some("n3"),
            Some("us3"),
            "us3.example:443",
        ),
        hy2_ep(
            "ep-hk",
            "hk2-hy2",
            Some("n1"),
            Some("hk2"),
            "hk2.example:8443",
        ),
    ];
    let groups = build_blueprint_groups(&endpoints, Some("ep-hy2"));
    let us3 = groups
        .iter()
        .find(|g| g.name == "🛬 us3")
        .expect("us3 group");
    assert_eq!(us3.kind, GroupType::Fallback);
    assert_eq!(us3.proxies, vec!["ep-rel", "ep-hy2", "ep-ss"]);
    assert_eq!(us3.interval, Some(60));
    assert_eq!(us3.timeout, Some(4_000));
    assert_eq!(us3.max_failed_times, Some(3));

    let hk2 = groups
        .iter()
        .find(|g| g.name == "🛬 hk2")
        .expect("hk2 group");
    assert_eq!(hk2.proxies, vec!["ep-hk"]);

    for outer_name in ["💎 高质量", "💎 节点选择"] {
        let outer = groups.iter().find(|g| g.name == outer_name).expect("outer");
        assert!(
            !outer.proxies.iter().any(|m| m == "DIRECT"),
            "{outer_name} must not fall back to DIRECT"
        );
    }
    let hq = groups.iter().find(|g| g.name == "🔒 高质量").expect("hq");
    assert_eq!(hq.default_selected.as_deref(), Some("🛬 us3"));
}

#[test]
fn legacy_endpoints_without_node_id_group_by_server_host() {
    let endpoints = vec![
        hy2_ep("ep-a", "a-hy2", None, None, "us2.example.com:8443"),
        reality_ep("ep-b", "a-reality", None, None, "us2.example.com:443"),
        ss_ep("ep-c", "b-ss", None, None, "hk2.example.com:8388"),
    ];
    let groups = build_blueprint_groups(&endpoints, None);
    let us2 = groups
        .iter()
        .find(|g| g.name == "🛬 us2")
        .expect("us2 host group");
    assert_eq!(us2.proxies, vec!["ep-b", "ep-a"]);
    let hk2 = groups
        .iter()
        .find(|g| g.name == "🛬 hk2")
        .expect("hk2 host group");
    assert_eq!(hk2.proxies, vec!["ep-c"]);
}

#[test]
fn blueprint_compiles_cleanly_under_soft_and_hard_profiles() {
    let endpoints = vec![
        reality_ep("ep-1", "us3-r", Some("n3"), Some("us3"), "us3.example:443"),
        hy2_ep("ep-2", "us3-h", Some("n3"), Some("us3"), "us3.example:8443"),
    ];
    let policy_eps: Vec<PolicyEndpoint> = endpoints
        .iter()
        .map(|ep| PolicyEndpoint {
            id: ep.id.clone(),
            name: ep.name.clone(),
        })
        .collect();
    let cfg = RoutingConfig {
        mode: RoutingMode::Rule,
        subscription_rules: blueprint_rules(),
        proxy_groups: build_blueprint_groups(&endpoints, Some("ep-1")),
        ..Default::default()
    };
    for profile in [ResourceProfile::Soft, ResourceProfile::Hard] {
        let compiled = cfg
            .compile_with_context(
                profile.max_rules(),
                PolicyContext {
                    endpoints: &policy_eps,
                    selected_endpoint: Some("ep-1"),
                    legacy_server: false,
                },
            )
            .expect("blueprint must compile");
        assert!(compiled.groups.groups().contains_key("💎 高质量"));
        assert!(compiled.groups.groups().contains_key("💎 节点选择"));
    }
}

#[test]
fn same_node_id_groups_across_domain_and_ipv6_addresses() {
    let endpoints = vec![
        ss_ep(
            "ep-ss",
            "us3-ss",
            Some("n3"),
            Some("us3"),
            "[2001:db8::3]:8388",
        ),
        reality_ep(
            "ep-rel",
            "us3-r",
            Some("n3"),
            Some("us3"),
            "us3.example.com:443",
        ),
        hy2_ep(
            "ep-hy2",
            "us3-h",
            Some("n3"),
            Some("us3"),
            "198.51.100.3:8443",
        ),
    ];
    let groups = build_blueprint_groups(&endpoints, None);
    let node_groups: Vec<_> = groups
        .iter()
        .filter(|g| g.name.starts_with("🛬 "))
        .collect();
    assert_eq!(node_groups.len(), 1, "{node_groups:?}");
    assert_eq!(node_groups[0].name, "🛬 us3");
    assert_eq!(node_groups[0].proxies, vec!["ep-rel", "ep-hy2", "ep-ss"]);
}

#[test]
fn distinct_node_ids_sharing_a_name_get_distinct_group_names() {
    let endpoints = vec![
        reality_ep(
            "ep-a",
            "a",
            Some("node-a"),
            Some("us3"),
            "a.example.com:443",
        ),
        reality_ep(
            "ep-b",
            "b",
            Some("node-b"),
            Some("us3"),
            "b.example.com:443",
        ),
    ];
    let groups = build_blueprint_groups(&endpoints, None);
    let names: BTreeSet<&str> = groups
        .iter()
        .filter(|g| g.name.starts_with("🛬 "))
        .map(|g| g.name.as_str())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains("🛬 us3"));
    // Every endpoint lands in exactly one node group.
    for id in ["ep-a", "ep-b"] {
        let owners = groups
            .iter()
            .filter(|g| g.name.starts_with("🛬 ") && g.proxies.iter().any(|m| m == id))
            .count();
        assert_eq!(owners, 1, "{id}");
    }
}

#[test]
fn bare_ipv6_hosts_without_node_id_group_by_literal_address() {
    let endpoints = vec![
        reality_ep("ep-1", "r1", None, None, "[2001:db8::1]:443"),
        ss_ep("ep-2", "s1", None, None, "[2001:db8::1]:8388"),
        ss_ep("ep-3", "s2", None, None, "[2001:db8::2]:8388"),
    ];
    let groups = build_blueprint_groups(&endpoints, None);
    let node_groups: Vec<_> = groups
        .iter()
        .filter(|g| g.name.starts_with("🛬 "))
        .collect();
    assert_eq!(node_groups.len(), 2, "{node_groups:?}");
    let shared = node_groups
        .iter()
        .find(|g| g.proxies.len() == 2)
        .expect("same-address endpoints share a group");
    assert_eq!(shared.proxies, vec!["ep-1", "ep-2"]);
}

#[test]
fn outer_fallback_keeps_probing_leaves_of_a_degraded_selected_node() {
    let url = "https://www.gstatic.com/generate_204";
    let endpoints = vec![
        reality_ep("a-rel", "a-r", Some("na"), Some("aa"), "a.example.com:443"),
        reality_ep("b-rel", "b-r", Some("nb"), Some("bb"), "b.example.com:443"),
    ];
    let policy_eps: Vec<PolicyEndpoint> = endpoints
        .iter()
        .map(|ep| PolicyEndpoint {
            id: ep.id.clone(),
            name: ep.name.clone(),
        })
        .collect();
    let cfg = RoutingConfig {
        mode: RoutingMode::Rule,
        subscription_rules: blueprint_rules(),
        proxy_groups: build_blueprint_groups(&endpoints, Some("a-rel")),
        group_selections: BTreeMap::from([("🔒 高质量".to_owned(), "🛬 aa".to_owned())]),
        ..Default::default()
    };
    let compiled = cfg
        .compile_with_context(
            ResourceProfile::Soft.max_rules(),
            PolicyContext {
                endpoints: &policy_eps,
                selected_endpoint: Some("a-rel"),
                legacy_server: false,
            },
        )
        .expect("compile");
    let health = compiled.groups.health();
    // Mark the selected node dead so the outer fallback has degraded past `🔒 高质量`.
    for _ in 0..3 {
        health.record_probe("a-rel", url, false, 4_000);
    }
    let ids: BTreeSet<String> = compiled
        .groups
        .direct_probe_targets_for_group("💎 高质量")
        .into_iter()
        .map(|t| t.endpoint_id)
        .collect();
    assert!(ids.contains("a-rel"), "{ids:?}");
    // The outer group fell through to `🤯 落地`, so the healthy leaf is probed as well.
    assert!(ids.contains("b-rel"), "{ids:?}");
}

#[test]
fn blueprint_policy_merges_ipv6_hy2_by_sni_and_synthesizes_relay_chains() {
    let mut us4_hy2 = hy2_ep("us4-h", "us4-hy2", None, None, "[2001:db8:4::1]:58447");
    if let TransportConfig::Hysteria2 { server_name, .. } = &mut us4_hy2.server.transport {
        *server_name = "us4-ep.example.com".to_owned();
    }
    let endpoints = vec![
        reality_ep("us5-r", "us5-reality", None, None, "us5-ep.example.com:443"),
        reality_ep("us4-r", "us4-reality", None, None, "us4-ep.example.com:443"),
        us4_hy2,
        reality_ep("us2-r", "us2-reality", None, None, "us2-ep.example.com:443"),
        hy2_ep("us2-h", "us2-hy2", None, None, "us2-ep.example.com:8443"),
    ];
    let (policy_eps, groups) = build_blueprint_policy(&endpoints, Some("us5-r"));

    // us4-hy2 merges with us4-reality under 🛬 us4-ep despite bare IPv6 address & no node_id.
    let us4 = groups
        .iter()
        .find(|g| g.name == "🛬 us4-ep")
        .expect("us4-ep merged group");
    assert_eq!(us4.proxies, vec!["us4-r", "us4-h", "us4-r-chain"]);

    // us5-ep gets its direct REALITY path followed by the chained fallback path.
    let us5 = groups
        .iter()
        .find(|g| g.name == "🛬 us5-ep")
        .expect("us5-ep group");
    assert_eq!(us5.proxies, vec!["us5-r", "us5-r-chain"]);

    // Relay group 🛣️ us5-ep is hidden, UrlTest, and contains only OTHER nodes' direct endpoints.
    let relay_us5 = groups
        .iter()
        .find(|g| g.name == "🛣️ us5-ep")
        .expect("🛣️ us5-ep relay group");
    assert!(relay_us5.hidden);
    assert_eq!(relay_us5.kind, GroupType::UrlTest);
    assert_eq!(relay_us5.proxies, vec!["us2-r", "us2-h", "us4-r", "us4-h"]);
    assert!(
        policy_eps
            .iter()
            .any(|ep| ep.id == "us5-r-chain"
                && ep.server.dialer_proxy.as_deref() == Some("🛣️ us5-ep"))
    );

    // Entire policy compiles and passes dialer-proxy cycle validation on Soft and Hard profiles.
    let cfg = crate::config::ClientConfig {
        schema_version: 1,
        wan_iface: None,
        tun: crate::config::TunConfig {
            name: "xp0".into(),
            mtu: 1420,
        },
        limits: crate::config::LimitsConfig {
            max_connections: 256,
            tcp_buffer_kib: 16,
        },
        dns: crate::config::DnsConfig {
            cache_max_size: 512,
            ..crate::config::DnsConfig::default()
        },
        sniffer: Default::default(),
        diagnostics: Default::default(),
        server: None,
        endpoints: policy_eps,
        selected: "us5-r".into(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        vlan_peer_private_key: None,
        vlan_peer_name: None,
        vlan_mounts: std::collections::BTreeMap::new(),
        ingress: None,
        routing: RoutingConfig {
            mode: RoutingMode::Rule,
            subscription_rules: blueprint_rules(),
            proxy_groups: groups,
            ..Default::default()
        },
    };
    cfg.validate_with(ResourceProfile::Soft)
        .expect("soft valid");
    cfg.validate_with(ResourceProfile::Hard)
        .expect("hard valid");
}

mod provider_fetch {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use xp_proxy_core::ss2022::{
        ReplayCache, ServerConfig as SsServerConfig, ServerUser, SsAddress, accept_tcp,
        decode_psk_b64,
    };

    const SERVER_PSK: &str = "AQEBAQEBAQEBAQEBAQEBAQ==";
    const USER_PSK: &str = "AgICAgICAgICAgICAgICAg==";

    type Seen = Arc<Mutex<Vec<String>>>;

    /// Serves `routes` by request path; a path mapped to `None` is closed without a reply.
    async fn spawn_origin(routes: Vec<(&'static str, Option<String>)>) -> (SocketAddr, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
        let addr = listener.local_addr().expect("origin addr");
        let seen: Seen = Arc::default();
        let recorded = Arc::clone(&seen);
        let routes = Arc::new(routes);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let routes = Arc::clone(&routes);
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    recorded.lock().unwrap().push(request);
                    let Some((_, Some(body))) = routes.iter().find(|(p, _)| *p == path) else {
                        return;
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, seen)
    }

    async fn spawn_ss_proxy(origin: SocketAddr) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ss");
        let addr = listener.local_addr().expect("ss addr");
        let cfg = Arc::new(SsServerConfig {
            server_psk: decode_psk_b64(SERVER_PSK).expect("server psk"),
            users: vec![ServerUser {
                user_id: "u-provider-test".to_owned(),
                psk: decode_psk_b64(USER_PSK).expect("user psk"),
            }],
        });
        let replay = Arc::new(ReplayCache::new(128, Duration::from_secs(60)));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cfg = Arc::clone(&cfg);
                let replay = Arc::clone(&replay);
                tokio::spawn(async move {
                    let Ok(mut session) = accept_tcp(stream, &cfg, &replay).await else {
                        return;
                    };
                    if matches!(
                        session.target(),
                        SsAddress::Domain(host, _) if host == "rules.example.invalid"
                    ) && let Ok(mut upstream) = TcpStream::connect(origin).await
                    {
                        let _ = tokio::io::copy_bidirectional(&mut session, &mut upstream).await;
                    }
                });
            }
        });
        addr
    }

    fn proxy_endpoint(addr: SocketAddr) -> Endpoint {
        Endpoint {
            id: "ep-proxy".to_owned(),
            name: "proxy".to_owned(),
            node_id: None,
            node_name: None,
            region: None,
            server: ServerConfig {
                dialer_proxy: None,
                address: addr.to_string(),
                transport: TransportConfig::Ss2022 {
                    server_psk: SERVER_PSK.to_owned(),
                    user_psk: USER_PSK.to_owned(),
                },
            },
        }
    }

    fn provider(name: &str) -> PublicProvider {
        PublicProvider {
            name: name.to_owned(),
            behavior: RuleProviderBehavior::Classical,
            url: format!("http://rules.example.invalid/{name}"),
        }
    }

    async fn fetch(
        routes: Vec<(&'static str, Option<String>)>,
        names: &[&str],
        limits: ProviderLimits,
    ) -> (Option<BTreeMap<String, RuleProvider>>, Vec<String>, Seen) {
        let (origin, seen) = spawn_origin(routes).await;
        let fetcher = Arc::new(ExternalFetcher::new(
            public_headers(),
            FetchOptions::default(),
            vec![proxy_endpoint(spawn_ss_proxy(origin).await)],
        ));
        let providers: Vec<_> = names.iter().map(|name| provider(name)).collect();
        let mut skipped = Vec::new();
        let resolved = fetch_public_providers(fetcher, &providers, limits, &mut skipped).await;
        (resolved, skipped, seen)
    }

    fn body(lines: &[&str]) -> Option<String> {
        Some(lines.join("\n"))
    }

    #[test]
    fn public_headers_never_carry_the_xp_client_identity() {
        let headers = public_headers();
        assert!(
            headers
                .iter()
                .all(|(name, _)| !name.to_ascii_lowercase().starts_with("x-xp-client"))
        );
        assert!(
            headers
                .iter()
                .any(|(n, v)| n == "user-agent" && v == "xp-client")
        );
    }

    #[test]
    fn the_embedded_provider_table_is_complete_and_public() {
        let providers = public_providers();
        assert_eq!(providers.len(), 31);
        let names: BTreeSet<&str> = providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names.len(), providers.len(), "provider names are unique");
        assert!(providers.iter().all(|p| p.url.starts_with("https://")));
    }

    #[tokio::test]
    async fn a_failing_provider_is_skipped_and_the_rest_are_kept() {
        let (resolved, skipped, seen) = fetch(
            vec![
                ("/a", body(&["DOMAIN,a.test"])),
                ("/b", None),
                ("/c", body(&["DOMAIN,c.test", "DOMAIN-SUFFIX,c2.test"])),
            ],
            &["a", "b", "c"],
            ProviderLimits::default(),
        )
        .await;
        let resolved = resolved.expect("partial success keeps the working providers");
        assert_eq!(
            resolved.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert_eq!(resolved["c"].payload.len(), 2);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(skipped[0].contains("'b'"), "{skipped:?}");

        // Third parties see a generic client only, never the XP identity headers.
        let requests = seen.lock().unwrap().join("\n").to_ascii_lowercase();
        assert!(requests.contains("user-agent: xp-client"), "{requests}");
        assert!(!requests.contains("x-xp-client"), "{requests}");
    }

    #[tokio::test]
    async fn no_resolved_provider_yields_none_with_one_note_per_failure() {
        let (resolved, skipped, _) = fetch(
            vec![("/a", None), ("/b", None)],
            &["a", "b"],
            ProviderLimits::default(),
        )
        .await;
        assert!(resolved.is_none());
        assert_eq!(skipped.len(), 2, "{skipped:?}");
    }

    #[tokio::test]
    async fn the_entry_budget_skips_the_provider_that_would_exceed_it() {
        let two = || body(&["DOMAIN,one.test", "DOMAIN,two.test"]);
        let (resolved, skipped, _) = fetch(
            vec![("/a", two()), ("/b", two())],
            &["a", "b"],
            ProviderLimits {
                total_bytes: 1 << 20,
                total_entries: 3,
            },
        )
        .await;
        assert_eq!(resolved.expect("one provider fits").len(), 1);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(skipped[0].contains("entry limit"), "{skipped:?}");
    }

    #[tokio::test]
    async fn a_body_larger_than_its_share_of_the_byte_budget_is_skipped() {
        let big = format!("DOMAIN,{}.test", "x".repeat(300));
        let (resolved, skipped, _) = fetch(
            vec![("/small", body(&["DOMAIN,s.test"])), ("/big", Some(big))],
            &["small", "big"],
            ProviderLimits {
                total_bytes: 200,
                total_entries: 100,
            },
        )
        .await;
        let resolved = resolved.expect("the small provider fits");
        assert_eq!(
            resolved.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["small"]
        );
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert!(skipped[0].contains("'big'"), "{skipped:?}");
    }
}

#[test]
fn malformed_projection_endpoint_is_skipped_without_breaking_blueprint_groups() {
    let doc = serde_json::json!({
        "schema_version": 1,
        "generation": "g-mixed",
        "endpoints": [
            {
                "id": "ep-bad",
                "name": "bad-addr",
                "address": ":443",
                "transport": {
                    "kind": "ss2022",
                    "server_psk": "AQEBAQEBAQEBAQEBAQEBAQ==",
                    "user_psk": "AgICAgICAgICAgICAgICAg=="
                }
            },
            {
                "id": "ep-good",
                "name": "good-node",
                "node_id": "node-1",
                "node_name": "us1",
                "address": "us1.example.com:8388",
                "transport": {
                    "kind": "ss2022",
                    "server_psk": "AQEBAQEBAQEBAQEBAQEBAQ==",
                    "user_psk": "AgICAgICAgICAgICAgICAg=="
                }
            }
        ],
        "policy": { "interval_secs": 3600, "names": {} },
        "quota": { "read_only": true, "usage_included": false, "limits": [] }
    })
    .to_string();
    let report = crate::subscription::import_projection(&doc, "client-key").expect("import");
    let mut cfg: crate::config::ClientConfig = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "tun": {"name": "xp0", "mtu": 1420},
        "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
        "dns": {"upstream": "1.1.1.1:53", "cache_entries": 512}
    }))
    .expect("config");
    cfg.projection = Some(crate::config::ProjectionState {
        generation: "g-mixed".to_owned(),
        interval_secs: Some(3600),
        preferred_selected: String::new(),
        quota: None,
        virtual_lans: None,
    });
    cfg.routing.mode = report.mode.unwrap();
    cfg.routing.subscription_rules = report.rules.unwrap();
    cfg.routing.proxy_groups = report.groups.unwrap();
    let direct_only: Vec<Endpoint> = report
        .endpoints
        .into_iter()
        .filter(|ep| ep.server.dialer_proxy.is_none())
        .collect();
    let (mut usable, dropped) = crate::daemon_util::usable_endpoints(&cfg, direct_only);
    assert_eq!(usable.len(), 1);
    assert_eq!(usable[0].id, "ep-good");
    assert!(
        dropped.iter().any(|s| s.contains("bad-addr")),
        "{dropped:?}"
    );
    sync_projection_blueprint(&mut cfg, &mut usable);
    assert_eq!(
        usable.len(),
        1,
        "single surviving node must not synthesize chains"
    );
    cfg.endpoints = usable;
    cfg.validate_with(ResourceProfile::Soft)
        .expect("blueprint groups must validate after dropping malformed endpoint");
    assert!(
        cfg.routing
            .proxy_groups
            .iter()
            .all(|g| g.proxies.iter().all(|p| p != "ep-bad")),
        "invalid endpoint id must not leak into blueprint groups"
    );
    assert_eq!(fallback_node_label(""), "node");
}

#[test]
fn empty_projection_resets_mode_to_global_clears_global_pin_and_preserves_direct() {
    let empty_doc = serde_json::json!({
        "schema_version": 1,
        "generation": "g-empty",
        "endpoints": [],
        "policy": { "interval_secs": 3600, "names": {} },
        "quota": { "read_only": true, "usage_included": false, "limits": [] }
    })
    .to_string();
    let make_cfg = |mode: crate::routing::RoutingMode| {
        let mut cfg: crate::config::ClientConfig = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "tun": {"name": "xp0", "mtu": 1420},
            "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
            "dns": {"upstream": "1.1.1.1:53", "cache_entries": 512}
        }))
        .expect("config");
        cfg.routing.mode = mode;
        cfg.routing
            .group_selections
            .insert("GLOBAL".to_owned(), "DIRECT".to_owned());
        cfg.projection = Some(crate::config::ProjectionState {
            generation: "g-prev".to_owned(),
            interval_secs: Some(3600),
            preferred_selected: String::new(),
            quota: None,
            virtual_lans: None,
        });
        cfg
    };

    // Non-Direct mode resets to Global and clears GLOBAL -> DIRECT so the core stops.
    let report = crate::subscription::import_projection(&empty_doc, "client-key").expect("import");
    assert_eq!(report.mode, None);
    let mut cfg = make_cfg(crate::routing::RoutingMode::Rule);
    let (endpoints, _) = crate::daemon_util::apply_imported_report(&mut cfg, report);
    assert!(endpoints.is_empty());
    cfg.endpoints.clear();
    cfg.selected.clear();
    assert_eq!(cfg.routing.mode, crate::routing::RoutingMode::Global);
    assert!(!cfg.routing.group_selections.contains_key("GLOBAL"));
    assert!(
        !cfg.core_can_run_with(crate::profile::ResourceProfile::Soft),
        "empty projection must make core_can_run_with false even when GLOBAL was DIRECT"
    );

    // Explicit Direct mode is preserved on empty projection.
    let report = crate::subscription::import_projection(&empty_doc, "client-key").expect("import");
    let mut direct_cfg = make_cfg(crate::routing::RoutingMode::Direct);
    let _ = crate::daemon_util::apply_imported_report(&mut direct_cfg, report);
    direct_cfg.endpoints.clear();
    direct_cfg.selected.clear();
    assert_eq!(direct_cfg.routing.mode, crate::routing::RoutingMode::Direct);
    assert!(direct_cfg.core_can_run_with(crate::profile::ResourceProfile::Soft));
}

#[test]
fn merge_projection_rule_providers_enforces_combined_entry_cap() {
    let make_provider = |prefix: &str, count: usize| RuleProvider {
        behavior: RuleProviderBehavior::Classical,
        payload: (0..count)
            .map(|i| format!("DOMAIN,{prefix}-{i}.example"))
            .collect(),
    };
    let half = (MAX_RULE_SET_ENTRIES / 2) + 100;
    let mut existing = BTreeMap::from([("old_big".to_owned(), make_provider("old", half))]);
    let incoming = BTreeMap::from([("new_big".to_owned(), make_provider("new", half))]);
    merge_projection_rule_providers(&mut existing, incoming);
    let total: usize = existing.values().map(|p| p.payload.len()).sum();
    assert!(
        total <= MAX_RULE_SET_ENTRIES,
        "combined entries {total} exceeded cap {MAX_RULE_SET_ENTRIES}"
    );
    assert!(existing.contains_key("new_big"));
    assert!(!existing.contains_key("old_big"));
}

#[test]
fn blueprint_url_test_groups_use_150ms_tolerance() {
    let endpoints = vec![
        reality_ep("ep-hk", "hk2", None, None, "hk2.example:443"),
        reality_ep("ep-us", "us2", None, None, "us2.example:443"),
    ];
    let (_eps, groups) = build_blueprint_policy(&endpoints, None);
    let url_test_groups: Vec<&ProxyGroup> = groups
        .iter()
        .filter(|g| g.kind == GroupType::UrlTest)
        .collect();
    assert!(
        url_test_groups.iter().any(|g| g.name == "🔒 落地")
            && url_test_groups.iter().any(|g| g.name == "🤯 落地")
            && url_test_groups.iter().any(|g| g.name == "🤯 All")
            && url_test_groups.iter().any(|g| g.name.starts_with("🛣️ ")),
        "expected standard and relay URLTest groups"
    );
    for group in url_test_groups {
        assert_eq!(
            group.tolerance,
            Some(150),
            "URLTest group '{}' must use 150ms tolerance",
            group.name
        );
    }
}

#[test]
fn shorten_projection_default_names_handles_legacy_hosts_collisions_and_custom_names() {
    let hk_id = "01MAZT2SR149FW02C8MR4BVTBQ";
    let hk_hy_id = "01MAZT6NQ66QAXWAKCHPN61VMC";
    let us_v6_hy_id = "01M9Q2KWM5R6H5Z07XR23VVQ5H";
    let mut legacy = vec![
        reality_ep(
            hk_id,
            &format!("CC-hk2-vless-vision-{hk_id}"),
            None,
            None,
            "hk2-ep.example:443",
        ),
        hy2_ep(
            hk_hy_id,
            &format!("CC-hk2-hysteria2-{hk_hy_id}"),
            None,
            None,
            "hk2-ep.example:58444",
        ),
        hy2_ep(
            us_v6_hy_id,
            &format!("CC-us4-hysteria2-{us_v6_hy_id}"),
            None,
            None,
            "[2001:db8::4]:58444",
        ),
    ];
    if let TransportConfig::Hysteria2 { server_name, .. } = &mut legacy[2].server.transport {
        *server_name = "us4-ep.example".to_owned();
    }
    let (policy_eps, _) = {
        shorten_projection_default_names(&mut legacy, &BTreeSet::new());
        build_blueprint_policy(&legacy, None)
    };
    let name_of = |id: &str| {
        policy_eps
            .iter()
            .find(|ep| ep.id == id)
            .map(|ep| ep.name.as_str())
            .unwrap()
    };
    assert_eq!(name_of(hk_id), "hk2-ep-reality");
    assert_eq!(name_of(hk_hy_id), "hk2-ep-hy2");
    assert_eq!(name_of(us_v6_hy_id), "us4-ep-hy2");
    assert_eq!(name_of(&format!("{hk_id}-chain")), "hk2-ep-reality-chain");

    // Explicit node_id/node_name with duplicate node_name, custom names, and policy.names.
    let mut mixed = vec![
        reality_ep(
            "e1",
            "CC-hk2-vless-vision-e1",
            Some("node-1"),
            Some("hk2"),
            "h1.example:443",
        ),
        reality_ep(
            "e2",
            "CC-hk2-vless-vision-e2",
            Some("node-1"),
            Some("hk2"),
            "h1.example:8443",
        ),
        reality_ep(
            "e3",
            "CC-hk2-vless-vision-e3",
            Some("node-2"),
            Some("hk2"),
            "h2.example:443",
        ),
        reality_ep(
            "e4",
            "my-hk-vip",
            Some("node-1"),
            Some("hk2"),
            "h1.example:9443",
        ),
        reality_ep(
            "e5",
            "CC-hk2-vless-vision-e5",
            Some("node-1"),
            Some("hk2"),
            "h1.example:7443",
        ),
        reality_ep(
            "e6",
            "hk2-reality",
            Some("node-1"),
            Some("hk2"),
            "h1.example:6443",
        ),
    ];
    let policy_named = BTreeSet::from(["e5".to_owned()]);
    shorten_projection_default_names(&mut mixed, &policy_named);
    let got: BTreeMap<&str, &str> = mixed
        .iter()
        .map(|ep| (ep.id.as_str(), ep.name.as_str()))
        .collect();
    assert_eq!(got["e4"], "my-hk-vip");
    assert_eq!(got["e5"], "CC-hk2-vless-vision-e5");
    assert_eq!(got["e6"], "hk2-reality");
    assert_eq!(got["e1"], "hk2-reality-2");
    assert_eq!(got["e2"], "hk2-reality-3");
    assert_eq!(got["e3"], "hk2-2-reality");
}
