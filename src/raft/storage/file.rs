use std::{
    collections::BTreeMap,
    fmt::Debug,
    ops::RangeBounds,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    raft::types::ClientResponse,
    raft::types::{Entry, LogId, NodeId, SnapshotMeta, StoredMembership, TypeConfig, Vote},
    reconcile::ReconcileHandle,
    state::{DesiredStateCommand, JsonSnapshotStore},
};
use futures_util::StreamExt as _;
use openraft::entry::RaftEntry as _;
use openraft::{
    EntryPayload, ErrorSubject, ErrorVerb, LogState, RaftLogReader,
    storage::{IOFlushed, RaftLogStorage, RaftStateMachine},
};
use tokio::sync::Mutex;
mod legacy_mesh;
mod snapshot_install;

type Snapshot = openraft::type_config::alias::SnapshotOf<TypeConfig, std::io::Cursor<Vec<u8>>>;

fn endpoint_requires_inbound_rebuild(
    previous: &crate::domain::Endpoint,
    next: &crate::domain::Endpoint,
) -> bool {
    if previous.port != next.port {
        return true;
    }
    let mut previous_meta = previous.meta.clone();
    let mut next_meta = next.meta.clone();
    if let Some(object) = previous_meta.as_object_mut() {
        object.remove("mihomo_xmux");
    }
    if let Some(object) = next_meta.as_object_mut() {
        object.remove("mihomo_xmux");
    }
    previous_meta != next_meta
}

#[derive(Debug, Clone)]
pub struct StorePaths {
    pub wal_json: PathBuf,
    pub vote_json: PathBuf,
    pub committed_json: PathBuf,
    pub sm_meta_json: PathBuf,
    pub snapshot_meta_json: PathBuf,
    pub snapshot_data_json: PathBuf,
}
impl StorePaths {
    pub fn new(data_dir: &Path) -> Self {
        let raft_dir = data_dir.join("raft");
        let wal_dir = raft_dir.join("wal");
        let snapshot_dir = raft_dir.join("snapshots");
        Self {
            wal_json: wal_dir.join("log.json"),
            vote_json: wal_dir.join("vote.json"),
            committed_json: wal_dir.join("committed.json"),
            sm_meta_json: raft_dir.join("state_machine.json"),
            snapshot_meta_json: snapshot_dir.join("current_meta.json"),
            snapshot_data_json: snapshot_dir.join("current_snapshot.json"),
        }
    }
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        if let Some(parent) = self.wal_json.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(parent) = self.snapshot_meta_json.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PersistedWal {
    #[serde(default)]
    last_purged_log_id: Option<LogId>,
    #[serde(default)]
    entries: Vec<Entry>,
}
#[derive(serde::Serialize)]
struct BorrowedWal<'a> {
    last_purged_log_id: Option<LogId>,
    entries: Vec<&'a Entry>,
}
impl PersistedWal {
    fn empty() -> Self {
        Self {
            last_purged_log_id: None,
            entries: Vec::new(),
        }
    }
}
#[derive(Debug)]
struct WalInner {
    last_purged_log_id: Option<LogId>,
    entries: BTreeMap<u64, Entry>,
    vote: Option<Vote>,
    committed: Option<LogId>,
}
impl WalInner {
    fn last_log_id(&self) -> Option<LogId> {
        self.entries
            .iter()
            .next_back()
            .map(|(_idx, ent)| ent.log_id)
            .or(self.last_purged_log_id)
    }
}
#[derive(Debug, Clone)]
pub struct FileLogStore {
    paths: StorePaths,
    inner: Arc<Mutex<WalInner>>,
}

