//! The list of earlier messages, to go back to before one of them.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qwea_agent::PastPrompt;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::look::{BLUE, FAINT, MUTED, clean, cut, fg, filled, width};

#[derive(Debug)]
pub(super) struct Rewind {
    prompts: Vec<PastPrompt>,
    selected: usize,
}

/// What a key did.
pub(super) enum Chosen {
    Nothing,
    Closed,
    /// Its place in the list.
    Prompt(usize),
}

impl Rewind {
    /// The last of `prompts` is selected.
    pub(super) fn new(mut prompts: Vec<PastPrompt>) -> Self {
        for p in &mut prompts {
            let line = p.text.split_whitespace().collect::<Vec<_>>().join(" ");
            p.text = clean(&line, false).into();
        }
        Self {
            selected: prompts.len().saturating_sub(1),
            prompts,
        }
    }

    pub(super) fn step(&mut self, up: bool, by: usize) {
        let last = self.prompts.len().saturating_sub(1);
        self.selected = if up {
            self.selected.saturating_sub(by)
        } else {
            (self.selected + by).min(last)
        };
    }

    pub(super) fn key(&mut self, k: KeyEvent) -> Chosen {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => return Chosen::Closed,
            KeyCode::Char('c' | 'd') if ctrl => return Chosen::Closed,
            KeyCode::Enter => return Chosen::Prompt(self.selected),
            KeyCode::Up => self.step(true, 1),
            KeyCode::Down => self.step(false, 1),
            KeyCode::PageUp => self.step(true, 10),
            KeyCode::PageDown => self.step(false, 10),
            _ => {}
        }
        Chosen::Nothing
    }

    pub(super) fn render(&self, f: &mut Frame<'_>, area: Rect) {
        let max = usize::from(area.width);
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let head = vec![
            Span::styled(" Go back to before a message  ", bold),
            Span::styled(
                "Enter takes back the conversation and the files, ",
                fg(MUTED),
            ),
            Span::styled("Esc closes", fg(MUTED)),
        ];
        let mut lines = vec![Line::from(cut(head, max)), Line::default()];
        let room = usize::from(area.height).saturating_sub(lines.len()).max(1);
        let first = (self.selected + 1).saturating_sub(room);
        for (i, p) in self.prompts.iter().enumerate().skip(first).take(room) {
            let chosen = i == self.selected;
            let note = if p.resumed {
                "files only since the resume "
            } else {
                ""
            };
            let right = cut(vec![Span::styled(note, fg(MUTED))], max / 2);
            let left = vec![
                Span::styled(if chosen { " › " } else { "   " }, fg(BLUE)),
                Span::styled(p.text.to_string(), if chosen { bold } else { Style::new() }),
            ];
            let mut line = cut(left, max.saturating_sub(width(&right) + 1));
            let gap = max.saturating_sub(width(&line) + width(&right));
            line.push(Span::raw(" ".repeat(gap)));
            line.extend(right);
            lines.push(if chosen {
                filled(line, max, FAINT)
            } else {
                Line::from(cut(line, max))
            });
        }
        f.render_widget(Paragraph::new(lines), area);
    }
}
