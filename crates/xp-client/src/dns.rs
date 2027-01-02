//! Local DNS responder (ADR 0062). Bounded cache, resolver roles, enhanced modes, and
//! IP-to-domain mapping.

use crate::config::{ClientConfig, DiagnosticsConfig, DnsConfig, DnsEnhancedMode, SnifferConfig};
use crate::dispatch::Dispatcher;
use crate::dns_codec::*;
pub(crate) use crate::dns_codec::{STREAM_LIMIT, UDP_LIMIT};
use crate::dns_plan::{DnsPlan, DnsServer, is_global_unicast};
use crate::dns_upstream::{build_fake_pool, query_servers};
use crate::domain_association::DomainAssociation;
use crate::fake_ip::FakeIpPool;
use crate::profile::ResourceProfile;
use crate::sniff::{SniffOutcome, Sniffer};
use arc_swap::ArcSwap;
use lru::LruCache;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use xp_transport::{InterfaceSocketProtector, SocketProtector};

pub(crate) const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const BOOTSTRAP_UDP_TIMEOUT: Duration = Duration::from_millis(1_500);
const BOOTSTRAP_TCP_TIMEOUT: Duration = Duration::from_millis(2_500);
const ALIDNS_BOOTSTRAP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)), 53);
const DNSPOD_BOOTSTRAP: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(119, 29, 29, 29)), 53);
/// Floor of a stored lifetime. It is 1 s rather than a comfort value: a record with TTL 0 is
/// not cached at all, and any larger floor would serve a failover or DDNS record past the
/// lifetime its authority asked for.
const MIN_TTL: u32 = 1;

/// Per-entry cap on cached addresses: a TCP answer can carry thousands of records, and an
/// unauthenticated LAN peer chooses which names fill the cache.
const MAX_CACHED_ADDRESSES: usize = 64;
/// Answer cache, enhanced-mode mapping, fake-ip pool, and upstream client.
pub struct Resolver {
    plan: ArcSwap<DnsPlan>,
    sniffer: ArcSwap<Sniffer>,
    cache: Mutex<LruCache<(String, u16), CacheEntry>>,
    domains: DomainAssociation,
    fake: Mutex<FakeIpPool>,
    inflight: Mutex<HashMap<(String, u16), Arc<Notify>>>,
    generation: AtomicU64,
    flow_decisions: AtomicBool,
}

struct CacheEntry {
    addresses: Vec<IpAddr>,
    expires: Instant,
}

/// Last applied DNS, GeoIP and sniffer inputs, shared by core and runtime activation.
pub(crate) struct NetworkConfig {
    pub(crate) dns: DnsConfig,
    pub(crate) geoip: BTreeMap<String, Vec<String>>,
    pub(crate) sniffer: SnifferConfig,
}

impl NetworkConfig {
    pub(crate) fn from_config(config: &ClientConfig) -> Self {
        Self {
            dns: config.dns.clone(),
            geoip: config.routing.geoip.clone(),
            sniffer: config.sniffer.clone(),
        }
    }
}

/// Retires one in-flight group on drop, so a cancelled or panicking leader cannot leave its
/// key wedged: every later query for that name would wait on a notifier nobody owns.
struct InflightGuard<'a> {
    inflight: &'a Mutex<HashMap<(String, u16), Arc<Notify>>>,
    key: &'a (String, u16),
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if let Some(notify) = self.inflight.lock().expect("inflight").remove(self.key) {
            notify.notify_waiters();
        }
    }
}

impl Resolver {
    #[cfg(test)]
    pub fn new(upstream: SocketAddr, cache_capacity: usize) -> Self {
        let dns = DnsConfig {
            nameserver: vec![upstream.to_string()],
            fallback: Vec::new(),
            cache_max_size: cache_capacity,
            ..DnsConfig::default()
        };
        Self::with_config(
            &dns,
            &BTreeMap::new(),
            &SnifferConfig::default(),
            &DiagnosticsConfig::default(),
            ResourceProfile::Soft,
        )
    }

