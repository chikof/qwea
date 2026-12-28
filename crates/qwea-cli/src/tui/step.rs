//! One step of a turn: a tool call, or the time the model spent thinking.

use std::time::{Duration, Instant};

use qwea_agent::{Detail, DetailKind};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::look::{
    ADDED, BLUE, FAINT, GREEN, MUTED, NAME, PURPLE, RED, REMOVED, YELLOW, cut, fg, filled, width,
};

/// Name of the step that stands for reasoning; no tool has it.
pub(super) const THINK: &str = "";

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The picture of the spinner after `t`.
pub(super) fn spinner(t: Duration) -> &'static str {
    let i = usize::try_from(t.as_millis() / 120).unwrap_or(0);
    SPINNER[i % SPINNER.len()]
}

/// `0.4s`, `12s` or `3m 05s`.
pub(super) fn clock(t: Duration) -> String {
    let secs = t.as_secs();
    match secs {
        0..10 => format!("{:.1}s", t.as_secs_f64()),
        10..60 => format!("{secs}s"),
        _ => format!("{}m {:02}s", secs / 60, secs % 60),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepState {
    Running(Instant),
    Done,
    Failed,
}

#[derive(Debug)]
pub(super) struct Step {
    pub(super) id: Box<str>,
    name: Box<str>,
    what: String,
    pub(super) state: StepState,
    note: String,
    took: Option<Duration>,
    detail: Box<[Detail]>,
}

/// What a tool does, before, while and after it runs.
fn verbs(name: &str) -> Option<[&'static str; 3]> {
    Some(match name {
        THINK => ["Think", "Thinking", "Thought"],
        "read" => ["Read", "Reading", "Read"],
        "write" => ["Write", "Writing", "Wrote"],
        "edit" => ["Edit", "Editing", "Edited"],
        "bash" => ["Run", "Running", "Ran"],
        "grep" => ["Search", "Searching", "Searched"],
        "glob" => ["Find", "Finding", "Found"],
        "spawn_agent" => ["Delegate", "Delegating", "Delegated"],
        // The second is Claude Code's.
        "web_fetch" | "webfetch" => ["Open", "Opening", "Opened"],
        "tasks" => ["Tasks", "Tasks", "Tasks"],
        "remind" => ["Remind", "Setting a reminder", "Set a reminder"],
        _ => return None,
    })
}

impl Step {
    /// `what` is one clean line.
    pub(super) fn new(id: Box<str>, name: Box<str>, what: String, now: Instant) -> Self {
        Self {
            id,
            name,
            what,
            state: StepState::Running(now),
            note: String::new(),
            took: None,
            detail: Box::default(),
        }
    }

    /// What it does or did, in words for a small place: a path is cut to its file name.
    pub(super) fn doing(&self) -> String {
        let tense = if self.is_running() { 1 } else { 2 };
        let verb = verbs(&self.name).map_or(&*self.name, |v| v[tense]);
        let path = !self.what.contains(' ');
        let name = self.what.rsplit('/').next().filter(|_| path);
        format!("{verb} {}", name.unwrap_or(&self.what))
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(self.state, StepState::Running(_))
    }

    pub(super) fn is_thinking(&self) -> bool {
        &*self.name == THINK && self.is_running()
    }

    /// `took`: `None` when the time is not known.
    pub(super) fn end(
        &mut self,
        ok: bool,
        took: Option<Duration>,
        note: String,
        detail: Box<[Detail]>,
    ) {
        self.state = if ok {
            StepState::Done
        } else {
            StepState::Failed
        };
        self.took = took;
        self.note = note;
        self.detail = detail;
    }

    /// Always as many lines, whatever the width. `waiting`: for the user's answer.
    pub(super) fn lines(&self, max: usize, now: Instant, waiting: bool) -> Vec<Line<'static>> {
        let (mark, color, verb) = match self.state {
            StepState::Running(_) if waiting => ("◌", YELLOW, 0),
            StepState::Running(t) => (spinner(now.saturating_duration_since(t)), PURPLE, 1),
            StepState::Done => ("✓", BLUE, 2),
            StepState::Failed => ("✗", RED, 0),
        };
        let verb = verbs(&self.name).map_or(&*self.name, |v| v[verb]);
        let quiet = &*self.name == THINK;
        let left = vec![
            Span::styled(format!(" {mark} "), fg(color)),
            Span::styled(
                verb.to_owned(),
                if quiet { fg(MUTED) } else { Style::new() },
            ),
            Span::raw(" "),
            Span::styled(self.what.clone(), fg(NAME)),
        ];
        let mut right = self.note();
        let took = match self.state {
            _ if waiting && self.is_running() => {
                right.push(Span::styled("waiting for you", fg(YELLOW)));
                None
            }
            StepState::Running(t) => Some(now.saturating_duration_since(t)),
            // Of a quick step the time says nothing.
            _ => self.took.filter(|t| *t >= Duration::from_millis(100)),
        };
        if let Some(t) = took {
            right.push(Span::styled(format!("  {:>4}", clock(t)), fg(MUTED)));
        }
        // The result gets a part of a narrow line, the step itself the rest.
        let right = cut(right, max / 2);
        let left = cut(left, max.saturating_sub(width(&right) + 2));
        let gap = max.saturating_sub(width(&left) + width(&right) + 1);
        let mut line = left;
        line.push(Span::raw(" ".repeat(gap)));
        line.extend(right);
        let mut lines = vec![Line::from(cut(line, max))];
        lines.extend(self.detail.iter().map(|d| detail(d, max)));
        lines
    }

    fn note(&self) -> Vec<Span<'static>> {
        if self.state == StepState::Failed {
            return vec![Span::styled(self.note.clone(), fg(RED))];
        }
        let changes = matches!(&*self.name, "edit" | "write");
        let mut out = Vec::new();
        for (i, word) in self.note.split(' ').enumerate() {
            let style = match word.as_bytes().first() {
                Some(b'+') if changes => fg(GREEN),
                Some(b'-') if changes => fg(RED),
                _ => fg(MUTED),
            };
            let space = if i > 0 { " " } else { "" };
            out.push(Span::styled(format!("{space}{word}"), style));
        }
        out
    }
}

