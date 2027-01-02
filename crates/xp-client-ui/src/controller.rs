//! UI controller binding [`xp_client::session::ClientSession`] to Slint models and callbacks.

use crate::MainWindow;
#[cfg(not(target_os = "android"))]
use crate::actions::schedule_apply;
#[cfg(target_os = "android")]
use crate::actions::schedule_apply_android;
use crate::actions::{
    OptionalTray, dispatch_view, empty_tray_slot, refresh_async, spawn_select_mode,
    spawn_toggle_connection, spawn_toggle_ingress, toast_on_ui,
};
#[cfg(not(target_os = "android"))]
use crate::apply::apply_view_to_tray;
use crate::apply::apply_view_to_window;
use crate::platform::{NoopPlatformHooks, PlatformHooks, VlanHostOverlay};
use slint::ComponentHandle;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use xp_client::session::ClientSession;
use xp_client::vlan_view::VlanSubnetConflict;

/// Initial host flags passed when constructing a [`UiController`].
#[derive(Debug, Clone)]
pub struct UiOptions {
    pub show_recovery_banner: bool,
    pub recovery_text: String,
    pub recovery_action: String,
    pub close_to_tray: bool,
    pub hide_dock_icon: bool,
    pub launch_at_login: bool,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            show_recovery_banner: false,
            recovery_text: "上次退出未还原系统代理".to_owned(),
            recovery_action: "恢复默认".to_owned(),
            close_to_tray: true,
            hide_dock_icon: false,
            launch_at_login: false,
        }
    }
}

/// UI-side transient filter and accordion state kept independent of `config.json`.
#[derive(Debug, Clone, Default)]
pub struct UiFilterState {
    pub group_query: String,
    pub show_hidden_groups: bool,
    pub expanded_groups: BTreeSet<String>,
    pub rule_query: String,
    pub rule_source_filter: String,
    pub draft_raw_rules: Option<String>,
    pub editor_error: String,
    pub onboard_error: String,
    pub onboard_busy: bool,
    pub show_recovery_banner: bool,
    pub recovery_text: String,
    pub recovery_action: String,
    pub connecting: bool,
    pub mixed_listen_edit_generation: u64,
    pub local_inbound_edit_generation: u64,
    pub close_to_tray: bool,
    pub hide_dock_icon: bool,
    pub launch_at_login: bool,
    pub low_memory_hard: bool,
    pub last_bytes_down: u64,
    pub last_bytes_up: u64,
    pub initialized_expansion: bool,
    pub initialized_disallowed_draft: bool,
    pub initialized_screen: bool,
    pub vlan_overlay: VlanHostOverlay,
    pub pending_vlan_conflict: Option<VlanSubnetConflict>,
}

/// Coordinates the single-process `ClientSession` with the Slint `MainWindow` (and optional tray).
pub struct UiController {
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    #[cfg_attr(target_os = "android", allow(dead_code))]
    tray: OptionalTray,
}

impl UiController {
    pub fn new(
        window: &MainWindow,
        session: Arc<AsyncMutex<ClientSession>>,
        rt: Handle,
        hooks: Option<Arc<dyn PlatformHooks>>,
        options: UiOptions,
    ) -> Self {
        let filters = UiFilterState {
            rule_source_filter: "all".to_owned(),
            show_recovery_banner: options.show_recovery_banner,
            recovery_text: options.recovery_text,
            recovery_action: options.recovery_action,
            close_to_tray: options.close_to_tray,
            hide_dock_icon: options.hide_dock_icon,
            launch_at_login: options.launch_at_login,
            ..UiFilterState::default()
        };
        let controller = Self {
            session,
            rt,
            hooks: hooks.unwrap_or_else(|| Arc::new(NoopPlatformHooks)),
            filters: Arc::new(Mutex::new(filters)),
            window: window.as_weak(),
            tray: empty_tray_slot(),
        };
        controller.bind_window_callbacks(window);
        controller
    }

