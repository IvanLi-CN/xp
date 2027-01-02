//! DNS resolver tests, kept beside the module they exercise but out of its line budget.

use super::*;

impl Resolver {
    pub(crate) fn seed_test_record(&self, name: &str, ip: IpAddr) {
        let folded = name.trim_end_matches('.').to_ascii_lowercase();
        let qtype = if ip.is_ipv6() { TYPE_AAAA } else { TYPE_A };
        self.cache.lock().expect("cache").put(
            (folded, qtype),
            CacheEntry {
                addresses: vec![ip],
                expires: Instant::now() + Duration::from_secs(60),
            },
        );
    }

    pub(crate) fn seed_test_mapping(&self, name: &str, ip: IpAddr) {
        self.domains.record(name, &[ip]);
    }
}

/// Adds the OPT pseudo-record an EDNS0 resolver puts in its query.
fn edns_query(name: &str, qtype: u16, payload: u16) -> Vec<u8> {
    let mut message = query(name, qtype);
    message[11] = 1;
    message.push(0);
    message.extend_from_slice(&TYPE_OPT.to_be_bytes());
    message.extend_from_slice(&payload.to_be_bytes());
    message.extend_from_slice(&[0u8; 4]);
    message.extend_from_slice(&0u16.to_be_bytes());
    message
}
fn query(name: &str, qtype: u16) -> Vec<u8> {
    build_query(0x1234, name, qtype).expect("query")
}

#[test]
fn cached_answers_report_the_remaining_ttl() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    resolver.store(
        "example.com",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
        120,
    );
    let (addresses, ttl) = resolver.lookup("example.com", TYPE_A).expect("hit");
    assert_eq!(addresses.len(), 1);
    assert!((MIN_TTL..=120).contains(&ttl), "ttl {ttl}");
}

#[test]
fn ttl_zero_answer_records_domain_association_without_caching() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    resolver.store(
        "example.com",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
        0,
    );
    assert!(resolver.lookup("example.com", TYPE_A).is_none());
    assert_eq!(
        resolver
            .domain_for(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)))
            .as_deref(),
        Some("example.com")
    );
}

#[test]
fn clear_cache_preserves_domain_mapping() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77));
    resolver.store("cn.example", TYPE_A, vec![ip], 120);
    assert!(resolver.lookup("cn.example", TYPE_A).is_some());
    resolver.clear_cache();
    assert!(resolver.lookup("cn.example", TYPE_A).is_none());
    assert_eq!(resolver.domain_for(ip).as_deref(), Some("cn.example"));
    resolver.clear();
    assert!(resolver.domain_for(ip).is_none());
}

#[test]
fn parse_answers_ignores_non_noerror_responses() {
    let message = query("example.com", TYPE_A);
    let parsed = parse_query(&message).expect("query");
    let mut response = build_response(
        &message,
        &parsed,
        &[IpAddr::V4(Ipv4Addr::new(198, 51, 100, 8))],
        60,
        UDP_LIMIT,
    );
    response[3] = (response[3] & 0xf0) | 3;
    assert!(parse_answers(&response, TYPE_A).is_none());
}

#[test]
fn mapping_ignores_non_global_unicast_answers() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    resolver.store(
        "private.example",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
        60,
    );
    assert!(
        resolver
            .domain_for(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
            .is_none()
    );
    resolver.store(
        "public.example",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9))],
        60,
    );
    assert_eq!(
        resolver
            .domain_for(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)))
            .as_deref(),
        Some("public.example")
    );
}

#[test]
fn cached_ttl_never_rounds_down_to_zero() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    resolver.store(
        "soon.example",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10))],
        60,
    );
    {
        let mut cache = resolver.cache.lock().expect("cache");
        let entry = cache
            .get_mut(&("soon.example".to_owned(), TYPE_A))
            .expect("cached");
        entry.expires = Instant::now() + Duration::from_millis(900);
    }
    let (_, ttl) = resolver.lookup("soon.example", TYPE_A).expect("hit");
    assert_eq!(ttl, MIN_TTL);
}

#[test]
fn rejects_a_name_that_cannot_be_encoded() {
    assert!(build_query(1, "", TYPE_A).is_none());
    let long = "a".repeat(64);
    assert!(build_query(1, &long, TYPE_A).is_none());
}

