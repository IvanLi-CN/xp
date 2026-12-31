use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use crate::hysteria2::AUTH_OK_STATUS;
use crate::metrics::{MembershipTrafficStats, TrafficSnapshot};
use crate::ss2022::{METHOD_2022_BLAKE3_AES_128_GCM, decode_psk_b64};

pub const CONTROL_PROTOCOL_VERSION: u16 = 5;
pub use crate::control_vlan::{VirtualLanPeerSnapshot, VirtualLanSnapshot};
pub const HYSTERIA2_MAX_HOP_PORTS: u16 = 128;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationState {
    #[default]
    Idle,
    Preparing,
    Validating,
    Starting,
    Ready,
    Active,
    Draining,
    Stopped,
    Rejected,
    Failed,
    RollbackRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxySnapshot {
    pub protocol_version: u16,
    pub generation: u64,
    pub listeners: Vec<ListenerSnapshot>,
    pub users: Vec<UserSnapshot>,
    /// Membership identity per listening endpoint; absent in older snapshots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memberships: Vec<MembershipRef>,
    /// Managed TLS fallback capability; absent when the publisher cannot report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_tls_fallback_ready: Option<bool>,
    /// Diagnostic reason paired with `managed_tls_fallback_ready = Some(false)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_tls_fallback_reason: Option<String>,
    /// Cluster identity bound into Virtual LAN Ed25519 authentication transcripts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cluster_id: String,
    /// Owning Hub node identity bound into Virtual LAN Ed25519 authentication transcripts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node_id: String,
    /// Hub-relayed Virtual LAN forwarding tables served by this native data plane.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtual_lans: Vec<VirtualLanSnapshot>,
}

/// One listener; `protocol` selects the accept path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum ListenerSnapshot {
    VlessXhttp {
        bind: String,
        /// Endpoint this listener serves. Empty in snapshots written by older XP builds.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        endpoint_id: String,
        path: String,
        reality: RealitySnapshot,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reality_tls_target: Option<std::net::SocketAddr>,
        #[serde(default)]
        xmux: XmuxSnapshot,
        #[serde(default)]
        fallbacks: Vec<FallbackSnapshot>,
    },
    Ss2022 {
        bind: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        endpoint_id: String,
        method: String,
        server_psk_b64: String,
    },
    Hysteria2 {
        bind: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        endpoint_id: String,
        cert_path: String,
        key_path: String,
        /// SHA-256 of the whole DER certificate, lowercase hex. Present for
        /// self-signed certificates and absent for managed canary certificates.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cert_pin_sha256: Option<String>,
        /// Salamander password. Absent disables obfuscation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        obfs_password: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bandwidth: Option<Hysteria2BandwidthSnapshot>,
        #[serde(default)]
        congestion: Hysteria2CongestionSnapshot,
        #[serde(default)]
        masquerade: Hysteria2MasqueradeSnapshot,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hop_range: Option<Hysteria2HopRangeSnapshot>,
        #[serde(default = "default_true")]
        udp_enabled: bool,
        #[serde(default)]
        quic: Hysteria2QuicSnapshot,
    },
}

