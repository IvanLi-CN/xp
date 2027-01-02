use crate::ops::Paths;
use crate::ops::cli::ExitError;
use crate::ops::runtime_activation::restart_xp_service;
use crate::ops::upgrade_artifacts::{
    cleanup_managed_artifacts_for, ensure_upgrade_space_for, has_managed_backup_for,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const UNRESTORED_TRANSACTION_BACKUP_PREFIX: &str =
    "rollback_failed: transaction_backup_unrestored:";
const ROLLBACK_FAILURE_EXIT_CODE: i32 = 8;
const COMMITTED_CLEANUP_PREFIX: &str = "cleanup_incomplete: committed_upgrade:";

pub(super) fn local_state_migration_blocks_rollback(data_dir: &Path) -> bool {
    crate::local_state::local_state_migration_completed(data_dir)
}

pub(super) fn rollback_blocked_by_local_state_migration(original: ExitError) -> ExitError {
    ExitError::new(
        original.code,
        format!(
            "{}; rollback blocked after local state migration",
            original.message
        ),
    )
}

pub(super) fn local_state_migration_rollback_blocked_error() -> ExitError {
    ExitError::new(
        7,
        concat!(
            "service_error: restart failed after local state migration; ",
            "rollback is blocked"
        ),
    )
}

pub(super) fn committed_cleanup_error(detail: impl Display) -> ExitError {
    ExitError::new(7, format!("{COMMITTED_CLEANUP_PREFIX} {detail}"))
}

pub(super) fn persist_committed_cleanup_guard(
    data_dir: &Path,
    release_tag: &str,
) -> io::Result<()> {
    let error = committed_cleanup_error("backup removal pending; installed services are ready");
    write_upgrade_diagnostics(data_dir, release_tag, &HashMap::new(), &error);
    let path = diagnostics_path(data_dir);
    let file = fs::File::open(&path)?;
    if file.metadata()?.len() > 8 * 1024 {
        return Err(io::Error::other("invalid cleanup diagnostics size"));
    }
    let mut raw = Vec::new();
    (&file).take(8 * 1024 + 1).read_to_end(&mut raw)?;
    let value: serde_json::Value = serde_json::from_slice(&raw).map_err(io::Error::other)?;
    if value.get("error_summary").and_then(|value| value.as_str()) != Some(error.message.as_str())
        || value.get("release_tag").and_then(|value| value.as_str()) != Some(release_tag)
    {
        return Err(io::Error::other("cleanup diagnostics were not persisted"));
    }
    file.sync_all()?;
    fs::File::open(path.parent().expect("diagnostics parent"))?.sync_all()
}

pub(super) fn unrestored_transaction_backup_error(detail: impl Display) -> ExitError {
    ExitError::new(
        ROLLBACK_FAILURE_EXIT_CODE,
        format!("{UNRESTORED_TRANSACTION_BACKUP_PREFIX} {detail}"),
    )
}

fn preserves_unrestored_transaction_backup(error: &ExitError) -> bool {
    error.message.contains(UNRESTORED_TRANSACTION_BACKUP_PREFIX)
        || error.message.starts_with(COMMITTED_CLEANUP_PREFIX)
}

pub(super) fn rollback_xp_ops_after_resumed_failure(
    dest: &Path,
    backup: &Path,
    original_err: ExitError,
) -> Result<(), ExitError> {
    let failed = dest.with_extension(format!("failed.{}", super::now_unix_secs()));
    if dest.exists() {
        fs::rename(dest, &failed).map_err(|error| {
            unrestored_transaction_backup_error(format!(
                "stash upgraded xp-ops after resumed failure: {error}; original error: {}",
                original_err.message
            ))
        })?;
    }
    fs::rename(backup, dest).map_err(|error| {
        unrestored_transaction_backup_error(format!(
            "restore xp-ops after resumed failure: {error}; original error: {}",
            original_err.message
        ))
    })?;
    let _ = fs::remove_file(&failed);
    Err(ExitError::new(
        original_err.code,
        format!("{}; rolled back xp-ops", original_err.message),
    ))
}

pub(super) fn rollback_xp_after_runtime_failure(
    paths: &Paths,
    backup: &Path,
    original_err: ExitError,
    restart_service: bool,
) -> Result<(), ExitError> {
    let dest = paths.usr_local_bin_xp();
    let failed = dest.with_extension(format!("failed.{}", super::now_unix_secs()));
    if dest.exists() {
        fs::rename(&dest, &failed).map_err(|error| {
            unrestored_transaction_backup_error(format!(
                "stash upgraded xp after runtime failure: {error}; original error: {}",
                original_err.message
            ))
        })?;
    }
    fs::rename(backup, &dest).map_err(|error| {
        unrestored_transaction_backup_error(format!(
            "restore xp after runtime failure: {error}; original error: {}",
            original_err.message
        ))
    })?;
    let _ = fs::remove_file(&failed);
    if restart_service && !restart_xp_service(paths) {
        return Err(ExitError::new(
            8,
            format!(
                concat!(
                    "rollback_failed: xp rollback restart failed after runtime failure; ",
                    "original error: {}"
                ),
                original_err.message
            ),
        ));
    }
    let message = if restart_service {
        format!("{}; rolled back xp", original_err.message)
    } else {
        format!(
            concat!(
                "{}; rolled back xp but left it stopped because managed runtime rollback did not ",
                "confirm readiness"
            ),
            original_err.message
        )
    };
    Err(ExitError::new(original_err.code, message))
}

pub(super) fn clear_upgrade_diagnostics(data_dir: &Path) {
    let path = diagnostics_path(data_dir);
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(path.with_extension("json.tmp"));
}

pub(super) fn record_early_upgrade_failure(
    paths: &Paths,
    data_dir: &Path,
    release_tag: &str,
    checksums: &HashMap<String, [u8; 32]>,
    error: ExitError,
) -> ExitError {
    if preserves_unrestored_transaction_backup(&error) {
        write_upgrade_diagnostics(data_dir, release_tag, checksums, &error);
        return error;
    }
    let error = match cleanup_managed_artifacts_for(paths, &[]) {
        Ok(_) => error,
        Err(cleanup_error) => ExitError::new(
            7,
            format!(
                concat!(
                    "service_error: cleanup failed upgrade artifacts: ",
                    "{}; original error: {}"
                ),
                cleanup_error, error.message
            ),
        ),
    };
    write_upgrade_diagnostics(data_dir, release_tag, checksums, &error);
    error
}

pub(super) fn cleanup_after_upgrade_failure(
    paths: &Paths,
    extra: &[&Path],
    error: ExitError,
) -> ExitError {
    if preserves_unrestored_transaction_backup(&error) {
        return error;
    }
    match cleanup_managed_artifacts_for(paths, extra) {
        Ok(_) => error,
        Err(cleanup_error) => ExitError::new(
            7,
            format!(
                concat!(
                    "service_error: cleanup failed upgrade artifacts: ",
                    "{}; original error: {}"
                ),
                cleanup_error, error.message
            ),
        ),
    }
}

pub(super) fn restore_after_failed_install(
    backup: &Path,
    dest: &Path,
    staged: &Path,
    binary: &str,
    error_prefix: &str,
    install_error: &std::io::Error,
) -> ExitError {
    let _ = fs::remove_file(staged);
    match fs::rename(backup, dest) {
        Ok(()) => ExitError::new(7, format!("{error_prefix}: {install_error}")),
        Err(restore_error) => unrestored_transaction_backup_error(format!(
            "restore {binary} after install: {restore_error}; \
                 original install error: {install_error}"
        )),
    }
}

pub(super) fn restore_after_failed_xp_ops_verification(dest: &Path, backup: &Path) -> ExitError {
    let failed = dest.with_extension(format!("failed.{}", super::now_unix_secs()));
    if let Err(error) = fs::rename(dest, &failed) {
        return unrestored_transaction_backup_error(format!("stash unverified xp-ops: {error}"));
    }
    if let Err(error) = fs::rename(backup, dest) {
        return unrestored_transaction_backup_error(format!(
            "restore xp-ops after verify failure: {error}"
        ));
    }
    let _ = fs::remove_file(&failed);
    ExitError::new(7, "install_failed: verify failed")
}

pub(super) fn preflight_upgrade(
    paths: &Paths,
    data_dir: &Path,
    xp_dest: &Path,
    xp_ops_dest: &Path,
) -> Result<(), ExitError> {
    if !xp_dest.exists() {
        return Err(ExitError::new(3, "invalid_args: xp is not installed"));
    }
    if manual_recovery_is_required(paths, data_dir, &[xp_ops_dest])? {
        return Err(unrestored_transaction_backup_error(
            "manual recovery is required before another upgrade",
        ));
    }
    cleanup_managed_artifacts_for(paths, &[xp_ops_dest]).map_err(|error| {
        ExitError::new(
            7,
            format!("service_error: cleanup upgrade artifacts: {error}"),
        )
    })?;
    ensure_upgrade_space_for(paths, &[xp_ops_dest]).map_err(|message| ExitError::new(3, message))
}

fn manual_recovery_is_required(
    paths: &Paths,
    data_dir: &Path,
    extra: &[&Path],
) -> Result<bool, ExitError> {
    let Ok(raw) = fs::read(diagnostics_path(data_dir)) else {
        return Ok(false);
    };
    let requires_manual_recovery = serde_json::from_slice::<serde_json::Value>(&raw)
        .ok()
        .is_some_and(|value| {
            value
                .get("error_summary")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|summary| {
                    summary.contains(UNRESTORED_TRANSACTION_BACKUP_PREFIX)
                        || summary.starts_with(COMMITTED_CLEANUP_PREFIX)
                })
        });
    if !requires_manual_recovery {
        return Ok(false);
    }
    has_managed_backup_for(paths, extra).map_err(|error| {
        ExitError::new(
            7,
            format!("service_error: inspect preserved transaction backup: {error}"),
        )
    })
}

