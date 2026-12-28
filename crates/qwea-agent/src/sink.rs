use std::io::Write as _;

use crate::step::Detail;

/// Something worth showing the user while a turn runs.
#[derive(Clone, Copy, Debug)]
pub enum AgentEvent<'a> {
    /// A piece of the answer.
    TextDelta(&'a str),
    /// A piece of the model's reasoning.
    ThinkingDelta(&'a str),
    /// A tool call begins.
    ToolStart {
        /// The call's id.
        id: &'a str,
        /// Tool name.
        name: &'a str,
        /// Short description of the input.
        summary: &'a str,
    },
    /// A tool call ended.
    ToolEnd {
        /// The call's id.
        id: &'a str,
        /// Tool name.
        name: &'a str,
        /// The call failed.
        is_error: bool,
        /// Milliseconds it ran, without the wait for an approval; `None` in a resumed session.
        ms: Option<u64>,
        /// The result in a few words.
        note: &'a str,
        /// Lines that say more.
        detail: &'a [Detail],
    },
    /// The conversation is being replaced by a summary.
    Compacting,
    /// Something went wrong that does not stop the turn.
    Warning(&'a str),
    /// A request failed before any answer byte and is sent again.
    Retry {
        /// Seconds until the next attempt.
        wait_secs: u64,
        /// Why.
        reason: &'a str,
    },
}

/// An event for a full-screen UI: owned, tagged with the worker that produced it.
#[derive(Debug)]
pub enum UiEvent {
    /// An earlier user message of a resumed session.
    Prompt(Box<str>),
    /// An image the user attached or a tool of the main agent returned.
    Image(crate::image_file::ImageFile),
    /// A piece of the main agent's answer.
    Text(Box<str>),
    /// The main agent is reasoning.
    Thinking,
    /// A tool call of the main agent begins.
    Step {
        /// The call's id.
        id: Box<str>,
        /// Tool name.
        name: Box<str>,
        /// Short description of the input.
        what: Box<str>,
    },
    /// A tool call of the main agent ended.
    StepEnd {
        /// The call's id.
        id: Box<str>,
        /// The call failed.
        is_error: bool,
        /// Milliseconds it ran; `None` in a resumed session.
        ms: Option<u64>,
        /// The result in a few words.
        note: Box<str>,
        /// Lines that say more.
        detail: Box<[Detail]>,
    },
    /// A progress line, as [`Sink::Terminal`] would print it, without prefix or newline.
    Line {
        /// The worker that produced it (`None`: the main agent).
        worker: Option<u32>,
        /// The line.
        line: Box<str>,
    },
    /// A `Text`, `Thinking`, `Step` or `StepEnd` of a worker instead of the main agent.
    Worker {
        /// The worker's number.
        worker: u32,
        /// What it did.
        event: Box<UiEvent>,
    },
    /// Worker `worker` got `task`. It waits until fewer than the most allowed at once run.
    WorkerStart {
        /// The worker's number.
        worker: u32,
        /// The task in a few words.
        title: Box<str>,
        /// What it was asked to do.
        task: Box<str>,
        /// The model that does it.
        model: Box<str>,
        /// Context window of the model in tokens, when known.
        window: Option<u64>,
    },
    /// Worker `worker` begins to work.
    WorkerRun {
        /// The worker's number.
        worker: u32,
    },
    /// Worker `worker` finished.
    WorkerEnd {
        /// The worker's number.
        worker: u32,
        /// Milliseconds it worked, when known.
        ms: Option<u64>,
        /// Why, when it failed.
        error: Option<Box<str>>,
    },
    /// Tokens of one model call, sent after the call ends.
    Usage {
        /// The worker that made the call (`None`: the main agent).
        worker: Option<u32>,
        /// The call's token counts.
        counts: qwea_wire::TokenCounts,
    },
    /// The task list of the main agent changed.
    Tasks(Vec<crate::tools::tasks::Task>),
    /// Whether the user has allowed this `kind` of [`UiEvent::Ask`] already; nothing is shown.
    Allows {
        /// As in [`UiEvent::Ask`].
        kind: Box<str>,
        /// The answer; dropping it means no.
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    /// Approval question; reply `true` to allow. Dropping `reply` denies.
    Ask {
        /// The asking worker (`None`: the main agent).
        worker: Option<u32>,
        /// What a UI can allow for the rest of the session: `commands`, `file changes` or the
        /// name of an MCP tool.
        kind: Box<str>,
        /// What would run, control characters escaped.
        what: Box<str>,
        /// The answer.
        reply: tokio::sync::oneshot::Sender<bool>,
    },
}

/// Where [`AgentEvent`]s go.
#[derive(Clone, Debug)]
pub enum Sink {
    /// Deltas to stdout (only when `deltas`), progress lines to stderr, each after `prefix`.
    Terminal {
        /// Put before every stderr line.
        prefix: Option<Box<str>>,
        /// Print answer deltas.
        deltas: bool,
    },
    /// Events to a UI over a channel; `worker` tags them (`None`: the main agent).
    Channel {
        /// Where the events go.
        tx: tokio::sync::mpsc::UnboundedSender<UiEvent>,
        /// The worker the events belong to.
        worker: Option<u32>,
    },
    /// Drop everything.
    Null,
    /// Collect rendered events (tests only).
    #[cfg(test)]
    Capture(std::sync::Arc<std::sync::Mutex<Vec<String>>>),
}

impl Sink {
    /// Text put before every line, as the question of an approval prompt needs it.
    #[must_use]
    pub(crate) fn prefix(&self) -> &str {
        match self {
            Self::Terminal { prefix, .. } => prefix.as_deref().unwrap_or_default(),
            _ => "",
        }
    }

    /// The sink of worker `n`: same kind as this one, progress lines prefixed `[a{n}] `, no
    /// answer deltas.
    pub(crate) fn worker(&self, n: u32) -> Self {
        match self {
            Self::Terminal { .. } => Self::Terminal {
                prefix: Some(format!("[a{n}] ").into()),
                deltas: false,
            },
            Self::Channel { tx, .. } => Self::Channel {
                tx: tx.clone(),
                worker: Some(n),
            },
            other => other.clone(),
        }
    }

    /// Whether events belong to a sub-agent of a UI.
    pub(crate) fn of_worker(&self) -> bool {
        matches!(
            self,
            Self::Channel {
                worker: Some(_),
                ..
            }
        )
    }

    /// Send `e` to the UI; nothing for the other kinds. A gone UI is ignored.
    /// Whether the user has allowed everything of `kind` (see [`UiEvent::Ask`]) already.
    pub(crate) async fn allows(&self, kind: &str) -> bool {
        let (reply, answer) = tokio::sync::oneshot::channel();
        self.send(UiEvent::Allows {
            kind: kind.into(),
            reply,
        });
        answer.await == Ok(true)
    }

    pub(crate) fn send(&self, e: UiEvent) {
        if let Self::Channel { tx, .. } = self {
            let _ = tx.send(e);
        }
    }

    /// Show images of the main agent; workers have no place for them.
    pub(crate) fn images(&self, images: &[crate::image_file::ImageFile]) {
        if let Self::Channel { tx, worker: None } = self {
            for i in images {
                let _ = tx.send(UiEvent::Image(i.clone()));
            }
        }
    }

    /// Report the tokens of one model call to the UI; nothing for the other kinds.
    pub(crate) fn usage(&self, counts: qwea_wire::TokenCounts) {
        if let Self::Channel { tx, worker } = self {
            let _ = tx.send(UiEvent::Usage {
                worker: *worker,
                counts,
            });
        }
    }

    /// Show `e`. Write errors are ignored: a closed pipe must not kill the agent.
    pub fn emit(&self, e: &AgentEvent<'_>) {
        if let Self::Channel { tx, worker } = self {
            let send = |event| {
                let _ = tx.send(match *worker {
                    None => event,
                    Some(worker) => UiEvent::Worker {
                        worker,
                        event: Box::new(event),
                    },
                });
            };
            let line = match *e {
                AgentEvent::TextDelta(t) => {
                    send(UiEvent::Text(t.into()));
                    return;
                }
                AgentEvent::ThinkingDelta(_) => {
                    send(UiEvent::Thinking);
                    return;
                }
                AgentEvent::ToolStart { id, name, summary } => {
                    send(UiEvent::Step {
                        id: id.into(),
                        name: name.into(),
                        what: summary.into(),
                    });
                    return;
                }
                AgentEvent::ToolEnd {
                    id,
                    is_error,
                    ms,
                    note,
                    detail,
                    ..
                } => {
                    send(UiEvent::StepEnd {
                        id: id.into(),
                        is_error,
                        ms,
                        note: note.into(),
                        detail: detail.into(),
                    });
                    return;
                }
                AgentEvent::Compacting => "● compacting the conversation".to_owned(),
                AgentEvent::Warning(m) => format!("warning: {m}"),
                AgentEvent::Retry { wait_secs, reason } => {
                    format!("retrying in {wait_secs}s: {reason}")
                }
            };
            let _ = tx.send(UiEvent::Line {
                worker: *worker,
                line: line.into(),
            });
            return;
        }
        let (prefix, deltas) = match self {
            Self::Terminal { prefix, deltas } => (prefix, deltas),
            Self::Channel { .. } | Self::Null => return,
            #[cfg(test)]
            Self::Capture(log) => {
                if let Ok(mut log) = log.lock() {
                    log.push(format!("{e:?}"));
                }
                return;
            }
        };
        let prefix = prefix.as_deref().unwrap_or_default();
        match *e {
            AgentEvent::TextDelta(t) if *deltas => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(t.as_bytes()).and_then(|()| out.flush());
            }
            AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_) => {}
            AgentEvent::ToolStart { name, summary, .. } => {
                let _ = writeln!(std::io::stderr(), "{prefix}● {name} {summary}");
            }
            AgentEvent::ToolEnd { name, is_error, .. } => {
                if is_error {
                    let _ = writeln!(std::io::stderr(), "{prefix}✗ {name}");
                }
            }
            AgentEvent::Compacting => {
                let _ = writeln!(std::io::stderr(), "{prefix}● compacting the conversation");
            }
            AgentEvent::Warning(m) => {
                let _ = writeln!(std::io::stderr(), "{prefix}warning: {m}");
            }
            AgentEvent::Retry { wait_secs, reason } => {
                let _ = writeln!(
                    std::io::stderr(),
                    "{prefix}retrying in {wait_secs}s: {reason}"
                );
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::{AgentEvent, Sink, UiEvent};

    #[test]
    fn channel_sink_tags_events_by_worker() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let main = Sink::Channel { tx, worker: None };
        main.emit(&AgentEvent::TextDelta("hi"));
        main.emit(&AgentEvent::ThinkingDelta("hm"));
        let w = main.worker(3);
        w.emit(&AgentEvent::TextDelta("yes"));
        w.emit(&AgentEvent::ToolStart {
            id: "1",
            name: "bash",
            summary: "x",
        });
        w.emit(&AgentEvent::ToolEnd {
            id: "1",
            name: "bash",
            is_error: false,
            ms: None,
            note: "",
            detail: &[],
        });
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Text(t)) if &*t == "hi"));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Thinking)));
        assert!(matches!(
            rx.try_recv(),
            Ok(UiEvent::Worker { worker: 3, event }) if matches!(&*event, UiEvent::Text(t) if &**t == "yes")
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(UiEvent::Worker { worker: 3, event }) if matches!(&*event, UiEvent::Step { what, .. } if &**what == "x")
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(UiEvent::Worker { worker: 3, event }) if matches!(*event, UiEvent::StepEnd { is_error: false, .. })
        ));
        assert!(rx.try_recv().is_err());
        let counts = qwea_wire::TokenCounts {
            output: 7,
            ..Default::default()
        };
        w.usage(counts);
        Sink::Null.usage(counts);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiEvent::Usage { worker: Some(3), counts: c }) if c.output == 7
        ));
        assert!(rx.try_recv().is_err());
    }
}
