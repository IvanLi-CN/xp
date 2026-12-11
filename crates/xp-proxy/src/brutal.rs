//! Window-based Brutal congestion controller.
//!
//! Hysteria2's Brutal targets a fixed bandwidth. quinn's pacer does not consume a
//! controller-provided pacing rate, so this controller expresses the target as a
//! receive window derived from the configured bandwidth and the current RTT. It
//! deliberately ignores loss events; operators must configure a rate the path can
//! actually carry.

use std::{
    any::Any,
    sync::Arc,
    time::{Duration, Instant},
};

use quinn_proto::{
    RttEstimator,
    congestion::{Controller, ControllerFactory, ControllerMetrics},
};

/// Brutal configuration for one QUIC connection.
#[derive(Debug)]
pub(crate) struct BrutalConfig {
    rate_bps: u64,
}

impl BrutalConfig {
    pub(crate) fn new(rate_bps: u64) -> Self {
        Self {
            rate_bps: rate_bps.max(1),
        }
    }
}

impl ControllerFactory for BrutalConfig {
    fn build(self: Arc<Self>, _now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Brutal {
            rate_bps: self.rate_bps,
            mtu: u64::from(current_mtu.max(1200)),
            window: 10 * u64::from(current_mtu.max(1200)),
        })
    }
}

#[derive(Debug, Clone)]
struct Brutal {
    rate_bps: u64,
    mtu: u64,
    window: u64,
}

impl Brutal {
    fn update_window(&mut self, rtt: Duration) {
        let rtt = rtt.as_secs_f64().max(0.001);
        let target = (self.rate_bps as f64 / 8.0 * rtt) as u64;
        self.window = target.max(2 * self.mtu).min(64 * 1024 * 1024);
    }
}

impl Controller for Brutal {
    fn on_ack(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _bytes: u64,
        _app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.update_window(rtt.get());
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu.max(1200));
        self.window = self.window.max(2 * self.mtu);
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = ControllerMetrics::default();
        metrics.congestion_window = self.window;
        metrics.pacing_rate = Some(self.rate_bps.div_ceil(8));
        metrics
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
