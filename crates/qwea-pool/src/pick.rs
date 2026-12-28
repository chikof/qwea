use std::time::Instant;

use crate::lease::Lease;

/// Result of `Pool::pick`.
#[derive(Debug)]
pub enum Pick {
    /// Send the request on this account.
    Ready(Lease),
    /// Every account is cooling down; the earliest one is usable again at this instant.
    WaitUntil(Instant),
    /// No account will recover without operator action (all invalid, excluded, or none configured).
    Empty,
    /// Accounts exist, but none belongs to the model's provider.
    NoProvider,
}
