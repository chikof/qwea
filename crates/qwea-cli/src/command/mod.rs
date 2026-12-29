//! One module per command; `run` dispatches.

mod account;
pub(crate) mod agent;
mod key;
mod report;
mod router_serve;
mod sandboxed;
mod status;
mod usage;

use std::path::Path;

use qwea_router::RouterConfig;

use crate::cli::{AccountAction, Cli, Command, KeyAction, RouterAction};
use crate::cli_error::CliError;

/// Load, `edit` and save `config` under an exclusive `flock` on `<config>.lock`, so concurrent
/// CLI edits cannot lose each other's changes. Nothing is saved when `edit` fails.
fn edit_config<T>(
    config: &Path,
    edit: impl FnOnce(&mut RouterConfig) -> Result<T, CliError>,
) -> Result<T, CliError> {
    let mut lock_path = config.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_err = |source| CliError::Lock {
        path: lock_path.clone().into(),
        source,
    };
    if let Some(dir) = config.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(lock_err)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(lock_err)?;
    lock.lock().map_err(lock_err)?;
    let mut cfg = RouterConfig::load_for_edit(config)?;
    let out = edit(&mut cfg)?;
    cfg.save(config)?;
    // Dropping `lock` closes the file and releases the flock.
    Ok(out)
}

pub(crate) async fn run(cli: Cli) -> Result<(), CliError> {
    let config = cli.config.unwrap_or_else(RouterConfig::default_path);
    match cli.command {
        Command::Sandboxed {
            look: true,
            command,
            ..
        } => sandboxed::look(&command),
        Command::Sandboxed { write, command, .. } => sandboxed::run(&write, &command),
        Command::Router {
            action: RouterAction::Serve { json_logs },
        } => router_serve::run(&config, json_logs).await,
        Command::Account { action } => match action {
            AccountAction::Add { label, provider } => account::add(&config, &label, provider),
            AccountAction::Login {
                label,
                org,
                local,
                manual,
                provider,
            } => account::login(&config, &label, provider, org, local, manual).await,
            AccountAction::Import { label } => account::import(&config, &label),
            AccountAction::List => account::list(&config),
            AccountAction::Remove { label } => account::remove(&config, &label).await,
        },
        Command::Key { action } => match action {
            KeyAction::Create { label, admin } => key::create(&config, &label, admin),
            KeyAction::List => key::list(&config),
            KeyAction::Remove { label } => key::remove(&config, &label),
        },
        Command::Usage(args) => usage::run(&config, &args).await,
        Command::Report(args) => report::run(&config, &args),
        Command::Status(remote) => status::run(&config, &remote).await,
        Command::Agent(args) => agent::run(&config, &args).await,
    }
}
