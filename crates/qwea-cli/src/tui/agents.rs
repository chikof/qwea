//! The sub-agents of a turn: a list next to the transcript, and a map with the log of one of them.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Paragraph};

use super::log::{Kind, Log};
use super::look::{BLUE, CYAN, FAINT, GREEN, MUTED, PURPLE, RED, YELLOW, cut, fg, width};
use super::look::{clean, to_u16};
use super::picture::Pictures;
use super::status_line::short_model;
use super::step::{clock, spinner};

/// Rows kept per sub-agent.
const MAX_ROWS: usize = 1000;
/// Columns of a card.
const CARD_MIN: u16 = 26;
const CARD_MAX: u16 = 48;
/// Lines of a card, with its border.
const CARD_H: u16 = 5;
/// Lines of the card of the main agent.
const LEAD_H: u16 = 4;
/// Columns between cards.
const GAP: u16 = 2;
/// Below this size there is a list instead of cards.
const MAP_W: u16 = 32;
const MAP_H: u16 = 18;
/// How long a pulse stays on one cell of a line.
const PULSE: u128 = 60;
const PULSE_LEN: usize = 3;

/// Each sub-agent has a colour of its own; red and yellow mean something.
const COLORS: [Color; 6] = [
    PURPLE,
    CYAN,
    GREEN,
    Color::Rgb(0xff, 0x9e, 0x64),
    BLUE,
    Color::Rgb(0x73, 0xda, 0xca),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// As many as allowed already run.
    Queued,
    Running(Instant),
    /// With the time it took, if it ever ran.
    Done(Option<Duration>),
    Failed(Option<Duration>),
}

#[derive(Debug)]
pub(super) struct Worker {
    n: u32,
    /// Its task in a few words.
    title: String,
    model: String,
    window: Option<u64>,
    /// Size of its last model call.
    pub(super) tokens: u64,
    state: State,
    pub(super) log: Log,
}

impl Worker {
    fn color(&self) -> Color {
        COLORS[self.n.saturating_sub(1) as usize % COLORS.len()]
    }

    fn took(&self) -> Option<Duration> {
        match self.state {
            State::Queued => None,
            State::Running(since) => Some(since.elapsed()),
            State::Done(t) | State::Failed(t) => t,
        }
    }

    pub(super) fn run(&mut self) {
        self.state = State::Running(Instant::now());
    }

    pub(super) fn end(&mut self, took: Option<Duration>, error: Option<&str>) {
        match error {
            None => {
                self.log.end_thinking();
                // Nothing runs any more, even if its end was not seen.
                self.log.stop();
                self.state = State::Done(took);
            }
            Some(why) => {
                self.log.stop();
                let line = why.lines().next().unwrap_or_default();
                self.log.push(Kind::Error, &format!("error: {line}"));
                self.state = State::Failed(took);
            }
        }
    }

    fn mark(&self, asks: bool, now: Instant) -> Span<'static> {
        match self.state {
            _ if asks => Span::styled("◌", fg(YELLOW)),
            State::Queued => Span::styled("·", fg(MUTED)),
            State::Running(t) => {
                Span::styled(spinner(now.saturating_duration_since(t)), fg(self.color()))
            }
            State::Done(_) => Span::styled("✓", fg(GREEN)),
            State::Failed(_) => Span::styled("✗", fg(RED)),
        }
    }

    /// What it does right now.
    fn doing(&self, asks: bool) -> Span<'static> {
        match self.state {
            _ if asks => Span::styled("Waits for you", fg(YELLOW)),
            State::Queued => Span::styled("Waits for a free slot", fg(MUTED)),
            State::Running(_) => {
                let step = self.log.current().map(|s| s.doing());
                Span::styled(step.unwrap_or_else(|| "Working".into()), fg(MUTED))
            }
            State::Done(_) => Span::styled("Done", fg(MUTED)),
            State::Failed(_) => Span::styled("Failed", fg(RED)),
        }
    }
}

/// What the map shows of the main agent.
pub(super) struct Lead<'a> {
    pub(super) model: &'a str,
    pub(super) log: &'a Log,
    pub(super) tokens: u64,
    pub(super) window: u64,
    /// Start of the running turn.
    pub(super) since: Option<Instant>,
}

