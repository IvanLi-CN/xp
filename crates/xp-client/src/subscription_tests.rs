use super::*;

const PROFILE: &str = r#"
proxies:
  - name: reality-a
    type: vless
    server: edge.example.com
    port: 443
    uuid: 11111111-2222-3333-4444-555555555555
    tls: true
    servername: example.com
    network: xhttp
    xhttp-opts:
      path: /xp-xhttp
    reality-opts:
      public-key: pubkeyA
      short-id: "0123456789abcdef"
  - name: ss-a
    type: ss
    server: 203.0.113.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "serverpsk:userpsk"
  - name: hy-a
    type: hysteria2
    server: hy.example.com
    port: 8443
    password: secret
    sni: hy.example.com
    skip-cert-verify: true
    obfs-password: obfs
  - name: vmess-a
    type: vmess
    server: v.example.com
    port: 443
"#;

#[test]
fn imports_supported_proxies_and_reports_skips() {
    let report = import_mihomo(PROFILE, "clientkey").expect("import");
    assert_eq!(report.endpoints.len(), 3);
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].starts_with("vmess-a"));

    let reality = &report.endpoints[0];
    assert_eq!(reality.name, "reality-a");
    assert_eq!(reality.server.address, "edge.example.com:443");
    match &reality.server.transport {
        TransportConfig::Reality {
            server_name,
            server_public_key,
            short_id,
            path,
            private_key,
            ..
        } => {
            assert_eq!(server_name, "example.com");
            assert_eq!(server_public_key, "pubkeyA");
            assert_eq!(short_id, "0123456789abcdef");
            assert_eq!(path, "/xp-xhttp");
            assert_eq!(private_key, "clientkey");
        }
        other => panic!("unexpected transport {other:?}"),
    }
    match &report.endpoints[1].server.transport {
        TransportConfig::Ss2022 {
            server_psk,
            user_psk,
        } => {
            assert_eq!(server_psk, "serverpsk");
            assert_eq!(user_psk, "userpsk");
        }
        other => panic!("unexpected transport {other:?}"),
    }
    match &report.endpoints[2].server.transport {
        TransportConfig::Hysteria2 {
            allow_insecure,
            obfs_password,
            ..
        } => {
            assert!(allow_insecure);
            assert_eq!(obfs_password.as_deref(), Some("obfs"));
        }
        other => panic!("unexpected transport {other:?}"),
    }
}

#[test]
fn ids_are_stable() {
    let first = import_mihomo(PROFILE, "k").expect("import");
    let second = import_mihomo(PROFILE, "k").expect("import");
    let ids: Vec<_> = first.endpoints.iter().map(|e| e.id.clone()).collect();
    let again: Vec<_> = second.endpoints.iter().map(|e| e.id.clone()).collect();
    assert_eq!(ids, again);
}

#[test]
fn imports_vless_uri() {
    let uri = "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443\
?sni=example.com&pbk=pubkeyA&sid=abcd&type=xhttp&path=%2Fxp-xhttp#reality-uri";
    let endpoint = import_uri(uri, "clientkey").expect("uri");
    assert_eq!(endpoint.name, "reality-uri");
    assert_eq!(endpoint.server.address, "edge.example.com:443");
    match endpoint.server.transport {
        TransportConfig::Reality {
            server_name, path, ..
        } => {
            assert_eq!(server_name, "example.com");
            assert_eq!(path, "/xp-xhttp");
        }
        other => panic!("unexpected transport {other:?}"),
    }
}

#[test]
fn rejects_a_vless_share_uri_with_flow() {
    let uri = "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443\
?sni=example.com&pbk=pubkeyA&sid=abcd&type=xhttp&flow=xtls-rprx-vision#flow";
    let error = import_uri(uri, "clientkey").expect_err("flow must be rejected");
    assert!(format!("{error}").contains("flow"), "{error}");
}

#[test]
fn imports_hysteria2_uri() {
    let endpoint = import_uri(
        "hysteria2://secret@hy.example.com:8443?sni=hy.example.com#hy",
        "k",
    )
    .expect("uri");
    assert_eq!(endpoint.server.address, "hy.example.com:8443");
    assert!(matches!(
        endpoint.server.transport,
        TransportConfig::Hysteria2 { .. }
    ));
}