impl FileLogStore {
    pub async fn open(data_dir: &Path, _node_id: NodeId) -> Result<Self, std::io::Error> {
        let paths = StorePaths::new(data_dir);
        paths
            .ensure_dirs()
            .map_err(|e| io_err(ErrorSubject::Store, ErrorVerb::Write, e))?;

        let sm_meta = read_json::<PersistedStateMachineMeta>(&paths.sm_meta_json)
            .await
            .map_err(|e| io_err(ErrorSubject::StateMachine, ErrorVerb::Read, e))?;
        let last_applied_index = sm_meta
            .as_ref()
            .and_then(|meta| meta.last_applied.as_ref().map(|log_id| log_id.index));

        let (wal, wal_rewritten) = read_wal_with_compat(&paths.wal_json, last_applied_index)
            .await
            .map_err(|e| io_err(ErrorSubject::Logs, ErrorVerb::Read, e))?;
        let vote = read_json::<Vote>(&paths.vote_json)
            .await
            .map_err(|e| io_err(ErrorSubject::Vote, ErrorVerb::Read, e))?;
        let committed = read_json::<LogId>(&paths.committed_json)
            .await
            .map_err(|e| io_err(ErrorSubject::Store, ErrorVerb::Read, e))?;

        let entries = wal
            .entries
            .into_iter()
            .map(|ent| (ent.log_id.index, ent))
            .collect::<BTreeMap<_, _>>();

        if wal_rewritten {
            write_json(
                &paths.wal_json,
                &PersistedWal {
                    last_purged_log_id: wal.last_purged_log_id,
                    entries: entries.values().cloned().collect(),
                },
            )
            .await
            .map_err(|e| io_err(ErrorSubject::Logs, ErrorVerb::Write, e))?;
        }

        Ok(Self {
            paths,
            inner: Arc::new(Mutex::new(WalInner {
                last_purged_log_id: wal.last_purged_log_id,
                entries,
                vote,
                committed,
            })),
        })
    }

    async fn persist_wal(&self) -> Result<(), std::io::Error> {
        let inner = self.inner.lock().await;
        let wal = BorrowedWal {
            last_purged_log_id: inner.last_purged_log_id,
            entries: inner.entries.values().collect(),
        };
        write_json(&self.paths.wal_json, &wal)
            .await
            .map_err(|e| io_err(ErrorSubject::Logs, ErrorVerb::Write, e))?;
        Ok(())
    }

    async fn persist_vote(&self) -> Result<(), std::io::Error> {
        let inner = self.inner.lock().await;
        if let Some(vote) = &inner.vote {
            write_json(&self.paths.vote_json, vote)
                .await
                .map_err(|e| io_err(ErrorSubject::Vote, ErrorVerb::Write, e))?;
        }
        Ok(())
    }