#[derive(Debug, Default)]
pub(super) struct Agents {
    pub(super) workers: Vec<Worker>,
    /// The map takes the place of the transcript.
    pub(super) open: bool,
    /// The one the user chose, by its number.
    chosen: Option<u32>,
    /// Where each one was drawn.
    places: Vec<(Rect, u32)>,
    /// Cards in one row, as of the last draw.
    columns: usize,
}

impl Agents {
    pub(super) fn get(&mut self, n: u32) -> &mut Worker {
        let i = self.workers.iter().position(|w| w.n == n);
        let i = i.unwrap_or_else(|| {
            self.workers.push(Worker {
                n,
                title: String::new(),
                model: String::new(),
                window: None,
                tokens: 0,
                state: State::Queued,
                log: Log::new(MAX_ROWS),
            });
            self.workers.len() - 1
        });
        &mut self.workers[i]
    }

    pub(super) fn start(
        &mut self,
        n: u32,
        title: &str,
        task: &str,
        model: &str,
        window: Option<u64>,
    ) {
        let w = self.get(n);
        w.title = clean(title, false);
        w.model = clean(model, false);
        w.window = window;
        w.log.push(Kind::Prompt, task);
    }

    pub(super) fn running(&self) -> usize {
        let runs = |w: &&Worker| matches!(w.state, State::Running(_));
        self.workers.iter().filter(runs).count()
    }

    /// A new turn begins.
    pub(super) fn clear(&mut self) {
        self.workers.clear();
        self.chosen = None;
        self.places.clear();
    }

    pub(super) fn choose(&mut self, i: usize) {
        self.chosen = self.workers.get(i).map(|w| w.n);
    }

    /// The turn ended without them.
    pub(super) fn stop(&mut self) {
        for w in &mut self.workers {
            if let State::Queued | State::Running(_) = w.state {
                w.log.stop();
                w.state = State::Failed(w.took());
            }
        }
    }

    /// The one whose log is shown: the user's choice, else the first that runs.
    pub(super) fn selected(&self) -> Option<usize> {
        let find = |f: &dyn Fn(&Worker) -> bool| self.workers.iter().position(f);
        find(&|w| Some(w.n) == self.chosen)
            .or_else(|| find(&|w| matches!(w.state, State::Running(_))))
            .or_else(|| self.workers.len().checked_sub(1))
    }

    /// Handle a key while the map is open; `true` when it needs nothing more.
    pub(super) fn key(&mut self, k: KeyEvent) -> bool {
        if !self.open || !k.modifiers.is_empty() {
            return false;
        }
        let row = self.columns.max(1);
        let at = self.selected().unwrap_or(0);
        let to = match k.code {
            KeyCode::Esc => {
                self.open = false;
                return true;
            }
            KeyCode::Left => at.saturating_sub(1),
            KeyCode::Right => at + 1,
            KeyCode::Up => at.checked_sub(row).unwrap_or(at),
            KeyCode::Down => at + row,
            KeyCode::Tab => (at + 1) % self.workers.len().max(1),
            _ => return false,
        };
        let last = self.workers.len().saturating_sub(1);
        self.choose(to.min(last));
        true
    }

    /// Show the sub-agent that is drawn at this cell.
    pub(super) fn click(&mut self, x: u16, y: u16) {
        let hit = |(r, _): &&(Rect, u32)| r.contains(Position { x, y });
        if let Some((_, n)) = self.places.iter().find(hit) {
            self.chosen = Some(*n);
            self.open = true;
        }
    }

    /// Lines of the list next to the transcript.
    pub(super) fn list_height(&self, screen: u16) -> u16 {
        if self.open || self.workers.is_empty() {
            return 0;
        }
        to_u16(self.workers.len() + 1).min((screen / 3).clamp(2, 9))
    }

