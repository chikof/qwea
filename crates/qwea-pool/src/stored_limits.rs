use std::time::{Duration, Instant};

use jiff::Timestamp;
use qwea_wire::{Bucket, RateLimitSnapshot};

/// Upper bound on any delay, so absurd reset values cannot overflow `Instant`. Longer than any
/// month, so a spend cap lifting at the next month never reactivates the account early.
pub(crate) const MAX_DELAY: Duration = Duration::from_secs(40 * 24 * 3600);

/// `now + d`, with `d` capped at `MAX_DELAY`.
pub(crate) fn after(now: Instant, d: Duration) -> Instant {
    now + d.min(MAX_DELAY)
}

#[derive(Clone, Copy, Debug)]
struct StoredBucket {
    limit: u64,
    remaining: u64,
    reset_at: Instant,
}

impl StoredBucket {
    fn new(b: &Bucket, now: Instant, wall: Timestamp) -> Self {
        let until = wall.duration_until(b.reset);
        let delay = if until.is_positive() {
            until.unsigned_abs()
        } else {
            Duration::ZERO
        };
        Self {
            limit: b.limit,
            remaining: b.remaining,
            reset_at: after(now, delay),
        }
    }

    /// Remaining fraction; an elapsed window counts as full, a zero limit as unknown.
    fn fraction(&self, now: Instant) -> Option<f64> {
        if self.reset_at <= now {
            return Some(1.0);
        }
        if self.limit == 0 {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        Some((self.remaining as f64 / self.limit as f64).min(1.0))
    }
}

/// Rate-limit buckets of one (account, model) pair on the monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StoredLimits {
    requests: Option<StoredBucket>,
    input_tokens: Option<StoredBucket>,
    output_tokens: Option<StoredBucket>,
}

impl StoredLimits {
    /// Overwrite the buckets present in `s`; buckets missing from a partial snapshot keep
    /// their last known value.
    pub(crate) fn merge(&mut self, s: &RateLimitSnapshot, now: Instant, wall: Timestamp) {
        let conv = |b: Option<Bucket>| b.map(|b| StoredBucket::new(&b, now, wall));
        self.requests = conv(s.requests).or(self.requests);
        self.input_tokens = conv(s.input_tokens).or(self.input_tokens);
        self.output_tokens = conv(s.output_tokens).or(self.output_tokens);
    }

    /// Minimum remaining fraction over present buckets; 1.0 when none are known.
    pub(crate) fn headroom(&self, now: Instant) -> f64 {
        [self.requests, self.input_tokens, self.output_tokens]
            .iter()
            .flatten()
            .filter_map(|b| b.fraction(now))
            .fold(1.0, f64::min)
    }
}
