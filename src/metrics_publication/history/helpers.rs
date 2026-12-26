use chrono::DateTime;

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