    /// `2 working · 1 waits · 3 done · 1 failed`
    fn counts(&self) -> Vec<Span<'static>> {
        let count = |f: fn(State) -> bool| self.workers.iter().filter(|w| f(w.state)).count();
        let parts = [
            (self.running(), "working", BLUE),
            (count(|s| s == State::Queued), "queued", MUTED),
            (count(|s| matches!(s, State::Done(_))), "done", GREEN),
            (count(|s| matches!(s, State::Failed(_))), "failed", RED),
        ];
        let mut out = Vec::new();
        for (n, word, color) in parts.into_iter().filter(|p| p.0 > 0) {
            if !out.is_empty() {
                out.push(Span::styled(" · ", fg(FAINT)));
            }
            out.push(Span::styled(format!("{n} {word}"), fg(color)));
        }
        out
    }

    fn header(&self, hint: &str, max: usize) -> Line<'static> {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let mut left = vec![Span::styled(" Agents  ", bold)];
        left.extend(self.counts());
        let hint = Span::styled(format!("{hint} "), fg(MUTED));
        spread(left, vec![hint], max)
    }

    /// One line for each, as many as fit, around the selected one.
    pub(super) fn render_list(
        &mut self,
        f: &mut Frame<'_>,
        asking: Option<Option<u32>>,
        now: Instant,
        area: Rect,
    ) {
        self.places.clear();
        self.columns = 1;
        let max = usize::from(area.width);
        let room = usize::from(area.height.saturating_sub(1)).max(1);
        // Without the map nothing is selected; the newest matter most.
        let last = match self.selected() {
            Some(i) if self.open => i + 1,
            _ => self.workers.len(),
        };
        let first = last.saturating_sub(room);
        let hidden = self.workers.len().saturating_sub(room);
        let hint = match (self.open, hidden) {
            (true, _) => format!("{} closes", close_key(asking)),
            (false, 0) => "Ctrl-O map".to_owned(),
            (false, n) => format!("+{n}  Ctrl-O map"),
        };
        let mut lines = vec![self.header(&hint, max)];
        for (i, w) in self.workers.iter().enumerate().skip(first).take(room) {
            let asks = asking == Some(Some(w.n));
            let rail = match i + 1 == self.workers.len() {
                _ if self.open && self.selected() == Some(i) => " › ",
                true => " ╰ ",
                false => " ├ ",
            };
            let name = fg(w.color()).add_modifier(Modifier::BOLD);
            let left = vec![
                Span::styled(rail, fg(FAINT)),
                w.mark(asks, now),
                Span::styled(format!(" a{} ", w.n), name),
                Span::raw(w.title.clone()),
            ];
            let mut right = vec![w.doing(asks)];
            if let Some(t) = w.took() {
                right.push(Span::styled(format!("  {:>4} ", clock(t)), fg(MUTED)));
            }
            let y = area.y + to_u16(lines.len());
            let place = Rect::new(area.x, y, area.width, 1);
            if y < area.bottom() {
                self.places.push((place, w.n));
            }
            lines.push(spread(left, cut(right, max / 2), max));
        }
        f.render_widget(Paragraph::new(Text::from(lines)), area);
    }

    /// The main agent, its sub-agents below it, and the log of the selected one.
    pub(super) fn render_map(
        &mut self,
        f: &mut Frame<'_>,
        lead: &Lead<'_>,
        pictures: &mut Pictures,
        asking: Option<Option<u32>>,
        now: Instant,
        area: Rect,
    ) {
        self.places.clear();
        if area.is_empty() {
            return;
        }
        let used = if area.width < MAP_W || area.height < MAP_H {
            let list = to_u16(self.workers.len() + 1).min((area.height / 3).max(1));
            let part = Rect {
                height: list,
                ..area
            };
            self.render_list(f, asking, now, part);
            list
        } else {
            self.render_cards(f, lead, asking, now, area)
        };
        let rest = Rect {
            y: area.y + used,
            height: area.height.saturating_sub(used),
            ..area
        };
        if rest.height < 2 {
            return;
        }
        let max = usize::from(area.width);
        let Some(w) = self.selected().map(|i| &mut self.workers[i]) else {
            let text = " No sub-agents in this turn. They start in /mode orchestrate.";
            let line = Line::from(cut(vec![Span::styled(text, fg(MUTED))], max));
            f.render_widget(Paragraph::new(line), rest);
            return;
        };
        let name = fg(w.color()).add_modifier(Modifier::BOLD);
        let mut title = vec![
            Span::styled("── ", fg(w.color())),
            Span::styled(format!("a{} ", w.n), name),
            Span::raw(format!("{} ", w.title)),
        ];
        title = cut(title, max);
        let fill = "─".repeat(max.saturating_sub(width(&title)));
        title.push(Span::styled(fill, fg(w.color())));
        let row = Rect { height: 1, ..rest };
        f.render_widget(Paragraph::new(Line::from(title)), row);
        let log = Rect {
            y: rest.y + 1,
            height: rest.height - 1,
            ..rest
        };
        let asks = asking == Some(Some(w.n));
        w.log.render(f, pictures, asks, log);
    }

    /// Draw the cards and the lines between them; returns the lines used.
    fn render_cards(
        &mut self,
        f: &mut Frame<'_>,
        lead: &Lead<'_>,
        asking: Option<Option<u32>>,
        now: Instant,
        area: Rect,
    ) -> u16 {
        let count = to_u16(self.workers.len());
        // Two columns on the left for the line to further rows.
        let room = area.width - 2;
        let columns = ((room + GAP) / (CARD_MIN + GAP)).clamp(1, count.max(1));
        let card_w = ((room - GAP * (columns - 1)) / columns).min(CARD_MAX);
        let left = area.x + 2 + (room - columns * card_w - GAP * (columns - 1)) / 2;
        let rows = count.div_ceil(columns);
        // The log gets at least a part of the screen that is worth reading.
        let fit = (area.height * 6 / 10).saturating_sub(LEAD_H + 2) / (CARD_H + 1);
        let shown = rows.min(fit.max(1));
        self.columns = usize::from(columns);
        let selected = self.selected();
        let at = to_u16(selected.unwrap_or(0)) / columns;
        let first = (at + 1).saturating_sub(shown);

        let hidden = usize::from(rows - shown);
        let hint = match hidden {
            0 => format!("arrows choose, {} closes", close_key(asking)),
            n => format!("+{n} rows  arrows choose, {} closes", close_key(asking)),
        };
        let max = usize::from(area.width);
        let row = Rect { height: 1, ..area };
        f.render_widget(Paragraph::new(self.header(&hint, max)), row);

        let lead_w = CARD_MAX.min(area.width);
        let lead_at = Rect::new(
            area.x + (area.width - lead_w) / 2,
            area.y + 1,
            lead_w,
            LEAD_H,
        );
        self.lead_card(f, lead, asking == Some(None), now, lead_at);

        let stub = lead_at.bottom();
        let bus = |row: u16| stub + 1 + row * (CARD_H + 1);
        let mut wires = Wires::default();
        for (i, w) in self.workers.iter().enumerate() {
            let (row, column) = (to_u16(i) / columns, to_u16(i) % columns);
            let Some(row) = row.checked_sub(first).filter(|r| *r < shown) else {
                continue;
            };
            let x = left + column * (card_w + GAP);
            let place = Rect::new(x, bus(row) + 1, card_w, CARD_H);
            let asks = asking == Some(Some(w.n));
            card(f, w, asks, selected == Some(i), now, place);
            self.places.push((place, w.n));

            let start = (lead_at.x + lead_w / 2, stub);
            let mut path = vec![start, (start.0, bus(0))];
            if row > 0 {
                path.extend([(left - 2, bus(0)), (left - 2, bus(row))]);
            }
            path.push((x + card_w / 2, bus(row)));
            let pulse = match w.state {
                State::Running(t) if !asks => {
                    let ms = now.saturating_duration_since(t).as_millis();
                    Some(usize::try_from(ms / PULSE).unwrap_or(0))
                }
                _ => None,
            };
            wires.add(&path, w.color(), pulse);
        }
        wires.render(f);
        if shown == 0 {
            stub - area.y
        } else {
            bus(shown - 1) + 1 + CARD_H - area.y
        }
    }

    fn lead_card(&self, f: &mut Frame<'_>, lead: &Lead<'_>, asks: bool, now: Instant, at: Rect) {
        let runs = self.running();
        let (mark, doing) = match lead.since {
            _ if asks => (Span::styled("◌", fg(YELLOW)), "Waits for you".to_owned()),
            None => (
                Span::styled("✓", fg(GREEN)),
                "Done, Esc shows the answer".into(),
            ),
            Some(t) => {
                let doing = match (runs, lead.log.current()) {
                    (1, _) => "Waits for 1 agent".to_owned(),
                    (2.., _) => format!("Waits for {runs} agents"),
                    (0, Some(s)) => s.doing(),
                    (0, None) => "Writing".to_owned(),
                };
                let turn = now.saturating_duration_since(t);
                (Span::styled(spinner(turn), fg(PURPLE)), doing)
            }
        };
        let took = lead.since.map(|t| now.saturating_duration_since(t));
        let border = if asks { YELLOW } else { MUTED };
        let block = frame(mark, "Lead", lead.model, Style::new(), took, border, at);
        let inner = block.inner(at);
        f.render_widget(block, at);
        let max = usize::from(inner.width);
        let lines = vec![
            Line::from(cut(vec![Span::styled(doing, fg(MUTED))], max)),
            meter(lead.tokens, Some(lead.window), BLUE, max),
        ];
        f.render_widget(Paragraph::new(lines), inner);
    }
}

