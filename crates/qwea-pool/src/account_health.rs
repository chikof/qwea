use std::time::Duration;

/// Account-wide health as shown by `Pool::status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountHealth {
    /// Usable.
    Active,
    /// Out until the spend cap lifts.
    SpendCapped {
        /// Time remaining.
        retry_in: Duration,
    },
    /// Rejected credentials; needs operator action.
    Invalid,
}
