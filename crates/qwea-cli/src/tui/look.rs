//! Colours, wrapping and the formatting of answers.

use ratatui::buffer::CellWidth as _;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation as _;

/// Tokyo Night, as in the status line.
pub(super) const TEXT: Color = Color::Rgb(0xc0, 0xca, 0xf5);
pub(super) const MUTED: Color = Color::Rgb(0x73, 0x7a, 0xa2);
pub(super) const FAINT: Color = Color::Rgb(0x3b, 0x42, 0x61);
pub(super) const BLUE: Color = Color::Rgb(0x7a, 0xa2, 0xf7);
pub(super) const CYAN: Color = Color::Rgb(0x7d, 0xcf, 0xff);
/// For names on the background of the terminal, which can be light: its own cyan.
pub(super) const NAME: Color = Color::Cyan;
pub(super) const PURPLE: Color = Color::Rgb(0xbb, 0x9a, 0xf7);
pub(super) const GREEN: Color = Color::Rgb(0x9e, 0xce, 0x6a);
pub(super) const YELLOW: Color = Color::Rgb(0xe0, 0xaf, 0x68);
pub(super) const RED: Color = Color::Rgb(0xf7, 0x76, 0x8e);
/// Behind the user's messages, questions, the input and code.
pub(super) const BLOCK: Color = Color::Rgb(0x24, 0x28, 0x3b);
pub(super) const ADDED: Color = Color::Rgb(0x20, 0x30, 0x3b);
pub(super) const REMOVED: Color = Color::Rgb(0x37, 0x22, 0x2c);

pub(super) const fn fg(c: Color) -> Style {
    Style::new().fg(c)
}

/// Columns `s` takes when drawn. Not `Span::width`: some marks take a cell of their own.
pub(super) fn cells(s: &str) -> usize {
    s.graphemes(true).map(|g| usize::from(g.cell_width())).sum()
}

pub(super) fn width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| cells(&s.content)).sum()
}

/// `spans` cut to `max` columns, with `…` where something is missing.
pub(super) fn cut(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if width(&spans) <= max {
        return spans;
    }
    let mut room = max.saturating_sub(1);
    let mut out = Vec::new();
    for s in spans {
        let mut kept = String::new();
        for g in s.content.graphemes(true) {
            let w = usize::from(g.cell_width());
            if w > room {
                if max > 0 {
                    kept.push('…');
                }
                out.push(Span::styled(kept, s.style));
                return out;
            }
            room -= w;
            kept.push_str(g);
        }
        out.push(Span::styled(kept, s.style));
    }
    out
}

