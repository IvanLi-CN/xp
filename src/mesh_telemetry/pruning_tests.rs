use super::super::*;
use std::{collections::VecDeque, fs};

#[tokio::test]
async fn persistence_drops_peers_outside_the_bucket_retention_window() {
    let temp = tempfile::tempdir().unwrap();
    let telemetry = MeshTelemetryHandle::load(temp.path()).unwrap();
    let now = Utc::now();
    {
        let mut state = telemetry.state.lock().await;
        state.persisted.peers.insert(
            "stale-peer".to_string(),
            MeshPeerTelemetry {
                peer_id: "stale-peer".to_string(),
                peer_name: "stale".to_string(),
                buckets: VecDeque::from([MeshTelemetryBucket {
                    minute: timestamp(now - Duration::hours(48)),
                    mesh_success: 7,
                    ..Default::default()
                }]),
                ..Default::default()
            },
        );
    }
    telemetry
        .record_sample(
            "fresh-peer",
            "fresh",
            MeshTelemetrySample {
                path: TelemetryPath::Mesh,
                success: true,
                latency_ms: Some(xp_test_fixtures::number_value42()),
                fallback: false,
                updates_active_path: true,
                transport: None,
            },
        )
        .await
        .unwrap();
    let restored = MeshTelemetryHandle::load(temp.path()).unwrap();
    let snapshot = restored.snapshot().await;
    let peer_ids = snapshot
        .peers
        .iter()
        .map(|peer| peer.peer_id.as_str())
        .collect::<Vec<_>>();
    assert!(
        !peer_ids.contains(&"stale-peer"),
        "peers outside the 24-hour bucket window must not survive persistence: {peer_ids:?}"
    );
    assert!(peer_ids.contains(&"fresh-peer"));
}

#[tokio::test]
async fn load_drops_peers_outside_the_bucket_retention_window() {
    let temp = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let mut peers = BTreeMap::new();
    peers.insert(
        "stale-peer".to_string(),
        MeshPeerTelemetry {
            peer_id: "stale-peer".to_string(),
            peer_name: "stale".to_string(),
            buckets: VecDeque::from([MeshTelemetryBucket {
                minute: timestamp(now - Duration::hours(48)),
                mesh_success: 7,
                ..Default::default()
            }]),
            ..Default::default()
        },
    );
    peers.insert(
        "current-peer".to_string(),
        MeshPeerTelemetry {
            peer_id: "current-peer".to_string(),
            peer_name: "current".to_string(),
            buckets: VecDeque::from([MeshTelemetryBucket {
                minute: timestamp(now),
                mesh_success: 1,
                ..Default::default()
            }]),
            ..Default::default()
        },
    );
    let path = temp.path().join("mesh").join("telemetry.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    persist(
        &path,
        &PersistedTelemetry {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            revision: 1,
            peers,
            events: VecDeque::new(),
        },
    )
    .unwrap();

    let restored = MeshTelemetryHandle::load(temp.path()).unwrap();
    let snapshot = restored.snapshot().await;
    let peer_ids = snapshot
        .peers
        .iter()
        .map(|peer| peer.peer_id.as_str())
        .collect::<Vec<_>>();
    assert!(
        !peer_ids.contains(&"stale-peer"),
        "loading must drop peers outside the 24-hour bucket window: {peer_ids:?}"
    );
    assert!(peer_ids.contains(&"current-peer"));
}
