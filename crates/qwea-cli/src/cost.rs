//! What the agent's model calls cost, by the price list of the router.

use std::path::Path;

use qwea_agent::{Cost, Meter};
use qwea_ledger::{LedgerError, PriceTable};

const CENT: u64 = 10_000_000;

/// A meter with the prices that come with qwea and those of the user next to the router's
/// `config`, and what is wrong with the latter.
pub(crate) fn meter(config: &Path) -> (Meter, Option<String>) {
    let own = config.with_file_name("prices.toml");
    let (table, warning) = match table(own.exists().then_some(&*own)) {
        Ok(table) => (Some(table), None),
        Err(e) => (
            table(None).ok(),
            Some(format!("warning: your prices are not used: {e}")),
        ),
    };
    let price = move |model: &str, counts: &_| {
        // The larger window has no price of its own.
        let model = model.strip_suffix("[1m]").unwrap_or(model);
        Some(table.as_ref()?.price(model, counts)?.0)
    };
    (Meter::new(Box::new(price)), warning)
}

fn table(own: Option<&Path>) -> Result<PriceTable, LedgerError> {
    PriceTable::load(PriceTable::EMBEDDED, own)
}

/// Rounded to cents.
fn dollars(nano: u64) -> String {
    if nano < CENT {
        return "<$0.01".to_owned();
    }
    let cents = nano.saturating_add(CENT / 2) / CENT;
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// Both sums, each only when there is one. `+` marks that calls without a price come on top.
fn parts(cost: &Cost, plan: impl Fn(String) -> String) -> Option<Vec<String>> {
    let more = if cost.unpriced > 0 { "+" } else { "" };
    let show = |n: u64| (n > 0).then(|| dollars(n) + more);
    let parts: Vec<_> = [show(cost.billed), show(cost.plan).map(plan)]
        .into_iter()
        .flatten()
        .collect();
    (!parts.is_empty()).then_some(parts)
}

/// `$0.12`, or `$0.12 at API prices` for what a Claude plan pays.
pub(crate) fn long(cost: &Cost) -> Option<String> {
    Some(parts(cost, |s| s + " at API prices")?.join(" and "))
}

/// For the status line: `$0.12`, or `~$0.12` for what a Claude plan pays.
pub(crate) fn short(cost: &Cost) -> Option<String> {
    Some(parts(cost, |s| format!("~{s}"))?.join(" "))
}

#[cfg(test)]
mod test {
    use super::{dollars, long, short};
    use qwea_agent::Cost;

    #[test]
    fn money_is_rounded_to_cents() {
        for (nano, want) in [
            (1, "<$0.01"),
            (10_000_000, "$0.01"),
            (14_999_999, "$0.01"),
            (15_000_000, "$0.02"),
            (12_345_678_900, "$12.35"),
        ] {
            assert_eq!(dollars(nano), want);
        }
    }

    #[test]
    fn a_plan_is_told_from_a_bill() {
        let cost = |billed: u64, plan: u64, unpriced| Cost {
            billed: billed * 10_000_000,
            plan: plan * 10_000_000,
            unpriced,
        };
        assert_eq!(long(&cost(0, 0, 3)), None);
        assert_eq!(long(&cost(12, 0, 0)).as_deref(), Some("$0.12"));
        let both = cost(12, 34, 0);
        assert_eq!(
            long(&both).as_deref(),
            Some("$0.12 and $0.34 at API prices")
        );
        assert_eq!(short(&both).as_deref(), Some("$0.12 ~$0.34"));
        assert_eq!(short(&cost(0, 34, 1)).as_deref(), Some("~$0.34+"));
    }
}
