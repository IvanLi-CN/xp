//! Async session actions and UI dispatch helpers split out of `controller.rs`.

use crate::MainWindow;
#[cfg(not(target_os = "android"))]
use crate::apply::apply_view_to_tray;
use crate::apply::apply_view_to_window;
use crate::controller::UiFilterState;
use crate::platform::PlatformHooks;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use xp_client::config::ClientIngressMode;
use xp_client::routing::RoutingMode;
use xp_client::session::ClientSession;
use xp_client::session_view::SessionView;

#[cfg(not(target_os = "android"))]
pub(crate) type OptionalTray = Arc<Mutex<Option<slint::Weak<crate::AppTray>>>>;
#[cfg(target_os = "android")]
pub(crate) type OptionalTray = ();

#[cfg(not(target_os = "android"))]
pub(crate) fn empty_tray_slot() -> OptionalTray {
    Arc::new(Mutex::new(None))
}

#[cfg(target_os = "android")]
pub(crate) fn empty_tray_slot() -> OptionalTray {}

pub(crate) fn refresh_async(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
) {
    rt.spawn(async move {
        let connecting = current_connecting(&hooks, &filters);
        filters.lock().expect("filters").connecting = connecting;
        let view = session.lock().await.snapshot_view(connecting);
        filters.lock().expect("filters").vlan_overlay = hooks.vlan_host_overlay();
        dispatch_view(window, tray, filters, view);
    });
}

fn set_connecting(filters: &Arc<Mutex<UiFilterState>>, connecting: bool) {
    filters.lock().expect("filters").connecting = connecting;
}

pub(crate) fn current_connecting(
    hooks: &Arc<dyn PlatformHooks>,
    filters: &Arc<Mutex<UiFilterState>>,
) -> bool {
    hooks
        .is_connecting()
        .unwrap_or_else(|| filters.lock().expect("filters").connecting)
}

pub(crate) fn spawn_toggle_connection(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
) {
    rt.spawn(async move {
        let (is_connected, mode, pending_view) = {
            let guard = session.lock().await;
            let mode = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.mode)
                .unwrap_or(ClientIngressMode::SystemProxy);
            (guard.is_connected(), mode, guard.snapshot_view(true))
        };
        set_connecting(&filters, true);
        dispatch_view(
            window.clone(),
            tray.clone(),
            Arc::clone(&filters),
            pending_view,
        );

        if let Some(res) = hooks.handle_connection_toggle(is_connected) {
            match res {
                Ok(()) => set_connecting(&filters, hooks.is_connecting().unwrap_or(false)),
                Err(err) => {
                    set_connecting(&filters, false);
                    let view = session.lock().await.snapshot_view(false);
                    dispatch_view(window.clone(), tray, filters, view);
                    toast_on_ui(window, &format!("操作失败：{err}"));
                }
            }
            return;
        }

        if !is_connected {
            let prep_hooks = Arc::clone(&hooks);
            let prep = tokio::task::spawn_blocking(move || prep_hooks.on_prepare_ingress(mode))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("prepare ingress task failed: {e}")));
            if let Err(err) = prep {
                set_connecting(&filters, false);
                let view = session.lock().await.snapshot_view(false);
                dispatch_view(window.clone(), tray, filters, view);
                toast_on_ui(window, &format!("操作失败：{err}"));
                return;
            }
        }

        let mut guard = session.lock().await;
        let res = if guard.is_connected() {
            let hook_res = hooks.on_before_disconnect();
            guard.disconnect().await;
            hook_res
        } else {
            let protector = hooks.protector_for(mode);
            match guard.connect(protector).await {
                Ok(()) => {
                    let listen = guard.active_local_proxy_addr();
                    if let Err(err) = hooks.on_after_connect(&mut guard, mode, listen) {
                        let _ = hooks.on_before_disconnect();
                        guard.disconnect().await;
                        Err(err)
                    } else {
                        Ok(())
                    }
                }
                Err(err) => Err(err),
            }
        };
        set_connecting(&filters, false);
        let view = guard.snapshot_view(false);
        drop(guard);
        dispatch_view(window.clone(), tray, filters, view);
        if let Err(err) = res {
            toast_on_ui(window, &format!("操作失败：{err}"));
        }
    });
}

pub(crate) fn spawn_select_mode(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
    mode_str: String,
) {
    let mode = match mode_str.as_str() {
        "global" => RoutingMode::Global,
        "direct" => RoutingMode::Direct,
        _ => RoutingMode::Rule,
    };
    rt.spawn(async move {
        let mut guard = session.lock().await;
        let res = guard.set_routing_mode(mode).await;
        if mode == RoutingMode::Global {
            filters
                .lock()
                .expect("filters")
                .expanded_groups
                .insert("GLOBAL".to_owned());
        }
        let view = guard.snapshot_view(current_connecting(&hooks, &filters));
        drop(guard);
        dispatch_view(window.clone(), tray, filters, view);
        if let Err(err) = res {
            toast_on_ui(window, &format!("切换模式失败：{err}"));
        }
    });
}

