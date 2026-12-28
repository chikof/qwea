use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;

const ESC: char = '\x1b';
const BEL: char = '\x07';
/// Identical consecutive lines are collapsed from this many on. Two lines cost no more than
/// `<line> [×2]`, so collapsing them would save nothing and only add noise.
const MIN_RUN: usize = 3;

/// Output of a terminal program with no loss in meaning: escape sequences stripped, each line
/// rendered the way a terminal would show it after `\r` redraws, and `MIN_RUN` or more identical
/// consecutive non-empty lines folded into `<line> [×N]` (with the last one's line ending). `s`
/// itself when none of that applies.
///
/// All three work per line: an escape sequence that is not terminated ends with its line, so a
/// stray `ESC ]` can never swallow the output after it. Text without any `\n` is not a log of
/// lines (a CR-separated data file, say), so its `\r` stay as they are.
pub(crate) fn compress(s: &str) -> Cow<'_, str> {
    let redraw = s.contains('\n');
    if !s.contains(ESC) && !(redraw && s.contains('\r')) && !has_run(s) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut run: Option<Run<'_>> = None;
    for line in s.split_inclusive('\n') {
        let (body, eol) = clean(line, redraw);
        if let Some(r) = &mut run
            && r.body == body
        {
            r.count += 1;
            r.eol = eol;
            continue;
        }
        if let Some(r) = run.replace(Run {
            body,
            eol,
            count: 1,
        }) {
            r.write(&mut out);
        }
    }
    if let Some(r) = run {
        r.write(&mut out);
    }
    Cow::Owned(out)
}

/// Consecutive identical lines seen so far.
struct Run<'a> {
    body: Cow<'a, str>,
    eol: &'a str,
    count: usize,
}

impl Run<'_> {
    fn write(&self, out: &mut String) {
        if self.count >= MIN_RUN && !self.body.is_empty() {
            out.push_str(&self.body);
            out.push_str(&format!(" [×{}]", self.count));
            out.push_str(self.eol);
        } else {
            for _ in 0..self.count {
                out.push_str(&self.body);
                out.push_str(self.eol);
            }
        }
    }
}

/// Whether `s` holds `MIN_RUN` identical consecutive non-empty lines. Only a gate for the
/// borrowed fast path: runs that appear after cleaning always involve an `ESC` or a `\r`.
fn has_run(s: &str) -> bool {
    let (mut prev, mut count) = ("", 0);
    for line in s.split_inclusive('\n') {
        let line = line.trim_end_matches('\n');
        count = if line == prev { count + 1 } else { 1 };
        if count >= MIN_RUN && !line.is_empty() {
            return true;
        }
        prev = line;
    }
    false
}

/// A line without its terminator (`\n` or `\r\n`, or none on the last line) as a terminal shows
/// it, plus the terminator. `redraw` is whether `\r` moves the cursor back to column 0.
fn clean(line: &str, redraw: bool) -> (Cow<'_, str>, &str) {
    let (body, eol) = if let Some(b) = line.strip_suffix("\r\n") {
        (b, "\r\n")
    } else if let Some(b) = line.strip_suffix('\n') {
        (b, "\n")
    } else {
        (line, "")
    };
    if !body.contains(ESC) && !(redraw && body.contains('\r')) {
        return (Cow::Borrowed(body), eol);
    }
    // One `char` per column: an overwrite replaces whole characters, never part of one.
    let mut cells: Vec<char> = Vec::with_capacity(body.len());
    let mut col = 0;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ESC => while skip_escape(&mut chars, &mut cells, &mut col) {},
            '\r' if redraw => col = 0,
            c => {
                cells.resize(cells.len().max(col), ' ');
                match cells.get_mut(col) {
                    Some(cell) => *cell = c,
                    None => cells.push(c),
                }
                col += 1;
            }
        }
    }
    (Cow::Owned(cells.into_iter().collect()), eol)
}

