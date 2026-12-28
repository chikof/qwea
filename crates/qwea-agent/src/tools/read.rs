use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::fs::OpenOptions;
use tokio::io::AsyncReadExt as _;

use crate::agent_error::AgentError;
use crate::image_file::{ImageFile, format_of, prepare};
use crate::own_proc;
use crate::tool::{ToolCtx, ToolOutput, parse};
use crate::truncate::head_tail;

pub(crate) const DESCRIPTION: &str = "Read a UTF-8 text file or look at an image (PNG, JPEG, GIF, WebP). Lines come back numbered; use offset and limit for large files.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"File path, relative to the working directory or absolute."},"offset":{"type":"integer","minimum":1,"description":"First line to read (1-based)."},"limit":{"type":"integer","minimum":1,"description":"Maximum number of lines; default 2000."}},"required":["path"]}"#;

const DEFAULT_LIMIT: usize = 2000;
const MAX_OUTPUT: usize = 256 * 1024;
/// Larger files are refused instead of read into memory.
const MAX_FILE: u64 = 32 * 1024 * 1024;

#[derive(Deserialize)]
struct In {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Keep an image for the model, or say why it cannot have it.
pub(crate) async fn image(bytes: Vec<u8>, ctx: &ToolCtx<'_>) -> Result<ImageFile, String> {
    if !ctx.vision {
        return Err("this is an image, and this model cannot see images".to_owned());
    }
    let outputs = ctx.outputs.ok_or("images need a session")?;
    tokio::task::spawn_blocking(|| prepare(bytes))
        .await
        .unwrap_or_else(|e| Err(AgentError::Image(e.to_string().into())))
        .and_then(|p| outputs.image(&p))
        .map_err(|e| e.to_string())
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let mut file = match own_proc::open(&ctx.resolve(&i.path), OpenOptions::new().read(true)).await
    {
        Ok(f) => f,
        Err(e) => return e,
    };
    match file.metadata().await {
        Ok(m) if m.len() > MAX_FILE => return ToolOutput::err("file too large; use grep or bash"),
        Ok(_) => {}
        Err(e) => return ToolOutput::err(e.to_string()),
    }
    let mut bytes = Vec::new();
    if let Err(e) = file.read_to_end(&mut bytes).await {
        return ToolOutput::err(e.to_string());
    }
    if format_of(&bytes).is_some() {
        return match image(bytes, ctx).await {
            Ok(image) => ToolOutput {
                images: vec![image],
                ..ToolOutput::ok("The image:")
            },
            Err(e) => ToolOutput::err(e),
        };
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return ToolOutput::err("binary file");
    };
    if text.contains('\0') {
        return ToolOutput::err("binary file");
    }
    let first = i.offset.unwrap_or(1).max(1);
    let limit = i.limit.unwrap_or(DEFAULT_LIMIT);
    let mut out = String::new();
    for (n, line) in text.lines().enumerate().skip(first - 1).take(limit) {
        let _ = writeln!(out, "{}\t{line}", n + 1);
    }
    if out.is_empty() {
        let total = text.lines().count();
        return ToolOutput::ok(if total == 0 {
            "(empty file)".to_owned()
        } else {
            format!("(offset {first} is past the end; the file has {total} lines)")
        });
    }
    ToolOutput::ok(head_tail(&out, MAX_OUTPUT).into_owned())
}
