//! Virtual LAN toggle, per-subnet mount, conflict-swap, and public key copy callbacks.

use crate::MainWindow;
use crate::actions::{OptionalTray, dispatch_view, toast_on_ui};
use crate::controller::UiFilterState;
use crate::platform::PlatformHooks;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use xp_client::session::ClientSession;
use xp_client::vlan_view::find_cross_vlan_subnet_conflicts;

pub(crate) fn bind_vlan_callbacks(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    bind_toggle_vlan(
        window,
        Arc::clone(&session),
        rt.clone(),
        Arc::clone(&hooks),
        Arc::clone(&filters),
        win_weak.clone(),
        tray_weak.clone(),
    );
    bind_toggle_vlan_subnet(
        window,
        Arc::clone(&session),
        rt.clone(),
        Arc::clone(&hooks),
        Arc::clone(&filters),
        win_weak.clone(),
        tray_weak.clone(),
    );
    bind_conflict_callbacks(
        window,
        Arc::clone(&session),
        rt.clone(),
        Arc::clone(&hooks),
        Arc::clone(&filters),
        win_weak.clone(),
        tray_weak.clone(),
    );
    bind_copy_pubkey(window, session, rt, hooks, win_weak);
}

fn bind_toggle_vlan(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    window.on_toggle_vlan(move |vlan_id| {
        let id = vlan_id.to_string();
        let s = Arc::clone(&session);
        let h = Arc::clone(&hooks);
        let f = Arc::clone(&filters);
        let w = win_weak.clone();
        let t = tray_weak.clone();
        rt.spawn(async move {
            let enabling = {
                let guard = s.lock().await;
                !guard.config().vlan_is_enabled(&id)
            };
            if enabling {
                let prep_hooks = Arc::clone(&h);
                let prep = tokio::task::spawn_blocking(move || prep_hooks.on_prepare_vlan())
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("prepare vlan task failed: {e}")));
                if let Err(err) = prep {
                    sync_overlay(&f, &h);
                    let view = s.lock().await.snapshot_view(false);
                    dispatch_view(w.clone(), t, f, view);
                    toast_on_ui(w, &format!("准备组网环境失败：{err}"));
                    return;
                }
            }
            let mut guard = s.lock().await;
            let prev_mounts = guard.config().vlan_mounts.clone();
            let res = guard
                .set_vlan_enabled(&id, enabling)
                .and_then(|()| h.on_vlan_reconcile(&mut guard));
            if res.is_err() {
                let _ = guard.restore_vlan_mounts(prev_mounts);
                let _ = h.on_vlan_reconcile(&mut guard);
            }
            if !enabling {
                let mut fg = f.lock().expect("filters");
                if fg
                    .pending_vlan_conflict
                    .as_ref()
                    .is_some_and(|c| c.target_vlan_id == id)
                {
                    fg.pending_vlan_conflict = None;
                }
            }
            sync_overlay(&f, &h);
            let view = guard.snapshot_view(false);
            drop(guard);
            dispatch_view(w.clone(), t, f, view);
            match res {
                Ok(()) => toast_on_ui(
                    w,
                    if enabling {
                        "已启用虚拟局域网"
                    } else {
                        "已关闭虚拟局域网"
                    },
                ),
                Err(err) => toast_on_ui(w, &format!("切换虚拟局域网失败：{err}")),
            }
        });
    });
}

