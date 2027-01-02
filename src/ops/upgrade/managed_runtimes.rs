use super::failure::{
    local_state_migration_blocks_rollback, local_state_rollback_blocked_error,
    rollback_blocked_by_local_state_migration, rollback_xp_after_runtime_failure,
};
use super::xray_readiness::restart_upgrade_xray;
use super::*;
use crate::ops::init::{backfill_low_memory_runtime_defaults, write_static_xray_config};
use crate::ops::runtime::{RuntimeTarget, expects_native_snapshot, upgrade_runtime_target};
use crate::ops::runtime_activation::{
    probe_xp_proxy_status, reload_systemd_units, restart_cloudflared_service,
    service_commands_are_disabled, start_xp_proxy_service, start_xp_service, stop_xp_proxy_service,
    stop_xp_service, stop_xray_service_named, wait_for_xp_proxy_snapshot,
    warn_if_managed_tls_fallback_degraded, xp_proxy_service_installed,
};
use crate::ops::runtime_boot::reconcile_runtime_boot;
use crate::ops::upgrade_artifacts::managed_cloudflared_dest;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct RuntimeBinaryBackup {
    pub(super) dest: PathBuf,
    pub(super) backup: Option<PathBuf>,
}

#[derive(Debug)]
struct RuntimeDefaultsBackup {
    files: Vec<RuntimeDefaultFileBackup>,
}

#[derive(Debug)]
struct RuntimeDefaultFileBackup {
    path: PathBuf,
    contents: Option<Vec<u8>>,
    mode: Option<u32>,
    parent_existed: bool,
}

fn xray_asset_name(platform: Platform) -> &'static str {
    match platform {
        Platform::LinuxX86_64 => "xray-linux-x86_64",
        Platform::LinuxAarch64 => "xray-linux-aarch64",
    }
}

fn cloudflared_asset_name(platform: Platform) -> &'static str {
    match platform {
        Platform::LinuxX86_64 => "cloudflared-linux-x86_64",
        Platform::LinuxAarch64 => "cloudflared-linux-aarch64",
    }
}

fn xp_proxy_asset_name(platform: Platform) -> &'static str {
    match platform {
        Platform::LinuxX86_64 => "xp-proxy-linux-x86_64",
        Platform::LinuxAarch64 => "xp-proxy-linux-aarch64",
    }
}

pub(super) fn describe_dry_run(platform: Platform) {
    for asset in [
        xray_asset_name(platform),
        cloudflared_asset_name(platform),
        xp_proxy_asset_name(platform),
    ] {
        eprintln!("would install managed runtime asset when present: {asset}");
    }
}

