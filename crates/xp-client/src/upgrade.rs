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
use std::sync::atomic::Ordering;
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

/// Copies a file and flushes it before it is named, so a crash leaves an incomplete staging
/// file rather than a truncated build that a later start would install.
async fn copy_and_sync(source: &Path, target: &Path) -> Result<()> {
    let mut input = tokio::fs::File::open(source)
        .await
        .with_context(|| format!("open {}", source.display()))?;
    let mut output = tokio::fs::File::create(target)
        .await
        .with_context(|| format!("create {}", target.display()))?;
    // The copy is a core binary that may be installed again, and `File::create` would leave
    // it 0644: a rollback that renames it over the install path would restore a core the
    // daemon cannot execute. The mode is set on the staging file for the same reason the
    // staged candidate gets it — the backup is only ever published by a rename.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755))
            .await
            .with_context(|| format!("chmod {}", target.display()))?;
    }
    tokio::io::copy(&mut input, &mut output)
        .await
        .with_context(|| format!("copy {} to {}", source.display(), target.display()))?;
    output
        .sync_all()
        .await
        .with_context(|| format!("sync {}", target.display()))?;
    Ok(())
}

fn write_marker(path: &Path) -> Result<()> {
    use std::io::Write;
    let mut file =
        std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    file.write_all(b"interrupted upgrade\n")?;
    file.sync_all()?;
    sync_directory(path);
    Ok(())
}

fn sync_directory(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(handle) = std::fs::File::open(parent)
    {
        let _ = handle.sync_all();
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(anyhow::Error::new(error)).with_context(|| format!("remove {}", path.display()))
        }
    }
}

/// Startup recovery for an upgrade that never decided its outcome.
///
/// The marker is written before the install path can change and removed by every outcome, so
/// it is the only proof that what is installed may be an unconfirmed candidate. A complete
/// backup replaces it; an incomplete one is discarded instead of being installed, and a
/// backup left by a successful upgrade is only litter.
pub(crate) fn recover(install: &Path) -> Result<()> {
    let marker = install.with_extension("upgrade");
    let backup = install.with_extension("prev");
    // Staging files are never a build: nothing installs one, so they are only litter.
    remove_if_present(&install.with_extension("new"))?;
    remove_if_present(&install.with_extension("prev.new"))?;
    if !marker.exists() {
        // No marker means no open transaction; the backup, if any, is finished business.
        remove_if_present(&backup)?;
        return Ok(());
    }
    let complete = std::fs::symlink_metadata(&backup)
        .map(|meta| meta.is_file() && meta.len() > 0 && meta.len() <= MAX_CORE_BINARY)
        .unwrap_or(false);
    if complete {
        std::fs::rename(&backup, install)
            .with_context(|| format!("restore {}", install.display()))?;
        sync_directory(install);
        eprintln!("xp-client: restored the previous core after an interrupted upgrade");
    } else {
        eprintln!(
            "xp-client: interrupted upgrade left no usable backup; keeping the installed core"
        );
    }
    remove_if_present(&backup)?;
    remove_if_present(&marker)?;
    Ok(())
}

impl DaemonState {
    /// Runs one upgrade under the daemon's upgrade lock.
    pub(crate) async fn upgrade(&self, binary: &Path, expected_sha: &str) -> UpgradeReport {
        let _guard = self.upgrade.lock().await;
        self.upgrading.store(true, Ordering::SeqCst);
        let report = match self.upgrade_inner(binary, expected_sha).await {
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
        };
        self.upgrading.store(false, Ordering::SeqCst);
        report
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
        let marker = exe.with_extension("upgrade");
        // An interrupted transaction still holds the only known-good build in `.prev`;
        // staging over it would leave the next start with nothing usable to restore.
        if tokio::fs::try_exists(&marker).await.unwrap_or(true) {
            return Err(fail(anyhow::anyhow!(
                "an interrupted upgrade is pending: restart the daemon before retrying"
            )));
        }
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
        // command missing entirely if the process died between the two renames. The copy is
        // named only once it is complete, because a later start may install what it finds.
        let partial = exe.with_extension("prev.new");
        if let Err(error) = copy_and_sync(&exe, &partial).await {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(fail(error));
        }
        if let Err(error) = tokio::fs::rename(&partial, &backup).await {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(fail(anyhow::Error::new(error).context("name core backup")));
        }
        sync_directory(&exe);
        // The marker is written before the install path can change and removed only by an
        // outcome, so it is the proof that a later start may not trust what is installed.
        if let Err(error) = write_marker(&marker) {
            let _ = tokio::fs::remove_file(&backup).await;
            return Err(fail(error));
        }
        // From here the running core is no longer the untouched one, so a failure is
        // reported as an interruption instead of a rejected candidate.
        if let Err(error) = self.stop_core().await {
            // Nothing was replaced: drop the transaction instead of leaving a marker that
            // would make the next start restore a build that is still installed.
            let _ = tokio::fs::remove_file(&backup).await;
            let _ = tokio::fs::remove_file(&marker).await;
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(fail_at(UpgradeStage::Install, error));
        }
        if let Err(error) = tokio::fs::rename(&staged, &exe).await {
            // The install path still holds the previous binary.
            let _ = tokio::fs::remove_file(&backup).await;
            let _ = tokio::fs::remove_file(&marker).await;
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
                    // The candidate is the confirmed build: the marker goes before the backup,
                    // so a crash in between cannot roll a good upgrade back.
                    let _ = tokio::fs::remove_file(&marker).await;
                    let _ = tokio::fs::remove_file(&backup).await;
                    return Ok(reply.version);
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        let rolled_back = self.rollback(&exe, &backup).await.is_ok();
        if rolled_back {
            let _ = tokio::fs::remove_file(&marker).await;
        }
        Err(UpgradeFailure {
            error: failure,
            stage: UpgradeStage::Activation,
            rolled_back,
        })
    }

    async fn rollback(&self, exe: &Path, backup: &Path) -> Result<()> {
        self.stop_core().await?;
        let restore = tokio::fs::rename(backup, exe)
            .await
            .context("restore core binary");
        if restore.is_err() {
            // Nothing starts a core on this path: release the supervisor so the monitor
            // exits and lets procd rebuild, where startup recovery restores the backup.
            self.core_expected.store(true, Ordering::SeqCst);
            self.stopping.store(false, Ordering::SeqCst);
        }
        restore?;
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

    /// A rollback renames the backup over the install path, so the backup has to arrive with
    /// a mode that can be executed. `File::create` gives 0644; that file installs cleanly and
    /// then fails to spawn, which is the one failure a rollback must not have.
    #[tokio::test]
    async fn the_backup_copy_stays_executable() {
        let directory = scratch("backup");
        let source = directory.join("xp-client");
        let copy = directory.join("xp-client.prev.new");
        std::fs::write(&source, b"\x7fELF installed core").expect("write install path");

        copy_and_sync(&source, &copy).await.expect("copy");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&copy).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "the backup must be executable");
        }
        assert_eq!(
            std::fs::read(&copy).expect("read backup"),
            b"\x7fELF installed core"
        );
        std::fs::remove_dir_all(&directory).ok();
    }
}
