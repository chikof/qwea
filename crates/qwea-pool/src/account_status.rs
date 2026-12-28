use std::time::Duration;

use qwea_wire::Provider;

use crate::account_health::AccountHealth;
use crate::account_id::AccountId;
use crate::model_status::ModelStatus;

/// Snapshot of one account for `Pool::status`.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountStatus {
    /// Config label.
    pub label: AccountId,
    /// Provider the account belongs to.
    pub provider: Provider,
    /// Account-wide health.
    pub health: AccountHealth,
    /// Requests currently in flight.
    pub inflight: u32,
    /// Time left on a server-fault cooldown, if any.
    pub fault_cooldown: Option<Duration>,
    /// Models seen on this account, sorted by id.
    pub models: Vec<ModelStatus>,
}
