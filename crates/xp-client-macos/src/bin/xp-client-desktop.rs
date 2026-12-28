//! macOS desktop client binary (`XP.app`) embedding `ClientSession` and Slint UI (ADR 0056).

use anyhow::Result;
use clap::Parser;
use slint::{CloseRequestResponse, ComponentHandle};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use xp_client::config::ClientIngressMode;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;
use xp_client::unix_packet_io::UtunPacketIo;
use xp_client_macos::launch_agent::MacosLaunchAgent;
use xp_client_macos::system_proxy::{MacosSystemProxyManager, OsCommandRunner};
use xp_client_macos::tun_helper::{DEFAULT_HELPER_SOCKET, TunHelperClient};
use xp_client_macos::{demo_fixture, dock, helper_install, load_or_recover_session, net_route};
use xp_client_ui::{AppTray, MainWindow, PlatformHooks, UiController, UiOptions};
use xp_proxy_core::socket_protect::IfIndexSocketProtector;
use xp_transport::SocketProtector;

#[derive(Parser, Debug)]
#[command(name = "xp-client-desktop", about = "XP macOS desktop client")]
struct Args {
    /// Private config file path (defaults to ~/Library/Application Support/xp-client/config.json).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Run isolated offline demo fixture inside this directory without touching host network.
    #[arg(long)]
    demo_fixture: Option<PathBuf>,
    /// Skip host networksetup, LaunchAgent, Dock, and TUN helper mutations.
    #[arg(long)]
    no_host_network: bool,
    /// Trigger connection immediately after opening the main window.
    #[arg(long)]
    connect_on_start: bool,
    /// Install and bootstrap the bundled root-owned `xp-tun-helper` LaunchDaemon.
    #[arg(long)]
    install_tun_helper: bool,
    /// Query the installed `xp-tun-helper` daemon status and exit.
    #[arg(long)]
    tun_helper_status: bool,
    /// Print bundle verification metadata as JSON and exit without opening a window.
    #[arg(long)]
    check_bundle: bool,
}

type ActiveUplink = (String, u32, Arc<IfIndexSocketProtector>);

struct MacosHostHooks {
    proxy_mgr: Arc<MacosSystemProxyManager>,
    helper_socket: PathBuf,
    active_helper: Mutex<Option<TunHelperClient>>,
    pending_uplink: Mutex<Option<std::result::Result<ActiveUplink, String>>>,
    active_uplink: Arc<Mutex<Option<ActiveUplink>>>,
    sandbox_host: bool,
    no_host_network: bool,
    skip_launch_agent: bool,
    rt: tokio::runtime::Handle,
    session: Arc<AsyncMutex<ClientSession>>,
    cleanup_done: Arc<Mutex<bool>>,
}

impl PlatformHooks for MacosHostHooks {
    fn protector_for(&self, mode: ClientIngressMode) -> Option<Arc<dyn SocketProtector>> {
        if self.sandbox_host || mode != ClientIngressMode::Tun {
            *self.pending_uplink.lock().expect("pending_uplink") = None;
            return None;
        }
        let runner = OsCommandRunner;
        match net_route::build_typed_uplink_protector(&runner, net_route::system_if_nametoindex) {
            Ok((uplink, protector)) => {
                let own_peer: IpAddr = "10.0.0.1".parse().expect("valid peer");
                if let Ok(Some((iface, gw))) =
                    net_route::detect_foreign_tun_route(&runner, None, own_peer)
                {
                    let gw_note = gw.map(|ip| format!(" -> {ip}")).unwrap_or_default();
                    let reason = format!(
                        "检测到其他 TUN 虚拟网卡正在接管系统路由（{iface}{gw_note}），\
                         请先关闭其他 VPN/代理的 TUN 模式后再开启 XP TUN"
                    );
                    *self.pending_uplink.lock().expect("pending_uplink") =
                        Some(Err(reason.clone()));
                    return Some(Arc::new(net_route::FailClosedSocketProtector::new(reason)));
                }
                let idx = protector.interface_index();
                *self.pending_uplink.lock().expect("pending_uplink") =
                    Some(Ok((uplink.interface, idx, Arc::clone(&protector))));
                Some(protector)
            }
            Err(err) => {
                let reason = format!("无法绑定物理上行网卡以保护 TUN 流量：{err}");
                *self.pending_uplink.lock().expect("pending_uplink") = Some(Err(reason.clone()));
                Some(Arc::new(net_route::FailClosedSocketProtector::new(reason)))
            }
        }
    }

