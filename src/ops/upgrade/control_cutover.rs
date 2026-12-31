//! Control-protocol cutover gate for host-managed upgrades.
//!
//! The installed `xp-ops` drives the service phase, but its readiness helpers and
//! control requests use the protocol version it was built with. A release that
//! bumps that protocol therefore cannot be installed by an older driver: the new
//! proxy rejects the old probe, and a rollback can leave a mixed pair. Detect the
//! target release's protocol before any service stop or binary replacement.

use super::*;
use crate::ops::paths::Paths;
use xp_proxy_core::control::CONTROL_PROTOCOL_VERSION;

pub(super) fn target_binary_path(paths: &Paths, tag: &str) -> PathBuf {
    let dest = paths.usr_local_bin_xp_ops();
    let parent = dest.parent().unwrap_or_else(|| Path::new("/usr/local/bin"));
    parent.join(format!("xp-ops-{tag}"))
}

/// Downloads and verifies the target `xp-ops`, then returns its protocol version.
///
/// `None` means the target binary does not expose the probe (a driver older than
/// this gate); callers keep the legacy behaviour instead of guessing a version.
pub(super) async fn prepare_target_driver(
    paths: &Paths,
    release: &GitHubRelease,
    checksums: &HashMap<String, [u8; 32]>,
    platform: Platform,
) -> Result<Option<(PathBuf, u16)>, ExitError> {
    let asset_name = platform.xp_ops_asset_name();
    let Some(url) = find_asset_url(release, asset_name) else {
        return Ok(None);
    };
    let Some(expected) = checksums.get(asset_name) else {
        return Err(ExitError::new(
            6,
            format!("checksum_mismatch: missing {asset_name} in {CHECKSUMS_ASSET_NAME}"),
        ));
    };
    let staged = target_binary_path(paths, &release.tag_name);
    download_to_path(url, &staged)
        .await
        .map_err(|error| ExitError::new(5, format!("download_failed: {error}")))?;
    let actual = sha256_file(&staged)?;
    if actual != *expected {
        let _ = fs::remove_file(&staged);
        return Err(ExitError::new(6, "checksum_mismatch"));
    }
    chmod(&staged, 0o755).ok();
    let Some(version) = probe_control_protocol(&staged)? else {
        let _ = fs::remove_file(&staged);
        return Ok(None);
    };
    Ok(Some((staged, version)))
}

pub(super) fn cutover_refusal(version: u16, staged: &Path, tag: &str) -> Option<ExitError> {
    if version == CONTROL_PROTOCOL_VERSION {
        return None;
    }
    Some(ExitError::new(
        7,
        format!(
            "pair_cutover_required: target release {tag} uses control protocol v{version}, \
             but the installed xp-ops speaks v{CONTROL_PROTOCOL_VERSION}; \
             run the checksum-verified \
             target driver to perform this upgrade: {} upgrade --version {}",
            staged.display(),
            tag.trim_start_matches('v')
        ),
    ))
}

