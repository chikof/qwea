use std::time::Duration;

use crate::model_key::ModelKey;

/// Per-model scheduling state of one account.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelStatus {
    /// Model.
    pub model: ModelKey,
    /// Remaining fraction of the tightest known rate-limit bucket, 0.0 to 1.0.
    pub headroom: f64,
    /// Time left on a 429 cooldown, if any.
    pub cooldown: Option<Duration>,
}
