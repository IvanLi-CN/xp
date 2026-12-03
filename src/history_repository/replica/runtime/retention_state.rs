use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub(crate) struct RetentionSweepState {
    #[serde(default)]
    pub(crate) late_dirty: bool,
    #[serde(default)]
    pub(crate) late_generation: u64,
    #[serde(default)]
    pub(crate) sweep_generation: u64,
    #[serde(default)]
    pub(crate) completed_until: u64,
    #[serde(default)]
    pub(crate) next_pass_unix_seconds: u64,
}
