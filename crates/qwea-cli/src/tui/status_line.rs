//! The status line above the input: a row of segments on a dark background.
//!
//! To add a segment: add one [`Segment`] variant, one arm in [`Segment::render`] (and in
//! [`Segment::shrink`]), and one entry in [`LEFT`] or [`RIGHT`]. Nothing else changes. The
//! separator glyph `\u{e0b1}` needs a Nerd Font (or any powerline-patched font).

use std::borrow::Cow;
use std::mem;

use qwea_agent::Mode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation as _;

use super::git::GitInfo;

/// Columns the context bar keeps; segments shrink or go before it gets less.
const MIN_BAR: usize = 10;
/// Narrowest a segment is cut to before it is dropped instead.
const MIN_SEG: usize = 6;
/// Powerline thin separator between segments on one side, padded by a space.
const SEP: &str = " \u{e0b1} ";

/// What the segments read: plain data, so each segment is testable alone.
pub(super) struct Ctx<'a> {
    /// Current mode.
    pub(super) mode: Mode,
    /// Model name.
    pub(super) model: &'a str,
    /// Last component of the working directory.
    pub(super) cwd_name: &'a str,
    /// Branch and change counts; `None` outside a git repository.
    pub(super) git: Option<&'a GitInfo>,
    /// What the session cost; `None` without anything to show.
    pub(super) cost: Option<String>,
    /// Prompt size of the last main-agent model call.
    pub(super) context_tokens: u64,
    /// Context window of the model in tokens.
    pub(super) context_window: u64,
    /// The session title.
    pub(super) title: Cow<'a, str>,
    /// A turn is running.
    pub(super) running: bool,
    /// Sub-agents still working.
    pub(super) workers: usize,
    /// Commands that run in the background.
    pub(super) jobs: usize,
}

impl Ctx<'_> {
    /// Context fullness in percent, at most 100.
    pub(super) fn context_pct(&self) -> usize {
        let pct = self.context_tokens.saturating_mul(100) / self.context_window.max(1);
        usize::try_from(pct.min(100)).unwrap_or(100)
    }
}

/// One style per colour token of the line.
pub(super) struct Theme {
    /// The whole line.
    bg: Style,
    /// Separators between segments.
    sep: Style,
    /// The app name.
    brand: Style,
    /// The "turn running" dot.
    running: Style,
    /// The model name.
    model: Style,
    /// The working directory.
    path: Style,
    /// The branch of a clean tree.
    git_clean: Style,
    /// The branch of a dirty tree and the changed-file count.
    git_dirty: Style,
    /// The untracked-file count.
    untracked: Style,
    /// The context bar below 50%.
    context_ok: Style,
    /// The context bar from 50% to 80%.
    context_warn: Style,
    /// The context bar from 80%.
    context_high: Style,
    /// The context window size after the bar.
    window: Style,
    /// What the session cost.
    cost: Style,
    /// The running sub-agent count.
    subagents: Style,
    /// The mode and title block at the right edge.
    title: Style,
}

/// Foreground colour only.
const fn fg(r: u8, g: u8, b: u8) -> Style {
    Style::new().fg(Color::Rgb(r, g, b))
}

/// Tokyo Night, as in omp's status line.
pub(super) const THEME: Theme = Theme {
    bg: Style::new().bg(Color::Rgb(0x16, 0x16, 0x1e)),
    sep: Style::new().fg(Color::Indexed(240)),
    brand: fg(0xc0, 0xca, 0xf5).add_modifier(Modifier::BOLD),
    running: Style::new().fg(Color::Yellow),
    model: fg(0xbb, 0x9a, 0xf7),
    path: fg(0x7a, 0xa2, 0xf7),
    git_clean: fg(0x9e, 0xce, 0x6a),
    git_dirty: fg(0xe0, 0xaf, 0x68),
    untracked: fg(0xf7, 0x76, 0x8e),
    context_ok: fg(0x9e, 0xce, 0x6a),
    context_warn: fg(0xe0, 0xaf, 0x68),
    context_high: fg(0xf7, 0x76, 0x8e),
    window: fg(0x2a, 0xc3, 0xde),
    cost: fg(0x73, 0xda, 0xca),
    subagents: fg(0xbb, 0x9a, 0xf7),
    title: Style::new()
        .fg(Color::Rgb(0x16, 0x16, 0x1e))
        .bg(Color::Rgb(0x7a, 0xa2, 0xf7))
        .add_modifier(Modifier::BOLD),
};

