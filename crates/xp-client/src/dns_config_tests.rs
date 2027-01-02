use super::*;
use crate::config::ClientConfig;
use crate::profile::ResourceProfile;

fn config_from_dns(dns: serde_json::Value) -> ClientConfig {
    serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "tun": {"name": "xp0", "mtu": 1420},
        "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
        "dns": dns
    }))
    .expect("config")
}

#[test]
fn legacy_dns_fields_migrate_to_mihomo_fields() {
    let cfg = config_from_dns(serde_json::json!({
        "upstream": "1.1.1.1:53",
        "bootstrap_upstream": "223.5.5.5:53",
        "cache_entries": 512
    }));
    assert_eq!(cfg.dns.nameserver, vec!["223.5.5.5:53"]);
    assert_eq!(cfg.dns.fallback, vec!["1.1.1.1:53"]);
    assert!(cfg.dns.fallback_filter.geoip);
    assert_eq!(cfg.dns.proxy_server_nameserver, vec!["223.5.5.5:53"]);
    assert_eq!(cfg.dns.direct_nameserver, vec!["223.5.5.5:53"]);
    assert_eq!(cfg.dns.cache_max_size, 512);
    assert_eq!(cfg.dns.enhanced_mode, DnsEnhancedMode::RedirHost);
    assert!(cfg.sniffer.enable);
    assert!(!cfg.diagnostics.flow_decisions);
    cfg.validate_with(ResourceProfile::Soft).expect("valid");
    let value = serde_json::to_value(&cfg).expect("serialize");
    assert!(value["dns"].get("upstream").is_none());
    assert!(value["dns"].get("cache_entries").is_none());
    assert_eq!(value["dns"]["enhanced-mode"], "redir-host");
    assert_eq!(value["dns"]["cache-max-size"], 512);
}

#[test]
fn new_dns_fields_override_legacy_targets() {
    let cfg = config_from_dns(serde_json::json!({
        "upstream": "1.1.1.1:53",
        "bootstrap_upstream": "223.5.5.5:53",
        "cache_entries": 512,
        "nameserver": ["9.9.9.9:53"],
        "proxy-server-nameserver": ["8.8.8.8:53"],
        "direct-nameserver": ["8.8.4.4:53"],
        "cache-max-size": 1024
    }));
    assert_eq!(cfg.dns.nameserver, vec!["9.9.9.9:53"]);
    assert_eq!(cfg.dns.proxy_server_nameserver, vec!["8.8.8.8:53"]);
    assert_eq!(cfg.dns.direct_nameserver, vec!["8.8.4.4:53"]);
    assert_eq!(cfg.dns.cache_max_size, 1024);
    // Unspecified fallback/geoip still migrate from the legacy upstream fields.
    assert_eq!(cfg.dns.fallback, vec!["1.1.1.1:53"]);
    assert!(cfg.dns.fallback_filter.geoip);
}

#[test]
fn dns_lists_accept_single_strings_and_scheme_case() {
    let cfg = config_from_dns(serde_json::json!({
        "nameserver": "UDP://1.1.1.1:53",
        "fallback": "8.8.8.8:53",
        "default-nameserver": "223.5.5.5:53",
        "fake-ip-filter": "+.example.com"
    }));
    assert_eq!(cfg.dns.nameserver, vec!["UDP://1.1.1.1:53"]);
    assert_eq!(cfg.dns.fallback, vec!["8.8.8.8:53"]);
    assert_eq!(cfg.dns.default_nameserver, vec!["223.5.5.5:53"]);
    assert_eq!(cfg.dns.fake_ip_filter, vec!["+.example.com"]);
    assert_eq!(
        cfg.dns.effective_bootstrap_addr().expect("bootstrap"),
        "1.1.1.1:53".parse().unwrap()
    );
}

#[test]
fn dns_validation_rejects_unsupported_and_unsafe_upstreams() {
    let cases = [
        (
            serde_json::json!({"nameserver": ["https://1.1.1.1:53"]}),
            "unsupported DNS scheme",
        ),
        (
            serde_json::json!({"nameserver": ["127.0.0.1:53"]}),
            "loopback",
        ),
        (
            serde_json::json!({"nameserver": ["udp://1.1.1.1:53#Proxy"]}),
            "udp:// with proxy fragment",
        ),
        (
            serde_json::json!({"respect-rules": true}),
            "proxy-server-nameserver must not be empty",
        ),
        (
            serde_json::json!({"nameserver": ["tcp://1.1.1.1:53#Proxy"]}),
            "proxy-server-nameserver must not be empty",
        ),
        (
            serde_json::json!({
                "proxy-server-nameserver-policy": {"example.com": ["1.1.1.1:53"]}
            }),
            "requires a non-empty dns.proxy-server-nameserver",
        ),
        (
            serde_json::json!({"proxy-server-nameserver": ["1.1.1.1:53#RULES"]}),
            "direct bootstrap entry",
        ),
        (
            serde_json::json!({"default-nameserver": ["dns.example:53"]}),
            "pure IP:port",
        ),
        (
            serde_json::json!({"default-nameserver": ["223.5.5.5:53#DIRECT"]}),
            "must not carry a fragment",
        ),
        (
            serde_json::json!({"fake-ip-range": "10.0.0.1/8"}),
            "overlaps reserved range",
        ),
        (
            serde_json::json!({"fake-ip-range": "198.18.0.0/31"}),
            "must be at most /30",
        ),
        (
            serde_json::json!({"fake-ip-range": "198.18.0.0/32"}),
            "must be at most /30",
        ),
        (
            serde_json::json!({"fake-ip-range": "224.0.0.0/24"}),
            "overlaps reserved range 224.0.0.0/4",
        ),
        (
            serde_json::json!({"fake-ip-range": "240.0.0.0/16"}),
            "overlaps reserved range 240.0.0.0/4",
        ),
        (
            serde_json::json!({"fake-ip-range": "100.64.0.0/16"}),
            "overlaps reserved range 100.64.0.0/10",
        ),
        (
            serde_json::json!({"fake-ip-ttl": 0}),
            "fake-ip-ttl must be at least 1",
        ),
        (
            serde_json::json!({"fake-ip-filter": ["geosite:cn"]}),
            "does not support geosite",
        ),
        (
            serde_json::json!({"nameserver-policy": {"geosite:cn": ["1.1.1.1:53"]}}),
            "does not support geosite",
        ),
        (
            serde_json::json!({"fallback-filter": {"geoip": true}}),
            "requires routing.geoip table cn",
        ),
    ];
    for (dns, expected) in cases {
        let cfg = config_from_dns(dns);
        let error = cfg
            .validate_with(ResourceProfile::Soft)
            .expect_err("must reject");
        assert!(
            error.to_string().contains(expected),
            "expected {expected:?} in {error}"
        );
    }
}

