#![cfg_attr(xp_missing_web_dist, allow(dead_code, unused_imports))]

#[cfg(all(xp_missing_web_dist, not(test)))]
compile_error!("missing web/dist/index.html; run `cd web && bun run build`");

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use rustls::crypto::ring;
use tower_http::trace::TraceLayer;
use tracing::info;
use tracing_subscriber::{EnvFilter, fmt};

use tokio::sync::{Mutex, watch};
use tokio::time::{Duration, Instant};
use xp::raft::app::RaftFacade;

fn reject_legacy_relay_probe_env() -> Result<()> {
    if xp::ops::process_env_has_legacy_relay_probe_vars() {
        anyhow::bail!(xp::ops::LEGACY_RELAY_PROBE_REMOVED_MESSAGE);
    }
    Ok(())
}

fn install_rustls_crypto_provider() {
    let _ = ring::default_provider().install_default();
}

fn disable_managed_vless_reconcile_for_canary_result(
    vless_enabled: bool,
    canary_result: &anyhow::Result<Option<std::thread::JoinHandle<()>>>,
) -> bool {
    vless_enabled && matches!(canary_result, Ok(None) | Err(_))
}

fn should_reconcile_managed_defaults_at_startup(
    intent: &xp::managed_default_endpoints::ManagedDefaultEndpointsIntent,
) -> bool {
    !matches!(
        intent.vless,
        xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip
    ) || !matches!(
        intent.ss,
        xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip
    )
}

async fn reconcile_managed_defaults_with_startup_retries(
    data_dir: PathBuf,
    node_id: String,
    store: Arc<Mutex<xp::state::JsonSnapshotStore>>,
    intent: xp::managed_default_endpoints::ManagedDefaultEndpointsIntent,
    raft_facade: Arc<dyn xp::raft::app::RaftFacade>,
) {
    let mut attempt = 0_u64;
    loop {
        attempt += 1;
        let endpoints = {
            let store = store.lock().await;
            store
                .list_endpoints()
                .into_iter()
                .filter(|endpoint| endpoint.node_id == node_id)
                .collect::<Vec<_>>()
        };
        let mut writer = |cmd| async {
            match raft_facade.client_write(cmd).await? {
                xp::raft::types::ClientResponse::Ok { .. } => Ok(()),
                xp::raft::types::ClientResponse::Err { code, message, .. } => {
                    anyhow::bail!("{code}: {message}")
                }
            }
        };
        match xp::managed_default_endpoints::reconcile_managed_default_endpoints(
            &data_dir,
            &node_id,
            &endpoints,
            &intent,
            &mut writer,
            "xp startup",
        )
        .await
        {
            Ok(()) => {
                if attempt > 1 {
                    tracing::info!(
                        attempt,
                        "managed default endpoint reconcile succeeded after startup retry"
                    );
                }
                return;
            }
            Err(err) => {
                tracing::warn!(
                    attempt,
                    error = %err,
                    "managed default endpoint reconcile failed after startup; retrying"
                );
                tokio::time::sleep(Duration::from_secs(attempt.min(10))).await;
            }
        }
    }
}

#[cfg(all(xp_missing_web_dist, test))]
fn main() -> Result<()> {
    anyhow::bail!("missing web/dist/index.html; run `cd web && bun run build`");
}

