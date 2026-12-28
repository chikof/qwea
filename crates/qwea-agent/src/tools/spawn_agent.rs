use serde::Deserialize;
use serde_json::value::RawValue;

use crate::tool::{ToolCtx, ToolOutput, parse};
use crate::worker::Backend;

pub(crate) const DESCRIPTION: &str = "Start a sub-agent on a self-contained task and wait for its final report. Call it several times in one message to run sub-agents in parallel. The sub-agent sees nothing of this conversation.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"title":{"type":"string","description":"The job in 2 to 5 words, shown to the user."},"task":{"type":"string","description":"Complete instructions: files, goal, how to verify."},"backend":{"type":"string","enum":["native","claude-code"],"description":"Default native."},"model":{"type":"string"}},"required":["title","task"]}"#;

#[derive(Deserialize)]
struct In {
    title: Option<String>,
    task: String,
    #[serde(default)]
    backend: Backend,
    model: Option<String>,
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    match ctx.workers {
        Some(w) => {
            let title = i.title.as_deref();
            w.run(title, &i.task, i.backend, i.model.as_deref()).await
        }
        None => ToolOutput::err("spawn_agent unavailable"),
    }
}