#[test]
fn hysteria2_auth_is_the_user_password_pair() {
    // The server authorizes a `userpass` credential, so the imported auth has to carry
    // both halves; a bare password was accepted into the document and then rejected by
    // the listener at dial time.
    for uri in [
        "hysteria2://u1%3As3cret@hy.example.com:8443?sni=hy.example.com#hy",
        "hysteria2://u1:s3cret@hy.example.com:8443?sni=hy.example.com#hy",
    ] {
        let endpoint = import_uri(uri, "k").expect("uri");
        match endpoint.server.transport {
            TransportConfig::Hysteria2 { auth, .. } => assert_eq!(auth, "u1:s3cret", "{uri}"),
            other => panic!("unexpected transport {other:?}"),
        }
    }
}

#[test]
fn imports_a_profile_body() {
    let body = concat!(
        "proxies:\n",
        "  - name: box\n",
        "    type: vless\n",
        "    server: edge.example.com\n",
        "    port: 443\n",
        "    uuid: 11111111-2222-3333-4444-555555555555\n",
        "    tls: true\n",
        "    network: xhttp\n",
        "    servername: example.com\n",
        "    reality-opts:\n",
        "      public-key: pubkeyA\n",
        "      short-id: abcd\n",
        "    xhttp-opts:\n",
        "      path: /xp-xhttp\n",
    );
    let report = import_text(body, "k").expect("profile");
    assert_eq!(report.endpoints.len(), 1);
    assert!(report.skipped.is_empty());
    assert_eq!(report.groups.expect("groups"), Vec::new());
}

#[test]
fn share_link_names_must_not_be_reserved_or_blank() {
    let reserved = import_uri(
        "hysteria2://secret@hy.example.com:8443?sni=hy.example.com#Proxy",
        "k",
    )
    .expect_err("reserved target");
    assert!(format!("{reserved}").contains("reserved"), "{reserved}");
    let blank = import_uri(
        "hysteria2://secret@hy.example.com:8443?sni=hy.example.com#%20%20",
        "k",
    )
    .expect_err("blank name");
    assert!(format!("{blank}").contains("empty"), "{blank}");
}

#[test]
fn non_string_filter_items_are_reported() {
    let body = concat!(
        "proxies: []\n",
        "proxy-groups:\n",
        "  - name: Proxy\n",
        "    type: select\n",
        "    proxies: [DIRECT]\n",
        "    filter: [123]\n"
    );
    let report = import_text(body, "k").expect("profile");
    assert!(
        report
            .skipped
            .iter()
            .any(|item| item.contains("filter[1] is not a string")),
        "{:?}",
        report.skipped
    );
}

#[test]
fn imports_profile_rules_as_subscription_rules() {
    let body = format!(
        "{PROFILE}\nmode: rule\nrules:\n  - DOMAIN-SUFFIX,example.com,PROXY\n  - GEOIP,CN,DIRECT\n"
    );
    let report = import_text(&body, "k").expect("profile");
    assert_eq!(report.mode, Some(RoutingMode::Rule));
    assert_eq!(
        report.rules,
        Some(vec![
            "DOMAIN-SUFFIX,example.com,PROXY".to_string(),
            "GEOIP,CN,DIRECT".to_string(),
        ])
    );
    let uri = import_text("ss://YWVzLTI1Ni1nY206cGFzcw@example.com:8388#x", "k");
    assert!(uri.is_err() || uri.expect("uri").rules.is_none());
}

#[test]
fn imports_a_share_link_list() {
    let body = concat!(
        "# feed\n",
        "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443",
        "?sni=example.com&pbk=pubkeyA&sid=abcd&type=xhttp&path=%2Fxp-xhttp#one\n\n",
        "hysteria2://secret@hy.example.com:8443?sni=hy.example.com#two\n",
    );
    let report = import_text(body, "k").expect("list");
    assert_eq!(report.endpoints.len(), 2);
}

