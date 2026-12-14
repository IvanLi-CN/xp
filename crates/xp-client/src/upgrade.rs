//! Core binary upgrade transaction (REQ-UPGRADE).
//!
//! One lock, one candidate, one rollback. The candidate is verified before anything stops,
//! the install path is replaced with a single atomic rename, and neither "upgraded" nor
//! "rolled back" is reported until the core answers as the expected build.

use crate::daemon::DaemonState;
use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::AsyncWriteExt;

/// Upper bound on a staged core binary. A larger file is not this program, and reading it
/// into memory would be the daemon's cheapest way to be killed.
const MAX_CORE_BINARY: u64 = 64 << 20;

/// What the management API reports about one upgrade attempt.
#[derive(Debug, Serialize)]
pub(crate) struct UpgradeReport {
    pub(crate) upgraded: bool,
    pub(crate) rolled_back: bool,
    pub(crate) version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

struct UpgradeFailure {
    error: anyhow::Error,
    rolled_back: bool,
}

fn fail(error: impl Into<anyhow::Error>) -> UpgradeFailure {
    UpgradeFailure {
        error: error.into(),
        rolled_back: false,
    }
}

impl DaemonState {
    /// Runs one upgrade under the daemon's upgrade lock.
    pub(crate) async fn upgrade(&self, binary: &Path, expected_sha: &str) -> UpgradeReport {
        let _guard = self.upgrade.lock().await;
        match self.upgrade_inner(binary, expected_sha).await {
            Ok(version) => UpgradeReport {
                upgraded: true,
                rolled_back: false,
                version,
                error: None,
            },
            Err(failure) => UpgradeReport {
                upgraded: false,
                rolled_back: failure.rolled_back,
                version: crate::version().to_owned(),
                error: Some(failure.error.to_string()),
            },
        }
    }

    async fn upgrade_inner(
        &self,
        binary: &Path,
        expected_sha: &str,
    ) -> Result<String, UpgradeFailure> {
        // Only a regular file this size can be the core: a symlink to a device would block
        // the read, and anything larger is not this program.
        let meta = tokio::fs::symlink_metadata(binary)
            .await
            .with_context(|| format!("stat {}", binary.display()))
            .map_err(fail)?;
        if !meta.is_file() || meta.len() > MAX_CORE_BINARY {
            return Err(fail(anyhow::anyhow!(
                "{} is not a regular file of at most {MAX_CORE_BINARY} bytes",
                binary.display()
            )));
        }
        let bytes = tokio::fs::read(binary)
            .await
            .with_context(|| format!("read {}", binary.display()))
            .map_err(fail)?;
        let actual = hex::encode(Sha256::digest(&bytes));
        if !actual.eq_ignore_ascii_case(expected_sha) {
            return Err(fail(anyhow::anyhow!(
                "checksum mismatch: expected {expected_sha}, got {actual}"
            )));
        }
        let exe = self.install_path.clone();
        let staged = exe.with_extension("new");
        let backup = exe.with_extension("prev");
        {
            // The rename below is atomic, the data blocks are not: without this sync a power
            // cut can leave the install path truncated with nothing left to restore.
            let mut file = tokio::fs::File::create(&staged)
                .await
                .context("stage core binary")
                .map_err(fail)?;
            file.write_all(&bytes)
                .await
                .context("stage core binary")
                .map_err(fail)?;
            file.sync_all()
                .await
                .context("sync core binary")
                .map_err(fail)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
                .await
                .map_err(fail)?;
        }
        let _ = tokio::fs::remove_file(&backup).await;
        // Copy instead of renaming the install path away: renaming it would leave procd's
        // command missing entirely if the process died between the two renames.
        tokio::fs::copy(&exe, &backup)
            .await
            .with_context(|| format!("backup {}", exe.display()))
            .map_err(fail)?;
        self.stop_core().await.map_err(fail)?;
        if let Err(error) = tokio::fs::rename(&staged, &exe).await {
            // The install path still holds the previous binary.
            let _ = tokio::fs::remove_file(&backup).await;
            let _ = self.start_core().await;
            return Err(fail(anyhow::Error::new(error).context("install core")));
        }
        let failure = match self.start_core().await {
            Ok(_) => match self.wait_active().await {
                Ok(reply) => {
                    let _ = tokio::fs::remove_file(&backup).await;
                    return Ok(reply.version);
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        let rolled_back = self.rollback(&exe, &backup).await.is_ok();
        Err(UpgradeFailure {
            error: failure,
            rolled_back,
        })
    }

    async fn rollback(&self, exe: &Path, backup: &Path) -> Result<()> {
        self.stop_core().await?;
        tokio::fs::rename(backup, exe)
            .await
            .context("restore core binary")?;
        self.start_core().await?;
        // "Rolled back" has to mean the previous build runs, not that it was spawned.
        self.wait_active().await?;
        Ok(())
    }
}