pub(super) async fn upgrade_and_reconcile_managed_runtimes(
    paths: &Paths,
    release: &GitHubRelease,
    checksums: &HashMap<String, [u8; 32]>,
    platform: Platform,
    xp_backup: &Path,
    data_dir: &Path,
    rollback_xp_on_failure: bool,
) -> Result<Vec<RuntimeBinaryBackup>, ExitError> {
    let target = upgrade_runtime_target(paths).map_err(|error| {
        unrestored_transaction_backup_error(format!(
            "cannot confirm ingress runtime: {}",
            error.message
        ))
    })?;
    // Warn about the currently running proxy before replacing its binary; the
    // post-activation probe below reports the state of the new generation.
    if target == RuntimeTarget::XpProxy {
        warn_if_managed_tls_fallback_degraded(paths);
    }
    let backups = match upgrade_managed_runtime_binaries(paths, release, checksums, platform).await
    {
        Ok(backups) => backups,
        Err(err) => {
            return Err(finish_runtime_failure(
                paths,
                xp_backup,
                err,
                data_dir,
                rollback_xp_on_failure,
                true,
            )
            .expect_err("runtime failure helper must return an error"));
        }
    };
    let runtime_defaults = match snapshot_runtime_defaults(paths) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let err = retain_original_error(err, rollback_runtime_binaries(&backups));
            return Err(finish_runtime_failure(
                paths,
                xp_backup,
                err,
                data_dir,
                rollback_xp_on_failure,
                true,
            )
            .expect_err("runtime failure helper must return an error"));
        }
    };
    if !stop_xp_service(paths) {
        let err = retain_original_error(
            ExitError::new(
                7,
                "service_error: stop xp before managed runtime activation failed",
            ),
            rollback_runtime_binaries(&backups),
        );
        return Err(finish_runtime_failure(
            paths,
            xp_backup,
            err,
            data_dir,
            rollback_xp_on_failure,
            true,
        )
        .expect_err("runtime failure helper must return an error"));
    }
    if !stop_xp_proxy_service(paths) {
        let runtime_rollback = rollback_runtime_binaries(&backups);
        let restart_xp = runtime_rollback.is_ok();
        let err = retain_original_error(
            ExitError::new(
                7,
                "service_error: stop xp-proxy before managed runtime activation failed",
            ),
            runtime_rollback,
        );
        return Err(finish_runtime_failure(
            paths,
            xp_backup,
            err,
            data_dir,
            rollback_xp_on_failure,
            restart_xp,
        )
        .expect_err("runtime failure helper must return an error"));
    }
    if target == RuntimeTarget::XpProxy && !stop_upgrade_xray(paths) {
        return Err(unrestored_transaction_backup_error(
            "unable to stop xray before activating xp-proxy",
        ));
    }
    // Boot enablement follows the persisted runtime; the selected runtime itself never changes.
    if let Err(err) = reconcile_runtime_boot(paths, target) {
        let runtime_rollback =
            rollback_runtime_binaries_and_services(paths, &backups, &runtime_defaults, target)
                .await;
        // A failed enable step after a successful disable leaves neither runtime boot-enabled.
        if runtime_rollback.is_ok()
            && let Err(boot_error) = reconcile_runtime_boot(paths, target)
        {
            eprintln!(
                "boot enablement not restored after rollback: {}",
                boot_error.message
            );
        }
        let restart_xp = runtime_rollback.is_ok();
        let err = retain_original_error(err, runtime_rollback);
        return Err(finish_runtime_failure(
            paths,
            xp_backup,
            err,
            data_dir,
            rollback_xp_on_failure,
            restart_xp,
        )
        .expect_err("runtime failure helper must return an error"));
    }
    if let Err(err) = reconcile_managed_runtime_defaults(paths, target).await {
        let runtime_rollback =
            rollback_runtime_binaries_and_services(paths, &backups, &runtime_defaults, target)
                .await;
        let restart_xp = runtime_rollback.is_ok();
        let err = retain_original_error(err, runtime_rollback);
        return Err(finish_runtime_failure(
            paths,
            xp_backup,
            err,
            data_dir,
            rollback_xp_on_failure,
            restart_xp,
        )
        .expect_err("runtime failure helper must return an error"));
    }
    let activation_error = if target == RuntimeTarget::XpProxy && !start_selected_proxy(paths) {
        Some("service_error: xp-proxy control socket did not become ready")
    } else if !start_xp_service(paths) {
        Some("service_error: start xp after managed runtime activation failed")
    } else if target == RuntimeTarget::XpProxy && !wait_for_xp_proxy_snapshot(paths) {
        Some("service_error: xp-proxy active snapshot not ready")
    } else {
        None
    };
    if let Some(activation_error) = activation_error {
        confirm_xp_stopped_for_rollback(|| stop_xp_service(paths), || stop_xp_proxy_service(paths))
            .map_err(|error| {
                retain_original_error(ExitError::new(7, activation_error), Err(error))
            })?;
        let runtime_rollback =
            rollback_runtime_binaries_and_services(paths, &backups, &runtime_defaults, target)
                .await;
        let restart_xp = runtime_rollback.is_ok();
        let err = retain_original_error(ExitError::new(7, activation_error), runtime_rollback);
        return Err(finish_runtime_failure(
            paths,
            xp_backup,
            err,
            data_dir,
            rollback_xp_on_failure,
            restart_xp,
        )
        .expect_err("runtime failure helper must return an error"));
    }
    // Re-probe after activation: an older proxy did not report the reason.
    if target == RuntimeTarget::XpProxy {
        warn_if_managed_tls_fallback_degraded(paths);
    }
    Ok(backups)
}

