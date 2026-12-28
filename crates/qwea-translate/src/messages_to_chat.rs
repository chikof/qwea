use serde_json::{Map, Value, json};

use crate::TranslateError;
use crate::translate_error::{invalid, unsupported};
use crate::util;

/// Most `stop` strings OpenAI accepts.
const MAX_STOP: usize = 4;
const TARGET: &str = "OpenAI";

/// Every top-level field this translator reads or deliberately drops (`service_tier`,
/// `cache_control`). Anything else is refused.
const TOP: &[&str] = &[
    "model",
    "messages",
    "system",
    "max_tokens",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "stream",
    "metadata",
    "tools",
    "tool_choice",
    "thinking",
    "service_tier",
    "cache_control",
];
const MESSAGE: &[&str] = &["role", "content"];
const TEXT_BLOCK: &[&str] = &["type", "text", "cache_control"];
const IMAGE_BLOCK: &[&str] = &["type", "source", "cache_control"];
const IMAGE_SOURCE: &[&str] = &["type", "media_type", "data", "url"];
const TOOL_USE_BLOCK: &[&str] = &["type", "id", "name", "input", "cache_control"];
const TOOL_RESULT_BLOCK: &[&str] = &[
    "type",
    "tool_use_id",
    "content",
    "is_error",
    "cache_control",
];
const TOOL: &[&str] = &[
    "type",
    "name",
    "description",
    "input_schema",
    "strict",
    "cache_control",
];
const TOOL_CHOICE: &[&str] = &["type", "name", "disable_parallel_tool_use"];

/// Translate an Anthropic Messages request body into an OpenAI Chat Completions request body.
///
/// - `system` (string or text blocks) becomes one leading `system` message; blocks are joined
///   with a blank line.
/// - `text` blocks become text parts, `image` blocks `image_url` parts (`base64` sources as
///   `data:` URLs, `url` sources as is). Text blocks of one assistant turn are concatenated
///   without a separator; text after a `tool_use` block is moved in front of the calls, since a
///   Chat message has one `content` and a separate `tool_calls` list.
/// - `tool_use` blocks become `tool_calls` of the assistant message (`arguments` is the input
///   serialized as a JSON string).
/// - Each `tool_result` block becomes its own `tool` message, in order, placed before the other
///   content of the same user turn (Chat Completions needs tool messages right after the
///   assistant's `tool_calls`). Text-block content is joined with a newline. `is_error: true`
///   prefixes the content with `Error: `.
/// - `tools` become `function` tools; `tool_choice` maps `auto`, `any` (to `required`), `tool`
///   and `none`; `disable_parallel_tool_use` becomes `parallel_tool_calls: false`.
/// - `max_tokens` becomes `max_completion_tokens`, `stop_sequences` `stop`,
///   `metadata.user_id` `user`; `temperature` and `top_p` are copied.
/// - `stream: true` also sets `stream_options.include_usage` so the final chunk carries usage.
/// - `cache_control` and `service_tier` are dropped (OpenAI caches automatically).
///
/// A trailing assistant message is a prefill (continuation) for Anthropic but a finished turn
/// for Chat Completions; it is translated as is, so the model answers a new turn.
///
/// # Errors
///
/// [`TranslateError::Unsupported`] for `thinking` (unless `disabled`), `top_k`,
/// `thinking`/`redacted_thinking`/`document` and any other unknown content blocks, images inside
/// `tool_result`, server tools, `strict: true` tools, more than 4 `stop_sequences`, and any field
/// not mapped here and not on the drop list above (for example `output_config`, `mcp_servers`);
/// the message names it. [`TranslateError::Invalid`] or [`TranslateError::Json`] for malformed
/// input.
pub fn messages_to_chat(req: &[u8]) -> Result<Vec<u8>, TranslateError> {
    let mut r = util::object(req)?;
    if r.get("thinking")
        .and_then(|t| t.get("type"))
        .is_some_and(|t| t != "disabled")
    {
        return Err(unsupported("`thinking` is not supported for OpenAI models"));
    }
    if util::has(&r, "top_k") {
        return Err(unsupported("`top_k` is not supported for OpenAI models"));
    }
    util::check_map(&r, TOP, "the request", TARGET)?;
    if let Some(m) = r.get("metadata") {
        util::check_keys(m, &["user_id"], "`metadata`", TARGET)?;
    }
    let mut out = Map::new();
    out.insert("model".into(), util::take_str(&mut r, "model")?);

    let mut messages = Vec::new();
    if let Some(system) = util::take(&mut r, "system") {
        let text = text_blocks(&system, "system", "\n\n")?;
        if !text.is_empty() {
            messages.push(json!({ "role": "system", "content": text }));
        }
    }
    let Some(Value::Array(turns)) = util::take(&mut r, "messages") else {
        return Err(invalid("`messages` must be an array"));
    };
    for turn in &turns {
        convert_turn(turn, &mut messages)?;
    }
    out.insert("messages".into(), Value::Array(messages));

    for (from, to) in [
        ("max_tokens", "max_completion_tokens"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
    ] {
        if let Some(v) = util::take(&mut r, from) {
            out.insert(to.into(), v);
        }
    }
    if let Some(stop) = util::take(&mut r, "stop_sequences") {
        match stop {
            Value::Array(a) if a.len() > MAX_STOP => {
                return Err(unsupported(
                    "more than 4 `stop_sequences` for OpenAI models",
                ));
            }
            Value::Array(a) if a.is_empty() => {}
            Value::Array(_) => {
                out.insert("stop".into(), stop);
            }
            _ => return Err(invalid("`stop_sequences` must be an array")),
        }
    }
    if let Some(user) = r
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .filter(|u| u.is_string())
    {
        out.insert("user".into(), user.clone());
    }
    if r.get("stream") == Some(&Value::Bool(true)) {
        out.insert("stream".into(), Value::Bool(true));
        out.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    if let Some(Value::Array(tools)) = util::take(&mut r, "tools")
        && !tools.is_empty()
    {
        let tools = tools.iter().map(tool).collect::<Result<Vec<_>, _>>()?;
        out.insert("tools".into(), Value::Array(tools));
        if let Some(choice) = util::take(&mut r, "tool_choice") {
            tool_choice(&choice, &mut out)?;
        }
    }
    util::finish(out)
}

/// Text of a `system` or `tool_result` value: a string, or text blocks joined with `sep`.
fn text_blocks(v: &Value, what: &str, sep: &str) -> Result<String, TranslateError> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Array(blocks) => {
            let mut texts = Vec::with_capacity(blocks.len());
            for b in blocks {
                if b.get("type").and_then(Value::as_str) != Some("text") {
                    return Err(unsupported(format!("non-text block in `{what}`")));
                }
                util::check_keys(b, TEXT_BLOCK, "a text block", TARGET)?;
                texts.push(util::str_of(b, "text", what)?);
            }
            Ok(texts.join(sep))
        }
        _ => Err(invalid(format!(
            "`{what}` must be a string or an array of blocks"
        ))),
    }
}