    #[cfg(not(target_os = "android"))]
    pub fn attach_tray(&mut self, tray: &crate::AppTray) {
        *self.tray.lock().expect("tray") = Some(tray.as_weak());
        let session = Arc::clone(&self.session);
        let rt = self.rt.clone();
        let hooks = Arc::clone(&self.hooks);
        let filters = Arc::clone(&self.filters);
        let win_weak = self.window.clone();
        let tray_slot = Arc::clone(&self.tray);

        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&session),
                rt.clone(),
                Arc::clone(&hooks),
                Arc::clone(&filters),
                win_weak.clone(),
                Arc::clone(&tray_slot),
            );
            tray.on_toggle_connection(move || {
                spawn_toggle_connection(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    Arc::clone(&t),
                );
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&session),
                rt.clone(),
                Arc::clone(&hooks),
                Arc::clone(&filters),
                win_weak.clone(),
                Arc::clone(&tray_slot),
            );
            tray.on_select_mode(move |mode| {
                spawn_select_mode(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    Arc::clone(&t),
                    mode.to_string(),
                );
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&session),
                rt.clone(),
                Arc::clone(&hooks),
                Arc::clone(&filters),
                win_weak.clone(),
                Arc::clone(&tray_slot),
            );
            tray.on_toggle_ingress(move || {
                spawn_toggle_ingress(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    Arc::clone(&t),
                );
            });
        }
        {
            let (w, h) = (win_weak.clone(), Arc::clone(&hooks));
            tray.on_open_window(move || {
                if let Some(win) = w.upgrade() {
                    win.window().set_minimized(false);
                    let _ = win.show();
                    h.on_present_window();
                }
            });
        }
        for (target_screen, cb) in [
            ("groups", "groups"),
            ("rules", "rules"),
            ("vlans", "vlans"),
            ("about", "about"),
        ] {
            let _ = target_screen;
            let (w, h) = (win_weak.clone(), Arc::clone(&hooks));
            match cb {
                "groups" => tray.on_open_groups(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("groups".into());
                        win.window().set_minimized(false);
                        let _ = win.show();
                        h.on_present_window();
                    }
                }),
                "rules" => tray.on_open_rules(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("rules".into());
                        win.window().set_minimized(false);
                        let _ = win.show();
                        h.on_present_window();
                    }
                }),
                "vlans" => tray.on_open_vlans(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("vlans".into());
                        win.window().set_minimized(false);
                        let _ = win.show();
                        h.on_present_window();
                    }
                }),
                _ => tray.on_open_about(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("about".into());
                        win.window().set_minimized(false);
                        let _ = win.show();
                        h.on_present_window();
                    }
                }),
            }
        }
        {
            let (s, r, h, w) = (
                Arc::clone(&session),
                rt.clone(),
                Arc::clone(&hooks),
                win_weak.clone(),
            );
            tray.on_copy_proxy_cmd(move || {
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
            let h = Arc::clone(&hooks);
            tray.on_quit_app(move || {
                h.on_quit_requested();
            });
        }
    }

    pub fn close_to_tray(&self) -> bool {
        self.filters.lock().expect("filters").close_to_tray
    }

    pub fn filters(&self) -> Arc<Mutex<UiFilterState>> {
        Arc::clone(&self.filters)
    }

    /// Refreshes the window (and tray on desktop) synchronously from the current session.
    pub fn refresh_now(&self) {
        let connecting = self
            .hooks
            .is_connecting()
            .unwrap_or_else(|| self.filters.lock().expect("filters").connecting);
        let view = self
            .rt
            .block_on(async { self.session.lock().await.snapshot_view(connecting) });
        let mut guard = self.filters.lock().expect("filters");
        guard.vlan_overlay = self.hooks.vlan_host_overlay();
        if let Some(win) = self.window.upgrade() {
            apply_view_to_window(&win, &view, &mut guard);
        }
        #[cfg(not(target_os = "android"))]
        if let Some(tray) = self
            .tray
            .lock()
            .expect("tray")
            .as_ref()
            .and_then(slint::Weak::upgrade)
        {
            apply_view_to_tray(&tray, &view);
        }
    }

    /// Starts a periodic refresh timer (must be called on the Slint UI thread).
    pub fn spawn_periodic_refresh(&self) -> slint::Timer {
        let timer = slint::Timer::default();
        let session = Arc::clone(&self.session);
        let rt = self.rt.clone();
        let hooks = Arc::clone(&self.hooks);
        let filters = Arc::clone(&self.filters);
        let win_weak = self.window.clone();
        #[cfg(not(target_os = "android"))]
        let tray_slot = Arc::clone(&self.tray);

        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(1),
            move || {
                let s = Arc::clone(&session);
                let h = Arc::clone(&hooks);
                let f = Arc::clone(&filters);
                let w = win_weak.clone();
                #[cfg(not(target_os = "android"))]
                let t = Arc::clone(&tray_slot);
                rt.spawn(async move {
                    let Ok(guard) = s.try_lock() else {
                        return;
                    };
                    let connecting = h
                        .is_connecting()
                        .unwrap_or_else(|| f.lock().expect("filters").connecting);
                    f.lock().expect("filters").connecting = connecting;
                    let view = guard.snapshot_view(connecting);
                    drop(guard);
                    f.lock().expect("filters").vlan_overlay = h.vlan_host_overlay();
                    #[cfg(not(target_os = "android"))]
                    schedule_apply(w, t, f, view);
                    #[cfg(target_os = "android")]
                    schedule_apply_android(w, f, view);
                });
            },
        );
        timer
    }

    fn bind_window_callbacks(&self, window: &MainWindow) {
        #[cfg(not(target_os = "android"))]
        let tray_weak = Arc::clone(&self.tray);
        #[cfg(target_os = "android")]
        let tray_weak: OptionalTray = ();

        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_toggle_connection(move || {
                spawn_toggle_connection(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_select_mode(move |mode| {
                spawn_select_mode(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                    mode.to_string(),
                );
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_toggle_ingress(move || {
                spawn_toggle_ingress(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (h, f, w) = (
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
            );
            window.on_recover_host(move || match h.on_recover_host_state() {
                Ok(()) => {
                    f.lock().expect("filters").show_recovery_banner = false;
                    if let Some(win) = w.upgrade() {
                        win.set_show_recovery_banner(false);
                        win.set_toast_text("已恢复系统代理设置".into());
                    }
                }
                Err(error) => {
                    toast_on_ui(w.clone(), &format!("恢复失败：{error}"));
                }
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_group_search_changed(move |q| {
                f.lock().expect("filters").group_query = q.to_string();
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_toggle_all_groups(move || {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                r.spawn(async move {
                    let view = s.lock().await.snapshot_view(false);
                    {
                        let mut guard = f.lock().expect("filters");
                        let displayed: Vec<&str> = if guard.show_hidden_groups {
                            view.groups
                                .iter()
                                .chain(view.hidden_groups.iter())
                                .map(|g| g.name.as_str())
                                .collect()
                        } else {
                            view.groups.iter().map(|g| g.name.as_str()).collect()
                        };
                        let all_open = !displayed.is_empty()
                            && displayed
                                .iter()
                                .all(|name| guard.expanded_groups.contains(*name));
                        if all_open {
                            guard.expanded_groups.clear();
                        } else {
                            guard.expanded_groups =
                                displayed.into_iter().map(str::to_owned).collect();
                        }
                    }
                    dispatch_view(w, t, f, view);
                });
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_toggle_hidden_groups(move || {
                {
                    let mut guard = f.lock().expect("filters");
                    guard.show_hidden_groups = !guard.show_hidden_groups;
                }
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_toggle_group_expand(move |name| {
                {
                    let mut guard = f.lock().expect("filters");
                    let key = name.to_string();
                    if !guard.expanded_groups.remove(&key) {
                        guard.expanded_groups.insert(key);
                    }
                }
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_select_group_member(move |group, member| {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                let g = group.to_string();
                let m = member.to_string();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.select_group_member(&g, &m).await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
                    dispatch_view(w.clone(), t, f, view);
                    match res {
                        Ok(()) => toast_on_ui(w, &format!("已切换 {g}")),
                        Err(err) => toast_on_ui(w, &format!("切换失败：{err}")),
                    }
                });
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_lock_group_current(move |group| {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                let g = group.to_string();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.lock_group_current(&g).await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
                    dispatch_view(w.clone(), t, f, view);
                    match res {
                        Ok(label) => toast_on_ui(w, &format!("已锁定 {g} -> {label}（演练模式）")),
                        Err(err) => toast_on_ui(w, &format!("锁定失败：{err}")),
                    }
                });
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_lock_group_member(move |group, member| {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                let g = group.to_string();
                let m = member.to_string();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.lock_group_member(&g, &m).await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
                    dispatch_view(w.clone(), t, f, view);
                    match res {
                        Ok(()) => toast_on_ui(w, &format!("已锁定 {g}（演练模式）")),
                        Err(err) => toast_on_ui(w, &format!("锁定失败：{err}")),
                    }
                });
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_unlock_group(move |group| {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                let g = group.to_string();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.unlock_group(&g).await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
                    dispatch_view(w.clone(), t, f, view);
                    match res {
                        Ok(()) => toast_on_ui(w, &format!("已解锁 {g}")),
                        Err(err) => toast_on_ui(w, &format!("解锁失败：{err}")),
                    }
                });
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_rule_search_changed(move |q| {
                f.lock().expect("filters").rule_query = q.to_string();
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_rule_source_filter_changed(move |src| {
                f.lock().expect("filters").rule_source_filter = src.to_string();
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
            });
        }
        {
            let (f, w) = (Arc::clone(&self.filters), self.window.clone());
            window.on_insert_raw_snippet(move |snippet| {
                if let Some(win) = w.upgrade() {
                    let mut text = win.get_raw_rules_text().to_string();
                    let snip = snippet.as_str();
                    if !text.is_empty()
                        && !text.ends_with('\n')
                        && !text.ends_with(',')
                        && snip.contains(',')
                    {
                        text.push('\n');
                    }
                    text.push_str(snip);
                    f.lock().expect("filters").draft_raw_rules = Some(text.clone());
                    win.set_raw_rules_text(text.into());
                }
            });
        }
        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_reset_raw_rules(move || {
                {
                    let mut guard = f.lock().expect("filters");
                    guard.draft_raw_rules = None;
                    guard.editor_error.clear();
                }
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    t.clone(),
                );
                toast_on_ui(w.clone(), "已恢复已保存的本地规则");
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_save_raw_rules(move |raw| {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                let text = raw.to_string();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.save_local_rules_raw(&text).await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
                    match res {
                        Ok(count) => {
                            {
                                let mut fg = f.lock().expect("filters");
                                fg.draft_raw_rules = None;
                                fg.editor_error.clear();
                            }
                            dispatch_view(w.clone(), t, f, view);
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() {
                                    win.set_rules_active_tab("chain".into());
                                    win.set_toast_text(
                                        format!("已保存并应用 {count} 条本地规则").into(),
                                    );
                                }
                            });
                        }
                        Err(err) => {
                            {
                                let mut fg = f.lock().expect("filters");
                                fg.draft_raw_rules = Some(text);
                                fg.editor_error = format!("{err:#}");
                            }
                            dispatch_view(w.clone(), t, f, view);
                            toast_on_ui(w, "校验未通过，未改动运行配置");
                        }
                    }
                });
            });
        }
        crate::actions_prefs::bind_prefs_and_import_callbacks(
            window,
            Arc::clone(&self.session),
            self.rt.clone(),
            Arc::clone(&self.hooks),
            Arc::clone(&self.filters),
            self.window.clone(),
            tray_weak.clone(),
        );
        crate::actions_vlan::bind_vlan_callbacks(
            window,
            Arc::clone(&self.session),
            self.rt.clone(),
            Arc::clone(&self.hooks),
            Arc::clone(&self.filters),
            self.window.clone(),
            tray_weak,
        );
    }
}