fn confirm_xp_stopped_for_rollback(
    stop_xp: impl FnOnce() -> bool,
    stop_proxy: impl FnOnce() -> bool,
) -> Result<(), ExitError> {
    if stop_xp() {
        return Ok(());
    }
    let detail = if stop_proxy() {
        "stop xp before runtime rollback failed; xp-proxy stopped"
    } else {
        "stop xp before runtime rollback failed; xp-proxy stop could not be confirmed"
    };
    Err(unrestored_transaction_backup_error(detail))
}

fn rollback_snapshot_error(paths: &Paths) -> ExitError {
    let detail = match probe_xp_proxy_status(paths) {
        Some(response) => format!(
            " (state={:?}, generation={}, managed_tls_fallback_ready={:?})",
            response.state, response.generation, response.managed_tls_fallback_ready
        ),
        None => " (control socket unavailable)".to_string(),
    };
    ExitError::new(
        8,
        format!("rollback_failed: restored xp-proxy snapshot did not become active{detail}"),
    )
}

fn finish_runtime_failure(
    paths: &Paths,
    xp_backup: &Path,
    error: ExitError,
    data_dir: &Path,
    rollback_xp_on_failure: bool,
    restart_xp: bool,
) -> Result<(), ExitError> {
    let outcome =
        if rollback_xp_on_failure && local_state_migration_blocks_rollback(data_dir, xp_backup) {
            let blocked = rollback_blocked_by_local_state_migration(error);
            if restart_xp && !start_xp_service(paths) {
                Err(retain_original_error(
                    blocked,
                    Err(ExitError::new(
                        8,
                        "rollback_failed: unable to restart current XP",
                    )),
                ))
            } else {
                Err(blocked)
            }
        } else if rollback_xp_on_failure {
            rollback_xp_after_runtime_failure(paths, xp_backup, error, restart_xp)
        } else if restart_xp && !start_xp_service(paths) {
            Err(retain_original_error(
                error,
                Err(ExitError::new(
                    8,
                    "rollback_failed: unable to restart current XP",
                )),
            ))
        } else {
            Err(error)
        };
    if restart_xp && expects_native_snapshot(paths) && !wait_for_xp_proxy_snapshot(paths) {
        return Err(retain_original_error(
            outcome.expect_err("runtime failure helper must return an error"),
            Err(rollback_snapshot_error(paths)),
        ));
    }
    outcome
}

fn retain_original_error(original: ExitError, rollback: Result<(), ExitError>) -> ExitError {
    match rollback {
        Ok(()) => original,
        Err(rollback) => ExitError::new(
            rollback.code,
            format!(
                "{}; runtime rollback failed: {}",
                original.message, rollback.message
            ),
        ),
    }
}

async fn rollback_runtime_binaries_and_services(
    paths: &Paths,
    backups: &[RuntimeBinaryBackup],
    runtime_defaults: &RuntimeDefaultsBackup,
    target: RuntimeTarget,
) -> Result<(), ExitError> {
    if !stop_xp_proxy_service(paths) {
        return Err(unrestored_transaction_backup_error(
            "unable to stop xp-proxy before runtime rollback",
        ));
    }
    rollback_runtime_binaries(backups)?;
    restore_runtime_defaults(runtime_defaults)?;
    if !reload_systemd_units(paths) {
        return Err(ExitError::new(
            8,
            "rollback_failed: restored runtime defaults but systemd daemon-reload failed",
        ));
    }
    if restart_selected_runtime(paths, target).await {
        Ok(())
    } else {
        Err(ExitError::new(
            8,
            "rollback_failed: restored runtime binaries but service restart failed",
        ))
    }
}

