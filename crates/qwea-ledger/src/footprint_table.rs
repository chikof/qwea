use std::collections::BTreeMap;
use std::path::Path;

use qwea_wire::TokenCounts;
use serde::Deserialize;

use crate::{Footprint, LedgerError};

/// Energy and cooling-water coefficients. The numbers are estimates, not measurements.
#[derive(Clone, Debug)]
pub struct FootprintTable {
    ml_per_wh: f64,
    wh_per_mtok: WhPerMtok,
    /// Family name (matched ASCII-case-insensitively as a substring of the model id) to multiplier.
    families: BTreeMap<String, f64>,
    default_multiplier: f64,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct WhPerMtok {
    input: f64,
    output: f64,
    cache_read_factor: f64,
}

#[derive(Default, Deserialize)]
struct RawFile {
    ml_per_wh: Option<f64>,
    wh_per_mtok: Option<WhPerMtok>,
    family_multiplier: Option<BTreeMap<String, f64>>,
}

/// Parses one file and checks every coefficient it sets, naming `origin` on failure.
fn read(text: &str, origin: &str) -> Result<RawFile, LedgerError> {
    let raw: RawFile = toml::from_str(text).map_err(|source| LedgerError::Toml {
        origin: origin.to_owned(),
        source,
    })?;
    let check = |what: &str, v: f64| {
        if v.is_finite() && v >= 0.0 {
            Ok(())
        } else {
            Err(LedgerError::Invalid {
                origin: origin.to_owned(),
                reason: format!("{what} is not a non-negative number"),
            })
        }
    };
    if let Some(v) = raw.ml_per_wh {
        check("ml_per_wh", v)?;
    }
    if let Some(wh) = &raw.wh_per_mtok {
        check("wh_per_mtok.input", wh.input)?;
        check("wh_per_mtok.output", wh.output)?;
        check("wh_per_mtok.cache_read_factor", wh.cache_read_factor)?;
    }
    for (k, v) in raw.family_multiplier.iter().flatten() {
        check(&format!("family_multiplier.{k}"), *v)?;
    }
    Ok(raw)
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

impl FootprintTable {
    /// The coefficients shipped with this crate (`footprint.toml`).
    pub const EMBEDDED: &'static str = include_str!("footprint.toml");

    /// Parses `embedded`, then lets each top-level key of the optional operator file
    /// (`ml_per_wh`, `[wh_per_mtok]`, `[family_multiplier]`) replace the embedded one as a whole.
    ///
    /// # Errors
    /// Fails when a file is unreadable or malformed, a key is missing after merging, or a
    /// coefficient is negative or non-finite.
    pub fn load(embedded: &str, user_override: Option<&Path>) -> Result<Self, LedgerError> {
        let mut merged = read(embedded, "embedded footprint")?;
        if let Some(path) = user_override {
            let text = std::fs::read_to_string(path).map_err(|source| LedgerError::Io {
                path: path.to_owned(),
                source,
            })?;
            let user = read(&text, &path.display().to_string())?;
            merged.ml_per_wh = user.ml_per_wh.or(merged.ml_per_wh);
            merged.wh_per_mtok = user.wh_per_mtok.or(merged.wh_per_mtok);
            merged.family_multiplier = user.family_multiplier.or(merged.family_multiplier);
        }
        // The operator file can only replace keys, so a missing key is the embedded table's.
        let missing = |k: &str| LedgerError::Invalid {
            origin: "embedded footprint".to_owned(),
            reason: format!("missing key `{k}`"),
        };
        let mut families = merged
            .family_multiplier
            .ok_or_else(|| missing("family_multiplier"))?;
        Ok(Self {
            ml_per_wh: merged.ml_per_wh.ok_or_else(|| missing("ml_per_wh"))?,
            wh_per_mtok: merged.wh_per_mtok.ok_or_else(|| missing("wh_per_mtok"))?,
            default_multiplier: families.remove("default").unwrap_or(1.0),
            families,
        })
    }

    /// Estimated energy and water for one request.
    ///
    /// `Wh/MTok` equals `uWh/token`. Input-side tokens (uncached plus both cache writes) cost
    /// `input`, cache reads cost `input * cache_read_factor`, output costs `output`; the sum is
    /// scaled by the first family key contained in the model id (ASCII case ignored), else
    /// `default`.
    #[must_use]
    pub fn estimate(&self, model: &str, c: &TokenCounts) -> Footprint {
        let multiplier = self
            .families
            .iter()
            .find(|(family, _)| contains_ignore_ascii_case(model, family))
            .map_or(self.default_multiplier, |(_, m)| *m);
        let w = &self.wh_per_mtok;
        let uwh = ((c.input as f64 + c.cache_write_5m as f64 + c.cache_write_1h as f64) * w.input
            + c.cache_read as f64 * w.input * w.cache_read_factor
            + c.output as f64 * w.output)
            * multiplier;
        let energy_uwh = uwh.round() as u64;
        // 1 uWh = 1e-6 Wh; 1 mL = 1000 uL.
        let water_ul = (energy_uwh as f64 * self.ml_per_wh / 1000.0).round() as u64;
        Footprint {
            energy_uwh,
            water_ul,
        }
    }
}

#[cfg(test)]
mod test {
    use qwea_wire::TokenCounts;

    use super::FootprintTable;
    use crate::Footprint;

    fn table() -> FootprintTable {
        FootprintTable::load(FootprintTable::EMBEDDED, None).expect("embedded footprint parses")
    }

    #[test]
    fn sonnet_1000_in_400_out_matches_google_median() {
        let c = TokenCounts {
            input: 1000,
            output: 400,
            ..TokenCounts::default()
        };
        assert_eq!(
            table().estimate("claude-sonnet-5", &c),
            Footprint {
                energy_uwh: 240_000,
                water_ul: 259,
            }
        );
    }

    #[test]
    fn family_multipliers_and_default() {
        let c = TokenCounts {
            input: 1000,
            output: 400,
            ..TokenCounts::default()
        };
        let t = table();
        assert_eq!(t.estimate("claude-opus-5-5", &c).energy_uwh, 480_000);
        assert_eq!(t.estimate("Claude-Haiku-4-5", &c).energy_uwh, 72_000);
        assert_eq!(t.estimate("claude-fable-5", &c).energy_uwh, 720_000);
        assert_eq!(t.estimate("claude-mythos-5", &c).energy_uwh, 720_000);
        assert_eq!(t.estimate("something-else", &c).energy_uwh, 240_000);
    }

    #[test]
    fn cache_tokens_are_weighted() {
        let c = TokenCounts {
            cache_write_5m: 10,
            cache_write_1h: 10,
            cache_read: 100,
            ..TokenCounts::default()
        };
        // 20 writes * 80 + 100 reads * 80 * 0.1 = 1600 + 800.
        assert_eq!(table().estimate("claude-sonnet-5", &c).energy_uwh, 2400);
    }

    #[test]
    fn zero_usage_is_zero() {
        assert_eq!(
            table().estimate("claude-opus-5", &TokenCounts::default()),
            Footprint::default()
        );
    }

    #[test]
    fn user_file_replaces_whole_tables() {
        let dir = std::env::temp_dir().join(format!("qwea-footprint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("footprint.toml");
        std::fs::write(&path, "[family_multiplier]\nsonnet = 5.0\n").expect("write");
        let t = FootprintTable::load(FootprintTable::EMBEDDED, Some(&path)).expect("load");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        let c = TokenCounts {
            input: 1000,
            output: 400,
            ..TokenCounts::default()
        };
        assert_eq!(t.estimate("claude-sonnet-5", &c).energy_uwh, 1_200_000);
        // Whole table replaced: opus lost its multiplier and falls to default 1.0.
        assert_eq!(t.estimate("claude-opus-5", &c).energy_uwh, 240_000);
    }

    #[test]
    fn negative_coefficient_is_rejected() {
        let bad = "ml_per_wh = -1.0\n[wh_per_mtok]\ninput = 1.0\noutput = 1.0\ncache_read_factor = 0.1\n\
                   [family_multiplier]\ndefault = 1.0\n";
        assert!(FootprintTable::load(bad, None).is_err());
    }

    #[test]
    fn invalid_operator_value_names_operator_file() {
        let dir = std::env::temp_dir().join(format!("qwea-footprint-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("footprint.toml");
        std::fs::write(&path, "ml_per_wh = -1.0\n").expect("write");
        let err =
            FootprintTable::load(FootprintTable::EMBEDDED, Some(&path)).expect_err("rejected");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert_eq!(
            err.to_string(),
            format!("{}: ml_per_wh is not a non-negative number", path.display())
        );
    }
}
