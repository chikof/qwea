use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Account identity: the config label.
#[derive(Clone, Debug, Eq, PartialOrd, Ord)]
pub struct AccountId(Arc<str>);

impl PartialEq for AccountId {
    /// Pointer compare first: ids handed out by the pool share their `Arc`.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl Hash for AccountId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl AccountId {
    /// Wrap a config label.
    #[must_use]
    pub fn new(label: &str) -> Self {
        Self(label.into())
    }

    /// The label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
