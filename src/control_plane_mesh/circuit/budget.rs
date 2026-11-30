use std::time::Duration;

/// Time granted to one route attempt out of the request budget.
///
/// The budget is split three ways across direct Mesh, Reverse and the public origin. A flat
/// five-second ceiling used to cap every attempt regardless of the caller's budget, so a
/// multi-megabyte peer read failed on every healthy route; the ceiling now follows the total.
pub(in crate::control_plane_mesh) fn mesh_attempt_budget(total: Duration) -> Duration {
    let third = total / 3;
    let ceiling = (total / 2).max(Duration::from_secs(5));
    third.clamp(Duration::from_millis(500), ceiling)
}
