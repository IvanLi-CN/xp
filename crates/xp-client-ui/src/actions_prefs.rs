//! Preference, subscription, and onboarding callbacks split out of `controller.rs`.

use crate::MainWindow;
use crate::actions::{OptionalTray, current_connecting, dispatch_view, toast_on_ui};
use crate::controller::UiFilterState;
use crate::platform::PlatformHooks;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;

pub(crate) fn bind_prefs_and_import_callbacks(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    bind_subscription_callbacks(
        window,
        Arc::clone(&session),
        rt.clone(),
        Arc::clone(&hooks),
        Arc::clone(&filters),
        win_weak.clone(),
        tray_weak.clone(),
    );
    bind_local_inbound_callbacks(
        window,
        Arc::clone(&session),
        rt.clone(),
        Arc::clone(&filters),
        win_weak.clone(),
        tray_weak.clone(),
    );
    bind_system_proxy_inbound_callbacks(
        window,
        Arc::clone(&session),
        rt.clone(),
        Arc::clone(&hooks),
        Arc::clone(&filters),
        win_weak.clone(),
        tray_weak.clone(),
    );
    bind_shell_pref_callbacks(window, session, rt, hooks, filters, win_weak, tray_weak);
}

fn bind_local_inbound_callbacks(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    {
        let f = Arc::clone(&filters);
        window.on_begin_local_inbound_edit(move || {
            f.lock().expect("filters").local_inbound_edit_generation += 1;
        });
    }
    {
        let (s, r, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_toggle_local_inbound(move |key| {
            let key = key.to_string();
            let s = Arc::clone(&s);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let enabled = guard
                    .snapshot_view(false)
                    .local_inbounds
                    .into_iter()
                    .find(|entry| entry.key == key)
                    .is_some_and(|entry| entry.enabled);
                let res = guard.set_local_inbound_enabled(&key, !enabled).await;
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                if let Err(err) = res {
                    toast_on_ui(w, &format!("切换本地入站失败：{err}"));
                }
            });
        });
    }
    {
        let (s, r, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_save_local_inbound_port(move |key, raw| {
            let key = key.to_string();
            let raw = raw.to_string();
            let generation = f.lock().expect("filters").local_inbound_edit_generation;
            let s = Arc::clone(&s);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let parsed = raw
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(|| anyhow::anyhow!("端口必须是 1-65535 的数字"));
                let mut guard = s.lock().await;
                let res = match parsed {
                    Ok(port) => guard.set_local_inbound_port(&key, port).await,
                    Err(err) => Err(err),
                };
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, Arc::clone(&f), view);
                match res {
                    Ok(()) => {
                        let key = key.clone();
                        let f_clear = Arc::clone(&f);
                        let w_clear = w.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(win) = w_clear.upgrade() {
                                finish_local_inbound_edit(
                                    &win,
                                    &f_clear.lock().expect("filters"),
                                    &key,
                                    generation,
                                );
                            }
                        });
                        toast_on_ui(w, "端口已更新");
                    }
                    Err(err) => toast_on_ui(w, &format!("保存端口失败：{err}")),
                }
            });
        });
    }
    {
        let (s, r, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_randomize_local_inbound_port(move |key| {
            let key = key.to_string();
            let s = Arc::clone(&s);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let res = guard.randomize_local_inbound_port(&key).await;
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(port) => toast_on_ui(w, &format!("已随机分配端口 {port}")),
                    Err(err) => toast_on_ui(w, &format!("随机分配端口失败：{err}")),
                }
            });
        });
    }
}

pub(crate) fn mixed_listen_edit_current(filters: &UiFilterState, generation: u64) -> bool {
    filters.mixed_listen_edit_generation == generation
}

pub(crate) fn local_inbound_edit_current(filters: &UiFilterState, generation: u64) -> bool {
    filters.local_inbound_edit_generation == generation
}

