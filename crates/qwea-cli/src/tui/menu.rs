//! The list of commands above the input while a `/` command is typed.

use super::look::{BLOCK, BLUE, FAINT, MUTED, TEXT, fg, filled, to_u16};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Span;
use ratatui::widgets::{Clear, Paragraph};

/// Most rows shown at once.
const ROWS: usize = 10;

/// Every command line the menu offers, and what it does.
const ENTRIES: &[(&str, &str)] = &[
    ("/agents", "Map of the sub-agents, or Ctrl-O"),
    ("/approvals", "What is allowed without a question"),
    ("/approvals all", "Allow everything in this session"),
    ("/approvals reset", "Ask again, also in later sessions"),
    ("/compact", "Replace the conversation by a summary"),
    ("/exit", "Leave"),
    ("/feedback", "Note what bothers you, for `qwea report`"),
    ("/jobs", "Commands in the background"),
    ("/jobs stop", "Stop them, or /jobs stop <number>"),
    ("/mode chat", "Talk, without tools"),
    ("/mode code", "Read and change the repository"),
    ("/mode orchestrate", "Split work between sub-agents"),
    ("/model", "The model in use, or /model <name>"),
    ("/reminders", "Notes the model left for itself"),
    ("/reminders clear", "Drop them"),
    ("/resume", "Continue an earlier session"),
    ("/rewind", "Go back to an earlier message, with the files"),
    ("/style", "The current answer style"),
    ("/style minimal", "Smallest change that works"),
    ("/style off", "Default answers"),
    ("/style terse", "Short answers"),
    ("/undo", "Put the files back as before the last turn"),
    ("/usage", "Tokens used"),
];

/// What follows `/feedback`.
pub(super) fn feedback(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("/feedback")?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

/// Commands that need only the UI and work while a turn runs.
pub(super) fn is_local(line: &str) -> bool {
    feedback(line).is_some()
        || line.starts_with("/jobs stop ")
        || matches!(
            line,
            "/agents"
                | "/jobs"
                | "/jobs stop"
                | "/approvals"
                | "/approvals all"
                | "/approvals reset"
                | "/reminders"
                | "/reminders clear"
        )
}

/// Which entry is selected. What is listed follows from the input.
#[derive(Debug, Default)]
pub(super) struct Menu {
    selected: usize,
    /// The user chose the entry with the arrow keys.
    moved: bool,
    closed: bool,
}

impl Menu {
    /// Do not open for the text there is now.
    pub(super) fn close(&mut self) {
        self.closed = true;
    }

    /// The entries for `input`; `models` come after `/model`.
    fn matches<'a>(&self, input: &str, models: &'a [(String, String)]) -> Vec<(&'a str, &'a str)> {
        if self.closed || !input.starts_with('/') {
            return Vec::new();
        }
        let named = models.iter().map(|(line, what)| (&**line, &**what));
        let (before, after) = ENTRIES.split_at(ENTRIES.partition_point(|(l, _)| *l <= "/model"));
        let all = before.iter().copied().chain(named);
        let all = all.chain(after.iter().copied());
        all.filter(|(line, _)| line.starts_with(input)).collect()
    }

    /// Handle a key; `true` when it needs nothing more. Enter runs a command that was typed
    /// whole, chosen with the arrows or is the only match; otherwise it fills one in.
    pub(super) fn key(
        &mut self,
        k: KeyEvent,
        input: &mut String,
        models: &[(String, String)],
    ) -> bool {
        let found = self.matches(input, models);
        let plain = k.modifiers.is_empty();
        let last = found.len().saturating_sub(1);
        if found.is_empty() || !plain {
            *self = Self::default();
            return false;
        }
        match k.code {
            KeyCode::Up | KeyCode::Down => {
                let step = if k.code == KeyCode::Up { last } else { 1 };
                self.selected = (self.selected + step) % found.len();
                self.moved = true;
                true
            }
            KeyCode::Esc => {
                self.closed = true;
                true
            }
            KeyCode::Tab | KeyCode::Enter => {
                let (line, _) = found[self.selected.min(last)];
                let run = k.code == KeyCode::Enter
                    && (self.moved || last == 0 || found.iter().any(|(l, _)| l == input));
                if self.moved || !run || last == 0 {
                    *input = line.to_owned();
                }
                *self = Self::default();
                !run
            }
            _ => {
                *self = Self::default();
                false
            }
        }
    }

    /// Draw the entries above the row `below`.
    pub(super) fn render(
        &self,
        f: &mut Frame<'_>,
        input: &str,
        models: &[(String, String)],
        running: bool,
        below: Rect,
    ) {
        let found = self.matches(input, models).into_iter();
        let rows = found.map(|(line, help)| {
            let wait = if running && !is_local(line) {
                " (after this turn)"
            } else {
                ""
            };
            (format!("{line:<20}"), format!("{help}{wait}"))
        });
        list(f, &rows.collect::<Vec<_>>(), self.selected, below);
    }
}

/// Draw `entries`, a name and what to say about it, above the row `below`.
pub(super) fn list(f: &mut Frame<'_>, entries: &[(String, String)], selected: usize, below: Rect) {
    let rows = entries.len().min(ROWS).min(usize::from(below.y));
    if rows == 0 {
        return;
    }
    let first = (selected + 1).saturating_sub(rows);
    let lines: Vec<_> = entries
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, (name, about))| {
            // Also without colours.
            let mark = if i == selected { '›' } else { ' ' };
            let (bold, dim, bg) = if i == selected {
                (fg(BLUE).add_modifier(Modifier::BOLD), fg(TEXT), FAINT)
            } else {
                (fg(TEXT), fg(MUTED), BLOCK)
            };
            let row = vec![
                Span::styled(format!("{mark}{name}"), bold),
                Span::styled(about.clone(), dim),
            ];
            filled(row, usize::from(below.width), bg)
        })
        .collect();
    let height = to_u16(rows);
    let area = Rect {
        y: below.y - height,
        height,
        ..below
    };
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines), area);
}
