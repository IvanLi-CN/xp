//! Automatic subscription refresh (REQ-SUBSCRIPTION).
//!
//! This module owns the timer, the attempt bookkeeping and the install path. Installing a
//! fetched feed persists nothing unless the core accepted the new pool, so a failed attempt
//! leaves the previous endpoint set exactly as it was and only the reported error moves.

use crate::config::ensure_client_key;
use crate::config::{ClientConfig, DEFAULT_SUBSCRIPTION_REFRESH_SECS, SubscriptionConfig};
use crate::daemon::{DaemonState, apply_endpoints};
use crate::daemon_util::{
    apply_imported_report, fetch_options_for_config, selected_endpoint_survives, usable_endpoints,
};
use crate::store;
use crate::subscription;
use anyhow::Result;
use sha2::{Digest as _, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Mutex, Notify};

/// How often the schedule is recomputed while nothing is due, so an operator's edit is
/// noticed within a minute instead of a whole interval.
const IDLE_POLL: Duration = Duration::from_secs(60);
/// A failed attempt retries on this delay instead of the full interval: a router behind a
/// flaky link recovers without an operator.
const RETRY: Duration = Duration::from_secs(300);

/// What `/api/status` reports about the timer.
#[derive(Debug, Default, Clone)]
pub struct RefreshSnapshot {
    pub last_attempt_at: Option<String>,
    pub last_error: Option<String>,
    /// When the next attempt falls due, so the page can show a time instead of only a cycle.
    pub next_due_at: Option<String>,
}

/// One applied feed, in the shape the API reports.
pub(crate) struct Installed {
    pub(crate) imported: usize,
    pub(crate) skipped: Vec<String>,
    pub(crate) selected: String,
    pub(crate) updated_at: String,
}

/// Refreshes the configured feed on its own schedule.
///
/// A failed attempt keeps the installed endpoint set: `install` writes only after the core
/// accepted the new pool, and that error is what the timer reports.
pub(crate) fn spawn(state: Arc<DaemonState>) {
    tokio::spawn(async move {
        loop {
            let wait = state.refresher.next(&state.config_path).await;
            // A new cycle or a fresh install must take effect now. Sleeping out the deadline
            // the previous schedule computed would keep the old interval for up to a day.
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = state.refresher.wait_replanned() => continue,
            }
            let Some(url) = state.refresher.claim(&state.config_path).await else {
                continue;
            };
            state.attempt_refresh(&url).await;
        }
    });
}

impl DaemonState {
    /// One automatic attempt: fetch outside the config lock, install under it.
    async fn attempt_refresh(&self, url: &str) {
        // An upgrade replaces the binary and restarts the core. Installing a feed inside that
        // window would hand the candidate a document it was never verified against.
        let result = if self.upgrading.load(Ordering::SeqCst) {
            Err(anyhow::anyhow!("core upgrade in progress"))
        } else {
            match crate::fetch::fetch_text_with_headers(url, &self.pull_headers()).await {
                Ok(body) => install(self, url, &body, true).await.map(|_| ()),
                Err(error) => Err(error),
            }
        };
        if let Err(error) = &result {
            eprintln!("xp-client subscription refresh failed: {error:#}");
        }
        let interval = ClientConfig::load(&self.config_path)
            .ok()
            .and_then(|config| config.effective_interval_secs());
        self.refresher.finish(&result, interval).await;
    }
}