/// One piece of the status line.
#[derive(Clone, Copy)]
pub(super) enum Segment {
    /// The app name, with a dot while a turn runs.
    Brand,
    /// The short model name.
    Model,
    /// The working directory.
    Path,
    /// The git branch and change counts.
    Git,
    /// What the session cost.
    Cost,
    /// The running sub-agent count.
    Workers,
    /// The count of commands in the background.
    Jobs,
    /// The context bar and window size; fills the gap, so it is in neither list.
    Context,
    /// The mode and the session title.
    Title,
}

/// Segments left of the context bar, in order.
pub(super) const LEFT: &[Segment] = &[
    Segment::Brand,
    Segment::Model,
    Segment::Path,
    Segment::Git,
    Segment::Cost,
    Segment::Workers,
    Segment::Jobs,
];

/// Segments right of the context bar, in order.
pub(super) const RIGHT: &[Segment] = &[Segment::Title];

impl Segment {
    /// The segment's spans, or `None` to hide it. [`Segment::Context`] draws its smallest form.
    pub(super) fn render(self, ctx: &Ctx<'_>, theme: &Theme) -> Option<Vec<Span<'static>>> {
        match self {
            // Same width idle and running, so the row does not shift when a turn starts.
            Self::Brand => Some(vec![
                Span::styled(if ctx.running { "●" } else { " " }, theme.running),
                Span::styled("qwea", theme.brand),
            ]),
            Self::Model => Some(vec![Span::styled(short_model(ctx.model), theme.model)]),
            Self::Path => Some(vec![Span::styled(
                format!("[D] {}", ctx.cwd_name),
                theme.path,
            )]),
            Self::Git => {
                let g = ctx.git?;
                let dirty = g.untracked > 0 || g.modified > 0;
                let branch = if dirty {
                    theme.git_dirty
                } else {
                    theme.git_clean
                };
                let mut spans = vec![Span::styled(format!("@ {}", g.branch), branch)];
                if g.untracked > 0 {
                    spans.push(Span::styled(format!(" ?{}", g.untracked), theme.untracked));
                }
                if g.modified > 0 {
                    spans.push(Span::styled(format!(" +{}", g.modified), theme.git_dirty));
                }
                Some(spans)
            }
            Self::Cost => Some(vec![Span::styled(ctx.cost.clone()?, theme.cost)]),
            Self::Workers => (ctx.workers > 0)
                .then(|| vec![Span::styled(format!("⚙ {}", ctx.workers), theme.subagents)]),
            Self::Jobs => (ctx.jobs > 0)
                .then(|| vec![Span::styled(format!("& {}", ctx.jobs), theme.subagents)]),
            Self::Context => Some(context(ctx, theme, MIN_BAR)),
            Self::Title => Some(vec![Span::styled(
                format!(" {}: {} ", mode_label(ctx.mode), ctx.title),
                theme.title,
            )]),
        }
    }

    /// When the line is too narrow, segments with a lower number are cut and dropped first.
    /// `None`: never cut or dropped.
    pub(super) fn shrink(self) -> Option<u8> {
        match self {
            Self::Title => Some(0),
            Self::Git | Self::Cost => Some(1),
            Self::Path => Some(2),
            Self::Model => Some(3),
            Self::Workers | Self::Jobs => Some(4),
            Self::Brand | Self::Context => None,
        }
    }
}

/// A segment that is on the line, with what it drew.
struct Part {
    /// Which segment.
    seg: Segment,
    /// Its spans, possibly cut.
    spans: Vec<Span<'static>>,
    /// In [`RIGHT`] rather than [`LEFT`].
    right: bool,
}

/// The status line, exactly `width` cells wide.
///
/// Left segments, the context bar over the remaining width, then right segments. When it does
/// not fit, segments are cut down to [`MIN_SEG`] columns in [`Segment::shrink`] order, then
/// dropped in the same order, so the bar keeps [`MIN_BAR`] columns while the width allows.
pub(super) fn line(ctx: &Ctx<'_>, width: u16) -> Line<'static> {
    let theme = &THEME;
    let width = usize::from(width);
    let sep = Span::styled(SEP, theme.sep);
    let sep_w = sep.width();
    let mut parts: Vec<Part> = LEFT
        .iter()
        .map(|&seg| (seg, false))
        .chain(RIGHT.iter().map(|&seg| (seg, true)))
        .filter_map(|(seg, right)| {
            Some(Part {
                seg,
                spans: seg.render(ctx, theme)?,
                right,
            })
        })
        .collect();
    let ctx_min = cells(&Segment::Context.render(ctx, theme).unwrap_or_default());
    // The bar's own columns are the slack; the rest of the context segment is fixed.
    let ctx_fixed = ctx_min.saturating_sub(MIN_BAR);
    let short = |parts: &[Part]| (used(parts, sep_w) + ctx_min).saturating_sub(width);

    let mut order: Vec<usize> = (0..parts.len())
        .filter(|&i| parts[i].seg.shrink().is_some())
        .collect();
    order.sort_by_key(|&i| parts[i].seg.shrink());
    for i in order {
        if matches!(parts[i].seg, Segment::Cost) {
            // Half an amount is a wrong one.
            continue;
        }
        let over = short(&parts);
        if over == 0 {
            break;
        }
        let w = cells(&parts[i].spans);
        let target = w.saturating_sub(over).max(MIN_SEG.min(w));
        if target < w {
            let spans = mem::take(&mut parts[i].spans);
            parts[i].spans = fit(spans, target);
        }
    }
    while short(&parts) > 0 {
        let lowest = parts
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.seg.shrink().map(|k| (k, i)))
            .min();
        let Some((_, i)) = lowest else { break };
        parts.remove(i);
    }

    let bar = width.saturating_sub(used(&parts, sep_w) + ctx_fixed);
    let (right, left): (Vec<Part>, Vec<Part>) = parts.into_iter().partition(|p| p.right);
    let mut spans = join(left, &sep);
    spans.extend(context(ctx, theme, bar));
    spans.extend(join(right, &sep));
    // Only the segments that never shrink can still overflow, at very small widths.
    let mut spans = fit(spans, width);
    let pad = width.saturating_sub(cells(&spans));
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    Line::from(spans).style(theme.bg)
}

/// The context bar over `bar` columns, then the context window of the model.
fn context(ctx: &Ctx<'_>, theme: &Theme, bar: usize) -> Vec<Span<'static>> {
    let pct = ctx.context_pct();
    let style = match pct {
        0..50 => theme.context_ok,
        50..80 => theme.context_warn,
        _ => theme.context_high,
    };
    vec![
        Span::raw(" "),
        Span::styled(context_bar(bar, pct), style),
        Span::styled(
            format!(" {} ", window_label(ctx.context_window)),
            theme.window,
        ),
    ]
}

/// Columns `spans` take.
fn cells(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Columns the parts take, with a separator between neighbours on one side.
fn used(parts: &[Part], sep_w: usize) -> usize {
    let right = parts.iter().filter(|p| p.right).count();
    let left = parts.len() - right;
    let seps = left.saturating_sub(1) + right.saturating_sub(1);
    parts.iter().map(|p| cells(&p.spans)).sum::<usize>() + seps * sep_w
}

/// The parts' spans with `sep` between them.
fn join(parts: Vec<Part>, sep: &Span<'static>) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for (i, p) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(sep.clone());
        }
        out.extend(p.spans);
    }
    out
}

/// `spans` cut to at most `width` cells, with `…` where they were cut.
fn fit(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    if cells(&spans) <= width {
        return spans;
    }
    // One cell is kept for the `…`.
    let Some(mut room) = width.checked_sub(1) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for span in spans {
        let w = span.width();
        if w <= room {
            room -= w;
            out.push(span);
            continue;
        }
        let mut head = String::new();
        let mut used = 0;
        for g in span.content.graphemes(true) {
            let gw = Span::raw(g).width();
            if used + gw > room {
                break;
            }
            head.push_str(g);
            used += gw;
        }
        head.push('…');
        out.push(Span::styled(head, span.style));
        break;
    }
    out
}

/// Mode icon and label.
fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Chat => "💬 CHAT",
        Mode::Code => "✎ CODE",
        Mode::Orchestrate => "🎼 ORCH",
    }
}

