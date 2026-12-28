//! What the UI turns on in the terminal, and how it gives the terminal back.

use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{DisableBracketedPaste, DisableFocusChange, PopKeyboardEnhancementFlags};

/// The full-screen UI handles SIGTERM itself from here on.
pub(super) static RUNNING: AtomicBool = AtomicBool::new(false);

pub(crate) fn running() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

/// Mouse buttons and the wheel, without the movements crossterm would ask for too: each of them
/// would redraw the screen. tmux with `mouse on` drops the wheel unless a program asks for it.
pub(super) const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1000l";

/// Turn off what [`run`](fn@super::run) turned on in the terminal, apart from what ratatui restores.
pub(super) fn input_modes_off() {
    let mut out = io::stdout();
    let _ = crossterm::execute!(
        out,
        PopKeyboardEnhancementFlags,
        DisableFocusChange,
        DisableBracketedPaste
    );
    let _ = out
        .write_all(MOUSE_OFF.as_bytes())
        .and_then(|()| out.flush());
}

/// Give the terminal back, for an exit that does not go through [`run`](fn@super::run).
pub(crate) fn restore() {
    input_modes_off();
    ratatui::restore();
}
