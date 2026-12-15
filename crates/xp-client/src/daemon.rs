//! `--role daemon`: supervises the core and serves the management API.

use crate::config::{
    ClientConfig, DEFAULT_SUBSCRIPTION_REFRESH_SECS, Endpoint, TransportConfig, validate_server,
};
use crate::control::{self, GenerationState, StatusReply};
use crate::refresh::{self, Refresher};
use crate::store;
use crate::subscription;
use anyhow::{Context, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Semaphore};

const MAX_BODY: usize = 1 << 20;
/// Bound on concurrent management connections: an unauthenticated peer must not be able
/// to pin arbitrary tasks.
const MAX_CONNECTIONS: usize = 64;
/// A request must arrive in full inside this window, for the same reason.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Marker `redact` writes. A document carrying it back is refused, not written.
const REDACTED: &str = "***";

pub struct DaemonOptions {
    pub config_path: PathBuf,
    pub control_socket: PathBuf,
    pub listen: SocketAddr,
}

pub(crate) struct DaemonState {
    pub(crate) install_path: PathBuf,
    pub(crate) config_path: PathBuf,
    control_socket: PathBuf,
    token: String,
    core: Mutex<Option<Child>>,
    stopping: AtomicBool,
    pub(crate) upgrade: Mutex<()>,
    /// Held across load → mutate → prepare → save, so two admin requests cannot interleave
    /// their snapshot between the core's prepare and activate.
    pub(crate) config: Mutex<()>,
    /// Owns the subscription timer; `/api/status` reads what the last attempt reported.
    pub(crate) refresher: Refresher,
    permits: Semaphore,
    started: Instant,
    /// The document this process started with: the fields a restart owns are the ones that
    /// differ from it, not from the last save.
    boot_config: ClientConfig,
    /// The core whose counters were last observed. Counters live in the core process, so a
    /// replacement starts them at zero; remembering the pid is what makes that reportable.
    core_seen: std::sync::Mutex<Option<u32>>,
}

/// Starts the daemon, its supervised core, and the HTTP listener.
pub async fn run(options: DaemonOptions) -> Result<()> {
    let boot_config = ClientConfig::load(&options.config_path)?;
    let token = ensure_token(&options.config_path)?;
    let install_path = std::fs::canonicalize(std::env::current_exe()?)
        .context("resolve xp-client install path")?;
    let state = Arc::new(DaemonState {
        install_path,
        config_path: options.config_path.clone(),
        control_socket: options.control_socket.clone(),
        token,
        core: Mutex::new(None),
        stopping: AtomicBool::new(false),
        upgrade: Mutex::new(()),
        config: Mutex::new(()),
        refresher: Refresher::default(),
        permits: Semaphore::new(MAX_CONNECTIONS),
        started: Instant::now(),
        boot_config,
        core_seen: std::sync::Mutex::new(None),
    });
    // An interrupted upgrade leaves the unverified candidate installed and the previous
    // build in .prev; put the known-good build back before spawning anything.
    let backup = state.install_path.with_extension("prev");
    if backup.exists() {
        std::fs::rename(&backup, &state.install_path)
            .with_context(|| format!("restore {}", backup.display()))?;
    }
    state.start_core().await?;
    state.spawn_core_monitor();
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
    state.stop_core().await?;
    Ok(())
}

fn ensure_token(config_path: &Path) -> Result<String> {
    let path = config_path.with_file_name("token");
    if let Ok(token) = std::fs::read_to_string(&path) {
        let token = token.trim().to_owned();
        if token.len() >= 32 {
            // The token is the whole admin credential. A file that predates the private mode,
            // or was copied in wide, is narrowed on every start instead of being trusted.
            restrict_token(&path)?;
            return Ok(token);
        }
    }
    let mut raw = [0u8; 24];
    {
        use std::io::Read;
        let mut file = std::fs::File::open("/dev/urandom").context("open /dev/urandom")?;
        file.read_exact(&mut raw).context("read /dev/urandom")?;
    }
    let token = hex::encode(raw);
    // Created at 0600 by the open itself: writing first and chmodding after leaves the
    // credential readable to every local user for the length of one syscall pair.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).context("create token file")?;
    {
        use std::io::Write;
        file.write_all(format!("{token}\n").as_bytes())
            .context("write token file")?;
    }
    file.sync_all().context("sync token file")?;
    restrict_token(&path)?;
    Ok(token)
}