/// `200_000` as `200k`, `1_000_000` as `1M`.
fn window_label(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{}M", tokens / 1_000_000)
    } else {
        format!("{}k", tokens / 1_000)
    }
}

/// `claude-sonnet-5-5` as `Sonnet 5.5`; any other name unchanged.
pub(super) fn short_model(name: &str) -> String {
    let Some(rest) = name.strip_prefix("claude-") else {
        return name.to_owned();
    };
    let mut parts = rest.split('-');
    let family = parts.next().unwrap_or_default();
    let version: Vec<&str> = parts.collect();
    let is_version = |v: &&str| v.len() <= 2 && v.bytes().all(|b| b.is_ascii_digit());
    if family.is_empty()
        || !family.bytes().all(|b| b.is_ascii_alphabetic())
        || version.is_empty()
        || !version.iter().all(is_version)
    {
        return name.to_owned();
    }
    let mut chars = family.chars();
    let head: String = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect();
    format!("{head}{} {}", chars.as_str(), version.join("."))
}

/// A `width` cell bar, `pct` percent filled (`━`, else `-`), with `NN%` centred over it.
/// The label is left out when it does not fit.
fn context_bar(width: usize, pct: usize) -> String {
    let pct = pct.min(100);
    let filled = width * pct / 100;
    let mut cells: Vec<char> = (0..width)
        .map(|i| if i < filled { '━' } else { '-' })
        .collect();
    let label: Vec<char> = format!("{pct}%").chars().collect();
    if label.len() <= width {
        let start = (width - label.len()) / 2;
        cells[start..start + label.len()].copy_from_slice(&label);
    }
    cells.into_iter().collect()
}

