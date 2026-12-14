//! `--role daemon`: supervises the core and serves the management API.

use crate::config::{ClientConfig, Endpoint, SubscriptionConfig, TransportConfig};
use crate::control::{self, StatusReply};
use crate::store;
use crate::subscription;
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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

struct DaemonState {
    install_path: PathBuf,
    config_path: PathBuf,
    control_socket: PathBuf,
    token: String,
    core: Mutex<Option<Child>>,
    stopping: AtomicBool,
    upgrade: Mutex<()>,
    /// Held across load → mutate → prepare → save, so two admin requests cannot interleave
    /// their snapshot between the core's prepare and activate.
    config: Mutex<()>,
    permits: Semaphore,
    started: Instant,
}

/// Starts the daemon, its supervised core, and the HTTP listener.
pub async fn run(options: DaemonOptions) -> Result<()> {
    let _config = ClientConfig::load(&options.config_path)?;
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
        permits: Semaphore::new(MAX_CONNECTIONS),
        started: Instant::now(),
    });
    state.start_core().await?;
    state.spawn_core_monitor();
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
    std::fs::write(&path, format!("{token}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(token)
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
                    continue;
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

    async fn start_core(&self) -> Result<u32> {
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

    async fn stop_core(&self) -> Result<()> {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = control::stop(&self.control_socket).await;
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

    async fn wait_active(&self) -> Result<StatusReply> {
        let mut last = String::new();
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            match control::status(&self.control_socket).await {
                Ok(reply) if reply.ok => return Ok(reply),
                Ok(reply) => last = reply.error.unwrap_or_default(),
                Err(error) => last = error.to_string(),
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

    async fn upgrade(&self, binary: &Path, expected_sha: &str) -> UpgradeReport {
        let _guard = self.upgrade.lock().await;
        match self.upgrade_inner(binary, expected_sha).await {
            Ok(version) => UpgradeReport {
                upgraded: true,
                rolled_back: false,
                version,
                error: None,
            },
            Err(failure) => UpgradeReport {
                upgraded: false,
                rolled_back: failure.rolled_back,
                version: crate::version().to_owned(),
                error: Some(failure.error.to_string()),
            },
        }
    }

    async fn upgrade_inner(
        &self,
        binary: &Path,
        expected_sha: &str,
    ) -> Result<String, UpgradeFailure> {
        let bytes = tokio::fs::read(binary)
            .await
            .with_context(|| format!("read {}", binary.display()))
            .map_err(fail)?;
        let actual = hex::encode(Sha256::digest(&bytes));
        if !actual.eq_ignore_ascii_case(expected_sha) {
            return Err(fail(anyhow::anyhow!(
                "checksum mismatch: expected {expected_sha}, got {actual}"
            )));
        }
        let exe = self.install_path.clone();
        let staged = exe.with_extension("new");
        let backup = exe.with_extension("prev");
        tokio::fs::write(&staged, &bytes)
            .await
            .context("stage core binary")
            .map_err(fail)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
                .await
                .map_err(fail)?;
        }
        let _ = tokio::fs::remove_file(&backup).await;
        // Copy instead of renaming the install path away: renaming it would leave procd's
        // command missing entirely if the process died between the two renames.
        tokio::fs::copy(&exe, &backup)
            .await
            .with_context(|| format!("backup {}", exe.display()))
            .map_err(fail)?;
        self.stop_core().await.map_err(fail)?;
        if let Err(error) = tokio::fs::rename(&staged, &exe).await {
            // The install path still holds the previous binary.
            let _ = tokio::fs::remove_file(&backup).await;
            let _ = self.start_core().await;
            return Err(fail(anyhow::Error::new(error).context("install core")));
        }
        let failure = match self.start_core().await {
            Ok(_) => match self.wait_active().await {
                Ok(reply) => {
                    let _ = tokio::fs::remove_file(&backup).await;
                    return Ok(reply.version);
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        let rolled_back = self.rollback(&exe, &backup).await.is_ok();
        Err(UpgradeFailure {
            error: failure,
            rolled_back,
        })
    }

    async fn rollback(&self, exe: &Path, backup: &Path) -> Result<()> {
        self.stop_core().await?;
        tokio::fs::rename(backup, exe)
            .await
            .context("restore core binary")?;
        self.start_core().await?;
        // "Rolled back" has to mean the previous build runs, not that it was spawned.
        self.wait_active().await?;
        Ok(())
    }
}

struct UpgradeFailure {
    error: anyhow::Error,
    rolled_back: bool,
}

fn fail(error: impl Into<anyhow::Error>) -> UpgradeFailure {
    UpgradeFailure {
        error: error.into(),
        rolled_back: false,
    }
}

#[derive(Debug, Serialize)]
struct UpgradeReport {
    upgraded: bool,
    rolled_back: bool,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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
            .map(|login| login.token == state.token)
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
            respond_json(
                &mut stream,
                "400 Bad Request",
                &json!({"ok": false, "error": format!("{error:#}")}),
            )
            .await
        }
    }
}

fn authorized(request: &Request, token: &str) -> bool {
    request
        .header("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|value| value == token)
        .unwrap_or(false)
}

async fn route(request: &Request, state: &DaemonState) -> Result<Value> {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/status") => {
            let core = state.core_status().await;
            let config = ClientConfig::load(&state.config_path)?;
            Ok(json!({
                "ok": true,
                "version": crate::version(),
                "uptime_seconds": state.started.elapsed().as_secs(),
                "core": core,
                "config": {
                    "path": state.config_path,
                    "selected": config.selected,
                    "endpoints": config.endpoints.iter().map(|endpoint| json!({
                        "id": endpoint.id,
                        "name": endpoint.name,
                        "address": endpoint.server.address,
                        "kind": transport_kind(&endpoint.server.transport),
                    })).collect::<Vec<_>>(),
                    "subscription": config.subscription.as_ref().map(|subscription| json!({
                        "url": subscription.url,
                        "updated_at": subscription.updated_at,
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
            let previous = ClientConfig::load(&state.config_path)?;
            let restart_required = restart_required(&previous, &config);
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
            let _write = state.config.lock().await;
            let mut config = ClientConfig::load(&state.config_path)?;
            let client_key = ensure_client_key(&mut config)?;
            let body = crate::fetch::fetch_text(&subscribe.url).await?;
            let report = subscription::import_text(&body, &client_key)?;
            config.subscription = Some(SubscriptionConfig {
                url: subscribe.url,
                updated_at: rfc3339_now(),
            });
            let dropped = apply_endpoints(state, &mut config, report.endpoints).await?;
            let skipped = [report.skipped, dropped].concat();
            Ok(json!({
                "ok": true,
                "imported": config.endpoints.len(),
                "skipped": skipped,
                "selected": config.selected,
                "updated_at": config
                    .subscription
                    .as_ref()
                    .map(|subscription| subscription.updated_at.clone()),
                "applied": true,
            }))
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
        _ => anyhow::bail!("not found"),
    }
}

/// Swaps the endpoint set and persists it only after the core accepted it.
async fn apply_endpoints(
    state: &DaemonState,
    config: &mut ClientConfig,
    endpoints: Vec<Endpoint>,
) -> Result<Vec<String>> {
    let (endpoints, skipped) = usable_endpoints(config, endpoints);
    anyhow::ensure!(!endpoints.is_empty(), "no usable endpoints found");
    config.endpoints = endpoints;
    if !config
        .endpoints
        .iter()
        .any(|endpoint| endpoint.id == config.selected)
    {
        config.selected = config.endpoints[0].id.clone();
    }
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
        } else {
            kept.push(endpoint);
        }
    }
    (kept, skipped)
}

/// Current UTC time as RFC 3339 with second precision.
fn rfc3339_now() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(i64::try_from(seconds / 86_400).unwrap_or(0));
    let rest = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Howard Hinnant's days-from-civil inverse.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

fn ensure_client_key(config: &mut ClientConfig) -> Result<String> {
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
        anyhow::ensure!(content_length <= MAX_BODY, "body too large");
        let total = head_end + 4 + content_length;
        while buffer.len() < total {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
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
