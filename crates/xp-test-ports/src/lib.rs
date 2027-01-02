//! Shared deterministic local port helpers for tests.

use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU16, Ordering};

const BASE: u16 = 20000;
const SPAN: u16 = 10000;

fn next_candidate() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    BASE + (NEXT.fetch_add(1, Ordering::Relaxed) % SPAN)
}

fn bind_if_free(bind_addr: &str, port: u16) -> Option<TcpListener> {
    let listener = TcpListener::bind((bind_addr, port)).ok()?;
    listener
        .local_addr()
        .ok()
        .filter(|addr| addr.port() == port)
        .map(|_| listener)
}

/// Picks one free TCP port on `bind_addr` below the Linux ephemeral range.
pub fn free_port(bind_addr: &str, excluded: &[u16]) -> u16 {
    for _ in 0..SPAN {
        let port = next_candidate();
        if excluded.contains(&port) {
            continue;
        }
        if bind_if_free(bind_addr, port).is_some() {
            return port;
        }
    }
    panic!("no free port in {BASE}..{} on {bind_addr}", BASE + SPAN);
}

/// Picks `count` distinct free TCP ports on `bind_addr`.
pub fn free_ports(bind_addr: &str, count: usize) -> Vec<u16> {
    let mut listeners = Vec::with_capacity(count);
    let mut ports = Vec::with_capacity(count);
    for _ in 0..SPAN {
        if ports.len() == count {
            break;
        }
        let port = next_candidate();
        if ports.contains(&port) {
            continue;
        }
        if let Some(listener) = bind_if_free(bind_addr, port) {
            ports.push(port);
            listeners.push(listener);
        }
    }
    assert_eq!(
        ports.len(),
        count,
        "not enough free ports in {BASE}..{} on {bind_addr}",
        BASE + SPAN
    );
    drop(listeners);
    ports
}

/// Occupies one free TCP port and returns its live listener.
pub fn occupy_port(bind_addr: &str, excluded: &[u16]) -> (TcpListener, u16) {
    for _ in 0..SPAN {
        let port = next_candidate();
        if excluded.contains(&port) {
            continue;
        }
        if let Some(listener) = bind_if_free(bind_addr, port) {
            return (listener, port);
        }
    }
    panic!(
        "no occupiable port in {BASE}..{} on {bind_addr}",
        BASE + SPAN
    );
}

/// Convenience loopback address for tests that only need one free port.
pub fn free_loopback_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], free_port("127.0.0.1", &[])))
}
