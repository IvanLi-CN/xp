use crate::ops::cli::ExitError;
use crate::ops::paths::Paths;
use crate::ops::util::is_test_root;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use xp_proxy_core::control::{
    CONTROL_PROTOCOL_VERSION, ControlOperation, ControlRequest, ControlResponse, GenerationState,
    encode_frame,
};

const SERVICE_READY_TIMEOUT: Duration = Duration::from_secs(45);
const SERVICE_READY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const OPENRC_STATUS_CONFIRMATIONS: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpenrcServiceState {
    Started,
    Stopped,
    Starting,
    Stopping,
    Unknown,
}

pub fn reload_systemd_units(paths: &Paths) -> bool {
    let systemd = paths.systemd_unit_dir();
    if !systemd.join("xray.service").exists()
        && !systemd.join("cloudflared.service").exists()
        && !systemd.join("xp-proxy.service").exists()
    {
        return true;
    }
    if service_commands_are_disabled(paths) {
        return true;
    }
    command_succeeds("systemctl", &["daemon-reload"])
}

pub fn restart_xray_service(paths: &Paths, systemd_unit: &str, openrc_service: &str) -> bool {
    restart_service(paths, systemd_unit, openrc_service)
}

pub fn start_xray_service(paths: &Paths) -> bool {
    start_service(paths, "xray.service", "xray")
}

pub fn stop_xray_service(paths: &Paths) -> bool {
    stop_xray_service_named(paths, "xray.service", "xray")
}

pub(super) fn stop_xray_service_named(
    paths: &Paths,
    systemd_unit: &str,
    openrc_service: &str,
) -> bool {
    stop_service(paths, systemd_unit, openrc_service)
}

pub fn restart_xp_service(paths: &Paths) -> bool {
    restart_service(paths, "xp.service", "xp")
}

pub fn start_xp_service(paths: &Paths) -> bool {
    start_service(paths, "xp.service", "xp")
}

pub fn stop_xp_service(paths: &Paths) -> bool {
    stop_service(paths, "xp.service", "xp")
}

pub fn start_xp_proxy_service(paths: &Paths) -> bool {
    if !xp_proxy_service_installed(paths) || service_commands_are_disabled(paths) {
        return true;
    }
    if !start_service(paths, "xp-proxy.service", "xp-proxy") {
        return false;
    }
    wait_for_proxy_status(paths, |_| true)
}

pub(super) fn wait_for_xp_proxy_snapshot(paths: &Paths) -> bool {
    service_commands_are_disabled(paths) || wait_for_proxy_status(paths, snapshot_is_active)
}

pub(super) fn probe_xp_proxy_status(paths: &Paths) -> Option<ControlResponse> {
    proxy_status(&paths.map_abs(Path::new("/run/xp-proxy/xp-proxy.sock")))
}

/// Protocol-version gate for a runtime switch or deploy that is about to stop `xp-proxy`.
///
/// A proxy that is already up must speak this build's control protocol before the activation
/// window opens; otherwise the switch would stop a working data plane and then fail ready checks
/// against a foreign snapshot. A proxy that is not running is skipped, because activation
/// validates the generation it starts.
///
/// A live proxy polls its status until the activation window expires instead of trusting one
/// probe: a healthy v3 proxy holds its control-transition lock through activation (including the
/// SS2022 loopback self-test), so a single probe can land while the socket accepts but does not
/// answer yet.
pub(super) fn preflight_xp_proxy_protocol(paths: &Paths) -> Result<(), ExitError> {
    let socket = paths.map_abs(Path::new("/run/xp-proxy/xp-proxy.sock"));
    if service_commands_are_disabled(paths) {
        // No init system to ask. A control socket path is the only evidence that a proxy is
        // running, and then one probe decides: a silent socket is reported as a proxy that did
        // not answer rather than as a healthy one.
        if !socket.exists() {
            return Ok(());
        }
        return ensure_proxy_protocol_compatible(read_proxy_status(&socket));
    }
    if !xp_proxy_service_running(paths) {
        return Ok(());
    }
    poll_proxy_protocol_until_ready(&socket)
}

