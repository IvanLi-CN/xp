use super::{ReloadHooks, init_headless_platform, scratch_config};
use crate::{MainWindow, UiController, UiOptions};
use std::sync::Arc;
use tokio::sync::Mutex;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;
use xp_test_ports::free_port;

const SAMPLE_CONFIG: &str = r#"
mode: rule
proxies:
  - name: HK-01
    type: ss
    server: 198.51.100.10
    port: 8388
    cipher: 2022-blake3-aes-128-gcm
    password: "AQEBAQEBAQEBAQEBAQEBAQ==:AgICAgICAgICAgICAgICAg=="
proxy-groups:
  - name: 🛬 HK-01
    type: select
    proxies:
      - HK-01
rules:
  - MATCH,HK-01
"#;

#[derive(Default)]
struct FailOnceConnectHooks {
    after_calls: std::sync::atomic::AtomicUsize,
    before_calls: std::sync::atomic::AtomicUsize,
}

impl crate::PlatformHooks for FailOnceConnectHooks {
    fn on_after_connect(
        &self,
        _session: &mut ClientSession,
        _mode: xp_client::config::ClientIngressMode,
        _mixed_listen: Option<std::net::SocketAddr>,
    ) -> anyhow::Result<()> {
        let call = self
            .after_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if call == 1 {
            anyhow::bail!("after connect failed");
        }
        Ok(())
    }

