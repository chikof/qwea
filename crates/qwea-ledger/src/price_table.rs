use std::collections::HashMap;
use std::path::Path;

use qwea_wire::TokenCounts;
use serde::Deserialize;

use crate::{LedgerError, Nanodollars};

const NANO_PER_USD: f64 = 1e9;
const TOKENS_PER_MTOK: u128 = 1_000_000;
/// Highest accepted price. Keeps the five-class `u128` cost sum far from overflow for any `u64`
/// token counts (5 * `u64::MAX` * 1e15 < `u128::MAX`).
const MAX_USD_PER_MTOK: f64 = 1e6;

/// Per-model price list, in nano-USD per million tokens.
///
/// Unknown models price to `None`; a price is never guessed.
#[derive(Clone, Debug)]
pub struct PriceTable {
    models: HashMap<String, ModelPrice>,
}

#[derive(Clone, Copy, Debug)]
struct Rates {
    input: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cache_read: u64,
    output: u64,
}

#[derive(Clone, Copy, Debug)]
struct ModelPrice {
    base: Rates,
    /// Rates for the whole request once `total_input()` exceeds the threshold.
    long: Option<(u64, Rates)>,
}

#[derive(Deserialize)]
struct RawFile {
    #[serde(default)]
    models: HashMap<String, RawModel>,
}

#[derive(Deserialize)]
struct RawRates {
    input: f64,
    cache_write_5m: f64,
    cache_write_1h: f64,
    cache_read: f64,
    output: f64,
}

#[derive(Deserialize)]
struct RawModel {
    #[serde(flatten)]
    base: RawRates,
    long: Option<RawLong>,
}

#[derive(Deserialize)]
struct RawLong {
    over_input_tokens: u64,
    #[serde(flatten)]
    rates: RawRates,
}

impl RawRates {
    fn convert(&self, model: &str, origin: &str) -> Result<Rates, LedgerError> {
        let conv = |usd: f64| -> Result<u64, LedgerError> {
            if (0.0..=MAX_USD_PER_MTOK).contains(&usd) {
                Ok((usd * NANO_PER_USD).round() as u64)
            } else {
                Err(LedgerError::Invalid {
                    origin: origin.to_owned(),
                    reason: format!(
                        "model `{model}`: price {usd} is not between 0 and {MAX_USD_PER_MTOK}"
                    ),
                })
            }
        };
        Ok(Rates {
            input: conv(self.input)?,
            cache_write_5m: conv(self.cache_write_5m)?,
            cache_write_1h: conv(self.cache_write_1h)?,
            cache_read: conv(self.cache_read)?,
            output: conv(self.output)?,
        })
    }
}

impl Rates {
    /// Truncated to whole nano-USD.
    fn cost(&self, c: &TokenCounts) -> u128 {
        let sum = u128::from(c.input) * u128::from(self.input)
            + u128::from(c.cache_write_5m) * u128::from(self.cache_write_5m)
            + u128::from(c.cache_write_1h) * u128::from(self.cache_write_1h)
            + u128::from(c.cache_read) * u128::from(self.cache_read)
            + u128::from(c.output) * u128::from(self.output);
        sum / TOKENS_PER_MTOK
    }
}

fn parse(text: &str, origin: &str) -> Result<HashMap<String, ModelPrice>, LedgerError> {
    let raw: RawFile = toml::from_str(text).map_err(|source| LedgerError::Toml {
        origin: origin.to_owned(),
        source,
    })?;
    raw.models
        .into_iter()
        .map(|(name, m)| {
            let base = m.base.convert(&name, origin)?;
            let long = m
                .long
                .map(|l| {
                    Ok::<_, LedgerError>((l.over_input_tokens, l.rates.convert(&name, origin)?))
                })
                .transpose()?;
            Ok((name, ModelPrice { base, long }))
        })
        .collect()
}

/// `model` without a trailing `-YYYYMMDD` (Anthropic) or `-YYYY-MM-DD` (OpenAI) snapshot suffix.
fn strip_snapshot(model: &str) -> &str {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((base, date)) = model.rsplit_once('-') {
        if digits(date, 8) {
            return base;
        }
        // OpenAI: gpt-4o-2024-08-06.
        if digits(date, 2)
            && let Some((rest, month)) = base.rsplit_once('-')
            && digits(month, 2)
            && let Some((base, year)) = rest.rsplit_once('-')
            && digits(year, 4)
        {
            return base;
        }
    }
    model
}

