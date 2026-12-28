//! `qwea account add|list|remove`.

use std::io::{IsTerminal as _, Read as _};
use std::path::Path;

use qwea_router::{AccountConfig, RouterConfig};
use qwea_wire::Provider;
use secrecy::{ExposeSecret as _, SecretString};

use super::edit_config;
use crate::cli_error::CliError;

/// Most stdin bytes accepted; real API keys are about 110 bytes.
const MAX_KEY_INPUT: u64 = 4096;

/// The key comes from stdin only: an argv key would land in shell history and `ps`.
fn read_key(label: &str) -> Result<SecretString, CliError> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(CliError::StdinIsTerminal(label.to_owned()));
    }
    let mut input = String::new();
    stdin
        .lock()
        .take(MAX_KEY_INPUT + 1)
        .read_to_string(&mut input)
        .map_err(CliError::Stdin)?;
    let mut lines = input.lines();
    let key = lines.next().unwrap_or_default().trim();
    if key.is_empty() {
        return Err(CliError::EmptyKey);
    }
    // Printable ASCII on one line only: rejects spaces, control characters, a BOM, a second
    // line and oversized input.
    let one_line = lines.all(|l| l.trim().is_empty());
    let fits = input.len() as u64 <= MAX_KEY_INPUT;
    if !key.bytes().all(|b| b.is_ascii_graphic()) || !one_line || !fits {
        return Err(CliError::BadKey);
    }
    Ok(SecretString::from(key.to_owned()))
}

/// `****` plus the last 4 characters; keys under 12 characters are masked fully.
fn mask(key: &str) -> String {
    if key.len() < 12 || !key.is_ascii() {
        return "****".to_owned();
    }
    format!("****{}", &key[key.len() - 4..])
}

pub(crate) fn add(config: &Path, label: &str, provider: Provider) -> Result<(), CliError> {
    let api_key = read_key(label)?;
    edit_config(config, |cfg| {
        if cfg.accounts.iter().any(|a| a.label == label) {
            return Err(CliError::Duplicate {
                kind: "account",
                label: label.to_owned(),
                path: config.to_owned(),
            });
        }
        cfg.accounts.push(AccountConfig {
            label: label.to_owned(),
            provider,
            api_key,
        });
        Ok(())
    })?;
    eprintln!("added account `{label}` (restart the router to pick it up)");
    Ok(())
}

pub(crate) fn list(config: &Path) -> Result<(), CliError> {
    for a in &RouterConfig::load_for_edit(config)?.accounts {
        println!(
            "{}\t{}\t{}",
            a.label,
            a.provider,
            mask(a.api_key.expose_secret())
        );
    }
    Ok(())
}

pub(crate) fn remove(config: &Path, label: &str) -> Result<(), CliError> {
    edit_config(config, |cfg| {
        let before = cfg.accounts.len();
        cfg.accounts.retain(|a| a.label != label);
        if cfg.accounts.len() == before {
            return Err(CliError::NotFound {
                kind: "account",
                label: label.to_owned(),
                path: config.to_owned(),
            });
        }
        Ok(())
    })?;
    eprintln!("removed account `{label}` (restart the router to apply)");
    Ok(())
}

#[cfg(test)]
mod test {
    use super::mask;

    #[test]
    fn masks_short_keys_fully() {
        assert_eq!(mask("x"), "****");
        assert_eq!(mask("abcdefghijk"), "****");
        assert_eq!(mask("sk-ant-api03-SECRET1234"), "****1234");
    }
}