/// `spans` over the whole `width`, all on `bg`.
pub(super) fn filled(spans: Vec<Span<'static>>, max: usize, bg: Color) -> Line<'static> {
    let mut spans = cut(spans, max);
    let pad = max.saturating_sub(width(&spans));
    spans.push(Span::raw(" ".repeat(pad)));
    let spans = spans
        .into_iter()
        .map(|s| s.patch_style(Style::new().bg(bg)));
    Line::from(spans.collect::<Vec<_>>())
}

/// Break `spans` into lines of `max` columns, at spaces where there are some. Lines after the
/// first start with `indent` spaces.
pub(super) fn wrap(spans: &[Span<'static>], max: usize, indent: usize) -> Vec<Vec<Span<'static>>> {
    let max = max.max(1);
    let indent = if indent * 2 < max { indent } else { 0 };
    let marks: Vec<(&str, Style, usize)> = spans
        .iter()
        .flat_map(|s| {
            let marks = s.content.graphemes(true);
            marks.map(|g| (g, s.style, usize::from(g.cell_width())))
        })
        .collect();
    let mut lines = Vec::new();
    let mut from = 0;
    loop {
        let lead = if lines.is_empty() { 0 } else { indent };
        let (mut used, mut end, mut space) = (lead, from, None);
        while let Some(&(g, _, w)) = marks.get(end) {
            if used + w > max && end > from {
                break;
            }
            if g == " " && end > from {
                space = Some(end);
            }
            used += w;
            end += 1;
        }
        let mut next = end;
        if end < marks.len() {
            if marks[end].0 == " " {
                next = end + 1;
            } else if let Some(s) = space {
                (end, next) = (s, s + 1);
            }
        }
        let mut line: Vec<Span<'static>> = Vec::new();
        if lead > 0 {
            line.push(Span::raw(" ".repeat(lead)));
        }
        for &(g, style, _) in &marks[from..end] {
            match line.last_mut() {
                Some(s) if s.style == style => s.content.to_mut().push_str(g),
                _ => line.push(Span::styled(g.to_owned(), style)),
            }
        }
        lines.push(line);
        from = next;
        if from >= marks.len() {
            return lines;
        }
    }
}

/// The language of a line that opens or closes a block of code.
pub(super) fn fence(text: &str) -> Option<&str> {
    let lang = text.trim_start().strip_prefix("```")?;
    // Closed on the same line, it is code within text.
    (!lang.contains('`')).then_some(lang.trim())
}

/// Cells of a table row.
pub(super) fn table_cells(text: &str) -> Option<Vec<&str>> {
    let inner = text.trim().strip_prefix('|')?;
    Some(
        inner
            .strip_suffix('|')
            .unwrap_or(inner)
            .split('|')
            .map(str::trim)
            .collect(),
    )
}

fn is_rule(cell: &str) -> bool {
    !cell.is_empty() && cell.bytes().all(|b| matches!(b, b'-' | b':'))
}

/// Columns the cells of a table row need; nothing for the line below its head.
pub(super) fn cell_widths(text: &str) -> Vec<usize> {
    let cells = table_cells(text).unwrap_or_default();
    let shown = |c: &&str| {
        if is_rule(c) {
            0
        } else {
            width(&inline(c, Style::new()))
        }
    };
    cells.iter().map(shown).collect()
}

/// One line of an answer. `code`: the language, inside a block of code. `columns`: the widths of
/// the table it belongs to.
pub(super) fn answer(
    text: &str,
    code: Option<&str>,
    columns: &[usize],
    max: usize,
) -> Vec<Line<'static>> {
    let plain = |lines: Vec<Vec<Span<'static>>>| lines.into_iter().map(Line::from).collect();
    if let Some(lang) = fence(text) {
        let label = if code.is_none() { lang } else { "" };
        let label = Span::styled(format!(" {label}"), fg(MUTED));
        return vec![filled(vec![label], max, BLOCK)];
    }
    if let Some(lang) = code {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(colorize(text, lang));
        let lines = wrap(&spans, max, 3).into_iter();
        return lines.map(|l| filled(l, max, BLOCK)).collect();
    }
    if !columns.is_empty()
        && let Some(cells) = table_cells(text)
        && columns.iter().sum::<usize>() + 3 * (columns.len() - 1) <= max
    {
        return vec![table_row(&cells, columns)];
    }
    let body = text.trim_start();
    let lead = text.len() - body.len();
    let hashes = body.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&hashes)
        && let Some(title) = body[hashes..].strip_prefix(' ')
    {
        let style = fg(BLUE).add_modifier(Modifier::BOLD);
        return plain(wrap(&inline(title, style), max, 0));
    }
    if body.len() >= 3
        && ["-", "*", "_"]
            .iter()
            .any(|c| body.trim_end().replace(c, "").is_empty())
    {
        return vec![Line::styled("─".repeat(max), fg(FAINT))];
    }
    if let Some(quote) = body.strip_prefix("> ") {
        let lines = wrap(&inline(quote, fg(MUTED)), max.saturating_sub(2), 0).into_iter();
        return lines
            .map(|mut l| {
                l.insert(0, Span::styled("▎ ", fg(FAINT)));
                Line::from(l)
            })
            .collect();
    }
    let digits = body.bytes().take_while(u8::is_ascii_digit).count();
    let (mark, rest) =
        if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|m| body.strip_prefix(m)) {
            ("• ", rest)
        } else if (1..=3).contains(&digits) && body[digits..].starts_with(". ") {
            body.split_at(digits + 2)
        } else {
            return plain(wrap(&inline(text, Style::new()), max, lead));
        };
    let mut spans = vec![
        Span::raw(" ".repeat(lead)),
        Span::styled(mark.to_owned(), fg(BLUE)),
    ];
    spans.extend(inline(rest, Style::new()));
    plain(wrap(&spans, max, lead + cells(mark)))
}

fn table_row(cells: &[&str], columns: &[usize]) -> Line<'static> {
    let rule = cells.iter().all(|c| is_rule(c));
    let mut spans = Vec::new();
    for (i, &w) in columns.iter().enumerate() {
        if i > 0 {
            let bar = if rule { "─┼─" } else { " │ " };
            spans.push(Span::styled(bar, fg(FAINT)));
        }
        if rule {
            spans.push(Span::styled("─".repeat(w), fg(FAINT)));
            continue;
        }
        let cell = inline(cells.get(i).copied().unwrap_or_default(), Style::new());
        let pad = w.saturating_sub(width(&cell));
        spans.extend(cell);
        spans.push(Span::raw(" ".repeat(pad)));
    }
    Line::from(spans)
}

