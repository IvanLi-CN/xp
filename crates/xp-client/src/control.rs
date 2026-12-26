//! Control endpoint for `--role core` (ADR 0051).

use crate::config::{ClientConfig, build_routing_snapshot_with_health};
use crate::dispatch::{Dispatcher, RoutingSnapshot};
use crate::metrics::{Metrics, MetricsSnapshot};
use crate::profile::ResourceProfile;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

pub const PROTOCOL_VERSION: u32 = 1;
const MAX_FRAME: usize = 1 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Shared core state exposed to the control endpoint.
pub struct CoreState {
    pub metrics: Arc<Metrics>,
    pub generation: AtomicU64,
    pub status: Mutex<GenerationState>,
    /// Bumped for every `Prepare`, so an activation can only apply the snapshot it was
    /// handed and a newer prepare invalidates an older one.
    prepared: AtomicU64,
    pending: Mutex<Option<(u64, RoutingSnapshot)>>,
    dispatcher: Arc<Dispatcher>,
    resolver: Arc<crate::dns::Resolver>,
    profile: ResourceProfile,
    pub shutdown: Notify,
}

impl CoreState {
    pub fn new(
        metrics: Arc<Metrics>,
        dispatcher: Arc<Dispatcher>,
        resolver: Arc<crate::dns::Resolver>,
        profile: ResourceProfile,
    ) -> Self {
        Self {
            metrics,
            generation: AtomicU64::new(1),
            status: Mutex::new(GenerationState::Active),
            // The staged counter starts one above the running generation, so the first
            // `prepare`/`activate` advances past the value a fresh core reports.
            prepared: AtomicU64::new(2),
            pending: Mutex::new(None),
            dispatcher,
            resolver,
            profile,
            shutdown: Notify::new(),
        }
    }

    fn state(&self) -> GenerationState {
        *self.status.lock().expect("status")
    }

    fn set_state(&self, state: GenerationState) {
        *self.status.lock().expect("status") = state;
    }
}

/// Generation lifecycle, mirroring the server's state names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationState {
    Idle,
    Prepared,
    Active,
    Draining,
    Stopped,
    Rejected,
    Failed,
}

#[derive(Debug, Deserialize)]
struct ClientRequest {
    protocol_version: u32,
    request_id: u64,
    operation: Operation,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Operation {
    Status,
    Prepare { snapshot: Value },
    Activate { generation: u64 },
    Drain,
    Stop,
    Rollback { generation: u64 },
}

#[derive(Debug, Serialize)]
struct ClientResponse {
    protocol_version: u32,
    version: String,
    pid: u32,
    request_id: u64,
    generation: u64,
    state: GenerationState,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<MetricsSnapshot>,
}

/// Serves the control socket until the listener fails.
pub async fn serve(path: PathBuf, state: Arc<CoreState>) -> io::Result<()> {
    // An empty parent is the current directory, and `set_permissions("")` fails with ENOENT.
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        // Only a directory this endpoint creates is narrowed: an operator-supplied parent
        // such as /tmp is shared.
        let existed = tokio::fs::try_exists(parent).await?;
        tokio::fs::create_dir_all(parent).await?;
        if !existed {
            // The socket carries root-only authority. Restricting the directory before
            // bind means the inode mode is never the only gate, not even for an instant.
            tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).await?;
        }
    }
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let _ = handle(stream, state).await;
        });
    }
}

async fn handle(mut stream: UnixStream, state: Arc<CoreState>) -> io::Result<()> {
    while let Some(frame) = read_frame(&mut stream).await? {
        let response = dispatch(&frame, &state).await;
        let encoded = serde_json::to_vec(&response).map_err(io::Error::other)?;
        write_frame(&mut stream, &encoded).await?;
        // The reply has to leave before the shutdown waiter can end the process, or the
        // caller sees EOF for a Stop that succeeded. `notify_one` also stores a permit, so a
        // Stop that wins the startup race still wakes `core::run` once it selects.
        if response.state == GenerationState::Stopped {
            state.shutdown.notify_one();
        }
    }
    Ok(())
}