/// Polls a running proxy's status until it answers this build's protocol or the window expires.
///
/// The last observation is what gets reported, so an expiry after a foreign-version answer names
/// that version while an expiry without any answer reports that the proxy did not answer.
fn poll_proxy_protocol_until_ready(socket: &Path) -> Result<(), ExitError> {
    let deadline = Instant::now() + service_ready_timeout();
    loop {
        let response = read_proxy_status(socket);
        if ensure_proxy_protocol_compatible(response.clone()).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return ensure_proxy_protocol_compatible(response);
        }
        thread::sleep(SERVICE_READY_POLL_INTERVAL);
    }
}

/// Declared protocol-version contract shared by switch and deploy.
fn ensure_proxy_protocol_compatible(response: Option<ControlResponse>) -> Result<(), ExitError> {
    let required = CONTROL_PROTOCOL_VERSION;
    match response {
        Some(response) if response.protocol_version == required && response.error.is_none() => {
            Ok(())
        }
        Some(response) => Err(ExitError::new(
            7,
            format!(
                "runtime_protocol_mismatch: xp-proxy control protocol v{} (error={:?}), \
                 xp-ops requires v{required}",
                response.protocol_version, response.error
            ),
        )),
        None => Err(ExitError::new(
            7,
            format!(
                "runtime_protocol_mismatch: xp-proxy did not answer with control protocol \
                 v{required}; the installed proxy speaks an unsupported version"
            ),
        )),
    }
}

fn xp_proxy_service_running(paths: &Paths) -> bool {
    if service_commands_are_disabled(paths) {
        return false;
    }
    if command_succeeds("systemctl", &["is-active", "--quiet", "xp-proxy.service"]) {
        return true;
    }
    openrc_service_state("xp-proxy") == OpenrcServiceState::Started
}

pub(super) fn warn_if_managed_tls_fallback_degraded(paths: &Paths) {
    if let Some(response) = probe_xp_proxy_status(paths) {
        warn_on_degraded_managed_tls_fallback(&response);
    }
}

fn snapshot_is_active(response: &ControlResponse) -> bool {
    response.state == GenerationState::Active && response.generation > 0
}

fn wait_for_proxy_status(paths: &Paths, ready: impl Fn(&ControlResponse) -> bool) -> bool {
    let socket = paths.map_abs(Path::new("/run/xp-proxy/xp-proxy.sock"));
    let deadline = Instant::now() + service_ready_timeout();
    while Instant::now() < deadline {
        if proxy_status(&socket).is_some_and(|response| ready(&response)) {
            return true;
        }
        thread::sleep(SERVICE_READY_POLL_INTERVAL);
    }
    false
}

fn proxy_status(socket: &Path) -> Option<ControlResponse> {
    read_proxy_status(socket).filter(|response| {
        response.protocol_version == CONTROL_PROTOCOL_VERSION && response.error.is_none()
    })
}

/// Raw `Status` response, including a foreign protocol version or an error, so callers can
/// report what the installed proxy actually speaks.
fn read_proxy_status(socket: &Path) -> Option<ControlResponse> {
    fn probe(socket: &Path) -> anyhow::Result<Option<ControlResponse>> {
        let mut stream = UnixStream::connect(socket)?;
        let timeout = Some(SERVICE_READY_POLL_INTERVAL);
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        let request = ControlRequest {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: "xp-ops-readiness".into(),
            generation: 0,
            operation: ControlOperation::Status,
        };
        stream.write_all(&encode_frame(&request)?)?;
        let mut header = [0; 4];
        stream.read_exact(&mut header)?;
        let len = u32::from_be_bytes(header) as usize;
        if len > 4096 {
            return Ok(None);
        }
        let mut body = vec![0; len];
        stream.read_exact(&mut body)?;
        let response: ControlResponse = serde_json::from_slice(&body)?;
        Ok((response.request_id == request.request_id).then_some(response))
    }
    probe(socket).ok().flatten()
}

fn warn_on_degraded_managed_tls_fallback(response: &ControlResponse) {
    if response.managed_tls_fallback_ready != Some(false) {
        return;
    }
    let reason = response
        .managed_tls_fallback_reason
        .as_deref()
        .unwrap_or("reason unavailable");
    eprintln!(
        "managed_tls_fallback_degraded: {reason}; provide XP_VLESS_CANARY_CLOUDFLARE_TOKEN_FILE \
         or restore a valid cached certificate"
    );
}

