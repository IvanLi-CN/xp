use chrono::DateTime;

use crate::{
    metrics_publication::{family, sample},
    node_runtime::{LocalNodeRuntimeSnapshot, NodeRuntimeEventKind},
};

pub(super) fn resource_rollup_metric_labels(key: &str) -> (String, Option<String>) {
    if let Some(rest) = key.strip_prefix("domain.filesystem.")
        && let Some((mount, field)) = rest.rsplit_once('.')
    {
        return (
            format!("filesystem.{field}"),
            Some(crate::metrics_publication::mount_label(mount).into_owned()),
        );
    }
    (key.to_string(), None)
}

pub(super) fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.timestamp())
}

pub(super) fn render_runtime_restart_events(out: &mut String, runtime: &LocalNodeRuntimeSnapshot) {
    let mut restart_events = std::collections::BTreeMap::new();
    for event in &runtime.events {
        if event.kind == NodeRuntimeEventKind::StatusChanged {
            continue;
        }
        let Some(occurred_at) = parse_rfc3339_unix(&event.occurred_at) else {
            continue;
        };
        let key = (
            event.component.as_str(),
            event.kind.as_str(),
            event
                .to_status
                .map(|status| status.as_str())
                .unwrap_or("none"),
        );
        let entry = restart_events.entry(key).or_insert(occurred_at);
        if occurred_at > *entry {
            *entry = occurred_at;
        }
    }
    if restart_events.is_empty() {
        return;
    }
    family(
        out,
        "xp_runtime_component_event_timestamp_seconds",
        "Unix time of the latest restart lifecycle event per component and kind.",
    );
    for ((component, kind, status), occurred_at) in restart_events {
        sample(
            out,
            "xp_runtime_component_event_timestamp_seconds",
            &[("component", component), ("kind", kind), ("status", status)],
            occurred_at,
        );
    }
}