fn snapshot_runtime_defaults(paths: &Paths) -> Result<RuntimeDefaultsBackup, ExitError> {
    let provider_wrapper = paths.usr_local_libexec_dir().join("cloudflared-tunnel");
    let paths = [
        paths.etc_xp_ops_ingress_guard_config(),
        paths.systemd_unit_dir().join("xray.service"),
        paths
            .systemd_unit_dir()
            .join("xray.service.d/20-xp-memory.conf"),
        paths
            .systemd_unit_dir()
            .join("cloudflared.service.d/20-xp-memory.conf"),
        paths.systemd_unit_dir().join("cloudflared.service"),
        paths.openrc_initd_dir().join("xray"),
        paths.openrc_initd_dir().join("cloudflared"),
        provider_wrapper.clone(),
    ];
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        if path == provider_wrapper {
            match fs::symlink_metadata(&path) {
                Ok(metadata) if !metadata.file_type().is_file() => continue,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ExitError::new(
                        8,
                        format!("rollback_failed: inspect provider wrapper: {error}"),
                    ));
                }
            }
        }
        let parent_existed = path.parent().is_some_and(Path::exists);
        let (contents, mode) = match fs::metadata(&path) {
            Ok(metadata) => (
                Some(fs::read(&path).map_err(|error| {
                    ExitError::new(
                        8,
                        format!("rollback_failed: snapshot runtime defaults: {error}"),
                    )
                })?),
                Some(std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
            Err(error) => {
                return Err(ExitError::new(
                    8,
                    format!("rollback_failed: snapshot runtime defaults: {error}"),
                ));
            }
        };
        files.push(RuntimeDefaultFileBackup {
            path,
            contents,
            mode,
            parent_existed,
        });
    }
    Ok(RuntimeDefaultsBackup { files })
}

