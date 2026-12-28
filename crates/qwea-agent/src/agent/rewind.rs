//! Going back to before an earlier message of the user.

use super::{Agent, FAILED, REQUEST_HEAD, STOPPED, SUMMARY_HEAD, UNDONE, estimate, has_results};
use crate::agent_error::AgentError;
use crate::content_block::{ContentBlock, Message, Role};
use crate::event::Event;
use crate::jobs::is_result;
use crate::reminders::is_reminder;
use crate::snapshot::Undone;
use crate::tools::tasks;

const NO_SNAPSHOT: &str = "the files stay as they are: there is no snapshot of them";

/// A message of the user that [`Agent::rewind`] can go back to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PastPrompt {
    /// What the user wrote.
    pub text: Box<str>,
    /// From before the session was resumed: changes of files up to then cannot be taken back.
    pub resumed: bool,
}

/// What [`Agent::rewind`] did.
#[derive(Debug)]
pub struct Rewound {
    /// The message that is gone, to write it anew.
    pub text: Box<str>,
    /// It had images, which are gone too.
    pub images: bool,
    /// What happened to the files; `Err`: why they are as they were.
    pub files: Result<Undone, &'static str>,
}

/// What there is to undo when a turn of the user begins.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Mark {
    /// Entries in `undo`.
    pub(super) undo: usize,
    /// The next one had no snapshot and is gone.
    pub(super) lost: bool,
}

/// Where a turn of the user begins in the conversation.
struct Start {
    message: usize,
    /// First of its blocks: images and notes come before the text.
    first: usize,
    text: usize,
}

/// Whether the user wrote `text`, and not qwea in their place.
pub(super) fn is_typed(text: &str) -> bool {
    !(is_break(text)
        || text.starts_with(REQUEST_HEAD)
        || text.starts_with(UNDONE)
        || text.starts_with(SUMMARY_HEAD)
        || is_result(text)
        || is_reminder(text)
        || tasks::is_note(text))
}

/// Whether `text` separates the message after it from a turn that did not end well.
pub(super) fn is_break(text: &str) -> bool {
    text == STOPPED || text == FAILED
}

/// Found in the conversation each time, because compactions and other models change it.
fn starts(history: &[Message]) -> Vec<Start> {
    find(history, is_typed)
}

/// The blocks for which `begins` holds and that are not part of a running turn.
fn find(history: &[Message], begins: fn(&str) -> bool) -> Vec<Start> {
    let mut all = Vec::new();
    for (message, m) in history.iter().enumerate() {
        if m.role != Role::User {
            continue;
        }
        let mut first = 0;
        if has_results(m) {
            // What the user says in the middle of a turn comes with results, and so does the
            // next message after a turn that was stopped or failed.
            let Some(at) = m.content.iter().position(|b| is_break(text_of(b))) else {
                continue;
            };
            let image = |b: &&ContentBlock| matches!(b, ContentBlock::Image { .. });
            first = at - m.content[..at].iter().rev().take_while(image).count();
        }
        for (i, b) in m.content.iter().enumerate().skip(first) {
            match b {
                ContentBlock::Text { text } if begins(text) => {
                    all.push(Start {
                        message,
                        first,
                        text: i,
                    });
                    first = i + 1;
                }
                // These stay with what is before.
                ContentBlock::Text { text }
                    if text.starts_with(SUMMARY_HEAD)
                        || text.starts_with(REQUEST_HEAD)
                        || tasks::is_note(text) =>
                {
                    first = i + 1;
                }
                _ => {}
            }
        }
    }
    all
}

/// How many messages there are to go back to.
pub(super) fn count(history: &[Message]) -> usize {
    starts(history).len()
}

/// What the last turn in `history` is about: a message of the user or a reminder.
pub(super) fn request(history: &[Message]) -> Option<&str> {
    let start = find(history, |t| is_typed(t) || is_reminder(t)).pop()?;
    Some(text_of(&history[start.message].content[start.text]))
}

fn text_of(b: &ContentBlock) -> &str {
    match b {
        ContentBlock::Text { text } => text,
        _ => "",
    }
}

impl Agent {
    /// What the user wrote since the last compaction, the oldest first.
    #[must_use]
    pub fn prompts(&self) -> Vec<PastPrompt> {
        let starts = starts(&self.history);
        let resumed = starts.len().saturating_sub(self.marks.len());
        let prompt = |(i, s): (usize, &Start)| PastPrompt {
            text: text_of(&self.history[s.message].content[s.text]).into(),
            resumed: i < resumed,
        };
        starts.iter().enumerate().map(prompt).collect()
    }

