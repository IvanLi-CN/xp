//! `--role daemon`: supervises the core and serves the management API.

use crate::config::{ClientConfig, DEFAULT_SUBSCRIPTION_REFRESH_SECS, Endpoint, ensure_client_key};
use crate::control::{self, GenerationState, StatusReply};
use crate::daemon_util::{
    apply_imported_report, create_tun, csp_nonce, fetch_options_for_config,
    imports_profile_network, prune_empty_groups, prune_invalid_group_selections, redact,
    reject_redacted, remap_endpoint_references, restart_required, routing_revision,
    selected_endpoint_survives, sync_routing_selection, transport_kind, usable_endpoints,
};
use crate::http::{REQUEST_TIMEOUT, Request, read_request, respond_html, respond_json, secret_eq};
use crate::policy_groups::ProxyGroup;
use crate::privilege;
use crate::profile::ResourceProfile;
use crate::refresh::{self, Refresher};
use crate::routing::{RoutingMode, RuleDiagnostic};
use crate::store;
use crate::subscription;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore};

pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub control_socket: PathBuf,
    pub listen: SocketAddr,
    pub profile: ResourceProfile,
}

#[derive(Debug, Clone)]
struct RoutingSummary {
    revision: u64,
    rules_count: usize,
    subscription_rules_count: usize,
    groups_count: usize,
    diagnostics: Vec<RuleDiagnostic>,
}

struct RoutingCache {
    key: u64,
    summary: RoutingSummary,
}

pub(crate) struct DaemonState {
    pub(crate) install_path: PathBuf,
    pub(crate) config_path: PathBuf,
    pub(crate) profile: ResourceProfile,
    pub(crate) control_socket: PathBuf,
    token: String,
    core: Mutex<Option<Child>>,
    pub(crate) stopping: AtomicBool,
    /// True while a core is supposed to be running. A document with no endpoint starts none
    /// on purpose, and the supervisor must not treat that as a crash.
    pub(crate) core_expected: AtomicBool,
    /// True for the whole upgrade transaction, so a scheduled pull cannot install a feed
    /// into a document a candidate was never verified against.
    pub(crate) upgrading: AtomicBool,
    pub(crate) upgrade: Mutex<()>,
    /// Held across load → mutate → prepare → save, so two admin requests cannot interleave
    /// their snapshot between the core's prepare and activate.
    pub(crate) config: Mutex<()>,
    /// Master TUN descriptor. The daemon creates the device while it still holds
    /// `CAP_NET_ADMIN` and hands a duplicate to each core, so a core-only upgrade leaves the
    /// interface up instead of making every route to it disappear and reappear.
    tun: std::sync::Mutex<Option<std::os::fd::OwnedFd>>,
    /// Master Virtual LAN `xpvN` descriptors, routes (`table 101`), and nftables rules.
    pub(crate) vlan_host: crate::daemon_vlan::DaemonVlanHost,
    /// Owns the subscription timer; `/api/status` reads what the last attempt reported.
    pub(crate) refresher: Refresher,
    permits: Semaphore,
    started: Instant,
    /// The document this process started with: the fields a restart owns are the ones that
    /// differ from it, not from the last save.
    boot_config: ClientConfig,
    /// Compiled routing counts and diagnostics, keyed by the routing document. `/api/status`
    /// polls every two seconds; recompiling the ordered rule list on each poll was wasted work.
    routing_cache: std::sync::Mutex<Option<RoutingCache>>,
    /// The core whose counters were last observed. Counters live in the core process, so a
    /// replacement starts them at zero; remembering the pid is what makes that reportable.
    core_seen: std::sync::Mutex<Option<u32>>,
}