#[test]
fn truncates_a_reply_that_cannot_fit_one_datagram() {
    let message = query("example.com", TYPE_A);
    let parsed = parse_query(&message).expect("query");
    let many: Vec<IpAddr> = (0..200)
        .map(|index| IpAddr::V4(Ipv4Addr::new(10, 0, index, 1)))
        .collect();
    let response = build_response(&message, &parsed, &many, 60, UDP_LIMIT);
    assert!(response.len() <= UDP_LIMIT, "{}", response.len());
    assert_eq!(
        u16::from_be_bytes([response[2], response[3]]) & 0x0200,
        0x0200
    );
}

#[test]
fn answers_an_edns_query_with_an_opt_record() {
    let message = edns_query("example.com", TYPE_A, 4096);
    let parsed = parse_query(&message).expect("query");
    assert_eq!(parsed.edns, Some(4096));
    let response = build_response(
        &message,
        &parsed,
        &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        120,
        UDP_LIMIT,
    );
    // The response carries its own OPT rather than echoing the client's advertised
    // size: a larger statement here would invite a datagram this responder never sends.
    assert_eq!(
        u16::from_be_bytes([response[10], response[11]]),
        1,
        "arcount"
    );
    let opt = response.len() - OPT_RECORD_LEN;
    assert_eq!(
        u16::from_be_bytes([response[opt + 1], response[opt + 2]]),
        TYPE_OPT
    );
    assert_eq!(
        u16::from_be_bytes([response[opt + 3], response[opt + 4]]),
        UDP_LIMIT as u16
    );
}

#[test]
fn bounds_the_answer_by_the_advertised_buffer() {
    let message = edns_query("example.com", TYPE_A, 512);
    let parsed = parse_query(&message).expect("query");
    let many: Vec<IpAddr> = (0..200)
        .map(|index| IpAddr::V4(Ipv4Addr::new(10, 0, index, 1)))
        .collect();
    let response = build_response(&message, &parsed, &many, 60, UDP_LIMIT);
    assert!(response.len() <= 512, "{}", response.len());
    assert_eq!(
        u16::from_be_bytes([response[2], response[3]]) & 0x0200,
        0x0200
    );
}

#[test]
fn leaves_a_plain_query_without_an_opt_record() {
    let message = query("example.com", TYPE_A);
    let parsed = parse_query(&message).expect("query");
    assert_eq!(parsed.edns, None);
    let response = build_response(
        &message,
        &parsed,
        &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        120,
        UDP_LIMIT,
    );
    assert_eq!(
        u16::from_be_bytes([response[10], response[11]]),
        0,
        "arcount"
    );
}

#[test]
fn folds_the_cache_key_case() {
    let upper = parse_query(&query("Example.COM", TYPE_A)).expect("query");
    let lower = parse_query(&query("example.com", TYPE_A)).expect("query");
    assert_eq!(upper.name, lower.name);
}

#[test]
fn does_not_cache_a_zero_ttl() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    resolver.store(
        "example.com",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
        0,
    );
    assert!(resolver.lookup("example.com", TYPE_A).is_none());
}

#[test]
fn evicts_the_least_recently_used_answer() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    let address = vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))];
    for index in 0..16 {
        resolver.store(&format!("n{index}.example"), TYPE_A, address.clone(), 60);
    }
    // Reading `n0` makes it the most recently used entry; storing one more answer then
    // has to evict the actual LRU entry (`n1`), not the hot one.
    assert!(resolver.lookup("n0.example", TYPE_A).is_some());
    resolver.store("fresh.example", TYPE_A, address.clone(), 60);
    assert!(
        resolver.lookup("n0.example", TYPE_A).is_some(),
        "a just-read answer must survive capacity pressure"
    );
    assert!(
        resolver.lookup("n1.example", TYPE_A).is_none(),
        "the least-recently-used answer is evicted"
    );
    assert!(resolver.lookup("fresh.example", TYPE_A).is_some());
}