/// Consumes the rest of the escape sequence after an `ESC`: CSI (`[ ... final`), OSC (`] ...`
/// up to `BEL`, `ESC \` or the next `ESC`) or another sequence (`x`, `( B`). Of these only
/// erase-in-line (`K`, `0K`, `2K`) acts on `cells`: progress bars clear the old draw with it.
/// Cursor movement is not simulated.
/// Returns whether an OSC ended at an `ESC` that starts the next sequence.
fn skip_escape(chars: &mut Peekable<Chars<'_>>, cells: &mut Vec<char>, col: &mut usize) -> bool {
    match chars.next() {
        Some('[') => {
            let mut params = String::new();
            while let Some(p) = chars.next_if(|c| matches!(c, '\x20'..='\x3f')) {
                params.push(p);
            }
            if chars.next_if(|c| matches!(c, '\x40'..='\x7e')) == Some('K') {
                match params.as_str() {
                    "" | "0" => cells.truncate(*col),
                    // The cursor goes to column 0 too, so the next character does not pad
                    // `col` blanks (quadratic on a line of `a ESC[2K` repeats).
                    "2" => {
                        cells.clear();
                        *col = 0;
                    }
                    _ => {}
                }
            }
        }
        Some(']') => {
            for c in chars.by_ref() {
                match c {
                    BEL => break,
                    ESC => return chars.next_if_eq(&'\\').is_none(),
                    _ => {}
                }
            }
        }
        Some('\x20'..='\x2f') => {
            while chars.next_if(|c| matches!(c, '\x20'..='\x2f')).is_some() {}
            chars.next_if(|c| matches!(c, '\x30'..='\x7e'));
        }
        // `ESC x`, or an `ESC` that ends the line.
        Some(_) | None => {}
    }
    false
}

#[cfg(test)]
mod test {
    use std::borrow::Cow;
    use std::collections::BTreeSet;

    use super::compress;

    #[test]
    fn ansi_colors_are_stripped() {
        assert_eq!(
            compress("\x1b[1;31merror\x1b[0m: boom\n\x1b[38;5;208mwarn\x1b[m\n"),
            "error: boom\nwarn\n"
        );
    }

    #[test]
    fn osc_title_is_stripped() {
        assert_eq!(compress("\x1b]0;title\x07ok\n"), "ok\n");
        assert_eq!(
            compress("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\n"),
            "link\n"
        );
    }

    #[test]
    fn other_escapes_are_stripped() {
        assert_eq!(compress("\x1b(Bplain\x1bM\n"), "plain\n");
    }

    #[test]
    fn unterminated_escape_ends_with_its_line() {
        assert_eq!(
            compress("a\x1b]0;never ends\nnext\nb\x1b[3\nc\x1b"),
            "a\nnext\nb\nc"
        );
    }

    #[test]
    fn progress_line_keeps_the_final_segment() {
        assert_eq!(compress("10%\r50%\r100% done\nnext\n"), "100% done\nnext\n");
    }

    #[test]
    fn shorter_overwrite_keeps_the_old_tail() {
        assert_eq!(compress("abc\rX\n"), "Xbc\n");
        assert_eq!(compress("abcd\rXY\rZ\n"), "ZYcd\n");
        assert_eq!(compress("a\n\x1b[31mabc\x1b[0m\r\x1b[32mX\n"), "a\nXbc\n");
        assert_eq!(compress("é日本\rX\n"), "X日本\n");
    }

    #[test]
    fn erase_in_line_clears_the_old_draw() {
        assert_eq!(compress("abc\r\x1b[KX\n"), "X\n");
        assert_eq!(compress("abcd\x1b[2D\x1b[K\n"), "abcd\n");
        assert_eq!(compress("abc\x1b[2K\rX\n"), "X\n");
    }

    #[test]
    fn erase_whole_line_is_linear() {
        let raw = "a\x1b[2K".repeat(100_000) + "\n";
        assert_eq!(compress(&raw), "\n");
        let raw = "abc\x1b[2K".repeat(100_000) + "z\n";
        assert_eq!(compress(&raw), "z\n");
    }

    #[test]
    fn cr_only_text_is_kept_verbatim() {
        for s in ["a,b\rc,d\re,f", "a,b\rc,d\re,f\r"] {
            assert!(matches!(compress(s), Cow::Borrowed(b) if b == s), "{s:?}");
        }
        assert_eq!(compress("a\rb\x1b[0m"), "a\rb");
    }