fn convert_turn(turn: &Value, out: &mut Vec<Value>) -> Result<(), TranslateError> {
    util::check_keys(turn, MESSAGE, "a message", TARGET)?;
    let role = util::str_of(turn, "role", "message")?;
    if role != "user" && role != "assistant" {
        return Err(invalid(format!("unknown message role `{role}`")));
    }
    let blocks = match turn.get("content") {
        Some(Value::String(s)) => {
            out.push(json!({ "role": role, "content": s }));
            return Ok(());
        }
        Some(Value::Array(b)) => b,
        _ => return Err(invalid("message `content` must be a string or an array")),
    };
    if role == "user" {
        user_turn(blocks, out)
    } else {
        assistant_turn(blocks, out)
    }
}

fn user_turn(blocks: &[Value], out: &mut Vec<Value>) -> Result<(), TranslateError> {
    let mut parts = Vec::new();
    let mut results = Vec::new();
    for b in blocks {
        match block_type(b)? {
            "text" => {
                util::check_keys(b, TEXT_BLOCK, "a text block", TARGET)?;
                parts.push(
                    json!({ "type": "text", "text": util::str_of(b, "text", "text block")? }),
                );
            }
            "image" => parts.push(image(b)?),
            "tool_result" => results.push(tool_result(b)?),
            other => return Err(unsupported_block(other)),
        }
    }
    out.extend(results);
    match parts.as_slice() {
        [] => {}
        [only] if only["type"] == "text" => {
            out.push(json!({ "role": "user", "content": only["text"] }));
        }
        _ => out.push(json!({ "role": "user", "content": parts })),
    }
    Ok(())
}

