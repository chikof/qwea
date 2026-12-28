use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use qwea_wire::TokenCounts;

use crate::approval::{Approval, visible};
use crate::image_file::ImageFile;
use crate::jobs::Wake;
use crate::outputs::Outputs;
use crate::profile::{BashLimits, Profile};
use crate::request::ToolDef;
use crate::sandbox::Sandbox;
use crate::sink::Sink;
use crate::tools::{bash, edit, glob, grep, read, remind, spawn_agent, tasks, web_fetch, write};
use crate::worker::Workers;

/// A tool the model can call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    /// Read a text file.
    Read,
    /// Create or overwrite a file.
    Write,
    /// Replace text in a file.
    Edit,
    /// Run a shell command.
    Bash,
    /// Search file contents.
    Grep,
    /// Find files by name.
    Glob,
    /// Run a sub-agent on a task.
    SpawnAgent,
    /// Get a note back at a later time.
    Remind,
    /// Open a web page.
    WebFetch,
    /// Keep a list of the steps.
    Tasks,
}

/// How an approval question went.
pub(crate) struct Asked {
    pub(crate) wait: Duration,
    pub(crate) denied: bool,
}

/// What one tool call needs from the agent.
pub(crate) struct ToolCtx<'a> {
    pub(crate) cwd: &'a Path,
    pub(crate) approval: Approval,
    /// Where progress and approval questions go; tells parallel workers apart.
    pub(crate) sink: &'a Sink,
    /// `None` for sub-agents: they cannot spawn.
    pub(crate) workers: Option<&'a Workers>,
    /// Filled in by [`approve`], for the session log.
    pub(crate) asked: OnceLock<Asked>,
    /// Where long command output is kept whole; `None` without a session.
    pub(crate) outputs: Option<&'a Arc<Outputs>>,
    /// Limits where files can be changed; `None` for no limit.
    pub(crate) sandbox: Option<&'a Sandbox>,
    /// Bytes the result may have; the rest is cut from its middle.
    pub(crate) budget: usize,
    /// The model can see images.
    pub(crate) vision: bool,
    pub(crate) bash: BashLimits,
    /// `None` where nothing can wake the agent between turns.
    pub(crate) wake: Option<&'a Wake>,
}

impl ToolCtx<'_> {
    /// `path` as the model wrote it, relative to the working directory.
    pub(crate) fn resolve(&self, path: &str) -> PathBuf {
        self.cwd.join(path)
    }
}

/// The text the model gets back.
pub(crate) struct ToolOutput {
    pub(crate) content: Box<str>,
    pub(crate) images: Vec<ImageFile>,
    pub(crate) is_error: bool,
    /// Model tokens the tool itself used (workers).
    pub(crate) counts: TokenCounts,
    /// Exit code of a shell command that ran to its end.
    pub(crate) exit: Option<i32>,
    /// Session of the sub-agent that did it.
    pub(crate) session: Option<Box<str>>,
}

impl ToolOutput {
    pub(crate) fn ok(content: impl Into<Box<str>>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            is_error: false,
            counts: TokenCounts::default(),
            exit: None,
            session: None,
        }
    }

    pub(crate) fn err(content: impl Into<Box<str>>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            is_error: true,
            counts: TokenCounts::default(),
            exit: None,
            session: None,
        }
    }
}

/// Decode a tool input, or the error result to send back.
pub(crate) fn parse<T: DeserializeOwned>(input: &RawValue) -> Result<T, ToolOutput> {
    serde_json::from_str(input.get()).map_err(|e| ToolOutput::err(format!("invalid input: {e}")))
}

/// Ask for approval; the error is the denial result. `kind`: see [`crate::UiEvent::Ask`].
pub(crate) async fn approve(ctx: &ToolCtx<'_>, kind: &str, what: &str) -> Result<(), ToolOutput> {
    let start = Instant::now();
    let answer = ctx.approval.allow(kind, what, ctx.sink).await;
    if ctx.approval != Approval::Yes {
        // Each tool asks at most once.
        let _ = ctx.asked.set(Asked {
            wait: start.elapsed(),
            denied: answer.is_err(),
        });
    }
    answer.map_err(ToolOutput::err)
}