fn restrict_token(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict {}", path.display()))?;
    }
    Ok(())
}

impl DaemonState {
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
        let child = Command::new(exe)
            .arg("--role")
            .arg("core")
            .arg("--config")
            .arg(&self.config_path)
            .arg("--control-socket")
            .arg(&self.control_socket)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("spawn core")?;
        let pid = child.id().unwrap_or(0);
        *guard = Some(child);
        self.stopping.store(false, Ordering::SeqCst);
        Ok(pid)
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
        Ok(())
    }

    async fn core_status(&self) -> Option<StatusReply> {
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

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).context("invalid json body")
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

/// Compares two secrets without returning early on the first differing byte. Length is not
/// treated as secret: it is fixed by the token file.
fn secret_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

async fn route(request: &Request, state: &DaemonState) -> Result<Value> {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/status") => {
            let core = state.core_status().await;
            let refresh = state.refresher.snapshot(&state.config_path).await;
            let config = ClientConfig::load(&state.config_path)?;
            Ok(json!({
                "ok": true,
                "version": crate::version(),
                "uptime_seconds": state.started.elapsed().as_secs(),
                "core": core,
                // A core restarted under this daemon zeroes its counters; `reset_at` is the
                // moment they began again, and is absent on the first core this daemon saw.
                "counters": state.observe_counters(core.as_ref()),
                "config": {
                    "path": state.config_path,
                    "selected": config.selected,
                    "endpoints": config.endpoints.iter().map(|endpoint| json!({
                        "id": endpoint.id,
                        "name": endpoint.name,
                        "address": endpoint.server.address,
                        "kind": transport_kind(&endpoint.server.transport),
                    })).collect::<Vec<_>>(),
                    "subscription": config.subscription.as_ref().map(|feed| json!({
                        "url": feed.url,
                        "updated_at": feed.updated_at,
                        "interval_secs": feed
                            .interval_secs
                            .unwrap_or(DEFAULT_SUBSCRIPTION_REFRESH_SECS),
                        "last_attempt_at": refresh.last_attempt_at,
                        "last_error": refresh.last_error,
                        "next_due_at": refresh.next_due_at,
                    })),
                },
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
            config.validate()?;
            let restart_required = restart_required(&state.boot_config, &config);
            state.apply_config(&config).await?;
            store::save(&state.config_path, &config)?;
            Ok(json!({
                "ok": true,
                "applied": true,
                "restart_required": restart_required,
            }))
        }
        ("POST", "/api/import") => {
            #[derive(Deserialize)]
            struct Import {
                kind: String,
                text: String,
            }
            let import: Import = request.json()?;
            let _write = state.config.lock().await;
            let mut config = ClientConfig::load(&state.config_path)?;
            let client_key = ensure_client_key(&mut config)?;
            let (endpoints, skipped) = match import.kind.as_str() {
                "mihomo" => {
                    let report = subscription::import_mihomo(&import.text, &client_key)?;
                    (report.endpoints, report.skipped)
                }
                "uri" => {
                    let endpoint = subscription::import_uri(&import.text, &client_key)?;
                    (vec![endpoint], Vec::new())
                }
                other => anyhow::bail!("unknown import kind {other}"),
            };
            let dropped = apply_endpoints(state, &mut config, endpoints).await?;
            let skipped = [skipped, dropped].concat();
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
            let body = crate::fetch::fetch_text(&subscribe.url).await?;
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
            config.validate()?;
            store::save(&state.config_path, &config)?;
            // The deadline came from the old cycle; recomputing is what makes the change take
            // effect now instead of after the timer runs out with the previous interval.
            state.refresher.replan().await;
            let interval_secs = config
                .subscription
                .as_ref()
                .and_then(|feed| feed.interval_secs)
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
            config.selected = select.id;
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
) -> Result<Vec<String>> {
    let (endpoints, skipped) = usable_endpoints(config, endpoints);
    anyhow::ensure!(!endpoints.is_empty(), "no usable endpoints found");
    if config.selected.is_empty() {
        config.selected = endpoints[0].id.clone();
    } else if !endpoints
        .iter()
        .any(|endpoint| endpoint.id == config.selected)
    {
        // A feed reorder rewrites the ordinal-based ids. The selection follows the server it
        // named, and a selection whose server is gone is an error rather than a silent switch
        // to a different exit.
        let previous = config
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == config.selected)
            .map(|endpoint| (endpoint.name.clone(), endpoint.server.address.clone()));
        let Some((name, address)) = previous else {
            anyhow::bail!(
                "selected endpoint {} is missing from the current set",
                config.selected
            );
        };
        let followed = endpoints
            .iter()
            .find(|endpoint| endpoint.name == name && endpoint.server.address == address)
            .map(|endpoint| endpoint.id.clone());
        match followed {
            Some(id) => config.selected = id,
            None => {
                anyhow::bail!("selected endpoint {name} ({address}) is not in the imported set")
            }
        }
    }
    config.endpoints = endpoints;
    // Nothing reaches disk unless the core could start with it.
    config.validate()?;
    state.apply_config(config).await?;
    store::save(&state.config_path, config)?;
    Ok(skipped)
}

/// Drops the entries the configured dial options cannot carry, so one unsupported entry
/// does not take a whole feed down with it.
fn usable_endpoints(
    config: &ClientConfig,
    endpoints: Vec<Endpoint>,
) -> (Vec<Endpoint>, Vec<String>) {
    // The QUIC client has no interface binding, so a feed that mixes hysteria2 with the
    // other transports stays importable: the entries it cannot honour are reported.
    let bound = config.wan_iface.is_some();
    let mut kept = Vec::with_capacity(endpoints.len());
    let mut skipped = Vec::new();
    for endpoint in endpoints {
        if bound && matches!(endpoint.server.transport, TransportConfig::Hysteria2 { .. }) {
            skipped.push(format!(
                "{}: hysteria2 needs wan_iface cleared",
                endpoint.name
            ));
        } else if let Err(error) = validate_server(&endpoint.name, &endpoint.server, bound) {
            // An entry the core would refuse must not be persisted: the next start would fail
            // its whole document and leave the device without a tunnel or an API.
            skipped.push(format!("{}: {error:#}", endpoint.name));
        } else {
            kept.push(endpoint);
        }
    }
    (kept, skipped)
}

pub(crate) fn ensure_client_key(config: &mut ClientConfig) -> Result<String> {
    if let Some(key) = &config.reality_private_key
        && key.len() >= 32
    {
        return Ok(key.clone());
    }
    let mut raw = [0u8; 32];
    {
        use std::io::Read;
        let mut file = std::fs::File::open("/dev/urandom").context("open /dev/urandom")?;
        file.read_exact(&mut raw).context("read /dev/urandom")?;
    }
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    config.reality_private_key = Some(key.clone());
    Ok(key)
}

fn transport_kind(transport: &crate::config::TransportConfig) -> &'static str {
    match transport {
        crate::config::TransportConfig::Reality { .. } => "reality",
        crate::config::TransportConfig::Ss2022 { .. } => "ss2022",
        crate::config::TransportConfig::Hysteria2 { .. } => "hysteria2",
    }
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if matches!(
                    key.as_str(),
                    "uuid"
                        | "private_key"
                        | "server_public_key"
                        | "server_psk"
                        | "user_psk"
                        | "auth"
                        | "obfs_password"
                        | "reality_private_key"
                        | "token"
                ) {
                    *item = json!(REDACTED);
                } else {
                    redact(item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

/// Refuses a document that hands the redaction marker back: writing it would replace the
/// real credential with the placeholder.
fn reject_redacted(value: &Value) -> Result<()> {
    fn find(value: &Value, path: &mut Vec<String>) -> Option<String> {
        match value {
            Value::Object(map) => map.iter().find_map(|(key, item)| {
                path.push(key.clone());
                let found = find(item, path);
                path.pop();
                found
            }),
            Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
                path.push(index.to_string());
                let found = find(item, path);
                path.pop();
                found
            }),
            Value::String(text) if text == REDACTED => Some(path.join(".")),
            _ => None,
        }
    }
    match find(value, &mut Vec::new()) {
        Some(path) => anyhow::bail!(
            "{path} still holds the {REDACTED} placeholder; send the real value or omit it"
        ),
        None => Ok(()),
    }
}

/// Fields the core reads once at start. Changing them needs a restart of this process,
/// which an API handler cannot perform on itself, so the reply names them instead of
/// claiming they took effect.
fn restart_required(previous: &ClientConfig, next: &ClientConfig) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if previous.tun.name != next.tun.name || previous.tun.mtu != next.tun.mtu {
        fields.push("tun");
    }
    if previous.limits.max_connections != next.limits.max_connections
        || previous.limits.tcp_buffer_kib != next.limits.tcp_buffer_kib
    {
        fields.push("limits");
    }
    if previous.dns.upstream != next.dns.upstream
        || previous.dns.cache_entries != next.dns.cache_entries
    {
        fields.push("dns");
    }
    if previous.wan_iface != next.wan_iface {
        fields.push("wan_iface");
    }
    fields
}

/// Per-response script nonce for the management page.
fn csp_nonce() -> String {
    use std::io::Read;
    let mut raw = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom")
        && file.read_exact(&mut raw).is_ok()
    {
        return hex::encode(raw);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    raw.copy_from_slice(&nanos.to_le_bytes());
    hex::encode(raw)
}

async fn read_request(stream: &mut TcpStream) -> Result<Option<Request>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..n]);
        anyhow::ensure!(buffer.len() <= MAX_BODY, "request too large");
        let Some(head_end) = find_head_end(&buffer) else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        anyhow::ensure!(head_end + 4 + content_length <= MAX_BODY, "body too large");
        let total = head_end + 4 + content_length;
        while buffer.len() < total {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
            anyhow::ensure!(buffer.len() <= MAX_BODY, "body too large");
        }
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts
            .next()
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_owned();
        let headers = lines
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                Some((key.trim().to_owned(), value.trim().to_owned()))
            })
            .collect();
        let body = buffer[head_end + 4..total.min(buffer.len())].to_vec();
        return Ok(Some(Request {
            method,
            path,
            headers,
            body,
        }));
    }
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await
}

