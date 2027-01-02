use super::tests::{ScratchDir, VALID_PROJECTION};
use super::*;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

fn next_local_port_candidate() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    // Stay below the OS ephemeral range so proxy dials cannot grab the chosen port.
    32000 + (NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 1000)
}

fn free_local_port_excluding(excluded: &[u16]) -> u16 {
    for _ in 0..1000 {
        let port = next_local_port_candidate();
        if excluded.contains(&port) {
            continue;
        }
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port))
            && listener.local_addr().is_ok_and(|addr| addr.port() == port)
        {
            return port;
        }
    }
    panic!("no free port in 32000..33000 excluding {excluded:?}");
}

fn occupy_local_port_excluding(excluded: &[u16]) -> (std::net::TcpListener, u16) {
    for _ in 0..1000 {
        let port = next_local_port_candidate();
        if excluded.contains(&port) {
            continue;
        }
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", port))
            && listener.local_addr().is_ok_and(|addr| addr.port() == port)
        {
            return (listener, port);
        }
    }
    panic!("no occupiable port in 32000..33000 excluding {excluded:?}");
}

fn local_inbound_entry<'a>(
    view: &'a crate::session_view::SessionView,
    key: &str,
) -> &'a crate::session_view::LocalInboundView {
    view.local_inbounds
        .iter()
        .find(|entry| entry.key == key)
        .unwrap_or_else(|| panic!("missing local inbound entry {key}"))
}

#[tokio::test]
async fn local_inbound_config_lifecycle_and_target_retention() {
    let dir = ScratchDir::new("local-inbounds");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(VALID_PROJECTION)
        .await
        .unwrap();

    let view = session.snapshot_view(false);
    assert!(
        view.local_inbounds
            .iter()
            .all(|entry| entry.key.starts_with("ap:") || entry.key.starts_with("landing:"))
    );
    let landing_key = view
        .local_inbounds
        .iter()
        .find(|entry| entry.key.starts_with("landing:"))
        .expect("landing group entry")
        .key
        .clone();
    let landing = local_inbound_entry(&view, &landing_key);
    assert!(landing.label.starts_with("🛬 "));
    assert!(landing.available);
    assert!(!landing.enabled);
    assert!(landing.port_text.is_empty());
    let ap = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(!ap.enabled);
    assert!(ap.port_text.is_empty());
    assert!(!view.allow_lan);

    session
        .set_local_inbound_enabled("ap:ep-ss-1", true)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    let ap = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(ap.enabled);
    let port: u16 = ap.port_text.parse().expect("auto assigned port");
    assert_ne!(port, 0);
    assert_eq!(ap.status_text, "未连接");

    session
        .set_local_inbound_enabled(&landing_key, true)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    let landing = local_inbound_entry(&view, &landing_key);
    assert!(landing.enabled);
    let landing_port: u16 = landing.port_text.parse().expect("landing auto port");
    assert_ne!(landing_port, port);
    session
        .set_local_inbound_enabled(&landing_key, false)
        .await
        .unwrap();
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), &landing_key).port_text,
        landing_port.to_string()
    );
    session
        .set_local_inbound_enabled(&landing_key, true)
        .await
        .unwrap();
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), &landing_key).port_text,
        landing_port.to_string()
    );

    let reloaded = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let reloaded_view = reloaded.snapshot_view(false);
    let persisted = local_inbound_entry(&reloaded_view, "ap:ep-ss-1");
    assert!(persisted.enabled);
    assert_eq!(persisted.port_text, port.to_string());
    assert!(!reloaded_view.allow_lan);

    session
        .set_local_inbound_enabled("ap:ep-ss-1", false)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    let disabled = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(!disabled.enabled);
    assert_eq!(disabled.port_text, port.to_string());

    session
        .set_local_inbound_enabled("ap:ep-ss-1", true)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    assert_eq!(
        local_inbound_entry(&view, "ap:ep-ss-1").port_text,
        port.to_string()
    );

    let mixed_port = free_local_port_excluding(&[port, landing_port]);
    session.set_mixed_listen_port(mixed_port).await.unwrap();
    session.set_allow_lan(true).await.unwrap();
    let view = session.snapshot_view(false);
    assert!(view.allow_lan);
    let reloaded = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    assert!(reloaded.snapshot_view(false).allow_lan);

    let err = session
        .set_local_inbound_port("ap:ep-ss-1", 0)
        .await
        .expect_err("zero port must fail");
    assert!(err.to_string().contains("0"), "{err}");
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        port.to_string()
    );

    let (occupied, occupied_port) = occupy_local_port_excluding(&[port, landing_port, mixed_port]);
    let err = session
        .set_local_inbound_port("ap:ep-ss-1", occupied_port)
        .await
        .expect_err("occupied port must fail");
    assert!(format!("{err:#}").contains("unavailable"), "{err:#}");
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        port.to_string()
    );

    assert_eq!(
        session
            .config()
            .ingress
            .as_ref()
            .expect("ingress")
            .mixed_listen
            .port(),
        mixed_port
    );
    assert_ne!(mixed_port, port);
    let err = session
        .set_local_inbound_port("ap:ep-ss-1", mixed_port)
        .await
        .expect_err("duplicate port must fail");
    assert!(err.to_string().contains("conflicts"), "{err}");
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        port.to_string()
    );

    let random_port = session
        .randomize_local_inbound_port("ap:ep-ss-1")
        .await
        .expect("random port");
    assert_ne!(random_port, port);
    assert_ne!(random_port, mixed_port);
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        random_port.to_string()
    );

    let edited_port =
        free_local_port_excluding(&[port, landing_port, random_port, occupied_port, mixed_port]);
    session
        .set_local_inbound_port("ap:ep-ss-1", edited_port)
        .await
        .unwrap();
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        edited_port.to_string()
    );

    let removed = VALID_PROJECTION
        .replace("ep-ss-1", "ep-ss-2")
        .replace("HK-01", "HK-02")
        .replace("198.51.100.10", "198.51.100.20");
    session.import_text_or_url_offline(&removed).await.unwrap();
    let view = session.snapshot_view(false);
    let retained = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(!retained.available);
    assert!(retained.enabled);
    assert!(view.allow_lan);
    assert_eq!(retained.port_text, edited_port.to_string());
    assert_eq!(retained.status_text, "目标不可用");
    assert!(retained.error_text.contains("已停止服务"));
    let new_ap = local_inbound_entry(&view, "ap:ep-ss-2");
    assert!(new_ap.available);
    assert!(!new_ap.enabled);
    assert!(new_ap.port_text.is_empty());
    let retained_landing = local_inbound_entry(&view, &landing_key);
    assert!(!retained_landing.available);
    assert!(retained_landing.enabled);
    assert_eq!(retained_landing.port_text, landing_port.to_string());
    let new_landing = view
        .local_inbounds
        .iter()
        .find(|entry| {
            entry.key.starts_with("landing:") && entry.key != landing_key && entry.available
        })
        .expect("new landing group entry");
    assert!(!new_landing.enabled);
    assert!(new_landing.port_text.is_empty());

    session
        .import_text_or_url_offline(VALID_PROJECTION)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    let restored = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(restored.available);
    assert!(restored.enabled);
    assert!(view.allow_lan);
    assert_eq!(restored.port_text, edited_port.to_string());
    let restored_landing = local_inbound_entry(&view, &landing_key);
    assert!(restored_landing.available);
    assert!(restored_landing.enabled);
    assert_eq!(restored_landing.port_text, landing_port.to_string());
    drop(occupied);
}