fn card(f: &mut Frame<'_>, w: &Worker, asks: bool, selected: bool, now: Instant, at: Rect) {
    let border = match w.state {
        _ if asks => YELLOW,
        _ if selected => w.color(),
        _ => FAINT,
    };
    let name = format!("a{}", w.n);
    let mark = w.mark(asks, now);
    let mut block = frame(mark, &name, &w.model, fg(w.color()), w.took(), border, at);
    if selected {
        // Also without colours.
        block = block.border_type(BorderType::Thick);
    }
    let inner = block.inner(at);
    f.render_widget(block, at);
    let max = usize::from(inner.width);
    let lines = vec![
        Line::from(cut(vec![Span::raw(w.title.clone())], max)),
        Line::from(cut(vec![w.doing(asks)], max)),
        meter(w.tokens, w.window, w.color(), max),
    ];
    f.render_widget(Paragraph::new(lines), inner);
}

/// Esc answers a question that is open.
fn close_key(asking: Option<Option<u32>>) -> &'static str {
    if asking.is_some() { "Ctrl-O" } else { "Esc" }
}

/// The border of a card: ` ⠋ a1 · Haiku 4.5 ` on the left, the time on the right.
fn frame(
    mark: Span<'static>,
    name: &str,
    model: &str,
    style: Style,
    took: Option<Duration>,
    border: Color,
    at: Rect,
) -> Block<'static> {
    let time = took.map(|t| format!(" {} ", clock(t))).unwrap_or_default();
    let title = vec![
        Span::raw(" "),
        mark,
        Span::styled(format!(" {name}"), style.add_modifier(Modifier::BOLD)),
        Span::styled(format!(" · {} ", short_model(model)), fg(MUTED)),
    ];
    let room = usize::from(at.width).saturating_sub(time.len() + 3);
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(fg(border))
        .title(Line::from(cut(title, room)))
        .title(Line::styled(time, fg(MUTED)).right_aligned())
}

