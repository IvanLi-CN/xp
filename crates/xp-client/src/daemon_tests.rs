use super::*;
use crate::config::{DnsConfig, LimitsConfig, TunConfig};
use crate::daemon_util::REDACTED;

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
            cache_entries: 512,
        },
        server: None,
        endpoints: Vec::new(),
        selected: String::new(),
        subscription: None,
        projection: None,
        reality_private_key: None,
        routing: crate::routing::RoutingConfig::default(),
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
