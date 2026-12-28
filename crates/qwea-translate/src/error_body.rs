use serde_json::{Value, json};

/// Longest raw (non-JSON) upstream body quoted in an error message.
const MAX_RAW: usize = 512;

/// Message of an error body: `error.message`, else the raw text cut to 512 bytes.
fn message(body: &[u8], v: Option<&Value>) -> String {
    if let Some(m) = v
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["message"].as_str())
        })
        .filter(|m| !m.is_empty())
    {
        return m.to_owned();
    }
    let cut = &body[..body.len().min(MAX_RAW)];
    let raw = String::from_utf8_lossy(cut);
    if raw.trim().is_empty() {
        "upstream error".into()
    } else {
        raw.trim().to_owned()
    }
}

/// Anthropic `error.type` for an HTTP status.
fn anthropic_type(status: u16) -> &'static str {
    match status {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        504 => "timeout_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Translate an OpenAI error body into an Anthropic error body,
/// `{"type":"error","error":{"type":..,"message":..}}`.
///
/// `error.message` is kept (a body that is not an OpenAI error is quoted, cut to 512 bytes).
/// The error type comes from `status`, not from OpenAI's `type` or `code`, which do not map
/// one to one: 400 and 422 `invalid_request_error`, 401 `authentication_error`, 403
/// `permission_error`, 404 `not_found_error`, 413 `request_too_large`, 429 `rate_limit_error`,
/// 504 `timeout_error`, 529 `overloaded_error`, everything else `api_error`. Infallible, so an
/// upstream failure can always be relayed.
#[must_use]
pub fn chat_error_to_messages(status: u16, body: &[u8]) -> Vec<u8> {
    let v = serde_json::from_slice::<Value>(body).ok();
    let out = json!({
        "type": "error",
        "error": { "type": anthropic_type(status), "message": message(body, v.as_ref()) },
    });
    serde_json::to_vec(&out).unwrap_or_default()
}

/// Translate an Anthropic error body into an OpenAI error body,
/// `{"error":{"message":..,"type":..,"param":null,"code":..}}`.
///
/// `error.message` is kept (a body that is not an Anthropic error is quoted, cut to 512 bytes).
/// `type` is `invalid_request_error` for 400, 401, 403, 404, 413 and 422, `rate_limit_error`
/// for 429 and `server_error` otherwise (Anthropic's 529 overloaded included). `code` is the
/// Anthropic error type when the body had one, else `null`. Infallible.
#[must_use]
pub fn messages_error_to_chat(status: u16, body: &[u8]) -> Vec<u8> {
    let v = serde_json::from_slice::<Value>(body).ok();
    let kind = match status {
        400 | 401 | 403 | 404 | 413 | 422 => "invalid_request_error",
        429 => "rate_limit_error",
        _ => "server_error",
    };
    let code = v
        .as_ref()
        .and_then(|v| v["error"]["type"].as_str())
        .map_or(Value::Null, Value::from);
    let out = json!({
        "error": { "message": message(body, v.as_ref()), "type": kind, "param": null, "code": code },
    });
    serde_json::to_vec(&out).unwrap_or_default()
}