/// Starts the daemon, its supervised core, and the HTTP listener.
pub async fn run(options: DaemonOptions) -> Result<()> {
    let boot_config = ClientConfig::load(&options.config_path)?;
    boot_config.validate_with(options.profile)?;
    let token = store::ensure_token(&options.config_path)?;
    let install_path = std::fs::canonicalize(std::env::current_exe()?)
        .context("resolve xp-client install path")?;
    let state = Arc::new(DaemonState {
        install_path,
        config_path: options.config_path.clone(),
        profile: options.profile,
        control_socket: options.control_socket.clone(),
        token,
        core: Mutex::new(None),
        stopping: AtomicBool::new(false),
        upgrade: Mutex::new(()),
        config: Mutex::new(()),
        refresher: Refresher::default(),
        permits: Semaphore::new(options.profile.http_connections()),
        started: Instant::now(),
        boot_config,
        routing_cache: std::sync::Mutex::new(None),
        core_seen: std::sync::Mutex::new(None),
        core_expected: AtomicBool::new(false),
        upgrading: AtomicBool::new(false),
        tun: std::sync::Mutex::new(None),
        vlan_host: crate::daemon_vlan::DaemonVlanHost::new(),
    });
    // An unfinished upgrade left a marker beside the install path. Only a complete backup
    // replaces the installed build, and only while that marker proves the transaction never
    // decided its outcome: a daemon that merely crashed after a good upgrade keeps its build.
    crate::upgrade::recover(&state.install_path)?;
    // The core runs unprivileged, so the privileged object is created here and handed over
    // as an inherited descriptor (ADR 0052).
    let tun = create_tun(&state.boot_config)?;
    *state.tun.lock().expect("tun") = Some(tun);
    // A document without a dialable endpoint is a state the cluster produces by withdrawing
    // a user's exits. Starting a core against it would exit immediately and take this daemon
    // — including the timer that restores the set — down with it.
    if state.boot_config.core_can_run_with(state.profile) {
        state.start_core().await?;
        let _ = state
            .vlan_host
            .sync_with_core(&state.boot_config, &state.control_socket)
            .await;
    } else {
        eprintln!("xp-client: no usable route in the document; waiting for a refresh");
    }
    state.spawn_core_monitor();
    crate::daemon_vlan::spawn_vlan_monitor(state.clone());
    refresh::spawn(state.clone());
    let listener = TcpListener::bind(options.listen)
        .await
        .with_context(|| format!("bind {}", options.listen))?;
    eprintln!("xp-client daemon listening on {}", options.listen);
    let serve = async {
        loop {
            let (stream, _) = listener.accept().await?;
            let state = state.clone();
            tokio::spawn(async move {
                let _ = handle(stream, state).await;
            });
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::select! {
            result = serve => result?,
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    serve.await?;
    // procd stops only this process; the core must be gone before a restart.
    state.vlan_host.teardown_all().await;
    state.stop_core().await?;
    Ok(())
}

impl DaemonState {
    fn routing_summary(&self, config: &ClientConfig) -> RoutingSummary {
        let key = routing_revision(config);
        let mut cache = self
            .routing_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.as_ref()
            && entry.key == key
        {
            return entry.summary.clone();
        }
        let compiled = config
            .compile_routing_with(self.profile.max_rules())
            .unwrap_or_default();
        let summary = RoutingSummary {
            revision: key,
            rules_count: compiled.local_count,
            subscription_rules_count: compiled.subscription_count,
            groups_count: compiled.groups.groups().len().saturating_sub(1),
            diagnostics: compiled.diagnostics,
        };
        *cache = Some(RoutingCache {
            key,
            summary: summary.clone(),
        });
        summary
    }

    /// Exits the daemon when the core dies on its own so procd restarts the pair.
    fn spawn_core_monitor(self: &Arc<Self>) {
        let state = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if state.stopping.load(Ordering::SeqCst) {
                    continue;
                }
                // An upgrade restarts the core on purpose and decides the outcome itself:
                // exiting here would kill the daemon before its rollback can run.
                let Ok(_upgrade) = state.upgrade.try_lock() else {
                    continue;
                };
                let mut guard = state.core.lock().await;
                let Some(child) = guard.as_mut() else {
                    if !state.core_expected.load(Ordering::SeqCst) {
                        // No core was started on purpose: the document has no endpoint and a
                        // refresh is what brings one back. Exiting would kill that timer.
                        continue;
                    }
                    // No child means no data path, and procd sees a healthy instance. Exit so
                    // it rebuilds the pair instead of leaving a running daemon with no core.
                    drop(guard);
                    eprintln!("xp-client: core is gone; exiting so procd rebuilds it");
                    std::process::exit(1);
                };
                match child.try_wait() {
                    Ok(Some(status)) => {
                        drop(guard);
                        eprintln!("xp-client: core exited unexpectedly ({status})");
                        std::process::exit(1);
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("xp-client: core status failed: {error}"),
                }
            }
        });
    }

    pub(crate) async fn start_core(&self) -> Result<u32> {
        let mut guard = self.core.lock().await;
        if let Some(child) = guard.as_mut()
            && child.try_wait()?.is_none()
        {
            return Ok(child.id().unwrap_or(0));
        }
        let exe = self.install_path.clone();
        let mut command = Command::new(exe);
        command
            .arg("--profile")
            .arg(self.profile.name())
            .arg("--role")
            .arg("core")
            .arg("--config")
            .arg(&self.config_path)
            .arg("--control-socket")
            .arg(&self.control_socket)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        // The core opens neither the TUN (needs `CAP_NET_ADMIN`) nor the document that holds
        // the endpoint credentials: both arrive as inherited descriptors (ADR 0052).
        let tun = {
            let guard = self.tun.lock().expect("tun");
            match guard.as_ref() {
                Some(fd) => Some(fd.try_clone().context("clone tun fd")?),
                None => None,
            }
        };
        if let Some(fd) = tun.as_ref() {
            privilege::inherit(fd.as_raw_fd()).context("inherit tun fd")?;
            command.env(privilege::TUN_FD_ENV, fd.as_raw_fd().to_string());
        }
        let config_file = std::fs::File::open(&self.config_path)
            .with_context(|| format!("open {}", self.config_path.display()))?;
        privilege::inherit(config_file.as_raw_fd()).context("inherit config fd")?;
        command.env(
            privilege::CONFIG_FD_ENV,
            config_file.as_raw_fd().to_string(),
        );
        // SO_BINDTODEVICE is gated by CAP_NET_RAW, so the core keeps exactly that one
        // capability, and only when the document it is about to read asks for the binding.
        let wants_bind = ClientConfig::load(&self.config_path)
            .map(|config| config.wan_iface.is_some())
            .unwrap_or_else(|_| self.boot_config.wan_iface.is_some());
        if let Some((uid, gid)) = privilege::core_account() {
            // SAFETY: the closure runs in the forked child before `exec` and issues only
            // syscalls. A failure surfaces as a spawn error instead of an exec that keeps
            // root's ids.
            unsafe {
                command.pre_exec(move || privilege::drop_to(uid, gid, wants_bind));
            }
        } else {
            eprintln!(
                "xp-client: {} is absent; the core keeps root",
                privilege::CORE_USER
            );
        }
        // Both flags describe intent, not outcome. A spawn that fails still leaves a daemon
        // that owes its users a core, so the supervisor has to see that and exit for procd;
        // clearing them only on success latched `stopping` at `true` and turned a failed
        // restart into a daemon that looks healthy with no data path at all.
        self.stopping.store(false, Ordering::SeqCst);
        self.core_expected.store(true, Ordering::SeqCst);
        let child = command.spawn().context("spawn core")?;
        // The child owns its copies now; the daemon keeps the master TUN for the next core.
        drop(tun);
        drop(config_file);
        let pid = child.id().unwrap_or(0);
        *guard = Some(child);
        // A fresh core binds only after resolving and building; Prepare must not see ENOENT.
        if let Some(child) = guard.as_mut() {
            control::wait_ready(&self.control_socket, child)
                .await
                .context("core control socket")?;
        }
        drop(guard);
        self.vlan_host
            .reattach_all_to_core(&self.control_socket)
            .await?;
        Ok(pid)
    }

    /// Whether a live core is answering for this daemon right now.
    pub(crate) async fn core_running(&self) -> bool {
        let mut guard = self.core.lock().await;
        guard
            .as_mut()
            .map(|child| child.try_wait().ok().flatten().is_none())
            .unwrap_or(false)
    }

    /// The headers every pull carries: a stable device label and the running build.
    ///
    /// The label is not a credential. It exists so the cluster can tell two routers of one
    /// user apart, and it is created once, beside the config, on first use.
    pub(crate) fn pull_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("x-xp-client-device".to_string(), self.device_id()),
            (
                "x-xp-client-version".to_string(),
                crate::version().to_string(),
            ),
        ];
        crate::daemon_vlan::append_vlan_pull_headers(&self.config_path, &mut headers);
        headers
    }

    fn device_id(&self) -> String {
        let path = self.config_path.with_file_name("device-id");
        if let Ok(text) = std::fs::read_to_string(&path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let id = crate::refresh::new_device_id(&path);
        let _ = std::fs::write(&path, &id);
        id
    }

    pub(crate) async fn stop_core(&self) -> Result<()> {
        self.stopping.store(true, Ordering::SeqCst);
        // A core that answers the socket and then wedges must not block shutdown or an upgrade.
        let _ =
            tokio::time::timeout(Duration::from_secs(5), control::stop(&self.control_socket)).await;
        let mut guard = self.core.lock().await;
        if let Some(child) = guard.as_mut() {
            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            }
        }
        *guard = None;
        self.core_expected.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) async fn wait_active(&self) -> Result<StatusReply> {
        let mut last = String::new();
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            match tokio::time::timeout(
                Duration::from_secs(1),
                control::status(&self.control_socket),
            )
            .await
            {
                // `ok` alone is not activation: a core that reports no active generation
                // would make an upgrade announce a build that never ran.
                Ok(Ok(reply)) if reply.ok && reply.state == GenerationState::Active => {
                    return Ok(reply);
                }
                Ok(Ok(reply)) if reply.ok => last = format!("state {:?}", reply.state),
                Ok(Ok(reply)) => last = reply.error.unwrap_or_default(),
                Ok(Err(error)) => last = error.to_string(),
                Err(_) => last = "status timed out".to_owned(),
            }
        }
        anyhow::bail!("core did not become active: {last}")
    }

    /// Pushes a new endpoint pool through Prepare/Activate without restarting the core.
    async fn apply_config(&self, config: &ClientConfig) -> Result<()> {
        config.validate_with(self.profile)?;
        // An emptied projection stops the core; endpoints coming back must start it again.
        // A document with no dialable endpoint starts none: that core exits on the spot, and
        // the supervisor answers a core that left by exiting too — taking the daemon and the
        // timer that restores the set with it, which `run` refuses to do for the same reason.
        if !config.core_can_run_with(self.profile) {
            self.vlan_host.teardown_all().await;
            self.stop_core().await?;
            return Ok(());
        }
        self.start_core().await?;
        let snapshot = serde_json::to_value(config)?;
        let prepared = control::request(
            &self.control_socket,
            control::Operation::Prepare { snapshot },
        )
        .await
        .context("prepare core")?;
        anyhow::ensure!(
            prepared.ok,
            "prepare rejected: {}",
            prepared.error.unwrap_or_default()
        );
        let activated = control::request(
            &self.control_socket,
            control::Operation::Activate {
                // The core reports the snapshot it staged. Recomputing it here would
                // disagree whenever another request prepared in between.
                generation: prepared.generation,
            },
        )
        .await
        .context("activate core")?;
        anyhow::ensure!(
            activated.ok,
            "activate rejected: {}",
            activated.error.unwrap_or_default()
        );
        self.vlan_host
            .sync_with_core(config, &self.control_socket)
            .await?;
        Ok(())
    }

    pub(crate) async fn core_status(&self) -> Option<StatusReply> {
        control::status(&self.control_socket).await.ok()
    }

    /// Dates the counters the core is reporting and flags a replacement, so an upgrade that
    /// zeroes them is reported instead of showing up as a silent reset.
    fn observe_counters(&self, core: Option<&StatusReply>) -> Value {
        let Some(core) = core else { return Value::Null };
        let Some(metrics) = core.metrics.as_ref() else {
            return Value::Null;
        };
        let pid = core.pid;
        let since = refresh::stamp_before(metrics.uptime_seconds);
        let mut seen = self.core_seen.lock().expect("core seen");
        let reset_at = match *seen {
            Some(previous) if previous == pid => None,
            Some(_) => Some(since.clone()),
            None => None,
        };
        *seen = Some(pid);
        json!({ "since": since, "reset_at": reset_at })
    }
}

