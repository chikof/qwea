use std::fmt::Write as _;
use std::io;
use std::path::Path;

use globset::Glob;
use regex::Regex;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::own_proc;
use crate::tool::{ToolCtx, ToolOutput, parse};

pub(crate) const DESCRIPTION: &str = "Search file contents with a regular expression. Respects .gitignore and skips hidden files. Output lines are path:line:text.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"pattern":{"type":"string","description":"Regular expression (Rust regex syntax)."},"path":{"type":"string","description":"Directory or file to search; default the working directory."},"glob":{"type":"string","description":"Only search files matching this glob, e.g. *.rs."}},"required":["pattern"]}"#;

const MAX_MATCHES: usize = 200;
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 300;

#[derive(Deserialize)]
struct In {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
}

/// What a search found.
struct Found {
    /// `path:line:text` lines.
    lines: String,
    /// The match limit cut the search short.
    more: bool,
    /// Directories or files the walk could not read.
    unreadable: usize,
}

/// Matching lines as `path:line:text`.
fn search(root: &Path, re: &Regex, glob: Option<&Glob>, shown: &dyn Fn(&Path) -> String) -> Found {
    // Not `WalkBuilder::overrides`: an override whitelist beats .gitignore and hidden rules.
    let matcher = glob.map(Glob::compile_matcher);
    let mut out = String::new();
    let mut found = 0;
    let mut unreadable = 0;
    for entry in own_proc::walker(root).build() {
        let Ok(entry) = entry else {
            unreadable += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        // A `path` that is one file has nothing to strip: match its name.
        let rel = match entry.path().strip_prefix(root) {
            Ok(r) if !r.as_os_str().is_empty() => r,
            _ => entry.path().file_name().map_or(entry.path(), Path::new),
        };
        if let Some(m) = &matcher
            && !m.is_match(rel)
        {
            continue;
        }
        if entry.metadata().is_ok_and(|m| m.len() > MAX_FILE) {
            continue;
        }
        let text = match own_proc::read_to_string(entry.path()) {
            Ok(Some(t)) => t,
            // Opened as a secret /proc file: skip.
            Ok(None) => continue,
            // Not UTF-8: a binary file, expected. NotFound: deleted since the walk saw it.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                ) =>
            {
                continue;
            }
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        for (n, line) in text.lines().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            if found == MAX_MATCHES {
                return Found {
                    lines: out,
                    more: true,
                    unreadable,
                };
            }
            found += 1;
            let line: String = line.chars().take(MAX_LINE_CHARS).collect();
            let _ = writeln!(out, "{}:{}:{line}", shown(entry.path()), n + 1);
        }
    }
    Found {
        lines: out,
        more: false,
        unreadable,
    }
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let re = match Regex::new(&i.pattern) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(format!("invalid regex: {e}")),
    };
    let glob = match i.glob.as_deref().map(Glob::new).transpose() {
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
    let found = tokio::task::spawn_blocking(move || {
        search(&root, &re, glob.as_ref(), &|p| {
            p.strip_prefix(&cwd).unwrap_or(p).display().to_string()
        })
    })
    .await;
    match found {
        Ok(f) => {
            let mut out = f.lines;
            if f.more {
                out.push_str("… more matches omitted\n");
            }
            if f.unreadable > 0 {
                let _ = writeln!(out, "… {} paths could not be read", f.unreadable);
            }
            if out.is_empty() {
                out.push_str("no matches");
            }
            ToolOutput::ok(out)
        }
        Err(e) => ToolOutput::err(format!("search failed: {e}")),
    }
}