    async fn persist_committed(&self) -> Result<(), std::io::Error> {
        let inner = self.inner.lock().await;
        if let Some(committed) = &inner.committed {
            write_json(&self.paths.committed_json, committed)
                .await
                .map_err(|e| io_err(ErrorSubject::Store, ErrorVerb::Write, e))?;
        }
        Ok(())
    }
}
impl RaftLogReader<TypeConfig> for FileLogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + openraft::OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry>, std::io::Error> {
        let inner = self.inner.lock().await;
        let mut out = Vec::new();
        for (_idx, ent) in inner.entries.range(range) {
            out.push(ent.clone());
        }
        Ok(out)
    }

    async fn read_vote(&mut self) -> Result<Option<Vote>, std::io::Error> {
        let inner = self.inner.lock().await;
        Ok(inner.vote)
    }
}
impl RaftLogStorage<TypeConfig> for FileLogStore {
    type LogReader = FileLogStore;
    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, std::io::Error> {
        let inner = self.inner.lock().await;
        Ok(LogState {
            last_purged_log_id: inner.last_purged_log_id,
            last_log_id: inner.last_log_id(),
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }
    async fn save_vote(&mut self, vote: &Vote) -> Result<(), std::io::Error> {
        {
            let mut inner = self.inner.lock().await;
            inner.vote = Some(*vote);
        }
        self.persist_vote().await?;
        Ok(())
    }
    async fn save_committed(&mut self, committed: Option<LogId>) -> Result<(), std::io::Error> {
        {
            let mut inner = self.inner.lock().await;
            inner.committed = committed;
        }
        self.persist_committed().await?;
        Ok(())
    }
    async fn read_committed(&mut self) -> Result<Option<LogId>, std::io::Error> {
        let inner = self.inner.lock().await;
        Ok(inner.committed)
    }
    async fn append<I>(
        &mut self,
        entries: I,
        callback: IOFlushed<TypeConfig>,
    ) -> Result<(), std::io::Error>
    where
        I: IntoIterator<Item = Entry> + openraft::OptionalSend,
        I::IntoIter: openraft::OptionalSend,
    {
        {
            let mut inner = self.inner.lock().await;
            for ent in entries {
                inner.entries.insert(ent.log_id.index, ent);
            }
        }

        let res = self.persist_wal().await;
        callback.io_completed(
            res.as_ref()
                .map(|_| ())
                .map_err(|e| std::io::Error::new(e.kind(), e.to_string())),
        );
        res
    }
    async fn truncate_after(&mut self, last_log_id: Option<LogId>) -> Result<(), std::io::Error> {
        {
            let mut inner = self.inner.lock().await;
            let start = last_log_id.map(|id| id.index + 1).unwrap_or(0);
            inner.entries.split_off(&start);
        }
        self.persist_wal().await
    }
    async fn purge(&mut self, log_id: LogId) -> Result<(), std::io::Error> {
        {
            let mut inner = self.inner.lock().await;
            let keys: Vec<u64> = inner
                .entries
                .range(..=log_id.index)
                .map(|(k, _)| *k)
                .collect();
            for k in keys {
                inner.entries.remove(&k);
            }
            inner.last_purged_log_id = Some(log_id);
        }
        self.persist_wal().await
    }
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PersistedStateMachineMeta {
    last_applied: Option<LogId>,
    last_membership: StoredMembership,
    #[serde(default)]
    mesh_state_applied: Option<bool>,
    #[serde(default)]
    snapshot_install_pending: bool,
}

#[derive(serde::Serialize)]
struct PersistedSnapshotMeta {
    last_log_id: Option<LogId>,
    last_membership: StoredMembership,
    snapshot_id: String,
}

pub(crate) fn snapshot_meta_json_bytes(meta: &SnapshotMeta) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec_pretty(&PersistedSnapshotMeta {
        last_log_id: meta.last_log_id,
        last_membership: meta.last_membership.clone(),
        snapshot_id: legacy_mesh::snapshot_identity(meta),
    })
}

async fn write_snapshot_meta(path: &Path, meta: &SnapshotMeta) -> Result<(), std::io::Error> {
    let bytes = snapshot_meta_json_bytes(meta).map_err(std::io::Error::other)?;
    write_owned_bytes(path.to_path_buf(), bytes).await
}
#[derive(Debug)]
struct StateMachineInner {
    last_applied: Option<LogId>,
    last_membership: StoredMembership,
    mesh_state_applied: bool,
    snapshot_install_pending: bool,
}
#[derive(Debug, Clone)]
pub struct FileStateMachine {
    store: Arc<Mutex<JsonSnapshotStore>>,
    reconcile: ReconcileHandle,
    paths: StorePaths,
    inner: Arc<Mutex<StateMachineInner>>,
}
impl FileStateMachine {
    pub async fn open(
        data_dir: &Path,
        store: Arc<Mutex<JsonSnapshotStore>>,
        reconcile: ReconcileHandle,
    ) -> Result<Self, std::io::Error> {
        let paths = StorePaths::new(data_dir);
        paths
            .ensure_dirs()
            .map_err(|e| io_err(ErrorSubject::Store, ErrorVerb::Write, e))?;

        let meta = read_json::<PersistedStateMachineMeta>(&paths.sm_meta_json)
            .await
            .map_err(|e| io_err(ErrorSubject::StateMachine, ErrorVerb::Read, e))?;

        let mesh_state_applied = match meta.as_ref() {
            Some(m) if m.snapshot_install_pending => false,
            Some(m) => match m.mesh_state_applied {
                Some(true) => {
                    let (snapshot_meta_exists, snapshot_data_exists) = match (
                        tokio::fs::try_exists(&paths.snapshot_meta_json).await,
                        tokio::fs::try_exists(&paths.snapshot_data_json).await,
                    ) {
                        (Ok(meta_exists), Ok(data_exists)) => (meta_exists, data_exists),
                        // An existence-check error is unverifiable snapshot state. Force the
                        // validation path, which fails closed if either file cannot be read.
                        _ => (true, true),
                    };
                    if snapshot_meta_exists || snapshot_data_exists {
                        legacy_mesh::validate_persisted_snapshot(&paths).await
                    } else {
                        // A normal authenticated apply may be persisted before any local
                        // snapshot exists; its marker is sufficient evidence in that case.
                        true
                    }
                }
                Some(false) => false,
                None => legacy_mesh::infer_state_applied(&paths, m).await,
            },
            None => false,
        };
        if meta.is_some() && !mesh_state_applied {
            // `main` may initialize a bootstrap node's gate before the state machine opens.
            // Persisted pending, false, or unverifiable evidence must override that default.
            reconcile.hold_mesh_gate_until_raft_state().await;
        }
        let (last_applied, last_membership) = meta
            .as_ref()
            .map(|m| (m.last_applied, m.last_membership.clone()))
            .unwrap_or((None, StoredMembership::default()));

        Ok(Self {
            store,
            reconcile,
            paths,
            inner: Arc::new(Mutex::new(StateMachineInner {
                last_applied,
                last_membership,
                mesh_state_applied,
                snapshot_install_pending: meta.as_ref().is_some_and(|m| m.snapshot_install_pending),
            })),
        })
    }

    async fn persist_meta(&self) -> Result<(), std::io::Error> {
        let inner = self.inner.lock().await;
        let meta = PersistedStateMachineMeta {
            last_applied: inner.last_applied,
            last_membership: inner.last_membership.clone(),
            mesh_state_applied: Some(inner.mesh_state_applied),
            snapshot_install_pending: inner.snapshot_install_pending,
        };
        write_json(&self.paths.sm_meta_json, &meta)
            .await
            .map_err(|e| io_err(ErrorSubject::StateMachine, ErrorVerb::Write, e))?;
        Ok(())
    }
}
#[derive(Debug)]
pub struct FileSnapshotBuilder {
    store: Arc<Mutex<JsonSnapshotStore>>,
    inner: Arc<Mutex<StateMachineInner>>,
    paths: StorePaths,
}

impl openraft::RaftSnapshotBuilder<TypeConfig> for FileSnapshotBuilder {
    type SnapshotData = std::io::Cursor<Vec<u8>>;

    async fn build_snapshot(&mut self) -> Result<Snapshot, std::io::Error> {
        let (last_applied, last_membership, mesh_state_applied) = {
            let inner = self.inner.lock().await;
            (
                inner.last_applied,
                inner.last_membership.clone(),
                inner.mesh_state_applied,
            )
        };
        let state = {
            let store = self.store.lock().await;
            store.state().clone()
        };

        let snapshot_id = crate::raft::types::snapshot_id_for_log_id(last_applied.as_ref());
        let payload = serde_json::json!({
            "state": state,
            "mesh_state_applied": mesh_state_applied,
            "snapshot_id": snapshot_id,
            "last_log_id": last_applied,
        });
        let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| {
            io_err(
                ErrorSubject::Snapshot(None),
                ErrorVerb::Write,
                std::io::Error::other(e),
            )
        })?;

        let meta = SnapshotMeta {
            last_log_id: last_applied,
            last_membership,
        };

        write_bytes(&self.paths.snapshot_data_json, &bytes)
            .await
            .map_err(|e| io_err(ErrorSubject::Snapshot(None), ErrorVerb::Write, e))?;
        write_snapshot_meta(&self.paths.snapshot_meta_json, &meta)
            .await
            .map_err(|e| io_err(ErrorSubject::Snapshot(None), ErrorVerb::Write, e))?;

        Ok(Snapshot {
            meta,
            snapshot: std::io::Cursor::new(bytes),
        })
    }
}
impl RaftStateMachine<TypeConfig> for FileStateMachine {
    type SnapshotData = std::io::Cursor<Vec<u8>>;
    type SnapshotBuilder = FileSnapshotBuilder;