#[cfg(test)]
mod test {
    use super::*;

    /// A git state with a long branch.
    fn git() -> GitInfo {
        GitInfo {
            branch: "feature/a-very-long-branch-name".to_owned(),
            untracked: 1,
            modified: 2,
        }
    }

    /// A context with every segment visible.
    fn ctx<'a>(git: Option<&'a GitInfo>, workers: usize, title: &'a str) -> Ctx<'a> {
        Ctx {
            mode: Mode::Orchestrate,
            model: "claude-sonnet-5-5",
            cwd_name: "proj",
            git,
            cost: Some("~$1.23".to_owned()),
            context_tokens: 50_000,
            context_window: 200_000,
            title: Cow::Borrowed(title),
            running: true,
            workers,
            jobs: 0,
        }
    }

    #[test]
    fn model_names_are_shortened() {
        assert_eq!(short_model("claude-sonnet-5-5"), "Sonnet 5.5");
        assert_eq!(short_model("claude-opus-5-5"), "Opus 5.5");
        assert_eq!(short_model("gpt-4o"), "gpt-4o");
        assert_eq!(short_model("claude-"), "claude-");
        let dated = "claude-opus-4-1-20250805";
        assert_eq!(short_model(dated), dated);
    }

    #[test]
    fn windows_have_short_labels() {
        assert_eq!(window_label(32_768), "32k");
        assert_eq!(window_label(200_000), "200k");
        assert_eq!(window_label(1_000_000), "1M");
    }

