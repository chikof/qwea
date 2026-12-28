//! Approval questions: what is asked, what was allowed, and how a question is drawn.

use std::collections::BTreeSet;
use std::fmt;
use std::ops::Range;

use qwea_agent::WEB_PAGES;
use ratatui::buffer::CellWidth as _;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation as _;

use super::look::{BLOCK, CYAN, GREEN, MUTED, RED, TEXT, YELLOW, fg, filled, wrap};

/// What the keys do while a question is open, by [`Armed`].
pub(super) const ASK_PROMPT: &str = "y Allow once";
pub(super) const ARMED_PROMPT: &str = "Enter Allow once";
/// Kinds of [`qwea_agent::UiEvent::Ask`].
pub(super) const COMMANDS: &str = "commands";
pub(super) const FILE_CHANGES: &str = "file changes";

/// Which part of a question that is longer than the screen is shown.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AskView {
    /// First line shown.
    pub(super) top: usize,
    /// Lines shown at once.
    pub(super) page: usize,
    /// Every line before this one has been on screen.
    pub(super) seen: usize,
    /// Columns the lines were wrapped at; another width moves them.
    pub(super) width: u16,
}

/// An approval question waiting for a key.
#[derive(Debug)]
pub(super) struct Ask {
    /// The asking worker (`None`: the main agent).
    pub(super) worker: Option<u32>,
    /// What can be allowed for the session.
    pub(super) kind: String,
    /// What would run.
    pub(super) what: String,
    /// Answer channel; dropping it denies.
    pub(super) reply: oneshot::Sender<bool>,
}

/// The answer that a key prepared and Enter gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Armed {
    /// Enter denies.
    No,
    /// `y`: allow this.
    Once,
    /// `a`: allow this and everything of its kind from then on.
    Session,
    /// `p`: the same, also in later sessions of the project.
    Project,
}

/// What the user allowed for more than one action.
#[derive(Debug, Default)]
pub(super) struct Grants {
    pub(super) all: bool,
    /// For this session.
    pub(super) kinds: BTreeSet<String>,
    /// For every session of the project.
    pub(super) project: BTreeSet<String>,
}

impl Grants {
    pub(super) fn covers(&self, kind: &str) -> bool {
        let has = |kind| self.kinds.contains(kind) || self.project.contains(kind);
        // A command can change the same files and open the same pages.
        let by_command = kind == FILE_CHANGES || kind.starts_with(WEB_PAGES);
        self.all || has(kind) || (by_command && has(COMMANDS))
    }
}

impl fmt::Display for Grants {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.all {
            return f.write_str("everything is allowed in this session");
        }
        let list = |place: &str, kinds: &BTreeSet<String>| {
            let names: Vec<_> = kinds.iter().map(String::as_str).collect();
            (!names.is_empty()).then(|| format!("allowed in this {place}: {}", names.join(", ")))
        };
        let parts = [list("project", &self.project), list("session", &self.kinds)];
        let parts: Vec<_> = parts.into_iter().flatten().collect();
        if parts.is_empty() {
            return f.write_str("nothing is allowed without a question");
        }
        f.write_str(&parts.join("; "))
    }
}

/// What the keys do now.
struct Hints {
    /// Last line shown, of how many, when not all are.
    at: Option<(usize, usize)>,
    shown: bool,
    armed: Armed,
    /// `a` and `p` are offered.
    standing: bool,
    can_save: bool,
}

impl Hints {
    fn spans(&self, kind: &str) -> Vec<Span<'static>> {
        let key = |k: &str, color, text: &str| {
            [
                Span::styled(k.to_owned(), fg(color).add_modifier(Modifier::BOLD)),
                Span::styled(format!(" {text}   "), fg(MUTED)),
            ]
        };
        let split = |s: &'static str| s.split_once(' ').unwrap_or((s, ""));
        let kind = match kind {
            COMMANDS => "commands+files+web",
            kind => kind,
        };
        let at = self.at.map(|(at, of)| format!("{at}/{of}   "));
        let mut spans: Vec<_> = at
            .map(|s| Span::styled(s, fg(YELLOW)))
            .into_iter()
            .collect();
        let deny = key("n", RED, "Deny");
        let (k, text) = match self.armed {
            _ if !self.shown => {
                spans.extend(key("PgDn", TEXT, "Read on"));
                spans.extend(deny);
                return spans;
            }
            Armed::No => split(ASK_PROMPT),
            Armed::Once => split(ARMED_PROMPT),
            Armed::Session => ("Enter", "Always allow in this session:"),
            Armed::Project => ("Enter", "Always allow in this project:"),
        };
        spans.extend(match self.armed {
            Armed::Session | Armed::Project => key(k, GREEN, &format!("{text} {kind}")),
            Armed::No | Armed::Once => key(k, GREEN, text),
        });
        spans.extend(deny);
        if self.armed == Armed::No && self.standing {
            spans.extend(key("a", GREEN, "This session"));
            if self.can_save {
                spans.extend(key("p", GREEN, "This project"));
            }
            spans.push(Span::styled(format!("({kind})"), fg(MUTED)));
        }
        spans
    }
}