fn assistant_turn(blocks: &[Value], out: &mut Vec<Value>) -> Result<(), TranslateError> {
    let mut text = String::new();
    let mut calls = Vec::new();
    for b in blocks {
        match block_type(b)? {
            "text" => {
                util::check_keys(b, TEXT_BLOCK, "a text block", TARGET)?;
                text.push_str(util::str_of(b, "text", "text block")?);
            }
            "tool_use" => {
                util::check_keys(b, TOOL_USE_BLOCK, "a tool_use block", TARGET)?;
                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                calls.push(json!({
                    "id": util::str_of(b, "id", "tool_use block")?,
                    "type": "function",
                    "function": {
                        "name": util::str_of(b, "name", "tool_use block")?,
                        "arguments": serde_json::to_string(&input)?,
                    },
                }));
            }
            other => return Err(unsupported_block(other)),
        }
    }
    let mut msg = Map::new();
    msg.insert("role".into(), "assistant".into());
    msg.insert(
        "content".into(),
        if text.is_empty() && !calls.is_empty() {
            Value::Null
        } else {
            text.into()
        },
    );
    if !calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(calls));
    }
    out.push(Value::Object(msg));
    Ok(())
}

fn block_type(b: &Value) -> Result<&str, TranslateError> {
    util::str_of(b, "type", "content block")
}

fn unsupported_block(kind: &str) -> TranslateError {
    unsupported(match kind {
        "thinking" | "redacted_thinking" => {
            "`thinking` blocks in the history are not supported for OpenAI models".into()
        }
        "document" => "`document` blocks are not supported for OpenAI models".into(),
        other => format!("content block type `{other}` is not supported for OpenAI models"),
    })
}

fn image(b: &Value) -> Result<Value, TranslateError> {
    util::check_keys(b, IMAGE_BLOCK, "an image block", TARGET)?;
    let src = b
        .get("source")
        .ok_or_else(|| invalid("image block without `source`"))?;
    util::check_keys(src, IMAGE_SOURCE, "an image source", TARGET)?;
    let url = match util::str_of(src, "type", "image source")? {
        "base64" => format!(
            "data:{};base64,{}",
            util::str_of(src, "media_type", "image source")?,
            util::str_of(src, "data", "image source")?,
        ),
        "url" => util::str_of(src, "url", "image source")?.to_owned(),
        other => {
            return Err(unsupported(format!(
                "image source type `{other}` for OpenAI models"
            )));
        }
    };
    Ok(json!({ "type": "image_url", "image_url": { "url": url } }))
}

fn tool_result(b: &Value) -> Result<Value, TranslateError> {
    util::check_keys(b, TOOL_RESULT_BLOCK, "a tool_result block", TARGET)?;
    let id = util::str_of(b, "tool_use_id", "tool_result block")?;
    let mut content = match b.get("content") {
        None | Some(Value::Null) => String::new(),
        Some(c) => text_blocks(c, "tool_result content", "\n").map_err(|e| match e {
            TranslateError::Unsupported(_) => {
                unsupported("non-text content in `tool_result` is not supported for OpenAI models")
            }
            e => e,
        })?,
    };
    if b.get("is_error") == Some(&Value::Bool(true)) {
        content = if content.is_empty() {
            "Error".into()
        } else {
            format!("Error: {content}")
        };
    }
    Ok(json!({ "role": "tool", "tool_call_id": id, "content": content }))
}

fn tool(t: &Value) -> Result<Value, TranslateError> {
    if let Some(kind) = t
        .get("type")
        .and_then(Value::as_str)
        .filter(|k| *k != "custom")
    {
        return Err(unsupported(format!(
            "tool type `{kind}` is not supported for OpenAI models"
        )));
    }
    util::check_keys(t, TOOL, "a tool", TARGET)?;
    if t.get("strict") == Some(&Value::Bool(true)) {
        return Err(unsupported(
            "`strict` tools are not supported for OpenAI models",
        ));
    }
    let mut f = Map::new();
    f.insert("name".into(), util::str_of(t, "name", "tool")?.into());
    if let Some(d) = t.get("description").filter(|d| d.is_string()) {
        f.insert("description".into(), d.clone());
    }
    f.insert(
        "parameters".into(),
        t.get("input_schema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" })),
    );
    Ok(json!({ "type": "function", "function": f }))
}

fn tool_choice(c: &Value, out: &mut Map<String, Value>) -> Result<(), TranslateError> {
    util::check_keys(c, TOOL_CHOICE, "`tool_choice`", TARGET)?;
    let mapped = match util::str_of(c, "type", "tool_choice")? {
        "auto" => json!("auto"),
        "any" => json!("required"),
        "none" => json!("none"),
        "tool" => json!({
            "type": "function",
            "function": { "name": util::str_of(c, "name", "tool_choice")? },
        }),
        other => return Err(invalid(format!("unknown tool_choice type `{other}`"))),
    };
    out.insert("tool_choice".into(), mapped);
    if c.get("disable_parallel_tool_use") == Some(&Value::Bool(true)) {
        out.insert("parallel_tool_calls".into(), Value::Bool(false));
    }
    Ok(())
}