impl ListenerSnapshot {
    pub fn bind(&self) -> &str {
        match self {
            Self::VlessXhttp { bind, .. }
            | Self::Ss2022 { bind, .. }
            | Self::Hysteria2 { bind, .. } => bind,
        }
    }
    pub fn endpoint_id(&self) -> &str {
        match self {
            Self::VlessXhttp { endpoint_id, .. }
            | Self::Ss2022 { endpoint_id, .. }
            | Self::Hysteria2 { endpoint_id, .. } => endpoint_id,
        }
    }
    /// Transport families this listener owns. SS2022 owns both TCP and UDP on its
    /// bind; Hysteria2 owns UDP only.
    pub fn transports(&self) -> &'static [&'static str] {
        match self {
            Self::VlessXhttp { .. } => &["tcp"],
            Self::Ss2022 { .. } => &["tcp", "udp"],
            Self::Hysteria2 { .. } => &["udp"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XmuxSnapshot {
    pub max_connections: u16,
    pub max_concurrency: u16,
    pub c_max_reuse_times: u32,
    pub h_max_request_times: u32,
    pub h_max_reusable_secs: u32,
    pub h_keep_alive_period: i32,
}

impl Default for XmuxSnapshot {
    fn default() -> Self {
        Self {
            max_connections: 1,
            max_concurrency: 0,
            c_max_reuse_times: 0,
            h_max_request_times: 0,
            h_max_reusable_secs: 0,
            h_keep_alive_period: -1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackSnapshot {
    pub target: String,
    #[serde(default)]
    pub authorities: Vec<String>,
}

pub use crate::hysteria2::snapshot::{
    Hysteria2BandwidthSnapshot, Hysteria2CongestionSnapshot, Hysteria2HopRangeSnapshot,
    Hysteria2MasqueradeSnapshot, Hysteria2QuicSnapshot,
};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealitySnapshot {
    pub dest: String,
    pub server_names: Vec<String>,
    pub short_ids: Vec<String>,
    pub private_key: String,
}

impl RealitySnapshot {
    pub fn private_key_bytes(&self) -> Result<[u8; 32], String> {
        let bytes = URL_SAFE_NO_PAD
            .decode(&self.private_key)
            .map_err(|_| "REALITY private_key must be base64url without padding".to_string())?;
        bytes
            .try_into()
            .map_err(|_| "REALITY private_key must decode to 32 bytes".to_string())
    }

    pub fn short_id_bytes(&self) -> Result<Vec<[u8; 8]>, String> {
        self.short_ids
            .iter()
            .map(|short_id| {
                let bytes = hex::decode(short_id)
                    .map_err(|_| format!("invalid REALITY short_id: {short_id}"))?;
                bytes
                    .try_into()
                    .map_err(|_| format!("REALITY short_id must be 8 bytes: {short_id}"))
            })
            .collect()
    }

    pub fn validate_dest(&self) -> Result<(), String> {
        crate::transport::RealityConfig {
            server_names: self.server_names.clone(),
            short_ids: self.short_ids.clone(),
            private_key: self.private_key_bytes()?,
            dest: self.dest.clone(),
        }
        .validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSnapshot {
    pub uuid: String,
    /// XP user identity behind this credential. Empty in snapshots written by older
    /// XP builds, which makes per-membership accounting unavailable.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    /// SS2022 user PSK. Only users that authorize an SS2022 endpoint need it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ss2022_psk_b64: Option<String>,
    /// Hysteria2 user password. Only users that authorize a Hysteria2 endpoint need it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hysteria2_password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipRef {
    pub user_id: String,
    pub endpoint_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub protocol_version: u16,
    pub request_id: String,
    pub generation: u64,
    pub operation: ControlOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "operation")]
pub enum ControlOperation {
    Prepare { snapshot: ProxySnapshot },
    Activate,
    Drain,
    Stop,
    Rollback { generation: u64 },
    Status,
    TrafficStats,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlResponse {
    pub protocol_version: u16,
    pub request_id: String,
    pub generation: u64,
    pub state: GenerationState,
    pub error: Option<String>,
    #[serde(default)]
    pub metrics: Option<TrafficSnapshot>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reality_tls_fallback_v1: bool,
    /// Advertises that this data plane can report per-membership traffic counters
    /// for its active generation. Only set on `Status` responses.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub traffic_stats_v1: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub membership_stats: Vec<MembershipTrafficStats>,
    /// Capability report for the active generation's managed TLS fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_tls_fallback_ready: Option<bool>,
    /// See `ProxySnapshot::managed_tls_fallback_reason`; only set on `Status` responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_tls_fallback_reason: Option<String>,
    /// SS2022 listener endpoint ids whose activation self-test was bind-only because the
    /// listener has no members. Only set on `Status` responses; never carries credentials.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_test_skipped: Vec<String>,
}

pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    let payload = serde_json::to_vec(value)?;
    let length = u32::try_from(payload.len())
        .unwrap_or(u32::MAX)
        .to_be_bytes();
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&length);
    frame.extend_from_slice(&payload);
    Ok(frame)
}

pub fn decode_frame<T: for<'de> Deserialize<'de>>(frame: &[u8]) -> Result<T, String> {
    if frame.len() < 4 {
        return Err("control frame is truncated".into());
    }
    let length = u32::from_be_bytes(frame[..4].try_into().expect("length slice")) as usize;
    if length != frame.len() - 4 {
        return Err("control frame length mismatch".into());
    }
    serde_json::from_slice(&frame[4..]).map_err(|error| error.to_string())
}

#[derive(Debug, Clone)]
pub struct GenerationManager {
    inner: Arc<RwLock<GenerationInner>>,
    persistence_path: Option<Arc<PathBuf>>,
    /// Bounded warning for a persisted snapshot that was ignored at startup.
    persisted_snapshot_warning: Option<String>,
}

#[derive(Debug, Default)]
struct GenerationInner {
    active: Option<ProxySnapshot>,
    previous: Option<ProxySnapshot>,
    prepared: Option<ProxySnapshot>,
    last_successful: Option<ProxySnapshot>,
    state: GenerationState,
}

impl GenerationManager {
    pub fn new() -> Self {
        Self::with_persistence(None).expect("in-memory generation manager must initialize")
    }

    pub fn new_with_persistence(path: impl Into<PathBuf>) -> Result<Self, String> {
        Self::with_persistence(Some(path.into()))
    }

    fn with_persistence(path: Option<PathBuf>) -> Result<Self, String> {
        let (last_successful, persisted_snapshot_warning) = match path.as_deref() {
            Some(path) => load_persisted_snapshot(path),
            None => (None, None),
        };
        Self {
            inner: Arc::new(RwLock::new(GenerationInner::default())),
            persistence_path: path.map(Arc::new),
            persisted_snapshot_warning,
        }
        .with_last_successful(last_successful)
    }

    fn with_last_successful(self, snapshot: Option<ProxySnapshot>) -> Result<Self, String> {
        self.inner
            .write()
            .map_err(|_| "generation lock poisoned".to_string())?
            .last_successful = snapshot;
        Ok(self)
    }

    pub fn prepare(&self, snapshot: ProxySnapshot) -> Result<(), String> {
        snapshot.validate()?;
        let mut inner = self.inner.write().expect("generation lock poisoned");
        if inner
            .active
            .as_ref()
            .is_some_and(|active| snapshot.generation <= active.generation)
        {
            return Err("generation must be newer than active generation".into());
        }
        if let Some(prepared) = inner.prepared.as_ref() {
            if prepared.generation != snapshot.generation {
                return Err("another generation is already prepared".into());
            }
            if prepared != &snapshot {
                return Err("prepared generation payload mismatch".into());
            }
            return Ok(());
        }
        inner.state = GenerationState::Preparing;
        inner.prepared = Some(snapshot);
        inner.state = GenerationState::Ready;
        Ok(())
    }

    pub fn activate(&self) -> Result<u64, String> {
        let mut inner = self.inner.write().expect("generation lock poisoned");
        let snapshot = inner
            .prepared
            .as_ref()
            .cloned()
            .ok_or_else(|| "no prepared generation".to_string())?;
        if let Some(path) = self.persistence_path.as_deref() {
            persist_snapshot(path, &snapshot)?;
        }
        let generation = snapshot.generation;
        inner.prepared.take();
        inner.last_successful = Some(snapshot.clone());
        inner.previous = inner.active.replace(snapshot);
        inner.state = GenerationState::Active;
        Ok(generation)
    }

    pub fn state(&self) -> (GenerationState, Option<u64>) {
        let inner = self.inner.read().expect("generation lock poisoned");
        (
            inner.state,
            inner.active.as_ref().map(|snapshot| snapshot.generation),
        )
    }

    pub fn discard_failed_prepare(&self) {
        let mut inner = self.inner.write().expect("generation lock poisoned");
        inner.prepared = None;
        if inner.state == GenerationState::Ready {
            inner.state = if inner.active.is_some() {
                GenerationState::Active
            } else {
                GenerationState::Failed
            };
        }
    }

    pub fn active_snapshot(&self) -> Option<ProxySnapshot> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .active
            .clone()
    }

    pub fn active_managed_tls_fallback_ready(&self) -> Option<bool> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .active
            .as_ref()
            .and_then(|snapshot| snapshot.managed_tls_fallback_ready)
    }

    pub fn active_managed_tls_fallback_reason(&self) -> Option<String> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .active
            .as_ref()
            .and_then(|snapshot| snapshot.managed_tls_fallback_reason.clone())
    }

    /// Reads readiness and reason from one active generation under one lock.
    pub fn active_managed_tls_fallback(&self) -> Option<(bool, Option<String>)> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .active
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .managed_tls_fallback_ready
                    .map(|ready| (ready, snapshot.managed_tls_fallback_reason.clone()))
            })
    }

    pub fn prepared_snapshot(&self) -> Option<ProxySnapshot> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .prepared
            .clone()
    }

    pub fn last_successful_snapshot(&self) -> Option<ProxySnapshot> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .last_successful
            .clone()
    }

    /// Bounded startup warning describing a persisted snapshot that was ignored.
    /// A missing, unreadable, undecodable or unvalidatable file is diagnostic state,
    /// never a reason to refuse to serve.
    pub fn persisted_snapshot_warning(&self) -> Option<&str> {
        self.persisted_snapshot_warning.as_deref()
    }

    pub fn previous_snapshot(&self) -> Option<ProxySnapshot> {
        self.inner
            .read()
            .expect("generation lock poisoned")
            .previous
            .clone()
    }

    pub fn drain(&self) -> Option<u64> {
        let mut inner = self.inner.write().expect("generation lock poisoned");
        if inner.active.is_some() {
            inner.state = GenerationState::Draining;
        }
        inner.active.as_ref().map(|snapshot| snapshot.generation)
    }

    pub fn stop(&self) -> Option<u64> {
        let mut inner = self.inner.write().expect("generation lock poisoned");
        let generation = inner.active.as_ref().map(|snapshot| snapshot.generation);
        if generation.is_some() {
            inner.state = GenerationState::Stopped;
        }
        generation
    }

    pub fn rollback(&self, expected_generation: u64) -> Result<u64, String> {
        let mut inner = self.inner.write().expect("generation lock poisoned");
        let active = inner
            .active
            .as_ref()
            .ok_or_else(|| "no active generation to rollback".to_string())?;
        if active.generation != expected_generation {
            return Err(format!(
                "rollback generation mismatch: active={}, expected={expected_generation}",
                active.generation
            ));
        }
        let previous = inner
            .previous
            .as_ref()
            .cloned()
            .ok_or_else(|| "no previous successful generation".to_string())?;
        if let Some(path) = self.persistence_path.as_deref() {
            persist_snapshot(path, &previous)?;
        }
        let generation = previous.generation;
        inner.previous.take();
        inner.last_successful = Some(previous.clone());
        inner.active = Some(previous);
        inner.state = GenerationState::Active;
        Ok(generation)
    }
}