async fn respond_json(stream: &mut TcpStream, status: &str, body: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    respond(stream, status, "application/json", &body).await
}

async fn respond_html(stream: &mut TcpStream, body: &[u8], policy: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nContent-Security-Policy: {policy}\r\n\
         X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await
}

const UI: &str = include_str!("ui.html");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DnsConfig, LimitsConfig, TunConfig};

    fn config() -> ClientConfig {
        ClientConfig {
            schema_version: 1,
            wan_iface: Some("wan".into()),
            tun: TunConfig {
                name: "xp0".into(),
                mtu: 1420,
            },
            limits: LimitsConfig {
                max_connections: 256,
                tcp_buffer_kib: 8,
            },
            dns: DnsConfig {
                upstream: "1.1.1.1:53".into(),
                cache_entries: 512,
            },
            server: None,
            endpoints: Vec::new(),
            selected: String::new(),
            subscription: None,
            reality_private_key: None,
        }
    }

    #[test]
    fn refuses_a_document_that_hands_the_marker_back() {
        let value = json!({ "dns": { "upstream": REDACTED } });
        let error = reject_redacted(&value).expect_err("must refuse");
        assert!(format!("{error}").contains("dns.upstream"), "{error}");
    }

    #[test]
    fn accepts_a_document_without_the_marker() {
        reject_redacted(&json!({ "dns": { "upstream": "1.1.1.1:53" } })).expect("clean");
    }

    #[test]
    fn names_the_fields_a_restart_owns() {
        let previous = config();
        assert!(restart_required(&previous, &config()).is_empty());
        let mut next = config();
        next.tun.mtu = 1400;
        next.dns.cache_entries = 128;
        assert_eq!(restart_required(&previous, &next), vec!["tun", "dns"]);
    }
}
