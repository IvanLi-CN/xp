use super::*;
use std::io::{Read, Write};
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
