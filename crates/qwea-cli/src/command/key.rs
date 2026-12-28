//! `qwea key create|list|remove`.

use std::io::Write as _;
use std::path::Path;

use qwea_router::{ClientKeyConfig, RouterConfig, auth};

use super::edit_config;
use crate::cli_error::CliError;

pub(crate) fn create(config: &Path, label: &str, admin: bool) -> Result<(), CliError> {
    let plain = edit_config(config, |cfg| {
        if cfg.client_keys.iter().any(|k| k.label == label) {
            return Err(CliError::Duplicate {
                kind: "client key",
                label: label.to_owned(),
                path: config.to_owned(),
            });
        }
        let (plain, sha256) = auth::generate();
        cfg.client_keys.push(ClientKeyConfig {
            label: label.to_owned(),
            sha256,
            admin,
        });
        Ok(plain)
    })?;
    writeln!(std::io::stdout().lock(), "{plain}").map_err(CliError::Stdout)?;
    eprintln!(
        "client key `{label}` created. This is the only time it is shown; only its hash is stored."
    );
    Ok(())
}

pub(crate) fn list(config: &Path) -> Result<(), CliError> {
    for k in &RouterConfig::load_for_edit(config)?.client_keys {
        println!("{}\t{}", k.label, if k.admin { "admin" } else { "client" });
    }
    Ok(())
}

pub(crate) fn remove(config: &Path, label: &str) -> Result<(), CliError> {
    edit_config(config, |cfg| {
        let before = cfg.client_keys.len();
        cfg.client_keys.retain(|k| k.label != label);
        if cfg.client_keys.len() == before {
            return Err(CliError::NotFound {
                kind: "client key",
                label: label.to_owned(),
                path: config.to_owned(),
            });
        }
        Ok(())
    })?;
    eprintln!("removed client key `{label}` (restart the router to apply)");
    Ok(())
}
