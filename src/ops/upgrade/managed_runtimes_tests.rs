use super::*;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use xp_proxy_core::control::{
    CONTROL_PROTOCOL_VERSION, ControlRequest, ControlResponse, GenerationState, encode_frame,
};

#[test]
fn rollback_snapshot_error_reports_the_last_status() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let socket = paths.map_abs(Path::new("/run/xp-proxy/xp-proxy.sock"));
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut header = [0; 4];
        stream.read_exact(&mut header).unwrap();
        let mut body = vec![0; u32::from_be_bytes(header) as usize];
        stream.read_exact(&mut body).unwrap();
        let request: ControlRequest = serde_json::from_slice(&body).unwrap();
        let response = ControlResponse {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: request.request_id,
            generation: 4,
            state: GenerationState::Preparing,
            error: None,
            metrics: None,
            reality_tls_fallback_v1: true,
            traffic_stats_v1: false,
            membership_stats: Vec::new(),
            self_test_skipped: Vec::new(),
            managed_tls_fallback_ready: Some(false),
            managed_tls_fallback_reason: Some("canary unavailable".into()),
        };
        stream.write_all(&encode_frame(&response).unwrap()).unwrap();
    });
    let error = rollback_snapshot_error(&paths);
    server.join().unwrap();
    assert_eq!(error.code, 8);
    assert!(error.message.contains("state=Preparing, generation=4"));
    assert!(
        error
            .message
            .contains("managed_tls_fallback_ready=Some(false)")
    );
}

fn versioned_backup(path: &Path, version: &str) {
    fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' 'xp {version}'\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn runtime_failure_blocks_xp_rollback_after_local_state_migration() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let data_dir = tmp.path().join("data");
    drop(crate::local_state::LocalStateStorage::open(&data_dir));
    let backup = paths.usr_local_bin_xp().with_extension("bak.123");
    let dest = paths.usr_local_bin_xp();
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    versioned_backup(&backup, "0.1.0");
    let expected_backup = fs::read(&backup).unwrap();
    fs::write(&dest, b"new binary").unwrap();

    let error = finish_runtime_failure(
        &paths,
        &backup,
        ExitError::new(7, "service_error: runtime activation failed"),
        &data_dir,
        true,
        true,
    )
    .unwrap_err();
    assert!(error.message.contains("rollback blocked"));
    assert_eq!(fs::read(&dest).unwrap(), b"new binary");
    assert_eq!(fs::read(&backup).unwrap(), expected_backup);
}

#[test]
fn blocked_rollback_keeps_installed_runtime_binaries() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let dest = paths.usr_local_bin_xp();
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let backup = dest.with_extension("bak.123");
    fs::write(&dest, b"new runtime").unwrap();
    fs::write(&backup, b"old runtime").unwrap();
    let backups = [RuntimeBinaryBackup {
        dest: paths.usr_local_bin_xp(),
        backup: Some(backup.clone()),
    }];

    rollback_runtime_binaries_unless_blocked(&backups, true).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"new runtime");
    assert!(backup.exists());

    rollback_runtime_binaries_unless_blocked(&backups, false).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"old runtime");
    assert!(!backup.exists());
}

#[test]
fn runtime_failure_rolls_back_for_compatible_adr_0062_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let data_dir = tmp.path().join("data");
    drop(crate::local_state::LocalStateStorage::open(&data_dir));
    let backup = paths.usr_local_bin_xp().with_extension("bak.123");
    let dest = paths.usr_local_bin_xp();
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    versioned_backup(&backup, crate::version::VERSION);
    fs::write(&dest, b"new binary").unwrap();

    let error = finish_runtime_failure(
        &paths,
        &backup,
        ExitError::new(7, "service_error: runtime activation failed"),
        &data_dir,
        true,
        false,
    )
    .unwrap_err();
    assert!(error.message.contains("rolled back xp"));
    assert!(!error.message.contains("rollback blocked"));
    assert!(dest.exists());
    assert!(!backup.exists());
}

#[test]
fn complete_phase_rollback_is_blocked_after_local_state_migration() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path().to_path_buf());
    let data_dir = tmp.path().join("data");
    drop(crate::local_state::LocalStateStorage::open(&data_dir));
    let backup = paths.usr_local_bin_xp().with_extension("bak.123");
    fs::create_dir_all(backup.parent().unwrap()).unwrap();
    versioned_backup(&backup, "0.1.0");
    let backups = [RuntimeBinaryBackup {
        dest: paths.usr_local_bin_xp(),
        backup: Some(backup),
    }];

    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(rollback_complete_phase_binaries(
            &paths, &backups, &data_dir,
        ))
        .unwrap_err();
    assert!(error.message.contains("rollback blocked"));
}
