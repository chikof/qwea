use std::time::Duration;

use qwea_wire::RateLimitSnapshot;

/// Result of one upstream attempt, reported back to the pool through its `Lease`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// 2xx.
    Success {
        /// Rate-limit headers of the response.
        limits: Option<RateLimitSnapshot>,
    },
    /// 429: cools down this (account, model) pair only.
    RateLimited {
        /// `retry-after`, when the upstream sent one.
        retry_after: Option<Duration>,
        /// Rate-limit headers of the response.
        limits: Option<RateLimitSnapshot>,
    },
    /// Spend cap reached: the whole account is out.
    SpendCapped {
        /// Time until the cap is expected to lift.
        retry_in: Duration,
    },
    /// 401/403: the whole account is out until operator action.
    Invalid,
    /// 5xx other than 529, connect error or timeout.
    ServerFault,
    /// 529: provider-wide, no penalty for the account.
    Overloaded,
    /// Other 4xx passed through to the client.
    Neutral {
        /// Rate-limit headers of the response.
        limits: Option<RateLimitSnapshot>,
    },
}

// 136 bytes: `Option<RateLimitSnapshot>` is 120 (three `Bucket`s with 16-byte `Timestamp`s). Kept: `Copy`,
// built once per response and never stored in bulk; an `i64` reset would save 24 bytes but changes
// the public `Bucket` type and drops sub-millisecond precision.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Outcome>() == 136);
