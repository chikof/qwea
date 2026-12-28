//! Tells a user who is not looking that qwea waits for them.

use std::time::{Duration, Instant};

/// Without a key for this long the user counts as gone, when the terminal does not say.
const IDLE: Duration = Duration::from_secs(10);
/// The end of a shorter turn is not worth a word.
const LONG_TURN: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) struct Notice {
    on: bool,
    /// Whether the window has the focus; `None`: the terminal has not said so far. tmux passes
    /// it on only with `focus-events on`.
    focus: Option<bool>,
    last_key: Instant,
    /// Since when the question that was announced is on screen.
    asked: Option<Instant>,
}

impl Notice {
    pub(super) fn new(on: bool, now: Instant) -> Self {
        Self {
            on,
            focus: None,
            last_key: now,
            asked: None,
        }
    }

    pub(super) fn focus(&mut self, focus: bool) {
        self.focus = Some(focus);
    }

    /// The user did something.
    pub(super) fn active(&mut self, now: Instant) {
        self.last_key = now;
    }

    fn away(&self, now: Instant) -> bool {
        match self.focus {
            Some(focus) => !focus,
            None => now.saturating_duration_since(self.last_key) >= IDLE,
        }
    }

    /// The question on screen since `shown`, if any; `true` once for each, when the user is not
    /// there to see it.
    pub(super) fn question(&mut self, shown: Option<Instant>, now: Instant) -> bool {
        let tell = self.on && shown.is_some() && shown != self.asked && self.away(now);
        if tell {
            self.asked = shown;
        }
        tell
    }

    /// A turn that took `took` ended; `true` when the user should hear of it.
    pub(super) fn turn(&self, took: Duration, now: Instant) -> bool {
        self.on && took >= LONG_TURN && self.away(now)
    }
}

/// What makes the terminal show `text` as a notification of the desktop, and a bell, with which
/// tmux marks the window. Terminals ignore what they do not know.
pub(super) fn escape(text: &str, kitty: bool, tmux: bool) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    let osc = if kitty {
        // kitty itself knows whether the user looks at its window, but not which one of tmux.
        let when = if tmux { "" } else { ":o=unfocused" };
        format!("\x1b]99;i=qwea{when};{text}\x1b\\")
    } else {
        format!("\x1b]9;{text}\x1b\\")
    };
    if tmux {
        let inner = osc.replace('\x1b', "\x1b\x1b");
        format!("\x1bPtmux;{inner}\x1b\\\x07")
    } else {
        format!("{osc}\x07")
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn each_question_is_announced_once_to_a_user_who_is_away() {
        let t = Instant::now();
        let mut n = Notice::new(true, t);
        let (first, second, third) = (Some(t), Some(t + 12 * S), Some(t + 15 * S));
        assert!(!n.question(first, t + S), "just typed");
        assert!(n.question(first, t + 10 * S));
        assert!(!n.question(first, t + 11 * S), "once");
        assert!(!n.question(None, t + 12 * S));
        assert!(n.question(second, t + 13 * S), "the next one in the queue");
        n.active(t + 14 * S);
        assert!(!n.question(third, t + 15 * S));
        n.focus(true);
        assert!(!n.question(third, t + 99 * S), "reads for long");
        n.focus(false);
        assert!(n.question(third, t + 99 * S), "looks at another window");
        let mut off = Notice::new(false, t);
        assert!(!off.question(first, t + 99 * S));
    }

    #[test]
    fn only_a_long_turn_is_announced() {
        let t = Instant::now();
        let mut n = Notice::new(true, t);
        assert!(!n.turn(9 * S, t + 60 * S));
        assert!(n.turn(10 * S, t + 60 * S));
        n.focus(true);
        assert!(!n.turn(10 * S, t + 60 * S));
    }

    #[test]
    fn the_text_cannot_end_the_sequence() {
        assert_eq!(
            escape("a\x1b\\b\x07", true, false),
            "\x1b]99;i=qwea:o=unfocused;a\\b\x1b\\\x07"
        );
        assert_eq!(
            escape("a", true, true),
            "\x1bPtmux;\x1b\x1b]99;i=qwea;a\x1b\x1b\\\x1b\\\x07"
        );
        assert_eq!(
            escape("a", false, true),
            "\x1bPtmux;\x1b\x1b]9;a\x1b\x1b\\\x1b\\\x07"
        );
    }
}