/// The question `ask` in at most `room` lines, whether all of it has been on screen, and whether
/// more than this action can be allowed. What would run is broken anywhere and never cut, so that
/// nothing in it can hide.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site, a struct would only rename them"
)]
pub(super) fn ask_lines(
    ask: &Ask,
    view: &mut AskView,
    armed: Armed,
    queued: usize,
    can_save: bool,
    width: u16,
    room: usize,
    roomy: bool,
) -> (Vec<Line<'static>>, bool, bool) {
    let max = usize::from(width);
    let titles = [
        ("run in the background: ", "Run this in the background?"),
        ("run: ", "Run this command?"),
        ("edit ", "Change this file?"),
        ("write ", "Write this file?"),
        ("open ", "Open this web page?"),
    ];
    let found = titles.iter().find_map(|(start, title)| {
        let rest = ask.what.strip_prefix(start)?;
        Some((*title, rest))
    });
    let (title, what) = found.unwrap_or(("Allow this?", &ask.what));
    let what = hard_wrap(what, max.saturating_sub(4).max(1));
    let line = max.saturating_sub(2);
    // As many lines as the longest hints need, so that arming never moves what is asked.
    let rows = |standing| {
        let longest = Hints {
            at: Some((9999, 9999)),
            shown: true,
            armed: Armed::No,
            standing,
            can_save,
        };
        wrap(&longest.spans(&ask.kind), line, 0).len()
    };
    let fixed = if roomy { 3 } else { 1 };
    // Without room to say what else would be allowed, only this action can be.
    let standing = room > fixed + rows(true);
    let extra = fixed + rows(standing);
    let (range, shown) = ask_page(what.len(), view, width, room.saturating_sub(extra));
    let hints = Hints {
        at: (range.len() < what.len()).then_some((range.end, what.len())),
        shown,
        armed: match armed {
            Armed::Session | Armed::Project if !standing => Armed::No,
            armed => armed,
        },
        standing,
        can_save,
    };
    let hints = wrap(&hints.spans(&ask.kind), line, 0);

    let who = ask.worker.map(|n| format!("[a{n}] ")).unwrap_or_default();
    let mut head = vec![Span::styled(
        format!("{who}{title}"),
        fg(TEXT).add_modifier(Modifier::BOLD),
    )];
    if queued > 1 {
        head.push(Span::styled(format!("  +{} more", queued - 1), fg(MUTED)));
    }
    let mut lines = vec![head];
    let shown_part = what[range].iter();
    lines.extend(shown_part.map(|l| vec![Span::styled(l.clone(), fg(CYAN))]));
    if roomy {
        lines.insert(1, Vec::new());
        lines.push(Vec::new());
    }
    lines.extend(hints);
    let block = |mut l: Vec<Span<'static>>| {
        l.insert(0, Span::styled("▎ ", fg(YELLOW)));
        filled(l, max, BLOCK)
    };
    let lines = lines.into_iter().map(block).collect();
    (lines, shown, shown && standing)
}

/// Which of `total` lines to show in `room`, and whether all of them have been on screen.
fn ask_page(total: usize, view: &mut AskView, width: u16, room: usize) -> (Range<usize>, bool) {
    if view.width != width {
        *view = AskView {
            width,
            ..AskView::default()
        };
    }
    if total <= room {
        view.page = 0;
        view.top = 0;
        return (0..total, true);
    }
    view.page = room;
    view.top = view.top.min(total - room);
    let end = view.top + room;
    // Only what joins the part already seen counts, so nothing can be skipped.
    if view.top <= view.seen {
        view.seen = view.seen.max(end);
    }
    (view.top..end, view.seen == total)
}

/// Split `s` into lines at most `width` cells wide, breaking mid-word. Measures whole grapheme
/// clusters, as ratatui draws them.
fn hard_wrap(s: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0;
    for g in s.graphemes(true) {
        // Not `Span::width`: some marks take a cell when drawn.
        let w = usize::from(g.cell_width());
        if used + w > width && used > 0 {
            lines.push(String::new());
            used = 0;
        }
        if let Some(last) = lines.last_mut() {
            last.push_str(g);
        }
        used += w;
    }
    lines
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn wide_graphemes_count_by_cell_width() {
        // 25 hearts of 2 cells each: 3 lines of 20.
        let lines = hard_wrap(&"\u{2764}\u{FE0F}".repeat(25), 20);
        assert_eq!(lines.len(), 3);
        let page = |room| ask_page(lines.len(), &mut AskView::default(), 20, room);
        assert_eq!((page(3), page(2)), ((0..3, true), (0..2, false)));
        assert!(!page(0).1);
    }

    #[test]
    fn hard_wrap_splits_at_width() {
        assert_eq!(hard_wrap("abcde", 2), ["ab", "cd", "e"]);
        assert_eq!(hard_wrap("", 2), [""]);
    }
}
