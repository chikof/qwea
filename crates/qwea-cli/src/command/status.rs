//! `qwea status`.

use std::path::Path;

use serde::Deserialize;

use crate::admin_client;
use crate::cli::RemoteArgs;
use crate::cli_error::CliError;
use crate::table::escape;

#[derive(Deserialize)]
struct Envelope {
    accounts: Vec<Account>,
}

#[derive(Deserialize)]
struct Account {
    label: String,
    provider: String,
    health: String,
    retry_in_secs: Option<u64>,
    inflight: u32,
    fault_cooldown_secs: Option<u64>,
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    model: String,
    headroom: f64,
    cooldown_secs: Option<u64>,
}

fn render(accounts: &[Account]) -> String {
    let mut out = String::new();
    for a in accounts {
        out.push_str(&format!(
            "{}  {}  {}",
            escape(&a.label),
            escape(&a.provider),
            escape(&a.health)
        ));
        if let Some(s) = a.retry_in_secs {
            out.push_str(&format!(" (back in {s}s)"));
        }
        out.push_str(&format!("  in-flight {}", a.inflight));
        if let Some(s) = a.fault_cooldown_secs {
            out.push_str(&format!("  fault cooldown {s}s"));
        }
        out.push('\n');
        for m in &a.models {
            out.push_str(&format!(
                "  {}  headroom {:.0}%",
                escape(&m.model),
                m.headroom * 100.0
            ));
            if let Some(s) = m.cooldown_secs {
                out.push_str(&format!("  cooldown {s}s"));
            }
            out.push('\n');
        }
    }
    out.trim_end().to_owned()
}

pub(crate) async fn run(config: &Path, remote: &RemoteArgs) -> Result<(), CliError> {
    let env: Envelope = admin_client::get(remote, config, "/admin/status", &[]).await?;
    println!("{}", render(&env.accounts));
    Ok(())
}

#[cfg(test)]
mod test {
    use super::{Envelope, render};

    #[test]
    fn renders_health_headroom_and_cooldowns() {
        let env: Envelope = serde_json::from_str(
            r#"{"accounts":[{"label":"a","provider":"anthropic","health":"active","retry_in_secs":null,"inflight":2,
            "fault_cooldown_secs":null,"models":[{"model":"claude-opus-5","headroom":0.5,"cooldown_secs":12}]},
            {"label":"b","provider":"openai","health":"spend_capped","retry_in_secs":3600,"inflight":0,
            "fault_cooldown_secs":30,"models":[]}]}"#,
        )
        .expect("json");
        assert_eq!(
            render(&env.accounts),
            "a  anthropic  active  in-flight 2\n  claude-opus-5  headroom 50%  cooldown 12s\n\
             b  openai  spend_capped (back in 3600s)  in-flight 0  fault cooldown 30s"
        );
    }
}