/// Bold, italics, code and links. What is not closed stays as it is, as while it streams in.
pub(super) fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    let mut before = ' ';
    while let Some(c) = rest.chars().next() {
        let marked = if c == '\\' && rest[1..].starts_with(|c: char| c.is_ascii_punctuation()) {
            plain.push_str(&rest[1..2]);
            rest = &rest[2..];
            before = ' ';
            continue;
        } else if let Some(r) = rest.strip_prefix('`') {
            r.split_once('`')
                .map(|(t, r)| (vec![Span::styled(t.to_owned(), base.fg(NAME))], r))
        } else if let Some(r) = rest.strip_prefix("**") {
            closed(r, "**").map(|(t, r)| (inline(t, base.add_modifier(Modifier::BOLD)), r))
        } else if let Some(r) = rest.strip_prefix("~~") {
            closed(r, "~~").map(|(t, r)| (inline(t, base.add_modifier(Modifier::CROSSED_OUT)), r))
        } else if let Some(r) = rest.strip_prefix('*') {
            closed(r, "*").map(|(t, r)| (inline(t, base.add_modifier(Modifier::ITALIC)), r))
        } else if c == '[' && before != '!' {
            link(&rest[1..]).map(|(label, url, r)| {
                let mut spans = inline(label, base.fg(BLUE));
                if label != url {
                    // Where it leads must stay visible.
                    spans.push(Span::styled(format!(" ({url})"), base.fg(MUTED)));
                }
                (spans, r)
            })
        } else {
            None
        };
        if let Some((spans, r)) = marked {
            if !plain.is_empty() {
                out.push(Span::styled(std::mem::take(&mut plain), base));
            }
            out.extend(spans);
            rest = r;
            before = ' ';
        } else {
            plain.push(c);
            rest = &rest[c.len_utf8()..];
            before = c;
        }
    }
    if !plain.is_empty() {
        out.push(Span::styled(plain, base));
    }
    out
}

/// The text up to `mark`, when it hugs text on both sides: `2 * 3 * 4` is no emphasis.
fn closed<'a>(text: &'a str, mark: &str) -> Option<(&'a str, &'a str)> {
    let mut at = text.find(mark)?;
    // Of `***` the first star closes what is inside.
    if mark == "**" && text[at..].starts_with("***") {
        at += 1;
    }
    let (inner, rest) = (&text[..at], &text[at + mark.len()..]);
    let hugs = !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ');
    hugs.then_some((inner, rest))
}

fn link(text: &str) -> Option<(&str, &str, &str)> {
    // Up to the next bracket only: a long line can hold thousands of them.
    let (label, rest) = text.split_at(text.find(['[', ']'])?);
    let rest = rest.strip_prefix("](")?;
    let (url, rest) = rest.split_at(rest.find([')', ' '])?);
    let rest = rest.strip_prefix(')')?;
    (!label.is_empty()).then_some((label, url, rest))
}

/// Words most languages keep for themselves.
const KEYWORDS: &str = " as async await break case class const continue def default defer do elif else enum export extends fi final fn for from func function if impl import in interface let loop match mod module mut new null None nil pub return self Self static struct super switch then this throw trait true false try type use var void where while with yield ";

/// Strings, comments, numbers and keywords; enough to find one's way in a snippet.
fn colorize(text: &str, lang: &str) -> Vec<Span<'static>> {
    let hash = matches!(
        lang,
        "" | "sh"
            | "bash"
            | "fish"
            | "zsh"
            | "python"
            | "py"
            | "toml"
            | "yaml"
            | "yml"
            | "nix"
            | "ruby"
            | "rb"
    );
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    let mut boundary = true;
    while let Some(c) = rest.chars().next() {
        let (len, color) = if (hash && c == '#' && boundary) || rest.starts_with("//") && boundary {
            (rest.len(), MUTED)
        } else if matches!(c, '"' | '`') || (c == '\'' && rest[1..].contains('\'')) {
            let mut escaped = false;
            let end = rest[1..].char_indices().find(|&(_, x)| {
                let end = x == c && !escaped;
                escaped = x == '\\' && !escaped;
                end
            });
            (end.map_or(rest.len(), |(i, _)| i + 2), GREEN)
        } else if boundary && (c.is_alphanumeric() || c == '_') {
            let word = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'));
            let word = &rest[..word.unwrap_or(rest.len())];
            let color = if c.is_ascii_digit() {
                YELLOW
            } else if KEYWORDS.contains(&format!(" {word} ")) {
                PURPLE
            } else {
                TEXT
            };
            (word.len(), color)
        } else {
            (c.len_utf8(), TEXT)
        };
        let (piece, tail) = rest.split_at(len);
        if color == TEXT {
            plain.push_str(piece);
        } else {
            if !plain.is_empty() {
                out.push(Span::styled(std::mem::take(&mut plain), fg(TEXT)));
            }
            out.push(Span::styled(piece.to_owned(), fg(color)));
        }
        boundary = !piece.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == ':');
        rest = tail;
    }
    if !plain.is_empty() {
        out.push(Span::styled(plain, fg(TEXT)));
    }
    out
}