    async fn applied_state(&mut self) -> Result<(Option<LogId>, StoredMembership), std::io::Error> {
        let (last_applied, last_membership, mesh_state_applied) = {
            let inner = self.inner.lock().await;
            (
                inner.last_applied,
                inner.last_membership.clone(),
                inner.mesh_state_applied,
            )
        };
        if mesh_state_applied {
            let mesh_enabled = self.store.lock().await.state().mesh_enabled;
            let _ = self
                .reconcile
                .initialize_mesh_gate_if_unset_until(
                    mesh_enabled,
                    Instant::now() + Duration::from_secs(3),
                )
                .await;
        }
        Ok((last_applied, last_membership))
    }
    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), std::io::Error>
    where
        Strm: futures_util::Stream<
                Item = Result<openraft::storage::EntryResponder<TypeConfig>, std::io::Error>,
            > + Unpin
            + openraft::OptionalSend,
    {
        let mut responses = Vec::new();
        while let Some(item) = entries.next().await {
            let (entry, responder) = item?;
            let log_id = entry.log_id;
            if let Some(membership) = entry.get_membership() {
                let mut inner = self.inner.lock().await;
                inner.last_membership = StoredMembership::new(Some(log_id), membership);
            }
            let normal_entry = matches!(&entry.payload, EntryPayload::Normal(_));
            let mut mesh_gate_update = None;
            let mesh_state_applied = normal_entry;
            let resp = match entry.payload {
                EntryPayload::Normal(cmd) => {
                    let mut store = self.store.lock().await;
                    let rebuild_inbound = match &cmd {
                        DesiredStateCommand::UpsertEndpoint { endpoint, .. } => store
                            .get_endpoint(&endpoint.endpoint_id)
                            .filter(|existing| {
                                endpoint_requires_inbound_rebuild(existing, endpoint)
                            })
                            .map(|_| endpoint.endpoint_id.clone()),
                        _ => None,
                    };
                    let membership_keys_before: Option<std::collections::BTreeSet<String>> =
                        match &cmd {
                            DesiredStateCommand::ReplaceUserAccess { user_id, .. }
                            | DesiredStateCommand::DeleteUser { user_id } => Some(
                                store
                                    .state()
                                    .node_user_endpoint_memberships
                                    .iter()
                                    .filter(|m| m.user_id == *user_id)
                                    .map(|m| {
                                        crate::state::membership_key(&m.user_id, &m.endpoint_id)
                                    })
                                    .collect(),
                            ),
                            DesiredStateCommand::DeleteEndpoint { endpoint_id } => Some(
                                store
                                    .state()
                                    .node_user_endpoint_memberships
                                    .iter()
                                    .filter(|m| m.endpoint_id == *endpoint_id)
                                    .map(|m| {
                                        crate::state::membership_key(&m.user_id, &m.endpoint_id)
                                    })
                                    .collect(),
                            ),
                            _ => None,
                        };
                    match cmd.apply(store.state_mut()) {
                        Ok(apply_result) => {
                            store.save().map_err(|e| {
                                io_err(
                                    ErrorSubject::StateMachine,
                                    ErrorVerb::Write,
                                    std::io::Error::other(e.to_string()),
                                )
                            })?;
                            mesh_gate_update = Some((
                                matches!(&cmd, DesiredStateCommand::SetMeshEnabled { .. }),
                                store.state().mesh_enabled,
                            ));
                            if let Some(endpoint_id) = rebuild_inbound {
                                self.reconcile.request_rebuild_inbound(endpoint_id);
                            }

                            if let Some(before) = membership_keys_before {
                                let after: std::collections::BTreeSet<String> = match &cmd {
                                    DesiredStateCommand::ReplaceUserAccess { user_id, .. }
                                    | DesiredStateCommand::DeleteUser { user_id } => store
                                        .state()
                                        .node_user_endpoint_memberships
                                        .iter()
                                        .filter(|m| m.user_id == *user_id)
                                        .map(|m| {
                                            crate::state::membership_key(&m.user_id, &m.endpoint_id)
                                        })
                                        .collect(),
                                    DesiredStateCommand::DeleteEndpoint { endpoint_id } => store
                                        .state()
                                        .node_user_endpoint_memberships
                                        .iter()
                                        .filter(|m| m.endpoint_id == *endpoint_id)
                                        .map(|m| {
                                            crate::state::membership_key(&m.user_id, &m.endpoint_id)
                                        })
                                        .collect(),
                                    _ => std::collections::BTreeSet::new(),
                                };

                                for membership_key in before.difference(&after) {
                                    store.clear_membership_usage(membership_key).map_err(|e| {
                                        io_err(
                                            ErrorSubject::StateMachine,
                                            ErrorVerb::Write,
                                            std::io::Error::other(e.to_string()),
                                        )
                                    })?;
                                    store
                                        .clear_membership_inbound_ip_usage(membership_key)
                                        .map_err(|e| {
                                            io_err(
                                                ErrorSubject::StateMachine,
                                                ErrorVerb::Write,
                                                std::io::Error::other(e.to_string()),
                                            )
                                        })?;
                                }
                            }

                            match &cmd {
                                DesiredStateCommand::DeleteEndpoint { endpoint_id } => {
                                    store
                                        .clear_endpoint_tcp_connection_usage(endpoint_id)
                                        .map_err(|e| {
                                            io_err(
                                                ErrorSubject::StateMachine,
                                                ErrorVerb::Write,
                                                std::io::Error::other(e.to_string()),
                                            )
                                        })?;
                                }
                                DesiredStateCommand::DeleteNode { node_id, .. } => {
                                    store.clear_node_tcp_connection_usage(node_id).map_err(
                                        |e| {
                                            io_err(
                                                ErrorSubject::StateMachine,
                                                ErrorVerb::Write,
                                                std::io::Error::other(e.to_string()),
                                            )
                                        },
                                    )?;
                                }
                                DesiredStateCommand::UpsertEndpoint { .. }
                                | DesiredStateCommand::UpsertNode { .. } => {
                                    store.prune_tcp_connection_usage_endpoints().map_err(|e| {
                                        io_err(
                                            ErrorSubject::StateMachine,
                                            ErrorVerb::Write,
                                            std::io::Error::other(e.to_string()),
                                        )
                                    })?;
                                }
                                _ => {}
                            }

                            ClientResponse::Ok {
                                result: apply_result,
                            }
                        }
                        Err(crate::state::StoreError::ResourcePolicyConflict {
                            current_revision,
                        }) => ClientResponse::Err {
                            status: 409,
                            code: "revision_conflict".to_string(),
                            message: format!(
                                "resource policy revision is stale \
                                     (current revision {current_revision})"
                            ),
                        },
                        Err(crate::state::StoreError::ResourcePolicyInvalid { message }) => {
                            ClientResponse::Err {
                                status: 400,
                                code: "invalid_request".to_string(),
                                message: message.to_string(),
                            }
                        }
                        Err(crate::state::StoreError::Domain(domain)) => {
                            let code = domain.code();
                            let status = match code {
                                "not_found" => 404,
                                "conflict" => 409,
                                _ => 400,
                            };
                            ClientResponse::Err {
                                status,
                                code: code.to_string(),
                                message: domain.to_string(),
                            }
                        }
                        Err(err) => {
                            return Err(io_err(
                                ErrorSubject::StateMachine,
                                ErrorVerb::Write,
                                std::io::Error::other(err.to_string()),
                            ));
                        }
                    }
                }
                EntryPayload::Membership(_) | EntryPayload::Blank => ClientResponse::Ok {
                    result: crate::state::DesiredStateApplyResult::Applied,
                },
            };
            if normal_entry {
                self.reconcile.note_mesh_state_applied();
                if mesh_gate_update.is_none() {
                    let mesh_enabled = self.store.lock().await.state().mesh_enabled;
                    mesh_gate_update = Some((false, mesh_enabled));
                }
            }
            if let Some((explicit, enabled)) = mesh_gate_update {
                if explicit {
                    let _ = self
                        .reconcile
                        .initialize_mesh_gate_until(
                            enabled,
                            Instant::now() + Duration::from_secs(3),
                        )
                        .await;
                } else {
                    let _ = self
                        .reconcile
                        .initialize_mesh_gate_if_unset_until(
                            enabled,
                            Instant::now() + Duration::from_secs(3),
                        )
                        .await;
                }
            }
            {
                let mut inner = self.inner.lock().await;
                inner.last_applied = Some(log_id);
                inner.mesh_state_applied |= mesh_state_applied;
                if normal_entry {
                    inner.snapshot_install_pending = false;
                }
            }
            responses.push((responder, resp));
        }
        self.persist_meta().await?;
        self.reconcile.request_full();
        for (responder, resp) in responses {
            if let Some(responder) = responder {
                responder.send(resp);
            }
        }
        Ok(())
    }
    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        FileSnapshotBuilder {
            store: self.store.clone(),
            inner: self.inner.clone(),
            paths: self.paths.clone(),
        }
    }
    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta,
        snapshot: Self::SnapshotData,
    ) -> Result<(), std::io::Error> {
        snapshot_install::install(self, meta, snapshot).await
    }
    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot>, std::io::Error> {
        let meta = read_json::<SnapshotMeta>(&self.paths.snapshot_meta_json)
            .await
            .map_err(|e| io_err(ErrorSubject::Snapshot(None), ErrorVerb::Read, e))?;
        let Some(meta) = meta else {
            return Ok(None);
        };
        let bytes = read_bytes(&self.paths.snapshot_data_json)
            .await
            .map_err(|e| io_err(ErrorSubject::Snapshot(None), ErrorVerb::Read, e))?;
        legacy_mesh::validate_snapshot_payload(&meta, &bytes)
            .map_err(|e| io_err(ErrorSubject::Snapshot(None), ErrorVerb::Read, e))?;
        Ok(Some(Snapshot {
            meta,
            snapshot: std::io::Cursor::new(bytes),
        }))
    }
}
impl openraft_legacy::network_v1::SnapshotReceiverFactory<TypeConfig> for FileStateMachine {
    type SnapshotReceiver = std::io::Cursor<Vec<u8>>;