/// How full the context is: `━━━──────  12% of 200k`.
fn meter(tokens: u64, window: Option<u64>, color: Color, max: usize) -> Line<'static> {
    let thousands = |n: u64| format!("{}k", n.div_ceil(1000));
    let Some(window) = window.filter(|w| *w > 0) else {
        let text = match tokens {
            0 => String::new(),
            n => format!("{} tokens", thousands(n)),
        };
        return Line::from(cut(vec![Span::styled(text, fg(MUTED))], max));
    };
    let percent = (tokens.saturating_mul(100) / window).min(100);
    let text = format!(" {percent:>3}% of {}", thousands(window));
    let bar = max.saturating_sub(text.len());
    let full = bar * usize::try_from(percent).unwrap_or(100) / 100;
    let full = full.max(usize::from(tokens > 0 && bar > 0));
    let line = vec![
        Span::styled("━".repeat(full), fg(color)),
        Span::styled("─".repeat(bar - full), fg(FAINT)),
        Span::styled(text, fg(MUTED)),
    ];
    Line::from(cut(line, max))
}

/// `left` and `right` at the two ends of a line; `left` is cut first.
fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, max: usize) -> Line<'static> {
    let mut line = cut(left, max.saturating_sub(width(&right) + 1));
    let gap = max.saturating_sub(width(&line) + width(&right));
    line.push(Span::raw(" ".repeat(gap)));
    line.extend(right);
    Line::from(cut(line, max))
}

