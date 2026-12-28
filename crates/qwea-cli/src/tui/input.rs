//! The text the user is writing: a cursor, several lines, and the messages before it.

use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation as _;

use super::look::cells;

/// Earlier messages kept.
const PAST: usize = 500;
/// Columns left of every row but the first.
pub(super) const INDENT: usize = 2;

#[derive(Debug, Default)]
pub(super) struct Input {
    text: String,
    /// Byte offset, always between two graphemes.
    cursor: usize,
    /// Column that Up and Down aim for.
    goal: Option<usize>,
    /// Width of the rows and of what stands before the first one, as of the last draw.
    layout: (usize, usize),
    /// Earlier messages, oldest first.
    past: Vec<String>,
    /// The one of them that is shown.
    at: Option<usize>,
    /// What the user was writing before looking at them.
    draft: String,
}

/// Whether a grapheme is part of a word; the marks on a letter do not count.
fn is_word(g: &str) -> bool {
    g.starts_with(char::is_alphanumeric)
}

impl Input {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Replace the text; the cursor goes to its end.
    pub(super) fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
        self.goal = None;
    }

    pub(super) fn clear(&mut self) {
        self.set("");
        self.at = None;
    }

    pub(super) fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        // The new text can join the mark behind it.
        self.settle();
        self.goal = None;
    }

    /// Move the cursor out of a grapheme.
    fn settle(&mut self) {
        let mut ends = self.text.grapheme_indices(true).map(|(i, g)| i + g.len());
        if self.cursor > 0 {
            self.cursor = ends.find(|e| *e >= self.cursor).unwrap_or(self.text.len());
        }
    }

    /// Take the text to send it. What the user was writing before bringing it back returns.
    pub(super) fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        let draft = std::mem::take(&mut self.draft);
        let recalled = self.at.take().is_some();
        self.set(if recalled { draft } else { String::new() });
        text
    }

    /// Forget the earlier messages.
    pub(super) fn forget(&mut self) {
        self.past.clear();
        self.at = None;
    }

    /// Put `text`, which was not sent after all, before what the user is writing now.
    pub(super) fn give_back(&mut self, text: &str) {
        if self.at.is_some_and(|i| self.past[i] == self.text) {
            // Only looked at, and still there with Up.
            self.take();
        }
        let gap = if text.is_empty() || self.is_empty() {
            ""
        } else {
            "\n"
        };
        self.set(format!("{text}{gap}{}", self.text));
    }

    /// Up can bring `text` back.
    pub(super) fn remember(&mut self, text: &str) {
        if self.past.last().is_some_and(|l| l == text) {
            return;
        }
        if self.past.len() == PAST {
            self.past.remove(0);
        }
        self.past.push(text.to_owned());
        self.at = None;
    }

    fn left(&self) -> usize {
        let mut before = self.text[..self.cursor].grapheme_indices(true);
        before.next_back().map_or(0, |(i, _)| i)
    }

    fn right(&self) -> usize {
        let next = self.text[self.cursor..].graphemes(true).next();
        self.cursor + next.map_or(0, str::len)
    }

    fn word_left(&self) -> usize {
        let marks = self.text[..self.cursor].grapheme_indices(true).rev();
        let mut marks = marks.skip_while(|(_, g)| !is_word(g)).peekable();
        let mut to = 0;
        while let Some((i, _)) = marks.next_if(|(_, g)| is_word(g)) {
            to = i;
        }
        to
    }

    fn word_right(&self) -> usize {
        let marks = self.text[self.cursor..].graphemes(true);
        let mut seen = false;
        let passed = marks.take_while(|g| {
            let word = is_word(g);
            let go_on = word || !seen;
            seen |= word;
            go_on
        });
        self.cursor + passed.map(str::len).sum::<usize>()
    }

    /// The line, between two newlines, that the cursor is in.
    fn line(&self) -> Range<usize> {
        let start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let end = self.text[self.cursor..].find('\n');
        start..end.map_or(self.text.len(), |i| self.cursor + i)
    }

    fn go(&mut self, to: usize) {
        self.cursor = to;
        self.settle();
        self.goal = None;
    }

    fn delete(&mut self, range: Range<usize>) {
        let start = range.start;
        self.text.replace_range(range, "");
        self.go(start);
    }

    /// Put `text` in place of the file name around the cursor that begins at `start`.
    pub(super) fn complete(&mut self, start: usize, text: &str) {
        let in_name = |c: char| c.is_alphanumeric() || "/._-".contains(c);
        let rest = &self.text[self.cursor..];
        let end = self.cursor + rest.find(|c| !in_name(c)).unwrap_or(rest.len());
        self.delete(start..end);
        self.insert(text);
    }

    /// Handle an editing key; `true` when it was one.
    pub(super) fn key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        let by_word = ctrl || alt;
        match k.code {
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Enter if alt || shift => self.insert("\n"),
            KeyCode::Enter if self.text[..self.cursor].ends_with('\\') => {
                self.delete(self.cursor - 1..self.cursor);
                self.insert("\n");
            }
            KeyCode::Char('a') if ctrl => self.go(self.line().start),
            KeyCode::Char('e') if ctrl => self.go(self.line().end),
            KeyCode::Home if !ctrl && !self.is_empty() => self.go(self.line().start),
            KeyCode::End if !ctrl && !self.is_empty() => self.go(self.line().end),
            KeyCode::Char('b') if alt => self.go(self.word_left()),
            KeyCode::Char('f') if alt => self.go(self.word_right()),
            KeyCode::Left if by_word => self.go(self.word_left()),
            KeyCode::Right if by_word => self.go(self.word_right()),
            KeyCode::Left => self.go(self.left()),
            KeyCode::Right => self.go(self.right()),
            KeyCode::Char('w') if ctrl => self.delete(self.word_left()..self.cursor),
            KeyCode::Backspace if by_word => self.delete(self.word_left()..self.cursor),
            KeyCode::Backspace if !self.is_empty() => self.delete(self.left()..self.cursor),
            KeyCode::Char('d') if ctrl && !self.is_empty() => {
                self.delete(self.cursor..self.right());
            }
            KeyCode::Delete => self.delete(self.cursor..self.right()),
            KeyCode::Char('k') if ctrl => self.delete(self.cursor..self.line().end),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => return false,
        }
        true
    }

    /// Up or Down: to the next row, and past the first or last one to another message. `true`
    /// when it brought one back.
    pub(super) fn vertical(&mut self, up: bool) -> bool {
        let (width, lead) = self.layout;
        let rows = self.rows(width, lead);
        let (y, x) = self.place(&rows, lead);
        let to = if up {
            y.checked_sub(1)
        } else {
            Some(y + 1).filter(|t| *t < rows.len())
        };
        let Some(to) = to else {
            return self.recall(up);
        };
        let goal = self.goal.unwrap_or(x);
        let row = rows[to].clone();
        // The end of a row that goes on is the start of the next one.
        let goes_on = rows.get(to + 1).is_some_and(|n| n.start == row.end);
        let mut column = if to == 0 { lead } else { INDENT };
        let mut at = row.start;
        for (i, g) in self.text[row.clone()].grapheme_indices(true) {
            let end = row.start + i + g.len();
            column += cells(g);
            if column > goal || (goes_on && end == row.end) {
                break;
            }
            at = end;
        }
        self.cursor = at;
        self.goal = Some(goal);
        false
    }

    fn recall(&mut self, older: bool) -> bool {
        if let Some(i) = self.at {
            // Keep what was changed in it.
            self.past[i].clone_from(&self.text);
        }
        let to = match self.at {
            None if older => self.past.len().checked_sub(1),
            Some(i) if older => i.checked_sub(1),
            Some(i) if i + 1 < self.past.len() => Some(i + 1),
            Some(_) => {
                self.at = None;
                let draft = std::mem::take(&mut self.draft);
                self.set(draft);
                return true;
            }
            None => None,
        };
        let Some(to) = to else {
            return false;
        };
        if self.at.is_none() {
            self.draft = std::mem::take(&mut self.text);
        }
        self.at = Some(to);
        self.set(self.past[to].clone());
        true
    }

    /// Say how wide the rows are and what stands before the first one.
    pub(super) fn lay_out(&mut self, width: usize, lead: usize) {
        self.layout = (width, lead);
    }

    /// The parts of the text that share a row, broken after spaces where there are some.
    pub(super) fn rows(&self, width: usize, lead: usize) -> Vec<Range<usize>> {
        let mut rows = Vec::new();
        let mut start = 0;
        for line in self.text.split('\n') {
            let end = start + line.len();
            let (mut from, mut space) = (start, None);
            let mut used = if rows.is_empty() { lead } else { INDENT };
            for (i, g) in line.grapheme_indices(true) {
                let (at, w) = (start + i, cells(g));
                // A space may stand in the margin.
                if used + w > width + usize::from(g == " ") && at > from {
                    let cut = space.unwrap_or(at);
                    rows.push(from..cut);
                    from = cut;
                    space = None;
                    used = INDENT + cells(&self.text[cut..at]);
                }
                used += w;
                if g == " " {
                    space = Some(at + 1);
                }
            }
            rows.push(from..end);
            start = end + 1;
        }
        rows
    }

    /// Row and column of the cursor.
    pub(super) fn place(&self, rows: &[Range<usize>], lead: usize) -> (usize, usize) {
        let y = rows.iter().rposition(|r| r.start <= self.cursor);
        let y = y.unwrap_or(0);
        let start = rows.get(y).map_or(0, |r| r.start);
        let before = if y == 0 { lead } else { INDENT };
        (y, before + cells(&self.text[start..self.cursor]))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn input(text: &str) -> Input {
        let mut i = Input::default();
        i.lay_out(20, 2);
        i.insert(text);
        i
    }

    fn press(i: &mut Input, code: KeyCode, modifiers: KeyModifiers) {
        assert!(i.key(KeyEvent::new(code, modifiers)), "{code:?}");
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;

    #[test]
    fn text_is_edited_where_the_cursor_is() {
        let mut i = input("fix the bug");
        press(&mut i, KeyCode::Left, CTRL);
        for c in "old ".chars() {
            press(&mut i, KeyCode::Char(c), NONE);
        }
        assert_eq!(i.text(), "fix the old bug");
        press(&mut i, KeyCode::Char('w'), CTRL);
        assert_eq!(i.text(), "fix the bug");
        press(&mut i, KeyCode::Home, NONE);
        press(&mut i, KeyCode::Delete, NONE);
        assert_eq!(i.text(), "ix the bug");
        press(&mut i, KeyCode::Right, CTRL);
        press(&mut i, KeyCode::Char('k'), CTRL);
        assert_eq!(i.text(), "ix");
        press(&mut i, KeyCode::Backspace, NONE);
        assert_eq!((i.take().as_str(), i.cursor()), ("i", 0));
    }

    #[test]
    fn one_key_moves_over_a_whole_emoji() {
        let family = "👨‍👩‍👧";
        let mut i = input(&format!("a{family}b"));
        press(&mut i, KeyCode::Left, NONE);
        press(&mut i, KeyCode::Left, NONE);
        assert_eq!(i.cursor(), 1);
        press(&mut i, KeyCode::Delete, NONE);
        assert_eq!(i.text(), "ab");
        // A mark that joins the letter before it.
        press(&mut i, KeyCode::Char('\u{301}'), NONE);
        press(&mut i, KeyCode::Backspace, NONE);
        assert_eq!(i.text(), "b");
    }

    #[test]
    fn new_lines_in_four_ways() {
        let mut i = input("a");
        press(&mut i, KeyCode::Char('j'), CTRL);
        press(&mut i, KeyCode::Enter, KeyModifiers::ALT);
        press(&mut i, KeyCode::Enter, KeyModifiers::SHIFT);
        press(&mut i, KeyCode::Char('\\'), NONE);
        press(&mut i, KeyCode::Enter, NONE);
        assert_eq!(i.text(), "a\n\n\n\n");
        assert!(!i.key(KeyEvent::new(KeyCode::Enter, NONE)), "sends");
    }

    #[test]
    fn up_and_down_move_and_then_bring_messages_back() {
        let mut i = input("");
        i.remember("first");
        i.remember("second\nof two");
        i.remember("second\nof two");
        i.insert("draft");
        assert!(i.vertical(true));
        assert_eq!(i.text(), "second\nof two");
        assert!(!i.vertical(true), "to its first line");
        assert_eq!(i.cursor(), 6);
        assert!(i.vertical(true));
        assert_eq!(i.text(), "first");
        assert!(!i.vertical(true), "nothing older");
        assert!(i.vertical(false));
        assert!(i.vertical(false));
        assert_eq!(i.text(), "draft");
        assert!(!i.vertical(false));
    }

    #[test]
    fn a_draft_is_never_lost() {
        let mut i = input("draft");
        i.remember("old");
        i.vertical(true);
        assert_eq!(i.take(), "old");
        assert_eq!(i.text(), "draft");
        i.vertical(true);
        i.give_back("waiting");
        assert_eq!(i.text(), "waiting\ndraft");
        i.set("draft");
        i.vertical(true);
        i.insert("er");
        i.vertical(false);
        i.vertical(true);
        assert_eq!(i.text(), "older", "a change is kept");
        let mut i = input("");
        i.give_back("waiting");
        assert_eq!(i.text(), "waiting");
    }

    #[test]
    fn words_keep_their_marks() {
        let mut i = input("a cafe\u{301}s");
        press(&mut i, KeyCode::Char('w'), CTRL);
        assert_eq!(i.text(), "a ");
        press(&mut i, KeyCode::Char('w'), CTRL);
        assert_eq!(i.text(), "");
    }

    #[test]
    fn the_column_survives_a_short_line() {
        let mut i = input("long line\nab\nlong line");
        i.vertical(true);
        assert_eq!(i.cursor(), 12);
        i.vertical(true);
        assert_eq!(i.cursor(), 9);
    }

    #[test]
    fn rows_hold_all_text_at_every_width() {
        let text = "some words 日本語 and averyveryverylongone\n\n  x  ";
        for width in 0..50 {
            let mut i = input(text);
            i.lay_out(width, 2);
            let rows = i.rows(width, 2);
            let parts: Vec<_> = rows.iter().map(|r| &i.text()[r.clone()]).collect();
            assert_eq!(parts.concat(), text.replace('\n', ""));
            for (r, part) in rows.iter().zip(&parts) {
                let fits = INDENT + cells(part) <= width + 1;
                assert!(
                    fits || part.graphemes(true).count() <= 1,
                    "{r:?} at {width}"
                );
            }
            for _ in 0..80 {
                let before = i.cursor();
                let y = i.place(&rows, 2).0;
                i.vertical(true);
                assert_eq!(i.place(&rows, 2).0, y.saturating_sub(1), "at {width}");
                assert!(y == 0 || i.cursor() < before);
            }
        }
        assert_eq!(
            input("hello wonderful world").rows(12, 2),
            [0..6, 6..16, 16..21]
        );
    }
}