pub(super) fn write_upgrade_diagnostics(
    data_dir: &Path,
    release_tag: &str,
    checksums: &HashMap<String, [u8; 32]>,
    error: &ExitError,
) {
    let mut assets = checksums
        .iter()
        .filter(|(name, _)| {
            ["xp-", "xp-ops-", "xray-", "cloudflared-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .map(|(name, checksum)| {
            (
                name.chars().take(256).collect::<String>(),
                hex::encode(checksum),
            )
        })
        .collect::<BTreeMap<_, _>>();
    while assets.len() > 4 {
        let Some(name) = assets.last_key_value().map(|(name, _)| name.clone()) else {
            break;
        };
        assets.remove(&name);
    }
    let value = serde_json::json!({
        "release_tag": release_tag.chars().take(256).collect::<String>(),
        "assets_sha256": assets,
        "failure_phase": "upgrade",
        "exit_code": error.code,
        "error_summary": error.message.chars().take(1_024).collect::<String>(),
    });
    let Ok(mut raw) = serde_json::to_vec_pretty(&value) else {
        return;
    };
    if raw.len().saturating_add(1) > 8 * 1024 {
        let fallback = serde_json::json!({
            "release_tag": release_tag.chars().take(256).collect::<String>(),
            "assets_sha256": {},
            "failure_phase": "upgrade",
            "exit_code": error.code,
            "error_summary": error.message.chars().take(256).collect::<String>(),
        });
        let Ok(fallback) = serde_json::to_vec_pretty(&fallback) else {
            return;
        };
        raw = fallback;
    }
    raw.push(b'\n');
    let dir = crate::upgrade_job::upgrade_dir(data_dir);
    if fs::create_dir_all(&dir).is_ok() {
        let tmp = diagnostics_path(data_dir).with_extension("json.tmp");
        if fs::write(&tmp, raw).is_ok() {
            if fs::rename(&tmp, diagnostics_path(data_dir)).is_err() {
                let _ = fs::remove_file(tmp);
            }
        } else {
            let _ = fs::remove_file(tmp);
        }
    }
}

fn diagnostics_path(data_dir: &Path) -> PathBuf {
    crate::upgrade_job::upgrade_dir(data_dir).join("diagnostics.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn diagnostics_retain_only_current_failure_within_size_limit() {
        let tmp = tempdir().unwrap();
        let mut checksums = HashMap::new();
        for index in 0..16 {
            checksums.insert(
                format!("xp-{}-{}", "x".repeat(400), index),
                [index as u8; 32],
            );
        }
        let error = ExitError::new(7, format!("service_error: {}", "x".repeat(4_096)));
        write_upgrade_diagnostics(tmp.path(), "v0.2.0", &checksums, &error);

        let path = diagnostics_path(tmp.path());
        let raw = fs::read(&path).unwrap();
        assert!(raw.len() <= 8 * 1024);
        let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(value["release_tag"], "v0.2.0");
        assert_eq!(value["exit_code"], 7);
        assert!(value["assets_sha256"].as_object().unwrap().len() <= 4);

        write_upgrade_diagnostics(
            tmp.path(),
            "v0.2.1",
            &HashMap::new(),
            &ExitError::new(5, "download_failed: unavailable"),
        );
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["release_tag"], "v0.2.1");
        assert_eq!(value["assets_sha256"], serde_json::json!({}));

        clear_upgrade_diagnostics(tmp.path());
        assert!(!path.exists());
    }

    #[test]
    fn diagnostics_temp_is_removed_after_rename_failure() {
        let tmp = tempdir().unwrap();
        let path = diagnostics_path(tmp.path());
        fs::create_dir_all(&path).unwrap();

        write_upgrade_diagnostics(
            tmp.path(),
            "v0.2.0",
            &HashMap::new(),
            &ExitError::new(5, "download_failed"),
        );

        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn rollback_failure_preserves_the_unrestored_binary_backup() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        let bin_dir = paths.usr_local_bin_xp().parent().unwrap().to_path_buf();
        fs::create_dir_all(&bin_dir).unwrap();
        let backup = bin_dir.join("xp.bak.transaction");
        fs::write(&backup, b"xp-old").unwrap();

        let service_rollback_failed = cleanup_after_upgrade_failure(
            &paths,
            &[],
            ExitError::new(ROLLBACK_FAILURE_EXIT_CODE, "rollback_failed: restart xp"),
        );
        assert_eq!(service_rollback_failed.code, ROLLBACK_FAILURE_EXIT_CODE);
        assert!(!backup.exists());

        fs::write(&backup, b"xp-old").unwrap();
        let rollback_failed = cleanup_after_upgrade_failure(
            &paths,
            &[],
            unrestored_transaction_backup_error("restore xp"),
        );
        assert_eq!(rollback_failed.code, ROLLBACK_FAILURE_EXIT_CODE);
        assert!(backup.exists());

        let recovered_failure = cleanup_after_upgrade_failure(
            &paths,
            &[],
            ExitError::new(7, "service_error: recovered"),
        );
        assert_eq!(recovered_failure.code, 7);
        assert!(!backup.exists());
    }

    #[test]
    fn preflight_preserves_a_backup_pending_manual_recovery() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        let xp_dest = paths.usr_local_bin_xp();
        let xp_ops_dest = paths.usr_local_bin_xp_ops();
        fs::create_dir_all(xp_dest.parent().unwrap()).unwrap();
        fs::write(&xp_dest, b"xp").unwrap();
        let backup = xp_dest.with_extension("bak.transaction");
        fs::write(&backup, b"xp-old").unwrap();
        let preserved = record_early_upgrade_failure(
            &paths,
            tmp.path(),
            "v0.2.0",
            &HashMap::new(),
            unrestored_transaction_backup_error("restore xp"),
        );
        assert_eq!(preserved.code, ROLLBACK_FAILURE_EXIT_CODE);
        assert!(backup.exists());

        let error = preflight_upgrade(&paths, tmp.path(), &xp_dest, &xp_ops_dest).unwrap_err();
        assert_eq!(error.code, ROLLBACK_FAILURE_EXIT_CODE);
        assert!(error.message.contains("manual recovery is required"));
        assert!(backup.exists());
    }
}
