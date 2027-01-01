//! Reader compatibility for a downgrade to a build without Hysteria2.
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, ErrorKind},
    path::Path,
    time::Duration,
};

use anyhow::Context;
use openraft::async_runtime::WatchReceiver as _;
use serde::Deserialize;

use crate::domain::EndpointKind;

use super::storage::StorePaths;

#[derive(Deserialize)]
struct Endpoint {
    kind: EndpointKind,
}

impl Endpoint {
    fn is_hysteria2(&self) -> bool {
        self.kind == EndpointKind::Hysteria2
    }
}

#[derive(Deserialize)]
struct State {
    #[serde(default)]
    endpoints: BTreeMap<String, Endpoint>,
    #[serde(default)]
    user_auto_assign_endpoint_kinds: BTreeMap<String, Vec<EndpointKind>>,
}

impl State {
    fn has_hysteria2(&self) -> bool {
        self.endpoints.values().any(Endpoint::is_hysteria2)
            || self
                .user_auto_assign_endpoint_kinds
                .values()
                .any(|kinds| kinds.contains(&EndpointKind::Hysteria2))
    }
}

#[derive(Deserialize)]
struct Index {
    index: u64,
}

#[derive(Deserialize)]
struct Snapshot {
    state: State,
    last_log_id: Option<Index>,
}

#[derive(Deserialize)]
struct Wal {
    #[serde(rename = "entries", deserialize_with = "latest_hysteria2_entry")]
    latest_hysteria2_entry: Option<u64>,
}

#[derive(Deserialize)]
struct WalEntry {
    log_id: Index,
    payload: serde_json::Value,
}

fn latest_hysteria2_entry<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    struct Latest;
    impl<'de> serde::de::Visitor<'de> for Latest {
        type Value = Option<u64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a Raft WAL entry array")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut entries: A,
        ) -> Result<Self::Value, A::Error> {
            let mut latest = None;
            while let Some(entry) = entries.next_element::<WalEntry>()? {
                let contains_hysteria2 = entry
                    .payload
                    .get("Normal")
                    .is_some_and(contains_hysteria2_kind);
                if contains_hysteria2 {
                    latest = latest.max(Some(entry.log_id.index));
                }
            }
            Ok(latest)
        }
    }
    deserializer.deserialize_seq(Latest)
}

fn contains_hysteria2_kind(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(fields) => fields.iter().any(|(key, value)| {
            let endpoint_kind_field =
                key == "kind" || key == "endpoint_kind" || key.ends_with("_kinds");
            let endpoint_kind_field = endpoint_kind_field || key.ends_with("_kind");
            (endpoint_kind_field
                && (value == "hysteria2"
                    || value
                        .as_array()
                        .is_some_and(|values| values.iter().any(|value| value == "hysteria2"))))
                || contains_hysteria2_kind(value)
        }),
        serde_json::Value::Array(values) => values.iter().any(contains_hysteria2_kind),
        _ => false,
    }
}

#[derive(Debug)]
pub(crate) struct Hysteria2Residue {
    pub(crate) live: bool,
    snapshot: Option<u64>,
    log: Option<u64>,
}

impl Hysteria2Residue {
    pub(crate) fn is_clear(&self) -> bool {
        !self.live && self.snapshot.is_none() && self.log.is_none()
    }
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("read Raft compatibility state at {}", path.display()))
            .map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("open {}", path.display())),
    }
}

pub(crate) fn inspect(data_dir: &Path) -> anyhow::Result<Hysteria2Residue> {
    let paths = StorePaths::new(data_dir);
    let live = crate::state::history_storage::read_desired_state_for_downgrade(data_dir)?
        .map(|bytes| serde_json::from_slice::<State>(&bytes))
        .transpose()
        .context("read persisted DesiredState")?
        .is_some_and(|state| state.has_hysteria2());
    let snapshot = match read::<Snapshot>(&paths.snapshot_data_json)? {
        Some(snapshot) if snapshot.state.has_hysteria2() => Some(
            snapshot
                .last_log_id
                .context("Hysteria2 snapshot has no log index")?
                .index,
        ),
        _ => None,
    };
    let log = read::<Wal>(&paths.wal_json)?.and_then(|wal| wal.latest_hysteria2_entry);
    Ok(Hysteria2Residue {
        live,
        snapshot,
        log,
    })
}

pub(crate) async fn inspect_async(data_dir: &Path) -> anyhow::Result<Hysteria2Residue> {
    let data_dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || inspect(&data_dir)).await?
}

