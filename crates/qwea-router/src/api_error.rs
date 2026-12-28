use axum::body::Body;
use axum::response::Response;
use http::{HeaderMap, HeaderValue, StatusCode, header};

/// Client API format of an endpoint. Picks the shape of the errors the router makes itself, so
/// an OpenAI SDK never has to parse an Anthropic envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wire {
    /// Anthropic Messages (`/v1/messages`).
    Messages,
    /// OpenAI Chat Completions (`/v1/chat/completions`).
    Chat,
}

fn json_response(status: StatusCode, body: &serde_json::Value) -> Response {
    let mut r = Response::new(Body::from(body.to_string()));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

/// Anthropic-shaped error response: `{"type":"error","error":{"type","message"}}`.
pub(crate) fn api_error(status: StatusCode, kind: &str, message: &str) -> Response {
    json_response(
        status,
        &serde_json::json!({
            "type": "error",
            "error": { "type": kind, "message": message },
        }),
    )
}

/// OpenAI-shaped error response: `{"error":{"message","type","param","code"}}`. `kind` is the
/// Anthropic-style kind the router code uses; it maps to OpenAI's `type` and `code`.
fn chat_error(status: StatusCode, kind: &str, message: &str) -> Response {
    let (ty, code) = match kind {
        "authentication_error" => ("invalid_request_error", Some("invalid_api_key")),
        "invalid_request_error" | "request_too_large" => ("invalid_request_error", None),
        "rate_limit_error" => ("rate_limit_error", Some("rate_limit_exceeded")),
        _ => ("server_error", None),
    };
    json_response(
        status,
        &serde_json::json!({
            "error": { "message": message, "type": ty, "param": null, "code": code },
        }),
    )
}

/// Error response in the format of the endpoint that failed.
pub(crate) fn wire_error(wire: Wire, status: StatusCode, kind: &str, message: &str) -> Response {
    match wire {
        Wire::Messages => api_error(status, kind, message),
        Wire::Chat => chat_error(status, kind, message),
    }
}

/// Upstream response headers a client may see. `anthropic-ratelimit-*` and `x-ratelimit-*` are
/// dropped on purpose: they describe one pooled account and would mislead the client.
pub(crate) fn client_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [
        "content-type",
        "request-id",
        "x-request-id",
        "retry-after",
        "cache-control",
    ] {
        if let Some(v) = src.get(name) {
            out.insert(http::HeaderName::from_static(name), v.clone());
        }
    }
    out
}