async fn handle(mut stream: TcpStream, state: Arc<DaemonState>) -> std::io::Result<()> {
    let Ok(_permit) = state.permits.try_acquire() else {
        let _ = respond_json(
            &mut stream,
            "503 Service Unavailable",
            &json!({"ok": false, "error": "too many connections"}),
        )
        .await;
        return Ok(());
    };
    let request = match tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(Some(request))) => request,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(error)) => {
            let _ = respond_json(
                &mut stream,
                "400 Bad Request",
                &json!({"ok": false, "error": error.to_string()}),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            let _ = respond_json(
                &mut stream,
                "408 Request Timeout",
                &json!({"ok": false, "error": "request timed out"}),
            )
            .await;
            return Ok(());
        }
    };
    if request.path == "/" && request.method == "GET" {
        // The page renders subscription-controlled strings. Escaping below is the primary
        // defence; the per-response nonce means an injected inline handler cannot run even
        // if a rendering path ever misses an escape.
        let nonce = csp_nonce();
        let page = UI.replace("__CSP_NONCE__", &nonce);
        let policy = format!(
            "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; \
             connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'"
        );
        return respond_html(&mut stream, page.as_bytes(), &policy).await;
    }
    if request.path == "/api/login" && request.method == "POST" {
        #[derive(Deserialize)]
        struct Login {
            token: String,
        }
        let ok = request
            .json::<Login>()
            .map(|login| secret_eq(login.token.as_bytes(), state.token.as_bytes()))
            .unwrap_or(false);
        return respond_json(&mut stream, "200 OK", &json!({"ok": ok})).await;
    }
    if request.path.starts_with("/api/") && !authorized(&request, &state.token) {
        return respond_json(
            &mut stream,
            "401 Unauthorized",
            &json!({"ok": false, "error": "unauthorized"}),
        )
        .await;
    }
    let result = route(&request, &state).await;
    match result {
        Ok(body) => respond_json(&mut stream, "200 OK", &body).await,
        Err(error) => {
            // A path or method this router does not serve is not a malformed request.
            let (status, body) = match error.downcast_ref::<NotFound>() {
                Some(_) => ("404 Not Found", json!({"ok": false, "error": "not found"})),
                None => (
                    "400 Bad Request",
                    json!({"ok": false, "error": format!("{error:#}")}),
                ),
            };
            respond_json(&mut stream, status, &body).await
        }
    }
}

