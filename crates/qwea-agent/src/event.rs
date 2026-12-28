use std::path::Path;

use qwea_wire::TokenCounts;
use serde::{Deserialize, Serialize};

use crate::agent_error::AgentError;
use crate::content_block::Message;

/// What the agent did, logged between the messages of a session. Resuming skips these lines,
/// except [`Event::Compact`] and, for the UI, those of sub-agents.
///
/// A start without its end means the step was interrupted: Ctrl-C, a signal or a crash. Costs
/// are not stored, because prices change; they follow from `model` and the tokens.
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event<'a> {
    /// The setup of the turns that follow; written again when it changes.
    Config {
        /// qwea version.
        version: &'static str,
        /// Hash of everything the harness sends besides the conversation, see `Agent::profile`.
        profile: &'a str,
        model: &'a str,
        mode: String,
        styles: String,
        approval: &'static str,
        cwd: &'a Path,
        /// Hash of the user's and the project's instructions and skills; absent without any.
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    TurnStart,
    /// A model call that answered, retries included.
    Call {
        ms: u64,
        stop: Option<&'a str>,
        tokens: Tokens,
    },
    /// The conversation was replaced by a summary; the lines before this one keep the original.
    Compact {
        /// The one that goes on with `history`.
        model: &'a str,
        ms: u64,
        /// Tokens in the context before, partly estimated.
        before: u64,
        /// What the summary cost.
        tokens: Tokens,
        /// No summary: the user went back to an earlier point.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        rewound: bool,
        /// The whole conversation from here on: resuming starts at this line.
        history: &'a [Message],
    },
    ToolStart {
        id: &'a str,
        name: &'a str,
    },
    ToolEnd {
        id: &'a str,
        /// Whole duration, `ask_ms` included.
        ms: u64,
        /// How long the approval question was open; absent when nothing was asked.
        #[serde(skip_serializing_if = "Option::is_none")]
        ask_ms: Option<u64>,
        denied: bool,
        error: bool,
        /// Exit code of a shell command.
        #[serde(skip_serializing_if = "Option::is_none")]
        exit: Option<i32>,
        /// Size of the result the model got.
        bytes: usize,
        /// What a sub-agent used.
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens: Option<Tokens>,
        /// Session of the sub-agent, in `workers` in the directory of this one.
        #[serde(skip_serializing_if = "Option::is_none")]
        session: Option<&'a str>,
    },
    /// A sub-agent got its task. It may wait for a free slot.
    WorkerStart {
        /// Its number, counted from when qwea started.
        worker: u32,
        title: &'a str,
        task: &'a str,
        model: &'a str,
        /// Context window of the model, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        window: Option<u64>,
    },
    /// A sub-agent begins to work.
    WorkerRun {
        worker: u32,
        /// As in `ToolEnd`; absent when it could not be created.
        #[serde(skip_serializing_if = "Option::is_none")]
        session: Option<&'a str>,
    },
    WorkerEnd {
        worker: u32,
        /// Without the wait for a slot.
        ms: u64,
        /// Tokens in its context at the end.
        context: u64,
        /// What `claude` says its run cost, in US dollars.
        #[serde(skip_serializing_if = "Option::is_none")]
        usd: Option<f64>,
        /// First line of why it failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
    TurnEnd {
        /// As shown to the user; a server's message can quote the request.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// What the user noted about how qwea behaves. The model does not see it.
    Feedback {
        text: &'a str,
    },
}

impl Event<'_> {
    pub(crate) fn turn_end<T>(result: &Result<T, AgentError>) -> Self {
        Self::TurnEnd {
            error: result.as_ref().err().map(ToString::to_string),
        }
    }
}

/// [`TokenCounts`] in the log.
#[derive(Serialize, Deserialize)]
pub(crate) struct Tokens {
    input: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cache_read: u64,
    output: u64,
}

impl From<Tokens> for TokenCounts {
    fn from(t: Tokens) -> Self {
        Self {
            input: t.input,
            cache_write_5m: t.cache_write_5m,
            cache_write_1h: t.cache_write_1h,
            cache_read: t.cache_read,
            output: t.output,
        }
    }
}

impl From<TokenCounts> for Tokens {
    fn from(c: TokenCounts) -> Self {
        Self {
            input: c.input,
            cache_write_5m: c.cache_write_5m,
            cache_write_1h: c.cache_write_1h,
            cache_read: c.cache_read,
            output: c.output,
        }
    }
}
