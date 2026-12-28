use std::sync::Arc;
use std::time::Instant;

use jiff::Timestamp;
use qwea_ledger::{Backend, FootprintTable, Ledger, Nanodollars, PriceTable, UsageRecord};
use qwea_wire::TokenCounts;

/// Everything known about a request before its usage is.
pub(crate) struct RecordTemplate {
    pub(crate) started: Instant,
    pub(crate) ts_ms: i64,
    pub(crate) client: Arc<str>,
    pub(crate) account: Arc<str>,
    pub(crate) model: Arc<str>,
    pub(crate) status: u16,
    pub(crate) stream: bool,
    pub(crate) attempts: u8,
    pub(crate) ttfb_ms: u64,
    pub(crate) request_id: Option<Arc<str>>,
    pub(crate) backend: Backend,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<RecordTemplate>() == 104);

impl RecordTemplate {
    pub(crate) fn now_ms() -> i64 {
        Timestamp::now().as_millisecond()
    }
}

/// Status recorded when the client went away before the response was complete (nginx's
/// convention).
pub(crate) const CLIENT_CLOSED: u16 = 499;
/// Status recorded when upstream broke off a response after its 2xx headers were relayed.
pub(crate) const UPSTREAM_BROKE: u16 = 502;

/// Records a [`CLIENT_CLOSED`] row with zero counts if dropped while armed: the handler future is
/// dropped when the client disconnects before upstream headers arrive, and a request already
/// sent upstream may be billed.
pub(crate) struct ClientGoneGuard {
    pub(crate) template: Option<RecordTemplate>,
    accounting: Arc<Accounting>,
}

impl ClientGoneGuard {
    pub(crate) fn new(template: RecordTemplate, accounting: Arc<Accounting>) -> Self {
        Self {
            template: Some(template),
            accounting,
        }
    }

    /// The response is in hand; the caller records it.
    pub(crate) fn disarm(&mut self) {
        self.template = None;
    }
}

impl Drop for ClientGoneGuard {
    fn drop(&mut self) {
        if let Some(t) = &self.template {
            self.accounting
                .record(t, Some(TokenCounts::default()), None, true);
        }
    }
}

/// Turns finished requests into ledger rows.
pub(crate) struct Accounting {
    pub(crate) ledger: Ledger,
    pub(crate) prices: PriceTable,
    pub(crate) footprint: FootprintTable,
}

pub(crate) fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Accounting {
    /// Price and footprint `counts`, then queue the row. `served_model` is what the API says it
    /// served and wins over the requested id for pricing. `None` counts means usage could not be
    /// read; the row is then zero tokens and unpriced.
    pub(crate) fn record(
        &self,
        t: &RecordTemplate,
        counts: Option<TokenCounts>,
        served_model: Option<&str>,
        priced_if_unknown: bool,
    ) {
        let pm = served_model.unwrap_or(&t.model);
        let known = counts.is_some();
        let counts = counts.unwrap_or_default();
        let (cost, priced) = match self.prices.price(pm, &counts) {
            Some(c) => (c, known),
            None => (Nanodollars(0), known && priced_if_unknown),
        };
        let fp = self.footprint.estimate(pm, &counts);
        let latency_ms = millis(t.started.elapsed());
        tracing::info!(
            client = %t.client, account = %t.account, model = %t.model, status = t.status,
            attempts = t.attempts, latency_ms, "request done"
        );
        self.ledger.record(UsageRecord {
            ts_ms: t.ts_ms,
            client: t.client.clone(),
            account: t.account.clone(),
            model: t.model.clone(),
            status: t.status,
            stream: t.stream,
            attempts: t.attempts,
            backend: t.backend,
            counts,
            cost,
            priced,
            energy_uwh: fp.energy_uwh,
            water_ul: fp.water_ul,
            latency_ms,
            ttfb_ms: t.ttfb_ms,
            request_id: t.request_id.clone(),
        });
    }
}