#[test]
fn parses_and_echoes_the_question() {
    let message = query("example.com", TYPE_A);
    let parsed = parse_query(&message).expect("query");
    assert_eq!(parsed.name, "example.com");
    assert_eq!(parsed.qtype, TYPE_A);
    let response = build_response(
        &message,
        &parsed,
        &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        120,
        UDP_LIMIT,
    );
    assert_eq!(u16::from_be_bytes([response[6], response[7]]), 1);
    let (addresses, ttl) = parse_answers(&response, TYPE_A).expect("answers");
    assert_eq!(addresses.len(), 1);
    assert_eq!(ttl, 120);
    let (name, pos) = read_name(&response, 12).expect("echo");
    assert_eq!(name, "example.com");
    assert_eq!(
        u16::from_be_bytes([response[pos], response[pos + 1]]),
        TYPE_A
    );
}

#[test]
fn rewrites_answer_ttl_to_the_clamped_cache_lifetime() {
    let message = query("example.com", TYPE_A);
    let parsed = parse_query(&message).expect("query");
    let mut response = build_response(
        &message,
        &parsed,
        &[IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        86_400,
        UDP_LIMIT,
    );
    let (_, question_end) = read_name(&response, 12).expect("question");
    let answer = question_end + 4;
    let (_, ttl_pos) = read_name(&response, answer).expect("answer");
    let raw_ttl = u32::from_be_bytes([
        response[ttl_pos + 4],
        response[ttl_pos + 5],
        response[ttl_pos + 6],
        response[ttl_pos + 7],
    ]);
    assert_eq!(raw_ttl, 86_400);
    let (_, ttl) = parse_answers(&response, TYPE_A).expect("answers");
    assert_eq!(ttl, MAX_TTL);
    assert!(rewrite_answer_ttls(&mut response, ttl));
    let rewritten = u32::from_be_bytes([
        response[ttl_pos + 4],
        response[ttl_pos + 5],
        response[ttl_pos + 6],
        response[ttl_pos + 7],
    ]);
    assert_eq!(rewritten, MAX_TTL);
}

#[test]
fn builds_servfail_without_answers() {
    let message = query("example.com", TYPE_AAAA);
    let parsed = parse_query(&message).expect("query");
    let response = build_error(&message, &parsed, 2);
    assert_eq!(response[3] & 0x0F, 2);
    assert_eq!(u16::from_be_bytes([response[6], response[7]]), 0);
    let truncated = build_truncated(&message, &parsed, 3);
    assert_eq!(truncated[3] & 0x0F, 3);
    assert_eq!(
        u16::from_be_bytes([truncated[2], truncated[3]]) & 0x0200,
        0x0200
    );
}

#[test]
fn does_not_extend_the_remaining_ttl() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    resolver.store(
        "example.com",
        TYPE_A,
        vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))],
        30,
    );
    // `store` floors the lifetime, so a short remainder is only reachable by an entry
    // that has already aged.
    {
        let mut cache = resolver.cache.lock().expect("cache");
        let entry = cache
            .get_mut(&("example.com".to_owned(), TYPE_A))
            .expect("cached");
        entry.expires = Instant::now() + Duration::from_secs(3);
    }
    let (_, ttl) = resolver.lookup("example.com", TYPE_A).expect("hit");
    assert!(ttl <= 3, "ttl {ttl}");
}

#[test]
fn rejects_an_answer_to_a_different_question() {
    let asked = query("example.com", TYPE_A);
    let parsed_asked = parse_query(&asked).expect("query");
    let honest = build_response(
        &asked,
        &parsed_asked,
        &[IpAddr::V4(Ipv4Addr::new(6, 6, 6, 6))],
        60,
        UDP_LIMIT,
    );
    assert!(answers_the_question(&asked, &parsed_asked, &honest));
    let other = query("evil.example", TYPE_A);
    let parsed_other = parse_query(&other).expect("query");
    let poison = build_response(
        &other,
        &parsed_other,
        &[IpAddr::V4(Ipv4Addr::new(6, 6, 6, 6))],
        60,
        UDP_LIMIT,
    );
    assert!(!answers_the_question(&asked, &parsed_asked, &poison));
}

#[test]
fn ignores_responses() {
    let mut message = query("example.com", TYPE_A);
    message[2] |= 0x80;
    assert!(parse_query(&message).is_none());
}