fn persist_snapshot(path: &Path, snapshot: &ProxySnapshot) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "persisted snapshot has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|error| format!("create snapshot directory: {error}"))?;
    let mut directory_permissions = fs::metadata(parent)
        .map_err(|error| format!("stat snapshot directory: {error}"))?
        .permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        directory_permissions.set_mode(0o700);
    }
    fs::set_permissions(parent, directory_permissions)
        .map_err(|error| format!("protect snapshot directory: {error}"))?;
    let temporary = path.with_extension("tmp");
    fs::write(
        &temporary,
        serde_json::to_vec(snapshot)
            .map_err(|error| format!("encode persisted snapshot: {error}"))?,
    )
    .map_err(|error| format!("write persisted snapshot: {error}"))?;
    let mut permissions = fs::metadata(&temporary)
        .map_err(|error| format!("stat persisted snapshot: {error}"))?
        .permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o600);
    }
    fs::set_permissions(&temporary, permissions)
        .map_err(|error| format!("protect persisted snapshot: {error}"))?;
    fs::rename(&temporary, path).map_err(|error| format!("commit persisted snapshot: {error}"))
}

/// Bound on the startup warning retained for a rejected persisted snapshot.
const PERSISTED_SNAPSHOT_WARNING_LIMIT: usize = 240;