    /// Take the conversation back to before message `index` of [`Agent::prompts`], and the files
    /// to what they were then, as far as there are snapshots. The session log keeps what is
    /// dropped.
    ///
    /// # Errors
    /// [`AgentError::Undo`] when there is no such message or git fails; nothing is changed in the
    /// conversation then.
    pub async fn rewind(&mut self, index: usize) -> Result<Rewound, AgentError> {
        let failed = |e: &str| AgentError::Undo(e.into());
        let starts = starts(&self.history);
        let Some(start) = starts.get(index) else {
            return Err(failed("there is no such message"));
        };
        // The marks are those of the last turns.
        let mark = self.marks.len().checked_sub(starts.len() - index);
        let Mark { undo, lost } = mark.map_or(self.before, |m| self.marks[m]);
        let files = match (self.snapshots.clone(), self.undo.get(undo)) {
            (None, _) => Err("the files stay as they are: this is no git repository"),
            _ if lost => Err(NO_SNAPSHOT),
            (_, None) => Ok(Undone::default()),
            (_, Some(None)) => Err(NO_SNAPSHOT),
            (Some(s), Some(Some(then))) => {
                let then = then.clone();
                let done = tokio::task::spawn_blocking(move || s.restore(&then)).await;
                let done = done.unwrap_or_else(|e| Err(e.to_string()));
                Ok(done.map_err(|e| failed(&e))?)
            }
        };
        self.undo.truncate(undo);
        self.marks.truncate(mark.unwrap_or(0));
        if files.is_err() {
            // What these messages would need is gone with the turns after them.
            let marks = self.marks.iter_mut().chain([&mut self.before]);
            marks.filter(|m| m.undo == undo).for_each(|m| m.lost = true);
        }
        let gone = self.history[start.message].content.split_off(start.first);
        let keep = start.message + usize::from(start.first > 0);
        let dropped = self.history.split_off(keep);
        let images = |b: &ContentBlock| matches!(b, ContentBlock::Image { .. });
        let own = start.text - start.first;
        let undone = |t: &&str| t.starts_with(UNDONE);
        let later = gone[own..].iter();
        let later = later.chain(dropped.iter().flat_map(|m| &m.content));
        let later = later.map(text_of).filter(undone);
        let notes = gone[..own].iter().map(text_of).filter(|t| !t.is_empty());
        // The first tell what happened before the message. An undo after it can be about what is
        // still in the conversation, and a command may have ended meanwhile.
        let notes: Vec<_> = notes.chain(later).map(Into::into).collect();
        self.notes.retain(|n| n.starts_with(UNDONE) || is_result(n));
        self.notes.splice(0..0, notes);
        // A turn that was stopped is gone, or its note is among those.
        self.in_turn = false;
        self.used = estimate(&self.history);
        self.logged = self.history.len();
        self.logged_blocks = self.history.last().map_or(0, |m| m.content.len());
        self.recorder.event(&Event::Compact {
            model: &self.model,
            ms: 0,
            before: self.used,
            tokens: crate::TokenCounts::default().into(),
            rewound: true,
            history: &self.history,
        });
        Ok(Rewound {
            text: text_of(&gone[own]).into(),
            images: gone[..own].iter().any(images),
            files,
        })
    }
}

#[cfg(test)]
mod test {
    use super::{FAILED, count, request};
    use crate::content_block::{ContentBlock, Message, Role, ToolContent};

    fn text(t: &str) -> ContentBlock {
        ContentBlock::Text { text: t.into() }
    }

    fn user(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::User,
            content,
        }
    }

    fn result() -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: "1".into(),
            content: ToolContent {
                text: "x".into(),
                images: Vec::new().into(),
            },
            is_error: false,
        }
    }

    #[test]
    fn a_reminder_is_a_request_but_no_message_to_go_back_to() {
        let note = "[Reminder you set 5 min ago] look";
        let mut history = vec![user(vec![text("one")]), user(vec![text(note)])];
        assert_eq!((request(&history), count(&history)), (Some(note), 1));
        // Said in the middle of the turn.
        history.push(user(vec![result(), text("faster")]));
        assert_eq!((request(&history), count(&history)), (Some(note), 1));
        assert_eq!(request(&history[2..]), None);
        history[2] = user(vec![result(), text("faster"), text(FAILED), text("two")]);
        assert_eq!((request(&history[2..]), count(&history)), (Some("two"), 2));
    }
}