    /// Builds the production resolver from the Mihomo-compatible DNS configuration.
    pub fn with_config(
        dns: &DnsConfig,
        geoip: &BTreeMap<String, Vec<String>>,
        sniffer: &SnifferConfig,
        diagnostics: &DiagnosticsConfig,
        profile: ResourceProfile,
    ) -> Self {
        Self::from_plan(
            Arc::new(DnsPlan::from_config(dns, geoip)),
            dns.cache_max_size,
            profile,
            sniffer,
            diagnostics.flow_decisions,
        )
    }

    fn from_plan(
        plan: Arc<DnsPlan>,
        cache_capacity: usize,
        profile: ResourceProfile,
        sniffer: &SnifferConfig,
        flow_decisions: bool,
    ) -> Self {
        let capacity = NonZeroUsize::new(cache_capacity.max(16)).expect("capacity is non-zero");
        let fake = build_fake_pool(&plan.fake_ip_range, profile);
        Self {
            plan: ArcSwap::from(plan),
            sniffer: ArcSwap::from_pointee(Sniffer::new(sniffer.clone(), profile)),
            cache: Mutex::new(LruCache::new(capacity)),
            domains: DomainAssociation::new(profile.domain_entries()),
            fake: Mutex::new(fake),
            inflight: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            flow_decisions: AtomicBool::new(flow_decisions),
        }
    }