fn detail(d: &Detail, max: usize) -> Line<'static> {
    let rail = " │  ";
    let room = max.saturating_sub(rail.chars().count() + 1);
    let text = super::look::clean(&d.text, false);
    let line = |mark: &str, style: Style| vec![Span::styled(format!(" {mark}{text}"), style)];
    let body = match d.kind {
        DetailKind::Added => filled(line("+ ", fg(GREEN)), room, ADDED),
        DetailKind::Removed => filled(line("- ", fg(RED)), room, REMOVED),
        DetailKind::Context => Line::from(cut(line("  ", fg(MUTED)), room)),
        DetailKind::Error => Line::from(cut(line("", fg(RED)), room)),
        DetailKind::More => {
            let style = fg(MUTED).add_modifier(Modifier::ITALIC);
            Line::from(cut(line("", style), room))
        }
    };
    let mut spans = vec![Span::styled(rail, fg(FAINT))];
    spans.extend(body.spans);
    Line::from(cut(spans, max))
}

#[cfg(test)]
mod test {
    use super::*;

    fn step(name: &str, what: &str) -> Step {
        Step::new("1".into(), name.into(), what.into(), Instant::now())
    }

    fn text(s: &Step, max: usize, waiting: bool) -> Vec<String> {
        let lines = s.lines(max, Instant::now(), waiting);
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_step_says_what_it_does_and_how_it_went() {
        let mut s = step("bash", "cargo test");
        assert!(text(&s, 60, false)[0].contains("Running cargo test"));
        let asks = &text(&s, 60, true)[0];
        assert!(asks.contains("◌ Run cargo test") && asks.contains("waiting for you"));
        let took = Some(Duration::from_millis(2100));
        s.end(true, took, "14 passed".into(), Box::default());
        let line = &text(&s, 60, true)[0];
        assert!(line.starts_with(" ✓ Ran cargo test "), "{line}");
        assert!(line.ends_with("14 passed  2.1s"), "{line}");
        let why = Detail {
            kind: DetailKind::Error,
            text: "no\tfile".into(),
        };
        s.end(false, None, "exit 1".into(), [why].into());
        let lines = text(&s, 60, false);
        assert!(lines[0].starts_with(" ✗ Run cargo test"), "{lines:?}");
        assert_eq!(lines[1], " │   no file");
        let own = &text(&step("my_tool", "x"), 40, false)[0];
        assert!(own.contains("my_tool x"));
    }

    #[test]
    fn steps_never_wrap() {
        let mut s = step("edit", &"日本 long/path ".repeat(9));
        let kinds = [DetailKind::Added, DetailKind::Context, DetailKind::More];
        let detail = kinds.map(|kind| Detail {
            kind,
            text: "x語".repeat(50).into(),
        });
        s.end(
            true,
            Some(Duration::from_secs(75)),
            "+1 -1".into(),
            detail.into(),
        );
        for max in 0..80 {
            let lines = s.lines(max, Instant::now(), false);
            assert_eq!(lines.len(), 4);
            assert!(lines.iter().all(|l| width(&l.spans) <= max), "at {max}");
        }
    }

    #[test]
    fn times_are_short() {
        let c = |ms| clock(Duration::from_millis(ms));
        assert_eq!([c(40), c(12_900), c(185_000)], ["0.0s", "12s", "3m 05s"]);
    }
}