pub(crate) fn spawn_toggle_ingress(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
) {
    rt.spawn(async move {
        let (current, next, was_connected, pending_view) = {
            let guard = session.lock().await;
            let current = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.mode)
                .unwrap_or(ClientIngressMode::SystemProxy);
            let next = match current {
                ClientIngressMode::SystemProxy => ClientIngressMode::Tun,
                ClientIngressMode::Tun => ClientIngressMode::SystemProxy,
            };
            (
                current,
                next,
                guard.is_connected(),
                guard.snapshot_view(true),
            )
        };
        set_connecting(&filters, true);
        dispatch_view(
            window.clone(),
            tray.clone(),
            Arc::clone(&filters),
            pending_view,
        );

        if was_connected && next == ClientIngressMode::Tun {
            let prep_hooks = Arc::clone(&hooks);
            let prep = tokio::task::spawn_blocking(move || prep_hooks.on_prepare_ingress(next))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("prepare ingress task failed: {e}")));
            if let Err(err) = prep {
                set_connecting(&filters, false);
                let view = session.lock().await.snapshot_view(false);
                dispatch_view(window.clone(), tray, filters, view);
                toast_on_ui(window, &format!("切换接入模式失败：{err}"));
                return;
            }
        }

        let mut guard = session.lock().await;
        let was_connected = guard.is_connected();
        if was_connected {
            let _ = hooks.on_before_disconnect();
            guard.disconnect().await;
        }
        let mut res = guard.set_ingress_mode(next).await;
        if res.is_ok() && was_connected {
            let protector = hooks.protector_for(next);
            res = guard.connect(protector).await;
            if res.is_ok() {
                let listen = guard.active_local_proxy_addr();
                res = hooks.on_after_connect(&mut guard, next, listen);
            }
        }
        if res.is_err() {
            let _ = hooks.on_before_disconnect();
            guard.disconnect().await;
            let _ = guard.set_ingress_mode(current).await;
            if was_connected {
                let prev_prot = hooks.protector_for(current);
                if guard.connect(prev_prot).await.is_ok() {
                    let listen = guard.active_local_proxy_addr();
                    if hooks.on_after_connect(&mut guard, current, listen).is_err() {
                        let _ = hooks.on_before_disconnect();
                        guard.disconnect().await;
                    }
                }
            }
        }
        set_connecting(&filters, false);
        let view = guard.snapshot_view(false);
        drop(guard);
        dispatch_view(window.clone(), tray, filters, view);
        match res {
            Ok(()) => {
                let msg = if next == ClientIngressMode::Tun {
                    "已开启 TUN 模式"
                } else {
                    "已切换回系统代理"
                };
                toast_on_ui(window, msg);
            }
            Err(err) => toast_on_ui(window, &format!("切换接入模式失败：{err}")),
        }
    });
}

pub(crate) fn dispatch_view(
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
    filters: Arc<Mutex<UiFilterState>>,
    mut view: SessionView,
) -> bool {
    overlay_connecting(&mut view, &filters.lock().expect("filters"));
    let connecting = view.connecting;
    #[cfg(not(target_os = "android"))]
    schedule_apply(window, tray, filters, view);
    #[cfg(target_os = "android")]
    {
        let _ = tray;
        schedule_apply_android(window, filters, view);
    }
    connecting
}

pub(crate) fn overlay_connecting(view: &mut SessionView, filters: &UiFilterState) {
    if filters.connecting {
        view.connecting = true;
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn schedule_apply(
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
    filters: Arc<Mutex<UiFilterState>>,
    view: SessionView,
) {
    let _ = slint::invoke_from_event_loop(move || {
        let mut guard = filters.lock().expect("filters");
        if let Some(win) = window.upgrade() {
            apply_view_to_window(&win, &view, &mut guard);
        }
        let maybe_tray = tray.lock().expect("tray").clone();
        if let Some(tr) = maybe_tray.and_then(|w| w.upgrade()) {
            apply_view_to_tray(&tr, &view);
        }
    });
}

#[cfg(target_os = "android")]
pub(crate) fn schedule_apply_android(
    window: slint::Weak<MainWindow>,
    filters: Arc<Mutex<UiFilterState>>,
    view: SessionView,
) {
    let _ = slint::invoke_from_event_loop(move || {
        let mut guard = filters.lock().expect("filters");
        if let Some(win) = window.upgrade() {
            apply_view_to_window(&win, &view, &mut guard);
        }
    });
}

pub(crate) fn toast_on_ui(window: slint::Weak<MainWindow>, message: &str) {
    let msg = message.to_owned();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = window.upgrade() {
            win.set_toast_text(msg.into());
        }
    });
}
