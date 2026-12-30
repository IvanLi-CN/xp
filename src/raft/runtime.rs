use std::sync::Arc;

use anyhow::Context;

use crate::{
    raft::{
        app::RealRaft,
        network_http::HttpNetworkFactory,
        storage::{FileLogStore, FileStateMachine},
        types::{NodeId, TypeConfig},
    },
    reconcile::ReconcileHandle,
    state::JsonSnapshotStore,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaftRuntimeOptions {
    pub enable_elect: bool,
}

impl RaftRuntimeOptions {
    pub const fn new(enable_elect: bool) -> Self {
        Self { enable_elect }
    }
}

impl Default for RaftRuntimeOptions {
    fn default() -> Self {
        Self { enable_elect: true }
    }
}

fn build_production_openraft_config(
    cluster_name: String,
    options: RaftRuntimeOptions,
) -> openraft::Config {
    // Production defaults: tuned for WAN-ish latencies (Cloudflare tunnels, etc.).
    // OpenRaft uses `heartbeat_interval` as the hard TTL for replication RPCs. Keep it
    // well above Cloudflare Tunnel tail latency for WAN-backed node endpoints.
    openraft::Config {
        cluster_name,
        heartbeat_interval: 30_000,
        election_timeout_min: 90_000,
        election_timeout_max: 180_000,
        install_snapshot_timeout: 30_000,
        enable_elect: options.enable_elect,
        ..Default::default()
    }
}

fn build_openraft_config(
    cluster_name: String,
    options: RaftRuntimeOptions,
) -> anyhow::Result<openraft::Config> {
    let config = {
        #[cfg(test)]
        {
            openraft::Config {
                cluster_name,
                enable_elect: options.enable_elect,
                ..Default::default()
            }
        }

        #[cfg(not(test))]
        {
            build_production_openraft_config(cluster_name, options)
        }
    };

    config
        .validate()
        .map_err(|e| anyhow::anyhow!("raft config validate: {e}"))
}

pub async fn start_raft(
    data_dir: &std::path::Path,
    cluster_name: String,
    node_id: NodeId,
    store: Arc<tokio::sync::Mutex<JsonSnapshotStore>>,
    reconcile: ReconcileHandle,
    network: HttpNetworkFactory,
) -> anyhow::Result<RealRaft> {
    start_raft_with_options(
        data_dir,
        cluster_name,
        node_id,
        store,
        reconcile,
        network,
        RaftRuntimeOptions::default(),
    )
    .await
}

pub async fn start_raft_with_options(
    data_dir: &std::path::Path,
    cluster_name: String,
    node_id: NodeId,
    store: Arc<tokio::sync::Mutex<JsonSnapshotStore>>,
    reconcile: ReconcileHandle,
    network: HttpNetworkFactory,
    options: RaftRuntimeOptions,
) -> anyhow::Result<RealRaft> {
    let config = build_openraft_config(cluster_name, options)?;
    if !options.enable_elect {
        tracing::info!(
            node_id,
            "raft automatic election disabled (enable_elect=false)"
        );
    }

    let config = Arc::new(config);

    let log_store = FileLogStore::open(data_dir, node_id)
        .await
        .map_err(|e| anyhow::anyhow!("open log store: {e}"))?;
    let state_machine = FileStateMachine::open(data_dir, store, reconcile)
        .await
        .map_err(|e| anyhow::anyhow!("open state machine: {e}"))?;

    let raft =
        openraft::Raft::<TypeConfig>::new(node_id, config, network, log_store, state_machine)
            .await
            .context("start raft")?;

    let raft = RealRaft::new(raft);

    // NOTE: initialization is handled by the caller because it depends on cluster bootstrap mode.
    Ok(raft)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        raft::{app::RaftFacade as _, types::NodeMeta},
        state::StoreInit,
    };

    fn test_store(data_dir: &std::path::Path) -> Arc<tokio::sync::Mutex<JsonSnapshotStore>> {
        let store = JsonSnapshotStore::load_or_init(StoreInit {
            data_dir: data_dir.to_path_buf(),
            bootstrap_node_id: Some(xp_test_fixtures::identifier_ulid_a().to_owned()),
            bootstrap_node_name: xp_test_fixtures::primary_node_name().to_owned(),
            bootstrap_access_host: xp_test_fixtures::primary_host().to_owned(),
            bootstrap_api_base_url: xp_test_fixtures::primary_api_url().to_owned(),
        })
        .unwrap();
        Arc::new(tokio::sync::Mutex::new(store))
    }

    fn test_node_meta() -> NodeMeta {
        NodeMeta {
            name: xp_test_fixtures::primary_node_name().to_owned(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: xp_test_fixtures::url_loopback62416().to_owned(),
        }
    }

    #[test]
    fn production_openraft_config_forwards_enable_elect_and_keeps_wan_defaults() {
        for enable_elect in [true, false] {
            let cfg = build_production_openraft_config(
                "prod-cluster".to_owned(),
                RaftRuntimeOptions::new(enable_elect),
            )
            .validate()
            .unwrap();
            assert_eq!(cfg.enable_elect, enable_elect);
            assert_eq!(cfg.heartbeat_interval, 30_000);
            assert_eq!(cfg.election_timeout_min, 90_000);
            assert_eq!(cfg.election_timeout_max, 180_000);
            assert_eq!(cfg.install_snapshot_timeout, 30_000);
            assert!(cfg.enable_tick);
            assert!(cfg.enable_heartbeat);
        }
    }

    #[test]
    fn build_openraft_config_forwards_enable_elect() {
        for enable_elect in [true, false] {
            let cfg = build_openraft_config(
                "test-cluster".to_owned(),
                RaftRuntimeOptions::new(enable_elect),
            )
            .unwrap();
            assert_eq!(cfg.enable_elect, enable_elect);
        }
    }

    async fn seed_initialized_follower_store(data_dir: &std::path::Path) {
        use openraft::storage::RaftLogStorage as _;

        let initial_raft = start_raft_with_options(
            data_dir,
            "elect-test-cluster".to_owned(),
            1,
            test_store(data_dir),
            ReconcileHandle::noop(),
            HttpNetworkFactory::new(),
            RaftRuntimeOptions::new(true),
        )
        .await
        .unwrap();
        initial_raft
            .initialize_single_node_if_needed(1, test_node_meta())
            .await
            .unwrap();
        initial_raft.raft().shutdown().await.unwrap();

        // Persist a non-committed term-2 vote so startup enters Follower rather than restoring
        // Leader from the self-committed vote written by `initialize()`.
        let mut log_store = FileLogStore::open(data_dir, 1).await.unwrap();
        log_store
            .save_vote(&openraft::Vote::new(2, 1))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_auto_election_suppresses_timer_and_allows_manual_elect() {
        let tmp = tempfile::tempdir().unwrap();
        seed_initialized_follower_store(tmp.path()).await;

        let raft = start_raft_with_options(
            tmp.path(),
            "elect-test-cluster".to_owned(),
            1,
            test_store(tmp.path()),
            ReconcileHandle::noop(),
            HttpNetworkFactory::new(),
            RaftRuntimeOptions::new(false),
        )
        .await
        .unwrap();

        tokio::time::advance(Duration::from_millis(1200)).await;
        let before = raft.metrics().borrow().clone();
        assert_eq!(before.state, openraft::ServerState::Follower);
        assert_eq!(before.current_leader, None);
        assert_eq!(before.current_term, 2);

        raft.elect().await.unwrap();
        let after = raft.metrics().borrow().clone();
        assert_eq!(after.state, openraft::ServerState::Leader);
        assert_eq!(after.current_leader, Some(1));
        assert!(after.current_term >= 3);

        raft.raft().shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn enabled_auto_election_elects_single_node_automatically() {
        let tmp = tempfile::tempdir().unwrap();
        seed_initialized_follower_store(tmp.path()).await;

        let raft = start_raft_with_options(
            tmp.path(),
            "elect-test-cluster".to_owned(),
            1,
            test_store(tmp.path()),
            ReconcileHandle::noop(),
            HttpNetworkFactory::new(),
            RaftRuntimeOptions::new(true),
        )
        .await
        .unwrap();

        let mut rx = raft.metrics();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                {
                    let snap = rx.borrow();
                    if snap.state == openraft::ServerState::Leader
                        && snap.current_leader == Some(1)
                        && snap.current_term >= 3
                    {
                        break;
                    }
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .expect("single node should elect itself when enable_elect=true");

        raft.raft().shutdown().await.unwrap();
    }
}