async fn dispatch(frame: &[u8], state: &CoreState) -> ClientResponse {
    let request: ClientRequest = match serde_json::from_slice(frame) {
        Ok(request) => request,
        Err(error) => {
            return ClientResponse {
                protocol_version: PROTOCOL_VERSION,
                version: crate::version().to_owned(),
                pid: std::process::id(),
                request_id: 0,
                generation: state.generation.load(Ordering::Relaxed),
                state: state.state(),
                ok: false,
                error: Some(format!("invalid request: {error}")),
                metrics: None,
            };
        }
    };
    if request.protocol_version != PROTOCOL_VERSION {
        return ClientResponse {
            protocol_version: PROTOCOL_VERSION,
            version: crate::version().to_owned(),
            pid: std::process::id(),
            request_id: request.request_id,
            generation: state.generation.load(Ordering::Relaxed),
            state: state.state(),
            ok: false,
            error: Some(format!(
                "protocol_version {} unsupported",
                request.protocol_version
            )),
            metrics: None,
        };
    }
    match request.operation {
        Operation::Status => ClientResponse {
            protocol_version: PROTOCOL_VERSION,
            version: crate::version().to_owned(),
            pid: std::process::id(),
            request_id: request.request_id,
            generation: state.generation.load(Ordering::Relaxed),
            state: state.state(),
            ok: true,
            error: None,
            metrics: Some(state.metrics.snapshot()),
        },
        Operation::Prepare { snapshot } => {
            let prepared = async {
                let config: ClientConfig = serde_json::from_value(snapshot)
                    .map_err(|error| format!("invalid snapshot: {error}"))?;
                // A snapshot the client would refuse at startup must not be staged and
                // activated either: an out-of-range field or an unusable dial option has to
                // be reported here, while the running generation is still serving.
                config
                    .validate_with(state.profile)
                    .map_err(|error| format!("invalid snapshot: {error:#}"))?;
                let previous = state.dispatcher.snapshot();
                let next_fingerprints = config.endpoint_fingerprints();
                let changed: BTreeSet<String> = previous
                    .endpoint_fingerprints
                    .keys()
                    .chain(next_fingerprints.keys())
                    .filter(|id| {
                        previous.endpoint_fingerprints.get(*id) != next_fingerprints.get(*id)
                    })
                    .cloned()
                    .collect();
                let health = Arc::new(previous.rules.groups.health().filtered(&changed));
                build_routing_snapshot_with_health(&config, state.profile, Some(health))
                    .await
                    .map_err(|error| format!("{error}"))
            }
            .await;
            match prepared {
                Ok(snapshot) => {
                    // Allocating and installing under one lock keeps a newer prepare from
                    // being overwritten by an older one that lost a race after its await.
                    let mut pending = state.pending.lock().expect("pending");
                    let staged = state.prepared.fetch_add(1, Ordering::Relaxed);
                    *pending = Some((staged, snapshot));
                    drop(pending);
                    state.set_state(GenerationState::Prepared);
                    reply_with(state, request.request_id, staged, true, None)
                }
                Err(error) => {
                    state.set_state(GenerationState::Rejected);
                    reply(state, request.request_id, false, Some(error))
                }
            }
        }
        Operation::Activate { generation } => {
            let mut pending = state.pending.lock().expect("pending");
            let Some((staged, _)) = pending.as_ref() else {
                drop(pending);
                state.set_state(GenerationState::Rejected);
                return reply(
                    state,
                    request.request_id,
                    false,
                    Some("no prepared snapshot".into()),
                );
            };
            let staged = *staged;
            if staged != generation {
                // A later `Prepare` replaced this snapshot. Rejecting a stale activate must
                // not consume the snapshot the newer caller was handed, so nothing is taken.
                drop(pending);
                state.set_state(GenerationState::Rejected);
                return reply(
                    state,
                    request.request_id,
                    false,
                    Some(format!(
                        "generation {generation} is stale: snapshot {staged} is pending"
                    )),
                );
            }
            let (_, snapshot) = pending.take().expect("generation matched");
            drop(pending);
            if state.dispatcher.replace(snapshot) {
                // Answers taken through the previous endpoint must not outlive it. A mode or
                // rule-only change keeps the cache and its domain mappings.
                state.resolver.clear();
            }
            state.generation.store(generation, Ordering::Relaxed);
            state.set_state(GenerationState::Active);
            reply(state, request.request_id, true, None)
        }
        Operation::Drain => {
            // Nothing stops accepting new flows yet, so a success here would let a caller
            // tear down sessions it was told had already ended.
            reply(
                state,
                request.request_id,
                false,
                Some("drain is not implemented".into()),
            )
        }
        Operation::Stop => {
            state.set_state(GenerationState::Stopped);
            reply(state, request.request_id, true, None)
        }
        Operation::Rollback { generation: _ } => {
            // Refused, not applied: recording the generation here would report a
            // configuration change that never happened while the old pool keeps forwarding.
            reply(
                state,
                request.request_id,
                false,
                Some("rollback is not implemented".into()),
            )
        }
    }
}

