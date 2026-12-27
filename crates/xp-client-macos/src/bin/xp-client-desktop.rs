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
use xp_client_macos::system_proxy::{MacosSystemProxyManager, OsCommandRunner};
use xp_client_macos::tun_helper::{DEFAULT_HELPER_SOCKET, TunHelperClient};
use xp_client_macos::{demo_fixture, dock, net_route};
use xp_client_ui::{AppTray, MainWindow, PlatformHooks, UiController, UiOptions};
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
    /// Print bundle verification metadata as JSON and exit without opening a window.
    #[arg(long)]
    check_bundle: bool,
}

struct MacosHostHooks {
    proxy_mgr: Arc<MacosSystemProxyManager>,
    helper_socket: PathBuf,
    active_helper: Mutex<Option<TunHelperClient>>,
    demo_mode: bool,
    rt: tokio::runtime::Handle,
    session: Arc<AsyncMutex<ClientSession>>,
    cleanup_done: Arc<Mutex<bool>>,
}

impl PlatformHooks for MacosHostHooks {
    fn protector_for(&self, mode: ClientIngressMode) -> Option<Arc<dyn SocketProtector>> {
        if self.demo_mode || mode != ClientIngressMode::Tun {
            return None;
        }
        let runner = OsCommandRunner;
        net_route::build_uplink_protector(&runner, net_route::system_if_nametoindex)
            .ok()
            .map(|(_uplink, protector)| protector)
    }

    fn on_after_connect(
        &self,
        session: &mut ClientSession,
        mode: ClientIngressMode,
        mixed_listen: Option<SocketAddr>,
    ) -> Result<()> {
        if self.demo_mode {
            return Ok(());
        }
        match mode {
            ClientIngressMode::SystemProxy => {
                if let Some(listen) = mixed_listen {
                    self.proxy_mgr.enable_for(listen)?;
                }
            }
            ClientIngressMode::Tun => {
                let mtu = u16::try_from(session.config().tun.mtu).unwrap_or(1420);
                let bypass_ips = collect_bypass_ips(session);
                let (helper, utun_fd) =
                    TunHelperClient::open(&self.helper_socket, mtu, bypass_ips)?;
                let utun_io = UtunPacketIo::new(utun_fd, usize::from(mtu))?;
                session.attach_packet_io(utun_io)?;
                *self.active_helper.lock().expect("helper") = Some(helper);
            }
        }
        Ok(())
    }

    fn on_before_disconnect(&self) -> Result<()> {
        if let Some(helper) = self.active_helper.lock().expect("helper").take() {
            let _ = helper.close();
        }
        if self.demo_mode {
            return Ok(());
        }
        self.proxy_mgr.disable_and_restore()
    }

    fn on_recover_host_state(&self) -> Result<()> {
        if self.demo_mode {
            return Ok(());
        }
        self.proxy_mgr.recover_stale_snapshot()
    }

    fn on_set_dock_hidden(&self, hidden: bool) -> Result<()> {
        if !self.demo_mode {
            dock::set_dock_icon_hidden(hidden);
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

    fn on_quit_requested(&self) {
        cleanup_before_exit(
            &self.rt,
            &self.session,
            &self.proxy_mgr,
            &self.active_helper,
            self.demo_mode,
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

fn cleanup_before_exit(
    rt: &tokio::runtime::Handle,
    session: &Arc<AsyncMutex<ClientSession>>,
    proxy_mgr: &MacosSystemProxyManager,
    active_helper: &Mutex<Option<TunHelperClient>>,
    demo_mode: bool,
    cleanup_done: &Mutex<bool>,
) {
    let mut done = cleanup_done.lock().expect("cleanup");
    if *done {
        return;
    }
    *done = true;
    drop(done);
    if let Some(helper) = active_helper.lock().expect("helper").take() {
        let _ = helper.close();
    }
    if !demo_mode {
        let _ = proxy_mgr.disable_and_restore();
    }
    rt.block_on(async {
        session.lock().await.disconnect().await;
    });
}

fn main() -> Result<()> {
    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let demo_mode = args.demo_fixture.is_some();
    let (config_path, session) = if let Some(demo_dir) = &args.demo_fixture {
        rt.block_on(demo_fixture::seed_demo_session(demo_dir))?
    } else {
        let path = args.config.unwrap_or_else(default_config_path);
        let session = ClientSession::load_or_init(path.clone(), ResourceProfile::Soft)?;
        (path, session)
    };

    if args.check_bundle {
        let report = serde_json::json!({
            "version": xp_client::version(),
            "profile": session.profile().name(),
            "config_path": config_path.display().to_string(),
            "demo_mode": demo_mode,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let snapshot_path = config_path.with_file_name("proxy-snapshot.json");
    let proxy_mgr = Arc::new(MacosSystemProxyManager::new(
        snapshot_path,
        Arc::new(OsCommandRunner),
    ));
    let has_stale = !demo_mode && proxy_mgr.has_stale_snapshot();

    let session = Arc::new(AsyncMutex::new(session));
    let cleanup_done = Arc::new(Mutex::new(false));
    let hooks = Arc::new(MacosHostHooks {
        proxy_mgr: Arc::clone(&proxy_mgr),
        helper_socket: helper_socket_path(),
        active_helper: Mutex::new(None),
        demo_mode,
        rt: rt.handle().clone(),
        session: Arc::clone(&session),
        cleanup_done: Arc::clone(&cleanup_done),
    });

    let win = MainWindow::new()?;
    let tray = AppTray::new()?;
    let mut controller = UiController::new(
        &win,
        Arc::clone(&session),
        rt.handle().clone(),
        Some(hooks.clone()),
        UiOptions {
            show_recovery_banner: has_stale,
            close_to_tray: true,
            ..UiOptions::default()
        },
    );
    controller.attach_tray(&tray);
    controller.refresh_now();
    let _timer = controller.spawn_periodic_refresh();

    let close_flag = controller.filters();
    win.window().on_close_requested(move || {
        if close_flag.lock().expect("filters").close_to_tray {
            CloseRequestResponse::HideWindow
        } else {
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        }
    });

    // Cleanly restore host proxy / helper state on SIGINT.
    {
        let rt_handle = rt.handle().clone();
        let s = Arc::clone(&session);
        let p = Arc::clone(&proxy_mgr);
        let h = Arc::clone(&hooks);
        let c = Arc::clone(&cleanup_done);
        rt_handle.spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            cleanup_before_exit(
                &tokio::runtime::Handle::current(),
                &s,
                &p,
                &h.active_helper,
                demo_mode,
                &c,
            );
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        });
    }

    win.show()?;
    let result = slint::run_event_loop_until_quit();
    cleanup_before_exit(
        rt.handle(),
        &session,
        &proxy_mgr,
        &hooks.active_helper,
        demo_mode,
        &cleanup_done,
    );
    result?;
    Ok(())
}