#[tokio::test]
async fn system_proxy_inbound_port_and_lan_lifecycle() {
    let dir = ScratchDir::new("system-proxy-inbound");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    session
        .import_text_or_url_offline(VALID_PROJECTION)
        .await
        .unwrap();

    let initial_port = session.mixed_listen().port();
    assert!(!session.allow_lan());
    assert!(session.mixed_bind_addr().ip().is_loopback());
    let view = session.snapshot_view(false);
    assert_eq!(view.mixed_listen.port(), initial_port);
    assert!(!view.allow_lan);

    let new_port = free_local_port_excluding(&[initial_port]);
    session.set_mixed_listen_port(new_port).await.unwrap();
    assert_eq!(session.mixed_listen().port(), new_port);
    let reloaded = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    assert_eq!(reloaded.mixed_listen().port(), new_port);

    session
        .set_local_inbound_enabled("ap:ep-ss-1", true)
        .await
        .unwrap();
    let local_port: u16 = session
        .snapshot_view(false)
        .local_inbounds
        .iter()
        .find(|entry| entry.key == "ap:ep-ss-1")
        .expect("local inbound")
        .port_text
        .parse()
        .expect("local port");
    let err = session
        .set_mixed_listen_port(local_port)
        .await
        .expect_err("local inbound port conflict must fail");
    assert!(err.to_string().contains("conflicts"), "{err}");
    assert_eq!(session.mixed_listen().port(), new_port);

    let (occupied_listener, occupied_port) = occupy_local_port_excluding(&[new_port, local_port]);
    let err = session
        .set_mixed_listen_port(occupied_port)
        .await
        .expect_err("occupied port must fail");
    assert!(format!("{err:#}").contains("unavailable"), "{err:#}");
    assert_eq!(session.mixed_listen().port(), new_port);

    let random_port = session.randomize_mixed_listen_port().await.unwrap();
    assert_ne!(random_port, new_port);
    assert_ne!(random_port, local_port);
    assert_eq!(session.mixed_listen().port(), random_port);

    session.set_allow_lan(true).await.unwrap();
    assert!(session.allow_lan());
    assert!(session.mixed_bind_addr().ip().is_unspecified());
    let reloaded = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    assert!(reloaded.allow_lan());
    assert_eq!(reloaded.mixed_listen().port(), random_port);

    session.set_allow_lan(false).await.unwrap();
    assert!(!session.allow_lan());
    assert!(session.mixed_bind_addr().ip().is_loopback());
    drop(occupied_listener);
}

#[tokio::test]
async fn system_proxy_ipv6_loopback_survives_port_change_until_lan_enabled() {
    let dir = ScratchDir::new("system-proxy-ipv6");
    let path = dir.config_path();
    let mut session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let initial = free_local_port_excluding(&[]);
    session
        .update_ingress_prefs(|ingress| {
            ingress.mixed_listen = format!("[::1]:{initial}").parse().unwrap();
        })
        .unwrap();
    assert_eq!(
        session.mixed_bind_addr(),
        format!("[::1]:{initial}").parse::<SocketAddr>().unwrap()
    );
    let next = free_local_port_excluding(&[initial]);
    session.set_mixed_listen_port(next).await.unwrap();
    assert_eq!(
        session.mixed_bind_addr(),
        format!("[::1]:{next}").parse::<SocketAddr>().unwrap()
    );
    session.set_allow_lan(true).await.unwrap();
    assert_eq!(
        session.mixed_bind_addr().ip(),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    );
    assert_eq!(session.mixed_listen().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(session.mixed_listen().port(), next);
}