pub(crate) fn finish_local_inbound_edit(
    win: &MainWindow,
    filters: &UiFilterState,
    key: &str,
    generation: u64,
) {
    if win.get_local_inbound_editing_key().as_str() == key
        && local_inbound_edit_current(filters, generation)
    {
        win.set_local_inbound_editing_key("".into());
        win.set_local_inbound_port_draft("".into());
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MixedListenChange {
    SetPort(u16),
    Randomize,
    ToggleAllowLan,
}

pub(crate) async fn apply_mixed_listen_change(
    session: &Arc<AsyncMutex<ClientSession>>,
    hooks: &Arc<dyn PlatformHooks>,
    filters: Option<&Arc<Mutex<UiFilterState>>>,
    change: MixedListenChange,
) -> anyhow::Result<u16> {
    let mut guard = session.lock().await;
    let was_connected = guard.is_connected();
    let mode = guard.ingress_config().mode;
    let prev_allow_lan = guard.allow_lan();
    let prev_port = guard.mixed_listen().port();
    let (target_port, target_allow_lan) = match change {
        MixedListenChange::SetPort(port) => (port, prev_allow_lan),
        MixedListenChange::Randomize => (guard.pick_mixed_listen_port()?, prev_allow_lan),
        MixedListenChange::ToggleAllowLan => (prev_port, !prev_allow_lan),
    };
    if target_port == prev_port && target_allow_lan == prev_allow_lan {
        return Ok(prev_port);
    }
    guard.validate_mixed_listen_change(target_port, target_allow_lan)?;

    let host_reload = was_connected && hooks.reloads_connected_ingress();
    if was_connected && !host_reload {
        let _ = hooks.on_before_disconnect();
        guard.disconnect().await;
    }
    let mut result = guard
        .apply_mixed_listen_config(target_port, target_allow_lan)
        .await;
    if result.is_ok() && host_reload {
        // Host-owned reloads (Android VpnService) are asynchronous; a dispatch failure rolls
        // back synchronously, while a later tunnel failure is surfaced by host error state.
        result = hooks.on_ingress_config_changed();
        if result.is_err() {
            let _ = guard
                .apply_mixed_listen_config(prev_port, prev_allow_lan)
                .await;
            let _ = hooks.on_ingress_config_changed();
        }
    } else if result.is_ok() && was_connected {
        let protector = hooks.protector_for(mode);
        result = match guard.connect(protector).await {
            Ok(()) => {
                let listen = guard.active_local_proxy_addr();
                hooks.on_after_connect(&mut guard, mode, listen)
            }
            Err(err) => Err(err),
        };
    }
    if result.is_err() && was_connected && !host_reload {
        let _ = hooks.on_before_disconnect();
        guard.disconnect().await;
        let _ = guard
            .apply_mixed_listen_config(prev_port, prev_allow_lan)
            .await;
        let protector = hooks.protector_for(mode);
        if guard.connect(protector).await.is_ok() {
            let listen = guard.active_local_proxy_addr();
            if hooks.on_after_connect(&mut guard, mode, listen).is_err() {
                let _ = hooks.on_before_disconnect();
                guard.disconnect().await;
            }
        }
    }
    if let Some(filters) = filters {
        let observed = hooks.is_connecting();
        let mut guard = filters.lock().expect("filters");
        guard.connecting = observed.unwrap_or(guard.connecting);
    }
    match result {
        Ok(()) => Ok(guard.mixed_listen().port()),
        Err(err) => Err(err),
    }
}

fn bind_system_proxy_inbound_callbacks(
    window: &MainWindow,
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    win_weak: slint::Weak<MainWindow>,
    tray_weak: OptionalTray,
) {
    {
        let f = Arc::clone(&filters);
        window.on_begin_mixed_listen_edit(move || {
            f.lock().expect("filters").mixed_listen_edit_generation += 1;
        });
    }
    {
        let (s, r, h, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_save_mixed_listen_port(move |raw| {
            let raw = raw.to_string();
            let generation = f.lock().expect("filters").mixed_listen_edit_generation;
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let parsed = raw
                    .trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(|| anyhow::anyhow!("端口必须是 1-65535 的数字"));
                let res = match parsed {
                    Ok(port) => {
                        apply_mixed_listen_change(
                            &s,
                            &h,
                            Some(&f),
                            MixedListenChange::SetPort(port),
                        )
                        .await
                    }
                    Err(err) => Err(err),
                };
                let connecting = current_connecting(&h, &f);
                f.lock().expect("filters").connecting = connecting;
                let view = s.lock().await.snapshot_view(connecting);
                let f_clear = Arc::clone(&f);
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(port) => {
                        let w_clear = w.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(win) = w_clear.upgrade() {
                                finish_mixed_listen_edit(
                                    &win,
                                    &f_clear.lock().expect("filters"),
                                    generation,
                                );
                            }
                        });
                        toast_on_ui(w, &format!("系统代理端口已更新为 {port}"));
                    }
                    Err(err) => toast_on_ui(w, &format!("保存系统代理端口失败：{err}")),
                }
            });
        });
    }
    {
        let (s, r, h, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_randomize_mixed_listen_port(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let res =
                    apply_mixed_listen_change(&s, &h, Some(&f), MixedListenChange::Randomize).await;
                let connecting = current_connecting(&h, &f);
                f.lock().expect("filters").connecting = connecting;
                let view = s.lock().await.snapshot_view(connecting);
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(port) => toast_on_ui(w, &format!("已随机分配系统代理端口 {port}")),
                    Err(err) => toast_on_ui(w, &format!("随机分配系统代理端口失败：{err}")),
                }
            });
        });
    }
    {
        let (s, r, h, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_toggle_lan_sharing(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let res =
                    apply_mixed_listen_change(&s, &h, Some(&f), MixedListenChange::ToggleAllowLan)
                        .await;
                let connecting = current_connecting(&h, &f);
                f.lock().expect("filters").connecting = connecting;
                let view = s.lock().await.snapshot_view(connecting);
                let allow_lan = view.allow_lan;
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(_) if allow_lan => toast_on_ui(w, "已开启局域网共享（无认证）"),
                    Ok(_) => toast_on_ui(w, "已关闭局域网共享"),
                    Err(err) => toast_on_ui(w, &format!("切换局域网共享失败：{err}")),
                }
            });
        });
    }
}

