//! Bounded, process-local registry of Peer Candidates observed on subscription pulls.
//!
//! Candidates grant no permissions or virtual IPs until approved by an admin into Raft state.

use std::{collections::BTreeMap, sync::Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_CANDIDATES_PER_USER: usize = 32;
pub const MAX_CANDIDATES_TOTAL: usize = 4096;
pub const CANDIDATE_RETENTION_DAYS: i64 = 30;
pub const MAX_PEER_NAME_CHARS: usize = 64;
pub const MAX_CLIENT_VERSION_CHARS: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalPeerCandidate {
    pub user_id: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_name: Option<String>,
    pub version: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub last_seen_unix: i64,
}

#[derive(Debug, Clone)]
struct Entry {
    peer_name: Option<String>,
    version: String,
    first_seen_unix: i64,
    last_seen_unix: i64,
}

#[derive(Debug, Default)]
struct Registry {
    users: BTreeMap<String, BTreeMap<String, Entry>>,
}

#[derive(Debug, Default)]
pub struct VlanCandidateRegistry {
    inner: Mutex<Registry>,
}

impl VlanCandidateRegistry {
    pub fn record(&self, user_id: &str, public_key: &str, peer_name: Option<&str>, version: &str) {
        self.record_at(
            user_id,
            public_key,
            peer_name,
            version,
            Utc::now().timestamp(),
        );
    }

    pub fn record_at(
        &self,
        user_id: &str,
        public_key: &str,
        peer_name: Option<&str>,
        version: &str,
        now_unix: i64,
    ) {
        let mut inner = self.inner.lock().expect("vlan candidate registry poisoned");
        inner.record(user_id, public_key, peer_name, version, now_unix);
    }

    pub fn list(&self, user_id: Option<&str>) -> Vec<LocalPeerCandidate> {
        self.list_at(user_id, Utc::now().timestamp())
    }

    pub fn list_at(&self, user_id: Option<&str>, now_unix: i64) -> Vec<LocalPeerCandidate> {
        let mut inner = self.inner.lock().expect("vlan candidate registry poisoned");
        inner.prune(now_unix);
        let mut out = Vec::new();
        match user_id {
            Some(uid) => {
                if let Some(entries) = inner.users.get(uid) {
                    for (public_key, entry) in entries {
                        out.push(to_candidate(uid, public_key, entry));
                    }
                }
            }
            None => {
                for (uid, entries) in &inner.users {
                    for (public_key, entry) in entries {
                        out.push(to_candidate(uid, public_key, entry));
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            b.last_seen_unix
                .cmp(&a.last_seen_unix)
                .then_with(|| a.user_id.cmp(&b.user_id))
                .then_with(|| a.public_key.cmp(&b.public_key))
        });
        out
    }
}

fn sanitize_peer_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_PEER_NAME_CHARS).collect())
}

fn sanitize_version(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    trimmed.chars().take(MAX_CLIENT_VERSION_CHARS).collect()
}

fn format_unix(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn to_candidate(user_id: &str, public_key: &str, entry: &Entry) -> LocalPeerCandidate {
    LocalPeerCandidate {
        user_id: user_id.to_string(),
        public_key: public_key.to_string(),
        peer_name: entry.peer_name.clone(),
        version: entry.version.clone(),
        first_seen_at: format_unix(entry.first_seen_unix),
        last_seen_at: format_unix(entry.last_seen_unix),
        last_seen_unix: entry.last_seen_unix,
    }
}

impl Registry {
    fn record(
        &mut self,
        user_id: &str,
        public_key: &str,
        peer_name: Option<&str>,
        version: &str,
        now_unix: i64,
    ) {
        let peer_name = sanitize_peer_name(peer_name);
        let version = sanitize_version(version);
        self.prune(now_unix);
        let entries = self.users.entry(user_id.to_string()).or_default();
        match entries.get_mut(public_key) {
            Some(entry) => {
                if peer_name.is_some() {
                    entry.peer_name = peer_name;
                }
                entry.version = version;
                entry.last_seen_unix = entry.last_seen_unix.max(now_unix);
            }
            None => {
                if entries.len() >= MAX_CANDIDATES_PER_USER
                    && let Some(oldest) = entries
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_seen_unix)
                        .map(|(k, _)| k.clone())
                {
                    entries.remove(&oldest);
                }
                entries.insert(
                    public_key.to_string(),
                    Entry {
                        peer_name,
                        version,
                        first_seen_unix: now_unix,
                        last_seen_unix: now_unix,
                    },
                );
            }
        }
        self.enforce_total();
    }

    fn prune(&mut self, now_unix: i64) {
        let cutoff = now_unix - CANDIDATE_RETENTION_DAYS * 86_400;
        self.users.retain(|_, entries| {
            entries.retain(|_, entry| entry.last_seen_unix >= cutoff);
            !entries.is_empty()
        });
    }

    fn enforce_total(&mut self) {
        while self.total() > MAX_CANDIDATES_TOTAL {
            let Some((uid, key)) = self.oldest() else {
                return;
            };
            if let Some(entries) = self.users.get_mut(&uid) {
                entries.remove(&key);
                if entries.is_empty() {
                    self.users.remove(&uid);
                }
            }
        }
    }

    fn total(&self) -> usize {
        self.users.values().map(BTreeMap::len).sum()
    }

    fn oldest(&self) -> Option<(String, String)> {
        self.users
            .iter()
            .flat_map(|(uid, entries)| {
                entries
                    .iter()
                    .map(move |(key, entry)| (entry.last_seen_unix, uid, key))
            })
            .min_by_key(|(ts, _, _)| *ts)
            .map(|(_, uid, key)| (uid.clone(), key.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_per_user_cap_and_ttl() {
        let reg = VlanCandidateRegistry::default();
        for idx in 0..=MAX_CANDIDATES_PER_USER {
            reg.record_at(
                "u1",
                &format!("k{idx:041}"),
                Some("mac"),
                "0.2.0",
                1_000 + idx as i64,
            );
        }
        let items = reg.list_at(Some("u1"), 1_000 + MAX_CANDIDATES_PER_USER as i64);
        assert_eq!(items.len(), MAX_CANDIDATES_PER_USER);
        let evicted = format!("k{:041}", 0);
        assert!(items.iter().all(|item| item.public_key != evicted));
        let expired = reg.list_at(Some("u1"), 1_000 + CANDIDATE_RETENTION_DAYS * 86_400 + 100);
        assert!(expired.is_empty());
    }
}