/// Parses and installs a fetched body: hot-swap through the core, then persist.
///
/// Nothing reaches disk unless the core accepted the new pool, so a failed pull leaves the
/// previous endpoint set in place. `expect_unchanged` is set by the timer: it must never
/// resurrect a feed the operator cleared or repointed while the body was in flight.
pub(crate) async fn install(
    state: &DaemonState,
    url: &str,
    body: &str,
    expect_unchanged: bool,
) -> Result<Installed> {
    // Provider and GeoIP resolution performs network I/O. Hold the config lock only while
    // reading the document and re-check the feed after the fetch; otherwise every admin write
    // waits behind a slow provider for up to the resolution deadline.
    let (client_key, fetch_options, import_profile_network) = {
        let _write = state.config.lock().await;
        let mut config = ClientConfig::load(&state.config_path)?;
        if expect_unchanged {
            ensure_feed_unchanged(&config, url)?;
        }
        let had_key = config
            .reality_private_key
            .as_deref()
            .is_some_and(|key| key.len() >= 32);
        let key = ensure_client_key(&mut config)?;
        if !had_key {
            store::save(&state.config_path, &config)?;
        }
        let options = fetch_options_for_config(&config);
        let import_profile_network = config
            .subscription
            .as_ref()
            .is_some_and(|subscription| subscription.import_profile_network);
        (key, options, import_profile_network)
    };
    let report = subscription::import_text_resolved_with_options(
        body,
        &client_key,
        &state.pull_headers(),
        &fetch_options,
        import_profile_network,
    )
    .await?;
    let _write = state.config.lock().await;
    let mut config = ClientConfig::load(&state.config_path)?;
    if expect_unchanged {
        // The operator may have repointed or cleared the feed while the body was in flight.
        // Installing then would resurrect an exit set they just removed.
        ensure_feed_unchanged(&config, url)?;
    }
    let previous_url = config.subscription.as_ref().map(|feed| feed.url.clone());
    let interval_secs = config
        .subscription
        .as_ref()
        .and_then(|feed| feed.interval_secs);
    let import_profile_network = config
        .subscription
        .as_ref()
        .is_some_and(|feed| feed.import_profile_network);
    // Switching to another feed replaces the exit set. A pin that belonged to the previous
    // feed must not make the new subscription fail; keep it only when the new set still
    // contains that endpoint.
    if previous_url.as_deref() != Some(url) && !config.selected.is_empty() {
        let (usable, _) = usable_endpoints(&config, report.endpoints.clone());
        if !selected_endpoint_survives(&config, &usable) {
            config.selected.clear();
        }
    }
    let updated_at = now_stamp();
    config.subscription = Some(SubscriptionConfig {
        url: url.to_owned(),
        updated_at: updated_at.clone(),
        interval_secs,
        import_profile_network,
    });
    // A projection is authoritative about the set: an empty answer and a vanished pin are
    // both its decisions, not failures.
    let authoritative = report.policy.is_some();
    let (endpoints, mut pre_skipped) = apply_imported_report(&mut config, report);
    let dropped = apply_endpoints(state, &mut config, endpoints, authoritative).await?;
    pre_skipped.extend(dropped);
    // `updated_at` just moved: the timer recomputes instead of sleeping out the old deadline.
    state.refresher.replan().await;
    Ok(Installed {
        imported: config.endpoints.len(),
        skipped: pre_skipped,
        selected: config.selected.clone(),
        updated_at,
    })
}

fn ensure_feed_unchanged(config: &ClientConfig, url: &str) -> Result<()> {
    match config.subscription.as_ref() {
        Some(feed) if feed.url == url => Ok(()),
        Some(_) => anyhow::bail!("subscription url changed while the feed was fetching"),
        None => anyhow::bail!("subscription was cleared while the feed was fetching"),
    }
}

#[derive(Default)]
struct Schedule {
    /// Unix second the next attempt is due; `None` recomputes it from the document.
    due: Option<u64>,
    last_attempt_at: Option<String>,
    last_error: Option<String>,
}

/// Timer state for the configured feed.
#[derive(Default)]
pub struct Refresher {
    schedule: Mutex<Schedule>,
    /// Wakes the sleeping loop when a replan replaces the deadline it is waiting on.
    wake: Notify,
}

impl Refresher {
    /// How long to sleep before the next attempt. A document without a subscription only
    /// costs an idle poll.
    pub async fn next(&self, config_path: &Path) -> Duration {
        let Some((feed, interval)) = configured(config_path) else {
            return IDLE_POLL;
        };
        let now = unix_now();
        let mut schedule = self.schedule.lock().await;
        let due = match schedule.due {
            Some(due) => due,
            None => {
                let due = next_due(&feed.updated_at, interval, now);
                schedule.due = Some(due);
                due
            }
        };
        Duration::from_secs(due.saturating_sub(now).max(1))
    }

    /// Takes the attempt when it is due and names the url the document holds right now.
    /// `None` means another wake consumed it, or the operator just replanned the schedule.
    pub async fn claim(&self, config_path: &Path) -> Option<String> {
        let now = unix_now();
        let mut schedule = self.schedule.lock().await;
        if schedule.due.is_some_and(|due| due > now) {
            return None;
        }
        schedule.due = None;
        configured(config_path).map(|(feed, _)| feed.url)
    }

