use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::IpAddr,
};

use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Duration, Timelike as _, Utc};
use serde::{Deserialize, Serialize};

mod bitmap;
mod bitmap_b64;
mod cleanup;
mod geo;
mod warnings;
use bitmap::*;
use geo::*;
pub use warnings::{InboundIpUsageWarning, build_warnings};

pub const INBOUND_IP_USAGE_SCHEMA_VERSION: u32 = 1;
pub const MINUTES_WINDOW: usize = 7 * 24 * 60;
const BITMAP_BYTES: usize = MINUTES_WINDOW.div_ceil(8);
const TOP_TIMELINE_ROWS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboundIpUsageWindow {
    #[serde(rename = "24h")]
    Hours24,
    #[serde(rename = "7d")]
    Days7,
}

impl InboundIpUsageWindow {
    pub fn minutes(self) -> usize {
        match self {
            Self::Hours24 => 24 * 60,
            Self::Days7 => 7 * 24 * 60,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
        }
    }

    pub fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.unwrap_or("24h") {
            "24h" => Ok(Self::Hours24),
            "7d" => Ok(Self::Days7),
            _ => Err("invalid window, expected 24h or 7d"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PersistedInboundIpGeo {
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub operator: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedInboundIpRecord {
    #[serde(with = "bitmap_b64", default = "zero_bitmap")]
    pub bitmap: Vec<u8>,
    #[serde(default)]
    pub minutes: u32,
    #[serde(default)]
    pub first_seen_at: String,
    #[serde(default)]
    pub last_seen_at: String,
    #[serde(default)]
    pub geo: PersistedInboundIpGeo,
}

impl Default for PersistedInboundIpRecord {
    fn default() -> Self {
        Self {
            bitmap: zero_bitmap(),
            minutes: 0,
            first_seen_at: String::new(),
            last_seen_at: String::new(),
            geo: PersistedInboundIpGeo::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PersistedInboundIpMembership {
    pub user_id: String,
    pub node_id: String,
    pub endpoint_id: String,
    #[serde(default)]
    pub endpoint_tag: String,
    #[serde(default)]
    pub ips: BTreeMap<String, PersistedInboundIpRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedInboundIpUsage {
    pub schema_version: u32,
    pub generated_at: String,
    pub minutes_window: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_minute: Option<String>,
    #[serde(default)]
    pub online_stats_unavailable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "bitmap_b64")]
    pub sampled_minutes: Vec<u8>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "bitmap_b64::map"
    )]
    pub sampled_minutes_by_node: BTreeMap<String, Vec<u8>>,
    #[serde(default)]
    pub memberships: BTreeMap<String, PersistedInboundIpMembership>,
}

impl Default for PersistedInboundIpUsage {
    fn default() -> Self {
        Self {
            schema_version: INBOUND_IP_USAGE_SCHEMA_VERSION,
            generated_at: String::new(),
            minutes_window: MINUTES_WINDOW,
            latest_minute: None,
            online_stats_unavailable: false,
            sampled_minutes: Vec::new(),
            sampled_minutes_by_node: BTreeMap::new(),
            memberships: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundIpMinuteSample {
    pub membership_key: String,
    pub user_id: String,
    pub node_id: String,
    pub endpoint_id: String,
    pub endpoint_tag: String,
    pub ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundIpUsageSeriesPoint {
    pub minute: String,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundIpUsageTimelineSegment {
    pub start_minute: String,
    pub end_minute: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundIpUsageTimelineLane {
    pub lane_key: String,
    pub endpoint_id: String,
    pub endpoint_tag: String,
    pub ip: String,
    pub minutes: u32,
    pub segments: Vec<InboundIpUsageTimelineSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundIpUsageListItem {
    pub ip: String,
    pub minutes: u32,
    pub endpoint_tags: Vec<String>,
    pub region: String,
    pub operator: String,
    pub last_seen_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundIpUsageWindowView {
    pub window_start: String,
    pub window_end: String,
    pub warnings: Vec<InboundIpUsageWarning>,
    pub unique_ip_series: Vec<InboundIpUsageSeriesPoint>,
    pub timeline: Vec<InboundIpUsageTimelineLane>,
    pub ips: Vec<InboundIpUsageListItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundIpUsageMembershipView {
    pub membership_key: String,
    pub endpoint_id: String,
    pub endpoint_tag: String,
}

pub trait GeoLookup: Send + Sync {
    fn lookup(&self, ip: &str) -> PersistedInboundIpGeo;
}

pub fn scrub_geo_fields(items: &mut [InboundIpUsageListItem]) {
    for item in items {
        item.region.clear();
        item.operator.clear();
    }
}

impl PersistedInboundIpUsage {
    pub fn latest_minute_dt(&self) -> Option<DateTime<Utc>> {
        self.latest_minute.as_deref().and_then(parse_minute)
    }
    pub fn repository_samples_for_node(&self, node_id: &str) -> Vec<InboundIpUsageSeriesPoint> {
        let Some(latest) = self.latest_minute_dt() else {
            return Vec::new();
        };
        let memberships = self
            .memberships
            .values()
            .filter(|membership| membership.node_id == node_id)
            .collect::<Vec<_>>();
        let node_ids = self
            .memberships
            .values()
            .map(|membership| membership.node_id.as_str())
            .collect::<BTreeSet<_>>();
        let sampled = self
            .sampled_minutes_by_node
            .get(node_id)
            .filter(|bitmap| bitmap.len() == BITMAP_BYTES)
            .cloned()
            .unwrap_or_else(|| {
                let single_node_global = self.sampled_minutes_by_node.is_empty()
                    && node_ids.len() <= 1
                    && (node_ids.is_empty() || node_ids.contains(node_id))
                    && self.sampled_minutes.len() == BITMAP_BYTES;
                if single_node_global {
                    self.sampled_minutes.clone()
                } else {
                    self.membership_sampled_bitmap(node_id)
                }
            });
        let memberships = memberships
            .into_iter()
            .flat_map(|membership| membership.ips.values())
            .collect::<Vec<_>>();
        (0..MINUTES_WINDOW)
            .filter(|index| get_bit(&sampled, *index))
            .map(|index| {
                let count = memberships
                    .iter()
                    .filter(|record| get_bit(&record.bitmap, index))
                    .count() as u32;
                InboundIpUsageSeriesPoint {
                    minute: rfc3339_minute(
                        latest - Duration::minutes((MINUTES_WINDOW - 1 - index) as i64),
                    ),
                    count,
                }
            })
            .collect()
    }

    fn membership_sampled_bitmap(&self, node_id: &str) -> Vec<u8> {
        let mut sampled = zero_bitmap();
        for membership in self
            .memberships
            .values()
            .filter(|membership| membership.node_id == node_id)
        {
            for record in membership.ips.values() {
                for index in 0..MINUTES_WINDOW {
                    if get_bit(&record.bitmap, index) {
                        set_bit(&mut sampled, index, true);
                    }
                }
            }
        }
        sampled
    }

    fn seed_sampled_bitmap_for_node(
        &self,
        node_id: &str,
        existing_node_ids: &BTreeSet<&str>,
        legacy_global_allowed: bool,
    ) -> Vec<u8> {
        let global_seed = legacy_global_allowed
            && (existing_node_ids.is_empty()
                || (existing_node_ids.len() == 1 && existing_node_ids.contains(node_id)))
            && self.sampled_minutes.len() == BITMAP_BYTES;
        if global_seed {
            self.sampled_minutes.clone()
        } else {
            self.membership_sampled_bitmap(node_id)
        }
    }
    fn collect_known_geo_by_ip_surviving_shift(
        &self,
        shift: usize,
    ) -> HashMap<String, PersistedInboundIpGeo> {
        let mut out = HashMap::new();
        for membership in self.memberships.values() {
            for (ip, record) in &membership.ips {
                if geo_is_default(&record.geo) {
                    continue;
                }
                if !bitmap_has_any_bit_after_shift(&record.bitmap, shift) {
                    continue;
                }
                out.entry(ip.clone()).or_insert_with(|| record.geo.clone());
            }
        }
        out
    }

    fn collect_known_geo_by_ip(&self) -> HashMap<String, PersistedInboundIpGeo> {
        self.collect_known_geo_by_ip_surviving_shift(0)
    }

    pub fn normalize(&mut self, allowed_membership_keys: &BTreeSet<String>) -> bool {
        let mut changed = false;
        let global_missing = self.sampled_minutes.is_empty();
        let pre_prune_node_count = self
            .memberships
            .values()
            .map(|membership| membership.node_id.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        if self.schema_version != INBOUND_IP_USAGE_SCHEMA_VERSION {
            self.schema_version = INBOUND_IP_USAGE_SCHEMA_VERSION;
            changed = true;
        }
        if self.minutes_window != MINUTES_WINDOW {
            self.minutes_window = MINUTES_WINDOW;
            changed = true;
        }
        if self.sampled_minutes.len() != BITMAP_BYTES {
            if !global_missing {
                let _ = normalize_bitmap(&mut self.sampled_minutes);
            }
            changed = true;
        }
        for bitmap in self.sampled_minutes_by_node.values_mut() {
            if normalize_bitmap(bitmap) {
                changed = true;
            }
        }

        let before_len = self.memberships.len();
        self.memberships
            .retain(|membership_key, _| allowed_membership_keys.contains(membership_key));
        let memberships_pruned = self.memberships.len() != before_len;
        if memberships_pruned {
            changed = true;
        }
        if memberships_pruned {
            let surviving_nodes = self
                .memberships
                .values()
                .map(|membership| membership.node_id.clone())
                .collect::<BTreeSet<_>>();
            let before_bitmaps = self.sampled_minutes_by_node.len();
            self.sampled_minutes_by_node
                .retain(|node_id, _| surviving_nodes.contains(node_id));
            if self.sampled_minutes_by_node.len() != before_bitmaps {
                changed = true;
            }
        }

        let mut empty_memberships = Vec::new();
        for (membership_key, membership) in &mut self.memberships {
            let before_ips = membership.ips.len();
            let mut empty_ips = Vec::new();
            for (ip, record) in &mut membership.ips {
                if normalize_bitmap(&mut record.bitmap) {
                    changed = true;
                }
                let minutes = count_bitmap_bits(&record.bitmap) as u32;
                if record.minutes != minutes {
                    record.minutes = minutes;
                    changed = true;
                }
                if record.minutes == 0 {
                    empty_ips.push(ip.clone());
                }
            }
            for ip in empty_ips {
                membership.ips.remove(&ip);
            }
            if membership.ips.len() != before_ips {
                changed = true;
            }
            if membership.ips.is_empty() {
                empty_memberships.push(membership_key.clone());
            }
        }
        for membership_key in empty_memberships {
            self.memberships.remove(&membership_key);
        }
        if global_missing || self.sampled_minutes.len() != BITMAP_BYTES {
            let mut sampled = zero_bitmap();
            for record in self
                .memberships
                .values()
                .flat_map(|membership| membership.ips.values())
            {
                for index in 0..MINUTES_WINDOW {
                    if get_bit(&record.bitmap, index) {
                        set_bit(&mut sampled, index, true);
                    }
                }
            }
            self.sampled_minutes = sampled;
            changed = true;
        }
        if memberships_pruned && !global_missing && self.sampled_minutes.len() == BITMAP_BYTES {
            let surviving_nodes = self
                .memberships
                .values()
                .map(|membership| membership.node_id.as_str())
                .collect::<BTreeSet<_>>();
            let mut sampled = zero_bitmap();
            for record in self
                .memberships
                .values()
                .flat_map(|membership| membership.ips.values())
            {
                for index in 0..MINUTES_WINDOW {
                    if get_bit(&record.bitmap, index) {
                        set_bit(&mut sampled, index, true);
                    }
                }
            }
            for (node_id, bitmap) in &self.sampled_minutes_by_node {
                if surviving_nodes.contains(node_id.as_str()) && bitmap.len() == BITMAP_BYTES {
                    for index in 0..MINUTES_WINDOW {
                        if get_bit(bitmap, index) {
                            set_bit(&mut sampled, index, true);
                        }
                    }
                }
            }
            if sampled != self.sampled_minutes {
                self.sampled_minutes = sampled;
                changed = true;
            }
        }
        if self.sampled_minutes_by_node.is_empty() && !self.memberships.is_empty() {
            let existing_node_ids = self
                .memberships
                .values()
                .map(|membership| membership.node_id.as_str())
                .collect::<BTreeSet<_>>();
            let legacy_global_allowed = global_missing || pre_prune_node_count <= 1;
            let seeded = existing_node_ids
                .iter()
                .map(|node_id| {
                    (
                        (*node_id).to_string(),
                        self.seed_sampled_bitmap_for_node(
                            node_id,
                            &existing_node_ids,
                            legacy_global_allowed,
                        ),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            if !seeded.is_empty() {
                self.sampled_minutes_by_node = seeded;
                changed = true;
            }
        }
        changed
    }

    pub fn clear_membership(&mut self, membership_key: &str) -> bool {
        self.memberships.remove(membership_key).is_some()
    }

    pub fn collect_lookup_candidates(
        &self,
        minute: DateTime<Utc>,
        samples: &[InboundIpMinuteSample],
    ) -> Vec<String> {
        let minute = floor_minute(minute);
        let shift = self
            .latest_minute_dt()
            .map(|previous| minute.signed_duration_since(previous).num_minutes())
            .unwrap_or(0);
        let shift = usize::try_from(shift.max(0)).unwrap_or(0);
        let known_geo_by_ip = self.collect_known_geo_by_ip_surviving_shift(shift);
        let mut out = BTreeSet::new();
        for sample in samples {
            let existing = self.memberships.get(&sample.membership_key);
            for ip in sample.ips.iter().filter_map(|ip| normalize_ip_string(ip)) {
                if !is_global_geo_ip(&ip) {
                    continue;
                }
                if known_geo_by_ip.contains_key(&ip) {
                    continue;
                }
                let needs_lookup = existing
                    .and_then(|membership| membership.ips.get(&ip))
                    .is_none_or(|record| {
                        geo_is_default(&record.geo)
                            || !bitmap_has_any_bit_after_shift(&record.bitmap, shift)
                    });
                if needs_lookup {
                    out.insert(ip);
                }
            }
        }
        out.into_iter().collect()
    }

    pub fn collect_missing_geo_for_ips(&self, ips: &[String]) -> Vec<String> {
        if ips.is_empty() {
            return Vec::new();
        }
        let candidates = ips
            .iter()
            .filter_map(|ip| normalize_ip_string(ip))
            .collect::<BTreeSet<_>>();
        if candidates.is_empty() {
            return Vec::new();
        }

        let mut out = BTreeSet::new();
        for membership in self.memberships.values() {
            for (ip, record) in &membership.ips {
                if !candidates.contains(ip) {
                    continue;
                }
                if geo_is_default(&record.geo) {
                    out.insert(ip.clone());
                }
            }
        }
        out.into_iter().collect()
    }

    pub fn backfill_geo_for_ips(&mut self, ips: &[String], geo_resolver: &dyn GeoLookup) -> bool {
        if ips.is_empty() {
            return false;
        }
        let candidates = ips
            .iter()
            .filter_map(|ip| normalize_ip_string(ip))
            .collect::<BTreeSet<_>>();
        if candidates.is_empty() {
            return false;
        }

        let mut changed = false;
        for membership in self.memberships.values_mut() {
            for (ip, record) in membership.ips.iter_mut() {
                if !candidates.contains(ip) {
                    continue;
                }
                if !geo_is_default(&record.geo) {
                    continue;
                }
                let geo = geo_resolver.lookup(ip);
                if geo_is_default(&geo) {
                    continue;
                }
                record.geo = geo;
                changed = true;
            }
        }
        changed
    }

    pub fn record_minute_samples(
        &mut self,
        minute: DateTime<Utc>,
        online_stats_unavailable: bool,
        samples: &[InboundIpMinuteSample],
        geo_resolver: &dyn GeoLookup,
        allow_geo_reuse: bool,
    ) -> bool {
        let minute = floor_minute(minute);
        let minute_str = rfc3339_minute(minute);
        let mut changed = false;

        if self.schema_version != INBOUND_IP_USAGE_SCHEMA_VERSION {
            self.schema_version = INBOUND_IP_USAGE_SCHEMA_VERSION;
            changed = true;
        }
        if self.minutes_window != MINUTES_WINDOW {
            self.minutes_window = MINUTES_WINDOW;
            changed = true;
        }
        if self.online_stats_unavailable != online_stats_unavailable {
            self.online_stats_unavailable = online_stats_unavailable;
            changed = true;
        }

        // Unreadable minutes are not sampled minutes; the next success shifts the gap.
        if online_stats_unavailable {
            return changed;
        }

        changed |= self.advance_to_minute(minute);
        changed |= normalize_bitmap(&mut self.sampled_minutes);
        if !get_bit(&self.sampled_minutes, MINUTES_WINDOW - 1) {
            set_bit(&mut self.sampled_minutes, MINUTES_WINDOW - 1, true);
            changed = true;
        }
        let existing_node_ids = self
            .memberships
            .values()
            .map(|membership| membership.node_id.as_str())
            .collect::<BTreeSet<_>>();
        let mut sampled_nodes = samples
            .iter()
            .map(|sample| sample.node_id.clone())
            .collect::<BTreeSet<_>>();
        if sampled_nodes.is_empty() {
            let mut known_nodes = existing_node_ids
                .iter()
                .map(|node_id| (*node_id).to_string())
                .collect::<BTreeSet<_>>();
            known_nodes.extend(self.sampled_minutes_by_node.keys().cloned());
            if known_nodes.len() <= 1 {
                sampled_nodes.extend(known_nodes);
            }
        }
        let legacy_global_allowed = self.sampled_minutes_by_node.is_empty();
        for node_id in sampled_nodes {
            if let Some(bitmap) = self.sampled_minutes_by_node.get_mut(&node_id) {
                changed |= normalize_bitmap(bitmap);
                if !get_bit(bitmap, MINUTES_WINDOW - 1) {
                    set_bit(bitmap, MINUTES_WINDOW - 1, true);
                    changed = true;
                }
            } else {
                let mut bitmap = self.seed_sampled_bitmap_for_node(
                    &node_id,
                    &existing_node_ids,
                    legacy_global_allowed,
                );
                normalize_bitmap(&mut bitmap);
                set_bit(&mut bitmap, MINUTES_WINDOW - 1, true);
                self.sampled_minutes_by_node.insert(node_id, bitmap);
                changed = true;
            }
        }

        let mut known_geo_by_ip = if allow_geo_reuse {
            self.collect_known_geo_by_ip()
        } else {
            HashMap::new()
        };

        for sample in samples {
            let unique_ips = sample
                .ips
                .iter()
                .filter_map(|ip| normalize_ip_string(ip))
                .collect::<BTreeSet<_>>();
            if unique_ips.is_empty() {
                continue;
            }

            let membership = self
                .memberships
                .entry(sample.membership_key.clone())
                .or_insert_with(|| PersistedInboundIpMembership {
                    user_id: sample.user_id.clone(),
                    node_id: sample.node_id.clone(),
                    endpoint_id: sample.endpoint_id.clone(),
                    endpoint_tag: sample.endpoint_tag.clone(),
                    ips: BTreeMap::new(),
                });
            if membership.user_id != sample.user_id {
                membership.user_id = sample.user_id.clone();
                changed = true;
            }
            if membership.node_id != sample.node_id {
                membership.node_id = sample.node_id.clone();
                changed = true;
            }
            if membership.endpoint_id != sample.endpoint_id {
                membership.endpoint_id = sample.endpoint_id.clone();
                changed = true;
            }
            if membership.endpoint_tag != sample.endpoint_tag {
                membership.endpoint_tag = sample.endpoint_tag.clone();
                changed = true;
            }

            for ip in unique_ips {
                let record = membership.ips.entry(ip.clone()).or_default();
                if normalize_bitmap(&mut record.bitmap) {
                    changed = true;
                }
                let was_empty = record.minutes == 0;
                let already_present = get_bit(&record.bitmap, MINUTES_WINDOW - 1);
                if !already_present {
                    set_bit(&mut record.bitmap, MINUTES_WINDOW - 1, true);
                    record.minutes = record.minutes.saturating_add(1);
                    changed = true;
                }
                if was_empty || record.first_seen_at.is_empty() {
                    record.first_seen_at = minute_str.clone();
                    changed = true;
                }
                if record.last_seen_at != minute_str {
                    record.last_seen_at = minute_str.clone();
                    changed = true;
                }
                if geo_is_default(&record.geo) {
                    if allow_geo_reuse && let Some(existing) = known_geo_by_ip.get(&ip) {
                        record.geo = existing.clone();
                        changed = true;
                        continue;
                    }
                    let geo = geo_resolver.lookup(&ip);
                    if geo != record.geo {
                        record.geo = geo;
                        changed = true;
                        if !geo_is_default(&record.geo) {
                            known_geo_by_ip.insert(ip.clone(), record.geo.clone());
                        }
                    }
                }
            }
        }

        if self.generated_at != minute_str {
            self.generated_at = minute_str;
            changed = true;
        }
        changed
    }

    fn advance_to_minute(&mut self, minute: DateTime<Utc>) -> bool {
        let Some(previous) = self.latest_minute_dt() else {
            self.latest_minute = Some(rfc3339_minute(minute));
            self.sampled_minutes = zero_bitmap();
            self.sampled_minutes_by_node.clear();
            return true;
        };
        let shift = minute.signed_duration_since(previous).num_minutes();
        if shift <= 0 {
            return false;
        }

        let shift = shift as usize;
        if shift >= MINUTES_WINDOW {
            self.memberships.clear();
            self.sampled_minutes.fill(0);
            self.sampled_minutes_by_node.clear();
        } else {
            let mut empty_memberships = Vec::new();
            for (membership_key, membership) in &mut self.memberships {
                let mut empty_ips = Vec::new();
                for (ip, record) in &mut membership.ips {
                    shift_bitmap(&mut record.bitmap, shift);
                    record.minutes = count_bitmap_bits(&record.bitmap) as u32;
                    if record.minutes == 0 {
                        empty_ips.push(ip.clone());
                    }
                }
                for ip in empty_ips {
                    membership.ips.remove(&ip);
                }
                if membership.ips.is_empty() {
                    empty_memberships.push(membership_key.clone());
                }
            }
            for membership_key in empty_memberships {
                self.memberships.remove(&membership_key);
            }
            shift_bitmap(&mut self.sampled_minutes, shift);
            for bitmap in self.sampled_minutes_by_node.values_mut() {
                normalize_bitmap(bitmap);
                shift_bitmap(bitmap, shift);
            }
        }

        self.latest_minute = Some(rfc3339_minute(minute));
        true
    }
}

pub fn build_window_view(
    usage: &PersistedInboundIpUsage,
    now: DateTime<Utc>,
    window: InboundIpUsageWindow,
    memberships: &[InboundIpUsageMembershipView],
    warnings: Vec<InboundIpUsageWarning>,
) -> InboundIpUsageWindowView {
    let window_minutes = window.minutes();
    let latest = usage
        .latest_minute_dt()
        .unwrap_or_else(|| floor_minute(now));
    let requested_start_index = MINUTES_WINDOW - window_minutes;
    let window_start_dt = latest - Duration::minutes((window_minutes - 1) as i64);

    let mut by_ip = BTreeMap::<String, AggregatedIp>::new();
    let mut lanes = BTreeMap::<String, AggregatedLane>::new();

    for membership in memberships {
        let Some(persisted) = usage.memberships.get(&membership.membership_key) else {
            continue;
        };

        for (ip, record) in &persisted.ips {
            if record.minutes == 0 {
                continue;
            }
            let flags = extract_window_flags(&record.bitmap, requested_start_index, window_minutes);
            let requested_minutes = flags.iter().filter(|present| **present).count() as u32;
            if requested_minutes == 0 {
                continue;
            }

            let ip_entry = by_ip.entry(ip.clone()).or_insert_with(|| AggregatedIp {
                flags: vec![false; window_minutes],
                endpoint_tags: BTreeSet::new(),
                last_seen_at: record.last_seen_at.clone(),
                geo: record.geo.clone(),
            });
            union_flags(&mut ip_entry.flags, &flags);
            ip_entry
                .endpoint_tags
                .insert(membership.endpoint_tag.clone());
            if record.last_seen_at > ip_entry.last_seen_at {
                ip_entry.last_seen_at = record.last_seen_at.clone();
            }
            if geo_is_default(&ip_entry.geo) && !geo_is_default(&record.geo) {
                ip_entry.geo = record.geo.clone();
            }

            let lane_key = format!("{}|{}", membership.endpoint_tag, ip);
            let lane = lanes
                .entry(lane_key.clone())
                .or_insert_with(|| AggregatedLane {
                    lane_key,
                    endpoint_id: membership.endpoint_id.clone(),
                    endpoint_tag: membership.endpoint_tag.clone(),
                    ip: ip.clone(),
                    flags: vec![false; window_minutes],
                });
            union_flags(&mut lane.flags, &flags);
        }
    }

    let unique_ip_series = (0..window_minutes)
        .map(|index| InboundIpUsageSeriesPoint {
            minute: rfc3339_minute(window_start_dt + Duration::minutes(index as i64)),
            count: by_ip.values().filter(|entry| entry.flags[index]).count() as u32,
        })
        .collect::<Vec<_>>();

    let mut timeline = lanes
        .into_values()
        .map(|lane| InboundIpUsageTimelineLane {
            lane_key: lane.lane_key,
            endpoint_id: lane.endpoint_id,
            endpoint_tag: lane.endpoint_tag,
            ip: lane.ip,
            minutes: lane.flags.iter().filter(|present| **present).count() as u32,
            segments: build_segments(&lane.flags, window_start_dt),
        })
        .filter(|lane| lane.minutes > 0)
        .collect::<Vec<_>>();
    timeline.sort_by(|a, b| {
        b.minutes
            .cmp(&a.minutes)
            .then_with(|| a.endpoint_tag.cmp(&b.endpoint_tag))
            .then_with(|| a.ip.cmp(&b.ip))
    });
    timeline.truncate(TOP_TIMELINE_ROWS);

    let mut ips = by_ip
        .into_iter()
        .map(|(ip, entry)| InboundIpUsageListItem {
            ip,
            minutes: entry.flags.iter().filter(|present| **present).count() as u32,
            endpoint_tags: entry.endpoint_tags.into_iter().collect(),
            region: format_region(&entry.geo),
            operator: entry.geo.operator,
            last_seen_at: entry.last_seen_at,
        })
        .filter(|item| item.minutes > 0)
        .collect::<Vec<_>>();
    ips.sort_by(|a, b| b.minutes.cmp(&a.minutes).then_with(|| a.ip.cmp(&b.ip)));

    InboundIpUsageWindowView {
        window_start: rfc3339_minute(window_start_dt),
        window_end: rfc3339_minute(latest),
        warnings,
        unique_ip_series,
        timeline,
        ips,
    }
}

pub fn floor_minute(now: DateTime<Utc>) -> DateTime<Utc> {
    now.with_second(0)
        .and_then(|dt| dt.with_nanosecond(0))
        .unwrap_or(now)
}

fn rfc3339_minute(now: DateTime<Utc>) -> String {
    floor_minute(now).to_rfc3339()
}

fn parse_minute(raw: &str) -> Option<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| floor_minute(dt.with_timezone(&Utc)))
}

pub(crate) fn normalize_ip_string(raw: &str) -> Option<String> {
    raw.trim().parse::<IpAddr>().ok().map(|ip| ip.to_string())
}
fn build_segments(
    flags: &[bool],
    window_start_dt: DateTime<Utc>,
) -> Vec<InboundIpUsageTimelineSegment> {
    let mut segments = Vec::new();
    let mut start_index: Option<usize> = None;

    for (index, present) in flags.iter().copied().enumerate() {
        match (start_index, present) {
            (None, true) => start_index = Some(index),
            (Some(start), false) => {
                let end = index.saturating_sub(1);
                segments.push(InboundIpUsageTimelineSegment {
                    start_minute: rfc3339_minute(window_start_dt + Duration::minutes(start as i64)),
                    end_minute: rfc3339_minute(window_start_dt + Duration::minutes(end as i64)),
                });
                start_index = None;
            }
            _ => {}
        }
    }

    if let Some(start) = start_index {
        let end = flags.len().saturating_sub(1);
        segments.push(InboundIpUsageTimelineSegment {
            start_minute: rfc3339_minute(window_start_dt + Duration::minutes(start as i64)),
            end_minute: rfc3339_minute(window_start_dt + Duration::minutes(end as i64)),
        });
    }

    segments
}

#[derive(Debug, Clone)]
struct AggregatedIp {
    flags: Vec<bool>,
    endpoint_tags: BTreeSet<String>,
    last_seen_at: String,
    geo: PersistedInboundIpGeo,
}

#[derive(Debug, Clone)]
struct AggregatedLane {
    lane_key: String,
    endpoint_id: String,
    endpoint_tag: String,
    ip: String,
    flags: Vec<bool>,
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_sampled;
