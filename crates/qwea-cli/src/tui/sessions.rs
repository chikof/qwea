//! The list of earlier sessions, to continue one of them.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qwea_agent::SessionInfo;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::look::{BLOCK, BLUE, FAINT, MUTED, NAME, TEXT, YELLOW, cut, fg, filled, width};
use super::look::{clean, to_u16};
use super::status_line::short_model;
use crate::table::ago;

#[derive(Debug)]
struct Entry {
    info: SessionInfo,
    title: String,
    dir: String,
    model: String,
    /// What the search looks at.
    haystack: String,
}

#[derive(Debug)]
pub(super) struct Picker {
    entries: Vec<Entry>,
    here: PathBuf,
    everywhere: bool,
    query: String,
    selected: usize,
    /// What is lost by leaving this session.
    warning: Option<String>,
}

/// What a key did.
pub(super) enum Picked {
    Nothing,
    Closed,
    Session(SessionInfo),
}

impl Picker {
    pub(super) fn new(
        sessions: Vec<SessionInfo>,
        here: &Path,
        query: &str,
        warning: Option<String>,
    ) -> Self {
        let home = std::env::home_dir();
        let entries = sessions.into_iter().map(|info| {
            let dir = info.cwd.as_deref().map_or_else(String::new, |d| {
                let below = home.as_deref().and_then(|h| d.strip_prefix(h).ok());
                match below {
                    Some(rest) => format!("~/{}", rest.display()),
                    None => d.display().to_string(),
                }
            });
            let title = clean(&info.title, false);
            let dir = clean(&dir, false);
            let model = short_model(&clean(&info.model, false));
            Entry {
                haystack: format!("{title} {dir} {model} {}", info.id).to_lowercase(),
                title,
                dir,
                model,
                info,
            }
        });
        let entries: Vec<_> = entries.collect();
        let is_here = |e: &Entry| e.info.cwd.as_deref() == Some(here);
        Self {
            everywhere: !entries.iter().any(is_here),
            here: here.to_owned(),
            entries,
            query: clean(query, false),
            selected: 0,
            warning,
        }
    }

    fn found(&self) -> Vec<&Entry> {
        let query = self.query.to_lowercase();
        let fits = |e: &&Entry| {
            (self.everywhere || e.info.cwd.as_deref() == Some(&self.here))
                && query.split_whitespace().all(|w| e.haystack.contains(w))
        };
        self.entries.iter().filter(fits).collect()
    }

    pub(super) fn step(&mut self, up: bool, by: usize) {
        let last = self.found().len().saturating_sub(1);
        self.selected = if up {
            self.selected.saturating_sub(by)
        } else {
            (self.selected + by).min(last)
        };
    }

    pub(super) fn search(&mut self, more: &str) {
        self.query.push_str(&clean(more, false));
        self.selected = 0;
    }

