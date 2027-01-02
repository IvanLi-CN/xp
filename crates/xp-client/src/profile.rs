//! Runtime resource profiles (ADR 0055).
//!
//! Two router classes are first-class: soft routers with ample memory and disk, and hard
//! routers around 128 MiB. `--profile auto` resolves from `/proc/meminfo` once at startup and
//! the daemon passes the resolved value to the core, so both roles agree. The profile is a
//! ceiling on configuration and internal tables, never a hidden rewrite of operator values.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// `auto` chooses `hard` below this physical-memory ceiling (128–256 MiB class routers).
pub const HARD_MEMORY_THRESHOLD_KIB: u64 = 256 * 1024;
pub const HARD_MAX_CONNECTIONS: usize = 256;
pub const HARD_MAX_TCP_BUFFER_KIB: usize = 16;
pub const HARD_MAX_DNS_CACHE_ENTRIES: usize = 512;
pub const HARD_MAX_RULES: usize = 1024;
pub const HARD_DOMAIN_ENTRIES: usize = 1024;
pub const HARD_FAKE_IP_ENTRIES: usize = 512;
pub const HARD_SNIFFER_FAILURE_ENTRIES: usize = 128;
pub const HARD_SNIFFER_BUFFER_BYTES: usize = 16 * 1024;
pub const HARD_DNS_INFLIGHT: usize = 16;
pub const HARD_HTTP_CONNECTIONS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
#[value(rename_all = "lower")]
pub enum ProfileArg {
    #[default]
    Auto,
    Soft,
    Hard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceProfile {
    Soft,
    Hard,
}

impl ProfileArg {
    /// Resolves `auto` once, before the runtime and both processes start.
    pub fn resolve(self) -> ResourceProfile {
        match self {
            Self::Soft => ResourceProfile::Soft,
            Self::Hard => ResourceProfile::Hard,
            Self::Auto => profile_for_memory(read_mem_total_kib()),
        }
    }
}

impl ResourceProfile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Hard => "hard",
        }
    }

    pub fn max_connections(self) -> usize {
        match self {
            Self::Soft => 10_000,
            Self::Hard => HARD_MAX_CONNECTIONS,
        }
    }

    pub fn max_tcp_buffer_kib(self) -> usize {
        match self {
            Self::Soft => 1024,
            Self::Hard => HARD_MAX_TCP_BUFFER_KIB,
        }
    }

    pub fn max_dns_cache_entries(self) -> usize {
        match self {
            Self::Soft => 65_536,
            Self::Hard => HARD_MAX_DNS_CACHE_ENTRIES,
        }
    }

    pub fn max_rules(self) -> usize {
        match self {
            Self::Soft => crate::routing::MAX_RULES,
            Self::Hard => HARD_MAX_RULES,
        }
    }

    pub fn domain_entries(self) -> usize {
        match self {
            Self::Soft => 4096,
            Self::Hard => HARD_DOMAIN_ENTRIES,
        }
    }

    pub fn fake_ip_entries(self) -> usize {
        match self {
            Self::Soft => 1000,
            Self::Hard => HARD_FAKE_IP_ENTRIES,
        }
    }

    pub fn sniffer_failure_entries(self) -> usize {
        HARD_SNIFFER_FAILURE_ENTRIES
    }

    pub fn sniffer_buffer_bytes(self) -> usize {
        match self {
            Self::Soft => 64 * 1024,
            Self::Hard => HARD_SNIFFER_BUFFER_BYTES,
        }
    }

    pub fn dns_inflight(self) -> usize {
        match self {
            Self::Soft => 64,
            Self::Hard => HARD_DNS_INFLIGHT,
        }
    }

    pub fn http_connections(self) -> usize {
        match self {
            Self::Soft => 64,
            Self::Hard => HARD_HTTP_CONNECTIONS,
        }
    }

    /// `None` leaves tokio's default worker count; `hard` pins one worker per process.
    pub fn worker_threads(self) -> Option<usize> {
        match self {
            Self::Soft => None,
            Self::Hard => Some(1),
        }
    }

    /// Profile-tuned XHTTP/REALITY multiplexing limits avoiding short-request exhaustion.
    pub fn reality_xmux(self) -> xp_transport::XmuxSettings {
        let (max_connections, max_concurrency) = match self {
            Self::Soft => (8, 64),
            Self::Hard => (4, 32),
        };
        xp_transport::XmuxSettings {
            max_connections,
            max_concurrency,
            c_max_reuse_times: 0,
            h_max_request_times: 0,
            h_max_reusable_secs: 600,
            h_keep_alive_period: 10,
        }
    }
}

fn profile_for_memory(total_kib: Option<u64>) -> ResourceProfile {
    match total_kib {
        Some(total) if total < HARD_MEMORY_THRESHOLD_KIB => ResourceProfile::Hard,
        Some(_) => ResourceProfile::Soft,
        // Unreadable `/proc/meminfo` is unusual on Linux; stay conservative instead of
        // letting an unknown device allocate the soft-router ceilings.
        None => ResourceProfile::Hard,
    }
}

fn read_mem_total_kib() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_mem_total_kib(&text)
}

fn parse_mem_total_kib(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let rest = line.strip_prefix("MemTotal:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_chooses_hard_only_for_memory_limited_devices() {
        assert_eq!(profile_for_memory(Some(128 * 1024)), ResourceProfile::Hard);
        assert_eq!(profile_for_memory(Some(240 * 1024)), ResourceProfile::Hard);
        assert_eq!(profile_for_memory(Some(512 * 1024)), ResourceProfile::Soft);
        assert_eq!(profile_for_memory(None), ResourceProfile::Hard);
    }

    #[test]
    fn parses_memtotal_kib() {
        let text = "MemTotal:         131072 kB\nMemFree:           65536 kB\n";
        assert_eq!(parse_mem_total_kib(text), Some(131_072));
        assert_eq!(parse_mem_total_kib("MemFree: 1 kB\n"), None);
    }
}