    /// Records the outcome and schedules the next attempt.
    pub async fn finish(&self, result: &anyhow::Result<()>, interval: Option<u64>) {
        let now = unix_now();
        let interval = interval.unwrap_or(DEFAULT_SUBSCRIPTION_REFRESH_SECS);
        let mut schedule = self.schedule.lock().await;
        schedule.last_attempt_at = Some(rfc3339(now));
        let delay = match result {
            Ok(()) => {
                schedule.last_error = None;
                interval
            }
            Err(error) => {
                schedule.last_error = Some(format!("{error:#}"));
                // Retrying at the full interval would leave a repaired feed undetected for a
                // day; retrying sooner than the operator asked would ignore their intent.
                interval.min(RETRY.as_secs())
            }
        };
        schedule.due = Some(now.saturating_add(delay));
    }

    /// Drops the computed deadline after an install moved `updated_at`.
    pub async fn replan(&self) {
        self.schedule.lock().await.due = None;
        // `notify_one` stores a permit when nothing is waiting, so a replan that lands
        // outside the sleep still makes the next wait return immediately.
        self.wake.notify_one();
    }

    /// Resolves when the schedule is replaced, so the loop can recompute instead of waiting
    /// out a deadline that no longer applies.
    async fn wait_replanned(&self) {
        self.wake.notified().await;
    }

    /// Reports the timer. `config_path` is only read when no deadline has been computed yet,
    /// which is the window between a replan and the next wake; doing it before the lock keeps
    /// the file read off the attempt path.
    pub async fn snapshot(&self, config_path: &Path) -> RefreshSnapshot {
        let derived = configured(config_path)
            .map(|(feed, interval)| next_due(&feed.updated_at, interval, unix_now()));
        let schedule = self.schedule.lock().await;
        RefreshSnapshot {
            last_attempt_at: schedule.last_attempt_at.clone(),
            last_error: schedule.last_error.clone(),
            // A deadline that already passed means the attempt is imminent, not that the page
            // should show a moment in the past.
            next_due_at: schedule
                .due
                .or(derived)
                .map(|due| rfc3339(due.max(unix_now()))),
        }
    }
}

/// The feed the document names and the cycle it runs on, if any. An unreadable document is
/// the same as none: the idle poll retries once the operator fixes it.
fn configured(config_path: &Path) -> Option<(SubscriptionConfig, u64)> {
    let config = ClientConfig::load(config_path).ok()?;
    let feed = config.subscription.clone()?;
    let interval = config
        .effective_interval_secs()
        .unwrap_or(DEFAULT_SUBSCRIPTION_REFRESH_SECS);
    Some((feed, interval))
}

/// When a feed last updated at `updated_at` becomes due.
///
/// A stamp that cannot be read or lies ahead of the clock is due immediately: the daemon
/// cannot verify the clock, and waiting an interval on a misread stamp silently freezes the
/// feed.
fn next_due(updated_at: &str, interval: u64, now: u64) -> u64 {
    match parse_rfc3339(updated_at) {
        Some(last) if last <= now => last.saturating_add(interval),
        _ => now,
    }
}

/// Current UTC time as RFC 3339 with second precision.
pub fn now_stamp() -> String {
    rfc3339(unix_now())
}

