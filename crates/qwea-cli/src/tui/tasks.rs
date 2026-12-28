//! The model's task list above the input.

use qwea_agent::{Task, TaskStatus};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;

use super::look::{BLUE, GREEN, MUTED, TEXT, clean, cut, fg, to_u16};

/// Most steps shown at once.
const SHOWN: usize = 5;
/// Turns that leave the list alone until it is taken for forgotten.
const FORGOTTEN: u8 = 2;

#[derive(Debug, Default)]
pub(super) struct Tasks {
    list: Vec<Task>,
    /// Turns begun since the model sent it.
    age: u8,
}

impl Tasks {
    pub(super) fn set(&mut self, list: Vec<Task>) {
        self.list = list;
        self.age = 0;
        for t in &mut self.list {
            t.text = clean(&t.text, false).into();
        }
    }

    pub(super) fn turn_begins(&mut self) {
        self.age = self.age.saturating_add(1);
    }

    fn done(&self) -> usize {
        let done = |t: &&Task| t.status == TaskStatus::Completed;
        self.list.iter().filter(done).count()
    }

    /// Lines it takes on a screen of `screen` lines.
    pub(super) fn height(&self, screen: u16) -> u16 {
        if self.age >= FORGOTTEN || self.done() == self.list.len() {
            return 0;
        }
        to_u16(1 + self.list.len().min(SHOWN)).min((screen / 5).max(1))
    }

    pub(super) fn render(&self, f: &mut Frame<'_>, area: Rect) {
        let max = usize::from(area.width);
        let done = self.done();
        let bold = |color| fg(color).add_modifier(Modifier::BOLD);
        let head = vec![
            Span::styled(" Tasks  ", bold(TEXT)),
            Span::styled(format!("{done} of {}", self.list.len()), fg(MUTED)),
        ];
        let mut lines = vec![Line::from(head)];
        let room = usize::from(area.height).saturating_sub(1);
        let open = |t: &Task| t.status != TaskStatus::Completed;
        let next = self.list.iter().position(open).unwrap_or(0);
        // One completed step before what is next, when there is room for more than that.
        let from = next.saturating_sub(usize::from(room > 1));
        let from = from.min(self.list.len().saturating_sub(room));
        for t in self.list.iter().skip(from).take(room) {
            let (mark, color, text) = match t.status {
                TaskStatus::Completed => ("✓", GREEN, fg(MUTED)),
                TaskStatus::InProgress => ("▸", BLUE, bold(TEXT)),
                TaskStatus::Pending => ("·", MUTED, fg(MUTED)),
            };
            let line = vec![
                Span::styled(format!(" {mark} "), fg(color)),
                Span::styled(t.text.to_string(), text),
            ];
            lines.push(Line::from(cut(line, max)));
        }
        f.render_widget(Paragraph::new(Text::from(lines)), area);
    }
}
