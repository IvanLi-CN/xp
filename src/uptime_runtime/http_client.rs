use std::{net::SocketAddr, time::Duration};

use crate::uptime_monitor::{DEFAULT_CONNECT_TIMEOUT_SECONDS, ObservationError};

/// Pins the client to every resolved public address. Overriding one address per `resolve` call
/// replaces the previous override and leaves only the last address, which breaks IPv4-only
/// observers when a dual-stack host resolves IPv6 last. hyper-util divides the per-family
/// `connect_timeout` across the pinned addresses, so the whole family stays within the 5 second
/// connect bound.
pub(super) fn build_http_client(
    host: &str,
    addresses: &[SocketAddr],
    remaining: Duration,
) -> Result<reqwest::Client, ObservationError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(u64::from(
            DEFAULT_CONNECT_TIMEOUT_SECONDS,
        )))
        .timeout(remaining)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, addresses)
        .build()
        .map_err(|_| ObservationError::Internal)
}
