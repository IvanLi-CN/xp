use super::*;

fn uplink(iface: &str, idx: u32, gw: &str) -> (String, u32, Option<IpAddr>) {
    (iface.to_owned(), idx, Some(gw.parse().expect("ip")))
}

#[test]
fn tun_preserves_wake_reset_across_missing_uplink_ticks() {
    let mut state = UplinkWatchState::default();
    let gw: IpAddr = "192.168.1.1".parse().unwrap();
    state.on_wake();
    assert!(!state.decide_tun(("en0", 11, Some(gw)), None));
    assert!(state.pending_wake_reset);
    assert!(state.decide_tun(("en0", 11, Some(gw)), Some(("en0", 11, Some(gw)))));
    state.record_notify_outcome(true);
    assert!(!state.pending_wake_reset);
    assert!(!state.decide_tun(("en0", 11, Some(gw)), Some(("en0", 11, Some(gw)))));
}

#[test]
fn system_proxy_tracks_baseline_wake_change_and_disconnect() {
    let mut state = UplinkWatchState::default();
    let home = uplink("en0", 11, "192.168.1.1");
    let office = uplink("en0", 11, "10.0.0.1");
    assert!(!state.decide_system_proxy(Some(home.clone())));
    assert!(!state.decide_system_proxy(Some(home.clone())));
    assert!(state.decide_system_proxy(Some(office.clone())));
    state.record_notify_outcome(true);
    state.on_wake();
    assert!(!state.decide_system_proxy(None));
    assert!(state.decide_system_proxy(Some(office.clone())));
    state.record_notify_outcome(true);
    state.on_disconnected();
    assert!(state.last_sysproxy_uplink.is_none());
    assert!(!state.pending_wake_reset);
    assert!(!state.decide_system_proxy(Some(office)));
}

#[test]
fn notify_failure_retries_until_budget_exhausted() {
    let mut state = UplinkWatchState::default();
    state.on_wake();
    for _ in 0..(WAKE_RETRY_MAX - 1) {
        state.record_notify_outcome(false);
        assert!(state.pending_wake_reset);
    }
    state.record_notify_outcome(false);
    assert!(!state.pending_wake_reset);
    assert_eq!(state.wake_retry_budget, 0);
    // A fresh uplink-change failure arms a bounded retry cycle.
    state.record_notify_outcome(false);
    assert!(state.pending_wake_reset);
    assert_eq!(state.wake_retry_budget, WAKE_RETRY_MAX);
}
