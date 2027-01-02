use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant as StdInstant;

use serde::{Deserialize, Serialize};

use crate::state::{DesiredStateApplyResult, DesiredStateCommand};

/// Raft node identifier type for this project.
pub type NodeId = u64;

/// Raft node metadata stored in membership config and exposed to networking.
///
/// Milestone 5 also needs additional *local* metadata (certs, keys, cluster id, etc.) that does
/// not belong in the Raft state machine; those will live outside this struct.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMeta {
    /// A human-friendly node name (optional).
    pub name: String,

    /// The admin/API base URL (used by clients and for follower->leader forwarding in Wave 2).
    pub api_base_url: String,

    /// The Raft RPC endpoint identifier.
    ///
    /// Wave 2 will define whether this is the same as `api_base_url` or a dedicated internal
    /// endpoint, depending on the chosen HTTPS wiring.
    pub raft_endpoint: String,
}

/// State-machine command (client request) submitted to Raft.
pub type ClientRequest = DesiredStateCommand;

/// State-machine response to a committed `ClientRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientResponse {
    Ok {
        result: DesiredStateApplyResult,
    },
    Err {
        status: u16,
        code: String,
        message: String,
    },
}

pub fn raft_node_id_from_ulid(node_id: &str) -> anyhow::Result<NodeId> {
    let ulid = ulid::Ulid::from_string(node_id)
        .map_err(|e| anyhow::anyhow!("invalid ulid node_id={node_id}: {e}"))?;
    Ok((ulid.0 & u64::MAX as u128) as u64)
}

/// OpenRaft type configuration for this project.
///
/// OpenRaft's storage v2 model separates `RaftLogStorage` and `RaftStateMachine`, which matches
/// our desired "WAL + snapshot + desired-state state machine" architecture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TypeConfig;

impl openraft::RaftTypeConfig for TypeConfig {
    type D = ClientRequest;
    type R = ClientResponse;

    type NodeId = NodeId;
    type Node = NodeMeta;

    type Term = u64;
    type LeaderId = openraft::impls::leader_id_adv::LeaderId<Self::Term, Self::NodeId>;
    type Vote = openraft::impls::Vote<Self::LeaderId>;
    type Membership = openraft::impls::Membership<Self::NodeId, Self::Node>;
    type MembershipEdit = openraft::impls::ChangeMembers<Self::NodeId, Self::Node>;
    type Payload = openraft::impls::EntryPayload<Self::D, Self::Membership>;
    type Entry = openraft::impls::Entry<
        <Self::LeaderId as openraft::vote::RaftLeaderId>::Committed,
        Self::Payload,
    >;
    type Responder<T>
        = openraft::impls::ProgressResponder<Self, T>
    where
        T: openraft::OptionalSend + 'static;
    type Batch<T>
        = openraft::impls::InlineBatch<T>
    where
        T: openraft::OptionalSend + 'static;
    type AsyncRuntime = openraft_rt_tokio::TokioRuntime;
    type ErrorSource = openraft::impls::BoxedErrorSource;
}

impl fmt::Display for DesiredStateCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

pub type LogId = openraft::type_config::alias::LogIdOf<TypeConfig>;
pub type Vote = openraft::type_config::alias::VoteOf<TypeConfig>;
pub type Entry = openraft::type_config::alias::EntryOf<TypeConfig>;
pub type StoredMembership = openraft::type_config::alias::StoredMembershipOf<TypeConfig>;
pub type SnapshotMeta = openraft::type_config::alias::SnapshotMetaOf<TypeConfig>;
pub type RaftMetrics = openraft::RaftMetrics<TypeConfig>;
pub type Raft = openraft::Raft<TypeConfig, crate::raft::storage::FileStateMachine>;

pub fn snapshot_id_for_log_id(last_log_id: Option<&LogId>) -> String {
    format!(
        "snapshot-{}",
        last_log_id.map(|log_id| log_id.index).unwrap_or(0)
    )
}

#[derive(Debug, Clone, Copy)]
pub struct MetricsRecvError;

impl fmt::Display for MetricsRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "raft metrics channel closed")
    }
}

impl std::error::Error for MetricsRecvError {}

#[derive(Clone)]
pub struct RaftMetricsReceiver {
    inner: openraft::type_config::alias::WatchReceiverOf<TypeConfig, RaftMetrics>,
    last_leader_contact_at: Arc<StdMutex<Option<StdInstant>>>,
}

impl RaftMetricsReceiver {
    fn new_openraft(
        inner: openraft::type_config::alias::WatchReceiverOf<TypeConfig, RaftMetrics>,
    ) -> Self {
        let this = Self {
            inner,
            last_leader_contact_at: Arc::new(StdMutex::new(None)),
        };
        let _ = this.borrow();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let mut watcher = this.clone();
            handle.spawn(async move { while watcher.changed().await.is_ok() {} });
        }
        this
    }

    pub fn from_openraft(
        inner: openraft::type_config::alias::WatchReceiverOf<TypeConfig, RaftMetrics>,
    ) -> Self {
        Self::new_openraft(inner)
    }

    pub fn borrow(&self) -> tokio::sync::watch::Ref<'_, RaftMetrics> {
        use openraft::async_runtime::WatchReceiver as _;
        let tracker = self.last_leader_contact_at.clone();
        let guard = self.inner.borrow_watched();
        note_leader_metrics(&tracker, &guard);
        guard
    }

    pub async fn changed(&mut self) -> Result<(), MetricsRecvError> {
        use openraft::async_runtime::WatchReceiver as _;
        let tracker = self.last_leader_contact_at.clone();
        self.inner.changed().await.map_err(|_| MetricsRecvError)?;
        let guard = self.inner.borrow_watched();
        note_leader_metrics(&tracker, &guard);
        Ok(())
    }

    pub fn last_leader_contact_at(&self) -> Option<StdInstant> {
        *self
            .last_leader_contact_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn note_leader_metrics(tracker: &Arc<StdMutex<Option<StdInstant>>>, metrics: &RaftMetrics) {
    use openraft::Instant as _;
    let now = StdInstant::now();
    let mut last = tracker
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if metrics.state == openraft::ServerState::Leader {
        *last = Some(now);
        return;
    }
    let Some(contact) = metrics.last_leader_contact.as_ref() else {
        return;
    };
    let contact_at = now.checked_sub(contact.elapsed()).unwrap_or(now);
    if last.is_none_or(|previous| contact_at > previous) {
        *last = Some(contact_at);
    }
}

impl From<openraft_rt_tokio::TokioWatchReceiver<RaftMetrics>> for RaftMetricsReceiver {
    fn from(rx: openraft_rt_tokio::TokioWatchReceiver<RaftMetrics>) -> Self {
        Self::new_openraft(rx)
    }
}
