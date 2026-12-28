use std::sync::Arc;

use crate::event::Event;
use crate::recorder::Recorder;

/// Takes notes of the user about how qwea behaves, also while a turn runs. They go to the
/// session log only: the model does not see them.
#[derive(Clone)]
pub struct FeedbackLog(pub(crate) Arc<Recorder>);

impl FeedbackLog {
    /// Keep `text` at this point of the session; `false` when the session is not recorded.
    #[must_use]
    pub fn add(&self, text: &str) -> bool {
        self.0.event(&Event::Feedback { text });
        self.0.enabled()
    }
}
