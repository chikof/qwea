//! The scrollable record of what one agent did: the main one's is the transcript.

use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use qwea_agent::UiEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;

use super::look::{self, BLOCK, BLUE, MUTED, RED, TEXT, fg, filled, wrap};
use super::look::{clean, to_u16};
use super::picture::{Picture, Pictures};
use super::step::{Step, THINK};

/// Most lines shown of a prompt.
const PROMPT_LINES: usize = 200;
/// Columns left of answers and notes, where steps have their mark.
const MARGIN: usize = 3;

/// What a transcript row is, for colour and for deciding where streamed text goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// The user's input, on a block of its own.
    Prompt,
    /// The main agent's answer.
    Answer,
    /// A tool call.
    Step,
    /// An empty line between different things.
    Gap,
    /// A progress line of the main agent.
    Progress,
    /// A usage line or a slash-command reply.
    Info,
    /// A failure or a cancelled turn.
    Error,
}

/// One transcript row (a logical line, wrapped on display).
#[derive(Debug)]
pub(super) struct Row {
    /// Row kind.
    pub(super) kind: Kind,
    /// Row text; only a prompt has newlines.
    pub(super) text: String,
    /// Wrapped lines the row takes at a given width, from the last draw.
    pub(super) height: Option<(u16, usize)>,
    /// Drawn instead of the text.
    pub(super) picture: Option<Picture>,
    /// Drawn instead of the text.
    pub(super) step: Option<Box<Step>>,
    /// The language, when an answer row lies inside a block of code.
    code: Option<Rc<str>>,
    /// Widths of the columns of the table an answer row is in.
    columns: Rc<[usize]>,
}

/// What changes while a turn runs.
#[derive(Clone, Copy)]
pub(super) struct Live {
    pub(super) now: Instant,
    /// The running step waits for the user's answer.
    pub(super) waiting: bool,
}

impl Row {
    pub(super) fn new(kind: Kind, text: String) -> Self {
        Self {
            kind,
            text,
            height: None,
            picture: None,
            step: None,
            code: None,
            columns: Rc::default(),
        }
    }

    /// The row as drawn: no line is wider than `width`.
    pub(super) fn lines(&self, width: u16, live: Live) -> Vec<Line<'static>> {
        if let Some(p) = &self.picture {
            return p.lines(width);
        }
        let max = usize::from(width);
        if let Some(s) = &self.step {
            return s.lines(max, live.now, live.waiting);
        }
        let margin = if max >= 60 { MARGIN } else { 0 };
        let inner = max - margin - usize::from(margin > 0);
        let note = |style| {
            let spans = [Span::styled(self.text.clone(), style)];
            let lines = wrap(&spans, inner, 0).into_iter();
            lines.map(Line::from).collect::<Vec<_>>()
        };
        let lines = match self.kind {
            Kind::Gap | Kind::Step => vec![Line::default()],
            Kind::Prompt => return self.prompt(max),
            Kind::Answer => look::answer(&self.text, self.code.as_deref(), &self.columns, inner),
            Kind::Progress | Kind::Info => note(fg(MUTED)),
            Kind::Error => note(fg(RED)),
        };
        if margin == 0 {
            return lines;
        }
        let shift = |mut l: Line<'static>| {
            l.spans.insert(0, Span::raw(" ".repeat(margin)));
            l
        };
        lines.into_iter().map(shift).collect()
    }

    pub(super) fn prompt(&self, max: usize) -> Vec<Line<'static>> {
        let bar = || Span::styled("▎ ", fg(BLUE));
        let wrapped = self.text.split('\n').flat_map(|line| {
            let line = [Span::styled(line.to_owned(), fg(TEXT))];
            wrap(&line, max.saturating_sub(4), 0)
        });
        let mut lines: Vec<_> = wrapped.take(PROMPT_LINES + 1).collect();
        if lines.len() > PROMPT_LINES {
            lines[PROMPT_LINES] = vec![Span::styled("…", fg(MUTED))];
        }
        lines.insert(0, Vec::new());
        lines.push(Vec::new());
        let block = |mut l: Vec<Span<'static>>| {
            l.insert(0, bar());
            filled(l, max, BLOCK)
        };
        lines.into_iter().map(block).collect()
    }

    /// Lines the row takes at `width`; counts only when the text or the width changed.
    pub(super) fn height(&mut self, width: u16, live: Live) -> usize {
        if let Some(p) = &self.picture {
            return usize::from(p.rows());
        }
        match self.height {
            Some((w, h)) if w == width => h,
            _ => {
                let h = self.lines(width, live).len();
                self.height = Some((width, h));
                h
            }
        }
    }

    /// The language of the code that the next row of the same answer is in.
    pub(super) fn code_after(&self) -> Option<Rc<str>> {
        match (look::fence(&self.text), &self.code) {
            (Some(lang), None) => Some(lang.into()),
            (Some(_), Some(_)) => None,
            (None, code) => code.clone(),
        }
    }
}