#[test]
fn a_body_without_supported_entries_yields_nothing() {
    let report = import_text("not a subscription\n", "k").expect("parse");
    assert!(report.endpoints.is_empty());
    assert_eq!(report.skipped.len(), 1);
}

#[test]
fn percent_escapes_decode_without_touching_a_plus() {
    assert_eq!(percent_decode("a+b%2Fc%3D"), "a+b/c=");
    assert_eq!(percent_decode("node=backup&x"), "node=backup&x");
    assert_eq!(percent_decode("bad%zz"), "bad%zz");
}

#[test]
fn an_ss_password_arrives_decoded() {
    let endpoint = import_uri(
        "ss://2022-blake3-aes-128-gcm:a%2Bb%2Fc%3D:d%3D@host.example.com:8388#tokyo+1",
        "k",
    )
    .expect("uri");
    match endpoint.server.transport {
        TransportConfig::Ss2022 {
            server_psk,
            user_psk,
        } => {
            assert_eq!(server_psk, "a+b/c=");
            assert_eq!(user_psk, "d=");
        }
        other => panic!("unexpected transport {other:?}"),
    }
    assert_eq!(endpoint.name, "tokyo+1");
}

#[test]
fn same_name_and_address_keep_distinct_ids() {
    let body = concat!(
        "vless://11111111-2222-3333-4444-555555555555@edge.example.com:443",
        "?sni=a&pbk=k&type=xhttp#same\n",
        "vless://11111111-2222-3333-4444-666666666666@edge.example.com:443",
        "?sni=a&pbk=k&type=xhttp#same\n",
    );
    let report = import_text(body, "k").expect("import");
    assert_eq!(report.endpoints.len(), 2);
    assert_ne!(report.endpoints[0].id, report.endpoints[1].id);
}

#[test]
fn rejects_a_uuid_the_core_cannot_parse() {
    let error = import_uri(
        "vless://not-a-uuid@edge.example.com:443?sni=a&pbk=k&type=xhttp#x",
        "k",
    )
    .expect_err("must reject");
    assert!(format!("{error}").contains("uuid"), "{error}");
}

const PROJECTION: &str = r#"{
      "schema_version": 1,
      "generation": "abc",
      "endpoints": [
        {"id": "e1", "name": "alice-n1-a", "address": "a.example.com:443",
         "transport": {"kind": "ss2022", "server_psk": "c2VydmVy", "user_psk": "dXNlcg=="}},
        {"id": "e2", "name": "alice-n1-b", "address": "b.example.com:8443",
         "transport": {"kind": "unsupported",
                       "reason": "reality vision_tcp is not served by xp-client"}},
        {"id": "e3", "name": "alice-n1-c", "address": "c.example.com:443",
         "transport": {"kind": "reality", "server_name": "sni.example.com",
                       "server_public_key": "pbk", "short_id": "ab",
                       "path": "/xp-xhttp",
                       "uuid": "11111111-2222-3333-4444-555555555555"}}
      ],
      "policy": {"interval_secs": 1800, "preferred_selected": "e3",
                 "names": {"e1": "renamed"}},
      "quota": {"read_only": true, "usage_included": false, "limits": []}
    }"#;

#[test]
fn a_projection_replaces_the_set_and_names_what_it_cannot_dial() {
    let report = import_text(PROJECTION, "client-key").expect("import");
    let direct: Vec<_> = report
        .endpoints
        .iter()
        .filter(|ep| ep.server.dialer_proxy.is_none())
        .collect();
    let chained: Vec<_> = report
        .endpoints
        .iter()
        .filter(|ep| ep.server.dialer_proxy.is_some())
        .collect();
    assert_eq!(direct.len(), 2);
    assert_eq!(chained.len(), 2);
    assert_eq!(report.endpoints.len(), 4);
    assert_eq!(direct[0].id, "e1");
    // A cluster display name wins over the rendered default.
    assert_eq!(direct[0].name, "renamed");
    assert_eq!(direct[1].id, "e3");
    // The client's own REALITY key fills the field the cluster never sends.
    match &direct[1].server.transport {
        TransportConfig::Reality { private_key, .. } => {
            assert_eq!(private_key, "client-key");
        }
        other => panic!("unexpected transport {other:?}"),
    }
    assert_eq!(report.skipped.len(), 1);
    assert!(
        report.skipped[0].contains("vision_tcp"),
        "{:?}",
        report.skipped
    );
    let policy = report.policy.expect("policy");
    assert_eq!(policy.generation, "abc");
    assert_eq!(policy.interval_secs, Some(1800));
    assert_eq!(policy.preferred_selected, "e3");
}

