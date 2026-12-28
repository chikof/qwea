use std::sync::{Arc, Mutex};

/// Messages the user sends while a turn runs. The agent takes them with the next tool results;
/// what is left when the turn ends is for the caller. Clones share the messages.
#[derive(Clone, Debug, Default)]
pub struct Inbox(Arc<Mutex<Vec<Box<str>>>>);

impl Inbox {
    /// Leave a message.
    pub fn push(&self, text: Box<str>) {
        if let Ok(mut m) = self.0.lock() {
            m.push(text);
        }
    }

    /// Take all messages, oldest first.
    #[must_use]
    pub fn take(&self) -> Vec<Box<str>> {
        self.0
            .lock()
            .map(|mut m| std::mem::take(&mut *m))
            .unwrap_or_default()
    }
}
