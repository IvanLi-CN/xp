//! Shared helpers for client tests.

use crate::policy_groups::{GroupType, ProxyGroup};

pub(crate) fn landing_group(name: &str, proxies: &[&str]) -> ProxyGroup {
    ProxyGroup {
        name: name.to_owned(),
        kind: GroupType::Select,
        proxies: proxies.iter().map(|proxy| (*proxy).to_owned()).collect(),
        url: None,
        interval: None,
        tolerance: None,
        timeout: None,
        default_selected: None,
        strategy: None,
        lazy: true,
        max_failed_times: None,
        hidden: false,
        disable_udp: false,
    }
}
