use super::*;

/// A flat five-second ceiling used to cap every route attempt regardless of the caller's
/// budget, so a peer read of a multi-megabyte admin payload could never complete on a slow
/// public fallback even with a generous total budget. The ceiling must now scale with the
/// total while the three-way split stays intact.
#[test]
fn attempt_budget_scales_past_the_old_five_second_ceiling() {
    for total in [
        Duration::from_secs(3),
        Duration::from_secs(10),
        Duration::from_secs(30),
        Duration::from_secs(90),
        Duration::from_secs(300),
    ] {
        let attempt = mesh_attempt_budget(total);
        assert!(
            attempt <= total,
            "attempt {attempt:?} must not exceed the total budget {total:?}"
        );
        assert!(
            attempt >= Duration::from_millis(500),
            "attempt {attempt:?} must keep the lower bound for a tiny budget"
        );
        if total > Duration::from_secs(30) {
            assert!(
                attempt > Duration::from_secs(5),
                "attempt {attempt:?} must grow past five seconds for total {total:?}"
            );
        }
    }
    assert_eq!(
        mesh_attempt_budget(Duration::from_secs(90)),
        Duration::from_secs(30),
        "ninety seconds must grant thirty seconds per route attempt"
    );
}