    async fn begin_receiving_snapshot(&mut self) -> Result<Self::SnapshotReceiver, std::io::Error> {
        Ok(std::io::Cursor::new(Vec::new()))
    }
}
fn io_err(
    subject: ErrorSubject<TypeConfig>,
    verb: ErrorVerb,
    err: std::io::Error,
) -> std::io::Error {
    std::io::Error::new(err.kind(), format!("when {verb:?} {subject:?}: {err}"))
}

async fn read_json<T: serde::de::DeserializeOwned + Send + 'static>(
    path: &Path,
) -> Result<Option<T>, std::io::Error> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if !path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path)?;
        let v = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        Ok(Some(v))
    })
    .await
    .expect("spawn_blocking read_json")
}
async fn read_wal_with_compat(
    path: &Path,
    last_applied_index: Option<u64>,
) -> Result<(PersistedWal, bool), std::io::Error> {
    let Some(raw_wal) = read_json::<serde_json::Value>(path).await? else {
        return Ok((PersistedWal::empty(), false));
    };
    let mut rewritten = false;
    let last_purged_log_id: Option<LogId> = raw_wal
        .get("last_purged_log_id")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(std::io::Error::other)?
        .unwrap_or(None);
    let last_purged_index = last_purged_log_id
        .as_ref()
        .map(|log_id| log_id.index)
        .unwrap_or(0);

    let mut entries = Vec::new();
    if let Some(raw_entries_value) = raw_wal.get("entries") {
        let Some(raw_entries) = raw_entries_value.as_array() else {
            return Err(std::io::Error::other(
                "invalid wal format: `entries` must be an array",
            ));
        };
        for raw_entry in raw_entries {
            match serde_json::from_value::<Entry>(raw_entry.clone()) {
                Ok(entry) => entries.push(entry),
                Err(parse_err) => {
                    let Some(cmd_type) = extract_entry_command_type(raw_entry) else {
                        return Err(std::io::Error::other(parse_err));
                    };
                    if !is_retired_grant_group_command(&cmd_type) {
                        return Err(std::io::Error::other(parse_err));
                    }
                    let entry_index = extract_entry_log_index(raw_entry).ok_or_else(|| {
                        std::io::Error::other(format!(
                            "failed to read wal entry index for retired command: type={cmd_type}"
                        ))
                    })?;
                    let last_applied = last_applied_index.unwrap_or(0);
                    if entry_index > last_applied {
                        return Err(std::io::Error::other(format!(
                            "retired wal command is not applied yet (entry_index={entry_index}, last_applied={last_applied}); start old version to apply/snapshot first, then upgrade"
                        )));
                    }
                    if entry_index > last_purged_index {
                        return Err(std::io::Error::other(format!(
                            "retired wal command is still in active log range (entry_index={entry_index}, last_purged={last_purged_index}); start old version to snapshot/purge logs first, then upgrade"
                        )));
                    }
                    let mut blank_entry = raw_entry.clone();
                    rewrite_entry_payload_to_blank(&mut blank_entry)?;
                    let parsed = serde_json::from_value::<Entry>(blank_entry)
                        .map_err(std::io::Error::other)?;
                    entries.push(parsed);
                    rewritten = true;
                }
            }
        }
    }

    Ok((
        PersistedWal {
            last_purged_log_id,
            entries,
        },
        rewritten,
    ))
}

