//! Flow dispatch: every accepted socket becomes one outbound flow (ADR 0050).

use xp_transport::{Flow, Pool, Target, TransportError};

/// Wraps the shared transport pool so the stack and resolver depend on one type.
pub struct Dispatcher {
    pool: Pool,
}

impl Dispatcher {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Opens one flow to `target` through the configured upstream.
    pub async fn connect(&self, target: &Target) -> Result<Flow, TransportError> {
        self.pool.connect(target).await
    }
}