impl Tool {
    /// The name the model calls it by.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Bash => "bash",
            Self::Grep => "grep",
            Self::Glob => "glob",
            Self::SpawnAgent => "spawn_agent",
            Self::Remind => "remind",
            Self::WebFetch => "web_fetch",
            Self::Tasks => "tasks",
        }
    }

    pub(crate) fn by_name(name: &str) -> Option<Self> {
        const ALL: [Tool; 10] = [
            Tool::Read,
            Tool::Write,
            Tool::Edit,
            Tool::Bash,
            Tool::Grep,
            Tool::Glob,
            Tool::SpawnAgent,
            Tool::Remind,
            Tool::WebFetch,
            Tool::Tasks,
        ];
        ALL.into_iter().find(|t| t.name() == name)
    }

    /// Whether a call can change files.
    pub(crate) fn changes_files(self) -> bool {
        match self {
            Self::Write | Self::Edit | Self::Bash | Self::SpawnAgent => true,
            Self::Read | Self::Grep | Self::Glob | Self::Remind | Self::WebFetch | Self::Tasks => {
                false
            }
        }
    }

    /// Name, description (the profile's, if it has one) and input schema for the request.
    pub(crate) fn def(self, profile: &Profile) -> ToolDef {
        let (description, schema) = match self {
            Self::Read => (read::DESCRIPTION, read::SCHEMA),
            Self::Write => (write::DESCRIPTION, write::SCHEMA),
            Self::Edit => (edit::DESCRIPTION, edit::SCHEMA),
            Self::Bash => (bash::DESCRIPTION, bash::SCHEMA),
            Self::Grep => (grep::DESCRIPTION, grep::SCHEMA),
            Self::Glob => (glob::DESCRIPTION, glob::SCHEMA),
            Self::SpawnAgent => (spawn_agent::DESCRIPTION, spawn_agent::SCHEMA),
            Self::Remind => (remind::DESCRIPTION, remind::SCHEMA),
            Self::WebFetch => (web_fetch::DESCRIPTION, web_fetch::SCHEMA),
            Self::Tasks => (tasks::DESCRIPTION, tasks::SCHEMA),
        };
        ToolDef {
            name: self.name().into(),
            description: match profile.tools.get(self.name()) {
                Some(d) => Cow::Owned(d.to_string()),
                None => Cow::Borrowed(description),
            },
            input_schema: RawValue::from_string(schema.to_owned()).expect("schema is valid JSON"),
        }
    }

    /// Run the tool. Failures are results, not errors: the model reads them and adapts.
    pub(crate) async fn run(self, input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
        match self {
            Self::Read => read::run(input, ctx).await,
            Self::Write => write::run(input, ctx).await,
            Self::Edit => edit::run(input, ctx).await,
            Self::Bash => bash::run(input, ctx).await,
            Self::Grep => grep::run(input, ctx).await,
            Self::Glob => glob::run(input, ctx).await,
            Self::SpawnAgent => spawn_agent::run(input, ctx).await,
            Self::Remind => remind::run(input, ctx),
            Self::WebFetch => web_fetch::run(input, ctx).await,
            Self::Tasks => tasks::run(input, ctx),
        }
    }
}

/// First 80 characters of what matters in the input of the tool `name`, on one line, with invisible
/// characters escaped: under `--yes` this line is all the user sees of a call.
pub(crate) fn summary(name: &str, input: &RawValue) -> String {
    #[derive(Deserialize)]
    struct Hint {
        path: Option<String>,
        /// What Claude Code's tools say.
        file_path: Option<String>,
        command: Option<String>,
        pattern: Option<String>,
        url: Option<String>,
        title: Option<String>,
        task: Option<String>,
        note: Option<String>,
    }
    let Ok(h) = serde_json::from_str::<Hint>(input.get()) else {
        return String::new();
    };
    // The title alone could hide what the task says.
    let task = match (h.title, h.task) {
        (Some(title), Some(task)) => Some(format!("{title}: {task}")),
        (title, task) => title.or(task),
    };
    let path = h.path.or(h.file_path);
    // These take any other field too, which must not hide what they do.
    let hint = match name {
        "bash" => h.command,
        "web_fetch" => h.url,
        "tasks" => tasks::current(input),
        _ => path
            .or(h.command)
            .or(h.pattern)
            .or(h.url)
            .or(task)
            .or(h.note),
    };
    brief(&hint.unwrap_or_default())
}

/// First 80 characters of `text`, as [`summary`] shows them.
pub(crate) fn brief(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(80)
        .collect();
    visible(&line).chars().take(80).collect()
}

#[cfg(test)]
mod test {
    use serde_json::value::RawValue;

    use super::{Tool, summary};
    use crate::profile::Profile;

    const ALL: [Tool; 10] = [
        Tool::Read,
        Tool::Write,
        Tool::Edit,
        Tool::Bash,
        Tool::Grep,
        Tool::Glob,
        Tool::SpawnAgent,
        Tool::Remind,
        Tool::WebFetch,
        Tool::Tasks,
    ];

    #[test]
    fn schemas_are_json_objects() {
        for t in ALL {
            let d = t.def(&Profile::default());
            let v: serde_json::Value = serde_json::from_str(d.input_schema.get()).expect("json");
            assert_eq!(v["type"], "object", "{}", t.name());
            assert!(!d.description.is_empty());
        }
    }

    #[test]
    fn summary_picks_the_first_hint_and_cuts() {
        let raw = |s: &str| RawValue::from_string(s.to_owned()).expect("json");
        assert_eq!(
            summary("bash", &raw(r#"{"path":"b","command":"ls\n-l","x":1}"#)),
            "ls -l"
        );
        assert_eq!(summary("grep", &raw(r#"{"pattern":"a","path":"b"}"#)), "b");
        let long = format!(r#"{{"path":"{}"}}"#, "é".repeat(200));
        assert_eq!(summary("read", &raw(&long)).chars().count(), 80);
        assert_eq!(summary("read", &raw("[]")), "");
        assert_eq!(
            summary("bash", &raw(r#"{"command":"push ma\u200bin"}"#)),
            "push ma\\u{200b}in"
        );
    }
}
