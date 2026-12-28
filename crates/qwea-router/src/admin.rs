use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse as _, Response};
use http::{HeaderMap, StatusCode};
use qwea_ledger::GroupBy;
use qwea_pool::AccountHealth;
use serde_json::{Value, json};

use crate::api_error::api_error;
use crate::app::App;

/// `Some(rejection)` unless the caller holds an admin client key.
fn deny(app: &App, headers: &HeaderMap) -> Option<Response> {
    match app.s.keys.authenticate(headers) {
        None => Some(api_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid or missing qwea API key",
        )),
        Some(k) if !k.admin => Some(api_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "admin key required",
        )),
        Some(_) => None,
    }
}

/// `GET /admin/status`.
pub(crate) async fn status(State(app): State<App>, headers: HeaderMap) -> Response {
    if let Some(r) = deny(&app, &headers) {
        return r;
    }
    let accounts: Vec<Value> = app
        .s
        .pool
        .status(std::time::Instant::now())
        .into_iter()
        .map(|a| {
            let (health, retry_in) = match a.health {
                AccountHealth::Active => ("active", None),
                AccountHealth::SpendCapped { retry_in } => {
                    ("spend_capped", Some(retry_in.as_secs()))
                }
                AccountHealth::Invalid => ("invalid", None),
            };
            json!({
                "label": a.label.as_str(),
                "provider": a.provider.as_str(),
                "health": health,
                "retry_in_secs": retry_in,
                "inflight": a.inflight,
                "fault_cooldown_secs": a.fault_cooldown.map(|d| d.as_secs()),
                "models": a.models.iter().map(|m| json!({
                    "model": m.model.as_str(),
                    "headroom": m.headroom,
                    "cooldown_secs": m.cooldown.map(|d| d.as_secs()),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Json(json!({ "accounts": accounts })).into_response()
}

/// `<n>h` or `<n>d` with n >= 1, as milliseconds. Nothing else is accepted.
#[must_use]
pub fn parse_since(s: &str) -> Option<i64> {
    let unit = match s.chars().last()? {
        'h' => 3_600_000_i64,
        'd' => 86_400_000_i64,
        _ => return None,
    };
    let n: i64 = s[..s.len() - 1].parse().ok().filter(|n| *n >= 1)?;
    n.checked_mul(unit)
}

/// `GET /admin/usage?since=24h&group_by=model`.
pub(crate) async fn usage(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(r) = deny(&app, &headers) {
        return r;
    }
    let bad = |m: &str| api_error(StatusCode::BAD_REQUEST, "invalid_request_error", m);
    let since = q.get("since").map_or("24h", String::as_str);
    let Some(span_ms) = parse_since(since) else {
        return bad("since must be <n>h or <n>d with n >= 1");
    };
    let group = q.get("group_by").map_or("model", String::as_str);
    let group_by: GroupBy = match group.parse() {
        Ok(g) => g,
        Err(e) => return bad(&format!("{e}")),
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let since_ms = now_ms.saturating_sub(span_ms);
    let ledger = app.s.accounting.ledger.clone();
    let rows = match tokio::task::spawn_blocking(move || ledger.usage(since_ms, group_by)).await {
        Ok(Ok(rows)) => rows,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "usage query failed");
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "usage query failed",
            );
        }
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "usage query aborted",
            );
        }
    };
    #[allow(clippy::cast_precision_loss)] // display-only estimates
    let rows: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "key": r.key,
                "requests": r.requests,
                "errors": r.errors,
                "input_tokens": r.counts.input,
                "cache_write_5m": r.counts.cache_write_5m,
                "cache_write_1h": r.counts.cache_write_1h,
                "cache_read": r.counts.cache_read,
                "output_tokens": r.counts.output,
                "cost_usd": r.cost.to_string(),
                "value_usd": r.value.to_string(),
                "unpriced_requests": r.unpriced_requests,
                "energy_wh": r.energy_uwh as f64 / 1e6,
                "water_ml": r.water_ul as f64 / 1e3,
            })
        })
        .collect();
    Json(json!({ "estimate": true, "since": since, "group_by": group, "rows": rows }))
        .into_response()
}

#[cfg(test)]
mod test {
    use super::parse_since;

    #[test]
    fn since_accepts_only_hours_and_days() {
        assert_eq!(parse_since("24h"), Some(86_400_000));
        assert_eq!(parse_since("7d"), Some(7 * 86_400_000));
        for bad in [
            "",
            "h",
            "0h",
            "-1h",
            "1w",
            "1.5h",
            "24",
            "h24",
            " 1h",
            "99999999999999999999d",
        ] {
            assert_eq!(parse_since(bad), None, "{bad:?}");
        }
    }
}
