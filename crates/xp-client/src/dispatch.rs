//! Flow dispatch: every accepted socket becomes one outbound flow (ADR 0050).

use arc_swap::ArcSwap;
use std::sync::Arc;
use xp_transport::{Flow, Pool, Target, TransportError};

/// Wraps the shared transport pool so the stack and resolver depend on one type.
///
/// The pool is swapped atomically on `Activate`; established flows keep the pool
/// they were created with, new flows use the latest one.
pub struct Dispatcher {
    pool: ArcSwap<Pool>,
}

impl Dispatcher {
    pub fn new(pool: Pool) -> Self {
        Self {
            pool: ArcSwap::from_pointee(pool),
        }
    }

    /// Installs a new pool for subsequent dials.
    pub fn replace(&self, pool: Pool) {
        self.pool.store(Arc::new(pool));
    }

    /// Opens one flow to `target` through the configured upstream.
    pub async fn connect(&self, target: &Target) -> Result<Flow, TransportError> {
        let pool = self.pool.load_full();
        pool.connect(target).await
    }
}