fn authorized(request: &Request, token: &str) -> bool {
    request
        .header("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|value| secret_eq(value.as_bytes(), token.as_bytes()))
        .unwrap_or(false)
}

async fn route(request: &Request, state: &DaemonState) -> Result<Value> {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/status") => {
            let core = state.core_status().await;
            let refresh = state.refresher.snapshot(&state.config_path).await;
            let config = ClientConfig::load_unvalidated(&state.config_path)?;
            let selected = config.effective_selected_id();
            let routing = state.routing_summary(&config);
            Ok(json!({
                "ok": true,
                "version": crate::version(),
                "profile": state.profile,
                "uptime_seconds": state.started.elapsed().as_secs(),
                "core": core,
                // A core restarted under this daemon zeroes its counters; `reset_at` is the
                // moment they began again, and is absent on the first core this daemon saw.
                "counters": state.observe_counters(core.as_ref()),
                "routing": {
                    "mode": config.routing.mode,
                    "revision": routing.revision,
                    "rules_count": routing.rules_count,
                    "subscription_rules_count": routing.subscription_rules_count,
                    "groups_count": routing.groups_count,
                    "diagnostics": routing.diagnostics,
                },
                "config": {
                    "path": state.config_path,
                    "selected": selected,
                    "endpoints": config.endpoints.iter().map(|endpoint| json!({
                        "id": endpoint.id,
                        "name": endpoint.name,
                        "address": endpoint.server.address,
                        "kind": transport_kind(&endpoint.server.transport),
                    })).collect::<Vec<_>>(),
                    "subscription": config.subscription.as_ref().map(|feed| json!({
                        "url": feed.url,
                        "updated_at": feed.updated_at,
                        "interval_secs": config
                            .effective_interval_secs()
                            .unwrap_or(DEFAULT_SUBSCRIPTION_REFRESH_SECS),
                        "generation": config
                            .projection
                            .as_ref()
                            .map(|projection| projection.generation.clone()),
                        "last_attempt_at": refresh.last_attempt_at,
                        "last_error": refresh.last_error,
                        "next_due_at": refresh.next_due_at,
                    })),
                },
            }))
        }
        ("GET", "/api/routing") => {
            let config = ClientConfig::load_unvalidated(&state.config_path)?;
            let summary = state.routing_summary(&config);
            Ok(json!({
                "ok": true,
                "mode": config.routing.mode,
                "revision": summary.revision,
                "rules": config.routing.rules,
                "proxy_groups": config.routing.proxy_groups,
                "group_selections": config.routing.group_selections,
                "global_proxy": config.endpoints.is_empty()
                    && (config.server.is_some() || config.routing.proxy_groups.is_empty()),
                "rules_count": summary.rules_count,
                "subscription_rules_count": summary.subscription_rules_count,
                "groups_count": summary.groups_count,
                "diagnostics": summary.diagnostics,
            }))
        }
        ("PUT", "/api/routing") => {
            #[derive(Deserialize)]
            struct Update {
                mode: Option<RoutingMode>,
                #[serde(default)]
                selected: Option<String>,
                #[serde(default)]
                rules: Option<Vec<String>>,
                #[serde(default)]
                proxy_groups: Option<Vec<ProxyGroup>>,
                #[serde(default)]
                group_selections: Option<BTreeMap<String, String>>,
            }
            let update: Update = request.json()?;
            let _write = state.config.lock().await;
            let mut config = ClientConfig::load(&state.config_path)?;
            let previous = config.clone();
            let global_selection = update
                .group_selections
                .as_ref()
                .and_then(|selections| selections.get("GLOBAL").cloned());
            if let Some(mode) = update.mode {
                config.routing.mode = mode;
            }
            if let Some(rules) = update.rules {
                config.routing.rules = rules;
            }
            if let Some(groups) = update.proxy_groups {
                config.routing.proxy_groups = groups;
            }
            if let Some(selections) = update.group_selections {
                config.routing.group_selections.extend(selections);
            }
            sync_routing_selection(&mut config, update.selected, global_selection)?;
            config.validate_with(state.profile)?;
            // Persist before touching the running core: a failed write must not leave the
            // process on a policy that the next restart silently discards.
            store::save(&state.config_path, &config)?;
            let was_running = state.core_running().await;
            if (was_running || config.core_can_run_with(state.profile))
                && let Err(error) = state.apply_config(&config).await
            {
                let _ = store::save(&state.config_path, &previous);
                if !was_running {
                    let _ = state.stop_core().await;
                }
                return Err(error);
            }
            let summary = state.routing_summary(&config);
            Ok(json!({
                "ok": true,
                "mode": config.routing.mode,
                "revision": summary.revision,
                "rules_count": summary.rules_count,
                "subscription_rules_count": summary.subscription_rules_count,
                "groups_count": summary.groups_count,
                "diagnostics": summary.diagnostics,
                "applied": true,
            }))
        }
        ("GET", "/api/config") => {
            let config = ClientConfig::load(&state.config_path)?;
            let mut value = serde_json::to_value(&config)?;
            redact(&mut value);
            Ok(json!({"ok": true, "config": value}))
        }
        ("PUT", "/api/config") => {
            let _write = state.config.lock().await;
            let value: Value = request.json()?;
            reject_redacted(&value)?;
            let config: ClientConfig =
                serde_json::from_value(value).context("invalid config document")?;
            config.validate_with(state.profile)?;
            let restart_required = restart_required(&state.boot_config, &config);
            // Persist before applying. An operator must be able to repair a document the core
            // refuses to start with, and the next start reads this file; the request reports
            // whether the running core took it instead of failing the save.
            store::save(&state.config_path, &config)?;
            // A rewritten document can name a new feed or cycle; the timer must not sleep out
            // a deadline computed from the old one.
            state.refresher.replan().await;
            match state.apply_config(&config).await {
                Ok(()) => Ok(json!({
                    "ok": true,
                    "applied": true,
                    "restart_required": restart_required,
                })),
                Err(error) => Ok(json!({
                    "ok": true,
                    "applied": false,
                    "restart_required": restart_required,
                    "error": format!("{error:#}"),
                })),
            }
        }
        ("POST", "/api/import") => {
            #[derive(Deserialize)]
            struct Import {
                kind: String,
                text: String,
            }
            let import: Import = request.json()?;
            let (client_key, fetch_options, import_net) = {
                let _write = state.config.lock().await;
                let mut config = ClientConfig::load(&state.config_path)?;
                let had_key = config
                    .reality_private_key
                    .as_deref()
                    .is_some_and(|k| k.len() >= 32);
                let key = ensure_client_key(&mut config)?;
                if !had_key {
                    store::save(&state.config_path, &config)?;
                }
                let import_net = imports_profile_network(&config);
                (key, fetch_options_for_config(&config), import_net)
            };
            let report = match import.kind.as_str() {
                "mihomo" => {
                    subscription::import_mihomo_resolved_with_options(
                        &import.text,
                        &client_key,
                        &state.pull_headers(),
                        &fetch_options,
                        import_net,
                    )
                    .await?
                }
                "uri" => {
                    subscription::import_text_resolved_with_options(
                        &import.text,
                        &client_key,
                        &state.pull_headers(),
                        &fetch_options,
                        import_net,
                    )
                    .await?
                }
                other => anyhow::bail!("unknown import kind {other}"),
            };
            let _write = state.config.lock().await;
            let mut config = ClientConfig::load(&state.config_path)?;
            let authoritative = report.policy.is_some();
            if !selected_endpoint_survives(&config, &report.endpoints) {
                config.selected.clear();
            }
            let (endpoints, mut skipped) = apply_imported_report(&mut config, report);
            let dropped = apply_endpoints(state, &mut config, endpoints, authoritative).await?;
            skipped.extend(dropped);
            Ok(json!({
                "ok": true,
                "imported": config.endpoints.len(),
                "skipped": skipped,
                "selected": config.selected,
                "applied": true,
            }))
        }
        ("POST", "/api/subscription") => {
            #[derive(Deserialize)]
            struct Subscribe {
                url: String,
            }
            let subscribe: Subscribe = request.json()?;
            // The fetch runs outside the config lock: holding it across a 20 s fetch would
            // pin every other admin write for that long.
            let body = crate::fetch::fetch_text_with_headers(&subscribe.url, &state.pull_headers())
                .await?;
            let installed = refresh::install(state, &subscribe.url, &body, false).await?;
            Ok(json!({
                "ok": true,
                "imported": installed.imported,
                "skipped": installed.skipped,
                "selected": installed.selected,
                "updated_at": installed.updated_at,
                "applied": true,
            }))
        }
        ("PUT", "/api/subscription") => {
            #[derive(Deserialize)]
            struct Schedule {
                /// Absent restores the default. The bounds live in `ClientConfig::validate`,
                /// so an out-of-range cycle is rejected before anything is written.
                interval_secs: Option<u64>,
            }
            let schedule: Schedule = request.json()?;
            let _write = state.config.lock().await;
            let mut config = ClientConfig::load(&state.config_path)?;
            let feed = config
                .subscription
                .as_mut()
                .context("no subscription is configured")?;
            feed.interval_secs = schedule.interval_secs;
            config.validate_with(state.profile)?;
            store::save(&state.config_path, &config)?;
            // The deadline came from the old cycle; recomputing is what makes the change take
            // effect now instead of after the timer runs out with the previous interval.
            state.refresher.replan().await;
            let interval_secs = config
                .effective_interval_secs()
                .unwrap_or(DEFAULT_SUBSCRIPTION_REFRESH_SECS);
            Ok(json!({ "ok": true, "interval_secs": interval_secs }))
        }
        ("POST", "/api/select") => {
            #[derive(Deserialize)]
            struct Select {
                id: String,
            }
            let select: Select = request.json()?;
            let _write = state.config.lock().await;
            let mut config = ClientConfig::load(&state.config_path)?;
            anyhow::ensure!(
                config
                    .endpoints
                    .iter()
                    .any(|endpoint| endpoint.id == select.id),
                "unknown endpoint"
            );
            config.selected = select.id.clone();
            config
                .routing
                .group_selections
                .insert("GLOBAL".to_owned(), select.id);
            state.apply_config(&config).await?;
            store::save(&state.config_path, &config)?;
            Ok(json!({"ok": true, "selected": config.selected, "applied": true}))
        }
        ("POST", "/api/upgrade") => {
            #[derive(Deserialize)]
            struct Upgrade {
                binary: String,
                sha256: String,
            }
            let upgrade: Upgrade = request.json()?;
            // The transaction stops the core, renames the install path and starts it again.
            // A config write landing inside that window would restart the core from the
            // binary being replaced, and the transaction's own start would then accept that
            // live child and report success for a build it never installed.
            let _write = state.config.lock().await;
            let report = state
                .upgrade(Path::new(&upgrade.binary), &upgrade.sha256)
                .await;
            Ok(json!({"ok": report.upgraded, "report": report}))
        }
        _ => Err(NotFound.into()),
    }
}