impl PriceTable {
    /// The price list shipped with this crate (`prices.toml`).
    pub const EMBEDDED: &'static str = include_str!("prices.toml");

    /// Parses `embedded`, then lets the `[models.*]` entries of the optional operator file
    /// replace the embedded entries of the same key.
    ///
    /// # Errors
    /// Fails when either file is unreadable, malformed, or holds a price outside 0 to 1e6 USD/MTok.
    pub fn load(embedded: &str, user_override: Option<&Path>) -> Result<Self, LedgerError> {
        let mut models = parse(embedded, "embedded prices")?;
        if let Some(path) = user_override {
            let text = std::fs::read_to_string(path).map_err(|source| LedgerError::Io {
                path: path.to_owned(),
                source,
            })?;
            models.extend(parse(&text, &path.display().to_string())?);
        }
        Ok(Self { models })
    }

    /// Cost of one request, or `None` when `model` has no price entry.
    ///
    /// `model` matches a table key exactly, or a key followed by a `-YYYYMMDD` snapshot suffix.
    /// A `-0` alias (`claude-opus-4-0`) matches the key without it. A request whose
    /// `total_input()` is strictly above a model's `over_input_tokens` is priced entirely with
    /// that model's `long` rates.
    #[must_use]
    pub fn price(&self, model: &str, counts: &TokenCounts) -> Option<Nanodollars> {
        let entry = self.lookup(model)?;
        let rates = match &entry.long {
            Some((over, long)) if counts.total_input() > *over => long,
            _ => &entry.base,
        };
        Some(Nanodollars(
            u64::try_from(rates.cost(counts)).unwrap_or(u64::MAX),
        ))
    }

    fn lookup(&self, model: &str) -> Option<&ModelPrice> {
        let base = strip_snapshot(model);
        self.models
            .get(model)
            .or_else(|| self.models.get(base))
            .or_else(|| self.models.get(base.strip_suffix("-0")?))
    }
}

#[cfg(test)]
mod test {
    use qwea_wire::TokenCounts;

    use super::PriceTable;
    use crate::Nanodollars;

    fn table() -> PriceTable {
        PriceTable::load(PriceTable::EMBEDDED, None).expect("embedded prices parse")
    }

    fn million_each() -> TokenCounts {
        TokenCounts {
            input: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
        }
    }

    #[test]
    fn opus_5_5_million_of_each_class_is_exactly_37_2_usd() {
        let cost = table()
            .price("claude-opus-5-5", &million_each())
            .expect("priced");
        assert_eq!(cost, Nanodollars(37_200_000_000));
        assert_eq!(cost.to_string(), "37.200000");
    }

    #[test]
    fn single_token_costs_are_exact() {
        let c = TokenCounts {
            input: 1,
            ..TokenCounts::default()
        };
        // opus-5-5 input is $4/MTok = 4000 nano-USD per token.
        assert_eq!(
            table().price("claude-opus-5-5", &c),
            Some(Nanodollars(4_000))
        );
        // cache_read $0.20/MTok = 200 nano-USD per token.
        let c = TokenCounts {
            cache_read: 3,
            ..TokenCounts::default()
        };
        assert_eq!(table().price("claude-opus-5-5", &c), Some(Nanodollars(600)));
    }

    #[test]
    fn long_context_tier_flips_strictly_above_threshold() {
        let t = table();
        let at = TokenCounts {
            input: 100_000,
            ..TokenCounts::default()
        };
        let above = TokenCounts {
            input: 100_001,
            ..TokenCounts::default()
        };
        // base $0.10/MTok -> 100 nano-USD per token; long $0.50/MTok -> 500.
        assert_eq!(
            t.price("claude-haiku-5-5", &at),
            Some(Nanodollars(10_000_000))
        );
        assert_eq!(
            t.price("claude-haiku-5-5", &above),
            Some(Nanodollars(50_000_500))
        );
    }

