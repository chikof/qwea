//! `qwea router serve`.

use std::path::Path;

use qwea_router::RouterConfig;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::cli_error::CliError;

async fn either(int: &mut Signal, term: &mut Signal) {
    tokio::select! {
        _ = int.recv() => {}
        _ = term.recv() => {}
    }
}

pub(crate) async fn run(config: &Path, json_logs: bool) -> Result<(), CliError> {
    // Installed before anything else: a SIGINT during startup then shuts down cleanly instead of
    // taking the default action, and tokio's handler stays registered for the second signal.
    let mut int = signal(SignalKind::interrupt()).map_err(CliError::Signal)?;
    let mut term = signal(SignalKind::terminate()).map_err(CliError::Signal)?;
    let shutdown = async move {
        either(&mut int, &mut term).await;
        // The router bounds the drain by `shutdown_grace_secs`; a second signal skips it.
        tokio::spawn(async move {
            either(&mut int, &mut term).await;
            eprintln!("second signal: exiting without draining");
            std::process::exit(130);
        });
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let logs = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    if json_logs {
        logs.json().init();
    } else {
        logs.init();
    }
    let cfg = RouterConfig::load(config)?;
    qwea_router::serve(cfg, shutdown).await?;
    Ok(())
}