/// Whether an empty line goes between two rows.
pub(super) fn apart(a: Kind, b: Kind) -> bool {
    a == Kind::Prompt
        || b == Kind::Prompt
        || (a, b) == (Kind::Step, Kind::Answer)
        || (a, b) == (Kind::Answer, Kind::Step)
}

/// Where the transcript is scrolled to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scroll {
    /// Stick to the newest row.
    Follow,
    /// Fixed first visible wrapped line.
    Top(usize),
}

#[derive(Debug)]
pub(super) struct Log {
    pub(super) rows: VecDeque<Row>,
    /// Rows kept; older ones are dropped.
    max_rows: usize,
    /// Since when the model has been reasoning.
    thinking: Option<Instant>,
    pub(super) scroll: Scroll,
    /// Largest first-visible wrapped line, as of the last draw.
    pub(super) max_scroll: usize,
    /// Its height on screen, as of the last draw.
    pub(super) view_height: u16,
}

impl Log {
    pub(super) fn new(max_rows: usize) -> Self {
        Self {
            rows: VecDeque::new(),
            max_rows,
            thinking: None,
            scroll: Scroll::Follow,
            max_scroll: 0,
            view_height: 0,
        }
    }

    /// Fold in one event of the agent this is the log of; events of other kinds come back.
    pub(super) fn apply(&mut self, e: UiEvent) -> Option<UiEvent> {
        match e {
            UiEvent::Thinking => {
                if self.thinking.is_none() {
                    self.thinking = Some(Instant::now());
                    self.push_step("".into(), THINK.into(), "");
                }
            }
            UiEvent::Step { id, name, what } => {
                self.end_thinking();
                self.push_step(id, name, &what);
            }
            UiEvent::StepEnd {
                id,
                is_error,
                ms,
                note,
                detail,
            } => {
                let took = ms.map(Duration::from_millis);
                let note = clean(&note, false);
                self.end_steps(
                    |s| s.id == id,
                    |s| s.end(!is_error, took, note.clone(), detail.clone()),
                );
            }
            UiEvent::Text(t) => {
                self.end_thinking();
                self.push_text(&t);
            }
            e => return Some(e),
        }
        None
    }

    /// The agent ended without a word about its running steps.
    pub(super) fn stop(&mut self) {
        self.thinking = None;
        self.end_steps(
            |_| true,
            |s| s.end(false, None, "stopped".to_owned(), Box::default()),
        );
    }

    /// The newest step that still runs, else the newest one.
    pub(super) fn current(&self) -> Option<&Step> {
        let steps = self.rows.iter().rev().filter_map(|r| r.step.as_deref());
        steps
            .clone()
            .find(|s| s.is_running())
            .or(steps.clone().next())
    }

    /// Append a row.
    pub(super) fn push(&mut self, kind: Kind, text: &str) {
        let last = self.rows.back();
        if last
            .is_some_and(|l| apart(l.kind, kind) && !(l.kind == Kind::Answer && l.text.is_empty()))
        {
            self.push_row(Row::new(Kind::Gap, String::new()));
        }
        self.push_row(Row::new(kind, clean(text, kind == Kind::Prompt)));
    }

    pub(super) fn push_row(&mut self, row: Row) {
        self.rows.push_back(row);
        if self.rows.len() > self.max_rows
            && let Some(old) = self.rows.pop_front()
            && let Scroll::Top(t) = self.scroll
        {
            // Keep the same text in view.
            let gone = match &old.picture {
                Some(p) => usize::from(p.rows()),
                None => old.height.map_or(0, |(_, h)| h),
            };
            self.scroll = Scroll::Top(t.saturating_sub(gone));
        }
    }

    /// Append a step that begins now.
    pub(super) fn push_step(&mut self, id: Box<str>, name: Box<str>, what: &str) {
        self.push(Kind::Step, "");
        if let Some(row) = self.rows.back_mut() {
            let (name, what) = (clean(&name, false).into(), clean(what, false));
            row.step = Some(Box::new(Step::new(id, name, what, Instant::now())));
        }
    }

    /// Change the steps that `which` picks and that still run.
    pub(super) fn end_steps(&mut self, which: impl Fn(&Step) -> bool, end: impl Fn(&mut Step)) {
        for row in &mut self.rows {
            if let Some(s) = &mut row.step
                && s.is_running()
                && which(s)
            {
                end(s);
                row.height = None;
            }
        }
    }