    /// Replaces the DNS plan on config reload. Answer cache is cleared; IP mapping and the
    /// fake-ip pool survive unless the fake range itself changes.
    pub fn reload(
        &self,
        dns: &DnsConfig,
        geoip: &BTreeMap<String, Vec<String>>,
        profile: ResourceProfile,
    ) {
        let previous = self.plan.load_full();
        let range_changed = previous.fake_ip_range != dns.fake_ip_range;
        let next = Arc::new(DnsPlan::from_config(dns, geoip));
        let mode_changed = previous.mode != next.mode;
        self.plan.store(next);
        if range_changed {
            *self.fake.lock().expect("fake-ip pool") = build_fake_pool(&dns.fake_ip_range, profile);
        }
        if mode_changed
            && (previous.mode == DnsEnhancedMode::Normal
                || self.plan.load().mode == DnsEnhancedMode::Normal)
        {
            self.domains.clear();
        }
        let capacity = NonZeroUsize::new(dns.cache_max_size.max(16)).expect("capacity");
        {
            let mut cache = self.cache.lock().expect("cache");
            if cache.cap() != capacity {
                *cache = LruCache::new(capacity);
            } else {
                cache.clear();
            }
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Replaces the sniffer configuration atomically (hot reload).
    pub fn reload_sniffer(&self, sniffer: &SnifferConfig, profile: ResourceProfile) {
        self.sniffer
            .store(Arc::new(Sniffer::new(sniffer.clone(), profile)));
    }

    pub fn reload_diagnostics(&self, diagnostics: &DiagnosticsConfig) {
        self.flow_decisions
            .store(diagnostics.flow_decisions, Ordering::Relaxed);
    }

    /// Applies DNS, GeoIP, sniffer and diagnostics changes once for every activation path.
    /// Returns whether the DNS plan changed so callers can report the cleared state.
    pub(crate) fn apply_network_config(
        &self,
        active: &Mutex<Option<NetworkConfig>>,
        config: &ClientConfig,
        profile: ResourceProfile,
    ) -> bool {
        let next = NetworkConfig::from_config(config);
        let mut active = active.lock().expect("network");
        let dns_changed = active
            .as_ref()
            .is_none_or(|previous| previous.dns != next.dns || previous.geoip != next.geoip);
        let sniffer_changed = active
            .as_ref()
            .is_none_or(|previous| previous.sniffer != next.sniffer);
        if dns_changed {
            self.reload(&next.dns, &next.geoip, profile);
        }
        if sniffer_changed {
            self.reload_sniffer(&next.sniffer, profile);
        }
        self.reload_diagnostics(&config.diagnostics);
        if dns_changed || sniffer_changed {
            *active = Some(next);
        }
        dns_changed
    }

    pub fn flow_decisions_enabled(&self) -> bool {
        self.flow_decisions.load(Ordering::Relaxed)
    }

    pub fn should_sniff(&self, src: Option<IpAddr>, dst: Option<IpAddr>, port: u16) -> bool {
        self.sniffer.load().should_sniff(src, dst, port)
    }

    pub(crate) fn sniff_prefix(&self, port: u16, prefix: &[u8]) -> SniffOutcome {
        self.sniffer.load().sniff(port, prefix)
    }

    pub fn sniff_should_override(
        &self,
        host: Option<&str>,
        dest_is_ip: bool,
        sniffed: Option<(&str, &str)>,
    ) -> bool {
        self.sniffer
            .load()
            .should_override(host, dest_is_ip, sniffed)
    }

    pub fn sniff_buffer_bytes(&self) -> usize {
        self.sniffer.load().buffer_bytes()
    }

    pub fn sniff_skip_domain(&self, host: &str) -> bool {
        self.sniffer.load().skip_domain(host)
    }

    pub fn sniff_failure_skipped(&self, key: &str) -> bool {
        self.sniffer.load().failure_skipped(key)
    }

    pub fn record_sniff_failure(&self, key: &str) {
        self.sniffer.load().record_failure(key);
    }

    /// Drops every cached answer and mapping. Called when the tunnel is rebuilt.
    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.cache.lock().expect("cache").clear();
        self.domains.clear();
        self.fake.lock().expect("fake-ip pool").clear();
    }

    /// Drops cached DNS answers while keeping live IP-to-domain associations intact.
    pub fn clear_cache(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.cache.lock().expect("cache").clear();
    }

    #[cfg(test)]
    pub(crate) fn cache_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn domain_for(&self, address: IpAddr) -> Option<String> {
        if self.plan.load().mode == DnsEnhancedMode::Normal {
            return None;
        }
        self.domains.lookup(address)
    }

    /// True when `address` belongs to the configured fake-ip range in fake-ip mode.
    pub fn is_fake_ip(&self, address: IpAddr) -> bool {
        let plan = self.plan.load_full();
        if plan.mode != DnsEnhancedMode::FakeIp {
            return false;
        }
        match address {
            IpAddr::V4(v4) => self.fake.lock().expect("fake-ip pool").contains(v4),
            IpAddr::V6(_) => false,
        }
    }

    /// The domain owning a fake address, if the pool still maps it.
    pub fn fake_domain(&self, address: IpAddr) -> Option<String> {
        match address {
            IpAddr::V4(v4) => self.fake.lock().expect("fake-ip pool").lookup(v4),
            IpAddr::V6(_) => None,
        }
    }

    /// Resolves `name` using the real default resolver, ignoring fake-ip answers.
    pub async fn resolve_ip(&self, name: &str, dispatcher: &Arc<Dispatcher>) -> Option<IpAddr> {
        let folded = name.trim_end_matches('.').to_ascii_lowercase();
        if folded.is_empty() {
            return None;
        }
        let plan = self.plan.load_full();
        for qtype in [TYPE_A, TYPE_AAAA] {
            if let Some((addresses, _)) = self.lookup(&folded, qtype)
                && let Some(first) = addresses.first().copied()
            {
                return Some(first);
            }
        }
        for qtype in [TYPE_A, TYPE_AAAA] {
            let query = build_query(next_query_id(), &folded, qtype)?;
            let parsed = parse_query(&query)?;
            let response = self
                .resolve_upstream(&query, &parsed, dispatcher, Arc::clone(&plan))
                .await
                .ok();
            let Some(response) = response else {
                continue;
            };
            if !answers_the_question(&query, &parsed, &response) {
                continue;
            }
            if let Some((addresses, ttl)) = parse_answers(&response, qtype) {
                if plan.mode != DnsEnhancedMode::FakeIp {
                    self.store_plan(&plan, &folded, qtype, addresses.clone(), ttl);
                } else {
                    self.store_cache(&folded, qtype, addresses.clone(), ttl);
                }
                if let Some(first) = addresses.first().copied() {
                    return Some(first);
                }
            }
        }
        None
    }

    /// Resolves every address of a direct-dial hostname through `direct-nameserver`.
    pub async fn resolve_direct_hosts(
        &self,
        name: &str,
        dispatcher: &Arc<Dispatcher>,
    ) -> Vec<IpAddr> {
        let plan = self.plan.load_full();
        let mut servers = if plan.direct_follow_policy {
            plan.policy_for(name).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        if servers.is_empty() {
            servers = plan.direct_nameserver.clone();
        }
        let use_default = servers.is_empty();
        self.resolve_with_servers(name, &servers, dispatcher, plan, use_default)
            .await
    }

    async fn resolve_with_servers(
        &self,
        name: &str,
        servers: &[DnsServer],
        dispatcher: &Arc<Dispatcher>,
        plan: Arc<DnsPlan>,
        use_default: bool,
    ) -> Vec<IpAddr> {
        let folded = name.trim_end_matches('.').to_ascii_lowercase();
        if folded.is_empty() {
            return Vec::new();
        }
        for qtype in [TYPE_A, TYPE_AAAA] {
            let Some(query) = build_query(next_query_id(), &folded, qtype) else {
                continue;
            };
            let Some(parsed) = parse_query(&query) else {
                continue;
            };
            let mut response = if use_default {
                self.resolve_upstream(&query, &parsed, dispatcher, Arc::clone(&plan))
                    .await
            } else {
                query_servers(servers, &query, dispatcher, Arc::clone(&plan)).await
            };
            if response.is_err() && !use_default {
                response = self
                    .resolve_upstream(&query, &parsed, dispatcher, Arc::clone(&plan))
                    .await;
            }
            if let Ok(response) = response
                && answers_the_question(&query, &parsed, &response)
                && let Some((addresses, _)) = parse_answers(&response, qtype)
                && !addresses.is_empty()
            {
                return addresses;
            }
        }
        Vec::new()
    }

    /// Answers from the cache alone, without taking an upstream permit.
    pub fn cached(&self, query: &[u8], limit: usize) -> Option<Vec<u8>> {
        let parsed = parse_query(query)?;
        if parsed.qclass != CLASS_IN {
            return Some(build_error(query, &parsed, 4));
        }
        let plan = self.plan.load_full();
        if !plan.enabled {
            return None;
        }
        if parsed.qtype == TYPE_SVCB || parsed.qtype == TYPE_HTTPS {
            if plan.mode == DnsEnhancedMode::FakeIp {
                return Some(build_response(query, &parsed, &[], 60, limit));
            }
            return None;
        }
        if parsed.qtype != TYPE_A && parsed.qtype != TYPE_AAAA {
            return None;
        }
        if plan.mode == DnsEnhancedMode::FakeIp && parsed.qtype == TYPE_AAAA {
            return Some(build_response(query, &parsed, &[], 60, limit));
        }
        if plan.mode == DnsEnhancedMode::FakeIp && plan.should_use_fake(&parsed.name) {
            return None;
        }
        let (addresses, ttl) = self.lookup(&parsed.name, parsed.qtype)?;
        Some(build_response(query, &parsed, &addresses, ttl, limit))
    }

    /// Answers one datagram. Returns `None` only for messages that are not standard queries.
    pub async fn answer(
        &self,
        query: &[u8],
        dispatcher: &Arc<Dispatcher>,
        limit: usize,
    ) -> Option<Vec<u8>> {
        let parsed = parse_query(query)?;
        let limit = effective_limit(limit, &parsed);
        if parsed.qclass != CLASS_IN {
            return Some(build_error(query, &parsed, 4));
        }
        let plan = self.plan.load_full();
        if !plan.enabled {
            return Some(build_error(query, &parsed, 2));
        }
        if parsed.qtype == TYPE_SVCB || parsed.qtype == TYPE_HTTPS {
            if plan.mode == DnsEnhancedMode::FakeIp {
                return Some(build_response(query, &parsed, &[], 60, limit));
            }
            return Some(self.forward(query, &parsed, dispatcher, limit).await);
        }
        if parsed.qtype != TYPE_A && parsed.qtype != TYPE_AAAA {
            return Some(self.forward(query, &parsed, dispatcher, limit).await);
        }
        let fake_eligible =
            plan.mode == DnsEnhancedMode::FakeIp && plan.should_use_fake(&parsed.name);
        if plan.mode == DnsEnhancedMode::FakeIp {
            if parsed.qtype == TYPE_AAAA {
                return Some(build_response(query, &parsed, &[], 60, limit));
            }
            if fake_eligible
                && let Some(response) = self.allocate_fake_response(&plan, query, &parsed, limit)
            {
                return Some(response);
            }
        }
        let key = (parsed.name.clone(), parsed.qtype);
        loop {
            if !fake_eligible
                && let Some((addresses, ttl)) = self.lookup(&parsed.name, parsed.qtype)
            {
                return Some(build_response(query, &parsed, &addresses, ttl, limit));
            }
            let leader = {
                let mut inflight = self.inflight.lock().expect("inflight");
                match inflight.get(&key) {
                    Some(existing) => Some(existing.clone()),
                    None => {
                        inflight.insert(key.clone(), Arc::new(Notify::new()));
                        None
                    }
                }
            };
            let Some(notify) = leader else {
                let _leader = InflightGuard {
                    inflight: &self.inflight,
                    key: &key,
                };
                let response = self.fetch(query, &parsed, dispatcher, limit).await;
                return Some(response);
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            let still_pending = {
                let inflight = self.inflight.lock().expect("inflight");
                notified.as_mut().enable();
                inflight
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, &notify))
            };
            if !still_pending {
                continue;
            }
            if !fake_eligible
                && let Some((addresses, ttl)) = self.lookup(&parsed.name, parsed.qtype)
            {
                return Some(build_response(query, &parsed, &addresses, ttl, limit));
            }
            notified.await;
        }
    }

    fn lookup(&self, name: &str, qtype: u16) -> Option<(Vec<IpAddr>, u32)> {
        let now = Instant::now();
        let key = (name.to_owned(), qtype);
        let mut cache = self.cache.lock().expect("cache");
        let expired = match cache.get(&key) {
            Some(entry) if entry.expires > now => {
                let left = u32::try_from(entry.expires.duration_since(now).as_secs())
                    .unwrap_or(MAX_TTL)
                    .clamp(MIN_TTL, MAX_TTL);
                return Some((entry.addresses.clone(), left));
            }
            Some(_) => true,
            None => return None,
        };
        if expired {
            cache.pop(&key);
        }
        None
    }

    #[cfg(test)]
    fn store(&self, name: &str, qtype: u16, addresses: Vec<IpAddr>, ttl: u32) {
        let plan = self.plan.load_full();
        self.store_plan(&plan, name, qtype, addresses, ttl);
    }

    fn store_plan(&self, plan: &DnsPlan, name: &str, qtype: u16, addresses: Vec<IpAddr>, ttl: u32) {
        if plan.mode != DnsEnhancedMode::Normal
            && !(plan.mode == DnsEnhancedMode::FakeIp && plan.fake_ip_disable_mapping)
        {
            let mut mapped: Vec<IpAddr> = addresses
                .iter()
                .copied()
                .filter(|address| is_global_unicast(*address))
                .collect();
            mapped.truncate(MAX_CACHED_ADDRESSES);
            if !mapped.is_empty() {
                self.domains.record(name, &mapped);
            }
        }
        self.store_cache(name, qtype, addresses, ttl);
    }

    fn store_cache(&self, name: &str, qtype: u16, mut addresses: Vec<IpAddr>, ttl: u32) {
        addresses.truncate(MAX_CACHED_ADDRESSES);
        let cacheable = ttl != 0;
        let ttl = ttl.clamp(MIN_TTL, MAX_TTL);
        let expires = Instant::now() + Duration::from_secs(u64::from(ttl));
        if !cacheable {
            return;
        }
        let mut cache = self.cache.lock().expect("cache");
        if cache.len() >= cache.cap().get() {
            let now = Instant::now();
            let expired: Vec<_> = cache
                .iter()
                .filter(|(_, entry)| entry.expires <= now)
                .map(|(key, _)| key.clone())
                .collect();
            for key in expired {
                cache.pop(&key);
            }
        }
        cache.put((name.to_owned(), qtype), CacheEntry { addresses, expires });
    }

    fn allocate_fake_response(
        &self,
        plan: &DnsPlan,
        query: &[u8],
        parsed: &Query,
        limit: usize,
    ) -> Option<Vec<u8>> {
        let ip = self
            .fake
            .lock()
            .expect("fake-ip pool")
            .allocate(&parsed.name)?;
        let address = IpAddr::V4(ip);
        if !plan.fake_ip_disable_mapping {
            self.domains.record(&parsed.name, &[address]);
        }
        Some(build_response(
            query,
            parsed,
            &[address],
            plan.fake_ip_ttl,
            limit,
        ))
    }

    async fn fetch(
        &self,
        query: &[u8],
        parsed: &Query,
        dispatcher: &Arc<Dispatcher>,
        limit: usize,
    ) -> Vec<u8> {
        let generation = self.generation.load(Ordering::SeqCst);
        let plan = self.plan.load_full();
        if plan.mode == DnsEnhancedMode::FakeIp
            && parsed.qtype == TYPE_A
            && plan.should_use_fake(&parsed.name)
            && let Some(response) = self.allocate_fake_response(&plan, query, parsed, limit)
        {
            return response;
        }
        let upstream = self
            .resolve_upstream(query, parsed, dispatcher, Arc::clone(&plan))
            .await
            .ok();
        let Some(mut response) = upstream else {
            return build_error(query, parsed, 2);
        };
        if !answers_the_question(query, parsed, &response) {
            return build_error(query, parsed, 2);
        }
        if let Some((addresses, ttl)) = parse_answers(&response, parsed.qtype) {
            if self.generation.load(Ordering::SeqCst) == generation {
                self.store_plan(&plan, &parsed.name, parsed.qtype, addresses, ttl);
            }
            if response.len() <= limit {
                rewrite_answer_ttls(&mut response, ttl);
            }
        }
        if response.len() > limit {
            let rcode = response.get(3).map_or(0, |byte| byte & 0x0F);
            return match self.lookup(&parsed.name, parsed.qtype) {
                Some((addresses, ttl)) => build_response(query, parsed, &addresses, ttl, limit),
                None => build_truncated(query, parsed, rcode),
            };
        }
        response
    }

    async fn forward(
        &self,
        query: &[u8],
        parsed: &Query,
        dispatcher: &Arc<Dispatcher>,
        limit: usize,
    ) -> Vec<u8> {
        let plan = self.plan.load_full();
        let upstream = self
            .resolve_upstream(query, parsed, dispatcher, plan)
            .await
            .ok();
        match upstream {
            Some(response) if answers_the_question(query, parsed, &response) => {
                if response.len() <= limit {
                    response
                } else {
                    let rcode = response.get(3).map_or(0, |byte| byte & 0x0F);
                    build_truncated(query, parsed, rcode)
                }
            }
            _ => build_error(query, parsed, 2),
        }
    }

    async fn resolve_upstream(
        &self,
        query: &[u8],
        parsed: &Query,
        dispatcher: &Arc<Dispatcher>,
        plan: Arc<DnsPlan>,
    ) -> io::Result<Vec<u8>> {
        let policy = plan.policy_for(&parsed.name);
        let policy_hit = policy.is_some();
        let main = policy.unwrap_or(&plan.nameserver);
        if parsed.qtype != TYPE_A && parsed.qtype != TYPE_AAAA {
            return query_servers(main, query, dispatcher, Arc::clone(&plan)).await;
        }
        if policy_hit || plan.fallback.is_empty() {
            return query_servers(main, query, dispatcher, Arc::clone(&plan)).await;
        }
        if plan.domain_fallback(&parsed.name) {
            return query_servers(&plan.fallback, query, dispatcher, Arc::clone(&plan)).await;
        }
        let accepted = |response: &[u8]| {
            parse_answers(response, parsed.qtype)
                .map(|(addresses, _)| {
                    !addresses.is_empty() && !addresses.iter().any(|ip| plan.is_polluted(*ip))
                })
                .unwrap_or(false)
        };
        if plan.fallback_lazy_query {
            let main_result = query_servers(main, query, dispatcher, Arc::clone(&plan)).await;
            if let Ok(response) = &main_result
                && accepted(response)
            {
                return Ok(response.clone());
            }
            return query_servers(&plan.fallback, query, dispatcher, Arc::clone(&plan)).await;
        }
        let main_servers = main.clone();
        let mut main_task = {
            let query = query.to_vec();
            let dispatcher = Arc::clone(dispatcher);
            let plan = Arc::clone(&plan);
            tokio::spawn(
                async move { query_servers(&main_servers, &query, &dispatcher, plan).await },
            )
        };
        let mut fallback_task = {
            let query = query.to_vec();
            let dispatcher = Arc::clone(dispatcher);
            let plan = Arc::clone(&plan);
            let fallback = plan.fallback.clone();
            tokio::spawn(async move { query_servers(&fallback, &query, &dispatcher, plan).await })
        };
        let (main_result, fallback_result) = tokio::select! {
            result = &mut main_task => {
                let main_result = result.unwrap_or_else(|error| Err(io::Error::other(error)));
                if let Ok(response) = &main_result
                    && accepted(response)
                {
                    fallback_task.abort();
                    return Ok(response.clone());
                }
                let fallback_result = (&mut fallback_task)
                    .await
                    .unwrap_or_else(|error| Err(io::Error::other(error)));
                (main_result, fallback_result)
            }
            result = &mut fallback_task => {
                let fallback_result = result.unwrap_or_else(|error| Err(io::Error::other(error)));
                let main_result = (&mut main_task)
                    .await
                    .unwrap_or_else(|error| Err(io::Error::other(error)));
                (main_result, fallback_result)
            }
        };
        if let Ok(response) = &main_result
            && accepted(response)
        {
            return Ok(response.clone());
        }
        match fallback_result {
            Ok(response) => Ok(response),
            Err(error) => main_result.and(Err(error)),
        }
    }
}

/// Resolves `name` without the system resolver.
///
/// The router's own resolver points back at this client, so a bootstrapping lookup
/// through `getaddrinfo` would close a loop on itself. Queries go straight to
/// `upstream` in plaintext and leave through `bind_iface` when configured.
pub async fn resolve_host(
    name: &str,
    upstream: SocketAddr,
    bind_iface: Option<&str>,
) -> io::Result<Vec<IpAddr>> {
    let protector = match bind_iface {
        Some(iface) => Some(InterfaceSocketProtector::new(iface)?),
        None => None,
    };
    let protector = protector.as_ref().map(|item| item as &dyn SocketProtector);
    resolve_host_protected(name, upstream, protector).await
}

/// Resolves `name` over plaintext UDP protected by `protector` before sending.
pub async fn resolve_host_protected(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<Vec<IpAddr>> {
    // Ask both families at once, but return as soon as A yields an address so a stalled AAAA
    // lookup cannot add multi-second timeouts on IPv4-capable networks. Never let an early AAAA
    // skip a still-pending A lookup on IPv4-only hosts.
    let a_fut = probe(name, upstream, protector, TYPE_A);
    let aaaa_fut = probe(name, upstream, protector, TYPE_AAAA);
    tokio::pin!(a_fut, aaaa_fut);
    let mut aaaa_result: Option<io::Result<Vec<IpAddr>>> = None;
    let a_result = loop {
        tokio::select! {
            res = &mut a_fut => break res,
            res = &mut aaaa_fut, if aaaa_result.is_none() => {
                aaaa_result = Some(res);
            }
        }
    };
    if let Ok(addresses) = a_result
        && !addresses.is_empty()
    {
        return Ok(addresses);
    }
    let second = match aaaa_result {
        Some(res) => res,
        None => aaaa_fut.await,
    };
    match second {
        Ok(addresses) if !addresses.is_empty() => Ok(addresses),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} has no address"),
        )),
        Err(error) => Err(error),
    }
}

