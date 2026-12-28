use super::*;
use std::collections::BTreeMap;

fn group(name: &str, kind: GroupType, proxies: &[&str]) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind,
        proxies: proxies.iter().map(|p| (*p).to_owned()).collect(),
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
fn unpinned_groups_skip_empty_reject_children_but_keep_explicit_reject() {
    let endpoints = vec![PolicyEndpoint {
        id: "ep-hk".to_owned(),
        name: "hk-1".to_owned(),
    }];
    let ctx = PolicyContext {
        endpoints: &endpoints,
        selected_endpoint: Some("ep-hk"),
        legacy_server: false,
    };
    let groups = vec![
        group("EmptyJP", GroupType::Select, &["REJECT"]),
        group("LiveHK", GroupType::Select, &["ep-hk"]),
        group("MainSelect", GroupType::Select, &["EmptyJP", "LiveHK"]),
        group("MainFallback", GroupType::Fallback, &["EmptyJP", "LiveHK"]),
        group("MainUrlTest", GroupType::UrlTest, &["EmptyJP", "LiveHK"]),
        group("AdBlock", GroupType::Select, &["REJECT", "DIRECT"]),
    ];

    let compiled = CompiledGroups::compile(
        &groups,
        &BTreeMap::new(),
        PolicyContext {
            endpoints: &endpoints,
            selected_endpoint: Some("ep-hk"),
            legacy_server: false,
        },
    )
    .expect("compile");
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("MainSelect".to_owned())),
        ResolvedTarget::Endpoint("ep-hk".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("MainFallback".to_owned())),
        ResolvedTarget::Endpoint("ep-hk".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("MainUrlTest".to_owned())),
        ResolvedTarget::Endpoint("ep-hk".to_owned())
    );
    assert_eq!(
        compiled.resolve_target_readonly(&PolicyTarget::Group("AdBlock".to_owned())),
        ResolvedTarget::Reject
    );

    let mut pinned = BTreeMap::new();
    pinned.insert("MainSelect".to_owned(), "EmptyJP".to_owned());
    let compiled_pinned = CompiledGroups::compile(&groups, &pinned, ctx).expect("compile pinned");
    assert_eq!(
        compiled_pinned.resolve_target_readonly(&PolicyTarget::Group("MainSelect".to_owned())),
        ResolvedTarget::Reject
    );
}
