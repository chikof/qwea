use std::io::IsTerminal as _;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::sink::{Sink, UiEvent};

/// Serializes prompts so that parallel tool calls do not interleave their questions.
static PROMPT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Set while a question is waiting for the terminal.
static ASKING: AtomicBool = AtomicBool::new(false);

/// Whether a question is waiting for an answer on stdin. Cancelling the turn does not stop the
/// blocking read, which would swallow the next line the user types; a caller that cancels turns
/// (the REPL on Ctrl-C) must end the process instead when this is true.
#[must_use]
pub fn prompt_pending() -> bool {
    ASKING.load(Ordering::Relaxed)
}

/// Marks a question as pending until dropped. It lives in the blocking read, not in the future:
/// a cancelled turn drops the future at once, but the read goes on.
struct Asking;

impl Asking {
    fn new() -> Self {
        ASKING.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        ASKING.store(false, Ordering::Relaxed);
    }
}

/// Kind of [`crate::UiEvent::Ask`] for web pages, followed by the site.
pub const WEB_PAGES: &str = "web pages of ";

/// Who may let a tool change files or run commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    /// Ask on the terminal; without one, deny.
    Ask,
    /// Allow everything.
    Yes,
    /// Deny every write, edit and command.
    ReadOnly,
}

/// Characters a terminal draws as nothing, as a plain space, or that reorder their neighbours:
/// a question with one of them would not show what really runs.
fn is_deceptive(c: char) -> bool {
    (c.is_whitespace() && c != ' ')
        || matches!(
            c,
            '\u{ad}'
                | '\u{34f}'
                | '\u{61c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// `what` comes from the model: show control and invisible characters escaped, so that it
/// cannot rewrite the question or hide a part of it.
pub(crate) fn visible(what: &str) -> String {
    what.chars()
        .map(|c| {
            if c.is_control() || is_deceptive(c) {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

impl Approval {
    /// Name in the session log.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Yes => "yes",
            Self::ReadOnly => "read-only",
        }
    }

    /// Whether the action described by `what` may run; `kind` is what a UI can allow for the rest
    /// of the session ("commands") (`sink` names the asking worker, or carries the question to a UI); on denial, the text for the tool result.
    pub(crate) async fn allow(
        self,
        kind: &str,
        what: &str,
        sink: &Sink,
    ) -> Result<(), &'static str> {
        match self {
            Self::Yes => Ok(()),
            Self::ReadOnly => Err("denied: read-only mode"),
            Self::Ask => {
                if let Sink::Channel { tx, worker } = sink {
                    let _turn = PROMPT.lock().await;
                    let (reply, answer) = tokio::sync::oneshot::channel();
                    let ask = UiEvent::Ask {
                        worker: *worker,
                        kind: kind.into(),
                        what: visible(what).into(),
                        reply,
                    };
                    if tx.send(ask).is_ok() && answer.await == Ok(true) {
                        return Ok(());
                    }
                    return Err("denied by user");
                }
                if !std::io::stdin().is_terminal() {
                    return Err("denied: no terminal; rerun with --yes");
                }
                let _turn = PROMPT.lock().await;
                let asking = Asking::new();
                eprint!("{}allow {}? [y/N] ", visible(sink.prefix()), visible(what));
                let answer = tokio::task::spawn_blocking(move || {
                    let _asking = asking;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line).map(|_| line)
                })
                .await;
                match answer {
                    Ok(Ok(line))
                        if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") =>
                    {
                        Ok(())
                    }
                    _ => Err("denied by user"),
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::{Approval, Asking, prompt_pending, visible};
    use crate::sink::{Sink, UiEvent};

    #[test]
    fn pending_flag_follows_the_guard() {
        assert!(!prompt_pending());
        let g = Asking::new();
        assert!(prompt_pending());
        drop(g);
        assert!(!prompt_pending());
    }

    #[tokio::test]
    async fn fixed_policies() {
        assert_eq!(Approval::Yes.allow("x", "x", &Sink::Null).await, Ok(()));
        assert_eq!(
            Approval::ReadOnly.allow("x", "x", &Sink::Null).await,
            Err("denied: read-only mode")
        );
    }

    /// Answer the next question with `answer` (`None`: drop the reply).
    async fn ask(answer: Option<bool>) -> Result<(), &'static str> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = Sink::Channel {
            tx,
            worker: Some(2),
        };
        let ui = tokio::spawn(async move {
            let Some(UiEvent::Ask {
                worker,
                kind,
                what,
                reply,
            }) = rx.recv().await
            else {
                panic!("no question");
            };
            assert_eq!((worker, &*kind), (Some(2), "commands"));
            assert_eq!(&*what, "run \\u{1b}[2J");
            if let Some(a) = answer {
                let _ = reply.send(a);
            }
        });
        let r = Approval::Ask.allow("commands", "run \x1b[2J", &sink).await;
        ui.await.expect("ui task");
        r
    }

    #[tokio::test]
    async fn channel_question_follows_the_answer() {
        assert_eq!(ask(Some(true)).await, Ok(()));
        assert_eq!(ask(Some(false)).await, Err("denied by user"));
        assert_eq!(ask(None).await, Err("denied by user"));
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(visible("a\x1b[2Jb\nc"), "a\\u{1b}[2Jb\\nc");
    }

    #[test]
    fn invisible_and_reordering_characters_are_escaped() {
        assert_eq!(visible("push ma\u{200b}in"), "push ma\\u{200b}in");
        assert_eq!(visible("a\u{202e}b\u{e0041}"), "a\\u{202e}b\\u{e0041}");
        assert_eq!(visible("rm\u{a0}x"), "rm\\u{a0}x");
        assert_eq!(visible("a\u{1bca0}b"), "a\\u{1bca0}b");
        assert_eq!(visible("héllo 日本 ❤"), "héllo 日本 ❤");
    }
}