    #[test]
    fn long_tier_counts_cache_tokens_and_reprices_output() {
        let c = TokenCounts {
            input: 1,
            cache_read: 100_000,
            output: 1_000_000,
            ..TokenCounts::default()
        };
        // total_input = 100_001 > threshold: input 500 + read 100_000 * 50 + output 2.5e9.
        assert_eq!(
            table().price("claude-haiku-5-5", &c),
            Some(Nanodollars(500 + 5_000_000 + 2_500_000_000))
        );
    }

    #[test]
    fn unknown_model_is_none() {
        let t = table();
        assert_eq!(t.price("gpt-nope", &million_each()), None);
        assert_eq!(t.price("", &million_each()), None);
    }

    #[test]
    fn dated_id_prefix_matches_longest_key() {
        let t = table();
        let c = TokenCounts {
            input: 1_000_000,
            ..TokenCounts::default()
        };
        // haiku-4-5 is $1/MTok.
        assert_eq!(
            t.price("claude-haiku-4-5-20251001", &c),
            Some(Nanodollars(1_000_000_000))
        );
        // opus-4-1 ($15) must win over its shorter prefix opus-4 (same price) and opus-4-5 stays $5.
        assert_eq!(
            t.price("claude-opus-4-1-20250805", &c),
            Some(Nanodollars(15_000_000_000))
        );
        assert_eq!(
            t.price("claude-opus-4-5-20251101", &c),
            Some(Nanodollars(5_000_000_000))
        );
    }

    #[test]
    fn non_date_suffix_is_not_guessed() {
        let t = table();
        let c = TokenCounts {
            input: 1,
            ..TokenCounts::default()
        };
        assert_eq!(t.price("claude-opus-4-9", &c), None);
        assert_eq!(t.price("claude-haiku-4-5-latest", &c), None);
    }

    #[test]
    fn api_ids_and_zero_aliases_resolve() {
        let t = table();
        let c = TokenCounts {
            input: 1_000_000,
            ..TokenCounts::default()
        };
        let usd = |n: u64| Some(Nanodollars(n * 100_000_000));
        assert_eq!(t.price("claude-3-5-haiku-20241022", &c), usd(8));
        assert_eq!(t.price("claude-opus-4-0", &c), usd(150));
        assert_eq!(t.price("claude-sonnet-4-0", &c), usd(30));
        assert_eq!(t.price("claude-opus-4-20250514", &c), usd(150));
        assert_eq!(t.price("claude-opus-4-0-20250514", &c), usd(150));
        assert_eq!(t.price("claude-opus-4-9", &c), None);
        assert_eq!(t.price("claude-opus-4-00", &c), None);
    }