    #[test]
    fn context_bar_centres_the_percentage() {
        let bar = context_bar(20, 50);
        assert_eq!(bar.chars().count(), 20);
        assert_eq!(bar.chars().filter(|&c| c == '━').count(), 8);
        assert_eq!(bar.chars().filter(|&c| c == '-').count(), 9);
        assert_eq!(bar.chars().skip(8).take(3).collect::<String>(), "50%");
        assert_eq!(
            context_bar(20, 100).chars().filter(|&c| c == '━').count(),
            16
        );
        for w in 0..=3 {
            assert_eq!(context_bar(w, 50).chars().count(), w);
            assert_eq!(context_bar(w, 200).chars().count(), w);
        }
    }

    #[test]
    fn spans_are_cut_with_an_ellipsis() {
        let text = |spans: Vec<Span<'static>>| -> String {
            spans.iter().map(|s| s.content.as_ref()).collect()
        };
        assert_eq!(text(fit(vec![Span::raw("abcdef")], 4)), "abc…");
        assert_eq!(text(fit(vec![Span::raw("abc")], 4)), "abc");
        assert_eq!(text(fit(vec![Span::raw("ab"), Span::raw("cd")], 3)), "ab…");
        assert_eq!(text(fit(vec![Span::raw("ab"), Span::raw("cd")], 0)), "");
    }

    #[test]
    fn line_fills_exactly_the_width() {
        let g = git();
        for title in ["Fix the parser", "日本語のタイトル 日本語のタイトル"] {
            for c in [ctx(Some(&g), 2, title), ctx(None, 0, title)] {
                for w in 0..=160 {
                    assert_eq!(line(&c, w).width(), usize::from(w), "width {w}");
                }
            }
        }
    }

    #[test]
    fn context_keeps_its_columns() {
        let g = git();
        let c = ctx(Some(&g), 2, "Fix the parser");
        for w in 40..=160 {
            let line = line(&c, w);
            let bar = line.spans.iter().find(|s| s.content.contains('%'));
            let cols = bar.map_or(0, Span::width);
            assert!(cols >= MIN_BAR, "width {w}: bar {cols}");
        }
    }

    #[test]
    fn title_goes_before_git_before_path_before_model() {
        let g = git();
        let c = ctx(Some(&g), 0, "Fix the parser");
        let (mut title_only, mut git_not_path) = (false, false);
        for w in 0..=160 {
            let text = line(&c, w).to_string();
            let title = !text.contains("Fix the parser");
            let git = !text.contains("@ feature/a-very-long-branch-name ?1 +2");
            let path = !text.contains("[D] proj");
            let model = !text.contains("Sonnet 5.5");
            assert!(!git || title, "width {w}: git cut before title: {text}");
            assert!(!path || git, "width {w}: path cut before git: {text}");
            assert!(!model || path, "width {w}: model cut before path: {text}");
            title_only |= title && !git;
            git_not_path |= git && !path;
        }
        assert!(title_only && git_not_path);
    }

    #[test]
    fn hidden_segments_return_none() {
        let theme = &THEME;
        let none = ctx(None, 0, "t");
        assert!(Segment::Git.render(&none, theme).is_none());
        assert!(Segment::Workers.render(&none, theme).is_none());
        let g = git();
        let some = ctx(Some(&g), 3, "t");
        assert!(Segment::Git.render(&some, theme).is_some());
        assert!(Segment::Workers.render(&some, theme).is_some());
    }

    #[test]
    fn the_cost_is_whole_or_absent() {
        let g = git();
        let mut c = ctx(Some(&g), 2, "t");
        c.cost = Some("$10.12 ~$0.34+".to_owned());
        for w in 1..160 {
            let text = line(&c, w).to_string();
            assert!(
                !text.contains('$') || text.contains("$10.12 ~$0.34+"),
                "{w}: {text}"
            );
        }
    }

    #[test]
    fn separators_sit_between_visible_left_segments() {
        let count = |c: &Ctx<'_>| line(c, 160).to_string().matches('\u{e0b1}').count();
        let g = git();
        // Brand, model, path, git, cost and workers: five gaps. The title is the only right
        // segment.
        assert_eq!(count(&ctx(Some(&g), 2, "t")), 5);
        assert_eq!(count(&ctx(Some(&g), 0, "t")), 4);
        assert_eq!(count(&ctx(None, 0, "t")), 3);
    }
}