    fn on_after_connect(
        &self,
        session: &mut ClientSession,
        mode: ClientIngressMode,
        mixed_listen: Option<SocketAddr>,
    ) -> Result<()> {
        match mode {
            ClientIngressMode::SystemProxy => {
                *self.pending_uplink.lock().expect("pending_uplink") = None;
                *self.active_uplink.lock().expect("active_uplink") = None;
                if self.sandbox_host {
                    return Ok(());
                }
                if let Some(listen) = mixed_listen {
                    self.proxy_mgr.enable_for(listen)?;
                    xp_client::client_log::info(format!(
                        "connected mode=system_proxy listen={listen}"
                    ));
                }
            }
            ClientIngressMode::Tun => {
                if self.sandbox_host {
                    if self.no_host_network {
                        anyhow::bail!("TUN mode is disabled under --no-host-network");
                    }
                    return Ok(());
                }
                let uplink = match self.pending_uplink.lock().expect("pending_uplink").take() {
                    Some(Ok(uplink)) => uplink,
                    Some(Err(reason)) => anyhow::bail!("{reason}"),
                    None => anyhow::bail!("无法绑定物理上行网卡：缺少上行保护器"),
                };
                let mtu = u16::try_from(session.config().tun.mtu).unwrap_or(1420);
                let bypass_ips = collect_bypass_ips(session);
                let uplink_iface = uplink.0.clone();
                let (helper, utun_fd) = match helper_install::ensure_helper_and_open(
                    &self.helper_socket,
                    mtu,
                    bypass_ips,
                    true,
                ) {
                    Ok(pair) => pair,
                    Err(err) => {
                        xp_client::client_log::warn(format!("TUN helper open failed: {err:#}"));
                        return Err(err);
                    }
                };
                let utun_name = helper.utun_name().to_owned();
                let utun_io = UtunPacketIo::new(utun_fd, usize::from(mtu))?;
                session.attach_packet_io(utun_io)?;
                // Keep 127.0.0.1:7890 listening (without enabling system proxy) so existing
                // proxy-aware clients and mid-switch pools do not hit ECONNREFUSED in TUN mode.
                if let Ok(listener) = std::net::TcpListener::bind(session.mixed_listen()) {
                    let _ = session.attach_local_proxy(listener);
                }
                xp_client::client_log::info(format!(
                    "connected mode=tun utun={utun_name} uplink={uplink_iface} mtu={mtu}"
                ));
                *self.active_helper.lock().expect("helper") = Some(helper);
                *self.active_uplink.lock().expect("active_uplink") = Some(uplink);
            }
        }
        Ok(())
    }

    fn on_before_disconnect(&self) -> Result<()> {
        *self.pending_uplink.lock().expect("pending_uplink") = None;
        *self.active_uplink.lock().expect("active_uplink") = None;
        if let Some(helper) = self.active_helper.lock().expect("helper").take() {
            xp_client::client_log::info(format!("disconnecting utun={}", helper.utun_name()));
            let _ = helper.close();
        } else {
            xp_client::client_log::info("disconnecting proxy session");
        }
        if self.sandbox_host {
            return Ok(());
        }
        self.proxy_mgr.disable_and_restore()
    }

    fn on_recover_host_state(&self) -> Result<()> {
        if self.sandbox_host {
            return Ok(());
        }
        self.proxy_mgr.recover_stale_snapshot()
    }

    fn on_set_dock_hidden(&self, hidden: bool) -> Result<()> {
        if !self.sandbox_host {
            dock::set_dock_icon_hidden(hidden);
        }
        Ok(())
    }

    fn on_set_launch_at_login(&self, enabled: bool) -> Result<()> {
        if !self.skip_launch_agent {
            let exe = std::env::current_exe()?;
            MacosLaunchAgent::default_for_user().set_enabled(enabled, &exe)?;
        }
        Ok(())
    }

    fn on_copy_text(&self, text: &str) -> Result<()> {
        let mut child = std::process::Command::new("/usr/bin/pbcopy")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin.write_all(text.as_bytes())?;
        }
        let _ = child.wait();
        Ok(())
    }

    fn on_present_window(&self) {
        dock::activate_foreground_app();
    }

    fn on_quit_requested(&self) {
        cleanup_before_exit(
            &self.rt,
            &self.session,
            &self.proxy_mgr,
            &self.active_helper,
            self.sandbox_host,
            &self.cleanup_done,
        );
        let _ = slint::quit_event_loop();
    }
}

fn collect_bypass_ips(session: &ClientSession) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for ep in &session.config().endpoints {
        if let Ok((host, _)) = xp_client::config::split_host_port(&ep.server.address)
            && let Ok(ip) = host.parse::<IpAddr>()
            && !out.contains(&ip)
        {
            out.push(ip);
        }
    }
    out
}

