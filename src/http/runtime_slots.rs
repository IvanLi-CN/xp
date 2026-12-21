use chrono::{SecondsFormat, Timelike as _, Utc};

use crate::node_runtime::{NodeRuntimeHistorySlot, RuntimeSummaryStatus};

pub(super) fn unknown_runtime_slots() -> Vec<NodeRuntimeHistorySlot> {
    let now = Utc::now();
    let base = now
        .with_minute(if now.minute() < 30 { 0 } else { 30 })
        .and_then(|v| v.with_second(0))
        .and_then(|v| v.with_nanosecond(0))
        .unwrap_or(now);
    let mut slots = Vec::with_capacity(7 * 24 * 2);
    for i in (0..(7 * 24 * 2)).rev() {
        let at = base - chrono::Duration::minutes((i as i64) * 30);
        slots.push(NodeRuntimeHistorySlot {
            slot_start: at.to_rfc3339_opts(SecondsFormat::Secs, true),
            status: RuntimeSummaryStatus::Unknown,
            components: Vec::new(),
        });
    }
    slots
}