#[test]
fn an_empty_projection_is_an_answer_not_a_broken_body() {
    let body = r#"{"schema_version":1,"generation":"g","endpoints":[]}"#;
    let report = import_text(body, "k").expect("import");
    assert!(report.endpoints.is_empty());
    assert!(report.skipped.is_empty());
    assert!(report.policy.is_some());
}

#[test]
fn a_projection_from_a_newer_schema_is_rejected() {
    let error =
        import_text(r#"{"schema_version":2,"endpoints":[]}"#, "k").expect_err("must reject");
    assert!(format!("{error}").contains("schema_version"), "{error}");
}

const SHARED_PROJECTION: &str =
    include_str!("../../../docs/specs/managed-client/fixtures/projection-v1.json");

#[test]
fn the_shared_fixture_parses_into_endpoints_and_policy() {
    let report = import_text(SHARED_PROJECTION, "client-key").expect("import");
    let direct: Vec<&str> = report
        .endpoints
        .iter()
        .filter(|ep| ep.server.dialer_proxy.is_none())
        .map(|endpoint| endpoint.id.as_str())
        .collect();
    let chained: Vec<&str> = report
        .endpoints
        .iter()
        .filter(|ep| ep.server.dialer_proxy.is_some())
        .map(|endpoint| endpoint.id.as_str())
        .collect();
    assert_eq!(direct.len(), 3);
    assert_eq!(direct.len() + report.skipped.len(), 4);
    assert_eq!(
        direct,
        ["endpoint-reality", "endpoint-ss2022", "endpoint-hysteria2"]
    );
    assert_eq!(chained, ["endpoint-reality-chain", "endpoint-ss2022-chain"]);
    let policy = report.policy.expect("policy");
    assert_eq!(policy.generation.len(), 64);
    assert_eq!(policy.interval_secs, Some(86_400));
    assert_eq!(policy.preferred_selected, "endpoint-ss2022");
}
#[test]
fn imports_proxy_groups_from_a_mihomo_profile() {
    let body = concat!(
        "proxies:\n",
        "  - name: box\n",
        "    type: vless\n",
        "    server: edge.example.com\n",
        "    port: 443\n",
        "    uuid: 11111111-2222-3333-4444-555555555555\n",
        "    tls: true\n",
        "    network: xhttp\n",
        "    servername: example.com\n",
        "    reality-opts:\n",
        "      public-key: pubkeyA\n",
        "      short-id: abcd\n",
        "    xhttp-opts:\n",
        "      path: /xp-xhttp\n",
        "proxy-groups:\n",
        "  - name: Proxy\n",
        "    type: select\n",
        "    proxies: [box, DIRECT]\n",
        "    default-selected: box\n",
        "  - name: Auto\n",
        "    type: url-test\n",
        "    proxies: [Proxy]\n",
        "    disable-udp: true\n",
        "    url: https://www.gstatic.com/generate_204\n",
        "rules:\n",
        "  - DOMAIN-SUFFIX,example.com,Proxy\n",
    );
    let report = import_text(body, "k").expect("profile");
    let groups = report.groups.expect("groups");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].name, "Proxy");
    assert_eq!(groups[0].kind, crate::policy_groups::GroupType::Select);
    assert_eq!(groups[0].default_selected.as_deref(), Some("box"));
    assert_eq!(groups[1].kind, crate::policy_groups::GroupType::UrlTest);
    assert!(groups[1].disable_udp);
    assert_eq!(report.rules.expect("rules").len(), 1);
}

