//! Account scheduling: headroom, stickiness, cooldowns. Pure state machine.
//!
//! No async and no I/O: time is injected as `Instant` / `Timestamp` arguments so behavior is
//! deterministic under test.

mod account_health;
mod account_id;
mod account_status;
mod lease;
mod model_key;
mod model_status;
mod outcome;
mod pick;
mod pool;
mod pool_config;
mod pool_state;
mod stored_limits;

pub use account_health::AccountHealth;
pub use account_id::AccountId;
pub use account_status::AccountStatus;
pub use lease::Lease;
pub use model_key::ModelKey;
pub use model_status::ModelStatus;
pub use outcome::Outcome;
pub use pick::Pick;
pub use pool::Pool;
pub use pool_config::PoolConfig;
