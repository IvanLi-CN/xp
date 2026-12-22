//! `--role core` assembly: TUN, stack, resolver and control endpoint.

use crate::profile::ResourceProfile;
use anyhow::Result;
use std::path::PathBuf;

#[cfg(target_os = "linux")]
use {
    crate::config::{ClientConfig, build_routing_snapshot},
    crate::control::{self, CoreState},
    crate::dispatch::Dispatcher,
    crate::dns::Resolver,
    crate::metrics::Metrics,
    crate::netstack::{Netstack, NetstackConfig},
    anyhow::Context,
    smoltcp::wire::IpAddress,
    std::sync::Arc,
};

pub struct CoreOptions {
    pub config_path: PathBuf,
    pub control_socket: PathBuf,
    pub profile: ResourceProfile,
}

#[cfg(target_os = "linux")]
pub async fn run(options: CoreOptions) -> Result<()> {
    inherit_parent_death_signal();
    let config = match crate::privilege::inherited_fd(crate::privilege::CONFIG_FD_ENV) {
        Some(fd) => ClientConfig::load_fd(fd, &options.config_path)?,
        None => ClientConfig::load(&options.config_path)?,
    };
    config.validate_with(options.profile)?;

    let snapshot = build_routing_snapshot(&config, options.profile).await?;
    let metrics = Arc::new(Metrics::new());
    let dispatcher = Arc::new(Dispatcher::new(snapshot));
    let upstream = config.dns.upstream.parse().context("dns.upstream")?;
    let resolver = Arc::new(Resolver::with_profile(
        upstream,
        config.dns.cache_entries,
        options.profile,
    ));
    let state = Arc::new(CoreState::new(
        metrics.clone(),
        dispatcher.clone(),
        resolver.clone(),
        options.profile,
    ));
    let stack_config = NetstackConfig {
        address: IpAddress::v4(10, 0, 0, 1),
        prefix_len: 32,
        mtu: config.tun.mtu,
        max_connections: config.limits.max_connections,
        buffer_bytes: config.limits.tcp_buffer_kib.saturating_mul(1024),
        dns_inflight: options.profile.dns_inflight(),
    };
    let stack = Netstack::new(stack_config, metrics.clone())?;
    let io = inherit_tun(&config)?;
    let control_task = tokio::spawn(control::serve(options.control_socket, state.clone()));
    let health_task = tokio::spawn(crate::health::run(dispatcher.clone(), resolver.clone()));
    let signal = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::select! {
        result = stack.run(io, dispatcher, resolver) => result.map_err(Into::into),
        _ = state.shutdown.notified() => Ok(()),
        result = control_task => {
            result.context("control task")??;
            Ok(())
        }
        result = signal => result,
    };
    health_task.abort();
    result
}

/// Makes an orphaned core exit when the daemon dies without a clean shutdown.
#[cfg(target_os = "linux")]
fn inherit_parent_death_signal() {
    // SAFETY: both calls take no pointers and are safe before the runtime starts.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
        if libc::getppid() == 1 {
            std::process::exit(0);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn run(_options: CoreOptions) -> Result<()> {
    anyhow::bail!("the core role requires Linux")
}

/// Adopts the descriptor the daemon created, or opens the device when this process is the
/// daemon-less form used by the host gates.
#[cfg(target_os = "linux")]
fn inherit_tun(config: &ClientConfig) -> Result<crate::packet_io::linux::TunDevice> {
    let Some(fd) = crate::privilege::inherited_fd(crate::privilege::TUN_FD_ENV) else {
        return open_tun(config);
    };
    // SAFETY: the daemon clears `CLOEXEC` on this descriptor, passes its number only to this
    // child and keeps its own duplicate, so this process is the sole owner of the number.
    let tun = unsafe { crate::privilege::adopt(fd) };
    crate::packet_io::linux::TunDevice::from_fd(tun, &config.tun.name, config.tun.mtu)
        .with_context(|| format!("adopt tun {}", config.tun.name))
}

#[cfg(target_os = "linux")]
fn open_tun(config: &ClientConfig) -> Result<crate::packet_io::linux::TunDevice> {
    // The interface carries no kernel address on purpose: the resolver VIP must be
    // forwarded into the stack, and a local address would make the kernel deliver
    // those packets to itself. The packaging routes the VIP to this device instead.
    crate::packet_io::linux::TunDevice::open(&config.tun.name, config.tun.mtu)
        .with_context(|| format!("open tun {}", config.tun.name))
}