    #[test]
    fn user_file_replaces_whole_model_entries() {
        let dir = std::env::temp_dir().join(format!("qwea-prices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("prices.toml");
        std::fs::write(
            &path,
            "[models.claude-opus-5-5]\ninput = 1.0\ncache_write_5m = 1.0\ncache_write_1h = 1.0\n\
             cache_read = 1.0\noutput = 1.0\n\n[models.my-model]\ninput = 2.0\ncache_write_5m = 0.0\n\
             cache_write_1h = 0.0\ncache_read = 0.0\noutput = 0.0\n",
        )
        .expect("write");
        let t = PriceTable::load(PriceTable::EMBEDDED, Some(&path)).expect("load");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert_eq!(
            t.price("claude-opus-5-5", &million_each()),
            Some(Nanodollars(5_000_000_000))
        );
        let c = TokenCounts {
            input: 1_000_000,
            ..TokenCounts::default()
        };
        assert_eq!(t.price("my-model", &c), Some(Nanodollars(2_000_000_000)));
        // Untouched embedded entry survives.
        assert!(t.price("claude-sonnet-5", &c).is_some());
    }

    #[test]
    fn price_above_cap_is_rejected_and_cap_cannot_overflow() {
        let row = |usd: &str| {
            format!(
                "[models.m]\ninput = {usd}\ncache_write_5m = {usd}\ncache_write_1h = {usd}\n\
                 cache_read = {usd}\noutput = {usd}\n"
            )
        };
        assert!(PriceTable::load(&row("1000000.5"), None).is_err());
        let t = PriceTable::load(&row("1000000.0"), None).expect("cap is accepted");
        let max = TokenCounts {
            input: u64::MAX,
            cache_write_5m: u64::MAX,
            cache_write_1h: u64::MAX,
            cache_read: u64::MAX,
            output: u64::MAX,
        };
        assert_eq!(t.price("m", &max), Some(Nanodollars(u64::MAX)));
    }

    #[test]
    fn every_embedded_row_parses_and_u64_overflow_saturates() {
        let t = table();
        let huge = TokenCounts {
            output: u64::MAX,
            ..TokenCounts::default()
        };
        assert!(t.price("claude-opus-5-5", &huge).is_some());
        for m in [
            "claude-fable-5-1",
            "claude-fable-5",
            "claude-mythos-5-1",
            "claude-mythos-5",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-opus-4-5",
            "claude-opus-4-1",
            "claude-opus-4",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-sonnet-4-5",
            "claude-sonnet-4",
            "claude-haiku-5-5",
            "claude-haiku-4-5",
            "claude-3-5-haiku",
        ] {
            assert!(t.price(m, &million_each()).is_some(), "{m}");
        }
    }

    #[test]
    fn openai_ids_dated_and_dotted_resolve() {
        let t = table();
        let c = TokenCounts {
            input: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
            ..TokenCounts::default()
        };
        // gpt-4o: $2.50 in + $1.25 cached + $10 out per MTok.
        let gpt4o = Some(Nanodollars(13_750_000_000));
        assert_eq!(t.price("gpt-4o", &c), gpt4o);
        assert_eq!(t.price("gpt-4o-2024-08-06", &c), gpt4o);
        // The dated 2024-05-13 snapshot has its own list price.
        assert_eq!(
            t.price("gpt-4o-2024-05-13", &c),
            Some(Nanodollars(25_000_000_000))
        );
        // gpt-4.1: $2 + $0.50 + $8.
        assert_eq!(
            t.price("gpt-4.1-2025-04-14", &c),
            Some(Nanodollars(10_500_000_000))
        );
        assert_eq!(
            t.price("o4-mini-2025-04-16", &c),
            Some(Nanodollars(5_775_000_000))
        );
        // gpt-4.1-mini must not fall back to gpt-4.1.
        assert_eq!(
            t.price("gpt-4.1-mini", &c),
            Some(Nanodollars(2_100_000_000))
        );
        assert_eq!(t.price("gpt-4o-2024-13-45x", &c), None);
        assert_eq!(t.price("gpt-4o-audio-preview", &c), None);
    }

    #[test]
    fn openai_pro_and_legacy_models_are_priced() {
        let t = table();
        let c = TokenCounts {
            input: 100_000,
            output: 100_000,
            ..TokenCounts::default()
        };
        for (m, usd) in [
            ("gpt-5.5-pro", 210),
            ("gpt-5.4-pro", 210),
            ("gpt-5.2-pro", 189),
            ("gpt-5-pro", 135),
            ("o1-pro", 750),
            ("o3-pro", 100),
            ("gpt-4-turbo-2024-04-09", 40),
            ("gpt-4-0613", 90),
            ("gpt-3.5-turbo", 2),
            ("gpt-3.5-turbo-0125", 2),
        ] {
            assert_eq!(t.price(m, &c), Some(Nanodollars(usd * 100_000_000)), "{m}");
        }
    }

    #[test]
    fn openai_long_context_and_cache_write_rates() {
        let t = table();
        let short = TokenCounts {
            input: 272_000,
            ..TokenCounts::default()
        };
        let long = TokenCounts {
            input: 272_001,
            ..TokenCounts::default()
        };
        // gpt-5.5: $5/MTok up to 272K input tokens, $10/MTok above.
        assert_eq!(t.price("gpt-5.5", &short), Some(Nanodollars(1_360_000_000)));
        assert_eq!(t.price("gpt-5.5", &long), Some(Nanodollars(2_720_010_000)));
        let write = TokenCounts {
            cache_write_5m: 100_000,
            ..TokenCounts::default()
        };
        assert_eq!(
            t.price("gpt-5.6-sol", &write),
            Some(Nanodollars(500_000_000))
        );
        assert_eq!(t.price("gpt-4.1", &write), Some(Nanodollars(0)));
    }
}
