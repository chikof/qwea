//! The model's list of what it has to do. Nothing keeps it but the conversation: the last list
//! there is the current one, so it is right after a resume, and a compaction carries it over.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::content_block::{ContentBlock, Message, Role};
use crate::sink::UiEvent;
use crate::tool::{Tool, ToolCtx, ToolOutput, parse};

pub(crate) const DESCRIPTION: &str = "Keep a list of the steps of your work. The user sees it, and you keep it when the conversation is summarized. Use it for work with three or more steps, not for less. Send the whole list each time: when you begin, when a step is completed or another one starts, and when the plan changes. Mark a step completed only when it is.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"tasks":{"type":"array","maxItems":50,"items":{"type":"object","properties":{"text":{"type":"string","description":"The step in a few words."},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["text","status"]}}},"required":["tasks"]}"#;

/// Start of the block that carries the list over a compaction.
const HEAD: &str = "[Your task list]";
const MAX_TASKS: usize = 50;
const MAX_TEXT: usize = 500;

/// How far a [`Task`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Not begun.
    Pending,
    /// Being worked on.
    InProgress,
    /// Done.
    Completed,
}

impl TaskStatus {
    fn mark(self) -> &'static str {
        match self {
            Self::Pending => "- [ ] ",
            Self::InProgress => "- [>] ",
            Self::Completed => "- [x] ",
        }
    }
}

/// One step of the model's work.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Task {
    /// What to do, on one line.
    pub text: Box<str>,
    /// How far it is.
    pub status: TaskStatus,
}

#[derive(Deserialize)]
struct In {
    tasks: Vec<Task>,
}

fn read(input: &RawValue) -> Result<Vec<Task>, ToolOutput> {
    let mut tasks = parse::<In>(input)?.tasks;
    if tasks.len() > MAX_TASKS {
        return Err(ToolOutput::err(format!("at most {MAX_TASKS} tasks")));
    }
    for t in &mut tasks {
        t.text = t
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .into();
        if t.text.is_empty() || t.text.len() > MAX_TEXT {
            return Err(ToolOutput::err(format!(
                "the text of a task must have 1 to {MAX_TEXT} bytes"
            )));
        }
    }
    Ok(tasks)
}

fn done(tasks: &[Task]) -> usize {
    let done = |t: &&Task| t.status == TaskStatus::Completed;
    tasks.iter().filter(done).count()
}

/// The step in work, for a line about the call.
pub(crate) fn current(input: &RawValue) -> Option<String> {
    let tasks = read(input).ok()?;
    let mut active = tasks.iter().filter(|t| t.status == TaskStatus::InProgress);
    Some(active.next()?.text.to_string())
}

pub(crate) fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let tasks = match read(input) {
        Ok(tasks) => tasks,
        Err(e) => return e,
    };
    let out = ToolOutput::ok(format!("{} of {} completed", done(&tasks), tasks.len()));
    if !ctx.sink.of_worker() {
        ctx.sink.send(UiEvent::Tasks(tasks));
    }
    out
}

/// The list as it is at the end of `history`; empty without one.
pub(crate) fn last(history: &[Message]) -> Vec<Task> {
    let mut blocks = history
        .iter()
        .rev()
        .flat_map(|m| m.content.iter().rev().map(|b| (m.role, b)));
    let found = blocks.find_map(|(role, b)| match b {
        ContentBlock::ToolUse { name, input, .. } if **name == *Tool::Tasks.name() => {
            read(input).ok()
        }
        ContentBlock::Text { text } if role == Role::User && is_note(text) => Some(unwrite(text)),
        _ => None,
    });
    found.unwrap_or_default()
}

/// Whether `text` was written by [`note`].
pub(crate) fn is_note(text: &str) -> bool {
    text.starts_with(HEAD)
}

/// What replaces the calls that a compaction removes; `None` when nothing is left to do.
pub(crate) fn note(history: &[Message]) -> Option<String> {
    let tasks = last(history);
    if done(&tasks) == tasks.len() {
        return None;
    }
    let mut out = HEAD.to_owned();
    for t in tasks {
        let _ = write!(out, "\n{}{}", t.status.mark(), t.text);
    }
    Some(out)
}

fn unwrite(note: &str) -> Vec<Task> {
    use TaskStatus::{Completed, InProgress, Pending};
    let task = |line: &str| {
        [Pending, InProgress, Completed].into_iter().find_map(|s| {
            Some(Task {
                text: line.strip_prefix(s.mark())?.into(),
                status: s,
            })
        })
    };
    note.lines().filter_map(task).collect()
}

#[cfg(test)]
mod test {
    use serde_json::value::RawValue;

    use super::{Task, TaskStatus, current, last, note};
    use crate::content_block::{ContentBlock, Message, Role};

    fn call(input: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "1".into(),
                name: "tasks".into(),
                input: RawValue::from_string(input.to_owned()).expect("json"),
            }],
        }
    }

    #[test]
    fn the_last_valid_list_counts_and_survives_a_summary() {
        let list = r#"{"tasks":[{"text":"read\n it","status":"completed"},{"text":"fix - [x] it","status":"in_progress"},{"text":"test","status":"pending"}]}"#;
        let task = |text: &str, status| Task {
            text: text.into(),
            status,
        };
        let want = vec![
            task("read it", TaskStatus::Completed),
            task("fix - [x] it", TaskStatus::InProgress),
            task("test", TaskStatus::Pending),
        ];
        let mut history = vec![
            call(r#"{"tasks":[]}"#),
            call(list),
            call(r#"{"tasks":[{"text":" ","status":"pending"}]}"#),
        ];
        assert_eq!(last(&history), want);
        let text = note(&history).expect("open tasks").into();
        history = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text }],
        }];
        assert_eq!(last(&history), want);
        let input = RawValue::from_string(list.to_owned()).expect("json");
        assert_eq!(current(&input).as_deref(), Some("fix - [x] it"));
        history.push(call(r#"{"tasks":[{"text":"a","status":"completed"}]}"#));
        assert_eq!(note(&history), None);
        assert_eq!(note(&[]), None);
    }
}
