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
pub(crate) type OptionalTray = Option<slint::Weak<crate::AppTray>>;
#[cfg(target_os = "android")]
pub(crate) type OptionalTray = Option<()>;

pub(crate) fn refresh_async(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
) {
    rt.spawn(async move {
        let view = session.lock().await.snapshot_view(false);
        dispatch_view(window, tray, filters, view);
    });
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
        let (is_connected, pending_view) = {
            let guard = session.lock().await;
            (guard.is_connected(), guard.snapshot_view(true))
        };
        dispatch_view(
            window.clone(),
            tray.clone(),
            Arc::clone(&filters),
            pending_view,
        );

        if let Some(res) = hooks.handle_connection_toggle(is_connected) {
            if let Err(err) = res {
                let view = session.lock().await.snapshot_view(false);
                dispatch_view(window.clone(), tray, filters, view);
                toast_on_ui(window, &format!("操作失败：{err}"));
            }
            return;
        }

        let mut guard = session.lock().await;
        let res = if guard.is_connected() {
            let hook_res = hooks.on_before_disconnect();
            guard.disconnect().await;
            hook_res
        } else {
            let mode = guard
                .config()
                .ingress
                .as_ref()
                .map(|i| i.mode)
                .unwrap_or(ClientIngressMode::SystemProxy);
            let protector = hooks.protector_for(mode);
            match guard.connect(protector).await {
                Ok(()) => {
                    let listen = guard.active_local_proxy_addr();
                    if let Err(err) = hooks.on_after_connect(&mut guard, mode, listen) {
                        guard.disconnect().await;
                        Err(err)
                    } else {
                        Ok(())
                    }
                }
                Err(err) => Err(err),
            }
        };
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
        let view = guard.snapshot_view(false);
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
        let mut guard = session.lock().await;
        let pending_view = guard.snapshot_view(true);
        dispatch_view(
            window.clone(),
            tray.clone(),
            Arc::clone(&filters),
            pending_view,
        );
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
            guard.disconnect().await;
            let _ = guard.set_ingress_mode(current).await;
            if was_connected {
                let prev_prot = hooks.protector_for(current);
                if guard.connect(prev_prot).await.is_ok() {
                    let listen = guard.active_local_proxy_addr();
                    if hooks.on_after_connect(&mut guard, current, listen).is_err() {
                        guard.disconnect().await;
                    }
                }
            }
        }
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
    view: SessionView,
) {
    #[cfg(not(target_os = "android"))]
    schedule_apply(window, tray, filters, view);
    #[cfg(target_os = "android")]
    {
        let _ = tray;
        schedule_apply_android(window, filters, view);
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
        if let Some(tr) = tray.as_ref().and_then(slint::Weak::upgrade) {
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
