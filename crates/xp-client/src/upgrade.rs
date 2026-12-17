//! Core binary upgrade transaction (REQ-UPGRADE).
//!
//! One lock, one candidate, one rollback. The candidate is verified before anything stops,
//! the install path is replaced with a single atomic rename, and neither "upgraded" nor
//! "rolled back" is reported until the core answers as active on the new binary.

use crate::daemon::DaemonState;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Upper bound on a staged core binary: a larger file is not this program, and staging it
/// would still cost the router's flash and time.
const MAX_CORE_BINARY: u64 = 64 << 20;

/// What the management API reports about one upgrade attempt.
#[derive(Debug, Serialize)]
pub(crate) struct UpgradeReport {
    pub(crate) upgraded: bool,
    pub(crate) rolled_back: bool,
    pub(crate) stage: UpgradeStage,
    pub(crate) version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

/// How far one attempt got. A caller must not report "the core may be stopped" for a
/// failure that happened before anything was stopped, so the stage travels with the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UpgradeStage {
    /// The candidate never opened, staged, matched or got its mode: nothing was stopped.
    Preflight,
    /// The install path changed and the previous binary is what the daemon restarted.
    Install,
    /// The new binary was installed, did not answer, and a rollback was attempted.
    Activation,
    /// The new binary answered as active.
    Complete,
}

struct UpgradeFailure {
    error: anyhow::Error,
    stage: UpgradeStage,
    rolled_back: bool,
}

fn fail(error: impl Into<anyhow::Error>) -> UpgradeFailure {
    UpgradeFailure {
        error: error.into(),
        stage: UpgradeStage::Preflight,
        rolled_back: false,
    }
}

fn fail_at(stage: UpgradeStage, error: impl Into<anyhow::Error>) -> UpgradeFailure {
    UpgradeFailure {
        error: error.into(),
        stage,
        rolled_back: false,
    }
}

/// Copies `binary` into `staged` while hashing it, returning the hex digest.
async fn stage_candidate(binary: &Path, staged: &Path) -> Result<String> {
    let mut source = tokio::fs::File::open(binary)
        .await
        .with_context(|| format!("open {}", binary.display()))?;
    let mut target = tokio::fs::File::create(staged)
        .await
        .with_context(|| format!("create {}", staged.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = source
            .read(&mut buf)
            .await
            .with_context(|| format!("read {}", binary.display()))?;
        if read == 0 {
            break;
        }
        total += read as u64;
        // The candidate can grow between the stat and this read, so the cap is enforced on
        // the bytes actually copied.
        if total > MAX_CORE_BINARY {
            bail!(
                "{} is over the {MAX_CORE_BINARY} byte cap",
                binary.display()
            );
        }
        hasher.update(&buf[..read]);
        target
            .write_all(&buf[..read])
            .await
            .with_context(|| format!("write {}", staged.display()))?;
    }
    // The rename below is atomic, the data blocks are not: without this sync a power cut
    // can leave the install path truncated with nothing left to restore.
    target.sync_all().await.context("sync staged candidate")?;
    Ok(hex::encode(hasher.finalize()))
}

impl DaemonState {
    /// Runs one upgrade under the daemon's upgrade lock.
    pub(crate) async fn upgrade(&self, binary: &Path, expected_sha: &str) -> UpgradeReport {
        let _guard = self.upgrade.lock().await;
        match self.upgrade_inner(binary, expected_sha).await {
            Ok(version) => UpgradeReport {
                upgraded: true,
                rolled_back: false,
                stage: UpgradeStage::Complete,
                version,
                error: None,
            },
            Err(failure) => UpgradeReport {
                upgraded: false,
                rolled_back: failure.rolled_back,
                stage: failure.stage,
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
        let exe = self.install_path.clone();
        let staged = exe.with_extension("new");
        let backup = exe.with_extension("prev");
        // Hash and stage in one streaming pass. Holding a whole candidate in memory is the
        // cheapest way to kill this daemon, and the bytes written are the bytes hashed, so
        // the checksum still covers exactly what would be installed.
        let actual = match stage_candidate(binary, &staged).await {
            Ok(actual) => actual,
            Err(error) => {
                let _ = tokio::fs::remove_file(&staged).await;
                return Err(fail(error));
            }
        };
        if !actual.eq_ignore_ascii_case(expected_sha) {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(fail(anyhow::anyhow!(
                "checksum mismatch: expected {expected_sha}, got {actual}"
            )));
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
        // From here the running core is no longer the untouched one, so a failure is
        // reported as an interruption instead of a rejected candidate.
        self.stop_core()
            .await
            .map_err(|error| fail_at(UpgradeStage::Install, error))?;
        if let Err(error) = tokio::fs::rename(&staged, &exe).await {
            // The install path still holds the previous binary.
            let _ = tokio::fs::remove_file(&backup).await;
            let _ = tokio::fs::remove_file(&staged).await;
            let _ = self.start_core().await;
            return Err(fail_at(
                UpgradeStage::Install,
                anyhow::Error::new(error).context("install core"),
            ));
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
            stage: UpgradeStage::Activation,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("xp-client-upgrade-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temp dir");
        directory
    }

    /// The digest must cover exactly the bytes left in the staging file, because those are
    /// the bytes the rename installs.
    #[tokio::test]
    async fn stages_the_bytes_it_hashes() {
        let directory = scratch("stage");
        let source = directory.join("candidate");
        let staged = directory.join("candidate.new");
        let payload = b"\x7fELF xp-client candidate".to_vec();
        std::fs::write(&source, &payload).expect("write candidate");

        let digest = stage_candidate(&source, &staged).await.expect("stage");

        assert_eq!(digest, hex::encode(Sha256::digest(&payload)));
        assert_eq!(std::fs::read(&staged).expect("read staged"), payload);
        // A second attempt must not leave the tail of the previous candidate behind.
        let shorter = b"short".to_vec();
        std::fs::write(&source, &shorter).expect("rewrite candidate");
        let digest = stage_candidate(&source, &staged).await.expect("restage");
        assert_eq!(digest, hex::encode(Sha256::digest(&shorter)));
        assert_eq!(std::fs::read(&staged).expect("read restaged"), shorter);
        std::fs::remove_dir_all(&directory).ok();
    }
}