#[test]
fn parses_plain_text_rule_provider_lines() {
    let lines = super::subscription_providers::parse_rule_provider_payload(
        "DOMAIN,one.test\nDOMAIN-SUFFIX,two.test\n# comment\n",
    )
    .expect("plain text provider");
    assert_eq!(lines, vec!["DOMAIN,one.test", "DOMAIN-SUFFIX,two.test"]);
}

#[test]
fn expands_proxy_provider_members_with_filters_and_empty_fallback() {
    let profile: Value = serde_yaml_ng::from_str(
        r#"
proxy-groups:
  - name: Region
    type: select
    use: [system]
    filter: ^hk-
    exclude-filter: chain$
    proxies: [DIRECT]
  - name: Empty
    type: fallback
    use: [system]
    filter: ^missing-
    empty-fallback: REJECT
"#,
    )
    .expect("profile yaml");
    let provider: Value = serde_yaml_ng::from_str(
        r#"
proxies:
  - name: hk-one
    type: ss
    server: 203.0.113.1
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "server:user"
  - name: hk-one-chain
    type: ss
    server: 203.0.113.2
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "server:user"
  - name: us-one
    type: ss
    server: 203.0.113.3
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "server:user"
"#,
    )
    .expect("provider yaml");
    let mut providers = BTreeMap::new();
    providers.insert(
        "system".to_owned(),
        provider
            .get("proxies")
            .and_then(Value::as_sequence)
            .cloned()
            .expect("provider proxies"),
    );
    let report = import_mihomo_document(
        &profile,
        "k",
        &providers,
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!(report.endpoints.len(), 3);
    let groups = report.groups.expect("groups");
    assert_eq!(groups[0].proxies, vec!["DIRECT", "hk-one"]);
    assert_eq!(groups[1].proxies, vec!["REJECT"]);
}

#[test]
fn mixed_profile_filters_skipped_proxy_group_members() {
    let body = format!(
        concat!(
            "{}\nproxy-groups:\n",
            "  - name: Proxy\n    type: select\n",
            "    proxies: [reality-a, vmess-a, DIRECT]\n",
            "    default-selected: vmess-a\n"
        ),
        PROFILE
    );
    let report = import_text(&body, "k").expect("profile");
    let groups = report.groups.expect("groups");
    assert_eq!(groups[0].proxies, vec!["reality-a", "DIRECT"]);
    assert_eq!(groups[0].default_selected, None);
    assert!(
        report
            .skipped
            .iter()
            .any(|item| item.contains("vmess-a") && item.contains("skipped")),
        "{:?}",
        report.skipped
    );
}

#[test]
fn non_list_rules_and_proxies_are_reported() {
    let report = import_text("proxies: not-a-list\nrules: not-a-list\n", "k").expect("profile");
    assert!(report.endpoints.is_empty());
    assert!(
        report
            .skipped
            .iter()
            .any(|item| item == "proxies: not a list")
    );
    assert!(
        report
            .skipped
            .iter()
            .any(|item| item == "rules: not a list")
    );
}

#[test]
fn relay_groups_are_skipped_with_a_diagnostic() {
    let body = format!(
        concat!(
            "{}\nproxy-groups:\n",
            "  - name: Relay\n    type: relay\n",
            "    proxies: [reality-a, ss-a]\n"
        ),
        PROFILE
    );
    let report = import_text(&body, "k").expect("profile");
    assert!(report.groups.expect("groups").is_empty());
    assert!(
        report
            .skipped
            .iter()
            .any(|item| item.contains("relay") && item.contains("not supported")),
        "{:?}",
        report.skipped
    );
}

#[test]
fn rejects_yaml_alias_expansion() {
    let body = "proxies:\n  - &p\n    name: a\n    type: ss\n  - *p\n";
    let error = import_mihomo(body, "k").expect_err("alias must be rejected");
    assert!(
        format!("{error:#}").contains("anchors and aliases"),
        "{error:#}"
    );
}

#[test]
fn rejects_alias_after_apostrophe_in_plain_scalar() {
    let body = "proxies:\n  - name: Bob's node\n    type: ss\n  - *p\n";
    let error = import_mihomo(body, "k").expect_err("alias must be rejected");
    assert!(
        format!("{error:#}").contains("anchors and aliases"),
        "{error:#}"
    );
}

#[test]
fn rejects_rule_provider_yaml_alias_expansion() {
    let body = "payload:\n  - &p DOMAIN,example.com\n  - *p\n";
    let error = super::subscription_providers::parse_rule_provider_payload(body)
        .expect_err("rule-provider alias must be rejected");
    assert!(
        format!("{error:#}").contains("anchors and aliases"),
        "{error:#}"
    );
}

#[test]
fn rejects_alias_after_document_marker() {
    let body = "--- {proxies:&a [x], x:*a}";
    let error = import_mihomo(body, "k").expect_err("alias must be rejected");
    assert!(
        format!("{error:#}").contains("anchors and aliases"),
        "{error:#}"
    );
}

#[test]
fn rejects_alias_after_flow_key_indicator() {
    let body = "{proxies: [{?&a x: y}]}";
    let error = import_mihomo(body, "k").expect_err("alias must be rejected");
    assert!(
        format!("{error:#}").contains("anchors and aliases"),
        "{error:#}"
    );
}

#[test]
fn accepts_block_scalar_header_with_comment() {
    let body = concat!(
        "note: | # keep\n  *literal\n",
        "proxies:\n",
        "  - name: a\n    type: ss\n    server: 203.0.113.10\n    port: 8388\n",
        "    cipher: 2022-blake3-aes-128-gcm\n    password: \"serverpsk:userpsk\"\n",
    );
    let report = import_mihomo(body, "k").expect("block scalar content is not an alias");
    assert_eq!(report.endpoints.len(), 1);
}

#[test]
fn accepts_compact_projection_with_alias_like_string() {
    let body = r#"{"schema_version":1,"generation":"g, *alias","endpoints":[]}"#;
    let report = import_text(body, "k").expect("projection must not be scanned as YAML");
    assert_eq!(report.policy.expect("policy").generation, "g, *alias");
}

#[test]
fn skips_invalid_imported_group_names() {
    let body = r#"
proxies:
  - name: node
    type: ss
    server: 203.0.113.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "serverpsk:userpsk"
proxy-groups:
  - name: GLOBAL
    type: select
    proxies: [node]
  - name: " Spaced"
    type: select
    proxies: [node]
  - name: node
    type: select
    proxies: [node]
  - name: Duplicate
    type: select
    proxies: [node]
  - name: Duplicate
    type: select
    proxies: [node]
  - name: Good
    type: select
    proxies: [node]
"#;
    let report = import_mihomo(body, "k").expect("profile");
    let groups = report.groups.expect("groups");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].name, "Duplicate");
    assert_eq!(groups[1].name, "Good");
    for needle in [
        "reserved",
        "whitespace",
        "collides with an endpoint",
        "duplicate name",
    ] {
        assert!(
            report.skipped.iter().any(|item| item.contains(needle)),
            "missing {needle}: {:?}",
            report.skipped
        );
    }
}

