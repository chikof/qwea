use std::path::Path;

use globset::Glob;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::own_proc;
use crate::tool::{ToolCtx, ToolOutput, parse};

pub(crate) const DESCRIPTION: &str = "Find files whose path (relative to `path`) matches a glob such as **/*.rs. Respects .gitignore and skips hidden files.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Glob, e.g. src/**/*.rs."},"path":{"type":"string","description":"Directory to search; default the working directory."}},"required":["pattern"]}"#;

const MAX_FILES: usize = 500;

#[derive(Deserialize)]
struct In {
    pattern: String,
    path: Option<String>,
}

/// Sorted matching paths, and how many entries the walk could not read.
fn find(root: &Path, cwd: &Path, glob: &Glob) -> (Vec<String>, usize) {
    let matcher = glob.compile_matcher();
    let mut found = Vec::new();
    let mut unreadable = 0;
    for entry in own_proc::walker(root).build() {
        let Ok(e) = entry else {
            unreadable += 1;
            continue;
        };
        if e.file_type().is_some_and(|t| t.is_file())
            && matcher.is_match(e.path().strip_prefix(root).unwrap_or(e.path()))
        {
            found.push(
                e.path()
                    .strip_prefix(cwd)
                    .unwrap_or(e.path())
                    .display()
                    .to_string(),
            );
        }
    }
    found.sort_unstable();
    (found, unreadable)
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let glob = match Glob::new(&i.pattern) {
        Ok(g) => g,
        Err(e) => return ToolOutput::err(format!("invalid glob: {e}")),
    };
    let root = ctx.resolve(i.path.as_deref().unwrap_or("."));
    if let Some(refused) = own_proc::refusal(&root) {
        return refused;
    }
    if let Err(e) = tokio::fs::metadata(&root).await {
        return ToolOutput::err(format!("{}: {e}", i.path.as_deref().unwrap_or(".")));
    }
    let cwd = ctx.cwd.to_path_buf();
    let found = tokio::task::spawn_blocking(move || find(&root, &cwd, &glob)).await;
    match found {
        Ok((found, unreadable)) => {
            let mut out = if found.is_empty() {
                "no files".to_owned()
            } else {
                found[..found.len().min(MAX_FILES)].join("\n")
            };
            if found.len() > MAX_FILES {
                out.push_str(&format!("\n… {} more", found.len() - MAX_FILES));
            }
            if unreadable > 0 {
                out.push_str(&format!("\n… {unreadable} paths could not be read"));
            }
            ToolOutput::ok(out)
        }
        Err(e) => ToolOutput::err(format!("search failed: {e}")),
    }
}