pub fn stop_xp_proxy_service(paths: &Paths) -> bool {
    if !xp_proxy_service_installed(paths) {
        return true;
    }
    stop_service(paths, "xp-proxy.service", "xp-proxy")
}

pub fn xp_proxy_service_installed(paths: &Paths) -> bool {
    paths.systemd_unit_dir().join("xp-proxy.service").exists()
        || paths.openrc_initd_dir().join("xp-proxy").exists()
}

pub fn restart_cloudflared_service(paths: &Paths) -> bool {
    let systemd_service = paths.systemd_unit_dir().join("cloudflared.service");
    let openrc_service = paths.openrc_initd_dir().join("cloudflared");
    if !systemd_service.exists() && !openrc_service.exists() {
        return true;
    }
    restart_service(paths, "cloudflared.service", "cloudflared")
}

fn restart_service(paths: &Paths, systemd_unit: &str, openrc_service: &str) -> bool {
    if service_commands_are_disabled(paths) {
        return true;
    }
    if command_succeeds("systemctl", &["restart", systemd_unit]) {
        return wait_for_service_ready("systemctl", &["is-active", "--quiet", systemd_unit]);
    }
    restart_openrc_service(openrc_service)
}

fn start_service(paths: &Paths, systemd_unit: &str, openrc_service: &str) -> bool {
    if service_commands_are_disabled(paths) {
        return true;
    }
    if command_succeeds("systemctl", &["start", systemd_unit]) {
        return wait_for_service_ready("systemctl", &["is-active", "--quiet", systemd_unit]);
    }
    start_openrc_service(openrc_service)
}

fn stop_service(paths: &Paths, systemd_unit: &str, openrc_service: &str) -> bool {
    if service_commands_are_disabled(paths) {
        return true;
    }
    if command_succeeds("systemctl", &["stop", systemd_unit]) {
        return wait_for_service_stopped("systemctl", &["is-active", "--quiet", systemd_unit]);
    }
    stop_openrc_service(openrc_service)
}

fn restart_openrc_service(service: &str) -> bool {
    stop_openrc_service(service) && start_openrc_service(service)
}

fn start_openrc_service(service: &str) -> bool {
    command_runs("rc-service", &[service, "start"])
        && wait_for_openrc_service_state(service, OpenrcServiceState::Started)
}

fn stop_openrc_service(service: &str) -> bool {
    command_runs("rc-service", &[service, "stop"])
        && wait_for_openrc_service_state(service, OpenrcServiceState::Stopped)
}

fn wait_for_service_ready(program: &str, args: &[&str]) -> bool {
    let deadline = Instant::now() + service_ready_timeout();
    loop {
        if command_succeeds(program, args) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(SERVICE_READY_POLL_INTERVAL);
    }
}

fn wait_for_service_stopped(program: &str, args: &[&str]) -> bool {
    let deadline = Instant::now() + service_ready_timeout();
    loop {
        if !command_succeeds(program, args) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(SERVICE_READY_POLL_INTERVAL);
    }
}

fn wait_for_openrc_service_state(service: &str, expected: OpenrcServiceState) -> bool {
    wait_for_openrc_service_state_with_probe(
        expected,
        service_ready_timeout(),
        SERVICE_READY_POLL_INTERVAL,
        || openrc_service_state(service),
    )
}

