use std::collections::BTreeMap;

use super::{Capability, ResourceRollup, ResourceSnapshot, RollupValue, SAMPLE_INTERVAL};

pub(super) struct RollupAccumulator {
    pub(super) bucket: Option<i64>,
    expected_samples: u32,
    captured_samples: u32,
    values: BTreeMap<String, RollupAccumulatorValue>,
}

#[derive(Debug, Default)]
pub(super) struct RollupAccumulatorValue {
    min: Option<f64>,
    sum: f64,
    max: Option<f64>,
    last: Option<f64>,
    count: u32,
    counter_sum: f64,
    counter_reset: bool,
    capability: Capability,
}

impl RollupAccumulator {
    pub(super) fn new() -> Self {
        Self {
            bucket: None,
            expected_samples: 4,
            captured_samples: 0,
            values: BTreeMap::new(),
        }
    }

    pub(super) fn add(
        &mut self,
        snapshot: &ResourceSnapshot,
        bucket: i64,
    ) -> Option<ResourceRollup> {
        let completed = if self.bucket.is_some() && self.bucket != Some(bucket) {
            self.finish()
        } else {
            None
        };
        if self.bucket != Some(bucket) {
            self.bucket = Some(bucket);
            self.expected_samples = 4;
            self.captured_samples = 0;
            self.values.clear();
        }
        self.captured_samples = self.captured_samples.saturating_add(1);
        self.record(
            "domain.cpu_busy_percent",
            snapshot.domain.cpu_busy_percent.value,
            snapshot.domain.cpu_busy_percent.capability,
        );
        self.record(
            "domain.cpu_iowait_percent",
            snapshot.domain.cpu_iowait_percent.value,
            snapshot.domain.cpu_iowait_percent.capability,
        );
        self.record(
            "domain.memory_available_bytes",
            snapshot
                .domain
                .memory_available_bytes
                .value
                .map(|value| value as f64),
            snapshot.domain.memory_available_bytes.capability,
        );
        self.record(
            "domain.memory_total_bytes",
            snapshot
                .domain
                .memory_total_bytes
                .value
                .map(|value| value as f64),
            snapshot.domain.memory_total_bytes.capability,
        );
        self.record(
            "domain.load1",
            snapshot.domain.load1.value,
            snapshot.domain.load1.capability,
        );
        self.record(
            "domain.swap_total_bytes",
            snapshot
                .domain
                .swap_total_bytes
                .value
                .map(|value| value as f64),
            snapshot.domain.swap_total_bytes.capability,
        );
        self.record(
            "domain.swap_free_bytes",
            snapshot
                .domain
                .swap_free_bytes
                .value
                .map(|value| value as f64),
            snapshot.domain.swap_free_bytes.capability,
        );
        for filesystem in &snapshot.domain.filesystems {
            self.record(
                &format!("domain.filesystem.{}.used_percent", filesystem.mount),
                filesystem.used_percent,
                filesystem.capability,
            );
            self.record(
                &format!("domain.filesystem.{}.used_inode_percent", filesystem.mount),
                filesystem.used_inode_percent,
                filesystem.capability,
            );
        }
        for runtime in &snapshot.runtimes {
            self.record(
                &format!("{}.cpu_percent", runtime.role.as_str()),
                runtime.metrics.cpu_percent.value,
                runtime.metrics.cpu_percent.capability,
            );
            self.record(
                &format!("{}.rss_bytes", runtime.role.as_str()),
                runtime.metrics.rss_bytes.value.map(|value| value as f64),
                runtime.metrics.rss_bytes.capability,
            );
            self.record(
                &format!("{}.pss_bytes", runtime.role.as_str()),
                runtime.metrics.pss_bytes.value.map(|value| value as f64),
                runtime.metrics.pss_bytes.capability,
            );
            self.record(
                &format!("{}.read_bytes_per_second", runtime.role.as_str()),
                runtime.metrics.read_bytes_per_second.value,
                runtime.metrics.read_bytes_per_second.capability,
            );
            self.record(
                &format!("{}.write_bytes_per_second", runtime.role.as_str()),
                runtime.metrics.write_bytes_per_second.value,
                runtime.metrics.write_bytes_per_second.capability,
            );
            self.record(
                &format!("{}.fd_count", runtime.role.as_str()),
                runtime.metrics.fd_count.value.map(|value| value as f64),
                runtime.metrics.fd_count.capability,
            );
            self.record(
                &format!("{}.thread_count", runtime.role.as_str()),
                runtime.metrics.thread_count.value.map(|value| value as f64),
                runtime.metrics.thread_count.capability,
            );
        }
        completed
    }

    pub(super) fn record(&mut self, key: &str, value: Option<f64>, capability: Capability) {
        let entry = self.values.entry(key.to_string()).or_default();
        entry.capability = entry.capability.worst(capability);
        let Some(value) = value else {
            if key.ends_with("read_bytes_per_second") || key.ends_with("write_bytes_per_second") {
                entry.counter_reset = true;
            }
            return;
        };
        entry.min = Some(entry.min.map_or(value, |current| current.min(value)));
        entry.max = Some(entry.max.map_or(value, |current| current.max(value)));
        entry.sum += value;
        if key.ends_with("read_bytes_per_second") || key.ends_with("write_bytes_per_second") {
            entry.counter_sum += value * SAMPLE_INTERVAL.as_secs_f64();
        }
        entry.last = Some(value);
        entry.count = entry.count.saturating_add(1);
    }

    pub(super) fn finish(&mut self) -> Option<ResourceRollup> {
        let bucket = self.bucket?;
        let values = self
            .values
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    RollupValue {
                        min: value.min,
                        mean: (value.count > 0).then(|| value.sum / f64::from(value.count)),
                        max: value.max,
                        last: value.last,
                        counter_delta: (!value.counter_reset && value.counter_sum > 0.0)
                            .then_some(value.counter_sum),
                        capability: value.capability,
                    },
                )
            })
            .collect();
        Some(ResourceRollup {
            node_id: String::new(),
            bucket_start_unix_seconds: bucket,
            expected_samples: self.expected_samples,
            captured_samples: self.captured_samples,
            capability: self
                .values
                .values()
                .fold(Capability::Supported, |current, value| {
                    current.worst(value.capability)
                }),
            values,
        })
    }
}