/// One family's plaintext probe, retrying over protected TCP and secondary public DNS.
async fn probe(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    match probe_once(name, upstream, protector, qtype).await {
        Ok(addrs) => Ok(addrs),
        Err(err)
            if upstream == ALIDNS_BOOTSTRAP
                && !matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::InvalidInput
                ) =>
        {
            probe_once(name, DNSPOD_BOOTSTRAP, protector, qtype).await
        }
        Err(err) => Err(err),
    }
}

async fn probe_once(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    let socket = bootstrap_socket(upstream, protector).await?;
    match query_plain(&socket, name, qtype).await? {
        PlainOutcome::Answers(addrs) => Ok(addrs),
        PlainOutcome::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} has no record"),
        )),
        PlainOutcome::RetryTcp => query_tcp_protected(name, upstream, protector, qtype).await,
    }
}

enum PlainOutcome {
    Answers(Vec<IpAddr>),
    NotFound,
    RetryTcp,
}

async fn query_tcp_protected(
    name: &str,
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
    qtype: u16,
) -> io::Result<Vec<IpAddr>> {
    let query = build_query(next_query_id(), name, qtype)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let parsed = parse_query(&query)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let socket = if upstream.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    if let Some(protector) = protector {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            protector.protect_fd(socket.as_raw_fd(), upstream.is_ipv6())?;
        }
        #[cfg(not(unix))]
        protector.protect_none()?;
    }
    tokio::time::timeout(BOOTSTRAP_TCP_TIMEOUT, async move {
        let mut stream = socket.connect(upstream).await?;
        let len = u16::try_from(query.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "query too long"))?;
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(&query).await?;
        let mut len_buf = [0u8; 2];
        stream.read_exact(&mut len_buf).await?;
        let size = usize::from(u16::from_be_bytes(len_buf));
        if size < 12 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short tcp dns"));
        }
        let mut response = vec![0u8; size];
        stream.read_exact(&mut response).await?;
        if !answers_the_question(&query, &parsed, &response) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "dns mismatch"));
        }
        match response[3] & 0x0f {
            3 => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{name} has no record"),
            )),
            0 => scan_answers(&response, qtype)
                .map(|(addresses, _)| addresses)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad dns answer")),
            rcode => Err(io::Error::other(format!("dns upstream rcode {rcode}"))),
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dns tcp upstream timed out"))?
}