    /// The model went on to something else.
    pub(super) fn end_thinking(&mut self) {
        if let Some(start) = self.thinking.take() {
            let took = Some(start.elapsed());
            self.end_steps(Step::is_thinking, |s| {
                s.end(true, took, String::new(), Box::default());
            });
        }
    }

    /// Append streamed answer text: it continues the last row when that is an answer row.
    pub(super) fn push_text(&mut self, text: &str) {
        let text = clean(text, true);
        let mut parts = text.split('\n');
        if self.rows.back().is_none_or(|r| r.kind != Kind::Answer) {
            self.push(Kind::Answer, "");
        }
        if let (Some(first), Some(last)) = (parts.next(), self.rows.back_mut()) {
            last.text.push_str(first);
            last.height = None;
        }
        self.align_table();
        for part in parts {
            let code = self.rows.back().and_then(Row::code_after);
            self.push(Kind::Answer, part);
            if let Some(row) = self.rows.back_mut() {
                row.code = code;
            }
            self.align_table();
        }
    }

    /// Give the rows of the table that ends the answer the same columns.
    pub(super) fn align_table(&mut self) {
        let is_row = |r: &Row| {
            r.kind == Kind::Answer && r.code.is_none() && r.text.trim_start().starts_with('|')
        };
        let rows = self.rows.iter_mut().rev();
        let mut table: Vec<&mut Row> = rows.take_while(|r| is_row(r)).collect();
        // One line with a bar is no table yet.
        if table.len() < 2 {
            return;
        }
        let mut columns: Vec<usize> = table[1..]
            .first()
            .map(|r| r.columns.to_vec())
            .unwrap_or_default();
        let from = if columns.is_empty() { table.len() } else { 1 };
        for row in &table[..from] {
            for (i, w) in look::cell_widths(&row.text).into_iter().enumerate() {
                match columns.get_mut(i) {
                    Some(c) => *c = w.max(*c),
                    None => columns.push(w),
                }
            }
        }
        if table[1].columns[..] == columns[..] {
            table.truncate(1);
        }
        let columns: Rc<[usize]> = columns.into();
        for row in table {
            row.columns = Rc::clone(&columns);
            row.height = None;
        }
    }

    /// First visible wrapped line now.
    pub(super) fn top(&self) -> usize {
        match self.scroll {
            Scroll::Follow => self.max_scroll,
            Scroll::Top(t) => t.min(self.max_scroll),
        }
    }

    /// Scroll to wrapped line `t`; the bottom means follow.
    pub(super) fn set_top(&mut self, t: usize) {
        self.scroll = if t >= self.max_scroll {
            Scroll::Follow
        } else {
            Scroll::Top(t)
        };
    }

    pub(super) fn scroll_page(&mut self, up: bool) {
        self.scroll_by(up, self.page());
    }

    pub(super) fn scroll_by(&mut self, up: bool, lines: usize) {
        self.set_top(if up {
            self.top().saturating_sub(lines)
        } else {
            self.top() + lines
        });
    }

    /// Lines one page key moves.
    pub(super) fn page(&self) -> usize {
        usize::from(self.view_height).saturating_sub(1).max(1)
    }

    /// The scrollable transcript. Only the rows on screen reach ratatui: its scroll offset is a
    /// `u16`, which a long transcript exceeds, and it wraps every row it is given.
    pub(super) fn render(
        &mut self,
        f: &mut Frame<'_>,
        pictures: &mut Pictures,
        waiting: bool,
        area: Rect,
    ) {
        let live = Live {
            now: Instant::now(),
            waiting,
        };
        let total: usize = self
            .rows
            .iter_mut()
            .map(|r| r.height(area.width, live))
            .sum();
        let height = usize::from(area.height);
        self.view_height = area.height;
        self.max_scroll = total.saturating_sub(height);
        // Wrapped lines above the view: whole rows first, then a part of the first row shown.
        let mut skip = self.top();
        let mut covered = 0;
        let mut lines = Vec::new();
        for r in &mut self.rows {
            let h = r.height(area.width, live);
            if lines.is_empty() && skip >= h {
                skip -= h;
                continue;
            }
            if let Some(p) = &mut r.picture {
                pictures.show(p);
            }
            lines.extend(r.lines(area.width, live));
            covered += h;
            if covered >= skip + height {
                break;
            }
        }
        let p = Paragraph::new(Text::from(lines));
        f.render_widget(p.scroll((to_u16(skip), 0)), area);
    }
}
