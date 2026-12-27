//! UI controller binding [`xp_client::session::ClientSession`] to Slint models and callbacks.

use crate::MainWindow;
#[cfg(not(target_os = "android"))]
use crate::apply::apply_view_to_tray;
use crate::apply::apply_view_to_window;
use crate::platform::{NoopPlatformHooks, PlatformHooks};
use slint::ComponentHandle;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use xp_client::config::ClientIngressMode;
use xp_client::routing::RoutingMode;
use xp_client::session::ClientSession;
use xp_client::session_view::SessionView;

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
    pub close_to_tray: bool,
    pub hide_dock_icon: bool,
    pub launch_at_login: bool,
    pub low_memory_hard: bool,
    pub last_bytes_down: u64,
    pub last_bytes_up: u64,
    pub initialized_expansion: bool,
}

/// Coordinates the single-process `ClientSession` with the Slint `MainWindow` (and optional tray).
pub struct UiController {
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    #[cfg(not(target_os = "android"))]
    tray: Option<slint::Weak<crate::AppTray>>,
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
            #[cfg(not(target_os = "android"))]
            tray: None,
        };
        controller.bind_window_callbacks(window);
        controller
    }

    #[cfg(not(target_os = "android"))]
    pub fn attach_tray(&mut self, tray: &crate::AppTray) {
        self.tray = Some(tray.as_weak());
        let session = Arc::clone(&self.session);
        let rt = self.rt.clone();
        let hooks = Arc::clone(&self.hooks);
        let filters = Arc::clone(&self.filters);
        let win_weak = self.window.clone();
        let tray_weak = tray.as_weak();

        {
            let (s, r, h, f, w, t) = (
                Arc::clone(&session),
                rt.clone(),
                Arc::clone(&hooks),
                Arc::clone(&filters),
                win_weak.clone(),
                tray_weak.clone(),
            );
            tray.on_toggle_connection(move || {
                spawn_toggle_connection(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    Some(t.clone()),
                );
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
            tray.on_select_mode(move |mode| {
                spawn_select_mode(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&f),
                    w.clone(),
                    Some(t.clone()),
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
                tray_weak.clone(),
            );
            tray.on_toggle_ingress(move || {
                spawn_toggle_ingress(
                    Arc::clone(&s),
                    r.clone(),
                    Arc::clone(&h),
                    Arc::clone(&f),
                    w.clone(),
                    Some(t.clone()),
                );
            });
        }
        {
            let w = win_weak.clone();
            tray.on_open_window(move || {
                if let Some(win) = w.upgrade() {
                    let _ = win.show();
                }
            });
        }
        for (target_screen, cb) in [("groups", "groups"), ("rules", "rules"), ("about", "about")] {
            let _ = target_screen;
            let w = win_weak.clone();
            match cb {
                "groups" => tray.on_open_groups(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("groups".into());
                        let _ = win.show();
                    }
                }),
                "rules" => tray.on_open_rules(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("rules".into());
                        let _ = win.show();
                    }
                }),
                _ => tray.on_open_about(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_active_screen("about".into());
                        let _ = win.show();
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
        let view = self
            .rt
            .block_on(async { self.session.lock().await.snapshot_view(false) });
        let mut guard = self.filters.lock().expect("filters");
        if let Some(win) = self.window.upgrade() {
            apply_view_to_window(&win, &view, &mut guard);
        }
        #[cfg(not(target_os = "android"))]
        if let Some(tray) = self.tray.as_ref().and_then(slint::Weak::upgrade) {
            apply_view_to_tray(&tray, &view);
        }
    }

    /// Starts a periodic refresh timer (must be called on the Slint UI thread).
    pub fn spawn_periodic_refresh(&self) -> slint::Timer {
        let timer = slint::Timer::default();
        let session = Arc::clone(&self.session);
        let rt = self.rt.clone();
        let filters = Arc::clone(&self.filters);
        let win_weak = self.window.clone();
        #[cfg(not(target_os = "android"))]
        let tray_weak = self.tray.clone();

        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(1),
            move || {
                let s = Arc::clone(&session);
                let f = Arc::clone(&filters);
                let w = win_weak.clone();
                #[cfg(not(target_os = "android"))]
                let t = tray_weak.clone();
                rt.spawn(async move {
                    let view = s.lock().await.snapshot_view(false);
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
        let tray_weak = self.tray.clone();
        #[cfg(target_os = "android")]
        let tray_weak: Option<()> = None;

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
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_select_mode(move |mode| {
                spawn_select_mode(
                    Arc::clone(&s),
                    r.clone(),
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
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_group_search_changed(move |q| {
                f.lock().expect("filters").group_query = q.to_string();
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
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
                        let all_open = !view.groups.is_empty()
                            && view
                                .groups
                                .iter()
                                .all(|g| guard.expanded_groups.contains(&g.name));
                        if all_open {
                            guard.expanded_groups.clear();
                        } else {
                            guard.expanded_groups =
                                view.groups.iter().map(|g| g.name.clone()).collect();
                        }
                    }
                    dispatch_view(w, t, f, view);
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
            window.on_rule_search_changed(move |q| {
                f.lock().expect("filters").rule_query = q.to_string();
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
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
            window.on_rule_source_filter_changed(move |src| {
                f.lock().expect("filters").rule_source_filter = src.to_string();
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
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
                    if !text.is_empty() && !text.ends_with('\n') && !text.ends_with(',') {
                        if snip.contains(',') {
                            text.push('\n');
                        }
                    }
                    text.push_str(snip);
                    f.lock().expect("filters").draft_raw_rules = Some(text.clone());
                    win.set_raw_rules_text(text.into());
                }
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
            window.on_reset_raw_rules(move || {
                {
                    let mut guard = f.lock().expect("filters");
                    guard.draft_raw_rules = None;
                    guard.editor_error.clear();
                }
                refresh_async(
                    Arc::clone(&s),
                    r.clone(),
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
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak.clone(),
            );
            window.on_refresh_subscription(move || {
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.refresh_subscription().await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
                    dispatch_view(w.clone(), t, f, view);
                    match res {
                        Ok(n) => toast_on_ui(w, &format!("已更新订阅（{n} 个节点）")),
                        Err(err) => toast_on_ui(w, &format!("更新失败：{err}")),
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
            window.on_submit_import(move |raw| {
                let s = Arc::clone(&s);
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
        {
            let (f, w) = (Arc::clone(&self.filters), self.window.clone());
            window.on_toggle_launch_at_login(move || {
                let mut fg = f.lock().expect("filters");
                fg.launch_at_login = !fg.launch_at_login;
                if let Some(win) = w.upgrade() {
                    win.set_launch_at_login(fg.launch_at_login);
                }
            });
        }
        {
            let (f, w) = (Arc::clone(&self.filters), self.window.clone());
            window.on_toggle_close_to_tray(move || {
                let mut fg = f.lock().expect("filters");
                fg.close_to_tray = !fg.close_to_tray;
                if let Some(win) = w.upgrade() {
                    win.set_close_to_tray(fg.close_to_tray);
                }
            });
        }
        {
            let (h, f, w) = (
                Arc::clone(&self.hooks),
                Arc::clone(&self.filters),
                self.window.clone(),
            );
            window.on_toggle_hide_dock(move || {
                let next = {
                    let mut fg = f.lock().expect("filters");
                    fg.hide_dock_icon = !fg.hide_dock_icon;
                    fg.hide_dock_icon
                };
                let _ = h.on_set_dock_hidden(next);
                if let Some(win) = w.upgrade() {
                    win.set_hide_dock_icon(next);
                }
            });
        }
        {
            let (f, w) = (Arc::clone(&self.filters), self.window.clone());
            window.on_toggle_low_memory(move || {
                let next = {
                    let mut fg = f.lock().expect("filters");
                    fg.low_memory_hard = !fg.low_memory_hard;
                    fg.low_memory_hard
                };
                if let Some(win) = w.upgrade() {
                    win.set_low_memory_hard(next);
                }
            });
        }
        {
            let (s, r, f, w, t) = (
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.filters),
                self.window.clone(),
                tray_weak,
            );
            window.on_save_disallowed_apps(move |raw| {
                let apps: Vec<String> = raw
                    .split([',', '\n', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                let s = Arc::clone(&s);
                let f = Arc::clone(&f);
                let w = w.clone();
                let t = t.clone();
                r.spawn(async move {
                    let mut guard = s.lock().await;
                    let res = guard.set_disallowed_apps(apps).await;
                    let view = guard.snapshot_view(false);
                    drop(guard);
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
                Arc::clone(&self.session),
                self.rt.clone(),
                Arc::clone(&self.hooks),
                self.window.clone(),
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
            let w = self.window.clone();
            window.on_select_theme(move |mode| {
                if let Some(win) = w.upgrade() {
                    win.set_theme_mode(mode);
                }
            });
        }
    }
}

#[cfg(not(target_os = "android"))]
type OptionalTray = Option<slint::Weak<crate::AppTray>>;
#[cfg(target_os = "android")]
type OptionalTray = Option<()>;

fn refresh_async(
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

fn spawn_toggle_connection(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
) {
    rt.spawn(async move {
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
                    if let Err(err) = hooks.on_after_connect(mode, listen) {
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

fn spawn_select_mode(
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

fn spawn_toggle_ingress(
    session: Arc<AsyncMutex<ClientSession>>,
    rt: Handle,
    hooks: Arc<dyn PlatformHooks>,
    filters: Arc<Mutex<UiFilterState>>,
    window: slint::Weak<MainWindow>,
    tray: OptionalTray,
) {
    rt.spawn(async move {
        let mut guard = session.lock().await;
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
                res = hooks.on_after_connect(next, guard.active_local_proxy_addr());
                if res.is_err() {
                    guard.disconnect().await;
                    let _ = guard.set_ingress_mode(current).await;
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

fn dispatch_view(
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
fn schedule_apply(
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
fn schedule_apply_android(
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

fn toast_on_ui(window: slint::Weak<MainWindow>, message: &str) {
    let msg = message.to_owned();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = window.upgrade() {
            win.set_toast_text(msg.into());
        }
    });
}