pub(crate) async fn bootstrap_socket(
    upstream: SocketAddr,
    protector: Option<&dyn SocketProtector>,
) -> io::Result<tokio::net::UdpSocket> {
    let bind: SocketAddr = if upstream.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = std::net::UdpSocket::bind(bind)?;
    if let Some(protector) = protector {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            protector.protect_fd(socket.as_raw_fd(), upstream.is_ipv6())?;
        }
        #[cfg(not(unix))]
        protector.protect_none()?;
    }
    socket.set_nonblocking(true)?;
    socket.connect(upstream)?;
    tokio::net::UdpSocket::from_std(socket)
}

async fn query_plain(
    socket: &tokio::net::UdpSocket,
    name: &str,
    qtype: u16,
) -> io::Result<PlainOutcome> {
    let query = build_query(next_query_id(), name, qtype)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let parsed = parse_query(&query)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid name"))?;
    let mut buf = [0u8; 1500];
    for _ in 0..2 {
        socket.send(&query).await?;
        if let Ok(Ok(size)) =
            tokio::time::timeout(BOOTSTRAP_UDP_TIMEOUT, socket.recv(&mut buf)).await
        {
            let response = &buf[..size];
            if !answers_the_question(&query, &parsed, response) {
                continue;
            }
            if response[2] & 0x02 != 0 {
                return Ok(PlainOutcome::RetryTcp);
            }
            match response[3] & 0x0f {
                3 => return Ok(PlainOutcome::NotFound),
                0 => {
                    if let Some((addresses, _)) = scan_answers(response, qtype) {
                        return Ok(PlainOutcome::Answers(addresses));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(PlainOutcome::RetryTcp)
}

#[cfg(test)]
#[path = "dns_tests.rs"]
mod tests;
