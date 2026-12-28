use std::time::Duration;

/// Scheduling knobs. Defaults are chosen without load data; retune after real use.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoolConfig {
    /// A session sticks to its account while that account's headroom is at least this.
    pub sticky_min_headroom: f64,
    /// Headroom subtracted per in-flight request when scoring accounts.
    pub inflight_penalty: f64,
    /// Cooldown after a 429 without `retry-after`.
    pub default_cooldown: Duration,
    /// Consecutive server faults that take an account out.
    pub fault_threshold: u32,
    /// How long a faulty account stays out.
    pub fault_cooldown: Duration,
    /// Idle time after which a session mapping expires.
    pub session_ttl: Duration,
    /// Maximum session mappings kept.
    pub session_capacity: usize,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            sticky_min_headroom: 0.15,
            inflight_penalty: 0.05,
            default_cooldown: Duration::from_secs(30),
            fault_threshold: 3,
            fault_cooldown: Duration::from_secs(30),
            session_ttl: Duration::from_secs(3600),
            session_capacity: 4096,
        }
    }
}