/// A device label for the pull log: enough entropy that two routers never collide, with no
/// new dependency and no credential status.
pub fn new_device_id(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(unix_now().to_be_bytes());
    if let Ok(elapsed) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.update(elapsed.subsec_nanos().to_be_bytes());
    }
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(path.to_string_lossy().as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

/// The UTC stamp of a moment `seconds_ago` before now, used to date a counter's start from
/// the uptime the core reports.
pub fn stamp_before(seconds_ago: u64) -> String {
    rfc3339(unix_now().saturating_sub(seconds_ago))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn rfc3339(seconds: u64) -> String {
    let (year, month, day) = civil_from_days(i64::try_from(seconds / 86_400).unwrap_or(0));
    let rest = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Parses the second-precision UTC form this crate writes; anything else is `None`.
fn parse_rfc3339(stamp: &str) -> Option<u64> {
    let bytes = stamp.as_bytes();
    let shaped = bytes.len() == 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'Z';
    if !shaped {
        return None;
    }
    let field = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<u64>().ok();
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(
        i64::try_from(year).ok()?,
        u32::try_from(month).ok()?,
        u32::try_from(day).ok()?,
    );
    let days = u64::try_from(days).ok()?;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Howard Hinnant's days-from-civil.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = i64::from(month);
    let shifted = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * shifted + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-from-civil inverse.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ClientConfig {
        serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "tun": {"name": "xp0", "mtu": 1420},
            "limits": {"max_connections": 256, "tcp_buffer_kib": 8},
        "dns": {"upstream": "1.1.1.1:53", "cache_entries": 512},
        "sniffer": {"enable": false}
        }))
        .expect("config")
    }

    #[test]
    fn partial_refresh_preserves_existing_policy() {
        use crate::routing::{RoutingMode, RuleProvider, RuleProviderBehavior};
        use std::collections::BTreeMap;
        let mut current = config();
        current.routing.mode = RoutingMode::Rule;
        current.routing.subscription_rules = vec!["DOMAIN,example.com,PROXY".into()];
        current.routing.rule_providers = BTreeMap::from([(
            "rules".to_owned(),
            RuleProvider {
                behavior: RuleProviderBehavior::Classical,
                payload: vec!["DOMAIN,provider.example".into()],
            },
        )]);
        current.routing.geoip =
            BTreeMap::from([("cn".to_owned(), vec!["203.0.113.0/24".to_owned()])]);
        current.routing.sub_rules = BTreeMap::from([(
            "direct".to_owned(),
            vec!["DOMAIN,sub.example,DIRECT".to_owned()],
        )]);

        let empty_report =
            |mode, rules, rule_providers, geoip, sub_rules| crate::subscription::ImportReport {
                endpoints: Vec::new(),
                skipped: Vec::new(),
                mode,
                policy: None,
                rules,
                groups: None,
                rule_providers,
                geoip,
                sub_rules,
                dns: None,
                sniffer: None,
            };
        apply_imported_report(&mut current, empty_report(None, None, None, None, None));
        assert_eq!(current.routing.mode, RoutingMode::Rule);
        assert_eq!(
            current.routing.subscription_rules,
            vec!["DOMAIN,example.com,PROXY".to_string()]
        );
        assert!(current.routing.rule_providers.contains_key("rules"));
        assert!(current.routing.geoip.contains_key("cn"));
        assert!(current.routing.sub_rules.contains_key("direct"));

        current.subscription = Some(crate::config::SubscriptionConfig {
            url: "https://example.test/sub".into(),
            updated_at: String::new(),
            interval_secs: None,
            import_profile_network: true,
        });
        apply_imported_report(
            &mut current,
            empty_report(
                Some(RoutingMode::Direct),
                Some(Vec::new()),
                Some(BTreeMap::new()),
                Some(BTreeMap::new()),
                Some(BTreeMap::new()),
            ),
        );
        assert_eq!(current.routing.mode, RoutingMode::Direct);
        assert!(current.routing.subscription_rules.is_empty());
        assert!(current.routing.rule_providers.is_empty());
        assert!(current.routing.geoip.is_empty());
        assert!(current.routing.sub_rules.is_empty());
    }

    #[test]
    fn projection_refresh_merges_partial_providers_and_clears_on_switch_or_empty() {
        use crate::routing::{RuleProvider, RuleProviderBehavior};
        use std::collections::BTreeMap;
        let mut current = config();
        let make_provider = |rule: &str| RuleProvider {
            behavior: RuleProviderBehavior::Classical,
            payload: vec![rule.to_owned()],
        };
        let proj_ep = crate::config::Endpoint {
            id: "ep1".to_owned(),
            name: "n1".to_owned(),
            node_id: Some("n1".to_owned()),
            node_name: Some("n1".to_owned()),
            region: None,
            server: crate::config::ServerConfig {
                dialer_proxy: None,
                address: "1.example.com:8388".to_owned(),
                transport: crate::config::TransportConfig::Ss2022 {
                    server_psk: "AQEBAQEBAQEBAQEBAQEBAQ==".to_owned(),
                    user_psk: "AgICAgICAgICAgICAgICAg==".to_owned(),
                },
            },
        };
        let proj_report = |endpoints, rule_providers| crate::subscription::ImportReport {
            endpoints,
            skipped: Vec::new(),
            mode: None,
            policy: Some(crate::subscription::ProjectionPolicy {
                generation: "g1".to_owned(),
                interval_secs: None,
                preferred_selected: String::new(),
                quota: None,
                virtual_lans: None,
            }),
            rules: None,
            groups: None,
            rule_providers,
            geoip: None,
            sub_rules: None,
            dns: None,
            sniffer: None,
        };
        current.routing.rule_providers = BTreeMap::from([
            ("a".to_owned(), make_provider("DOMAIN,old-a.example")),
            ("b".to_owned(), make_provider("DOMAIN,old-b.example")),
        ]);
        // Switching from Mihomo with no fetched providers clears stale Mihomo providers.
        apply_imported_report(&mut current, proj_report(vec![proj_ep.clone()], None));
        assert!(current.routing.rule_providers.is_empty());

        // Refreshing a projection merges non-empty updates to keep cached entries on partial fail.
        current.routing.rule_providers = BTreeMap::from([
            ("a".to_owned(), make_provider("DOMAIN,old-a.example")),
            ("b".to_owned(), make_provider("DOMAIN,old-b.example")),
        ]);
        apply_imported_report(
            &mut current,
            proj_report(
                vec![proj_ep],
                Some(BTreeMap::from([(
                    "a".to_owned(),
                    make_provider("DOMAIN,new-a.example"),
                )])),
            ),
        );
        assert_eq!(
            current.routing.rule_providers["a"].payload,
            vec!["DOMAIN,new-a.example".to_owned()]
        );
        assert_eq!(
            current.routing.rule_providers["b"].payload,
            vec!["DOMAIN,old-b.example".to_owned()]
        );

        // An empty authoritative projection replaces and clears cached providers.
        apply_imported_report(&mut current, proj_report(Vec::new(), Some(BTreeMap::new())));
        assert!(current.routing.rule_providers.is_empty());
    }

    #[test]
    fn profile_network_import_requires_opt_in() {
        use crate::config::{DnsEnhancedMode, SubscriptionConfig};
        let report = || crate::subscription::ImportReport {
            endpoints: Vec::new(),
            skipped: Vec::new(),
            mode: None,
            policy: None,
            rules: None,
            groups: None,
            rule_providers: None,
            geoip: None,
            sub_rules: None,
            dns: Some(crate::config::DnsConfig {
                enhanced_mode: DnsEnhancedMode::FakeIp,
                ..Default::default()
            }),
            sniffer: Some(crate::config::SnifferConfig {
                enable: true,
                ..Default::default()
            }),
        };
        let mut current = config();
        assert_eq!(current.dns.enhanced_mode, DnsEnhancedMode::RedirHost);
        let (_, skipped) = apply_imported_report(&mut current, report());
        assert_eq!(current.dns.enhanced_mode, DnsEnhancedMode::RedirHost);
        assert!(!current.sniffer.enable);
        assert!(
            skipped
                .iter()
                .any(|item| item.contains("import_profile_network")),
            "{skipped:?}"
        );

        current.subscription = Some(SubscriptionConfig {
            url: "https://example.test/sub".into(),
            updated_at: String::new(),
            interval_secs: None,
            import_profile_network: true,
        });
        let (_, skipped) = apply_imported_report(&mut current, report());
        assert_eq!(current.dns.enhanced_mode, DnsEnhancedMode::FakeIp);
        assert!(current.sniffer.enable);
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    #[test]
    fn a_stamp_round_trips_through_the_parser() {
        for seconds in [0, 1_767_225_600, 951_782_400, 4_102_444_800] {
            let stamp = rfc3339(seconds);
            assert_eq!(parse_rfc3339(&stamp), Some(seconds), "{stamp}");
        }
    }

    #[test]
    fn rejects_stamps_it_did_not_write() {
        for stamp in [
            "",
            "2026-12-15",
            "2026-12-15T03:04:05",
            "2026-12-15T03:04:05+00:00",
            "2026-12-15T03:04:05Z ",
            "2026-13-15T03:04:05Z",
            "2026-12-15T24:04:05Z",
            "x026-12-15T03:04:05Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_rfc3339(stamp), None, "{stamp}");
        }
    }

    #[test]
    fn a_stale_feed_is_due_at_once_and_a_fresh_one_waits() {
        let now = 1_767_225_600;
        let day = 86_400;
        // Last success one interval old, and well past it.
        assert_eq!(next_due(&rfc3339(now - 2 * day), day, now), now - day);
        // Last success a minute ago.
        assert_eq!(next_due(&rfc3339(now - 60), day, now), now - 60 + day);
        // A stamp ahead of the clock cannot be trusted to hold the schedule back.
        assert_eq!(next_due(&rfc3339(now + 3 * day), day, now), now);
        // An unreadable document is due at once for the same reason.
        assert_eq!(next_due("", day, now), now);
    }
}