    pub(super) fn key(&mut self, k: KeyEvent) -> Picked {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => return Picked::Closed,
            KeyCode::Char('c' | 'd') if ctrl => return Picked::Closed,
            KeyCode::Enter => {
                if let Some(e) = self.found().get(self.selected) {
                    return Picked::Session(e.info.clone());
                }
            }
            KeyCode::Up => self.step(true, 1),
            KeyCode::Down => self.step(false, 1),
            KeyCode::PageUp => self.step(true, 10),
            KeyCode::PageDown => self.step(false, 10),
            KeyCode::Tab => {
                self.everywhere = !self.everywhere;
                self.selected = 0;
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                self.query.clear();
                self.selected = 0;
            }
            KeyCode::Char(c) if !ctrl && !k.modifiers.contains(KeyModifiers::ALT) => {
                self.search(c.encode_utf8(&mut [0; 4]));
            }
            _ => {}
        }
        Picked::Nothing
    }

    pub(super) fn render(&self, f: &mut Frame<'_>, area: Rect) {
        let max = usize::from(area.width);
        let found = self.found();
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let place = if self.everywhere {
            "all directories"
        } else {
            "this directory"
        };
        let head = vec![
            Span::styled(" Sessions  ", bold),
            Span::styled(format!("{} in {place}", found.len()), fg(BLUE)),
            Span::styled(
                "  Enter continues, Tab all or this directory, Esc closes",
                fg(MUTED),
            ),
        ];
        let query = if self.query.is_empty() {
            Span::styled("Type to search", fg(MUTED))
        } else {
            Span::styled(self.query.clone(), fg(TEXT))
        };
        let mut lines = vec![
            Line::from(cut(head, max)),
            filled(vec![Span::styled(" › ", fg(BLUE)), query], max, BLOCK),
        ];
        if let Some(w) = &self.warning {
            lines.push(Line::from(cut(
                vec![Span::styled(format!(" {w}"), fg(YELLOW))],
                max,
            )));
        }
        lines.push(Line::default());
        let room = usize::from(area.height).saturating_sub(lines.len()).max(1);
        let first = (self.selected + 1).saturating_sub(room);
        if found.is_empty() {
            let text = if self.entries.is_empty() {
                " No earlier sessions"
            } else {
                " Nothing found. Tab also searches the other directories."
            };
            lines.push(Line::from(cut(vec![Span::styled(text, fg(MUTED))], max)));
        }
        let now = SystemTime::now();
        for (i, e) in found.iter().enumerate().skip(first).take(room) {
            let mut right = Vec::new();
            if self.everywhere {
                right.push(Span::styled(format!("{}  ", e.dir), fg(NAME)));
            }
            let age = now.duration_since(e.info.modified).unwrap_or_default();
            right.push(Span::styled(
                format!("{}  {:>10} ", e.model, ago(age)),
                fg(MUTED),
            ));
            let right = cut(right, max / 2);
            let chosen = i == self.selected;
            let mark = if chosen { " › " } else { "   " };
            let left = vec![
                Span::styled(mark, fg(BLUE)),
                Span::styled(e.title.clone(), if chosen { bold } else { Style::new() }),
            ];
            let mut line = cut(left, max.saturating_sub(width(&right) + 1));
            let gap = max.saturating_sub(width(&line) + width(&right));
            line.push(Span::raw(" ".repeat(gap)));
            line.extend(right);
            lines.push(if chosen {
                filled(line, max, FAINT)
            } else {
                Line::from(cut(line, max))
            });
        }
        f.render_widget(Paragraph::new(lines), area);
        let x = area.x + 3 + to_u16(width(&[Span::raw(self.query.as_str())]));
        if area.height > 1 && area.width > 0 {
            f.set_cursor_position((x.min(area.right() - 1), area.y + 1));
        }
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn session(id: &str, title: &str, cwd: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            title: title.into(),
            model: "claude-haiku-4-5".into(),
            cwd: Some(cwd.into()),
            modified: SystemTime::now() - Duration::from_secs(7300),
        }
    }

    fn picker() -> Picker {
        let all = vec![
            session("a1", "Fix the\x1b[2J parser", "/w/one"),
            session("b2", "Write docs", "/w/two"),
            session("c3", "Parser tests", "/w/one"),
        ];
        Picker::new(all, Path::new("/w/one"), "", Some("Stops 1 job".into()))
    }

    fn screen(p: &Picker, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        t.draw(|f| p.render(f, f.area())).expect("draw");
        t.backend().to_string()
    }

    fn press(p: &mut Picker, code: KeyCode) -> Picked {
        p.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn a_session_is_found_and_chosen() {
        let mut p = picker();
        let all = screen(&p, 90, 12);
        assert!(all.contains("2 in this directory") && all.contains("2 h ago"));
        assert!(all.contains("Fix the[2J parser") && all.contains("Stops 1 job"));
        assert!(!all.contains("Write docs"));
        for c in "PARS te".chars() {
            press(&mut p, KeyCode::Char(c));
        }
        let Picked::Session(s) = press(&mut p, KeyCode::Enter) else {
            panic!("nothing chosen");
        };
        assert_eq!(&*s.id, "c3");
        p.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        press(&mut p, KeyCode::Tab);
        press(&mut p, KeyCode::Down);
        let all = screen(&p, 90, 12);
        assert!(
            all.contains("› Write docs") && all.contains("/w/two"),
            "{all}"
        );
        p.search("nothing like it");
        assert!(matches!(press(&mut p, KeyCode::Enter), Picked::Nothing));
        assert!(matches!(press(&mut p, KeyCode::Esc), Picked::Closed));
    }

    #[test]
    fn it_draws_at_every_size() {
        let mut p = picker();
        p.step(false, 9);
        for (w, h) in (1..60).flat_map(|w| (1..9).map(move |h| (w, h))) {
            screen(&p, w, h);
        }
        assert!(screen(&p, 60, 5).contains("› Parser tests"));
    }
}