fn extract_entry_log_index(entry: &serde_json::Value) -> Option<u64> {
    entry
        .pointer("/log_id/index")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            entry
                .get("log_id")
                .and_then(|log_id| log_id.get("index"))
                .and_then(|value| value.as_u64())
        })
}

fn extract_entry_command_type(entry: &serde_json::Value) -> Option<String> {
    fn find_type(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::String(cmd_type)) = map.get("type") {
                    return Some(cmd_type.clone());
                }
                for child in map.values() {
                    if let Some(cmd_type) = find_type(child) {
                        return Some(cmd_type);
                    }
                }
                None
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    if let Some(cmd_type) = find_type(child) {
                        return Some(cmd_type);
                    }
                }
                None
            }
            _ => None,
        }
    }

    entry.get("payload").and_then(find_type)
}

fn is_retired_grant_group_command(cmd_type: &str) -> bool {
    matches!(
        cmd_type,
        "create_grant_group" | "replace_grant_group" | "delete_grant_group"
    )
}

fn rewrite_entry_payload_to_blank(entry: &mut serde_json::Value) -> Result<(), std::io::Error> {
    type Payload = <TypeConfig as openraft::RaftTypeConfig>::Payload;
    let blank_payload = serde_json::to_value(Payload::Blank).map_err(std::io::Error::other)?;
    let Some(entry_obj) = entry.as_object_mut() else {
        return Err(std::io::Error::other("wal entry is not an object"));
    };
    entry_obj.insert("payload".to_string(), blank_payload);
    Ok(())
}

async fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), std::io::Error> {
    let path = path.to_path_buf();
    let bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    write_owned_bytes(path, bytes).await
}

async fn read_bytes(path: &Path) -> Result<Vec<u8>, std::io::Error> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .expect("spawn_blocking read_bytes")
}

async fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    write_owned_bytes(path.to_path_buf(), bytes.to_vec()).await
}

async fn write_owned_bytes(path: PathBuf, bytes: Vec<u8>) -> Result<(), std::io::Error> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    })
    .await
    .expect("spawn_blocking write_bytes")
}

#[cfg(test)]
async fn apply_entries(
    state_machine: &mut FileStateMachine,
    entries: Vec<Entry>,
) -> Result<(), std::io::Error> {
    state_machine
        .apply(futures_util::stream::iter(
            entries.into_iter().map(|entry| Ok((entry, None))),
        ))
        .await
        .map(|_| ())
}

#[cfg(test)]
#[path = "file/mesh_gate_tests.rs"]
mod mesh_gate_tests;
#[cfg(test)]
mod snapshot_recovery_tests;
#[cfg(test)]
mod tests;