    #[test]
    fn trailing_cr_does_not_erase_the_line() {
        assert_eq!(compress("x\n10%\r20%\r"), "x\n20%");
    }

    #[test]
    fn osc_ends_at_the_next_escape() {
        assert_eq!(compress("foo \x1b]0;t \x1b[31m bar"), "foo  bar");
        assert_eq!(compress("foo \x1b]0;t\x1b[31m bar"), "foo  bar");
    }

    #[test]
    fn crlf_stays_a_newline() {
        assert_eq!(compress("a\r\nb\r\n\x1b[0m"), "a\r\nb\r\n");
        assert_eq!(compress("x\ry\r\nz\r\n"), "y\r\nz\r\n");
    }

    #[test]
    fn repeated_lines_are_counted() {
        assert_eq!(compress("w\nw\nw\nw\nend\n"), "w [×4]\nend\n");
        assert_eq!(compress("w\nw\nw"), "w [×3]");
    }

    #[test]
    fn runs_collapse_after_cleaning() {
        assert_eq!(compress("\x1b[33mw\x1b[0m\nw\nw\r\nx\n"), "w [×3]\r\nx\n");
    }

    #[test]
    fn two_equal_lines_and_blank_lines_stay() {
        assert_eq!(compress("w\nw\nx\n"), "w\nw\nx\n");
        assert_eq!(compress("a\n\n\n\n\nb\n"), "a\n\n\n\n\nb\n");
    }

    #[test]
    fn separated_equal_lines_are_kept() {
        assert_eq!(compress("w\nw\nx\nw\nw\n"), "w\nw\nx\nw\nw\n");
        assert_eq!(compress("w\nw\nw\nx\nw\nw\nw\n"), "w [×3]\nx\nw [×3]\n");
    }

    #[test]
    fn multibyte_text_survives() {
        assert_eq!(
            compress("\x1b[32mé✓日本\x1b[0m\né✓日本\né✓日本\nπ\rλ\n"),
            "é✓日本 [×3]\nλ\n"
        );
        assert_eq!(compress("\x1bé日\n"), "日\n");
    }

    #[test]
    fn unchanged_input_is_borrowed() {
        for s in ["", "plain\ntext\n", "a\na\nb\nb\n", "no newline"] {
            assert!(matches!(compress(s), Cow::Borrowed(b) if b == s), "{s:?}");
        }
    }

    #[test]
    fn cargo_like_output_shrinks_and_keeps_every_distinct_line() {
        let warning = "\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: unused variable: `x`\x1b[0m\n";
        let mut raw = String::new();
        raw.push_str("\x1b[1m\x1b[92m   Compiling\x1b[0m foo v0.1.0 (/work/foo)\n");
        for i in 1..=60 {
            raw.push_str(&format!(
                "\r\x1b[K\x1b[1m\x1b[96m    Building\x1b[0m [{:<20}] {i}/60: foo",
                "=".repeat(i / 3)
            ));
        }
        raw.push('\n');
        for _ in 0..50 {
            raw.push_str(warning);
        }
        raw.push_str("\x1b[1m\x1b[92m    Finished\x1b[0m `dev` profile in 4.20s\n");

        let out = compress(&raw);
        assert!(!out.contains(['\x1b', '\r']));
        let distinct = |s: &str| {
            s.lines()
                .map(|l| l.split(" [×").next().unwrap_or(l).to_owned())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            distinct(&out),
            BTreeSet::from([
                "   Compiling foo v0.1.0 (/work/foo)".to_owned(),
                "    Building [====================] 60/60: foo".to_owned(),
                "warning: unused variable: `x`".to_owned(),
                "    Finished `dev` profile in 4.20s".to_owned(),
            ])
        );
        assert!(out.contains("warning: unused variable: `x` [×50]\n"));
        assert_eq!((raw.len(), out.len()), (BEFORE, AFTER));
    }

    const BEFORE: usize = 6420;
    const AFTER: usize = 156;
}
