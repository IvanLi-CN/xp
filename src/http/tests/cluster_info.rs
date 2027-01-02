use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cluster_info_exposes_stale_leader_contact_for_follower() {
    use openraft::Instant as _;
    use openraft::vote::RaftLeaderId as _;
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store = Arc::new(Mutex::new(
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap(),
    ));
    let local_raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let leader_raft_id = local_raft_id.wrapping_add(1);
    let mut metrics = openraft::RaftMetrics::new_initial(local_raft_id);
    metrics.current_term = 7;
    metrics.state = openraft::ServerState::Follower;
    metrics.current_leader = Some(leader_raft_id);
    metrics.last_leader_contact = Some(openraft::metrics::SerdeInstant::new(
        openraft_rt_tokio::TokioInstant::now() - std::time::Duration::from_secs(301),
    ));
    metrics.last_applied = Some(crate::raft::types::LogId::new(
        openraft::impls::leader_id_adv::LeaderId::new(7, leader_raft_id),
        10,
    ));
    metrics.last_log_index = Some(12);
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        local_raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    nodes.insert(
        leader_raft_id,
        RaftNodeMeta {
            name: xp_test_fixtures::secondary_node_name().to_owned(),
            api_base_url: xp_test_fixtures::url_https_public_peer_afixture_test().to_owned(),
            raft_endpoint: xp_test_fixtures::url_https_public_peer_afixture_test().to_owned(),
        },
    );
    let membership = openraft::Membership::new(
        vec![std::collections::BTreeSet::from([
            local_raft_id,
            leader_raft_id,
        ])],
        nodes,
    )
    .unwrap();
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let (_tx, rx) = openraft_rt_tokio::TokioWatch::channel(metrics);
    let raft: Arc<dyn crate::raft::app::RaftFacade> = Arc::new(LocalRaft::new(store.clone(), rx));
    let app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store,
        raft,
        ReconcileHandle::noop(),
    );

    let res = app.oneshot(req("GET", "/api/cluster/info")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_json(res).await;
    assert_eq!(json["role"], "follower");
    assert_eq!(json["state"], "follower");
    assert_eq!(
        json["leader_api_base_url"],
        xp_test_fixtures::url_https_public_peer_afixture_test()
    );
    assert!(json["leaderless_for_secs"].as_u64().unwrap() >= 300);
    assert_eq!(json["last_applied"], 10);
    assert_eq!(json["last_log_index"], 12);
}

#[tokio::test]
async fn cluster_info_keeps_leaderless_duration_after_vote_change() {
    use openraft::Instant as _;
    use openraft::async_runtime::WatchSender as _;
    let tmp = tempfile::tempdir().unwrap();
    let config = test_config(tmp.path().to_path_buf());
    let cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    let store = Arc::new(Mutex::new(
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap(),
    ));
    let local_raft_id = raft_node_id_from_ulid(&cluster.node_id).unwrap();
    let leader_raft_id = local_raft_id.wrapping_add(1);
    let mut metrics = openraft::RaftMetrics::new_initial(local_raft_id);
    metrics.current_term = 7;
    metrics.state = openraft::ServerState::Follower;
    metrics.current_leader = Some(leader_raft_id);
    metrics.last_leader_contact = Some(openraft::metrics::SerdeInstant::new(
        openraft_rt_tokio::TokioInstant::now() - std::time::Duration::from_secs(301),
    ));
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(
        local_raft_id,
        RaftNodeMeta {
            name: cluster.node_name.clone(),
            api_base_url: xp_test_fixtures::url_loopback62416().to_owned(),
            raft_endpoint: cluster.api_base_url.clone(),
        },
    );
    nodes.insert(
        leader_raft_id,
        RaftNodeMeta {
            name: xp_test_fixtures::secondary_node_name().to_owned(),
            api_base_url: xp_test_fixtures::url_https_public_peer_afixture_test().to_owned(),
            raft_endpoint: xp_test_fixtures::url_https_public_peer_afixture_test().to_owned(),
        },
    );
    let membership = openraft::Membership::new(
        vec![std::collections::BTreeSet::from([
            local_raft_id,
            leader_raft_id,
        ])],
        nodes,
    )
    .unwrap();
    metrics.membership_config = Arc::new(openraft::StoredMembership::new(None, membership));
    let mut candidate = metrics.clone();
    let (metrics_tx, rx) = openraft_rt_tokio::TokioWatch::channel(metrics);
    let raft: Arc<dyn crate::raft::app::RaftFacade> = Arc::new(LocalRaft::new(store.clone(), rx));
    let app = build_app_with_cluster_store_and_raft(
        config,
        cluster,
        store,
        raft,
        ReconcileHandle::noop(),
    );

    let first = app
        .clone()
        .oneshot(req("GET", "/api/cluster/info"))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let first = body_json(first).await;
    assert!(first["leaderless_for_secs"].as_u64().unwrap() >= 300);

    candidate.state = openraft::ServerState::Candidate;
    candidate.current_leader = None;
    candidate.last_leader_contact = None;
    let _ = metrics_tx.send(candidate);

    let second = app.oneshot(req("GET", "/api/cluster/info")).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let second = body_json(second).await;
    assert_eq!(second["role"], "follower");
    assert_eq!(second["state"], "candidate");
    assert!(second["leaderless_for_secs"].as_u64().unwrap() >= 300);
}