fn default_config_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Library/Application Support/xp-client/config.json")
}

fn helper_socket_path() -> PathBuf {
    std::env::var_os("XP_TUN_HELPER_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_HELPER_SOCKET))
}

async fn cleanup_before_exit_async(
    session: &Arc<AsyncMutex<ClientSession>>,
    proxy_mgr: &MacosSystemProxyManager,
    active_helper: &Mutex<Option<TunHelperClient>>,
    sandbox_host: bool,
    cleanup_done: &Mutex<bool>,
) {
    let should_run = {
        let mut done = cleanup_done.lock().expect("cleanup");
        if *done {
            false
        } else {
            *done = true;
            true
        }
    };
    if !should_run {
        return;
    }
    let helper = active_helper.lock().expect("helper").take();
    if let Some(helper) = helper {
        let _ = helper.close();
    }
    if !sandbox_host {
        let _ = proxy_mgr.disable_and_restore();
    }
    session.lock().await.disconnect().await;
}

fn cleanup_before_exit(
    rt: &tokio::runtime::Handle,
    session: &Arc<AsyncMutex<ClientSession>>,
    proxy_mgr: &MacosSystemProxyManager,
    active_helper: &Mutex<Option<TunHelperClient>>,
    sandbox_host: bool,
    cleanup_done: &Mutex<bool>,
) {
    rt.block_on(cleanup_before_exit_async(
        session,
        proxy_mgr,
        active_helper,
        sandbox_host,
        cleanup_done,
    ));
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.install_tun_helper {
        use anyhow::Context;
        let sock = helper_socket_path();
        let helper_src = helper_install::find_bundled_helper()
            .context("未找到内置 xp-tun-helper，请先运行 build-app.sh")?;
        let uid = unsafe { libc::geteuid() };
        helper_install::install_helper_with_admin_prompt(
            &OsCommandRunner,
            &helper_src,
            &sock,
            uid,
        )?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let (active, utun_name) = loop {
            match TunHelperClient::status(&sock) {
                Ok(status) => break status,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
                Err(err) => return Err(err),
            }
        };
        let report = serde_json::json!({
            "installed": true,
            "socket": sock.display().to_string(),
            "active": active,
            "utun_name": utun_name,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if args.tun_helper_status {
        let sock = helper_socket_path();
        let (active, utun_name) = TunHelperClient::status(&sock)?;
        let report = serde_json::json!({
            "socket": sock.display().to_string(),
            "active": active,
            "utun_name": utun_name,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let demo_mode = args.demo_fixture.is_some();
    let sandbox_host = demo_mode || args.no_host_network;
    let is_custom_config = args.config.is_some();
    let skip_launch_agent = sandbox_host || is_custom_config;
    let (config_path, session, startup_warning) = if let Some(demo_dir) = &args.demo_fixture {
        let (path, session) = rt.block_on(demo_fixture::seed_demo_session(demo_dir))?;
        (path, session, None)
    } else {
        let path = args.config.unwrap_or_else(default_config_path);
        let (session, warning) = load_or_recover_session(path.clone(), ResourceProfile::Soft)?;
        (path, session, warning)
    };

    if args.check_bundle {
        let report = serde_json::json!({
            "version": xp_client::version(),
            "profile": session.profile().name(),
            "config_path": config_path.display().to_string(),
            "demo_mode": demo_mode,
            "no_host_network": args.no_host_network,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let log_path = if !sandbox_host && !is_custom_config {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("Library/Logs/xp-client/xp-client.log")
    } else {
        config_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("xp-client.log")
    };
    let _ = xp_client::client_log::init_log_file(
        log_path,
        xp_client::client_log::DEFAULT_MAX_LOG_BYTES,
    );
    xp_client::client_log::info(format!(
        "startup version={} profile={} mode={:?} sandbox={} config={}",
        xp_client::version(),
        session.profile().name(),
        session.ingress_config().mode,
        sandbox_host,
        config_path.display()
    ));
    if let Some(warning) = &startup_warning {
        xp_client::client_log::warn(format!("startup warning: {warning}"));
    }

    let initial_prefs = session.ingress_config();
    if !sandbox_host {
        dock::set_dock_icon_hidden(initial_prefs.hide_dock_icon);
    }
    if !skip_launch_agent && let Ok(exe) = std::env::current_exe() {
        let _ =
            MacosLaunchAgent::default_for_user().set_enabled(initial_prefs.launch_at_login, &exe);
    }

    let snapshot_path = config_path.with_file_name("proxy-snapshot.json");
    let proxy_mgr = Arc::new(MacosSystemProxyManager::new(
        snapshot_path,
        Arc::new(OsCommandRunner),
    ));
    let has_stale = !sandbox_host && proxy_mgr.has_stale_snapshot();

    let session = Arc::new(AsyncMutex::new(session));
    let cleanup_done = Arc::new(Mutex::new(false));
    let active_uplink: Arc<Mutex<Option<ActiveUplink>>> = Arc::new(Mutex::new(None));
    let hooks = Arc::new(MacosHostHooks {
        proxy_mgr: Arc::clone(&proxy_mgr),
        helper_socket: helper_socket_path(),
        active_helper: Mutex::new(None),
        pending_uplink: Mutex::new(None),
        active_uplink: Arc::clone(&active_uplink),
        sandbox_host,
        no_host_network: args.no_host_network,
        skip_launch_agent,
        rt: rt.handle().clone(),
        session: Arc::clone(&session),
        cleanup_done: Arc::clone(&cleanup_done),
    });

    dock::disable_window_state_restoration();
    let win = MainWindow::new()?;
    let tray = AppTray::new()?;
    let mut controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        Some(hooks.clone()),
        UiOptions {
            show_recovery_banner: has_stale,
            close_to_tray: initial_prefs.close_to_tray,
            hide_dock_icon: initial_prefs.hide_dock_icon,
            launch_at_login: initial_prefs.launch_at_login,
            ..UiOptions::default()
        },
    );
    controller.attach_tray(&tray);
    controller.refresh_now();
    if let Some(warning) = startup_warning {
        win.set_toast_text(warning.into());
    }
    let _timer = controller.spawn_periodic_refresh();

    if !sandbox_host {
        spawn_uplink_watcher(rt.handle().clone(), Arc::clone(&session), active_uplink);
    }

    let close_flag = controller.filters();
    win.window().on_close_requested(move || {
        if close_flag.lock().expect("filters").close_to_tray {
            CloseRequestResponse::HideWindow
        } else {
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        }
    });

    // Cleanly restore host proxy / helper state on SIGINT and SIGTERM.
    {
        let rt_handle = rt.handle().clone();
        let s = Arc::clone(&session);
        let p = Arc::clone(&proxy_mgr);
        let h = Arc::clone(&hooks);
        let c = Arc::clone(&cleanup_done);
        rt_handle.spawn(async move {
            #[cfg(unix)]
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            #[cfg(unix)]
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(sig) = sigterm.as_mut() {
                        let _ = sig.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            cleanup_before_exit_async(&s, &p, &h.active_helper, sandbox_host, &c).await;
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        });
    }

    win.show()?;
    let reopen_win = win.as_weak();
    dock::install_reopen_handler(Arc::new(move || {
        let w = reopen_win.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = w.upgrade() {
                win.window().set_minimized(false);
                let _ = win.show();
            }
            dock::activate_foreground_app();
        });
    }));
    if args.connect_on_start {
        let connect_win = win.as_weak();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = connect_win.upgrade() {
                win.invoke_toggle_connection();
            }
        });
    }
    let result = slint::run_event_loop_until_quit();
    cleanup_before_exit(
        rt.handle(),
        &session,
        &proxy_mgr,
        &hooks.active_helper,
        sandbox_host,
        &cleanup_done,
    );
    result?;
    Ok(())
}

fn spawn_uplink_watcher(
    rt: tokio::runtime::Handle,
    session: Arc<AsyncMutex<ClientSession>>,
    active_uplink: Arc<Mutex<Option<ActiveUplink>>>,
) {
    rt.spawn(async move {
        let runner = OsCommandRunner;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
        interval.tick().await;
        loop {
            interval.tick().await;
            let current = active_uplink.lock().expect("active_uplink").clone();
            let Some((iface, prev_idx, protector)) = current else {
                continue;
            };
            let Ok(uplink) = net_route::detect_physical_uplink(&runner) else {
                continue;
            };
            let Some(new_idx) = net_route::system_if_nametoindex(&uplink.interface) else {
                continue;
            };
            if uplink.interface == iface && new_idx.get() == prev_idx {
                continue;
            }
            protector.set_interface_index(new_idx.get());
            xp_client::client_log::info(format!(
                "uplink changed: {iface} ({prev_idx}) -> {} ({})",
                uplink.interface,
                new_idx.get()
            ));
            {
                let mut guard = active_uplink.lock().expect("active_uplink");
                if let Some(entry) = guard.as_mut() {
                    entry.0 = uplink.interface;
                    entry.1 = new_idx.get();
                }
            }
            let prot_dyn: Arc<dyn SocketProtector> = protector;
            let _ = session
                .lock()
                .await
                .notify_network_changed(Some(prot_dyn))
                .await;
        }
    });
}
