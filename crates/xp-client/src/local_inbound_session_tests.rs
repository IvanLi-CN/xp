use super::tests::{ScratchDir, VALID_PROJECTION};
use super::*;

fn free_local_port_excluding(excluded: &[u16]) -> u16 {
    loop {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
        let port = listener.local_addr().expect("free addr").port();
        if !excluded.contains(&port) {
            return port;
        }
    }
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
    assert!(local_inbound_entry(&view, "landing-any").available);
    let ap = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(!ap.enabled);
    assert!(ap.port_text.is_empty());
    assert!(!ap.allow_lan);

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

    let reloaded = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft).unwrap();
    let reloaded_view = reloaded.snapshot_view(false);
    let persisted = local_inbound_entry(&reloaded_view, "ap:ep-ss-1");
    assert!(persisted.enabled);
    assert_eq!(persisted.port_text, port.to_string());
    assert!(!persisted.allow_lan);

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

    session
        .set_local_inbound_allow_lan("ap:ep-ss-1", true)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    assert!(local_inbound_entry(&view, "ap:ep-ss-1").allow_lan);
    assert!(!local_inbound_entry(&view, "landing-any").allow_lan);

    let err = session
        .set_local_inbound_port("ap:ep-ss-1", 0)
        .await
        .expect_err("zero port must fail");
    assert!(err.to_string().contains("0"), "{err}");
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        port.to_string()
    );

    let occupied = loop {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy");
        let occupied_port = listener.local_addr().expect("occupied addr").port();
        if occupied_port != port {
            break (listener, occupied_port);
        }
    };
    let (occupied, occupied_port) = occupied;
    let err = session
        .set_local_inbound_port("ap:ep-ss-1", occupied_port)
        .await
        .expect_err("occupied port must fail");
    assert!(format!("{err:#}").contains("unavailable"), "{err:#}");
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        port.to_string()
    );

    session
        .set_local_inbound_enabled("landing-any", true)
        .await
        .unwrap();
    let landing_port: u16 = local_inbound_entry(&session.snapshot_view(false), "landing-any")
        .port_text
        .parse()
        .expect("landing port");
    assert_ne!(landing_port, port);
    let err = session
        .set_local_inbound_port("ap:ep-ss-1", landing_port)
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
    assert_ne!(random_port, landing_port);
    assert_eq!(
        local_inbound_entry(&session.snapshot_view(false), "ap:ep-ss-1").port_text,
        random_port.to_string()
    );

    let edited_port = free_local_port_excluding(&[port, landing_port, random_port, occupied_port]);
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
        .replace("HK-01", "HK-02");
    session.import_text_or_url_offline(&removed).await.unwrap();
    let view = session.snapshot_view(false);
    let retained = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(!retained.available);
    assert!(retained.enabled);
    assert!(retained.allow_lan);
    assert_eq!(retained.port_text, edited_port.to_string());
    assert_eq!(retained.status_text, "目标不可用");
    assert!(retained.error_text.contains("已停止服务"));
    let new_ap = local_inbound_entry(&view, "ap:ep-ss-2");
    assert!(new_ap.available);
    assert!(!new_ap.enabled);
    assert!(new_ap.port_text.is_empty());
    assert!(!new_ap.allow_lan);

    session
        .import_text_or_url_offline(VALID_PROJECTION)
        .await
        .unwrap();
    let view = session.snapshot_view(false);
    let restored = local_inbound_entry(&view, "ap:ep-ss-1");
    assert!(restored.available);
    assert!(restored.enabled);
    assert!(restored.allow_lan);
    assert_eq!(restored.port_text, edited_port.to_string());
    drop(occupied);
}
