/// Token usage of one request, split by billing class.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct TokenCounts {
    /// Uncached input tokens.
    pub input: u64,
    /// Tokens written to the 5 minute prompt cache.
    pub cache_write_5m: u64,
    /// Tokens written to the 1 hour prompt cache.
    pub cache_write_1h: u64,
    /// Tokens read from the prompt cache.
    pub cache_read: u64,
    /// Output tokens.
    pub output: u64,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<TokenCounts>() == 40);

impl TokenCounts {
    /// All input-side tokens: uncached, both cache writes and cache reads.
    #[must_use]
    pub fn total_input(&self) -> u64 {
        self.input
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
            .saturating_add(self.cache_read)
    }
}

#[cfg(test)]
mod test {
    use super::TokenCounts;

    #[test]
    fn total_input_sums_input_classes_only() {
        let c = TokenCounts {
            input: 1,
            cache_write_5m: 2,
            cache_write_1h: 3,
            cache_read: 4,
            output: 100,
        };
        assert_eq!(c.total_input(), 10);
    }
}
