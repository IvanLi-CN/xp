//! Reader compatibility for a downgrade to a build without Virtual LAN support.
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

use super::storage::StorePaths;

const VIRTUAL_LAN_COMMAND_TYPES: &[&str] = &[
    "create_virtual_lan",
    "patch_virtual_lan",
    "delete_virtual_lan",
    "create_virtual_lan_peer",
    "patch_virtual_lan_peer",
    "delete_virtual_lan_peer",
    "revoke_virtual_lan_peer_key",
];

#[derive(Deserialize)]
struct State {
    #[serde(default)]
    virtual_lans: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    virtual_lan_peers: BTreeMap<String, serde_json::Value>,
}

impl State {
    fn has_virtual_lan(&self) -> bool {
        !self.virtual_lans.is_empty() || !self.virtual_lan_peers.is_empty()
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
    #[serde(rename = "entries", deserialize_with = "latest_virtual_lan_entry")]
    latest_virtual_lan_entry: Option<u64>,
}

#[derive(Deserialize)]
struct WalEntry {
    log_id: Index,
    payload: serde_json::Value,
}

fn latest_virtual_lan_entry<'de, D: serde::Deserializer<'de>>(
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
                let is_vlan = entry
                    .payload
                    .get("Normal")
                    .and_then(|v| v.get("type"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|t| VIRTUAL_LAN_COMMAND_TYPES.contains(&t));
                if is_vlan {
                    latest = latest.max(Some(entry.log_id.index));
                }
            }
            Ok(latest)
        }
    }
    deserializer.deserialize_seq(Latest)
}

#[derive(Debug)]
pub(crate) struct VirtualLanResidue {
    pub(crate) live: bool,
    pub(crate) snapshot: Option<u64>,
    pub(crate) log: Option<u64>,
}

impl VirtualLanResidue {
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

pub(crate) fn inspect(data_dir: &Path) -> anyhow::Result<VirtualLanResidue> {
    let paths = StorePaths::new(data_dir);
    let live = crate::state::history_storage::read_desired_state_for_downgrade(data_dir)?
        .map(|bytes| serde_json::from_slice::<State>(&bytes))
        .transpose()
        .context("read persisted DesiredState")?
        .is_some_and(|state| state.has_virtual_lan());
    let snapshot = match read::<Snapshot>(&paths.snapshot_data_json)? {
        Some(snapshot) if snapshot.state.has_virtual_lan() => Some(
            snapshot
                .last_log_id
                .context("Virtual LAN snapshot has no log index")?
                .index,
        ),
        _ => None,
    };
    let log = read::<Wal>(&paths.wal_json)?.and_then(|wal| wal.latest_virtual_lan_entry);
    Ok(VirtualLanResidue {
        live,
        snapshot,
        log,
    })
}

pub(crate) async fn inspect_async(data_dir: &Path) -> anyhow::Result<VirtualLanResidue> {
    let data_dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || inspect(&data_dir)).await?
}

/// Compacts only Raft entries covered by a durable newer snapshot without rewriting state.
pub(crate) async fn prepare(
    raft: &crate::raft::types::Raft,
    data_dir: &Path,
    residue: VirtualLanResidue,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !residue.live,
        "remove Virtual LANs and peers before downgrading"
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
        "Raft snapshot covering Virtual LAN history",
    )
    .await?;
    if let Some(index) = residue.log {
        raft.trigger().purge_log(index).await?;
        wait.metrics(
            |metrics| metrics.purged.is_some_and(|log_id| log_id.index >= index),
            "Raft purge covering Virtual LAN history",
        )
        .await?;
    }
    anyhow::ensure!(
        inspect_async(data_dir).await?.is_clear(),
        "Virtual LAN history remains"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_virtual_lan_in_live_snapshot_and_wal() {
        let root = tempfile::tempdir().unwrap();
        let paths = StorePaths::new(root.path());
        paths.ensure_dirs().unwrap();
        let write = |path: &Path, val: serde_json::Value| {
            std::fs::write(path, val.to_string()).unwrap();
        };
        write(&root.path().join("state.json"), json!({}));
        assert!(inspect(root.path()).unwrap().is_clear());

        write(
            &root.path().join("state.json"),
            json!({"virtual_lans": {"home": {"vlan_id": "home"}}}),
        );
        let live_dirty = inspect(root.path()).unwrap();
        assert!(live_dirty.live);
        assert!(!live_dirty.is_clear());

        write(&root.path().join("state.json"), json!({}));
        write(
            &paths.snapshot_data_json,
            json!({
                "state": {"virtual_lan_peers": {"p1": {"peer_id": "p1"}}},
                "last_log_id": {"index": 12}
            }),
        );
        write(
            &paths.wal_json,
            json!({"entries": [
                {"log_id": {"index": 13}, "payload": {"Normal": {
                    "type": "delete_virtual_lan", "vlan_id": "home"
                }}},
                {"log_id": {"index": 14}, "payload": {"Normal": {"type": "delete_endpoint"}}}
            ]}),
        );
        let dirty = inspect(root.path()).unwrap();
        assert!(!dirty.live);
        assert_eq!(dirty.snapshot, Some(12));
        assert_eq!(dirty.log, Some(13));
        assert!(!dirty.is_clear());
    }
}
