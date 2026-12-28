use std::sync::Mutex;

use crate::agent_error::AgentError;
use crate::content_block::Message;
use crate::event::Event;
use crate::session_log::{PastAgent, SessionLog};
use crate::sink::{AgentEvent, Sink};

/// The session log as the agent uses it: shared by tool calls that run at the same time, and
/// never a reason to lose a reply. The first write failure is reported and ends logging.
pub(crate) struct Recorder {
    log: Mutex<Option<SessionLog>>,
    sink: Sink,
}

impl Recorder {
    /// `None` records nothing.
    pub(crate) fn new(log: Option<SessionLog>, sink: Sink) -> Self {
        Self {
            log: Mutex::new(log),
            sink,
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.log.lock().is_ok_and(|l| l.is_some())
    }

    pub(crate) fn message(&self, m: &Message) {
        self.write(|log| log.append(m));
    }

    pub(crate) fn event(&self, e: &Event<'_>) {
        self.write(|log| log.event(e));
    }

    /// Record nothing from now on.
    pub(crate) fn close(&self) {
        if let Ok(mut log) = self.log.lock() {
            *log = None;
        }
    }

    /// The sub-agents of the last turn that had any.
    pub(crate) fn past_agents(&self) -> std::io::Result<Vec<PastAgent>> {
        let log = self.log.lock().ok();
        let log = log.as_ref().and_then(|l| l.as_ref());
        log.map_or(Ok(Vec::new()), SessionLog::past_agents)
    }

    fn write(&self, f: impl FnOnce(&mut SessionLog) -> Result<(), AgentError>) {
        let Ok(mut log) = self.log.lock() else {
            return;
        };
        if let Some(Err(e)) = log.as_mut().map(f) {
            *log = None;
            self.sink.emit(&AgentEvent::Warning(&format!(
                "cannot write session log, logging stopped: {e}"
            )));
        }
    }
}
