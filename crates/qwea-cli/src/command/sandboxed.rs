//! `qwea sandboxed`: confine this process, then become the shell; or watch over a confined one.

use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::PathBuf;
use std::process::Command;

use crate::cli_error::CliError;

/// Run `command` unable to change anything. Where that cannot be had it ends like one that tried
/// more, and the caller asks.
pub(crate) fn look(command: &str) -> ! {
    let mut sh = Command::new("sh");
    sh.arg("-c").arg(command);
    let status = match qwea_proc::look_only(sh) {
        Ok(Some(status)) => status,
        Ok(None) => qwea_proc::die_by(qwea_proc::SIGUSR2),
        Err(e) => {
            eprintln!("{}", CliError::Sandbox(e));
            qwea_proc::die_by(qwea_proc::SIGUSR2)
        }
    };
    match status.signal() {
        Some(s) => qwea_proc::die_by(s),
        None => std::process::exit(status.code().unwrap_or(1)),
    }
}

pub(crate) fn run(write: &[PathBuf], command: &str) -> Result<(), CliError> {
    // The limit belongs to this thread; `exec` keeps this one and ends the others.
    qwea_proc::confine_writes(write).map_err(CliError::Sandbox)?;
    Err(CliError::Sandbox(
        Command::new("sh").arg("-c").arg(command).exec(),
    ))
}
