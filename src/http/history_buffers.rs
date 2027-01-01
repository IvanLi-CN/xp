use axum::{Extension, Json};
use futures_util::{StreamExt as _, stream};
use serde::{Deserialize, Serialize};

use crate::history_buffer::HistoryBufferStatus;

use super::{
    ApiError, AppState, CLUSTER_RUNTIME_FANOUT_TIMEOUT, InternalSignatureAuth,
    send_mesh_internal_read,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct LocalHistoryBuffersResponse {
    pub node_id: String,
    pub buffers: Vec<HistoryBufferStatus>,
}

#[derive(Debug, Serialize)]
pub(super) struct HistoryBuffersResponse {
    pub partial: bool,
    pub unreachable_node_ids: Vec<String>,
    pub items: Vec<LocalHistoryBuffersResponse>,
}

pub(super) async fn admin_list_history_buffers(
    Extension(state): Extension<AppState>,
) -> Result<Json<HistoryBuffersResponse>, ApiError> {
    let nodes = {
        let store = state.store.lock().await;
        store.list_nodes()
    };
    let mut items = Vec::new();
    let mut unreachable_node_ids = Vec::new();
    let local_node_id = state.cluster.node_id.clone();
    if nodes.iter().any(|node| node.node_id == local_node_id) {
        items.push(local_history_buffers(&state).await?);
    }
    let remote_nodes = nodes
        .into_iter()
        .filter(|node| node.node_id != local_node_id);
    let results = stream::iter(remote_nodes.map(|node| {
        let state = &state;
        async move {
            let node_id = node.node_id.clone();
            let response = send_mesh_internal_read(
                state,
                &state.mesh_client,
                &node,
                "/api/admin/_internal/history-buffers/local".to_string(),
                CLUSTER_RUNTIME_FANOUT_TIMEOUT,
            )
            .await;
            let item = match response {
                Ok(response) if response.status().is_success() => response
                    .json::<LocalHistoryBuffersResponse>()
                    .await
                    .ok()
                    .filter(|item| item.node_id == node_id),
                _ => None,
            };
            (node_id, item)
        }
    }))
    .buffer_unordered(8)
    .collect::<Vec<_>>()
    .await;
    for (node_id, item) in results {
        match item {
            Some(item) => items.push(item),
            None => unreachable_node_ids.push(node_id),
        }
    }
    items.sort_by(|left, right| left.node_id.cmp(&right.node_id));
    unreachable_node_ids.sort();
    unreachable_node_ids.dedup();
    Ok(Json(HistoryBuffersResponse {
        partial: !unreachable_node_ids.is_empty(),
        unreachable_node_ids,
        items,
    }))
}

pub(super) async fn admin_internal_local_history_buffers(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
) -> Result<Json<LocalHistoryBuffersResponse>, ApiError> {
    if internal.is_none() {
        return Err(ApiError::unauthorized("internal auth required"));
    }
    local_history_buffers(&state).await.map(Json)
}

pub(super) async fn local_history_buffers(
    state: &AppState,
) -> Result<LocalHistoryBuffersResponse, ApiError> {
    let uptime = state
        .uptime
        .buffer_status()
        .await
        .map_err(|error| ApiError::internal(format!("read uptime buffer status: {error}")))?;
    let resource = state
        .resource_monitoring
        .buffer_status()
        .await
        .map_err(ApiError::internal)?;
    let data_dir = state.config.data_dir.clone();
    let tcp = tokio::task::spawn_blocking(move || {
        crate::tcp_connection_history::local_buffer_status(&data_dir)
    })
    .await
    .map_err(|error| ApiError::internal(format!("tcp buffer task failed: {error}")))?
    .map_err(|error| ApiError::internal(format!("read tcp buffer status: {error}")))?;
    Ok(LocalHistoryBuffersResponse {
        node_id: state.cluster.node_id.clone(),
        buffers: vec![uptime, resource, tcp],
    })
}

pub(super) async fn local_history_buffers_for_metrics(
    state: &AppState,
) -> Vec<HistoryBufferStatus> {
    let mut buffers = Vec::with_capacity(3);
    match state.uptime.buffer_status().await {
        Ok(status) => buffers.push(status),
        Err(error) => {
            tracing::warn!(%error, "uptime history buffer metrics unavailable");
        }
    }
    match state.resource_monitoring.buffer_status().await {
        Ok(status) => buffers.push(status),
        Err(error) => {
            tracing::warn!(%error, "resource history buffer metrics unavailable");
        }
    }
    let data_dir = state.config.data_dir.clone();
    match tokio::task::spawn_blocking(move || {
        crate::tcp_connection_history::local_buffer_status(&data_dir)
    })
    .await
    {
        Ok(Ok(status)) => buffers.push(status),
        Ok(Err(error)) => {
            tracing::warn!(%error, "tcp history buffer metrics unavailable");
        }
        Err(error) => {
            tracing::warn!(%error, "tcp history buffer metrics task failed");
        }
    }
    buffers
}

#[derive(Debug, Deserialize)]
pub(super) struct HistoryCleanupRequest {
    apply: bool,
    yes: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct HistoryCleanupFile {
    path: String,
    bytes: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct HistoryCleanupResponse {
    dry_run: bool,
    data_dir: String,
    migration_complete: bool,
    files: Vec<HistoryCleanupFile>,
    deleted: bool,
    deleted_files: Vec<String>,
}

pub(super) async fn admin_internal_cleanup_history_repository(
    Extension(state): Extension<AppState>,
    internal: Option<Extension<InternalSignatureAuth>>,
    Json(request): Json<HistoryCleanupRequest>,
) -> Result<Json<HistoryCleanupResponse>, ApiError> {
    let verified = internal
        .and_then(|Extension(auth)| auth.verified)
        .ok_or_else(|| ApiError::unauthorized("internal auth required"))?;
    if verified.context.sender_id != state.cluster.node_id {
        return Err(ApiError::unauthorized(
            "history repository cleanup requires the local node identity",
        ));
    }
    if request.apply && !request.yes {
        return Err(ApiError::invalid_request(
            "--apply requires --yes for history repository cleanup",
        ));
    }
    let data_dir = state.config.data_dir.clone();
    let response =
        tokio::task::spawn_blocking(move || cleanup_history_repository(&data_dir, request.apply))
            .await
            .map_err(|error| ApiError::internal(format!("cleanup task failed: {error}")))??;
    Ok(Json(response))
}

fn cleanup_history_repository(
    data_dir: &std::path::Path,
    apply: bool,
) -> Result<HistoryCleanupResponse, ApiError> {
    if migration_in_progress(data_dir) {
        return Err(ApiError::conflict(
            "history_repository_migration_in_progress: wait for local state migration to finish",
        ));
    }
    let mut files = Vec::new();
    let entries = std::fs::read_dir(data_dir).map_err(|error| {
        ApiError::internal(format!(
            "read data directory {}: {error}",
            data_dir.display()
        ))
    })?;
    for entry in entries {
        let entry =
            entry.map_err(|error| ApiError::internal(format!("read data entry: {error}")))?;
        let file_type = entry
            .file_type()
            .map_err(|error| ApiError::internal(format!("read data entry type: {error}")))?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("history.sqlite3") {
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|error| ApiError::internal(format!("read {name} metadata: {error}")))?;
        files.push(HistoryCleanupFile {
            path: entry.path().display().to_string(),
            bytes: metadata.len(),
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let migration_complete =
        files.is_empty() || crate::local_state::local_state_migration_completed(data_dir);
    if !migration_complete {
        return Err(ApiError::conflict(
            "history_repository_migration_not_complete: local_state migration is not complete",
        ));
    }
    if !apply {
        return Ok(HistoryCleanupResponse {
            dry_run: true,
            data_dir: data_dir.display().to_string(),
            migration_complete,
            files,
            deleted: false,
            deleted_files: Vec::new(),
        });
    }
    let mut deleted_files = Vec::with_capacity(files.len());
    for file in &files {
        std::fs::remove_file(&file.path)
            .map_err(|error| ApiError::internal(format!("delete {}: {error}", file.path)))?;
        deleted_files.push(file.path.clone());
    }
    Ok(HistoryCleanupResponse {
        dry_run: false,
        data_dir: data_dir.display().to_string(),
        migration_complete,
        files,
        deleted: true,
        deleted_files,
    })
}

fn migration_in_progress(data_dir: &std::path::Path) -> bool {
    use std::os::fd::AsRawFd;

    if data_dir.join("local_state.sqlite3.migrating").exists() {
        return true;
    }
    let lock_path = data_dir.join("local_state.sqlite3.migration.lock");
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
    else {
        return false;
    };
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        return false;
    }
    let error = std::io::Error::last_os_error();
    matches!(
        error.raw_os_error(),
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_local_state_ready(dir: &std::path::Path) {
        let connection = rusqlite::Connection::open(dir.join("local_state.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE local_storage_meta (
                    key TEXT PRIMARY KEY NOT NULL,
                    value INTEGER NOT NULL
                );
                INSERT INTO local_storage_meta (key, value)
                VALUES ('migration_completed_at', 1);",
            )
            .unwrap();
    }

    #[test]
    fn cleanup_previews_then_deletes_legacy_database_without_backup() {
        let dir = tempfile::tempdir().unwrap();
        write_local_state_ready(dir.path());
        std::fs::write(dir.path().join("history.sqlite3"), b"legacy").unwrap();
        std::fs::write(dir.path().join("history.sqlite3-wal"), b"wal").unwrap();
        std::fs::write(dir.path().join("history.sqlite3-shm"), b"shm").unwrap();
        std::fs::write(dir.path().join("local_state.sqlite3.migration.lock"), b"").unwrap();

        let preview = cleanup_history_repository(dir.path(), false).unwrap();
        assert!(preview.dry_run);
        assert!(!preview.deleted);
        assert_eq!(preview.files.len(), 3);

        assert!(dir.path().join("history.sqlite3").exists());

        let applied = cleanup_history_repository(dir.path(), true).unwrap();
        assert!(!applied.dry_run);
        assert!(applied.deleted);
        assert_eq!(applied.deleted_files.len(), 3);
        assert!(!dir.path().join("history.sqlite3").exists());
        assert!(!dir.path().join("history.sqlite3-wal").exists());
        assert!(!dir.path().join("history.sqlite3-shm").exists());
        assert!(dir.path().join("local_state.sqlite3").exists());
    }

    #[test]
    fn cleanup_requires_local_state_migration_and_no_active_migration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("history.sqlite3"), b"legacy").unwrap();
        let error = cleanup_history_repository(dir.path(), false).unwrap_err();
        assert_eq!(error.code, "conflict");

        std::fs::write(dir.path().join("local_state.sqlite3"), b"local").unwrap();
        std::fs::write(dir.path().join("local_state.sqlite3.migrating"), b"busy").unwrap();
        let error = cleanup_history_repository(dir.path(), false).unwrap_err();
        assert_eq!(error.code, "conflict");
    }

    #[test]
    fn cleanup_rejects_active_migration_lock_and_incomplete_fallback() {
        use std::os::fd::AsRawFd as _;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("history.sqlite3"), b"legacy").unwrap();
        std::fs::write(
            dir.path().join("local_state.sqlite3.json-fallback"),
            b"json-fallback\n",
        )
        .unwrap();
        let lock_path = dir.path().join("local_state.sqlite3.migration.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let error = cleanup_history_repository(dir.path(), false).unwrap_err();
        assert_eq!(error.code, "conflict");
        unsafe {
            libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
        }
        let error = cleanup_history_repository(dir.path(), false).unwrap_err();
        assert_eq!(error.code, "conflict");
        write_local_state_ready(dir.path());
        let preview = cleanup_history_repository(dir.path(), false).unwrap();
        assert!(preview.migration_complete);
        assert_eq!(preview.files.len(), 1);
    }
}
