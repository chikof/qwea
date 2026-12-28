use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use qwea_wire::TokenCounts;

/// Price of one call of a model in billionths of a US dollar; `None` when it is not known.
pub type Price = dyn Fn(&str, &TokenCounts) -> Option<u64> + Send + Sync;

/// Money in billionths of a US dollar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    /// Of calls to an API.
    pub billed: u64,
    /// What the calls through the user's Claude Code would cost at an API.
    pub plan: u64,
    /// Calls without a known price, which are in neither sum.
    pub unpriced: u64,
}

impl Cost {
    fn since(self, earlier: Self) -> Self {
        Self {
            billed: self.billed - earlier.billed,
            plan: self.plan - earlier.plan,
            unpriced: self.unpriced - earlier.unpriced,
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the cast saturates, and a negative amount becomes 0"
)]
pub(crate) fn nanodollars(usd: f64) -> u64 {
    (usd * 1e9) as u64
}

/// Adds up what an agent and its sub-agents cost.
pub struct Meter {
    price: Box<Price>,
    billed: AtomicU64,
    plan: AtomicU64,
    unpriced: AtomicU64,
}

impl Meter {
    /// A meter at zero that asks `price`.
    #[must_use]
    pub fn new(price: Box<Price>) -> Self {
        Self {
            price,
            billed: AtomicU64::new(0),
            plan: AtomicU64::new(0),
            unpriced: AtomicU64::new(0),
        }
    }

    /// Everything so far.
    #[must_use]
    pub fn total(&self) -> Cost {
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        Cost {
            billed: get(&self.billed),
            plan: get(&self.plan),
            unpriced: get(&self.unpriced),
        }
    }

    /// What a call of `model` with these tokens costs, without counting it.
    pub(crate) fn price(&self, model: &str, counts: &TokenCounts) -> Option<u64> {
        (self.price)(model, counts)
    }

    pub(crate) fn since(&self, earlier: Cost) -> Cost {
        self.total().since(earlier)
    }

    /// A call ended that one of `models` answered; the first with a price counts. `plan`: it
    /// went through Claude Code.
    pub(crate) fn call<'a>(
        &self,
        models: impl IntoIterator<Item = &'a str>,
        counts: &TokenCounts,
        plan: bool,
    ) {
        // Each has a price of its own, which can depend on its size. Without any tokens the
        // server does not count.
        let mut models = models
            .into_iter()
            .filter(|_| *counts != TokenCounts::default());
        self.add(models.find_map(|m| (self.price)(m, counts)), plan);
    }

    /// A run of `claude` began.
    pub(crate) fn claude_run(&self) -> ClaudeRun<'_> {
        ClaudeRun {
            meter: self,
            usd: None,
        }
    }

    fn add(&self, price: Option<u64>, plan: bool) {
        let (sum, n) = match price {
            None => (&self.unpriced, 1),
            Some(n) if plan => (&self.plan, n),
            Some(n) => (&self.billed, n),
        };
        sum.fetch_add(n, Ordering::Relaxed);
    }
}

/// Counts a run of `claude` when it ends, also when it is stopped before it says its cost.
pub(crate) struct ClaudeRun<'a> {
    meter: &'a Meter,
    /// What it says itself.
    pub(crate) usd: Option<f64>,
}

impl Drop for ClaudeRun<'_> {
    fn drop(&mut self) {
        self.meter.add(self.usd.map(nanodollars), true);
    }
}

impl Default for Meter {
    /// Without any prices.
    fn default() -> Self {
        Self::new(Box::new(|_, _| None))
    }
}

impl fmt::Debug for Meter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.total().fmt(f)
    }
}

#[cfg(test)]
mod test {
    use qwea_wire::TokenCounts;

    use super::{Cost, Meter};

    #[test]
    fn what_has_no_price_is_counted_as_such() {
        let meter = Meter::new(Box::new(|m, _| (m == "claude-opus-5-6").then_some(7)));
        let counts = TokenCounts {
            input: 1,
            ..TokenCounts::default()
        };
        // An alias, and the model that answered.
        meter.call(["claude-opus-5-6", "opus"], &counts, true);
        meter.call(["served", "claude-opus-5-6"], &counts, false);
        meter.call(["qwen4"], &counts, false);
        meter.call(["claude-opus-5-6"], &TokenCounts::default(), false);
        meter.claude_run().usd = Some(0.5);
        drop(meter.claude_run());
        let want = Cost {
            billed: 7,
            plan: 500_000_007,
            unpriced: 3,
        };
        assert_eq!(meter.total(), want);
    }
}