/// Replace what a terminal would interpret: tabs become a space, other control characters go.
/// Newlines stay when `keep_newlines`, else become a space.
pub(super) fn clean(s: &str, keep_newlines: bool) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' if keep_newlines => Some('\n'),
            '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// `n` as a ratatui scroll offset or size; saturates at `u16::MAX`.
pub(super) fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod test {
    use super::*;

    fn shown(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    fn one(text: &str) -> String {
        shown(&answer(text, None, &[], 60)).join("\n")
    }

    #[test]
    fn marks_become_styles() {
        assert_eq!(one("## Done"), "Done");
        assert_eq!(one("- a **b** `c`"), "• a b c");
        assert_eq!(one("12. x"), "12. x");
        assert_eq!(one("see [docs](https://a.b)"), "see docs (https://a.b)");
        assert_eq!(one("[https://a.b](https://a.b)"), "https://a.b");
        let spans = inline("a **b *c*** d", Style::new());
        let bold: Vec<_> = spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
            .collect();
        assert_eq!(&*bold[0].content, "b ");
    }

    #[test]
    fn what_is_no_markup_stays() {
        for text in [
            "2 * 3 * 4",
            "snake_case_name",
            "**open",
            "`open",
            "a[0](x y)",
            "#hash",
            "-5",
            "c:\\",
            "1.5",
            "| a",
            "[x]",
            "f(*args, **kw)",
            "é*",
            "\\",
        ] {
            assert_eq!(one(text), text);
        }
        assert_eq!(one("\\*a\\*"), "*a*");
        assert!(fence("```ls -la```").is_none() && fence("```sh").is_some());
    }

    #[test]
    fn long_lines_break_at_words_and_keep_the_indent() {
        let lines = shown(&answer("- one two three four", None, &[], 10));
        assert_eq!(lines, ["• one two", "  three", "  four"]);
        let lines = shown(&answer("abcdefghijkl", None, &[], 5));
        assert_eq!(lines, ["abcde", "fghij", "kl"]);
        assert_eq!(shown(&answer("", None, &[], 5)), [""]);
        for w in 3..30 {
            for text in [
                "  - a 日本語 bb `cc` ddd",
                "| a | b |",
                "> q w e",
                "```x",
                "---",
            ] {
                for l in answer(text, None, &[], w) {
                    assert!(width(&l.spans) <= w, "{text} at {w}: {l}");
                }
            }
        }
    }

    #[test]
    fn tables_line_up() {
        let columns = [4, 2];
        assert_eq!(
            shown(&answer("| a | **b** |", None, &columns, 30)),
            ["a    │ b "]
        );
        assert_eq!(
            shown(&answer("|---|:-:|", None, &columns, 30)),
            ["─────┼───"]
        );
        assert_eq!(cell_widths("| abc | **b** |"), [3, 1]);
    }

    #[test]
    fn code_keeps_its_text() {
        for (text, lang) in [
            ("let x = \"a\\\"b\"; // done **no**", "rust"),
            ("fn a<'a>(x: &'a str) -> i32 { 1 }", "rust"),
            ("echo '#no' # yes é", "sh"),
            ("\"open", "js"),
        ] {
            let text_of: String = colorize(text, lang).iter().map(|s| &*s.content).collect();
            assert_eq!(text_of, text);
        }
        let spans = colorize("return 1 // x", "js");
        let colors: Vec<_> = spans.iter().filter_map(|s| s.style.fg).collect();
        assert_eq!(colors, [PURPLE, TEXT, YELLOW, TEXT, MUTED]);
    }
}