/// Let the running Raft instance compact only entries covered by a durable,
/// newer snapshot. Do not rewrite entries or change any DesiredState.
pub(crate) async fn prepare(
    raft: &crate::raft::types::Raft,
    data_dir: &Path,
    residue: Hysteria2Residue,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !residue.live,
        "remove Hysteria2 endpoints and automatic assignments first"
    );
    if residue.is_clear() {
        return Ok(());
    }
    let applied = raft
        .metrics()
        .borrow_watched()
        .last_applied
        .context("Raft state is not applied")?;
    let index = applied
        .index
        .max(residue.log.unwrap_or(0))
        .max(residue.snapshot.map_or(0, |index| index.saturating_add(1)));
    let wait = raft.wait(Some(Duration::from_secs(8)));
    raft.trigger().snapshot().await?;
    wait.metrics(
        |metrics| metrics.snapshot.is_some_and(|log_id| log_id.index >= index),
        "Raft snapshot covering Hysteria2 history",
    )
    .await?;
    if let Some(index) = residue.log {
        raft.trigger().purge_log(index).await?;
        wait.metrics(
            |metrics| metrics.purged.is_some_and(|log_id| log_id.index >= index),
            "Raft purge covering Hysteria2 history",
        )
        .await?;
    }
    anyhow::ensure!(
        inspect_async(data_dir).await?.is_clear(),
        "Hysteria2 history remains"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_hysteria2_in_snapshot_and_cas_history_after_deletion() {
        let root = tempfile::tempdir().unwrap();
        let paths = StorePaths::new(root.path());
        paths.ensure_dirs().unwrap();
        let endpoint = json!({"kind": "hysteria2"});
        let legacy = json!({"kind": "ss2022_2022_blake3_aes_128_gcm"});
        let write = |path: &Path, json: serde_json::Value| {
            std::fs::write(path, json.to_string()).unwrap();
        };
        write(
            &root.path().join("state.json"),
            json!({"endpoints": {"ss": legacy}}),
        );
        write(
            &paths.snapshot_data_json,
            json!({
                "state": {"endpoints": {"hy2": endpoint}},
                "last_log_id": {"index": 8}
            }),
        );
        write(
            &paths.wal_json,
            json!({"entries": [
                {"log_id": {"index": 9}, "payload": {"Normal": {
                    "type": "upsert_endpoint", "endpoint": legacy, "expected": endpoint
                }}},
                {"log_id": {"index": 10}, "payload": {"Normal": {"type": "delete_endpoint"}}}
            ]}),
        );
        let dirty = inspect(root.path()).unwrap();
        assert!(!dirty.is_clear());
        assert!(!dirty.live);
        assert_eq!((dirty.snapshot, dirty.log), (Some(8), Some(9)));

        write(
            &paths.snapshot_data_json,
            json!({
                "state": {"endpoints": {"ss": legacy}},
                "last_log_id": {"index": 10}
            }),
        );
        write(
            &paths.wal_json,
            json!({"entries": [
                {"log_id": {"index": 10}, "payload": {"Normal": {"type": "delete_endpoint"}}}
            ]}),
        );
        assert!(inspect(root.path()).unwrap().is_clear());
        write(
            &root.path().join("state.json"),
            json!({"endpoints": {"hy2": endpoint}}),
        );
        assert!(inspect(root.path()).unwrap().live);
    }

    #[test]
    fn scans_endpoint_kinds_in_all_raft_command_payloads() {
        let endpoint_ids = json!({
            "Normal": {
                "type": "set_user_auto_assign_endpoint_kinds",
                "endpoint_kinds": ["vless_reality_vision_tcp", "hysteria2"]
            }
        });
        assert!(contains_hysteria2_kind(&endpoint_ids["Normal"]));
        let assignment_wal = json!({"entries": [{
            "log_id": {"index": 44},
            "payload": endpoint_ids
        }]});
        assert_eq!(
            serde_json::from_value::<Wal>(assignment_wal)
                .unwrap()
                .latest_hysteria2_entry,
            Some(44)
        );

        let profile = json!({
            "Normal": {
                "type": "set_user_mihomo_profile",
                "profile": { "endpoint_kinds": ["hysteria2"] }
            }
        });
        assert!(contains_hysteria2_kind(&profile["Normal"]));
        let profile_wal = json!({"entries": [{
            "log_id": {"index": 45},
            "payload": profile
        }]});
        assert_eq!(
            serde_json::from_value::<Wal>(profile_wal)
                .unwrap()
                .latest_hysteria2_entry,
            Some(45)
        );

        let ordinary = json!({
            "Normal": { "type": "set_user_global_weight", "weight": 100 }
        });
        assert!(!contains_hysteria2_kind(&ordinary["Normal"]));
    }

    #[test]
    fn reads_current_sqlite_state_not_the_legacy_backup() {
        use crate::state::history_storage::{HistoryStorage, STATE_KEY};

        let root = tempfile::tempdir().unwrap();
        let database = HistoryStorage::open(root.path());
        let legacy = root.path().join("state.json");
        let active = br#"{"endpoints":{"hy2":{"kind":"hysteria2"}}}"#;
        std::fs::write(&legacy, b"{}").unwrap();
        database.write(STATE_KEY, active).unwrap();
        assert!(inspect(root.path()).unwrap().live);
        database.write(STATE_KEY, b"{}").unwrap();
        std::fs::write(legacy, active).unwrap();
        assert!(inspect(root.path()).unwrap().is_clear());
        database
            .write(
                STATE_KEY,
                br#"{"user_auto_assign_endpoint_kinds":{"user":["hysteria2"]}}"#,
            )
            .unwrap();
        assert!(inspect(root.path()).unwrap().live);
    }
}