#[test]
fn expired_answers_do_not_evict_live_entries() {
    let resolver = Resolver::new("1.1.1.1:53".parse().expect("upstream"), 16);
    let address = |last| vec![IpAddr::V4(Ipv4Addr::new(1, 2, 3, last))];
    for index in 0..15 {
        resolver.store(
            &format!("live-{index}.example"),
            TYPE_A,
            address(index as u8),
            60,
        );
    }
    resolver.store("soon.example", TYPE_A, address(15), 1);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    resolver.store("fresh.example", TYPE_A, address(16), 60);
    for index in 0..15 {
        assert!(
            resolver
                .lookup(&format!("live-{index}.example"), TYPE_A)
                .is_some()
        );
    }
    assert!(resolver.lookup("soon.example", TYPE_A).is_none());
    assert!(resolver.lookup("fresh.example", TYPE_A).is_some());
}

#[test]
fn svcb_and_https_queries_return_instant_empty_noerror() {
    let resolver = Resolver::with_config(
        &DnsConfig {
            enhanced_mode: DnsEnhancedMode::FakeIp,
            ..DnsConfig::default()
        },
        &BTreeMap::new(),
        &SnifferConfig::default(),
        &DiagnosticsConfig::default(),
        ResourceProfile::Soft,
    );
    for qtype in [TYPE_SVCB, TYPE_HTTPS] {
        let q = query("example.com", qtype);
        let resp = resolver
            .cached(&q, UDP_LIMIT)
            .expect("cached empty NOERROR");
        assert_eq!(resp[3] & 0x0F, 0, "expected NOERROR for qtype {qtype}");
        assert_eq!(u16::from_be_bytes([resp[6], resp[7]]), 0, "ancount=0");
    }
}

fn reply_for_query(req: &[u8], a_ip: Ipv4Addr) -> Vec<u8> {
    let parsed = parse_query(req).expect("parse query");
    if parsed.qtype == TYPE_A {
        build_response(req, &parsed, &[IpAddr::V4(a_ip)], 60, UDP_LIMIT)
    } else {
        build_response(req, &parsed, &[], 60, UDP_LIMIT)
    }
}

#[tokio::test]
async fn resolve_host_protected_falls_back_to_tcp_when_udp_times_out() {
    use std::sync::atomic::AtomicUsize;

    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind silent udp");
    let addr = udp.local_addr().expect("udp addr");
    let tcp = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind tcp on same port");
    let tcp_task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = tcp.accept().await else {
                break;
            };
            let mut len_buf = [0u8; 2];
            if stream.read_exact(&mut len_buf).await.is_err() {
                continue;
            }
            let mut req = vec![0u8; usize::from(u16::from_be_bytes(len_buf))];
            if stream.read_exact(&mut req).await.is_err() {
                continue;
            }
            let resp = reply_for_query(&req, Ipv4Addr::new(203, 0, 113, 77));
            let rlen = u16::try_from(resp.len()).expect("len");
            let _ = stream.write_all(&rlen.to_be_bytes()).await;
            let _ = stream.write_all(&resp).await;
        }
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let protector = xp_transport::socket_protector_fn(move |_fd, _v6| {
        calls_cb.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let addrs = resolve_host_protected("node.example", addr, Some(protector.as_ref()))
        .await
        .expect("tcp fallback");
    assert_eq!(addrs, vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 77))]);
    assert!(
        calls.load(Ordering::SeqCst) >= 4,
        "protector must cover UDP and TCP sockets"
    );
    drop(udp);
    tcp_task.abort();
}

#[tokio::test]
async fn resolve_host_protected_returns_promptly_on_aaaa_nodata() {
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind udp");
    let addr = udp.local_addr().expect("udp addr");
    let server = tokio::spawn(async move {
        let mut seen = std::collections::HashSet::new();
        let mut buf = [0u8; 1500];
        while let Ok((size, peer)) = udp.recv_from(&mut buf).await {
            let req = &buf[..size];
            let qtype = parse_query(req).map(|q| q.qtype).unwrap_or(0);
            if seen.insert(qtype) {
                let resp = reply_for_query(req, Ipv4Addr::new(203, 0, 113, 88));
                let _ = udp.send_to(&resp, peer).await;
            }
        }
    });

    let started = Instant::now();
    let addrs = resolve_host_protected("v4only.example", addr, None)
        .await
        .expect("nodata short-circuit");
    assert_eq!(addrs, vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 88))]);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "elapsed {:?}",
        started.elapsed()
    );
    server.abort();
}

