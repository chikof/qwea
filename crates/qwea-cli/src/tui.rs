//! `qwea agent --tui`: full-screen terminal UI over the agent's `UiEvent` channel.

pub(crate) use run::run;
pub(crate) use state::State;
pub(crate) use terminal::{restore, running};

mod agents;
mod ask;
mod clipboard;
mod git;
mod input;
mod log;
mod look;
mod mention;
mod menu;
mod notice;
mod picture;
mod rewind;
mod run;
mod screen;
mod sessions;
mod state;
mod status_line;
mod step;
mod tasks;
mod terminal;
#[cfg(test)]
mod test;
mod ui;