    fn on_before_disconnect(&self) -> anyhow::Result<()> {
        self.before_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn mixed_listen_host_reload_failure_rolls_back_and_keeps_connection() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(SAMPLE_CONFIG)
            .await
            .expect("import");
    });
    let base_port = free_port("127.0.0.1", &[]);
    rt.block_on(async {
        let mut guard = session.lock().await;
        guard
            .apply_mixed_listen_config(base_port, false)
            .await
            .expect("port");
        guard.connect(None).await.expect("connect");
    });
    let hooks = Arc::new(ReloadHooks::default());
    hooks
        .fail_first
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let hooks_dyn: Arc<dyn crate::PlatformHooks> = hooks.clone();
    let filters = Arc::new(std::sync::Mutex::new(crate::UiFilterState::default()));
    let err = rt
        .block_on(crate::actions_prefs::apply_mixed_listen_change(
            &session,
            &hooks_dyn,
            &filters,
            crate::actions_prefs::MixedListenChange::ToggleAllowLan,
        ))
        .expect_err("first host reload must fail");
    assert!(err.to_string().contains("reload failed"), "{err:#}");
    assert_eq!(hooks.reloads.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        hooks.disconnects.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(rt.block_on(async {
        let guard = session.lock().await;
        guard.is_connected() && !guard.allow_lan()
    }));
    rt.block_on(crate::actions_prefs::apply_mixed_listen_change(
        &session,
        &hooks_dyn,
        &filters,
        crate::actions_prefs::MixedListenChange::ToggleAllowLan,
    ))
    .expect("retry host reload");
    assert!(rt.block_on(async { session.lock().await.allow_lan() }));
    rt.block_on(async { session.lock().await.disconnect().await });
    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn desktop_reconnect_failure_rolls_back_to_previous_port() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(SAMPLE_CONFIG)
            .await
            .expect("import");
    });
    let base_port = free_port("127.0.0.1", &[]);
    rt.block_on(async {
        let mut guard = session.lock().await;
        guard
            .apply_mixed_listen_config(base_port, false)
            .await
            .expect("port");
        guard.connect(None).await.expect("connect");
    });
    let hooks = Arc::new(FailOnceConnectHooks::default());
    let hooks_dyn: Arc<dyn crate::PlatformHooks> = hooks.clone();
    let filters = Arc::new(std::sync::Mutex::new(crate::UiFilterState::default()));
    let new_port = free_port("127.0.0.1", &[base_port]);
    let err = rt
        .block_on(crate::actions_prefs::apply_mixed_listen_change(
            &session,
            &hooks_dyn,
            &filters,
            crate::actions_prefs::MixedListenChange::SetPort(new_port),
        ))
        .expect_err("first reconnect hook must fail");
    assert!(err.to_string().contains("after connect failed"), "{err:#}");
    assert_eq!(
        hooks.after_calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert!(
        hooks.before_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "rollback must disconnect and reconnect"
    );
    assert!(rt.block_on(async {
        let guard = session.lock().await;
        guard.is_connected() && guard.mixed_listen().port() == base_port
    }));
    rt.block_on(async { session.lock().await.disconnect().await });
    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn mixed_listen_host_reload_set_port_failure_rolls_back() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    rt.block_on(async {
        session
            .lock()
            .await
            .import_text_or_url(SAMPLE_CONFIG)
            .await
            .expect("import");
    });
    let base_port = free_port("127.0.0.1", &[]);
    rt.block_on(async {
        let mut guard = session.lock().await;
        guard
            .apply_mixed_listen_config(base_port, false)
            .await
            .expect("port");
        guard.connect(None).await.expect("connect");
    });
    let hooks = Arc::new(ReloadHooks::default());
    hooks
        .fail_first
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let hooks_dyn: Arc<dyn crate::PlatformHooks> = hooks.clone();
    let filters = Arc::new(std::sync::Mutex::new(crate::UiFilterState::default()));
    let new_port = free_port("127.0.0.1", &[base_port]);
    let err = rt
        .block_on(crate::actions_prefs::apply_mixed_listen_change(
            &session,
            &hooks_dyn,
            &filters,
            crate::actions_prefs::MixedListenChange::SetPort(new_port),
        ))
        .expect_err("first host reload must fail");
    assert!(err.to_string().contains("reload failed"), "{err:#}");
    assert_eq!(hooks.reloads.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        hooks.disconnects.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(rt.block_on(async {
        let guard = session.lock().await;
        guard.is_connected() && guard.mixed_listen().port() == base_port
    }));
    let persisted = ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft)
        .expect("reload persisted config");
    assert_eq!(persisted.mixed_listen().port(), base_port);
    rt.block_on(async { session.lock().await.disconnect().await });
    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn mixed_listen_edit_session_guard_tracks_reopen() {
    let _sw = init_headless_platform();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let cfg_path = scratch_config();
    let session = Arc::new(Mutex::new(
        ClientSession::load_or_init(cfg_path.clone(), ResourceProfile::Soft).expect("session"),
    ));
    let win = MainWindow::new().expect("create main window");
    let controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        None,
        UiOptions::default(),
    );
    let filters = controller.filters();
    assert_eq!(
        filters
            .lock()
            .expect("filters")
            .mixed_listen_edit_generation,
        0
    );
    win.invoke_begin_mixed_listen_edit();
    let generation = filters
        .lock()
        .expect("filters")
        .mixed_listen_edit_generation;
    assert_eq!(generation, 1);
    win.set_mixed_listen_editing(true);
    win.set_mixed_listen_port_draft("12345".into());
    win.invoke_begin_mixed_listen_edit();
    assert!(!crate::actions_prefs::mixed_listen_edit_current(
        &filters.lock().expect("filters"),
        generation
    ));
    crate::actions_prefs::finish_mixed_listen_edit(
        &win,
        &filters.lock().expect("filters"),
        generation,
    );
    assert!(win.get_mixed_listen_editing());
    assert_eq!(win.get_mixed_listen_port_draft().as_str(), "12345");
    let current = filters
        .lock()
        .expect("filters")
        .mixed_listen_edit_generation;
    crate::actions_prefs::finish_mixed_listen_edit(
        &win,
        &filters.lock().expect("filters"),
        current,
    );
    assert!(!win.get_mixed_listen_editing());
    assert!(win.get_mixed_listen_port_draft().is_empty());
    if let Some(dir) = cfg_path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}
