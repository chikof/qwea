use std::io::SeekFrom;

use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

use crate::own_proc;
use crate::tool::{ToolCtx, ToolOutput, approve, parse};

pub(crate) const DESCRIPTION: &str = "Replace old_string with new_string in a file. old_string must match exactly once unless replace_all is set.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"old_string":{"type":"string","description":"Exact text to replace, with enough context to be unique."},"new_string":{"type":"string"},"replace_all":{"type":"boolean","description":"Replace every occurrence."}},"required":["path","old_string","new_string"]}"#;

#[derive(Deserialize)]
struct In {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    if i.old_string.is_empty() {
        return ToolOutput::err("old_string is empty");
    }
    if i.old_string == i.new_string {
        return ToolOutput::err("old_string and new_string are the same");
    }
    let path = ctx.resolve(&i.path);
    if let Some(r) = ctx.sandbox.and_then(|s| s.refusal(&path)) {
        return r;
    }
    if let Err(denied) = approve(ctx, "file changes", &format!("edit {}", i.path)).await {
        return denied;
    }
    let mut file = match own_proc::open_to_change(path, false, ctx.sandbox).await {
        Ok(f) => f,
        Err(e) => return e,
    };
    let mut text = String::new();
    if let Err(e) = file.read_to_string(&mut text).await {
        return ToolOutput::err(e.to_string());
    }
    let n = text.matches(&*i.old_string).count();
    match n {
        0 => return ToolOutput::err("old_string not found"),
        1 => {}
        _ if i.replace_all => {}
        _ => {
            return ToolOutput::err(format!(
                "old_string matches {n} times; add context or set replace_all"
            ));
        }
    }
    let new = text.replace(&*i.old_string, &i.new_string);
    // Through the handle that was checked, not by path again.
    let written = async {
        file.set_len(0).await?;
        file.seek(SeekFrom::Start(0)).await?;
        file.write_all(new.as_bytes()).await?;
        file.flush().await
    }
    .await;
    match written {
        Ok(()) => ToolOutput::ok(format!("replaced {n} occurrence(s)")),
        Err(e) => ToolOutput::err(e.to_string()),
    }
}