fn bind_toggle_vlan_subnet(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    window.on_toggle_vlan_subnet(move |vlan_id, cidr| {
        let id = vlan_id.to_string();
        let cidr_s = cidr.to_string();
        let s = Arc::clone(&session);
        let h = Arc::clone(&hooks);
        let f = Arc::clone(&filters);
        let w = win_weak.clone();
        let t = tray_weak.clone();
        rt.spawn(async move {
            let mut guard = s.lock().await;
            let cur_mounted = {
                let is_virtual = guard
                    .config()
                    .projection
                    .as_ref()
                    .and_then(|p| p.virtual_lans.as_deref())
                    .and_then(|vs| vs.iter().find(|v| v.vlan_id == id))
                    .is_some_and(|v| {
                        v.virtual_ipv4_cidr.as_deref() == Some(cidr_s.as_str())
                            || v.virtual_ipv6_cidr.as_deref() == Some(cidr_s.as_str())
                    });
                if is_virtual {
                    guard.config().vlan_virtual_cidr_mounted(&id, &cidr_s)
                } else {
                    guard.config().vlan_subnet_mounted(&id, &cidr_s)
                }
            };
            let next_mounted = !cur_mounted;
            if next_mounted
                && let Some(conflict) =
                    find_cross_vlan_subnet_conflicts(guard.config(), &id, &cidr_s)
            {
                f.lock().expect("filters").pending_vlan_conflict = Some(conflict);
                sync_overlay(&f, &h);
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w, t, f, view);
                return;
            }
            let prev_mounts = guard.config().vlan_mounts.clone();
            let res = guard
                .set_vlan_subnet_mounted(&id, &cidr_s, next_mounted)
                .and_then(|()| h.on_vlan_reconcile(&mut guard));
            if res.is_err() {
                let _ = guard.restore_vlan_mounts(prev_mounts);
                let _ = h.on_vlan_reconcile(&mut guard);
            }
            sync_overlay(&f, &h);
            let view = guard.snapshot_view(false);
            drop(guard);
            dispatch_view(w.clone(), t, f, view);
            if let Err(err) = res {
                toast_on_ui(w, &format!("更新网段挂载失败：{err}"));
            }
        });
    });
}

fn bind_conflict_callbacks(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    {
        let (s, r, h, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_confirm_vlan_conflict(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let Some(conflict) = f.lock().expect("filters").pending_vlan_conflict.take() else {
                    return;
                };
                let prep_hooks = Arc::clone(&h);
                let prep = tokio::task::spawn_blocking(move || prep_hooks.on_prepare_vlan())
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("prepare vlan task failed: {e}")));
                if let Err(err) = prep {
                    sync_overlay(&f, &h);
                    let view = s.lock().await.snapshot_view(false);
                    dispatch_view(w.clone(), t, f, view);
                    toast_on_ui(w, &format!("准备组网环境失败：{err}"));
                    return;
                }
                let mut guard = s.lock().await;
                let prev_mounts = guard.config().vlan_mounts.clone();
                let res = guard
                    .swap_vlan_subnet_mount(
                        &conflict.target_vlan_id,
                        &conflict.target_cidr,
                        &conflict.unmount_pairs(),
                    )
                    .and_then(|()| h.on_vlan_reconcile(&mut guard));
                if res.is_err() {
                    let _ = guard.restore_vlan_mounts(prev_mounts);
                    let _ = h.on_vlan_reconcile(&mut guard);
                }
                sync_overlay(&f, &h);
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(()) => toast_on_ui(w, "已切换网段路由挂载"),
                    Err(err) => toast_on_ui(w, &format!("切换网段失败：{err}")),
                }
            });
        });
    }
    {
        window.on_cancel_vlan_conflict(move || {
            filters.lock().expect("filters").pending_vlan_conflict = None;
            let s = Arc::clone(&session);
            let h = Arc::clone(&hooks);
            let f = Arc::clone(&filters);
            let w = win_weak.clone();
            let t = tray_weak.clone();
            rt.spawn(async move {
                sync_overlay(&f, &h);
                let view = s.lock().await.snapshot_view(false);
                dispatch_view(w, t, f, view);
            });
        });
    }
}

fn bind_copy_pubkey(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    win_weak: slint::Weak<MainWindow>,
) {
    window.on_copy_vlan_pubkey(move || {
        let s = Arc::clone(&session);
        let h = Arc::clone(&hooks);
        let w = win_weak.clone();
        rt.spawn(async move {
            let key = h
                .vlan_host_overlay()
                .peer_public_key
                .or(s.lock().await.vlan_peer_public_key());
            match key {
                Some(pubkey) => {
                    let _ = h.on_copy_text(&pubkey);
                    toast_on_ui(w, "已复制本机公钥");
                }
                None => toast_on_ui(w, "尚未生成本机设备公钥"),
            }
        });
    });
}

pub(crate) fn sync_overlay(filters: &Arc<Mutex<UiFilterState>>, hooks: &Arc<dyn PlatformHooks>) {
    filters.lock().expect("filters").vlan_overlay = hooks.vlan_host_overlay();
}