/// Loads the diagnostic persisted snapshot. It is never required to serve, so every
/// read, decode or validate failure degrades to no last-successful snapshot plus a
/// bounded startup warning; the file itself stays untouched for the next persist.
fn load_persisted_snapshot(path: &Path) -> (Option<ProxySnapshot>, Option<String>) {
    match fs::read(path) {
        Ok(bytes) => match parse_persisted_snapshot(&bytes) {
            Ok(snapshot) => (Some(snapshot), None),
            Err(error) => (
                None,
                Some(bounded_warning(format!(
                    "persisted snapshot ignored: {error}"
                ))),
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => (
            None,
            Some(bounded_warning(format!(
                "persisted snapshot ignored: read persisted snapshot: {error}"
            ))),
        ),
    }
}

fn parse_persisted_snapshot(bytes: &[u8]) -> Result<ProxySnapshot, String> {
    let snapshot: ProxySnapshot = serde_json::from_slice(bytes)
        .map_err(|error| format!("decode persisted snapshot: {error}"))?;
    snapshot.validate()?;
    Ok(snapshot)
}

fn bounded_warning(warning: String) -> String {
    if warning.chars().count() <= PERSISTED_SNAPSHOT_WARNING_LIMIT {
        return warning;
    }
    let mut warning = warning
        .chars()
        .take(PERSISTED_SNAPSHOT_WARNING_LIMIT)
        .collect::<String>();
    warning.push_str("...");
    warning
}
impl Default for GenerationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxySnapshot {
    pub fn validate_reality_tls_targets(&self) -> Result<(), String> {
        for listener in &self.listeners {
            let ListenerSnapshot::VlessXhttp {
                reality,
                reality_tls_target,
                ..
            } = listener
            else {
                continue;
            };
            if let Some(target) = reality_tls_target
                && (!target.ip().is_loopback()
                    || target.port() == 0
                    || reality.dest.parse::<std::net::SocketAddr>().ok() != Some(*target)
                    || self.listeners.iter().any(|ingress| {
                        ingress
                            .bind()
                            .parse::<std::net::SocketAddr>()
                            .is_ok_and(|bind| bind.port() == target.port())
                    }))
            {
                return Err("invalid managed REALITY TLS target".into());
            }
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.protocol_version != CONTROL_PROTOCOL_VERSION {
            return Err(format!(
                "unsupported snapshot protocol version: {}",
                self.protocol_version
            ));
        }
        if self.generation == 0 {
            return Err("generation must be non-zero".into());
        }
        self.validate_reality_tls_targets()?;
        let mut binds = BTreeSet::new();
        for listener in &self.listeners {
            if listener.bind().parse::<std::net::SocketAddr>().is_err() {
                return Err(format!("invalid listener bind: {}", listener.bind()));
            }
            for transport in listener.transports() {
                if !binds.insert((*transport, listener.bind())) {
                    return Err(format!(
                        "duplicate {transport} listener bind: {}",
                        listener.bind()
                    ));
                }
            }
            match listener {
                ListenerSnapshot::VlessXhttp {
                    path,
                    reality,
                    xmux,
                    fallbacks,
                    ..
                } => {
                    if !path.starts_with('/') {
                        return Err(format!("listener path must start with '/': {path}"));
                    }
                    if xmux.h_keep_alive_period < -1 {
                        return Err("XMUX h_keep_alive_period must be -1 or non-negative".into());
                    }
                    if reality.server_names.is_empty() || reality.short_ids.is_empty() {
                        return Err("REALITY server_names and short_ids must not be empty".into());
                    }
                    if reality.short_ids.iter().any(|short_id| {
                        short_id.len() != 16
                            || !short_id.bytes().all(|byte| byte.is_ascii_hexdigit())
                    }) {
                        return Err("REALITY short_id must be 16 hexadecimal characters".into());
                    }
                    reality.private_key_bytes()?;
                    reality.short_id_bytes()?;
                    reality.validate_dest()?;
                    for fallback in fallbacks {
                        let target = crate::fallback::FallbackTarget::parse(&fallback.target)?;
                        let authorities = fallback
                            .authorities
                            .iter()
                            .cloned()
                            .collect::<BTreeSet<_>>();
                        if !target.is_allowed(&authorities) {
                            return Err(format!(
                                "fallback target authority is not allowlisted: {}",
                                target.authority
                            ));
                        }
                    }
                }
                ListenerSnapshot::Ss2022 {
                    endpoint_id,
                    method,
                    server_psk_b64,
                    ..
                } => {
                    if endpoint_id.is_empty() {
                        return Err("SS2022 listener requires an endpoint_id".into());
                    }
                    if method != METHOD_2022_BLAKE3_AES_128_GCM {
                        return Err(format!("unsupported SS2022 method: {method}"));
                    }
                    decode_psk_b64(server_psk_b64)?;
                }
                ListenerSnapshot::Hysteria2 {
                    endpoint_id,
                    cert_path,
                    key_path,
                    cert_pin_sha256,
                    obfs_password,
                    bandwidth,
                    congestion,
                    masquerade,
                    hop_range,
                    udp_enabled,
                    quic,
                    ..
                } => {
                    if endpoint_id.is_empty() {
                        return Err("Hysteria2 listener requires an endpoint_id".into());
                    }
                    for (label, path) in [("cert_path", cert_path), ("key_path", key_path)] {
                        if path.is_empty() || !Path::new(path).is_absolute() {
                            return Err(format!("Hysteria2 {label} must be an absolute path"));
                        }
                    }
                    if let Some(pin) = cert_pin_sha256
                        && (pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()))
                    {
                        return Err(
                            "Hysteria2 cert_pin_sha256 must be 64 hexadecimal characters".into(),
                        );
                    }
                    if let Some(password) = obfs_password
                        && (password.is_empty() || password.len() > 256)
                    {
                        return Err("Hysteria2 obfs_password must be 1..=256 bytes".into());
                    }
                    match (congestion, bandwidth) {
                        (Hysteria2CongestionSnapshot::Brutal, Some(bandwidth))
                            if bandwidth.up_mbps > 0 && bandwidth.down_mbps > 0 => {}
                        (Hysteria2CongestionSnapshot::Brutal, _) => {
                            return Err(
                                "Hysteria2 Brutal congestion requires positive up/down bandwidth"
                                    .into(),
                            );
                        }
                        (Hysteria2CongestionSnapshot::Bbr, None) => {}
                        (Hysteria2CongestionSnapshot::Bbr, Some(_)) => {
                            return Err(
                                "Hysteria2 BBR congestion must not carry bandwidth settings".into(),
                            );
                        }
                    }
                    match masquerade {
                        Hysteria2MasqueradeSnapshot::Proxy { url } => {
                            if !crate::hysteria2::snapshot::valid_proxy_url(url) {
                                return Err("Hysteria2 masquerade proxy URL is invalid".into());
                            }
                        }
                        Hysteria2MasqueradeSnapshot::File { dir } => {
                            if dir.is_empty() {
                                return Err(
                                    "Hysteria2 masquerade file dir must not be empty".into()
                                );
                            }
                        }
                        Hysteria2MasqueradeSnapshot::String { content, status } => {
                            if content.len() > 4096 {
                                return Err("Hysteria2 masquerade string exceeds 4096 bytes".into());
                            }
                            if !(200..=599).contains(status) || *status == AUTH_OK_STATUS {
                                return Err(concat!(
                                    "Hysteria2 masquerade string status must be ",
                                    "200..=599 and not 233"
                                )
                                .into());
                            }
                        }
                        Hysteria2MasqueradeSnapshot::NotFound => {}
                    }
                    if let Some(range) = hop_range
                        && (range.start > range.end
                            || range.start < 1024
                            || range.end - range.start >= HYSTERIA2_MAX_HOP_PORTS)
                    {
                        return Err("Hysteria2 hop range is invalid".into());
                    }
                    if !*udp_enabled {
                        return Err("Hysteria2 UDP relay must stay enabled".into());
                    }
                    if quic.stream_receive_window < 16_384
                        || quic.connection_receive_window < 16_384
                        || quic.max_idle_timeout_secs == 0
                        || quic.max_incoming_streams == 0
                    {
                        return Err("Hysteria2 QUIC tuning parameters are invalid".into());
                    }
                }
            }
        }
        crate::control_vlan::validate_virtual_lans(
            &self.cluster_id,
            &self.node_id,
            &self.virtual_lans,
        )?;
        // Membership identity is optional as a whole (older XP builds omit it). A snapshot
        // without it must still carry a VLESS UUID per user, because VLESS authorization is
        // snapshot-wide. A snapshot that carries memberships instead scopes credentials to
        // the listener each membership names: a VLESS UUID exactly for VLESS members and an
        // SS2022 user PSK exactly for SS2022 members. Publishing either credential beyond
        // those memberships is what would widen authorization.
        if self.memberships.is_empty() {
            // Hysteria2 derives its authorization table only from memberships.
            // An empty table is valid: its listeners bind but cannot authorize anyone.
            for user in &self.users {
                uuid::Uuid::parse_str(&user.uuid)
                    .map_err(|_| format!("invalid VLESS UUID: {}", user.uuid))?;
            }
            return Ok(());
        }
        // Every membership must name a published user and a published listener endpoint.
        let endpoints = self
            .listeners
            .iter()
            .map(ListenerSnapshot::endpoint_id)
            .filter(|endpoint_id| !endpoint_id.is_empty())
            .collect::<BTreeSet<_>>();
        let users = self
            .users
            .iter()
            .map(|user| user.user_id.as_str())
            .filter(|user_id| !user_id.is_empty())
            .collect::<BTreeSet<_>>();
        let ss_endpoints = self
            .listeners
            .iter()
            .filter(|listener| matches!(listener, ListenerSnapshot::Ss2022 { .. }))
            .map(ListenerSnapshot::endpoint_id)
            .collect::<BTreeSet<_>>();
        let vless_endpoints = self
            .listeners
            .iter()
            .filter(|listener| matches!(listener, ListenerSnapshot::VlessXhttp { .. }))
            .map(ListenerSnapshot::endpoint_id)
            .filter(|endpoint_id| !endpoint_id.is_empty())
            .collect::<BTreeSet<_>>();
        let hysteria2_endpoints = self
            .listeners
            .iter()
            .filter(|listener| matches!(listener, ListenerSnapshot::Hysteria2 { .. }))
            .map(ListenerSnapshot::endpoint_id)
            .collect::<BTreeSet<_>>();
        let mut seen = BTreeSet::new();
        let mut vless_users = BTreeSet::new();
        let mut hysteria2_users = BTreeSet::new();
        for membership in &self.memberships {
            if !endpoints.contains(membership.endpoint_id.as_str()) {
                return Err(format!(
                    "membership names an unpublished endpoint: {}",
                    membership.endpoint_id
                ));
            }
            if !users.contains(membership.user_id.as_str()) {
                return Err(format!(
                    "membership names an unpublished user: {}",
                    membership.user_id
                ));
            }
            if ss_endpoints.contains(membership.endpoint_id.as_str()) {
                let psk = self
                    .users
                    .iter()
                    .find(|user| user.user_id == membership.user_id)
                    .and_then(|user| user.ss2022_psk_b64.as_deref())
                    .ok_or_else(|| {
                        format!("SS2022 membership has no user PSK: {}", membership.user_id)
                    })?;
                decode_psk_b64(psk)?;
            }
            if vless_endpoints.contains(membership.endpoint_id.as_str()) {
                vless_users.insert(membership.user_id.as_str());
            }
            if hysteria2_endpoints.contains(membership.endpoint_id.as_str()) {
                let password = self
                    .users
                    .iter()
                    .find(|user| user.user_id == membership.user_id)
                    .and_then(|user| user.hysteria2_password.as_deref())
                    .ok_or_else(|| {
                        format!(
                            "Hysteria2 membership has no user password: {}",
                            membership.user_id
                        )
                    })?;
                if password.is_empty() || password.len() > 256 {
                    return Err(format!(
                        "Hysteria2 user password is invalid: {}",
                        membership.user_id
                    ));
                }
                hysteria2_users.insert(membership.user_id.as_str());
            }
            if !seen.insert((membership.user_id.as_str(), membership.endpoint_id.as_str())) {
                return Err(format!(
                    "duplicate membership: {}::{}",
                    membership.user_id, membership.endpoint_id
                ));
            }
        }
        for user in &self.users {
            if let Some(password) = &user.hysteria2_password
                && (password.is_empty() || password.len() > 256)
            {
                return Err(format!(
                    "Hysteria2 user password is invalid: {}",
                    user.user_id
                ));
            }
            if user.uuid.is_empty() {
                if vless_users.contains(user.user_id.as_str()) {
                    return Err(format!(
                        "VLESS membership requires a user UUID: {}",
                        user.user_id
                    ));
                }
                continue;
            }
            uuid::Uuid::parse_str(&user.uuid)
                .map_err(|_| format!("invalid VLESS UUID: {}", user.uuid))?;
        }
        for user_id in hysteria2_users {
            let user = self
                .users
                .iter()
                .find(|user| user.user_id == user_id)
                .expect("membership user was validated");
            if user.hysteria2_password.is_none() {
                return Err(format!(
                    "Hysteria2 membership requires a user password: {user_id}"
                ));
            }
        }
        Ok(())
    }
    /// Whether every listener/user carries membership identity.
    pub fn has_membership_identity(&self) -> bool {
        !self.memberships.is_empty()
            && self
                .listeners
                .iter()
                .all(|listener| !listener.endpoint_id().is_empty())
            && self.users.iter().all(|user| !user.user_id.is_empty())
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod control_tests;
