//! `qwea usage`.

use std::path::Path;

use serde::Deserialize;

use crate::admin_client;
use crate::cli::UsageArgs;
use crate::cli_error::CliError;
use crate::table;

#[derive(Deserialize)]
struct Envelope {
    rows: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    key: String,
    requests: u64,
    errors: u64,
    input_tokens: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cache_read: u64,
    output_tokens: u64,
    cost_usd: String,
    #[serde(default)]
    value_usd: String,
    unpriced_requests: u64,
    energy_wh: f64,
    water_ml: f64,
}

fn render(rows: &[Row]) -> String {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                r.key.clone(),
                r.requests.to_string(),
                r.errors.to_string(),
                r.input_tokens.to_string(),
                r.cache_read.to_string(),
                (r.cache_write_5m + r.cache_write_1h).to_string(),
                r.output_tokens.to_string(),
                r.cost_usd.clone(),
                r.value_usd.clone(),
                format!("{:.3}", r.energy_wh),
                format!("{:.3}", r.water_ml),
            ]
        })
        .collect();
    let mut out = table::render(
        &[
            "group",
            "requests",
            "errors",
            "input",
            "cache-read",
            "cache-write",
            "output",
            "cost USD",
            "value USD",
            "energy Wh",
            "water mL",
        ],
        &cells,
    );
    out.push_str("\n\nenergy/water are estimates (see docs/router.md)");
    let unpriced: u64 = rows.iter().map(|r| r.unpriced_requests).sum();
    if unpriced > 0 {
        out.push_str(&format!(
            "\n{unpriced} requests used models without a price (add to prices.toml)"
        ));
    }
    out
}

pub(crate) async fn run(config: &Path, args: &UsageArgs) -> Result<(), CliError> {
    let env: Envelope = admin_client::get(
        &args.remote,
        config,
        "/admin/usage",
        &[("since", &args.since), ("group_by", &args.group_by)],
    )
    .await?;
    println!("{}", render(&env.rows));
    Ok(())
}

#[cfg(test)]
mod test {
    use super::{Envelope, render};

    #[test]
    fn renders_columns_estimate_footer_and_unpriced_notice() {
        let env: Envelope = serde_json::from_str(
            r#"{"estimate":true,"rows":[{"key":"claude-sonnet-5","requests":2,"errors":1,
            "input_tokens":10,"cache_write_5m":3,"cache_write_1h":4,"cache_read":5,"output_tokens":6,
            "cost_usd":"0.000123","value_usd":"0.000045","unpriced_requests":2,
            "energy_wh":0.24,"water_ml":0.259}]}"#,
        )
        .expect("json");
        let t = render(&env.rows);
        assert!(t.starts_with("group"), "{t}");
        let row = t.lines().nth(1).expect("data row");
        let cols: Vec<&str> = row.split_whitespace().collect();
        assert_eq!(
            cols,
            [
                "claude-sonnet-5",
                "2",
                "1",
                "10",
                "5",
                "7",
                "6",
                "0.000123",
                "0.000045",
                "0.240",
                "0.259"
            ],
            "cache-write is the 5m + 1h sum"
        );
        assert!(t.contains("energy/water are estimates (see docs/router.md)"));
        assert!(t.contains("2 requests used models without a price (add to prices.toml)"));
    }
}