#[tokio::test]
async fn fake_ip_mode_answers_fake_ttl_and_empty_aaaa_svcb() {
    use crate::config::{DnsConfig, DnsEnhancedMode};
    use std::collections::BTreeMap;

    let dns = DnsConfig {
        enhanced_mode: DnsEnhancedMode::FakeIp,
        nameserver: vec!["198.51.100.53:53".into()],
        direct_nameserver: vec!["198.51.100.53:53".into()],
        ..DnsConfig::default()
    };
    let resolver = Resolver::with_config(
        &dns,
        &BTreeMap::new(),
        &Default::default(),
        &Default::default(),
        ResourceProfile::Soft,
    );
    let config =
        crate::test_support::config_with(DnsConfig::default(), Default::default(), Vec::new());
    let snapshot = crate::config::build_routing_snapshot(&config, ResourceProfile::Soft)
        .await
        .expect("snapshot");
    let dispatcher = Arc::new(Dispatcher::new(snapshot));

    let answer = resolver
        .answer(&query("fake.example", TYPE_A), &dispatcher, UDP_LIMIT)
        .await
        .expect("answer");
    let (addresses, ttl) = parse_answers(&answer, TYPE_A).expect("A answer");
    assert_eq!(addresses.len(), 1);
    let IpAddr::V4(fake) = addresses[0] else {
        panic!("expected IPv4 fake address");
    };
    assert_eq!(fake.octets()[..2], [198, 18]);
    assert_eq!(ttl, 1);
    assert_eq!(
        resolver.fake_domain(addresses[0]).as_deref(),
        Some("fake.example")
    );
    assert!(resolver.is_fake_ip(addresses[0]));

    let aaaa = resolver
        .answer(&query("fake.example", TYPE_AAAA), &dispatcher, UDP_LIMIT)
        .await
        .expect("aaaa answer");
    assert!(parse_answers(&aaaa, TYPE_AAAA).is_none_or(|(addrs, _)| addrs.is_empty()));
    resolver.seed_test_record("cached.example", "2001:db8::1".parse().unwrap());
    let cached_aaaa = resolver
        .cached(&query("cached.example", TYPE_AAAA), UDP_LIMIT)
        .expect("cached aaaa nodata");
    assert!(parse_answers(&cached_aaaa, TYPE_AAAA).is_none_or(|(addrs, _)| addrs.is_empty()));
    let https = resolver
        .answer(&query("fake.example", TYPE_HTTPS), &dispatcher, UDP_LIMIT)
        .await
        .expect("https answer");
    assert_eq!(https[3] & 0x0f, 0);
    assert!(parse_answers(&https, TYPE_HTTPS).is_none());
}

#[tokio::test]
async fn resolve_host_protected_returns_ipv4_without_waiting_for_stalled_aaaa() {
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind udp");
    let addr = udp.local_addr().expect("udp addr");
    let server = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((size, peer)) = udp.recv_from(&mut buf).await {
            let req = &buf[..size];
            if parse_query(req).map(|q| q.qtype) == Some(TYPE_A) {
                let resp = reply_for_query(req, Ipv4Addr::new(198, 51, 100, 77));
                let _ = udp.send_to(&resp, peer).await;
            }
        }
    });

    let started = Instant::now();
    let addrs = resolve_host_protected("fast.example", addr, None)
        .await
        .expect("ipv4 short-circuit");
    assert_eq!(addrs, vec![IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77))]);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "elapsed {:?}",
        started.elapsed()
    );
    server.abort();
}

#[tokio::test]
async fn resolve_host_protected_falls_back_to_aaaa_when_a_is_empty() {
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind udp");
    let addr = udp.local_addr().expect("udp addr");
    let v6: IpAddr = "2001:db8::77".parse().expect("v6");
    let server = tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((size, peer)) = udp.recv_from(&mut buf).await {
            let req = &buf[..size];
            let parsed = parse_query(req).expect("parse query");
            let resp = if parsed.qtype == TYPE_AAAA {
                build_response(req, &parsed, &[v6], 60, UDP_LIMIT)
            } else {
                build_response(req, &parsed, &[], 60, UDP_LIMIT)
            };
            let _ = udp.send_to(&resp, peer).await;
        }
    });

    let started = Instant::now();
    let addrs = resolve_host_protected("v6only.example", addr, None)
        .await
        .expect("aaaa fallback");
    assert_eq!(addrs, vec![v6]);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "elapsed {:?}",
        started.elapsed()
    );
    server.abort();
}