const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;

/// Lines that share cells: each cell knows where it leads, and a corner or a crossing follows.
#[derive(Default)]
struct Wires {
    cells: BTreeMap<(u16, u16), (u8, Option<Color>)>,
}

impl Wires {
    /// Add a line through `corners` that begins below one card and ends above another. `pulse`:
    /// how far the light on it has come.
    fn add(&mut self, corners: &[(u16, u16)], color: Color, pulse: Option<usize>) {
        let mut path: Vec<(u16, u16)> = corners.first().copied().into_iter().collect();
        for &to in corners {
            while let Some(&(x, y)) = path.last()
                && (x, y) != to
            {
                let step = |from: u16, to: u16| match from.cmp(&to) {
                    std::cmp::Ordering::Less => from + 1,
                    std::cmp::Ordering::Equal => from,
                    std::cmp::Ordering::Greater => from - 1,
                };
                path.push((step(x, to.0), step(y, to.1)));
            }
        }
        let toward = |a: (u16, u16), b: (u16, u16)| match (a, b) {
            (a, b) if b.1 < a.1 => UP,
            (a, b) if b.1 > a.1 => DOWN,
            (a, b) if b.0 < a.0 => LEFT,
            _ => RIGHT,
        };
        // Dark for a while between two lights.
        let light = pulse.map(|p| p % (path.len() + 2 * PULSE_LEN));
        for (i, &at) in path.iter().enumerate() {
            let before = i.checked_sub(1).map_or(UP, |p| toward(at, path[p]));
            let after = path.get(i + 1).map_or(DOWN, |n| toward(at, *n));
            let cell = self.cells.entry(at).or_default();
            cell.0 |= before | after;
            if light.is_some_and(|l| i <= l && l < i + PULSE_LEN) {
                cell.1 = Some(color);
            }
        }
    }

    fn render(&self, f: &mut Frame<'_>) {
        let buffer = f.buffer_mut();
        for (&at, &(ways, light)) in &self.cells {
            if let Some(cell) = buffer.cell_mut(at) {
                cell.set_symbol(glyph(ways)).set_fg(light.unwrap_or(FAINT));
            }
        }
    }
}

fn glyph(ways: u8) -> &'static str {
    const UD: u8 = UP | DOWN;
    const LR: u8 = LEFT | RIGHT;
    match ways {
        w if w & LR == 0 => "│",
        w if w & UD == 0 => "─",
        w => match (w & UD, w & LR) {
            (DOWN, RIGHT) => "╭",
            (DOWN, LEFT) => "╮",
            (UP, RIGHT) => "╰",
            (UP, LEFT) => "╯",
            (UD, RIGHT) => "├",
            (UD, LEFT) => "┤",
            (DOWN, _) => "┬",
            (UP, _) => "┴",
            _ => "┼",
        },
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn drawn(paths: &[&[(u16, u16)]]) -> Vec<String> {
        let mut wires = Wires::default();
        for p in paths {
            wires.add(p, BLUE, None);
        }
        let mut t = Terminal::new(TestBackend::new(9, 4)).expect("terminal");
        t.draw(|f| wires.render(f)).expect("draw");
        let b = t.backend().buffer();
        let row = |y| (0..9).map(|x| b[(x, y)].symbol()).collect::<String>();
        (0..4).map(row).collect()
    }

    #[test]
    fn lines_join_where_they_meet() {
        let rows = drawn(&[
            &[(4, 0), (4, 1), (2, 1)],
            &[(4, 0), (4, 1), (4, 1)],
            &[(4, 0), (4, 1), (7, 1)],
            &[(4, 0), (4, 1), (0, 1), (0, 3), (2, 3)],
        ]);
        assert_eq!(rows, ["    │    ", "╭─┬─┼──╮ ", "│        ", "╰─╮      "]);
    }

    #[test]
    fn the_context_bar_has_its_width() {
        for max in 0..40 {
            for tokens in [0, 1, 90_000, 900_000] {
                let line = meter(tokens, Some(200_000), BLUE, max);
                assert!(width(&line.spans) <= max);
            }
        }
        let line = meter(100_000, Some(200_000), BLUE, 22).to_string();
        assert_eq!(line, "━━━━─────  50% of 200k");
    }
}