pub(crate) fn finish_mixed_listen_edit(win: &MainWindow, filters: &UiFilterState, generation: u64) {
    if mixed_listen_edit_current(filters, generation) {
        win.set_mixed_listen_editing(false);
        win.set_mixed_listen_port_draft("".into());
    }
}

fn bind_subscription_callbacks(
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
        window.on_refresh_subscription(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let res = guard.refresh_subscription().await;
                let reconcile_err = if res.is_ok() {
                    h.on_vlan_reconcile(&mut guard).err()
                } else {
                    None
                };
                crate::actions_vlan::sync_overlay(&f, &h);
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                match (res, reconcile_err) {
                    (Ok(n), None) => toast_on_ui(w, &format!("已更新订阅（{n} 个节点）")),
                    (Ok(_), Some(err)) => {
                        toast_on_ui(w, &format!("订阅已更新，但组网同步失败：{err}"))
                    }
                    (Err(err), _) => toast_on_ui(w, &format!("更新失败：{err}")),
                }
            });
        });
    }
    {
        let (s, r, h, f, w, t) = (session, rt, hooks, filters, win_weak, tray_weak);
        window.on_submit_import(move |raw| {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            let text = raw.to_string();
            {
                let mut fg = f.lock().expect("filters");
                fg.onboard_busy = true;
                fg.onboard_error.clear();
            }
            r.spawn(async move {
                let mut guard = s.lock().await;
                let res = guard.import_text_or_url(&text).await;
                if res.is_ok() {
                    let _ = h.on_vlan_reconcile(&mut guard);
                }
                crate::actions_vlan::sync_overlay(&f, &h);
                let view = guard.snapshot_view(false);
                drop(guard);
                match res {
                    Ok(count) => {
                        {
                            let mut fg = f.lock().expect("filters");
                            fg.onboard_busy = false;
                            fg.onboard_error.clear();
                            fg.draft_raw_rules = None;
                        }
                        dispatch_view(w.clone(), t, f, view);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(win) = w.upgrade() {
                                win.set_import_input("".into());
                                win.set_active_screen("home".into());
                                win.set_toast_text(format!("已导入 {count} 个节点").into());
                            }
                        });
                    }
                    Err(err) => {
                        {
                            let mut fg = f.lock().expect("filters");
                            fg.onboard_busy = false;
                            fg.onboard_error = format!("{err:#}");
                        }
                        dispatch_view(w, t, f, view);
                    }
                }
            });
        });
    }
}