#[test]
fn geoip_object_records_extract_country_codes() {
    let value = serde_json::json!({
        "country": {"iso_code": "CN"},
        "registered_country": {"iso_code": "US"}
    });
    assert_eq!(
        super::subscription_providers::geoip_codes(&value),
        vec!["cn", "us"]
    );
}

#[test]
fn skips_proxies_using_dialer_proxy_chaining() {
    let profile = r#"
mode: rule
proxies:
  - name: hk2-hy2
    type: hysteria2
    server: 198.51.100.10
    port: 443
    password: secret
    sni: hk2.example.com
  - name: hk2-hy2-chain
    type: hysteria2
    server: 198.51.100.10
    port: 443
    password: secret
    sni: hk2.example.com
    dialer-proxy: hop-group
proxy-groups:
  - name: hk2
    type: fallback
    proxies:
      - hk2-hy2
      - hk2-hy2-chain
rules:
  - MATCH,hk2
"#;
    let report = import_mihomo(profile, "").expect("import");
    assert_eq!(report.endpoints.len(), 1);
    assert_eq!(report.endpoints[0].name, "hk2-hy2");
    assert!(
        report
            .skipped
            .iter()
            .any(|msg| msg.contains("hk2-hy2-chain") && msg.contains("dialer-proxy")),
        "expected dialer-proxy skip diagnostic, got {:?}",
        report.skipped
    );
    let groups = report.groups.expect("groups");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].proxies, vec!["hk2-hy2"]);
}