/// Refuses a protocol-changing upgrade before the caller touches any service.
pub(super) async fn ensure_target_driver(
    paths: &Paths,
    release: &GitHubRelease,
    checksums: &HashMap<String, [u8; 32]>,
    platform: Platform,
    data_dir: &Path,
) -> Result<(), ExitError> {
    let Some((staged, version)) =
        prepare_target_driver(paths, release, checksums, platform).await?
    else {
        // A predecessor can omit the probe. Never infer that it can read Hysteria2 or VLANs.
        require_hysteria2_compatible(data_dir).await?;
        return require_virtual_lan_compatible(data_dir).await;
    };
    if version < 4
        && let Err(error) = require_hysteria2_compatible(data_dir).await
    {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    if version < 5
        && let Err(error) = require_virtual_lan_compatible(data_dir).await
    {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    let refusal = cutover_refusal(version, &staged, &release.tag_name);
    if refusal.is_none() {
        let _ = fs::remove_file(&staged);
    }
    match refusal {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn require_hysteria2_compatible(data_dir: &Path) -> Result<(), ExitError> {
    let residue = crate::raft::hysteria2_downgrade::inspect_async(data_dir)
        .await
        .map_err(|error| ExitError::new(7, format!("hysteria2_downgrade_not_ready: {error:#}")))?;
    if residue.is_clear() {
        return Ok(());
    }
    let message = if residue.live {
        "remove Hysteria2 endpoints and automatic assignments before downgrading"
    } else {
        "run xp-ops xp prepare-hysteria2-downgrade --apply --yes on the running v4 node"
    };
    Err(ExitError::new(
        7,
        format!("hysteria2_downgrade_not_ready: {message}"),
    ))
}

async fn require_virtual_lan_compatible(data_dir: &Path) -> Result<(), ExitError> {
    let residue = crate::raft::virtual_lan_downgrade::inspect_async(data_dir)
        .await
        .map_err(|error| {
            ExitError::new(7, format!("virtual_lan_downgrade_not_ready: {error:#}"))
        })?;
    if residue.is_clear() {
        return Ok(());
    }
    let message = if residue.live {
        "remove Virtual LANs and peers before downgrading"
    } else {
        "run xp-ops xp prepare-virtual-lan-downgrade --apply --yes on the running v5 node"
    };
    Err(ExitError::new(
        7,
        format!("virtual_lan_downgrade_not_ready: {message}"),
    ))
}

fn probe_control_protocol(binary: &Path) -> Result<Option<u16>, ExitError> {
    let output = Command::new(binary)
        .args(["status", "--json"])
        .output()
        .map_err(|error| {
            ExitError::new(
                7,
                format!("service_error: target xp-ops probe failed: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err(ExitError::new(
            7,
            format!(
                "service_error: target xp-ops probe failed with {}",
                output.status
            ),
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        ExitError::new(
            7,
            format!("service_error: target xp-ops probe output: {error}"),
        )
    })?;
    let Some(version) = value.get("control_protocol_version") else {
        // Releases before this gate do not report it; keep the legacy behaviour.
        return Ok(None);
    };
    let version = version.as_u64().ok_or_else(|| {
        ExitError::new(
            7,
            "service_error: target xp-ops probe version is not an integer",
        )
    })?;
    u16::try_from(version)
        .map(Some)
        .map_err(|_| ExitError::new(7, "service_error: target xp-ops probe version overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_matching_target_protocol_is_not_refused() {
        assert!(cutover_refusal(CONTROL_PROTOCOL_VERSION, Path::new("/x"), "v9.9.9").is_none());
    }

    #[test]
    fn a_different_target_protocol_names_the_bootstrap_driver() {
        let error = cutover_refusal(
            CONTROL_PROTOCOL_VERSION + 1,
            Path::new("/usr/local/bin/xp-ops-v9.9.9"),
            "v9.9.9",
        )
        .expect("protocol mismatch must be refused");
        assert_eq!(error.code, 7);
        assert!(error.message.starts_with("pair_cutover_required:"));
        assert!(
            error
                .message
                .contains("/usr/local/bin/xp-ops-v9.9.9 upgrade --version 9.9.9")
        );
    }

    #[test]
    fn the_probe_reads_the_target_binary_version() {
        let directory =
            std::env::temp_dir().join(format!("xp-ops-control-protocol-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("fake-xp-ops");
        fs::write(
            &binary,
            "#!/bin/sh\nprintf '{\"control_protocol_version\":4}\n'\n",
        )
        .unwrap();
        chmod(&binary, 0o755).unwrap();
        assert_eq!(probe_control_protocol(&binary).unwrap(), Some(4));
        let _ = fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn virtual_lan_residue_blocks_downgrade_with_exit_7() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("state.json"), "{}").unwrap();
        assert!(require_virtual_lan_compatible(root.path()).await.is_ok());

        std::fs::write(
            root.path().join("state.json"),
            r#"{"virtual_lans":{"home":{"vlan_id":"home"}}}"#,
        )
        .unwrap();
        let err = require_virtual_lan_compatible(root.path())
            .await
            .unwrap_err();
        assert_eq!(err.code, 7);
        assert!(err.message.starts_with("virtual_lan_downgrade_not_ready:"));
    }
}