#[test]
fn valid_mihomo_dns_and_sniffer_config() {
    let cfg: ClientConfig = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "tun": {"name": "xp0", "mtu": 1420},
        "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
        "dns": {
            "enhanced-mode": "fake-ip",
            "nameserver": ["udp://223.5.5.5:53", "tcp://1.1.1.1:53#Proxy"],
            "fallback": ["1.1.1.1:53"],
            "fallback-filter": {
                "geoip": true,
                "geoip-code": "cn",
                "ipcidr": ["240.0.0.0/4"],
                "domain": ["example.com"]
            },
            "nameserver-policy": {
                "example.com": "1.1.1.1:53"
            },
            "proxy-server-nameserver": ["223.5.5.5:53#DIRECT"],
            "proxy-server-nameserver-policy": {"example.com": ["223.5.5.5:53"]},
            "direct-nameserver": ["223.5.5.5:53"],
            "respect-rules": true,
            "fake-ip-range": "198.18.0.1/16",
            "fake-ip-ttl": 1,
            "fake-ip-filter": ["DOMAIN-SUFFIX,example.com"],
            "fake-ip-filter-mode": "rule",
            "cache-max-size": 1024
        },
        "sniffer": {
            "enable": true,
            "sniff": {
                "TLS": {"ports": [443], "override-destination": false},
                "HTTP": {"ports": [80]}
            },
            "skip-domain": ["example.com"],
            "skip-src-address": ["192.0.2.0/24"]
        },
        "routing": {"geoip": {"cn": ["203.0.113.0/24"]}}
    }))
    .expect("config");
    cfg.validate_with(ResourceProfile::Soft).expect("valid");
    assert_eq!(cfg.dns.enhanced_mode, DnsEnhancedMode::FakeIp);
    assert!(cfg.sniffer.enable);
    assert_eq!(cfg.dns.nameserver_policy["example.com"], vec!["1.1.1.1:53"]);
    assert_eq!(cfg.dns.fake_ip_filter, vec!["DOMAIN-SUFFIX,example.com"]);
    assert_eq!(cfg.sniffer.sniff.tls.ports, Some(vec![443]));
    assert_eq!(cfg.sniffer.sniff.tls.override_destination, Some(false));
    assert_eq!(cfg.sniffer.sniff.http.ports_or(&[80]), vec![80]);
}

#[test]
fn empty_geoip_table_is_rejected() {
    let cfg: ClientConfig = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "tun": {"name": "xp0", "mtu": 1420},
        "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
        "dns": {"fallback-filter": {"geoip": true}},
        "routing": {"geoip": {"cn": ["", "# comment"]}}
    }))
    .expect("config");
    let error = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("empty table");
    assert!(
        error
            .to_string()
            .contains("requires routing.geoip table cn"),
        "{error}"
    );
}

#[test]
fn rule_set_matchers_are_rejected() {
    for field in [
        serde_json::json!({ "nameserver-policy": { "rule-set:cn": ["223.5.5.5:53"] } }),
        serde_json::json!({ "fake-ip-filter": ["rule-set:cn"] }),
    ] {
        let cfg = config_from_dns(field);
        let error = cfg
            .validate_with(ResourceProfile::Soft)
            .expect_err("rule-set matcher");
        assert!(error.to_string().contains("rule-set:"), "{error}");
    }
}

#[test]
fn sniffer_validation_rejects_zero_port_and_bad_cidr() {
    let mut cfg = config_from_dns(serde_json::json!({}));
    cfg.sniffer.sniff.tls.ports = Some(vec![0]);
    let error = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("port 0");
    assert!(error.to_string().contains("ports contains 0"), "{error}");

    let mut cfg = config_from_dns(serde_json::json!({}));
    cfg.sniffer.skip_dst_address = vec!["not-a-cidr".into()];
    let error = cfg
        .validate_with(ResourceProfile::Soft)
        .expect_err("bad cidr");
    assert!(error.to_string().contains("not a CIDR"), "{error}");

    let mut cfg = config_from_dns(serde_json::json!({}));
    cfg.sniffer.skip_src_address = vec!["192.0.2.1".into()];
    cfg.validate_with(ResourceProfile::Soft)
        .expect("bare IP matcher is accepted");
}

#[test]
fn sniffer_quic_protocol_is_rejected() {
    let error = serde_json::from_value::<ClientConfig>(serde_json::json!({
        "schema_version": 1,
        "tun": {"name": "xp0", "mtu": 1420},
        "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
        "sniffer": {"enable": true, "sniff": {"QUIC": {}}}
    }))
    .expect_err("QUIC sniffing must be rejected");
    assert!(error.to_string().contains("QUIC"), "{error}");
}