#[test]
fn the_shared_fixture_node_identity_reaches_the_endpoints() {
    let report = import_text(SHARED_PROJECTION, "client-key").expect("import");
    let by_id = |id: &str| {
        report
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == id)
            .unwrap_or_else(|| panic!("missing {id}"))
    };
    let reality = by_id("endpoint-reality");
    assert_eq!(reality.node_id.as_deref(), Some("node-a"));
    assert_eq!(reality.node_name.as_deref(), Some("node-a"));
    assert_eq!(reality.region.as_deref(), Some("us"));
    let hysteria2 = by_id("endpoint-hysteria2");
    assert_eq!(hysteria2.node_id.as_deref(), Some("node-a"));
    let ss2022 = by_id("endpoint-ss2022");
    assert_eq!(ss2022.node_id.as_deref(), Some("node-b"));
    assert_eq!(ss2022.region, None);
}

#[test]
fn a_projection_from_an_older_server_still_parses_without_node_identity() {
    let report = import_text(PROJECTION, "client-key").expect("import");
    assert!(report.endpoints.iter().all(|e| e.node_id.is_none()));
    assert!(report.endpoints.iter().all(|e| e.node_name.is_none()));
    // The blueprint still builds node groups, falling back to the server host.
    let groups = report.groups.expect("groups");
    assert!(groups.iter().any(|g| g.name.starts_with("🛬 ")));
}

#[test]
fn mihomo_import_keeps_valid_tcp_dialer_proxy_and_prunes_missing_target() {
    let profile = r#"
mode: rule
proxies:
  - name: hk2-ss
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
  - name: us5-ss
    type: ss
    server: 198.51.100.11
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
  - name: us5-ss-chain
    type: ss
    server: 198.51.100.11
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
    dialer-proxy: 🛣️ us5
  - name: bad-chain
    type: ss
    server: 198.51.100.12
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
    dialer-proxy: MissingRelay
proxy-groups:
  - name: 🛣️ us5
    type: url-test
    hidden: true
    proxies:
      - hk2-ss
  - name: 🛬 us5
    type: fallback
    proxies:
      - us5-ss
      - us5-ss-chain
      - bad-chain
rules:
  - MATCH,🛬 us5
"#;
    let report = import_mihomo(profile, "").expect("import");
    let names: Vec<&str> = report.endpoints.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"us5-ss-chain"), "{names:?}");
    assert!(!names.contains(&"bad-chain"), "{names:?}");
    let chain = report
        .endpoints
        .iter()
        .find(|e| e.name == "us5-ss-chain")
        .unwrap();
    assert_eq!(chain.server.dialer_proxy.as_deref(), Some("🛣️ us5"));
    assert!(
        report
            .skipped
            .iter()
            .any(|s| s.contains("bad-chain") && s.contains("MissingRelay")),
        "{:?}",
        report.skipped
    );
    let us5 = report
        .groups
        .expect("groups")
        .into_iter()
        .find(|g| g.name == "🛬 us5")
        .expect("us5 group");
    assert_eq!(us5.proxies, vec!["us5-ss", "us5-ss-chain"]);
}

#[test]
fn mihomo_import_prunes_diamond_depth_five_dialer_proxy_chain() {
    let mk = |name: &str, dp: Option<&str>| {
        let mut line = format!(
            "  - name: {name}\n    type: ss\n    server: 198.51.100.10\n    port: 8388\n    \
             cipher: 2022-blake3-aes-128-gcm\n    \
             password: \"AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg==\"\n"
        );
        if let Some(dp) = dp {
            line.push_str(&format!("    dialer-proxy: {dp}\n"));
        }
        line
    };
    let mut profile = String::from("mode: rule\nproxies:\n");
    profile.push_str(&mk("F", None));
    profile.push_str(&mk("E", Some("F")));
    profile.push_str(&mk("D", Some("E")));
    profile.push_str(&mk("C", Some("D")));
    profile.push_str(&mk("B", Some("C")));
    profile.push_str(&mk("A", Some("G")));
    profile.push_str(
        "proxy-groups:\n  - name: G\n    type: select\n    proxies:\n      - C\n      - B\n\
         rules:\n  - MATCH,F\n",
    );
    let report = import_mihomo(&profile, "").expect("import");
    let names: Vec<&str> = report.endpoints.iter().map(|e| e.name.as_str()).collect();
    assert!(!names.contains(&"A"), "depth-5 A must be pruned: {names:?}");
    assert!(names.contains(&"B"), "depth-4 B must remain: {names:?}");
}

