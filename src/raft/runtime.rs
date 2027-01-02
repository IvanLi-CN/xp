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
        enable_pre_vote: Some(true),
        // Preserve the documented startup behavior (ADR 0058): a restarted former leader
        // campaigns in a higher term regardless of enable_elect; hand leadership to a
        // stable voter before stopping it.
        enable_leader_restore: Some(true),
        ..Default::default()
    }
}

fn build_openraft_config(
    cluster_name: String,
    options: RaftRuntimeOptions,
) -> anyhow::Result<openraft::Config> {
    let config = build_production_openraft_config(cluster_name, options);
    #[cfg(test)]
    let config = {
        let defaults = openraft::Config::default();
        openraft::Config {
            heartbeat_interval: defaults.heartbeat_interval,
            election_timeout_min: defaults.election_timeout_min,
            election_timeout_max: defaults.election_timeout_max,
            install_snapshot_timeout: defaults.install_snapshot_timeout,
            ..config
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

    let raft = openraft::Raft::<TypeConfig, FileStateMachine>::new(
        node_id,
        config,
        network,
        log_store,
        state_machine,
    )
    .await
    .context("start raft")?;

    let raft = RealRaft::new(raft);

    // NOTE: initialization is handled by the caller because it depends on cluster bootstrap mode.
    Ok(raft)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::{
        domain::{Endpoint, EndpointKind},
        raft::{app::RaftFacade as _, types::NodeMeta},
        state::{DesiredStateCommand, StoreInit},
    };

    static TEST_CLUSTER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
            assert_eq!(cfg.enable_pre_vote, Some(true));
            assert_eq!(cfg.enable_leader_restore, Some(true));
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
            assert_eq!(cfg.enable_pre_vote, Some(true));
            assert_eq!(cfg.enable_leader_restore, Some(true));
        }
    }

    fn pre_vote_test_user(user_id: &str) -> crate::domain::User {
        crate::domain::User {
            user_id: user_id.to_owned(),
            display_name: "pre-vote-regression".to_owned(),
            subscription_token: xp_test_fixtures::label_sub_test_token().to_owned(),
            credential_epoch: 0,
            priority_tier: Default::default(),
            quota_reset: crate::domain::UserQuotaReset::Monthly {
                day_of_month: 1,
                tz_offset_minutes: 480,
            },
        }
    }

    async fn wait_for_leader(
        raft: &RealRaft,
        expected: NodeId,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = raft.metrics();
        loop {
            {
                let m = rx.borrow();
                if m.state == openraft::ServerState::Leader && m.current_leader == Some(expected) {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let m = rx.borrow();
                anyhow::bail!(
                    "timeout waiting for leader={expected}; state={:?} current_leader={:?}",
                    m.state,
                    m.current_leader
                );
            }
            tokio::time::timeout_at(deadline, rx.changed())
                .await
                .map_err(|_| anyhow::anyhow!("timeout waiting for leader metrics"))?
                .map_err(|e| anyhow::anyhow!("raft metrics channel closed: {e}"))?;
        }
    }

    async fn wait_for_voters(
        raft: &RealRaft,
        expected: &std::collections::BTreeSet<NodeId>,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = raft.metrics();
        loop {
            {
                let m = rx.borrow();
                let voters = m
                    .membership_config
                    .voter_ids()
                    .collect::<std::collections::BTreeSet<_>>();
                if voters == *expected {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("timeout waiting for voters={expected:?}");
            }
            tokio::time::timeout_at(deadline, rx.changed())
                .await
                .map_err(|_| anyhow::anyhow!("timeout waiting for membership metrics"))?
                .map_err(|e| anyhow::anyhow!("raft metrics channel closed: {e}"))?;
        }
    }

    async fn wait_for_user(
        store: &Arc<tokio::sync::Mutex<JsonSnapshotStore>>,
        user_id: &str,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if store.lock().await.get_user(user_id).is_some() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("timeout waiting for replicated user_id={user_id}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_pre_vote_requests(
        counter: &AtomicUsize,
        minimum: usize,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if counter.load(Ordering::Relaxed) >= minimum {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("timeout waiting for {minimum} Pre-Vote requests");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn client_write_conflict_returns_response_through_state_machine_responder() {
        let cluster = spawn_test_cluster("conflict-response", None, 1).await;
        let leader = &cluster.rafts[0];
        let node_id = xp_test_fixtures::identifier_ulid_a().to_owned();
        let endpoint = Endpoint {
            endpoint_id: xp_test_fixtures::endpoint_id_fixture538().to_owned(),
            node_id: xp_test_fixtures::identifier_ulid_a().to_owned(),
            tag: xp_test_fixtures::endpoint_tag_fixture539().to_owned(),
            kind: EndpointKind::Ss2022_2022Blake3Aes128Gcm,
            port: 8388,
            meta: serde_json::json!({}),
        };
        let response = leader
            .client_write(DesiredStateCommand::UpsertEndpoint {
                endpoint,
                expected: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            response,
            crate::raft::types::ClientResponse::Ok { .. }
        ));

        let response = leader
            .client_write(DesiredStateCommand::DeleteNode {
                node_id,
                delete_endpoints: false,
                expected_endpoint_ids: Vec::new(),
                join_session: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            response,
            crate::raft::types::ClientResponse::Err { status: 409, ref code, .. }
                if code == "conflict"
        ));

        shutdown_test_cluster(cluster).await;
    }

    struct TestRpcServer {
        base_url: String,
        shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
        join: tokio::task::JoinHandle<anyhow::Result<()>>,
    }

    impl TestRpcServer {
        async fn shutdown(mut self) -> anyhow::Result<()> {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            self.join.await??;
            Ok(())
        }
    }

    async fn spawn_test_rpc_server(router: axum::Router) -> anyhow::Result<TestRpcServer> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .map_err(|e| anyhow::anyhow!("test raft rpc server: {e}"))?;
            Ok(())
        });
        Ok(TestRpcServer {
            base_url,
            shutdown_tx: Some(shutdown_tx),
            join,
        })
    }

    async fn block_inbound_requests(
        axum::extract::State(blocked): axum::extract::State<Arc<std::sync::atomic::AtomicBool>>,
        req: axum::http::Request<axum::body::Body>,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        if blocked.load(std::sync::atomic::Ordering::Acquire) {
            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        next.run(req).await
    }

    async fn count_pre_vote_requests(
        axum::extract::State(count): axum::extract::State<Arc<AtomicUsize>>,
        req: axum::http::Request<axum::body::Body>,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        if req.uri().path() == "/raft/pre-vote" {
            count.fetch_add(1, Ordering::Relaxed);
        }
        next.run(req).await
    }

    struct TestCluster {
        _lock: tokio::sync::MutexGuard<'static, ()>,
        _tmp: tempfile::TempDir,
        stores: Vec<Arc<tokio::sync::Mutex<JsonSnapshotStore>>>,
        rafts: Vec<RealRaft>,
        servers: Vec<TestRpcServer>,
        pre_vote_requests: Arc<AtomicUsize>,
        lagging_blocked: Option<Arc<AtomicBool>>,
    }

    async fn spawn_test_cluster(
        cluster_name: &str,
        lagging_blocked: Option<Arc<AtomicBool>>,
        node_count: u64,
    ) -> TestCluster {
        let lock = TEST_CLUSTER_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut stores = Vec::new();
        let mut rafts = Vec::new();
        for node_id in 1..=node_count {
            let dir = tmp.path().join(format!("node-{node_id}"));
            std::fs::create_dir_all(&dir).unwrap();
            let store = test_store(&dir);
            let raft = start_raft_with_options(
                &dir,
                cluster_name.to_owned(),
                node_id,
                store.clone(),
                ReconcileHandle::noop(),
                HttpNetworkFactory::new(),
                RaftRuntimeOptions::new(true),
            )
            .await
            .unwrap();
            stores.push(store);
            rafts.push(raft);
        }

        let pre_vote_requests = Arc::new(AtomicUsize::new(0));
        let mut servers = Vec::new();
        for (index, raft) in rafts.iter().enumerate() {
            use crate::raft::http_rpc::{RaftRpcState, build_raft_rpc_router};

            let router = build_raft_rpc_router(RaftRpcState {
                raft: raft.raft(),
                reconcile: ReconcileHandle::noop(),
            })
            .layer(axum::middleware::from_fn_with_state(
                pre_vote_requests.clone(),
                count_pre_vote_requests,
            ));
            let router = if index == 2 {
                if let Some(blocked) = &lagging_blocked {
                    router.layer(axum::middleware::from_fn_with_state(
                        blocked.clone(),
                        block_inbound_requests,
                    ))
                } else {
                    router
                }
            } else {
                router
            };
            servers.push(spawn_test_rpc_server(router).await.unwrap());
        }

        let metas = servers
            .iter()
            .enumerate()
            .map(|(index, server)| NodeMeta {
                name: format!("node-{}", index + 1),
                api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
                raft_endpoint: server.base_url.clone(),
            })
            .collect::<Vec<_>>();

        rafts[0]
            .initialize_single_node_if_needed(1, metas[0].clone())
            .await
            .unwrap();
        wait_for_leader(&rafts[0], 1, Duration::from_secs(10))
            .await
            .unwrap();
        for node_id in 2..=node_count {
            rafts[0]
                .add_learner(node_id, metas[(node_id - 1) as usize].clone())
                .await
                .unwrap();
        }
        if node_count > 1 {
            rafts[0]
                .add_voters((2..=node_count).collect())
                .await
                .unwrap();
        }
        let voters = (1..=node_count).collect::<std::collections::BTreeSet<_>>();
        for raft in &rafts {
            wait_for_voters(raft, &voters, Duration::from_secs(10))
                .await
                .unwrap();
        }

        TestCluster {
            _lock: lock,
            _tmp: tmp,
            stores,
            rafts,
            servers,
            pre_vote_requests,
            lagging_blocked,
        }
    }

    async fn wait_for_any_leader(
        rafts: &[RealRaft],
        candidates: &[NodeId],
        timeout: Duration,
    ) -> anyhow::Result<NodeId> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            for raft in rafts {
                let metrics = raft.metrics().borrow().clone();
                if metrics.state == openraft::ServerState::Leader
                    && candidates.contains(&metrics.id)
                {
                    return Ok(metrics.id);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("timeout waiting for any leader among {candidates:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn shutdown_test_cluster(cluster: TestCluster) {
        for server in cluster.servers {
            let _ = server.shutdown().await;
        }
        for raft in cluster.rafts {
            let _ = raft.raft().shutdown().await;
        }
    }

    #[tokio::test]
    async fn pre_vote_prevents_lagging_one_way_partitioned_voter_from_inflating_term() {
        use crate::state::DesiredStateCommand;

        let cluster = spawn_test_cluster(
            "pre-vote-regression",
            Some(Arc::new(AtomicBool::new(false))),
            3,
        )
        .await;
        let stores = &cluster.stores;
        let rafts = &cluster.rafts;
        let lagging_blocked = cluster.lagging_blocked.as_ref().unwrap();

        let first_user = pre_vote_test_user("pre-vote-user-1");
        rafts[0]
            .client_write(DesiredStateCommand::UpsertUser {
                user: first_user.clone(),
            })
            .await
            .unwrap();
        for store in stores {
            wait_for_user(store, &first_user.user_id, Duration::from_secs(5))
                .await
                .unwrap();
        }

        let baseline_leader = rafts[0].metrics().borrow().clone();
        let baseline_lagging = rafts[2].metrics().borrow().clone();
        assert_eq!(baseline_leader.state, openraft::ServerState::Leader);
        assert_eq!(baseline_leader.current_term, baseline_lagging.current_term);

        // One-way partition: the lagging voter stops receiving leader replication and
        // heartbeats, but its outbound Pre-Vote requests still reach the healthy voters.
        cluster.pre_vote_requests.store(0, Ordering::Relaxed);
        lagging_blocked.store(true, Ordering::Release);
        let late_user = pre_vote_test_user("pre-vote-user-2");
        rafts[0]
            .client_write(DesiredStateCommand::UpsertUser {
                user: late_user.clone(),
            })
            .await
            .unwrap();
        for store in &stores[..2] {
            wait_for_user(store, &late_user.user_id, Duration::from_secs(5))
                .await
                .unwrap();
        }
        assert!(
            stores[2]
                .lock()
                .await
                .get_user(&late_user.user_id)
                .is_none(),
            "partitioned voter must lag behind the healthy quorum"
        );

        // Multiple election timeouts elapse. Pre-Vote is rejected because the healthy leader's
        // lease is valid and the candidate's log is behind, so the candidate never increments
        // its term or disrupts the leader.
        wait_for_pre_vote_requests(&cluster.pre_vote_requests, 4, Duration::from_secs(30))
            .await
            .expect("the lagging voter must have attempted at least two Pre-Vote rounds");
        let after_lagging = rafts[2].metrics().borrow().clone();
        assert_eq!(
            after_lagging.current_term, baseline_lagging.current_term,
            "lagging voter must not inflate its term while Pre-Vote is rejected"
        );
        assert_eq!(after_lagging.vote, baseline_lagging.vote);
        let after_leader = rafts[0].metrics().borrow().clone();
        assert_eq!(after_leader.state, openraft::ServerState::Leader);
        assert_eq!(after_leader.current_leader, Some(1));
        assert_eq!(after_leader.current_term, baseline_leader.current_term);

        // Heal the partition: the lagging voter catches up without forcing a leader step-down.
        lagging_blocked.store(false, Ordering::Release);
        wait_for_user(&stores[2], &late_user.user_id, Duration::from_secs(20))
            .await
            .unwrap();
        let healed_lagging = rafts[2].metrics().borrow().clone();
        assert_eq!(healed_lagging.current_term, baseline_lagging.current_term);
        let healed_leader = rafts[0].metrics().borrow().clone();
        assert_eq!(healed_leader.state, openraft::ServerState::Leader);
        assert_eq!(healed_leader.current_leader, Some(1));
        assert_eq!(healed_leader.current_term, baseline_leader.current_term);

        shutdown_test_cluster(cluster).await;
    }

    #[tokio::test]
    async fn pre_vote_grants_multi_voter_failover_after_leader_stops() {
        let cluster = spawn_test_cluster("pre-vote-failover", None, 3).await;
        let baseline_term = cluster.rafts[0].metrics().borrow().current_term;
        assert_eq!(cluster.rafts[0].metrics().borrow().current_leader, Some(1));

        cluster.rafts[0].raft().shutdown().await.unwrap();
        let new_leader = wait_for_any_leader(&cluster.rafts, &[2, 3], Duration::from_secs(30))
            .await
            .expect("a surviving voter must win a Pre-Vote-backed election");
        let metrics = cluster.rafts[(new_leader - 1) as usize]
            .metrics()
            .borrow()
            .clone();
        assert_eq!(metrics.current_leader, Some(new_leader));
        assert!(
            metrics.current_term > baseline_term,
            "new leader term {} must exceed baseline {}",
            metrics.current_term,
            baseline_term
        );
        assert!(
            cluster.pre_vote_requests.load(Ordering::Relaxed) > 0,
            "failover must use the signed Pre-Vote RPC"
        );

        shutdown_test_cluster(cluster).await;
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
