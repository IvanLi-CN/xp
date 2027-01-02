use super::*;

#[derive(Debug)]
pub(super) struct RuntimeDefaultsBackup {
    pub(super) files: Vec<RuntimeDefaultFileBackup>,
}

#[derive(Debug)]
pub(super) struct RuntimeDefaultFileBackup {
    pub(super) path: PathBuf,
    contents: Option<Vec<u8>>,
    mode: Option<u32>,
    parent_existed: bool,
}

pub(super) fn snapshot_runtime_defaults(paths: &Paths) -> Result<RuntimeDefaultsBackup, ExitError> {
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

pub(super) fn restore_runtime_defaults(snapshot: &RuntimeDefaultsBackup) -> Result<(), ExitError> {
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
