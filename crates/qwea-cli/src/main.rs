//! `qwea`: run and administer the pooling router.

mod admin_client;
mod cli;
mod cli_error;
mod command;
mod cost;
mod models;
mod saved_approvals;
mod table;
mod tui;

use std::process::ExitCode;

use clap::Parser as _;

#[tokio::main]
async fn main() -> ExitCode {
    match command::run(cli::Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}
