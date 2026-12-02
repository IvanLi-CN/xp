use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tracing::warn;

use chrono::{DateTime, SecondsFormat, Utc};

use super::{
    MAX_BUCKETS, MAX_EVENTS, MeshPeerTelemetry, MeshTelemetryBucket, MeshTelemetryEvent,
    PersistedTelemetry,
};

/// Compact once the appended deltas exceed this many bytes. A compaction rewrites the snapshot
/// once, so the amortized write amplification stays near `1 + snapshot/journal`.
pub(super) const JOURNAL_COMPACT_BYTES: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct TelemetryDelta {
    schema_version: u32,
    revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    peers: Vec<MeshPeerTelemetry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    buckets: Vec<BucketDelta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    events: Vec<MeshTelemetryEvent>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct BucketDelta {
    peer_id: String,
    bucket: MeshTelemetryBucket,
}

fn journal_path(snapshot: &Path) -> PathBuf {
    snapshot.with_extension("journal.jsonl")
}

fn journal_len(snapshot: &Path) -> u64 {
    fs::metadata(journal_path(snapshot))
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

pub(super) fn truncate(snapshot: &Path) -> anyhow::Result<()> {
    let path = journal_path(snapshot);
    if path.exists() {
        fs::write(path, b"")?;
    }
    Ok(())
}

/// Append the difference between `persisted` and `last` as one journal line, then advance `last`.
/// A failed append leaves `last` untouched, so the next flush retries the same delta.
pub(super) fn append_changes(
    snapshot: &Path,
    persisted: &PersistedTelemetry,
    last: &mut PersistedTelemetry,
) -> anyhow::Result<u64> {
    let delta = build_delta(persisted, last);
    if delta.is_empty() {
        return Ok(journal_len(snapshot));
    }
    let path = journal_path(snapshot);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_vec(&delta)?;
    line.push(b'\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(&line)?;
    file.sync_data()?;
    let len = file.metadata()?.len();
    drop(file);
    apply_delta(last, delta);
    Ok(len)
}

/// Apply one already-delta journaled change to the in-memory state.
pub(super) fn apply_delta(persisted: &mut PersistedTelemetry, delta: TelemetryDelta) {
    for metadata in delta.peers {
        match persisted.peers.get_mut(&metadata.peer_id) {
            Some(peer) => {
                let buckets = std::mem::take(&mut peer.buckets);
                *peer = metadata;
                peer.buckets = buckets;
            }
            None => {
                let peer_id = metadata.peer_id.clone();
                persisted.peers.insert(peer_id, metadata);
            }
        }
    }
    for change in delta.buckets {
        if let Some(peer) = persisted.peers.get_mut(&change.peer_id) {
            peer.buckets
                .retain(|bucket| bucket.minute != change.bucket.minute);
            peer.buckets.push_back(change.bucket);
            peer.buckets
                .make_contiguous()
                .sort_by(|left, right| left.minute.cmp(&right.minute));
            while peer.buckets.len() > MAX_BUCKETS {
                peer.buckets.pop_front();
            }
        }
    }
    for event in delta.events {
        if !persisted.events.iter().any(|seen| seen == &event) {
            persisted.events.push_back(event);
        }
    }
    while persisted.events.len() > MAX_EVENTS {
        persisted.events.pop_front();
    }
    persisted.revision = persisted.revision.max(delta.revision);
}

/// Replay the journal over the snapshot. A torn final line (crash during append) is ignored.
pub(super) fn replay(snapshot: &Path, persisted: &mut PersistedTelemetry) -> anyhow::Result<()> {
    let path = journal_path(snapshot);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<TelemetryDelta>(line) {
            Ok(delta) => apply_delta(persisted, delta),
            Err(error) => {
                warn!(%error, "mesh telemetry journal line ignored");
                break;
            }
        }
    }
    Ok(())
}

/// Persist one flush. Bootstrap the snapshot when missing, otherwise append only the delta, and
/// compact once the journal reaches its bounded size.
pub(super) fn persist_changes(
    snapshot: &Path,
    persisted: &PersistedTelemetry,
    last: &mut PersistedTelemetry,
) -> anyhow::Result<()> {
    if !snapshot.exists() {
        super::persist(snapshot, persisted)?;
        truncate(snapshot)?;
        *last = persisted.clone();
        return Ok(());
    }
    let len = append_changes(snapshot, persisted, last)?;
    if len < JOURNAL_COMPACT_BYTES {
        return Ok(());
    }
    if let Err(error) = super::persist(snapshot, persisted) {
        warn!(%error, "deferred mesh telemetry compaction");
        return Ok(());
    }
    if let Err(error) = truncate(snapshot) {
        warn!(%error, "deferred mesh telemetry journal truncation");
        return Ok(());
    }
    *last = persisted.clone();
    Ok(())
}

/// Compact at startup only when the journal already exceeds its bound, so a restart does not
/// rewrite the snapshot unnecessarily.
pub(super) fn compact_if_large(snapshot: &Path, persisted: &PersistedTelemetry) {
    if journal_len(snapshot) < JOURNAL_COMPACT_BYTES {
        return;
    }
    if let Err(error) = super::persist(snapshot, persisted) {
        warn!(%error, "mesh telemetry startup compaction");
        return;
    }
    if let Err(error) = truncate(snapshot) {
        warn!(%error, "mesh telemetry startup journal truncation");
    }
}

fn build_delta(persisted: &PersistedTelemetry, last: &PersistedTelemetry) -> TelemetryDelta {
    let mut peers = Vec::new();
    let mut buckets = Vec::new();
    for (peer_id, peer) in &persisted.peers {
        let mut metadata = peer.clone();
        metadata.buckets = VecDeque::new();
        peers.push(metadata);
        let last_buckets = last
            .peers
            .get(peer_id)
            .map(|seen| {
                seen.buckets
                    .iter()
                    .map(|bucket| (bucket.minute.as_str(), bucket))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        for bucket in &peer.buckets {
            if last_buckets.get(bucket.minute.as_str()) != Some(&bucket) {
                buckets.push(BucketDelta {
                    peer_id: peer_id.clone(),
                    bucket: bucket.clone(),
                });
            }
        }
    }
    let events = persisted
        .events
        .iter()
        .filter(|event| !last.events.iter().any(|seen| seen == *event))
        .cloned()
        .collect();
    TelemetryDelta {
        schema_version: persisted.schema_version,
        revision: persisted.revision,
        peers,
        buckets,
        events,
    }
}

impl TelemetryDelta {
    fn is_empty(&self) -> bool {
        self.peers.is_empty() && self.buckets.is_empty() && self.events.is_empty()
    }
}

pub(super) fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub(super) fn push_event(events: &mut VecDeque<MeshTelemetryEvent>, event: MeshTelemetryEvent) {
    events.push_back(event);
    while events.len() > MAX_EVENTS {
        events.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::fs;

    fn sample() -> MeshTelemetrySample {
        MeshTelemetrySample {
            path: TelemetryPath::Mesh,
            success: true,
            latency_ms: Some(1),
            fallback: false,
            updates_active_path: true,
            transport: None,
        }
    }

    #[tokio::test]
    async fn flush_appends_delta_instead_of_rewriting_the_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let telemetry = MeshTelemetryHandle::load(temp.path()).unwrap();
        let now = Utc::now();
        {
            let mut state = telemetry.state.lock().await;
            state.persisted.peers.insert(
                "peer-a".to_string(),
                MeshPeerTelemetry {
                    peer_id: "peer-a".to_string(),
                    peer_name: "alpha".to_string(),
                    buckets: (0..MAX_BUCKETS)
                        .map(|offset| MeshTelemetryBucket {
                            minute: timestamp(
                                now - Duration::minutes((MAX_BUCKETS - 1 - offset) as i64),
                            ),
                            mesh_success: 1,
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                },
            );
        }
        telemetry
            .record_sample("peer-a", "alpha", sample())
            .await
            .unwrap();
        let snapshot_path = temp.path().join("mesh").join("telemetry.json");
        let journal = super::journal_path(&snapshot_path);
        let before = fs::read(&snapshot_path).unwrap();
        {
            let mut state = telemetry.state.lock().await;
            state.last_sample_persist_at = Some(Instant::now() - SAMPLE_PERSIST_INTERVAL);
        }
        telemetry
            .record_sample("peer-a", "alpha", sample())
            .await
            .unwrap();
        let after = fs::read(&snapshot_path).unwrap();
        assert_eq!(
            before, after,
            "an incremental flush must not rewrite the snapshot"
        );
        let journal_bytes = fs::metadata(&journal).unwrap().len();
        assert!(
            journal_bytes * 10 < before.len() as u64,
            "delta {journal_bytes} B must stay within 10x of the {} B snapshot",
            before.len()
        );
    }

    #[tokio::test]
    async fn journal_compaction_rewrites_snapshot_and_truncates_journal() {
        let temp = tempfile::tempdir().unwrap();
        let telemetry = MeshTelemetryHandle::load(temp.path()).unwrap();
        telemetry
            .record_sample("peer-a", "alpha", sample())
            .await
            .unwrap();
        let snapshot_path = temp.path().join("mesh").join("telemetry.json");
        let journal = super::journal_path(&snapshot_path);
        fs::write(
            &journal,
            vec![b'x'; super::JOURNAL_COMPACT_BYTES as usize + 1],
        )
        .unwrap();
        {
            let mut state = telemetry.state.lock().await;
            state.last_sample_persist_at = Some(Instant::now() - SAMPLE_PERSIST_INTERVAL);
        }
        telemetry
            .record_sample("peer-a", "alpha", sample())
            .await
            .unwrap();
        assert_eq!(fs::metadata(&journal).unwrap().len(), 0);
        let restored = MeshTelemetryHandle::load(temp.path()).unwrap();
        assert_eq!(restored.snapshot().await.peers.len(), 1);
    }

    #[tokio::test]
    async fn journal_replay_ignores_a_torn_tail() {
        let temp = tempfile::tempdir().unwrap();
        let telemetry = MeshTelemetryHandle::load(temp.path()).unwrap();
        telemetry
            .record_sample("peer-a", "alpha", sample())
            .await
            .unwrap();
        {
            let mut state = telemetry.state.lock().await;
            state.last_sample_persist_at = Some(Instant::now() - SAMPLE_PERSIST_INTERVAL);
        }
        telemetry
            .record_sample("peer-a", "alpha", sample())
            .await
            .unwrap();
        let snapshot_path = temp.path().join("mesh").join("telemetry.json");
        let journal = super::journal_path(&snapshot_path);
        let mut torn = fs::read(&journal).unwrap();
        torn.extend_from_slice(b"{\"schema_version\":1,");
        fs::write(&journal, torn).unwrap();
        drop(telemetry);

        let restored = MeshTelemetryHandle::load(temp.path()).unwrap();
        let peers = restored.snapshot().await.peers;
        let bucket = peers
            .iter()
            .flat_map(|peer| peer.buckets.iter())
            .max_by(|left, right| left.minute.cmp(&right.minute))
            .unwrap();
        assert_eq!(bucket.mesh_success, 2);
    }
}
