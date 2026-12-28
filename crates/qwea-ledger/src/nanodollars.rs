use std::fmt;

/// Money in billionths of a US dollar. Integer only, so sums never drift.
#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Nanodollars(pub u64);

const NANO_PER_USD: u64 = 1_000_000_000;
const NANO_PER_MICRO: u64 = 1_000;

impl fmt::Display for Nanodollars {
    /// Renders USD with 6 decimals, truncating sub-micro-dollar digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / NANO_PER_USD;
        let micro = self.0 % NANO_PER_USD / NANO_PER_MICRO;
        write!(f, "{whole}.{micro:06}")
    }
}

#[cfg(test)]
mod test {
    use super::Nanodollars;

    #[test]
    fn display_has_six_decimals_and_truncates() {
        assert_eq!(Nanodollars(0).to_string(), "0.000000");
        assert_eq!(Nanodollars(37_200_000_000).to_string(), "37.200000");
        assert_eq!(Nanodollars(1_999).to_string(), "0.000001");
        assert_eq!(Nanodollars(999).to_string(), "0.000000");
        assert_eq!(Nanodollars(u64::MAX).to_string(), "18446744073.709551");
    }
}