fn wait_for_openrc_service_state_with_probe<F>(
    expected: OpenrcServiceState,
    timeout: Duration,
    poll_interval: Duration,
    mut probe: F,
) -> bool
where
    F: FnMut() -> OpenrcServiceState,
{
    let deadline = Instant::now() + timeout;
    let mut confirmations = 0;
    loop {
        if Instant::now() >= deadline {
            return false;
        }
        if probe() == expected {
            if Instant::now() >= deadline {
                return false;
            }
            confirmations += 1;
            if confirmations >= OPENRC_STATUS_CONFIRMATIONS {
                return true;
            }
        } else {
            confirmations = 0;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(poll_interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn openrc_service_state(service: &str) -> OpenrcServiceState {
    let Ok(output) = Command::new("rc-service")
        .args([service, "status"])
        .output()
    else {
        return OpenrcServiceState::Unknown;
    };

    parse_openrc_service_state(&String::from_utf8_lossy(&output.stdout))
        .or_else(|| parse_openrc_service_state(&String::from_utf8_lossy(&output.stderr)))
        .unwrap_or(OpenrcServiceState::Unknown)
}

// OpenRC uses nonzero exit statuses for both terminal and transitional states.
fn parse_openrc_service_state(output: &str) -> Option<OpenrcServiceState> {
    output.lines().find_map(|line| {
        let normalized = line.trim().to_ascii_lowercase();
        let (_, state) = normalized.split_once("status:")?;
        match state.split_whitespace().next()? {
            "started" => Some(OpenrcServiceState::Started),
            "stopped" => Some(OpenrcServiceState::Stopped),
            "starting" => Some(OpenrcServiceState::Starting),
            "stopping" => Some(OpenrcServiceState::Stopping),
            _ => None,
        }
    })
}

pub(super) fn service_ready_timeout() -> Duration {
    if cfg!(debug_assertions)
        && let Ok(timeout_ms) = std::env::var("XP_OPS_TEST_SERVICE_READY_TIMEOUT_MS")
        && let Ok(timeout_ms) = timeout_ms.parse::<u64>()
    {
        return Duration::from_millis(timeout_ms);
    }
    SERVICE_READY_TIMEOUT
}

pub(crate) fn service_commands_are_disabled(paths: &Paths) -> bool {
    is_test_root(paths.root()) && !test_enable_service_restart()
}

fn test_enable_service_restart() -> bool {
    cfg!(debug_assertions)
        && matches!(
            std::env::var("XP_OPS_TEST_ENABLE_SERVICE").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        )
}

pub(super) fn command_succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .status()
        .ok()
        .is_some_and(|status| status.success())
}

fn command_runs(program: &str, args: &[&str]) -> bool {
    Command::new(program).args(args).status().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_ignores_fallback_capability() {
        let mut response = ControlResponse {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            request_id: "test".into(),
            generation: 7,
            state: GenerationState::Active,
            error: None,
            metrics: None,
            reality_tls_fallback_v1: true,
            traffic_stats_v1: false,
            membership_stats: Vec::new(),
            self_test_skipped: Vec::new(),
            managed_tls_fallback_ready: Some(false),
            managed_tls_fallback_reason: Some("canary unavailable".into()),
        };
        assert!(snapshot_is_active(&response));
        response.managed_tls_fallback_ready = None;
        assert!(snapshot_is_active(&response));
        response.managed_tls_fallback_ready = Some(true);
        assert!(snapshot_is_active(&response));
        response.state = GenerationState::Ready;
        assert!(!snapshot_is_active(&response));
        response.state = GenerationState::Active;
        response.generation = 0;
        assert!(!snapshot_is_active(&response));
    }

    #[test]
    fn parses_openrc_stopping_as_a_distinct_nonterminal_state() {
        assert_eq!(
            parse_openrc_service_state(" * status: stopping\n"),
            Some(OpenrcServiceState::Stopping)
        );
        assert_eq!(
            parse_openrc_service_state(" * status: stopped\n"),
            Some(OpenrcServiceState::Stopped)
        );
    }

    #[test]
    fn parses_openrc_started_and_unknown_statuses() {
        assert_eq!(
            parse_openrc_service_state(" * status: started\n"),
            Some(OpenrcServiceState::Started)
        );
        assert_eq!(parse_openrc_service_state("status: crashed\n"), None);
    }

    #[test]
    fn requires_all_openrc_confirmations_before_the_deadline() {
        let mut probes = 0;

        assert!(!wait_for_openrc_service_state_with_probe(
            OpenrcServiceState::Started,
            Duration::from_millis(50),
            Duration::from_millis(100),
            || {
                probes += 1;
                OpenrcServiceState::Started
            },
        ));
        assert_eq!(probes, 1);
    }
}
