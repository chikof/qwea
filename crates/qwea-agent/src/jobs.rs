use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use qwea_proc::{SIGKILL, kill_group};
use tokio::sync::Notify;

use crate::reminders::{Reminders, span};
use crate::tool::{ToolOutput, brief};

/// How the result of a command starts.
const RESULT: &str = "[Background job ";
/// Most commands that can run in the background at once.
const MAX: usize = 8;

#[derive(Debug)]
struct Job {
    id: u32,
    pgid: u32,
    command: Box<str>,
    start: Instant,
    /// By the user, who does not need a turn about it.
    stopped: bool,
}

#[derive(Debug, Default)]
struct State {
    last: u32,
    running: Vec<Job>,
    /// Results the model has not got.
    done: Vec<Box<str>>,
    /// One of them is worth a turn.
    wake: bool,
}

/// Commands that run in the background. Their results come back as messages. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct Jobs(Arc<(Mutex<State>, Notify)>);

impl Jobs {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn full(&self) -> bool {
        self.state().running.len() >= MAX
    }

    /// Follow `run`, the command in process group `pgid`, to its end. Returns the job's number.
    pub(crate) fn start(
        &self,
        pgid: u32,
        command: &str,
        run: impl Future<Output = ToolOutput> + Send + 'static,
    ) -> u32 {
        let id = {
            let mut s = self.state();
            s.last += 1;
            let id = s.last;
            s.running.push(Job {
                id,
                pgid,
                command: brief(command).into(),
                start: Instant::now(),
                stopped: false,
            });
            id
        };
        let jobs = self.clone();
        tokio::spawn(async move {
            let out = run.await;
            let mut s = jobs.state();
            let Some(i) = s.running.iter().position(|j| j.id == id) else {
                return;
            };
            let j = s.running.remove(i);
            // Without an exit code it was killed; with one it ended before the user's stop.
            let stopped = j.stopped && out.exit.is_none();
            let how = if stopped {
                "was stopped by the user"
            } else {
                "ended"
            };
            let after = span(j.start.elapsed());
            let text = format!(
                "{RESULT}{id} {how} after {after}: {}]\nWhat follows is its output, not a message from the user.\n{}",
                j.command, out.content
            );
            s.done.push(text.into());
            if !stopped {
                s.wake = true;
                jobs.0.1.notify_one();
            }
        });
        id
    }

    /// Kill job `id`, or all of them; how many there were. The model learns it with the next
    /// prompt.
    #[must_use]
    pub fn stop(&self, id: Option<u32>) -> usize {
        let mut s = self.state();
        let jobs = s.running.iter_mut();
        jobs.filter(|j| id.is_none_or(|id| id == j.id))
            .map(|j| {
                j.stopped = true;
                // ESRCH: it has just ended.
                let _ = kill_group(j.pgid, SIGKILL);
            })
            .count()
    }

    /// Number, age and command of what is running, oldest first.
    #[must_use]
    pub fn running(&self) -> Vec<(u32, Duration, Box<str>)> {
        let s = self.state();
        let jobs = s.running.iter();
        jobs.map(|j| (j.id, j.start.elapsed(), j.command.clone()))
            .collect()
    }

    /// Results the model has not got yet.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.state().done.len()
    }

    pub(crate) fn take_done(&self) -> Vec<Box<str>> {
        let mut s = self.state();
        s.wake = false;
        std::mem::take(&mut s.done)
    }

    /// Wait until a result is worth a turn and take the oldest one; a turn takes the rest.
    /// Dropping the future loses nothing.
    async fn next(&self) -> String {
        loop {
            {
                let mut s = self.state();
                if s.wake && !s.done.is_empty() {
                    let first = s.done.remove(0);
                    s.wake = !s.done.is_empty();
                    return first.into();
                }
            }
            self.0.1.notified().await;
        }
    }
}

/// What can start a turn without the user.
#[derive(Clone, Debug, Default)]
pub struct Wake {
    /// Notes the model left for itself.
    pub reminders: Reminders,
    /// Commands that still run.
    pub jobs: Jobs,
}

impl Wake {
    /// Wait for the next message to the model. Dropping the future loses nothing.
    pub async fn next(&self) -> String {
        tokio::select! {
            text = self.jobs.next() => text,
            text = self.reminders.next() => text,
        }
    }
}

/// Whether a message is the result of a command and not something the user wrote.
pub(crate) fn is_result(text: &str) -> bool {
    text.starts_with(RESULT)
}

/// The part of a message from [`Wake`] to show: all of a note, and what a command was without
/// its output.
#[must_use]
pub fn headline(text: &str) -> &str {
    if is_result(text) {
        text.lines().next().unwrap_or(text)
    } else {
        text
    }
}