#[cfg(not(xp_missing_web_dist))]
fn main() -> Result<()> {
    // Configure glibc before Tokio creates worker threads and their allocator arenas.
    // musl and other allocators do not expose this glibc-specific control.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        // SAFETY: mallopt is called on the startup thread before constructing the runtime.
        anyhow::ensure!(
            unsafe { libc::mallopt(libc::M_ARENA_MAX, 2) } != 0,
            "cannot configure XP allocator arena limit"
        );
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> Result<()> {
    init_tracing();
    install_rustls_crypto_provider();
    reject_legacy_relay_probe_env()?;

    let cli = xp::config::Cli::parse();
    let cmd = cli.command.clone().unwrap_or(xp::config::Command::Run);
    let config = cli.config.clone();

    match cmd {
        xp::config::Command::Run => run_server(config).await,
        xp::config::Command::Init => init_cluster(&config),
        xp::config::Command::Join(args) => join_cluster(config, args.token).await,
        xp::config::Command::LoginLink => login_link(&config),
    }
}

fn init_cluster(config: &xp::config::Config) -> Result<()> {
    let meta = xp::cluster_metadata::ClusterMetadata::init_new_cluster(
        &config.data_dir,
        config.node_name.clone(),
        config.access_host.clone(),
        config.api_base_url.clone(),
    )?;

    let store = xp::state::JsonSnapshotStore::load_or_init(xp::state::StoreInit {
        data_dir: config.data_dir.clone(),
        bootstrap_node_id: Some(meta.node_id.clone()),
        bootstrap_node_name: meta.node_name.clone(),
        bootstrap_access_host: meta.access_host.clone(),
        bootstrap_api_base_url: meta.api_base_url.clone(),
    })?;

    if store.state().nodes.len() != 1 || !store.state().nodes.contains_key(&meta.node_id) {
        anyhow::bail!(
            "state.json already exists and is not compatible with newly initialized cluster metadata"
        );
    }

    Ok(())
}

fn login_link(config: &xp::config::Config) -> Result<()> {
    if config.admin_token_hash().is_none() {
        anyhow::bail!("admin token hash is not configured (XP_ADMIN_TOKEN_HASH is empty/invalid)");
    }
    if !config.api_base_url.starts_with("https://") {
        anyhow::bail!("--api-base-url must start with https://");
    }

    let cluster = xp::cluster_metadata::ClusterMetadata::load(&config.data_dir)?;
    let token_id = xp::id::new_ulid_string();
    let now = chrono::Utc::now();
    let jwt = xp::login_token::issue_login_token_jwt(
        &cluster.cluster_id,
        &token_id,
        now,
        &config.admin_token_hash,
    );

    let base = config.api_base_url.trim_end_matches('/');
    println!("{base}/login?login_token={jwt}");
    Ok(())
}

async fn join_cluster(config: xp::config::Config, join_token: String) -> Result<()> {
    use xp::cluster_identity::JoinToken;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct PendingJoin {
        token_id: String,
        node_name: String,
        access_host: String,
        api_base_url: String,
        key_pem: String,
        csr_pem: String,
    }

    let token = JoinToken::decode_base64url_json(&join_token)
        .map_err(|e| anyhow::anyhow!("decode join token: {e}"))?;
    let expected_node_id = token.token_id.clone();

    let pending_path = config.data_dir.join("cluster").join("pending-join.json");
    let node_name = config.node_name.clone();
    let access_host = config.access_host.clone();
    let api_base_url = config.api_base_url.clone();
    let pending = if pending_path.exists() {
        let pending: PendingJoin = serde_json::from_slice(&std::fs::read(&pending_path)?)?;
        if pending.token_id != expected_node_id
            || pending.node_name != node_name
            || pending.access_host != access_host
            || pending.api_base_url != api_base_url
        {
            anyhow::bail!("pending join belongs to another token or node configuration");
        }
        pending
    } else {
        let csr = xp::cluster_identity::generate_node_keypair_and_csr(&expected_node_id)?;
        let pending = PendingJoin {
            token_id: expected_node_id.clone(),
            node_name: node_name.clone(),
            access_host: access_host.clone(),
            api_base_url: api_base_url.clone(),
            key_pem: csr.key_pem,
            csr_pem: csr.csr_pem,
        };
        std::fs::create_dir_all(pending_path.parent().expect("pending join parent"))?;
        xp::cluster_metadata::write_atomic_private(
            &pending_path,
            &serde_json::to_vec_pretty(&pending)?,
        )?;
        pending
    };

    let url = format!(
        "{}/api/cluster/join",
        token.leader_api_base_url.trim_end_matches('/')
    );
    let cluster_ca = reqwest::Certificate::from_pem(token.cluster_ca_pem.as_bytes())?;
    let client = reqwest::Client::builder()
        .add_root_certificate(cluster_ca)
        .build()?;

    let req = serde_json::json!({
        "join_token": join_token,
        "node_name": node_name,
        "access_host": access_host,
        "api_base_url": api_base_url,
        "csr_pem": pending.csr_pem,
        "xmux_settings_v1": true,
    });

    let resp = client.post(url).json(&req).send().await?;
    if resp.status().is_client_error() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let _ = std::fs::remove_file(&pending_path);
        anyhow::bail!("join rejected: {status}: {body}");
    }
    let resp = resp.error_for_status()?.json::<serde_json::Value>().await?;

    let node_id = resp
        .get("node_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing node_id in join response"))?
        .to_string();
    let signed_cert_pem = resp
        .get("signed_cert_pem")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing signed_cert_pem in join response"))?
        .to_string();
    let leader_node_id = resp
        .get("leader_node_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing leader_node_id in join response"))?
        .to_string();
    let bootstrap_sender_ids = resp
        .get("bootstrap_sender_ids")
        .and_then(|v| v.as_array())
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().map(str::to_string))
                .filter(|id| !id.trim().is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|ids| !ids.is_empty())
        .unwrap_or_else(|| vec![leader_node_id.clone()]);
    let activation_deadline = resp
        .get("activation_deadline")
        .and_then(|value| value.as_str())
        .filter(|deadline| !deadline.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing activation_deadline in join response"))?
        .to_string();
    let cluster_ca_pem = resp
        .get("cluster_ca_pem")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing cluster_ca_pem in join response"))?
        .to_string();
    let cluster_ca_key_pem = resp
        .get("cluster_ca_key_pem")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing cluster_ca_key_pem in join response"))?
        .to_string();
    let xp_admin_token_hash = resp
        .get("xp_admin_token_hash")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("missing xp_admin_token_hash in join response"))?
        .to_string();
    let reverse_mesh_bootstrap = resp
        .get("reverse_mesh_bootstrap")
        .cloned()
        .map(serde_json::from_value::<xp::reverse_mesh::ReverseMeshBootstrapMarker>)
        .transpose()?;

    if node_id != expected_node_id {
        anyhow::bail!(
            "leader returned unexpected node_id: expected {expected_node_id}, got {node_id}"
        );
    }

    let paths = xp::cluster_metadata::ClusterPaths::new(&config.data_dir);
    std::fs::create_dir_all(&paths.dir)?;
    xp::cluster_metadata::write_atomic(&paths.cluster_ca_pem, cluster_ca_pem.as_bytes())?;
    xp::cluster_metadata::write_atomic_private(
        &paths.cluster_ca_key_pem,
        cluster_ca_key_pem.as_bytes(),
    )?;
    xp::cluster_metadata::write_atomic_private(
        &paths.admin_token_hash,
        xp_admin_token_hash.as_bytes(),
    )?;
    xp::cluster_metadata::write_atomic_private(&paths.node_key_pem, pending.key_pem.as_bytes())?;
    xp::cluster_metadata::write_atomic(&paths.node_csr_pem, pending.csr_pem.as_bytes())?;
    xp::cluster_metadata::write_atomic(&paths.node_cert_pem, signed_cert_pem.as_bytes())?;
    let bootstrap_marker = xp::raft::http_rpc::encode_bootstrap_sender_marker_with_reverse(
        &bootstrap_sender_ids,
        &activation_deadline,
        reverse_mesh_bootstrap.as_ref(),
    )?;
    xp::cluster_metadata::write_atomic_private(&paths.raft_bootstrap_sender, &bootstrap_marker)?;

    let meta = xp::cluster_metadata::ClusterMetadata {
        schema_version: xp::cluster_metadata::CLUSTER_METADATA_SCHEMA_VERSION,
        cluster_id: token.cluster_id,
        node_id: node_id.clone(),
        node_name,
        access_host,
        api_base_url,
        has_cluster_ca_key: true,
        is_bootstrap_node: Some(false),
    };
    meta.save(&config.data_dir)?;

    // A rejoin runs on a host that already holds Raft persistence from the identity it is
    // restoring. OpenRaft loads that WAL, vote and snapshot verbatim, so a stale vote or a log
    // prefix that diverged from the recovered cluster would let this node campaign or log an
    // entry the cluster cannot accept. A fresh join never has these files; a rejoin must drop
    // them before the authenticated runtime starts.
    let store_paths = xp::raft::storage::StorePaths::new(&config.data_dir);
    let had_raft_state = [
        &store_paths.wal_json,
        &store_paths.vote_json,
        &store_paths.committed_json,
        &store_paths.sm_meta_json,
        &store_paths.snapshot_meta_json,
        &store_paths.snapshot_data_json,
    ]
    .iter()
    .any(|path| path.exists());
    if had_raft_state {
        let raft_dir = store_paths
            .wal_json
            .parent()
            .and_then(std::path::Path::parent)
            .ok_or_else(|| anyhow::anyhow!("invalid raft store path"))?;
        if !raft_dir.ends_with("raft") {
            anyhow::bail!(
                "refusing to clear unexpected raft state directory: {}",
                raft_dir.display()
            );
        }
        std::fs::remove_dir_all(raft_dir)?;
        eprintln!(
            "cleared stale local Raft state for rejoin: {}",
            raft_dir.display()
        );
    }

    let _store = xp::state::JsonSnapshotStore::load_or_init(xp::state::StoreInit {
        data_dir: config.data_dir.clone(),
        bootstrap_node_id: Some(node_id),
        bootstrap_node_name: meta.node_name.clone(),
        bootstrap_access_host: meta.access_host.clone(),
        bootstrap_api_base_url: meta.api_base_url.clone(),
    })?;
    std::fs::remove_file(pending_path)?;

    Ok(())
}