fn reply(state: &CoreState, request_id: u64, ok: bool, error: Option<String>) -> ClientResponse {
    reply_with(
        state,
        request_id,
        state.generation.load(Ordering::Relaxed),
        ok,
        error,
    )
}

fn reply_with(
    state: &CoreState,
    request_id: u64,
    generation: u64,
    ok: bool,
    error: Option<String>,
) -> ClientResponse {
    ClientResponse {
        protocol_version: PROTOCOL_VERSION,
        version: crate::version().to_owned(),
        pid: std::process::id(),
        request_id,
        generation,
        state: state.state(),
        ok,
        error,
        metrics: None,
    }
}

/// Reply shape returned to daemon callers.
#[derive(Debug, Serialize, Deserialize)]
pub struct StatusReply {
    pub protocol_version: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub pid: u32,
    pub request_id: u64,
    pub generation: u64,
    pub state: GenerationState,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub metrics: Option<MetricsSnapshot>,
}

/// Sends one request to the core control socket.
pub async fn request(path: &std::path::Path, operation: Operation) -> io::Result<StatusReply> {
    let mut stream = UnixStream::connect(path).await?;
    let body = serde_json::to_vec(&serde_json::json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": 1,
        "operation": operation,
    }))
    .map_err(io::Error::other)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    // A core that accepted the connection and then wedged must not pin the daemon's stop,
    // status or upgrade path forever. The write is inside the same timeout: a `Prepare` body
    // is a whole document, so a core that stopped reading would block here on the socket
    // buffer with nothing watching, while the caller still holds the config lock.
    let frame = tokio::time::timeout(REQUEST_TIMEOUT, async {
        write_frame(&mut stream, &body).await?;
        read_frame(&mut stream).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "control reply timed out"))??
    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "control closed"))?;
    let reply: StatusReply = serde_json::from_slice(&frame).map_err(io::Error::other)?;
    // The core rejects a mismatched request version; the daemon half has to reject a reply
    // from a binary that speaks another version instead of trusting matching field names.
    if reply.protocol_version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "control replied protocol_version {} (expected {PROTOCOL_VERSION})",
                reply.protocol_version
            ),
        ));
    }
    Ok(reply)
}

/// Queries the core state.
pub async fn status(path: &std::path::Path) -> io::Result<StatusReply> {
    request(path, Operation::Status).await
}

/// Waits for a freshly started core to answer on its control socket.
pub async fn wait_ready(
    path: &std::path::Path,
    child: &mut tokio::process::Child,
) -> io::Result<StatusReply> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "control socket not ready");
    for _ in 0..50 {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(io::Error::other(format!(
                "core exited during startup ({status})"
            )));
        }
        match tokio::time::timeout(Duration::from_millis(500), status(path)).await {
            Ok(Ok(reply)) => return Ok(reply),
            Ok(Err(error)) => last = error,
            Err(_) => last = io::Error::new(io::ErrorKind::TimedOut, "status timed out"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(last)
}

/// Asks the core to exit.
pub async fn stop(path: &std::path::Path) -> io::Result<StatusReply> {
    request(path, Operation::Stop).await
}

async fn read_frame(stream: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match stream.read_exact(&mut len).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let size = u32::from_be_bytes(len) as usize;
    if size > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; size];
    stream.read_exact(&mut body).await?;
    Ok(Some(body))
}

async fn write_frame(stream: &mut UnixStream, body: &[u8]) -> io::Result<()> {
    stream.write_all(&(body.len() as u32).to_be_bytes()).await?;
    stream.write_all(body).await
}
