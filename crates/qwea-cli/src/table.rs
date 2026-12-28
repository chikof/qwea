//! Plain-text rendering for the terminal.

use std::time::Duration;

/// `s` with control characters escaped (`\u{1b}`, `\n`), so data from the router cannot drive
/// the terminal or break the layout.
pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// `5 min ago`.
pub(crate) fn ago(t: Duration) -> String {
    let mins = t.as_secs() / 60;
    match mins {
        0 => "now".to_owned(),
        1..60 => format!("{mins} min ago"),
        60..1440 => format!("{} h ago", mins / 60),
        1440..2880 => "yesterday".to_owned(),
        _ => format!("{} days ago", mins / 1440),
    }
}

/// Render `rows` under `header` with padded columns: first column left-aligned, the rest right.
/// Cells are [`escape`]d.
pub(crate) fn render(header: &[&str], rows: &[Vec<String>]) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|c| escape(c)).collect())
        .collect();
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in &rows {
        for (w, c) in widths.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |cells: &[String]| {
        let mut out = String::new();
        for (i, (c, w)) in cells.iter().zip(&widths).enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            if i == 0 {
                out.push_str(&format!("{c:<w$}"));
            } else {
                out.push_str(&format!("{c:>w$}"));
            }
        }
        out.trim_end().to_owned()
    };
    let head: Vec<String> = header.iter().map(|h| (*h).to_owned()).collect();
    let mut out = line(&head);
    for r in &rows {
        out.push('\n');
        out.push_str(&line(r));
    }
    out
}

#[cfg(test)]
mod test {
    use super::render;

    #[test]
    fn pads_to_widest_cell() {
        let t = render(
            &["name", "n"],
            &[
                vec!["a".into(), "10".into()],
                vec!["long".into(), "2".into()],
            ],
        );
        assert_eq!(t, "name   n\na     10\nlong   2");
    }

    #[test]
    fn escapes_control_characters() {
        let t = render(&["m"], &[vec!["\u{1b}]0;x\u{7}\nab\u{9b}".into()]]);
        assert_eq!(t, "m\n\\u{1b}]0;x\\u{7}\\nab\\u{9b}");
    }
}
