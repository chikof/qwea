use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::reminders::span;
use crate::tool::{ToolCtx, ToolOutput, parse};

pub(crate) const DESCRIPTION: &str = "Send yourself a message later. Use it instead of `sleep` when you have to wait for something outside this session, such as a CI run or a deployment: set it, then go on with other work or end your turn. The note arrives as a message and starts a new turn when none is running. It does not keep `bash` commands running.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"after_secs":{"type":"integer","minimum":10,"maximum":86400,"description":"Seconds from now."},"note":{"type":"string","description":"What to do then. Name the files, commands and links you need: the conversation may have been summarized by then."}},"required":["after_secs","note"]}"#;

/// Shorter ones would let the model wake itself in a tight loop.
const MIN_SECS: u64 = 10;
const MAX_SECS: u64 = 24 * 60 * 60;
const MAX_NOTE: usize = 4096;

#[derive(Deserialize)]
struct In {
    after_secs: u64,
    note: Box<str>,
}

pub(crate) fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    if !(MIN_SECS..=MAX_SECS).contains(&i.after_secs) {
        return ToolOutput::err(format!(
            "after_secs must be between {MIN_SECS} and {MAX_SECS}"
        ));
    }
    if i.note.trim().is_empty() || i.note.len() > MAX_NOTE {
        return ToolOutput::err(format!("note must have 1 to {MAX_NOTE} bytes"));
    }
    let Some(wake) = ctx.wake else {
        return ToolOutput::err("reminders are not available here");
    };
    let after = Duration::from_secs(i.after_secs);
    if !wake.reminders.add(after, i.note) {
        return ToolOutput::err("too many reminders are waiting");
    }
    ToolOutput::ok(format!("You will get the note in {}.", span(after)))
}