fn bind_shell_pref_callbacks(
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
        window.on_toggle_launch_at_login(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let next = !guard.ingress_config().launch_at_login;
                let res = h
                    .on_set_launch_at_login(next)
                    .and_then(|()| guard.update_ingress_prefs(|i| i.launch_at_login = next));
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                if let Err(err) = res {
                    toast_on_ui(w, &format!("设置开机启动失败：{err}"));
                }
            });
        });
    }
    {
        let (s, r, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_toggle_close_to_tray(move || {
            let s = Arc::clone(&s);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let next = !guard.ingress_config().close_to_tray;
                let res = guard.update_ingress_prefs(|i| i.close_to_tray = next);
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                if let Err(err) = res {
                    toast_on_ui(w, &format!("保存偏好失败：{err}"));
                }
            });
        });
    }
    {
        let (s, r, h, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_toggle_hide_dock(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let next = !guard.ingress_config().hide_dock_icon;
                let res = h
                    .on_set_dock_hidden(next)
                    .and_then(|()| guard.update_ingress_prefs(|i| i.hide_dock_icon = next));
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                if let Err(err) = res {
                    toast_on_ui(w, &format!("切换 Dock 图标失败：{err}"));
                }
            });
        });
    }
    {
        let (s, r, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_toggle_low_memory(move || {
            let s = Arc::clone(&s);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let next_profile = if guard.profile() == ResourceProfile::Hard {
                    ResourceProfile::Soft
                } else {
                    ResourceProfile::Hard
                };
                let res = guard.set_resource_profile(next_profile).await;
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(()) => {
                        let msg = if next_profile == ResourceProfile::Hard {
                            "已切换为 hard 低内存档位"
                        } else {
                            "已切换为 soft 标准档位"
                        };
                        toast_on_ui(w, msg);
                    }
                    Err(err) => toast_on_ui(w, &format!("切换内存档位失败：{err}")),
                }
            });
        });
    }
    {
        let (s, r, h, f, w, t) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            Arc::clone(&filters),
            win_weak.clone(),
            tray_weak.clone(),
        );
        window.on_save_disallowed_apps(move |raw| {
            let apps: Vec<String> = raw
                .split([',', '\n', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let was_connected = guard.is_connected();
                let save_res = guard.set_disallowed_apps(apps).await;
                let view = guard.snapshot_view(false);
                drop(guard);
                let res = save_res.and_then(|()| h.on_disallowed_apps_changed(was_connected));
                dispatch_view(w.clone(), t, f, view);
                match res {
                    Ok(()) => toast_on_ui(w, "已保存分应用排除列表"),
                    Err(err) => toast_on_ui(w, &format!("保存失败：{err}")),
                }
            });
        });
    }
    {
        let (s, r, h, w) = (
            Arc::clone(&session),
            rt.clone(),
            Arc::clone(&hooks),
            win_weak.clone(),
        );
        window.on_copy_proxy_cmd(move || {
            let s = Arc::clone(&s);
            let h = Arc::clone(&h);
            let w = w.clone();
            r.spawn(async move {
                let addr = s.lock().await.mixed_listen();
                let cmd = format!("export ALL_PROXY=socks5://{addr}");
                let _ = h.on_copy_text(&cmd);
                toast_on_ui(w, "已复制终端代理命令");
            });
        });
    }
    {
        let (s, r, f, w, t) = (session, rt, filters, win_weak, tray_weak);
        window.on_select_theme(move |mode| {
            let mode_s = mode.to_string();
            let s = Arc::clone(&s);
            let f = Arc::clone(&f);
            let w = w.clone();
            let t = t.clone();
            r.spawn(async move {
                let mut guard = s.lock().await;
                let res = guard.update_ingress_prefs(|i| i.theme_mode = mode_s.clone());
                let view = guard.snapshot_view(false);
                drop(guard);
                dispatch_view(w.clone(), t, f, view);
                if let Err(err) = res {
                    toast_on_ui(w, &format!("保存主题失败：{err}"));
                }
            });
        });
    }
}