fn restore_runtime_defaults(snapshot: &RuntimeDefaultsBackup) -> Result<(), ExitError> {
    for file in &snapshot.files {
        match file.contents.as_deref() {
            Some(contents) => {
                let parent = file.path.parent().ok_or_else(|| {
                    ExitError::new(
                        8,
                        "rollback_failed: runtime default has no parent directory",
                    )
                })?;
                ensure_dir(parent).map_err(|error| {
                    ExitError::new(
                        8,
                        format!("rollback_failed: restore runtime defaults directory: {error}"),
                    )
                })?;
                fs::write(&file.path, contents).map_err(|error| {
                    ExitError::new(
                        8,
                        format!("rollback_failed: restore runtime defaults: {error}"),
                    )
                })?;
                if let Some(mode) = file.mode {
                    fs::set_permissions(
                        &file.path,
                        std::os::unix::fs::PermissionsExt::from_mode(mode),
                    )
                    .map_err(|error| {
                        ExitError::new(
                            8,
                            format!("rollback_failed: restore runtime default mode: {error}"),
                        )
                    })?;
                }
            }
            None => match fs::remove_file(&file.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ExitError::new(
                        8,
                        format!("rollback_failed: remove created runtime defaults: {error}"),
                    ));
                }
            },
        }
        if !file.parent_existed
            && let Some(parent) = file.path.parent()
        {
            match fs::remove_dir(parent) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => {
                    return Err(ExitError::new(
                        8,
                        format!("rollback_failed: remove runtime defaults directory: {error}"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn start_selected_proxy(paths: &Paths) -> bool {
    xp_proxy_service_installed(paths) && start_xp_proxy_service(paths)
}

fn stop_upgrade_xray(paths: &Paths) -> bool {
    stop_xray_service_named(
        paths,
        &read_xray_systemd_unit(paths),
        &read_xray_openrc_service(paths),
    )
}

async fn restart_selected_runtime(paths: &Paths, target: RuntimeTarget) -> bool {
    match target {
        RuntimeTarget::Xray => {
            restart_upgrade_xray(paths).await && restart_cloudflared_service(paths)
        }
        RuntimeTarget::XpProxy => {
            stop_upgrade_xray(paths)
                && restart_cloudflared_service(paths)
                && start_selected_proxy(paths)
        }
    }
}

async fn reconcile_managed_runtime_defaults(
    paths: &Paths,
    target: RuntimeTarget,
) -> Result<(), ExitError> {
    if xp_proxy_service_installed(paths) {
        crate::ops::init::ensure_hysteria2_tls_layout(paths)?;
    }
    backfill_low_memory_runtime_defaults(paths)?;
    if !reload_systemd_units(paths) {
        return Err(ExitError::new(
            7,
            "service_error: systemd daemon-reload failed",
        ));
    }
    if target == RuntimeTarget::XpProxy {
        return if restart_cloudflared_service(paths) {
            Ok(())
        } else {
            Err(ExitError::new(
                7,
                "service_error: cloudflared restart failed",
            ))
        };
    }
    let config_path = paths.etc_xray_config();
    let backup = backup_path(&config_path);
    let had_old = config_path.exists();
    let existing_config = if had_old {
        Some(
            fs::read_to_string(&config_path)
                .map_err(|e| ExitError::new(7, format!("service_error: read xray config: {e}")))?,
        )
    } else {
        None
    };
    if had_old {
        fs::copy(&config_path, &backup)
            .map_err(|e| ExitError::new(7, format!("service_error: backup xray config: {e}")))?;
    }
    if let Err(err) = write_static_xray_config(paths)
        .and_then(|_| preserve_control_plane_listeners(paths, existing_config.as_deref()))
    {
        if had_old {
            let _ = fs::copy(&backup, &config_path);
            let _ = fs::remove_file(&backup);
        }
        return Err(err);
    }

    if restart_upgrade_xray(paths).await {
        if !restart_cloudflared_service(paths) {
            if had_old {
                fs::copy(&backup, &config_path).map_err(|e| {
                    ExitError::new(8, format!("rollback_failed: restore xray config: {e}"))
                })?;
            } else {
                let _ = fs::remove_file(&config_path);
            }
            let _ = fs::remove_file(&backup);
            return Err(ExitError::new(
                7,
                "service_error: cloudflared restart failed; restored previous xray config",
            ));
        }
        if had_old {
            let _ = fs::remove_file(&backup);
        }
        return Ok(());
    }

    if !had_old {
        let _ = fs::remove_file(&config_path);
        return Err(ExitError::new(
            7,
            "service_error: xray did not become ready",
        ));
    }

    fs::copy(&backup, &config_path)
        .map_err(|e| ExitError::new(8, format!("rollback_failed: restore xray config: {e}")))?;
    let _ = fs::remove_file(&backup);

    Err(ExitError::new(
        7,
        "service_error: xray did not become ready; restored previous config",
    ))
}

pub(super) async fn upgrade_managed_runtime_binaries(
    paths: &Paths,
    release: &GitHubRelease,
    checksums: &HashMap<String, [u8; 32]>,
    platform: Platform,
) -> Result<Vec<RuntimeBinaryBackup>, ExitError> {
    let xray_asset = xray_asset_name(platform);
    let cloudflared_asset = cloudflared_asset_name(platform);
    let has_xray = find_asset_url(release, xray_asset).is_some();
    let has_cloudflared = find_asset_url(release, cloudflared_asset).is_some();
    if !has_xray && !has_cloudflared {
        return Ok(Vec::new());
    }
    if !has_xray || !has_cloudflared {
        return Err(ExitError::new(
            5,
            "download_failed: managed runtime assets must be published together",
        ));
    }

    let mut installed = Vec::new();
    let mut assets = vec![
        (xray_asset, paths.usr_local_bin_xray()),
        (cloudflared_asset, managed_cloudflared_dest(paths)),
    ];
    let xp_proxy_asset = xp_proxy_asset_name(platform);
    if find_asset_url(release, xp_proxy_asset).is_some() && checksums.contains_key(xp_proxy_asset) {
        assets.push((xp_proxy_asset, paths.usr_local_bin_xp_proxy()));
    }
    for (asset, dest) in assets {
        match install_release_binary(release, checksums, asset, &dest).await {
            Ok(backup) => installed.push(backup),
            Err(err) => {
                rollback_runtime_binaries(&installed)?;
                return Err(err);
            }
        }
    }
    Ok(installed)
}

async fn install_release_binary(
    release: &GitHubRelease,
    checksums: &HashMap<String, [u8; 32]>,
    asset_name: &str,
    dest: &Path,
) -> Result<RuntimeBinaryBackup, ExitError> {
    let asset_url = find_asset_url(release, asset_name)
        .ok_or_else(|| ExitError::new(5, format!("download_failed: missing asset {asset_name}")))?;
    let expected = checksums.get(asset_name).ok_or_else(|| {
        ExitError::new(
            6,
            format!("checksum_mismatch: missing {asset_name} in {CHECKSUMS_ASSET_NAME}"),
        )
    })?;
    if let Some(parent) = dest.parent() {
        ensure_dir(parent).map_err(|e| ExitError::new(7, format!("install_failed: {e}")))?;
    }
    let staged = tmp_path_next_to(dest);
    download_to_path(asset_url, &staged)
        .await
        .map_err(|e| ExitError::new(5, format!("download_failed: {e}")))?;
    if sha256_file(&staged)? != *expected {
        let _ = fs::remove_file(&staged);
        return Err(ExitError::new(6, "checksum_mismatch"));
    }
    chmod(&staged, 0o755).ok();

    let backup = if dest.exists() {
        let backup = backup_path(dest);
        fs::rename(dest, &backup).map_err(|e| ExitError::new(7, format!("install_failed: {e}")))?;
        Some(backup)
    } else {
        None
    };
    if let Err(err) = fs::rename(&staged, dest) {
        if let Some(backup) = backup.as_ref() {
            return Err(super::failure::restore_after_failed_install(
                backup,
                dest,
                &staged,
                "managed runtime",
                "install_failed",
                &err,
            ));
        }
        let _ = fs::remove_file(&staged);
        return Err(ExitError::new(7, format!("install_failed: {err}")));
    }
    chmod(dest, 0o755).ok();
    Ok(RuntimeBinaryBackup {
        dest: dest.to_path_buf(),
        backup,
    })
}

pub(super) fn rollback_runtime_binaries(backups: &[RuntimeBinaryBackup]) -> Result<(), ExitError> {
    for installed in backups.iter().rev() {
        if installed.dest.exists() {
            let failed = installed
                .dest
                .with_extension(format!("failed.{}", now_unix_secs()));
            fs::rename(&installed.dest, &failed).map_err(|error| {
                super::failure::unrestored_transaction_backup_error(format!(
                    "stash runtime binary: {error}"
                ))
            })?;
        }
        if let Some(backup) = installed.backup.as_ref() {
            fs::rename(backup, &installed.dest).map_err(|error| {
                super::failure::unrestored_transaction_backup_error(format!(
                    "restore runtime binary: {error}"
                ))
            })?;
        }
        let failed_prefix = installed
            .dest
            .file_name()
            .map(|name| format!("{}.failed.", name.to_string_lossy()));
        if let (Some(parent), Some(prefix)) = (installed.dest.parent(), failed_prefix)
            && let Ok(entries) = fs::read_dir(parent)
        {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix)
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn rollback_complete_phase_binaries(
    paths: &Paths,
    backups: &[RuntimeBinaryBackup],
    data_dir: &Path,
) -> Result<(), ExitError> {
    if let Some(backup) = backups
        .iter()
        .find(|item| item.dest == paths.usr_local_bin_xp())
        .and_then(|item| item.backup.as_deref())
        && local_state_migration_blocks_rollback(data_dir, backup)
    {
        return Err(local_state_rollback_blocked_error("rollback blocked"));
    }
    let target = upgrade_runtime_target(paths).map_err(|error| {
        unrestored_transaction_backup_error(format!(
            "cannot confirm ingress runtime: {}",
            error.message
        ))
    })?;
    if service_commands_are_disabled(paths) {
        return rollback_runtime_binaries(backups);
    }
    confirm_xp_stopped_for_rollback(|| stop_xp_service(paths), || stop_xp_proxy_service(paths))?;
    if !stop_xp_proxy_service(paths) {
        return Err(unrestored_transaction_backup_error(
            "unable to stop xp-proxy before restoring service binaries",
        ));
    }
    rollback_runtime_binaries(backups)?;
    if !restart_selected_runtime(paths, target).await {
        return Err(ExitError::new(
            8,
            "rollback_failed: restored service binaries but service restart failed",
        ));
    }
    if !start_xp_service(paths) {
        return Err(ExitError::new(
            8,
            "rollback_failed: start xp after restored runtime activation failed",
        ));
    }
    if target == RuntimeTarget::XpProxy {
        if !wait_for_xp_proxy_snapshot(paths) {
            return Err(rollback_snapshot_error(paths));
        }
        warn_if_managed_tls_fallback_degraded(paths);
    }
    Ok(())
}

#[cfg(test)]
#[path = "managed_runtimes_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xp_stop_failure_isolates_proxy_and_preserves_upgrade_backups() {
        for proxy_stopped in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let paths = Paths::new(tmp.path().to_path_buf());
            let backup = paths.usr_local_bin_xp().with_extension("bak.123");
            fs::create_dir_all(backup.parent().unwrap()).unwrap();
            fs::write(&backup, b"previous binary").unwrap();
            let error = confirm_xp_stopped_for_rollback(|| false, || proxy_stopped).unwrap_err();
            let result = cleanup_after_upgrade_failure(&paths, &[], error);
            assert_eq!(result.code, 8);
            assert!(result.message.contains(if proxy_stopped {
                "xp-proxy stopped"
            } else {
                "xp-proxy stop could not be confirmed"
            }));
            assert_eq!(fs::read(&backup).unwrap(), b"previous binary");
        }
    }

    #[test]
    fn runtime_rollback_restores_both_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        let bin = tmp.path().join("usr/local/bin");
        fs::create_dir_all(&bin).unwrap();
        let xray = bin.join("xray");
        let cloudflared = bin.join("cloudflared");
        let xray_backup = bin.join("xray.bak.test");
        let cloudflared_backup = bin.join("cloudflared.bak.test");
        fs::write(&xray, b"new-xray").unwrap();
        fs::write(&cloudflared, b"new-cloudflared").unwrap();
        fs::write(&xray_backup, b"old-xray").unwrap();
        fs::write(&cloudflared_backup, b"old-cloudflared").unwrap();

        let backups =
            [(&xray, xray_backup), (&cloudflared, cloudflared_backup)].map(|(dest, backup)| {
                RuntimeBinaryBackup {
                    dest: dest.clone(),
                    backup: Some(backup),
                }
            });
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(rollback_runtime_binaries_and_services(
                &paths,
                &backups,
                &RuntimeDefaultsBackup { files: Vec::new() },
                RuntimeTarget::Xray,
            ))
            .unwrap();

        assert_eq!(fs::read(xray).unwrap(), b"old-xray");
        assert_eq!(fs::read(cloudflared).unwrap(), b"old-cloudflared");
    }

    #[test]
    fn runtime_rollback_failure_keeps_original_error() {
        let result = retain_original_error(
            ExitError::new(7, "service_error: cloudflared restart failed"),
            Err(ExitError::new(
                8,
                "rollback_failed: restored runtime binaries but service restart failed",
            )),
        );

        assert_eq!(result.code, 8);
        assert!(result.message.contains("cloudflared restart failed"));
        assert!(result.message.contains("runtime rollback failed"));
    }

    #[tokio::test]
    async fn runtime_defaults_rollback_restores_pre_upgrade_files() {
        use crate::ops::init::backfill_low_memory_runtime_defaults;

        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        let systemd = paths.systemd_unit_dir();
        fs::create_dir_all(&systemd).unwrap();
        fs::write(systemd.join("xray.service"), "[Service]\n").unwrap();
        let cloudflared_unit = systemd.join("cloudflared.service");
        let original_unit = concat!(
            "[Service]\n",
            "ExecStart=/usr/bin/cloudflared --no-autoupdate ",
            "--config /etc/cloudflared/config.yml tunnel run\n",
        );
        fs::write(&cloudflared_unit, original_unit).unwrap();
        let cloudflared_drop_in = systemd.join("cloudflared.service.d/20-xp-memory.conf");
        fs::create_dir_all(cloudflared_drop_in.parent().unwrap()).unwrap();
        let original_drop_in = "[Service]\nEnvironment=GOMEMLIMIT=8MiB\nEnvironment=GOGC=50\n";
        fs::write(&cloudflared_drop_in, original_drop_in).unwrap();

        let openrc = paths.openrc_initd_dir();
        fs::create_dir_all(&openrc).unwrap();
        let cloudflared_openrc = openrc.join("cloudflared");
        let original_openrc = concat!(
            "command_user=\"cloudflared:cloudflared\"\n",
            "export GOMEMLIMIT=\"${GOMEMLIMIT:-8MiB}\"\n",
            "export GOGC=\"${GOGC:-50}\"\n",
        );
        fs::write(&cloudflared_openrc, original_openrc).unwrap();
        fs::set_permissions(
            &cloudflared_openrc,
            std::os::unix::fs::PermissionsExt::from_mode(0o640),
        )
        .unwrap();
        fs::create_dir_all(paths.usr_local_libexec_dir()).unwrap();
        let cloudflared_wrapper = paths.usr_local_libexec_dir().join("cloudflared-tunnel");
        let original_wrapper = concat!(
            "#!/bin/sh\n",
            "exec /usr/local/bin/cloudflared tunnel --no-autoupdate run ",
            "--token \"$(cat /etc/cloudflared/tunnel-token)\"\n",
        );
        fs::write(&cloudflared_wrapper, original_wrapper).unwrap();
        fs::set_permissions(
            &cloudflared_wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        let snapshot = snapshot_runtime_defaults(&paths).unwrap();
        backfill_low_memory_runtime_defaults(&paths).unwrap();
        assert!(
            fs::read_to_string(&cloudflared_drop_in)
                .unwrap()
                .contains("GOMEMLIMIT=12MiB")
        );
        assert!(
            fs::read_to_string(&cloudflared_openrc)
                .unwrap()
                .contains("GOMEMLIMIT:-8MiB")
        );
        assert!(
            fs::read_to_string(&cloudflared_wrapper)
                .unwrap()
                .contains("--token-file")
        );

        rollback_runtime_binaries_and_services(&paths, &[], &snapshot, RuntimeTarget::Xray)
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(&cloudflared_drop_in).unwrap(),
            original_drop_in
        );
        assert_eq!(
            fs::read_to_string(&cloudflared_openrc).unwrap(),
            original_openrc
        );
        assert_eq!(fs::read_to_string(cloudflared_unit).unwrap(), original_unit);
        assert_eq!(
            fs::read_to_string(&cloudflared_wrapper).unwrap(),
            original_wrapper
        );
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &fs::metadata(&cloudflared_openrc).unwrap().permissions(),
            ) & 0o777,
            0o640
        );
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &fs::metadata(&cloudflared_wrapper).unwrap().permissions(),
            ) & 0o777,
            0o755
        );
        assert!(!systemd.join("xray.service.d/20-xp-memory.conf").exists());
        assert!(!systemd.join("xray.service.d").exists());
    }

    #[test]
    fn runtime_defaults_snapshot_skips_non_regular_provider_wrappers() {
        use std::os::unix::fs::symlink;

        for dangling_symlink in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let paths = Paths::new(tmp.path().to_path_buf());
            fs::create_dir_all(paths.usr_local_libexec_dir()).unwrap();
            let wrapper = paths.usr_local_libexec_dir().join("cloudflared-tunnel");
            if dangling_symlink {
                symlink(tmp.path().join("missing-provider-wrapper"), &wrapper).unwrap();
            } else {
                fs::create_dir(&wrapper).unwrap();
            }

            let snapshot = snapshot_runtime_defaults(&paths).unwrap();

            assert!(!snapshot.files.iter().any(|file| file.path == wrapper));
            assert!(fs::symlink_metadata(wrapper).is_ok());
        }
    }

    #[test]
    fn ingress_guard_upgrade_snapshot_preserves_config() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().to_path_buf());
        fs::create_dir_all(paths.etc_xp_ops_dir()).unwrap();
        fs::write(
            paths.etc_xp_ops_ingress_guard_config(),
            "schema = 1\nownership = 'xp-ops ingress-guard ownership v1'\n",
        )
        .unwrap();

        let snapshot = snapshot_runtime_defaults(&paths).unwrap();
        fs::remove_file(paths.etc_xp_ops_ingress_guard_config()).unwrap();
        restore_runtime_defaults(&snapshot).unwrap();

        assert!(paths.etc_xp_ops_ingress_guard_config().exists());
    }
}