async fn run_server(config: xp::config::Config) -> Result<()> {
    xp::mihomo_policy::MihomoResourcePolicy::validate_environment()
        .context("validate Mihomo private CIDR deployment policy")?;
    xp::prometheus_query::PrometheusQueryClient::from_config(&config)
        .map_err(|error| anyhow::anyhow!("invalid Prometheus query configuration: {error}"))?;
    // An unusable scrape hash disables the surface silently: the node answers 404 and stays out of
    // every target directory, which reads exactly like "nobody configured it".
    xp::metrics_publication::warn_if_scrape_hash_unusable(&config);
    let cluster = xp::cluster_metadata::ClusterMetadata::load(&config.data_dir)?;
    let cluster_ca_pem = cluster.read_cluster_ca_pem(&config.data_dir)?;
    let cluster_ca_key_pem_required = cluster
        .read_cluster_ca_key_pem(&config.data_dir)?
        .ok_or_else(|| anyhow::anyhow!("cluster ca key is not available on this node"))?;
    let node_cert_pem = cluster.read_node_cert_pem(&config.data_dir)?;
    let node_key_pem = cluster.read_node_key_pem(&config.data_dir)?;

    let config_arc = Arc::new(config.clone());
    let store = xp::state::JsonSnapshotStore::load_or_init(xp::state::StoreInit {
        data_dir: config.data_dir.clone(),
        bootstrap_node_id: Some(cluster.node_id.clone()),
        bootstrap_node_name: cluster.node_name.clone(),
        bootstrap_access_host: cluster.access_host.clone(),
        bootstrap_api_base_url: cluster.api_base_url.clone(),
    })?;
    // Do not start workers that can issue internal traffic before the durable auth epoch is valid.
    let persisted_member_count = store.list_nodes().len();
    xp::internal_auth_epoch::ensure_startup_epoch(&config.data_dir, persisted_member_count)?;
    let store = Arc::new(Mutex::new(store));

    let reconcile = xp::reconcile::spawn_reconciler(
        config_arc.clone(),
        store.clone(),
        cluster_ca_key_pem_required.clone(),
    );
    let mesh_enabled = store.lock().await.state().mesh_enabled;
    if cluster.should_bootstrap_raft() {
        reconcile.initialize_mesh_gate(mesh_enabled).await;
    } else {
        reconcile.hold_mesh_gate_until_raft_state().await;
    }
    let (xray_health, _xray_supervisor_task) =
        xp::xray_supervisor::spawn_xray_supervisor(config_arc.clone(), reconcile.clone());
    let (cloudflared_health, _cloudflared_supervisor_task) =
        xp::cloudflared_supervisor::spawn_cloudflared_supervisor(config_arc.clone());
    let (ddns_health, _ddns_supervisor_task) =
        xp::ddns::spawn_ddns_supervisor(config_arc.clone(), cloudflared_health.clone());
    let (node_runtime, _node_runtime_task) = xp::node_runtime::spawn_node_runtime_monitor(
        config_arc.clone(),
        cluster.node_id.clone(),
        xray_health.clone(),
        cloudflared_health.clone(),
        ddns_health,
    );
    let node_history = xp::node_history::NodeHistoryHandle::from_config(&config);
    let _node_history_local_task = xp::node_history::spawn_node_history_local_worker(
        config_arc.clone(),
        cluster.node_id.clone(),
        store.clone(),
        node_runtime.clone(),
        node_history.clone(),
    );

    let mesh_telemetry = xp::mesh_telemetry::MeshTelemetryHandle::load(&config.data_dir)
        .context("load local mesh telemetry")?;

    let raft_id = xp::raft::types::raft_node_id_from_ulid(&cluster.node_id)?;
    let raft_network = xp::raft::network_http::HttpNetworkFactory::try_new_mtls_with_mesh_auth(
        &cluster_ca_pem,
        &node_cert_pem,
        &node_key_pem,
        xp::raft::network_http::RaftMeshAuth {
            cluster_id: cluster.cluster_id.clone(),
            sender_id: cluster.node_id.clone(),
            cluster_ca_key_pem: cluster_ca_key_pem_required.clone(),
            cluster_ca_cert_pem: cluster_ca_pem.clone(),
            store: store.clone(),
        },
    )?
    .with_mesh_observability(mesh_telemetry.clone())
    .with_local_reverse_relay(
        cluster.node_id.clone(),
        format!("http://127.0.0.1:{}", config.bind.port()),
    )
    .with_mesh_gate_epoch(reconcile.mesh_gate(), reconcile.mesh_gate_epoch())
    .with_mesh_gate_lock(reconcile.mesh_gate_lock())
    .with_snapshot_install_reservation(reconcile.snapshot_installing())
    .with_mesh_epoch_barrier(reconcile.mesh_epoch_barrier());
    let mesh_client = raft_network.mesh_client();
    let raft = xp::raft::runtime::start_raft(
        &config.data_dir,
        cluster.cluster_id.clone(),
        raft_id,
        store.clone(),
        reconcile.clone(),
        raft_network,
    )
    .await?;

    let mut membership_metrics = raft.metrics();
    let membership_mesh_client = mesh_client.clone();
    tokio::spawn(async move {
        loop {
            let revision = xp::raft_membership_guard::membership_revision(
                &membership_metrics.borrow().clone(),
            )
            .ok();
            membership_mesh_client
                .set_membership_revision(revision)
                .await;
            if membership_metrics.changed().await.is_err() {
                break;
            }
        }
    });

    let raft_node_meta = xp::raft::types::NodeMeta {
        name: cluster.node_name.clone(),
        api_base_url: cluster.api_base_url.clone(),
        raft_endpoint: cluster.api_base_url.clone(),
    };

    if cluster.should_bootstrap_raft() {
        let was_initialized = raft
            .raft()
            .is_initialized()
            .await
            .map_err(|e| anyhow::anyhow!("raft is_initialized: {e}"))?;
        let bootstrap_node_missing = !store
            .lock()
            .await
            .list_nodes()
            .iter()
            .any(|node| node.node_id == cluster.node_id);
        raft.initialize_single_node_if_needed(raft_id, raft_node_meta)
            .await?;
        let local_membership = raft
            .raft()
            .metrics()
            .borrow()
            .membership_config
            .membership()
            .voter_ids()
            .any(|voter_id| voter_id == raft_id);
        if !was_initialized || (bootstrap_node_missing && local_membership) {
            // Ensure the bootstrap node exists in the Raft state machine so future joiners can
            // replicate the full node list. Without this, a joiner would only ever see itself
            // unless the leader later emits an explicit UpsertNode for the bootstrap node.
            let node = xp::domain::Node {
                node_id: cluster.node_id.clone(),
                node_name: cluster.node_name.clone(),
                access_host: cluster.access_host.clone(),
                api_base_url: cluster.api_base_url.clone(),
                quota_limit_bytes: 0,
                quota_reset: xp::domain::NodeQuotaReset::default(),
            };
            bootstrap_upsert_node(raft.raft(), node).await?;
        }
    }

    let explicit_managed_default_spec =
        xp::managed_default_endpoints::ManagedDefaultEndpointsSpec {
            vless: xp::managed_default_endpoints::build_default_vless_endpoint_spec(
                config.default_vless_port,
                &config.access_host,
                config.default_vless_server_names.as_deref(),
                config.default_vless_fingerprint.as_deref(),
                config.vless_canary_bind,
            )?,
            ss: xp::managed_default_endpoints::build_default_ss_endpoint_spec(
                config.default_ss_port,
            )?,
        };
    let endpoints = {
        let store = store.lock().await;
        store
            .list_endpoints()
            .into_iter()
            .filter(|endpoint| endpoint.node_id == cluster.node_id)
            .collect::<Vec<_>>()
    };
    let managed_default_state =
        xp::managed_default_endpoints::load_managed_default_endpoints_state(&config.data_dir)
            .context("load managed default endpoint state")?;
    let mut managed_default_intent =
        xp::managed_default_endpoints::resolve_host_managed_default_endpoints_intent(
            &explicit_managed_default_spec,
            &endpoints,
            &config.access_host,
            config.vless_canary_bind,
            &managed_default_state,
        )?;
    let (managed_canary, vless_https_canary_task) = if matches!(
        managed_default_intent.vless,
        xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Manage { .. }
            | xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Preserve { .. }
    ) {
        let canary_result = xp::vless_https_canary::spawn(
            config_arc.clone(),
            store.clone(),
            cluster.node_id.clone(),
            cluster.cluster_id.clone(),
            cluster_ca_key_pem_required.clone(),
            cluster_ca_pem.clone(),
        )
        .await;
        if disable_managed_vless_reconcile_for_canary_result(
            matches!(
                managed_default_intent.vless,
                xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Manage { .. }
                    | xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Preserve { .. }
            ),
            &canary_result,
        ) {
            match &canary_result {
                Ok(None) => {
                    tracing::warn!(
                        "vless https canary is disabled; skipping managed default VLESS reconcile"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "vless https canary preparation failed; skipping managed default VLESS reconcile"
                    );
                }
                Ok(Some(_)) => {}
            }
            managed_default_intent.vless =
                xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip;
        }
        xp::native_proxy_supervisor::managed_tls_fallback(canary_result, config.vless_canary_bind)
    } else {
        xp::vless_https_canary::persist_disabled_status(
            &config.data_dir,
            config.vless_canary_bind,
        )?;
        (
            xp::native_proxy_supervisor::disabled_managed_tls_fallback(),
            None,
        )
    };

    let raft_facade: Arc<dyn xp::raft::app::RaftFacade> =
        Arc::new(xp::raft::app::ForwardingRaftFacade::try_new(
            raft.raft(),
            mesh_client.clone(),
            cluster_ca_key_pem_required.clone(),
            &cluster_ca_pem,
            cluster.cluster_id.clone(),
            cluster.node_id.clone(),
            store.clone(),
        )?);
    let pending_managed_default_reconcile =
        should_reconcile_managed_defaults_at_startup(&managed_default_intent)
            .then_some(managed_default_intent);
    let startup_raft_facade = raft_facade.clone();
    let membership_guard_raft_facade = raft_facade.clone();
    let (geo_db_update, _geo_db_update_task) =
        xp::ip_geo_db::spawn_geo_db_update_worker(config_arc.clone(), store.clone())?;
    let _quota = xp::quota::spawn_quota_worker(
        config_arc.clone(),
        store.clone(),
        reconcile.clone(),
        geo_db_update.resolver(),
    );
    let _node_history_remote_sync_task = xp::node_history::spawn_node_history_remote_sync_worker(
        cluster.cluster_id.clone(),
        cluster.node_id.clone(),
        store.clone(),
        node_history.clone(),
        cluster_ca_key_pem_required.clone(),
        cluster_ca_pem.clone(),
        mesh_client.clone(),
    );
    let _node_history_deletion_recovery_task =
        xp::node_history::spawn_node_history_deletion_recovery_worker(
            cluster.node_id.clone(),
            store.clone(),
            node_history.clone(),
            raft_facade.clone(),
        );

    let probe_secret = cluster_ca_key_pem_required.clone();
    let endpoint_probe = xp::endpoint_probe::spawn_endpoint_probe_worker(
        cluster.node_id.clone(),
        store.clone(),
        raft_facade.clone(),
        probe_secret,
        config.endpoint_probe_skip_self_test,
    );
    let (node_egress_probe, _node_egress_probe_task) =
        xp::node_egress_probe::spawn_node_egress_probe_worker(
            config_arc.clone(),
            cluster.node_id.clone(),
            store.clone(),
            raft_facade.clone(),
        )?;
    let _vless_https_canary_task = vless_https_canary_task;
    reconcile.initialize_managed_canary(managed_canary.clone());
    let membership_guard_cleanup = xp::raft_membership_guard::MembershipRemovalCleanup {
        local_raft_node_id: raft_id,
        local_node_id: cluster.node_id.clone(),
        node_history: node_history.clone(),
        reconcile: reconcile.clone(),
    };
    let _raft_membership_guard_task = xp::raft_membership_guard::spawn_membership_voter_guard(
        membership_guard_raft_facade,
        store.clone(),
        membership_guard_cleanup,
        Duration::from_secs(60),
    );
    let _join_coordinator_task =
        xp::join_coordinator::spawn_join_coordinator(raft_facade.clone(), store.clone());

    let startup_reconcile = reconcile.clone();
    let startup_node_id = cluster.node_id.clone();
    let startup_ca_key = cluster_ca_key_pem_required.clone();
    let app = xp::http::build_router_with_mesh_telemetry(
        config.clone(),
        store.clone(),
        reconcile,
        xray_health,
        cloudflared_health,
        node_runtime,
        node_history,
        endpoint_probe,
        node_egress_probe,
        cluster,
        cluster_ca_pem,
        Some(cluster_ca_key_pem_required),
        raft_facade,
        Some(raft.raft()),
        geo_db_update,
        mesh_telemetry,
        mesh_client,
    )
    .0
    .layer(TraceLayer::new_for_http());

    info!(
        bind = %config.bind,
        data_dir = %config.data_dir.display(),
        "starting xp"
    );
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let startup_native_snapshot = {
        let store_guard = store.lock().await;
        let users = store_guard
            .list_users()
            .into_iter()
            .map(|user| (user.user_id.clone(), user))
            .collect();
        let memberships: Vec<xp::state::NodeUserEndpointMembership> = store_guard
            .state()
            .node_user_endpoint_memberships
            .iter()
            .cloned()
            .collect();
        let memberships =
            xp::reconcile::effective_memberships_for_store(&store_guard, &memberships);
        (store_guard.list_endpoints(), users, memberships)
    };
    xp::native_proxy_supervisor::publish_reconciled_snapshot(
        &startup_node_id,
        &startup_native_snapshot.0,
        &startup_native_snapshot.1,
        &startup_native_snapshot.2,
        &startup_ca_key,
        Some(&managed_canary),
    )
    .await;
    // Ensure the first reconcile runs after Raft/store startup. This is required for native
    // snapshot publication when Xray is intentionally stopped during a runtime handoff.
    startup_reconcile.request_full();
    if let Some(startup_managed_default_intent) = pending_managed_default_reconcile {
        let data_dir = config.data_dir.clone();
        let raft_facade = startup_raft_facade;
        let store = store.clone();
        let node_id = startup_node_id;
        tokio::spawn(async move {
            reconcile_managed_defaults_with_startup_retries(
                data_dir,
                node_id,
                store,
                startup_managed_default_intent,
                raft_facade,
            )
            .await;
        });
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    fmt().with_env_filter(filter).compact().init();
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn wait_for_raft_leader(
    mut metrics: watch::Receiver<
        openraft::RaftMetrics<xp::raft::types::NodeId, xp::raft::types::NodeMeta>,
    >,
    timeout: Duration,
) -> anyhow::Result<()> {
    let started_at = Instant::now();
    loop {
        let snapshot = metrics.borrow().clone();
        if matches!(snapshot.state, openraft::ServerState::Leader) {
            return Ok(());
        }
        let elapsed = Instant::now().duration_since(started_at);
        if elapsed >= timeout {
            anyhow::bail!(
                "timeout waiting for raft leader: state={:?}",
                snapshot.state
            );
        }
        let remaining = timeout - elapsed;
        tokio::time::timeout(remaining, metrics.changed())
            .await
            .map_err(|_| anyhow::anyhow!("timeout waiting for raft leader"))?
            .map_err(|e| anyhow::anyhow!("raft metrics channel closed: {e}"))?;
    }
}

async fn bootstrap_upsert_node(
    raft: openraft::Raft<xp::raft::types::TypeConfig>,
    node: xp::domain::Node,
) -> anyhow::Result<()> {
    wait_for_raft_leader(raft.metrics(), Duration::from_secs(30)).await?;

    let mut backoff = Duration::from_millis(100);
    for attempt in 0..5u8 {
        match raft
            .client_write(xp::state::DesiredStateCommand::UpsertNode {
                node: node.clone(),
                join_session: None,
            })
            .await
        {
            Ok(_resp) => return Ok(()),
            Err(err) => {
                if let Some(openraft::error::ClientWriteError::ForwardToLeader(_)) = err.api_error()
                {
                    tracing::warn!(
                        attempt,
                        backoff_ms = backoff.as_millis(),
                        "bootstrap upsert_node forwarded; retrying"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = std::cmp::min(backoff * 2, Duration::from_secs(2));
                    continue;
                }
                return Err(anyhow::anyhow!("bootstrap raft upsert_node: {err}"));
            }
        }
    }

    anyhow::bail!("bootstrap raft upsert_node: leader not available after retries");
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
    use rustls::crypto::CryptoProvider;
    use time::OffsetDateTime;

    #[tokio::test]
    async fn installs_rustls_provider_before_tls_setup() {
        install_rustls_crypto_provider();
        assert!(CryptoProvider::get_default().is_some());

        let mut params = CertificateParams::new(vec!["canary.example.com".to_string()]).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, "canary.example.com");
        params.not_before = OffsetDateTime::now_utc() - time::Duration::days(1);
        params.not_after = OffsetDateTime::now_utc() + time::Duration::days(30);

        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&key).unwrap();
        let _ = axum_server::tls_rustls::RustlsConfig::from_pem(
            cert.pem().into_bytes(),
            key.serialize_pem().into_bytes(),
        )
        .await
        .unwrap();
    }

    #[test]
    fn reject_legacy_relay_probe_env_fails_when_old_vars_exist() {
        let key = "XP_RELAY_PROBE_BIND";
        let original = std::env::var_os(key);
        unsafe { std::env::set_var(key, "127.0.0.1:443") };

        let result = super::reject_legacy_relay_probe_env();

        match original {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        }

        let err = result.expect_err("legacy relay-probe env must be rejected");
        assert!(
            err.to_string()
                .contains("XP_RELAY_PROBE_* has been removed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn disable_managed_vless_reconcile_when_canary_is_disabled() {
        let result: anyhow::Result<Option<std::thread::JoinHandle<()>>> = Ok(None);
        assert!(super::disable_managed_vless_reconcile_for_canary_result(
            true, &result
        ));
    }

    #[test]
    fn keep_managed_vless_reconcile_when_canary_handle_exists() {
        let handle = std::thread::spawn(|| {});
        let result: anyhow::Result<Option<std::thread::JoinHandle<()>>> = Ok(Some(handle));
        assert!(!super::disable_managed_vless_reconcile_for_canary_result(
            true, &result
        ));
        let Ok(Some(handle)) = result else {
            panic!("test fixture should keep the canary handle");
        };
        handle.join().unwrap();
    }

    #[test]
    fn do_not_disable_when_vless_is_not_managed() {
        let result: anyhow::Result<Option<std::thread::JoinHandle<()>>> = Ok(None);
        assert!(!super::disable_managed_vless_reconcile_for_canary_result(
            false, &result
        ));
    }

    #[test]
    fn startup_reconcile_runs_when_any_managed_default_intent_is_not_skip() {
        let manage_vless = xp::managed_default_endpoints::ManagedDefaultEndpointsIntent {
            vless: xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Manage {
                spec: xp::managed_default_endpoints::DefaultVlessEndpointSpec {
                    port: 53844,
                    reality_dest: "127.0.0.1:39043".to_string(),
                    server_names: xp_test_fixtures::primary_server_names(),
                    server_names_source: xp::protocol::RealityServerNamesSource::Manual,
                    fingerprint: "chrome".to_string(),
                },
                source: xp::managed_default_endpoints::ManagedDefaultEndpointSource::Explicit,
            },
            ss: xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip,
        };
        assert!(super::should_reconcile_managed_defaults_at_startup(
            &manage_vless
        ));

        let manage_ss = xp::managed_default_endpoints::ManagedDefaultEndpointsIntent {
            vless: xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip,
            ss: xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Manage {
                spec: xp::managed_default_endpoints::DefaultSsEndpointSpec { port: 53845 },
                source: xp::managed_default_endpoints::ManagedDefaultEndpointSource::Explicit,
            },
        };
        assert!(super::should_reconcile_managed_defaults_at_startup(
            &manage_ss
        ));
    }

    #[test]
    fn startup_reconcile_skips_when_all_managed_default_intents_are_skip() {
        let intent = xp::managed_default_endpoints::ManagedDefaultEndpointsIntent {
            vless: xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip,
            ss: xp::managed_default_endpoints::ManagedDefaultEndpointIntent::Skip,
        };
        assert!(!super::should_reconcile_managed_defaults_at_startup(
            &intent
        ));
    }
}
