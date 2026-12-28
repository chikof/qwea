use std::str::FromStr;
use std::sync::Arc;

use qwea_wire::TokenCounts;

use crate::{Backend, Nanodollars};

/// One finished request, as written to the `usage` table.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct UsageRecord {
    /// Request start, milliseconds since the Unix epoch.
    pub ts_ms: i64,
    /// Label of the client key that made the request.
    pub client: Arc<str>,
    /// Label of the upstream account that served it.
    pub account: Arc<str>,
    /// Model id as sent by the client.
    pub model: Arc<str>,
    /// HTTP status returned to the client. A 2xx response cut short after its headers were sent
    /// is recorded as 499 when the client left first (also used when it left before upstream
    /// answered) and 502 when upstream broke off or ended a stream without `message_stop`.
    pub status: u16,
    /// Whether the response was streamed.
    pub stream: bool,
    /// Upstream sends needed, including failovers.
    pub attempts: u8,
    /// What served the request.
    pub backend: Backend,
    /// Token usage.
    pub counts: TokenCounts,
    /// Cost; zero when `priced` is false.
    pub cost: Nanodollars,
    /// False when the model had no price entry or the response usage could not be read.
    pub priced: bool,
    /// Estimated energy in micro watt-hours.
    pub energy_uwh: u64,
    /// Estimated cooling water in microlitres.
    pub water_ul: u64,
    /// Total request latency in milliseconds.
    pub latency_ms: u64,
    /// Time to first upstream byte in milliseconds.
    pub ttfb_ms: u64,
    /// Upstream `request-id` header, if any.
    pub request_id: Option<Arc<str>>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<UsageRecord>() == 160);

/// Aggregate of [`UsageRecord`]s sharing one group key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct UsageRow {
    /// Model, account, client, `YYYY-MM-DD` day or backend.
    pub key: String,
    /// Number of requests.
    pub requests: u64,
    /// Requests with status 400 or above.
    pub errors: u64,
    /// Summed token usage.
    pub counts: TokenCounts,
    /// Summed cost of priced requests of every backend except [`Backend::ClaudeCli`]: real spend.
    pub cost: Nanodollars,
    /// Summed list-price cost of priced [`Backend::ClaudeCli`] requests: subscription value, not
    /// spend.
    pub value: Nanodollars,
    /// Requests whose model had no price.
    pub unpriced_requests: u64,
    /// Summed energy estimate in micro watt-hours.
    pub energy_uwh: u64,
    /// Summed water estimate in microlitres.
    pub water_ul: u64,
}

/// Aggregation dimension of [`crate::Ledger::usage`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupBy {
    /// Group by model id.
    Model,
    /// Group by upstream account label.
    Account,
    /// Group by client key label.
    Client,
    /// Group by UTC day.
    Day,
    /// Group by [`Backend`] (`api`, `claude-cli`).
    Backend,
}

/// `group_by` text that is not one of `model`, `account`, `client`, `day`, `backend`.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown group_by `{0}` (expected model, account, client, day or backend)")]
pub struct ParseGroupByError(String);

impl FromStr for GroupBy {
    type Err = ParseGroupByError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "model" => Ok(Self::Model),
            "account" => Ok(Self::Account),
            "client" => Ok(Self::Client),
            "day" => Ok(Self::Day),
            "backend" => Ok(Self::Backend),
            other => Err(ParseGroupByError(other.to_owned())),
        }
    }
}

#[cfg(test)]
mod test {
    use super::GroupBy;

    #[test]
    fn group_by_parses_known_and_rejects_rest() {
        assert_eq!("model".parse(), Ok(GroupBy::Model));
        assert_eq!("account".parse(), Ok(GroupBy::Account));
        assert_eq!("client".parse(), Ok(GroupBy::Client));
        assert_eq!("day".parse(), Ok(GroupBy::Day));
        assert_eq!("backend".parse(), Ok(GroupBy::Backend));
        assert!("Model".parse::<GroupBy>().is_err());
        assert!("claude-cli".parse::<GroupBy>().is_err());
        assert!("model; drop table usage".parse::<GroupBy>().is_err());
    }
}