#[test]
fn mihomo_import_keeps_valid_chain_sharing_group_with_cyclic_or_deep_member() {
    let run_case = |proxies: &[(&str, Option<&str>)], g_members: &[&str]| {
        let mut p = String::from("mode: rule\nproxies:\n");
        for &(name, dp) in proxies {
            p.push_str(&format!(
                "  - name: {name}\n    type: ss\n    server: 198.51.100.10\n    port: 8388\n    \
                 cipher: 2022-blake3-aes-128-gcm\n    \
                 password: \"AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg==\"\n"
            ));
            if let Some(dp) = dp {
                p.push_str(&format!("    dialer-proxy: {dp}\n"));
            }
        }
        p.push_str("proxy-groups:\n  - name: G\n    type: select\n    proxies:\n");
        for m in g_members {
            p.push_str(&format!("      - {m}\n"));
        }
        p.push_str("rules:\n  - MATCH,F\n");
        let report = import_mihomo(&p, "").expect("import");
        let names: Vec<String> = report.endpoints.iter().map(|e| e.name.clone()).collect();
        let g = report
            .groups
            .as_ref()
            .unwrap()
            .iter()
            .find(|g| g.name == "G")
            .map(|g| g.proxies.clone())
            .unwrap();
        let mut cfg: crate::config::ClientConfig = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "tun": {"name": "xp0", "mtu": 1420},
            "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
            "dns": {"upstream": "1.1.1.1:53", "cache_entries": 512}
        }))
        .expect("config");
        cfg.endpoints = report.endpoints;
        cfg.routing.proxy_groups = report.groups.expect("groups");
        cfg.selected = cfg
            .endpoints
            .first()
            .map(|e| e.id.clone())
            .unwrap_or_default();
        cfg.validate_with(crate::profile::ResourceProfile::Soft)
            .expect("pruned config must validate");
        (names, g)
    };
    let (n1, g1) = run_case(
        &[("F", None), ("A", Some("A")), ("X", Some("G"))],
        &["A", "F"],
    );
    assert!(
        !n1.iter().any(|n| n == "A") && n1.iter().any(|n| n == "X") && n1.iter().any(|n| n == "F"),
        "{n1:?}"
    );
    assert_eq!(g1, vec!["F"]);
    let (n2, _) = run_case(
        &[("F", None), ("A", Some("G")), ("X", Some("G"))],
        &["A", "F"],
    );
    assert!(
        !n2.iter().any(|n| n == "A") && n2.iter().any(|n| n == "X") && n2.iter().any(|n| n == "F"),
        "{n2:?}"
    );
    let (n3, _) = run_case(
        &[
            ("F", None),
            ("E", Some("F")),
            ("D", Some("E")),
            ("C", Some("D")),
            ("B", Some("C")),
            ("A", Some("B")),
            ("X", Some("G")),
        ],
        &["A", "F"],
    );
    assert!(
        !n3.iter().any(|n| n == "A") && n3.iter().any(|n| n == "X") && n3.iter().any(|n| n == "B"),
        "{n3:?}"
    );
    let (n4, _) = run_case(
        &[
            ("F", None),
            ("E", Some("F")),
            ("D", Some("E")),
            ("C", Some("D")),
            ("B", Some("C")),
            ("X", Some("G")),
        ],
        &["B", "F"],
    );
    assert!(
        !n4.iter().any(|n| n == "X") && n4.iter().any(|n| n == "B") && n4.iter().any(|n| n == "F"),
        "{n4:?}"
    );
}
