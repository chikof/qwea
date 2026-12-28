use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::io::AsyncWriteExt as _;

use crate::own_proc;
use crate::tool::{ToolCtx, ToolOutput, approve, parse};

pub(crate) const DESCRIPTION: &str =
    "Create a file or overwrite it with the given content. Missing parent directories are created.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}"#;

#[derive(Deserialize)]
struct In {
    path: String,
    content: String,
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let path = ctx.resolve(&i.path);
    if let Some(r) = ctx.sandbox.and_then(|s| s.refusal(&path)) {
        return r;
    }
    if let Err(denied) = approve(ctx, "file changes", &format!("write {}", i.path)).await {
        return denied;
    }
    let mut file = match own_proc::open_to_change(path, true, ctx.sandbox).await {
        Ok(f) => f,
        Err(e) => return e,
    };
    let written = async {
        // Not for devices (`/dev/null`, a tty): there is nothing to cut, and `set_len` fails.
        if file.metadata().await?.is_file() {
            file.set_len(0).await?;
        }
        file.write_all(i.content.as_bytes()).await?;
        file.flush().await
    }
    .await;
    match written {
        Ok(()) => ToolOutput::ok(format!("wrote {} bytes", i.content.len())),
        Err(e) => ToolOutput::err(e.to_string()),
    }
}