/// A path or method this router does not serve. Reported as 404 so a caller can tell an
/// unsupported surface from a rejected document.
#[derive(Debug)]
struct NotFound;

impl std::fmt::Display for NotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("not found")
    }
}

impl std::error::Error for NotFound {}

/// Swaps the endpoint set and persists it only after the core accepted it.
pub(crate) async fn apply_endpoints(
    state: &DaemonState,
    config: &mut ClientConfig,
    endpoints: Vec<Endpoint>,
    authoritative: bool,
) -> Result<Vec<String>> {
    let (endpoints, skipped) = usable_endpoints(config, endpoints);
    let previous_selected = if config.selected.is_empty() {
        None
    } else {
        config
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == config.selected)
            .cloned()
    };
    let had_selected = !config.selected.is_empty();
    if endpoints.is_empty() {
        // A cluster projection may answer with no endpoint at all. That is a valid document,
        // so the set is emptied and the core is stopped instead of keeping a withdrawn exit.
        anyhow::ensure!(authoritative, "no usable endpoints found");
        let old_endpoints = std::mem::take(&mut config.endpoints);
        config.selected.clear();
        remap_endpoint_references(config, &old_endpoints);
        prune_empty_groups(config);
        prune_invalid_group_selections(config);
        config.validate_with(state.profile)?;
        // Persist first: a core restarted against the old document would dial the exit the
        // cluster just withdrew.
        store::save(&state.config_path, config)?;
        // Direct mode (or a direct-only rule set) can still run without endpoints; let
        // apply_config decide whether to stop or activate the new empty projection.
        state.apply_config(config).await?;
        return Ok(skipped);
    }
    let old_endpoints = config.endpoints.clone();
    config.endpoints = endpoints;
    remap_endpoint_references(config, &old_endpoints);
    prune_empty_groups(config);
    prune_invalid_group_selections(config);
    if config.selected.is_empty() {
        if had_selected {
            if !authoritative {
                let detail = previous_selected
                    .map(|endpoint| format!("{} ({})", endpoint.name, endpoint.server.address))
                    .unwrap_or_else(|| "unknown endpoint".into());
                anyhow::bail!("selected endpoint {detail} is not in the imported set");
            }
        } else if !config.prefers_projection(&config.endpoints) {
            config.selected = config.endpoints[0].id.clone();
        }
    } else if !config
        .endpoints
        .iter()
        .any(|endpoint| endpoint.id == config.selected)
    {
        if authoritative {
            config.selected.clear();
        } else {
            anyhow::bail!(
                "selected endpoint {} is missing from the current set",
                config.selected
            );
        }
    }
    // Nothing reaches disk unless the core could start with it.
    config.validate_with(state.profile)?;
    if state.core_running().await {
        state.apply_config(config).await?;
        store::save(&state.config_path, config)?;
    } else {
        // The previous projection emptied the set and stopped the core. The document has to
        // reach disk before a new core starts, because a core reads it
        // once at startup. Keep the previous one so a core that cannot start does not leave
        // an unverified set on disk: the refresh contract keeps the old set on failure.
        let previous = ClientConfig::load(&state.config_path)?;
        store::save(&state.config_path, config)?;
        if let Err(error) = state.start_core().await {
            let _ = state.stop_core().await;
            let _ = store::save(&state.config_path, &previous);
            return Err(error);
        }
        if let Err(error) = state.wait_active().await {
            let _ = state.stop_core().await;
            let _ = store::save(&state.config_path, &previous);
            return Err(error);
        }
    }
    Ok(skipped)
}

// Built from `client-web/` by `scripts/build-client-page.mjs`: one document with the inlined
// bundle, carrying a placeholder the response replaces with its CSP nonce.
const UI: &str = include_str!("ui.generated.html");

#[cfg(test)]
#[path = "daemon_tests.rs"]
mod tests;
