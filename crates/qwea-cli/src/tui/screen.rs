//! The whole screen: transcript or map, agents, input or question, status line.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation as _;

use super::agents::Lead;
use super::ask::{Armed, ask_lines};
use super::input::INDENT;
use super::look::{self, BLOCK, BLUE, MUTED, PURPLE, TEXT, cells, fg, filled, to_u16};
use super::state::State;
use super::status_line;
use super::step::{clock, spinner};

/// Below this height nothing is spent on empty lines.
const ROOMY: u16 = 16;
/// Most lines the input grows to.
const INPUT_LINES: usize = 6;

/// Draw the whole screen.
pub(super) fn render(f: &mut Frame<'_>, s: &mut State) {
    let area = f.area();
    if s.picker.is_some() || s.rewind.is_some() {
        let [list, status] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
        if let Some(p) = &s.picker {
            p.render(f, list);
        } else if let Some(r) = &s.rewind {
            r.render(f, list);
        }
        f.render_widget(
            Paragraph::new(status_line::line(&s.status_ctx(), status.width)),
            status,
        );
        return;
    }
    let roomy = area.height >= ROOMY;
    let pane_h = s.agents.list_height(area.height);
    // A question needs the room more.
    let tasks_h = if s.asks.is_empty() {
        s.tasks.height(area.height)
    } else {
        0
    };
    // A question takes the place of the input, which takes no keys then.
    let room = usize::from(
        area.height
            .saturating_sub(2 + pane_h + tasks_h + u16::from(roomy)),
    );
    let (bottom, cursor, mut shown, standing) = match s.asks.front() {
        Some(ask) => {
            let can_save = s.can_save();
            let view = &mut s.ask_view;
            let (lines, shown, standing) = ask_lines(
                ask,
                view,
                s.ask_armed,
                s.asks.len(),
                can_save,
                area.width,
                room,
                roomy,
            );
            (lines, None, shown, standing)
        }
        None => {
            let (lines, x, y) = input_lines(s, area.width, roomy);
            (lines, Some((x, y)), false, false)
        }
    };
    let [main, activity, tasks, panes, below, status] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(u16::from(roomy)),
        Constraint::Length(tasks_h),
        Constraint::Length(pane_h),
        Constraint::Length(to_u16(bottom.len())),
        Constraint::Length(1),
    ])
    .areas(area);

    let now = Instant::now();
    let asking = s.asks.front().map(|a| a.worker);
    if s.agents.open {
        let lead = Lead {
            model: &s.model,
            log: &s.log,
            tokens: s.last_prompt_tokens,
            window: s.context_window,
            since: s.running.then_some(s.turn_start),
        };
        s.agents
            .render_map(f, &lead, &mut s.pictures, asking, now, main);
    } else {
        let waiting = asking == Some(None);
        s.log.render(f, &mut s.pictures, waiting, main);
    }
    if s.running && s.asks.is_empty() {
        let t = s.turn_start.elapsed();
        let line = Line::from(vec![
            Span::styled(format!(" {} ", spinner(t)), fg(PURPLE)),
            Span::styled(format!("Working {}  Ctrl-C stops", clock(t)), fg(MUTED)),
        ]);
        f.render_widget(Paragraph::new(line), activity);
    }
    if tasks_h > 0 {
        s.tasks.render(f, tasks);
    }
    if pane_h > 0 {
        s.agents.render_list(f, asking, now, panes);
    }
    shown &= usize::from(below.height) >= bottom.len();
    f.render_widget(Paragraph::new(Text::from(bottom)), below);
    f.render_widget(
        Paragraph::new(status_line::line(&s.status_ctx(), status.width)),
        status,
    );
    match cursor {
        Some((x, y)) => {
            s.mention.update(&s.input);
            s.mention.render(f, below);
            s.menu
                .render(f, s.input.text(), &s.models, s.running, below);
            let last = |n: u16| n.saturating_sub(1);
            f.set_cursor_position((
                below.x + x.min(last(below.width)),
                below.y + y.min(last(below.height)),
            ));
        }
        None => {
            s.ask_shown = shown;
            s.ask_standing = shown && standing;
            if !s.ask_standing && s.ask_armed != Armed::Once {
                s.ask_armed = Armed::No;
            }
        }
    }
}

/// The input, and the cell of the cursor.
fn input_lines(s: &mut State, width: u16, roomy: bool) -> (Vec<Line<'static>>, u16, u16) {
    let max = usize::from(width);
    let prefix = match s.attached.len() {
        _ if s.waiting > 0 => format!("› [{} waiting] ", s.waiting),
        _ if s.fetching > 0 => "› [reading image] ".to_owned(),
        0 => "› ".to_owned(),
        1 => "› [1 image] ".to_owned(),
        n => format!("› [{n} images] "),
    };
    let lead = cells(&prefix);
    let prefix = Span::styled(prefix, fg(BLUE));
    let (text, cursor) = (s.input.text(), s.input.cursor());
    if !roomy {
        // What is before the cursor, with one cell left for it, and then what fits behind it.
        let mut room = max.saturating_sub(lead + 1);
        let marks = text[..cursor].graphemes(true).rev();
        let kept = marks.take_while(|g| {
            let w = if *g == "\n" { 1 } else { cells(g) };
            let fits = w <= room;
            room = room.saturating_sub(w);
            fits
        });
        let from = cursor - kept.map(str::len).sum::<usize>();
        let show = |t: &str| Span::raw(t.replace('\n', "↵"));
        let mut spans = vec![prefix, show(&text[from..cursor])];
        let x = look::width(&spans);
        spans.push(show(&text[cursor..]));
        s.input.lay_out(usize::MAX / 2, lead);
        return (vec![Line::from(look::cut(spans, max))], to_u16(x), 0);
    }
    let room = max.saturating_sub(3);
    let rows = s.input.rows(room, lead);
    let (y, x) = s.input.place(&rows, lead);
    // The row of the cursor is always among those shown.
    let first = (y + 1).saturating_sub(INPUT_LINES);
    let mut lines: Vec<Vec<Span<'static>>> = Vec::new();
    for (i, row) in rows.iter().enumerate().skip(first).take(INPUT_LINES) {
        let before = match i {
            0 => prefix.clone(),
            _ => Span::raw(" ".repeat(INDENT)),
        };
        lines.push(vec![
            before,
            Span::styled(text[row.clone()].to_owned(), fg(TEXT)),
        ]);
    }
    if text.is_empty() {
        let hint = "Ask anything, / for commands";
        lines[0].push(Span::styled(hint, fg(MUTED)));
    }
    let y = y - first + 1;
    s.input.lay_out(room, lead);
    lines.insert(0, Vec::new());
    lines.push(Vec::new());
    let block = |mut l: Vec<Span<'static>>| {
        l.insert(0, Span::raw(" "));
        filled(l, max, BLOCK)
    };
    let lines = lines.into_iter().map(block).collect();
    (lines, to_u16(x + 1), to_u16(y))
}
