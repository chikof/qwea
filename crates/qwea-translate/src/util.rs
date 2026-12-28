//! Small helpers over `serde_json::Value` shared by all translators.

use serde_json::{Map, Value};

use crate::TranslateError;
use crate::translate_error::{invalid, unsupported, upstream};

/// Parse a request body as a JSON object.
pub(crate) fn object(bytes: &[u8]) -> Result<Map<String, Value>, TranslateError> {
    match serde_json::from_slice(bytes)? {
        Value::Object(m) => Ok(m),
        _ => Err(invalid("expected a JSON object")),
    }
}

/// Parse a response body as a JSON object; any failure is an upstream fault.
pub(crate) fn response_object(bytes: &[u8]) -> Result<Map<String, Value>, TranslateError> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(upstream("expected a JSON object")),
        Err(e) => Err(upstream(format!("invalid JSON: {e}"))),
    }
}

/// Remove `key`, treating `null` as absent.
pub(crate) fn take(m: &mut Map<String, Value>, key: &str) -> Option<Value> {
    m.remove(key).filter(|v| !v.is_null())
}

/// Whether `key` is present and not `null`.
pub(crate) fn has(m: &Map<String, Value>, key: &str) -> bool {
    m.get(key).is_some_and(|v| !v.is_null())
}

/// String field `key` of `v`, or an `Invalid` error naming `what`.
pub(crate) fn str_of<'a>(v: &'a Value, key: &str, what: &str) -> Result<&'a str, TranslateError> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("{what}: `{key}` must be a string")))
}

/// Required string field `key` of the request object.
pub(crate) fn take_str(m: &mut Map<String, Value>, key: &str) -> Result<Value, TranslateError> {
    match take(m, key) {
        Some(v @ Value::String(_)) => Ok(v),
        _ => Err(invalid(format!("`{key}` must be a string"))),
    }
}

/// Refuse any non-null key of `m` that is not in `allowed`. Every request translator checks each
/// object it reads this way, so a field neither mapped nor on the explicit drop list is an
/// error, never a silent drop.
pub(crate) fn check_map(
    m: &Map<String, Value>,
    allowed: &[&str],
    what: &str,
    target: &str,
) -> Result<(), TranslateError> {
    match m
        .iter()
        .find(|(k, v)| !v.is_null() && !allowed.contains(&k.as_str()))
    {
        Some((k, _)) => Err(unsupported(format!(
            "`{k}` in {what} is not supported for {target} models"
        ))),
        None => Ok(()),
    }
}

/// [`check_map`] for a value that may not be an object (then nothing to check).
pub(crate) fn check_keys(
    v: &Value,
    allowed: &[&str],
    what: &str,
    target: &str,
) -> Result<(), TranslateError> {
    v.as_object()
        .map_or(Ok(()), |m| check_map(m, allowed, what, target))
}

/// Serialize a finished JSON value.
pub(crate) fn finish(m: Map<String, Value>) -> Result<Vec<u8>, TranslateError> {
    Ok(serde_json::to_vec(&Value::Object(m))?)
}

/// Serialize a finished response value.
pub(crate) fn finish_response(v: &Value) -> Result<Vec<u8>, TranslateError> {
    serde_json::to_vec(v).map_err(|e| upstream(e.to_string()))
}

/// Append `event: <name>` + `data: <json>` (Anthropic SSE framing) to `out`.
pub(crate) fn sse_event(out: &mut Vec<u8>, name: &str, data: &Value) {
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(name.as_bytes());
    out.push(b'\n');
    sse_data(out, data);
}

/// Append `data: <json>` (OpenAI SSE framing) to `out`. A `Value` always serializes.
pub(crate) fn sse_data(out: &mut Vec<u8>, data: &Value) {
    out.extend_from_slice(b"data: ");
    let _ = serde_json::to_writer(&mut *out, data);
    out.extend_from_slice(b"\n\n");
}
