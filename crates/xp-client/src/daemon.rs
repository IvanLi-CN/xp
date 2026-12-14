//! `--role daemon`: supervises the core and serves the management API.

use crate::config::{ClientConfig, Endpoint, SubscriptionConfig};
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
use tokio::sync::Mutex;

const MAX_BODY: usize = 1 << 20;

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
                generation: prepared.generation + 1,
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
        self.stop_core().await.map_err(fail)?;
        tokio::fs::rename(&exe, &backup)
            .await
            .context("backup core")
            .map_err(fail)?;
        if let Err(error) = tokio::fs::rename(&staged, &exe).await {
            let _ = tokio::fs::rename(&backup, &exe).await;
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
    let request = match read_request(&mut stream).await {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(error) => {
            let _ = respond_json(
                &mut stream,
                "400 Bad Request",
                &json!({"ok": false, "error": error.to_string()}),
            )
            .await;
            return Ok(());
        }
    };
    if request.path == "/" && request.method == "GET" {
        return respond(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            UI.as_bytes(),
        )
        .await;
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
            let config: ClientConfig = request.json()?;
            anyhow::ensure!(config.schema_version == 1, "unsupported schema_version");
            state.apply_config(&config).await?;
            store::save(&state.config_path, &config)?;
            Ok(json!({"ok": true, "applied": true}))
        }
        ("POST", "/api/import") => {
            #[derive(Deserialize)]
            struct Import {
                kind: String,
                text: String,
            }
            let import: Import = request.json()?;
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
            apply_endpoints(state, &mut config, endpoints).await?;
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
            let mut config = ClientConfig::load(&state.config_path)?;
            let client_key = ensure_client_key(&mut config)?;
            let body = crate::fetch::fetch_text(&subscribe.url).await?;
            let report = subscription::import_text(&body, &client_key)?;
            config.subscription = Some(SubscriptionConfig {
                url: subscribe.url,
                updated_at: rfc3339_now(),
            });
            apply_endpoints(state, &mut config, report.endpoints).await?;
            Ok(json!({
                "ok": true,
                "imported": config.endpoints.len(),
                "skipped": report.skipped,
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
) -> Result<()> {
    anyhow::ensure!(!endpoints.is_empty(), "no supported endpoints found");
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
    Ok(())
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
                    *item = json!("***");
                } else {
                    redact(item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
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

const UI: &str = include_str!("ui.html");
