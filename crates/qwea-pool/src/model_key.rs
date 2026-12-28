use std::fmt;
use std::sync::Arc;

/// Model id with a trailing `-YYYYMMDD` snapshot date stripped.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelKey(Arc<str>);

impl ModelKey {
    /// Normalize a model id: `claude-haiku-4-5-20251001` becomes `claude-haiku-4-5`.
    #[must_use]
    pub fn new(model: &str) -> Self {
        let stripped = model
            .rsplit_once('-')
            .filter(|(head, tail)| {
                !head.is_empty() && tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit())
            })
            .map_or(model, |(head, _)| head);
        Self(stripped.into())
    }

    /// The normalized id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod test {
    use super::ModelKey;

    #[test]
    fn strips_trailing_date_only() {
        assert_eq!(
            ModelKey::new("claude-haiku-4-5-20251001").as_str(),
            "claude-haiku-4-5"
        );
        assert_eq!(ModelKey::new("claude-opus-4-1").as_str(), "claude-opus-4-1");
        assert_eq!(
            ModelKey::new("claude-x-2025100").as_str(),
            "claude-x-2025100"
        );
        assert_eq!(
            ModelKey::new("claude-x-2025100a").as_str(),
            "claude-x-2025100a"
        );
        assert_eq!(ModelKey::new("-20251001").as_str(), "-20251001");
        assert_eq!(ModelKey::new("20251001").as_str(), "20251001");
    }
}
