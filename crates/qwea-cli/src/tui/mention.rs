//! The list of files above the input while `@` and a part of a name are typed.

use std::mem;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;

use super::input::Input;
use super::menu;

/// Files offered at once.
const SHOWN: usize = 10;

/// A path and how it is searched: in lower case.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    lower: String,
    path: String,
}

impl From<String> for Entry {
    fn from(path: String) -> Self {
        Self {
            lower: path.to_lowercase(),
            path,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Mention {
    /// Files and directories of the project, as of the last look.
    files: Vec<Entry>,
    /// The last key changed the text by hand. A mention that is only passed, brought back or
    /// pasted opens nothing.
    typing: bool,
    /// Look again: a new mention began.
    wanted: bool,
    /// Where the `@` before the cursor is, and what follows it.
    typed: Option<(usize, String)>,
    /// Best first.
    found: Vec<String>,
    selected: usize,
    /// Closed for the mention that begins here.
    closed: Option<usize>,
}

/// How badly the path `lower` fits `query`; `None`: not at all.
fn misfit(lower: &str, query: &str) -> Option<(u8, usize)> {
    let whole = lower.trim_end_matches('/');
    let name = whole.rsplit('/').next().unwrap_or(whole);
    let class = if name.starts_with(query) {
        0
    } else if name.contains(query) {
        1
    } else if lower.contains(query) {
        2
    } else {
        // Its letters, in this order.
        let mut rest = lower.chars();
        query.chars().all(|q| rest.any(|c| c == q)).then_some(3)?
    };
    Some((class, lower.len()))
}

impl Mention {
    /// Follow what is typed.
    pub(super) fn update(&mut self, input: &Input) {
        let before = &input.text()[..input.cursor()];
        let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
        let typed = word
            .strip_prefix('@')
            .map(|q| (before.len() - word.len(), q.to_lowercase()));
        if typed == self.typed {
            return;
        }
        let start = |t: &Option<(usize, String)>| t.as_ref().map(|(at, _)| *at);
        if start(&typed) != start(&self.typed) {
            self.closed = None;
            self.wanted = typed.is_some();
        }
        self.typed = typed;
        self.search();
    }

    fn search(&mut self) {
        self.selected = 0;
        self.found.clear();
        let Some((_, query)) = &self.typed else {
            return;
        };
        let mut fits: Vec<_> = self
            .files
            .iter()
            .filter_map(|e| Some((misfit(&e.lower, query)?, &e.path)))
            .collect();
        if fits.len() > SHOWN {
            fits.select_nth_unstable(SHOWN);
            fits.truncate(SHOWN);
        }
        fits.sort_unstable();
        self.found.extend(fits.into_iter().map(|(_, p)| p.clone()));
    }

    /// Whether the files should be listed now; asks once per mention.
    pub(super) fn wants_files(&mut self) -> bool {
        self.typing && mem::take(&mut self.wanted)
    }

    /// Text came that nobody typed.
    pub(super) fn close(&mut self) {
        self.typing = false;
    }

    pub(super) fn set_files(&mut self, files: Vec<Entry>) {
        if files == self.files {
            return;
        }
        self.files = files;
        self.search();
    }

    fn is_open(&self) -> bool {
        let at = self.typed.as_ref().map(|(at, _)| *at);
        self.typing && at.is_some() && at != self.closed && !self.found.is_empty()
    }

    /// Handle a key; `true` when it needs nothing more. Tab and Enter put the path in place of
    /// what was typed.
    pub(super) fn key(&mut self, k: KeyEvent, input: &mut Input) -> bool {
        self.update(input);
        if !self.is_open() || !k.modifiers.is_empty() || !self.choose(k, input) {
            let plain = !k
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            self.typing = plain && matches!(k.code, KeyCode::Char(_) | KeyCode::Backspace);
            return false;
        }
        true
    }

    fn choose(&mut self, k: KeyEvent, input: &mut Input) -> bool {
        let last = self.found.len() - 1;
        match (k.code, &self.typed) {
            (KeyCode::Up, _) => {
                self.selected = self.selected.checked_sub(1).unwrap_or(last);
            }
            (KeyCode::Down, _) => {
                self.selected = if self.selected == last {
                    0
                } else {
                    self.selected + 1
                };
            }
            (KeyCode::Esc, Some((at, _))) => self.closed = Some(*at),
            (KeyCode::Tab | KeyCode::Enter, Some((at, _))) => {
                let path = &self.found[self.selected];
                let quote = if path.contains(char::is_whitespace) {
                    "\""
                } else {
                    ""
                };
                input.complete(*at, &format!("{quote}{path}{quote} "));
            }
            _ => return false,
        }
        true
    }

    /// Draw the files above the row `below`.
    pub(super) fn render(&self, f: &mut Frame<'_>, below: Rect) {
        if self.is_open() {
            let rows = self.found.iter().map(|p| (p.clone(), String::new()));
            menu::list(f, &rows.collect::<Vec<_>>(), self.selected, below);
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn press(m: &mut Mention, input: &mut Input, code: KeyCode) -> bool {
        let k = KeyEvent::new(code, KeyModifiers::NONE);
        let taken = m.key(k, input) || input.key(k);
        m.update(input);
        taken
    }

    fn typed(m: &mut Mention, input: &mut Input, text: &str) {
        for c in text.chars() {
            press(m, input, KeyCode::Char(c));
        }
    }

    fn mention() -> Mention {
        let files = [
            "docs/",
            "docs/state chart.md",
            "src/estate.rs",
            "src/state.rs",
            "src/state/",
            "src/state/log.rs",
            "src/tui/input.rs",
        ];
        Mention {
            files: files.map(|f| f.to_owned().into()).into(),
            ..Mention::default()
        }
    }

    #[test]
    fn the_best_name_comes_first_and_replaces_what_was_typed() {
        let (mut m, mut input) = (mention(), Input::default());
        typed(&mut m, &mut input, "see @STATE");
        assert!(m.wants_files() && !m.wants_files(), "once per mention");
        assert_eq!(
            m.found,
            [
                "src/state/",
                "src/state.rs",
                "docs/state chart.md",
                "src/estate.rs",
                "src/state/log.rs"
            ]
        );
        press(&mut m, &mut input, KeyCode::Down);
        press(&mut m, &mut input, KeyCode::Enter);
        assert_eq!(input.text(), "see src/state.rs ");
        typed(&mut m, &mut input, "and @chart");
        press(&mut m, &mut input, KeyCode::Tab);
        assert_eq!(
            input.text(),
            "see src/state.rs and \"docs/state chart.md\" "
        );
        typed(&mut m, &mut input, "@stin");
        assert_eq!(m.found, ["src/tui/input.rs"], "letters in order");
    }

    #[test]
    fn other_text_is_left_alone() {
        let (mut m, mut input) = (mention(), Input::default());
        typed(&mut m, &mut input, "me@state");
        assert!(!press(&mut m, &mut input, KeyCode::Enter));
        typed(&mut m, &mut input, " @nothing-like-it");
        assert!(!press(&mut m, &mut input, KeyCode::Enter));
        input.clear();
        typed(&mut m, &mut input, "@state");
        assert!(press(&mut m, &mut input, KeyCode::Esc));
        typed(&mut m, &mut input, ".");
        assert!(!press(&mut m, &mut input, KeyCode::Enter), "stays closed");
        typed(&mut m, &mut input, " @state");
        assert!(press(&mut m, &mut input, KeyCode::Enter), "the next opens");
    }

    #[test]
    fn only_typing_opens_the_list() {
        let (mut m, mut input) = (mention(), Input::default());
        input.set("fix @state");
        m.update(&input);
        assert!(!press(&mut m, &mut input, KeyCode::Up), "brought back");
        press(&mut m, &mut input, KeyCode::Left);
        assert!(!press(&mut m, &mut input, KeyCode::Enter), "passed");
        typed(&mut m, &mut input, "t");
        assert!(m.is_open());
        m.close();
        assert!(!press(&mut m, &mut input, KeyCode::Enter), "pasted");
    }

    #[test]
    fn the_rest_of_the_name_is_replaced_too() {
        let (mut m, mut input) = (mention(), Input::default());
        typed(&mut m, &mut input, "(see @statee.rs)");
        for _ in 0..5 {
            press(&mut m, &mut input, KeyCode::Left);
        }
        press(&mut m, &mut input, KeyCode::Backspace);
        assert_eq!(m.found[0], "src/state/");
        press(&mut m, &mut input, KeyCode::Down);
        press(&mut m, &mut input, KeyCode::Tab);
        assert_eq!(input.text(), "(see src/state.rs )");
    }

    #[test]
    fn files_that_arrive_late_are_offered() {
        let (mut m, mut input) = (Mention::default(), Input::default());
        typed(&mut m, &mut input, "@a");
        assert!(!m.is_open());
        m.set_files(vec!["a.rs".to_owned().into()]);
        assert!(press(&mut m, &mut input, KeyCode::Tab));
        assert_eq!(input.text(), "a.rs ");
    }
}
