use super::*;

pub(super) fn app_with_config(
    tmp: &TempDir,
    reconcile: ReconcileHandle,
    config: Config,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    crate::resource_monitoring::ResourceMonitorHandle,
) {
    app_with_config_with_worker(tmp, reconcile, config, true)
}

pub(super) fn app_with_config_without_resource_worker(
    tmp: &TempDir,
    reconcile: ReconcileHandle,
    config: Config,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    crate::resource_monitoring::ResourceMonitorHandle,
) {
    app_with_config_with_worker(tmp, reconcile, config, false)
}

fn app_with_config_with_worker(
    tmp: &TempDir,
    reconcile: ReconcileHandle,
    config: Config,
    start_resource_worker: bool,
) -> (
    axum::Router,
    Arc<Mutex<JsonSnapshotStore>>,
    crate::resource_monitoring::ResourceMonitorHandle,
) {
    let mut cluster = ClusterMetadata::init_new_cluster(
        tmp.path(),
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )
    .unwrap();
    cluster.node_id = xp_test_fixtures::identifier_ulid_d().to_owned();
    cluster.save(tmp.path()).unwrap();
    let cluster_ca_pem = cluster.read_cluster_ca_pem(tmp.path()).unwrap();
    let cluster_ca_key_pem = cluster.read_cluster_ca_key_pem(tmp.path()).unwrap();

    let store =
        JsonSnapshotStore::load_or_init(test_store_init(&config, Some(cluster.node_id.clone())))
            .unwrap();
    let store = Arc::new(Mutex::new(store));

    let raft = leader_raft(store.clone(), &cluster);
    let xray_health = XrayHealthHandle::new_unknown();
    let cloudflared_health = CloudflaredHealthHandle::new_with_status(CloudflaredStatus::Disabled);
    let ddns_health = DdnsHealthHandle::new_with_status(DdnsStatus::Disabled);
    let (node_runtime, _node_runtime_task) = crate::node_runtime::spawn_node_runtime_monitor(
        Arc::new(config.clone()),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let endpoint_probe = crate::endpoint_probe::new_endpoint_probe_handle(
        cluster.node_id.clone(),
        store.clone(),
        raft.clone(),
        "test-probe-secret".to_string(),
        false,
    );
    let geo_db_update = test_geo_db_update_handle(&config, store.clone());
    let (mesh_telemetry, mesh_client) =
        super::super::mesh_handles(&config, &cluster, &reconcile, &cluster_ca_pem);
    let resource_monitor = if start_resource_worker {
        crate::resource_monitoring::ResourceMonitorHandle::start_with_state_and_runtime_targets(
            &config.data_dir,
            cluster.node_id.clone(),
            Some(store.clone()),
            crate::resource_monitoring::ManagedRuntimeTargets::from(&config),
        )
    } else {
        crate::resource_monitoring::ResourceMonitorHandle::start_without_worker(
            &config.data_dir,
            cluster.node_id.clone(),
            Some(store.clone()),
            crate::resource_monitoring::ManagedRuntimeTargets::from(&config),
        )
    };
    let (router, resource_monitor) = super::super::build_router_with_mesh_telemetry_and_monitor(
        config.clone(),
        store.clone(),
        reconcile,
        xray_health,
        cloudflared_health,
        node_runtime,
        crate::node_history::NodeHistoryHandle::from_config(&config),
        endpoint_probe,
        crate::node_egress_probe::NodeEgressProbeHandle::new_noop(
            cluster.node_id.clone(),
            store.clone(),
        ),
        cluster,
        cluster_ca_pem,
        cluster_ca_key_pem,
        raft,
        None,
        geo_db_update,
        mesh_telemetry,
        mesh_client,
        resource_monitor,
    );
    (router, store, resource_monitor)
}
