//! Bounded, process-local log of the clients that pulled their projection (ADR 0053).
//!
//! A device id is a label a client volunteers, not a credential, so this registry grants
//! nothing: it answers "which devices pulled, and when did each last succeed". It is
//! deliberately not persisted, because the projection store is Raft state and every device
//! reports again on its next pull.

use super::*;
use std::sync::{Mutex, OnceLock};

/// One user cannot flood the log with ids, and the process cannot grow it without bound.
const MAX_PER_USER: usize = 32;
const MAX_TOTAL: usize = 4096;
/// A device that has not pulled for this long is forgotten even while its user is active.
const RETENTION_DAYS: i64 = 30;

/// The log stores what a client volunteers, so it also bounds it: one user's pull must not be
/// able to turn this registry into a memory amplifier.
const MAX_DEVICE_ID: usize = 64;
const MAX_VERSION: usize = 32;

#[derive(Debug, Clone, Serialize)]
pub(super) struct ClientDevice {
    pub device_id: String,
    pub version: String,
    pub first_seen_at: String,
    pub last_success_at: String,
}

#[derive(Debug, Clone)]
struct Entry {
    version: String,
    first_seen_unix: i64,
    last_success_unix: i64,
}

#[derive(Debug, Default)]
struct Registry {
    users: BTreeMap<String, BTreeMap<String, Entry>>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

/// Records one successful pull.
pub(super) fn record(user_id: &str, device_id: &str, version: &str) {
    let device_id: String = device_id.chars().take(MAX_DEVICE_ID).collect();
    let version: String = version.chars().take(MAX_VERSION).collect();
    let now = Utc::now().timestamp();
    let mut registry = registry().lock().expect("client device registry poisoned");
    registry.prune(now);
    let devices = registry.users.entry(user_id.to_string()).or_default();
    match devices.get_mut(&device_id) {
        Some(entry) => {
            entry.version = version;
            entry.last_success_unix = now;
        }
        None => {
            if devices.len() >= MAX_PER_USER
                && let Some(oldest) = devices
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_success_unix)
                    .map(|(id, _)| id.clone())
            {
                devices.remove(&oldest);
            }
            devices.insert(
                device_id,
                Entry {
                    version,
                    first_seen_unix: now,
                    last_success_unix: now,
                },
            );
        }
    }
    registry.enforce_total();
}

/// The devices one user pulled from, most recently seen first.
pub(super) fn list(user_id: &str) -> Vec<ClientDevice> {
    let mut registry = registry().lock().expect("client device registry poisoned");
    registry.prune(Utc::now().timestamp());
    let Some(devices) = registry.users.get(user_id) else {
        return Vec::new();
    };
    let mut items: Vec<ClientDevice> = devices
        .iter()
        .map(|(device_id, entry)| ClientDevice {
            device_id: device_id.clone(),
            version: entry.version.clone(),
            first_seen_at: stamp(entry.first_seen_unix),
            last_success_at: stamp(entry.last_success_unix),
        })
        .collect();
    items.sort_by(|a, b| b.last_success_at.cmp(&a.last_success_at));
    items
}

impl Registry {
    fn prune(&mut self, now: i64) {
        let cutoff = now - RETENTION_DAYS * 86_400;
        self.users.retain(|_, devices| {
            devices.retain(|_, entry| entry.last_success_unix >= cutoff);
            !devices.is_empty()
        });
    }

    fn enforce_total(&mut self) {
        while self.total() > MAX_TOTAL {
            let Some((user_id, device_id)) = self.oldest() else {
                return;
            };
            if let Some(devices) = self.users.get_mut(&user_id) {
                devices.remove(&device_id);
                if devices.is_empty() {
                    self.users.remove(&user_id);
                }
            }
        }
    }

    fn total(&self) -> usize {
        self.users.values().map(BTreeMap::len).sum()
    }

    fn oldest(&self) -> Option<(String, String)> {
        self.users
            .iter()
            .flat_map(|(user_id, devices)| {
                devices
                    .iter()
                    .map(move |(device_id, entry)| (user_id, device_id, entry.last_success_unix))
            })
            .min_by_key(|(_, _, last_success)| *last_success)
            .map(|(user_id, device_id, _)| (user_id.clone(), device_id.clone()))
    }
}

fn stamp(unix: i64) -> String {
    DateTime::<Utc>::from_timestamp(unix, 0)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// GET /api/admin/users/{user_id}/devices: who pulled this user's projection, and when.
pub(super) async fn admin_list_user_devices(
    Extension(state): Extension<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    // An unknown user is a 404, not an empty list: a typo must not read as "no devices".
    let known = state.store.lock().await.get_user(&user_id).is_some();
    if !known {
        return Err(ApiError::not_found("not found"));
    }
    Ok(Json(
        json!({ "user_id": user_id, "devices": list(&user_id) }),
    ))
}
