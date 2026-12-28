use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use jiff::Timestamp;

use crate::account_id::AccountId;
use crate::model_key::ModelKey;
use crate::outcome::Outcome;
use crate::pool::Pool;

/// One request's claim on an account. Dropping it releases the in-flight slot,
/// whether or not an outcome was reported.
pub struct Lease {
    pub(crate) id: AccountId,
    pub(crate) idx: usize,
    pub(crate) pool: Pool,
    pub(crate) reported: AtomicBool,
}

impl Lease {
    /// The account to send the request on.
    #[must_use]
    pub fn account(&self) -> &AccountId {
        &self.id
    }

    /// Feed the attempt's outcome back into the scheduler. One lease is one attempt: only the
    /// first call counts, later calls are ignored.
    pub fn report(&self, model: &ModelKey, outcome: Outcome, now: Instant, wall: Timestamp) {
        if self.reported.swap(true, Ordering::Relaxed) {
            return;
        }
        self.pool
            .lock()
            .report(&self.pool.cfg, self.idx, model, outcome, now, wall);
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease").field("account", &self.id).finish()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pool.lock().release(self.idx);
    }
}
