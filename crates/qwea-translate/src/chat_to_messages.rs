use serde_json::{Map, Value, json};

use crate::TranslateError;
use crate::translate_error::{invalid, unsupported};
use crate::util;

/// `max_tokens` sent to Anthropic when the Chat Completions request sets neither `max_tokens`
/// nor `max_completion_tokens`; Anthropic requires the field.
pub const DEFAULT_MAX_TOKENS: u64 = 4096;

const TARGET: &str = "Anthropic";

/// Every top-level field this translator reads or deliberately drops. Anything else is refused.
/// Read: the first group. Dropped: the second (sampling or bookkeeping knobs that do not change
/// the content of the conversation).
const TOP: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "stream",
    "stop",
    "user",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    // Checked, then refused or accepted in their harmless form (`n: 1`, `logprobs: false`, ...).
    "n",
    "logprobs",
    "top_logprobs",
    "response_format",
    "audio",
    "modalities",
    "reasoning_effort",
    "functions",
    "function_call",
    // Dropped.
    "seed",
    "frequency_penalty",
    "presence_penalty",
    "logit_bias",
    "store",
    "metadata",
    "stream_options",
    "service_tier",
    "prompt_cache_key",
    "prompt_cache_retention",
    "safety_identifier",
];
const MESSAGE: &[&str] = &[
    "role",
    "content",
    "tool_calls",
    "tool_call_id",
    "refusal",
    "reasoning_content",
    "audio",
    // Dropped: `name` only on `tool` messages (checked in `convert_message`), `annotations`
    // are citations the model already put in the text.
    "name",
    "annotations",
];
const TEXT_PART: &[&str] = &["type", "text", "cache_control"];
const REFUSAL_PART: &[&str] = &["type", "refusal"];
const IMAGE_PART: &[&str] = &["type", "image_url"];
/// `detail` is a resolution hint with no Anthropic equivalent; it does not change content.
const IMAGE_URL: &[&str] = &["url", "detail"];
const TOOL_CALL: &[&str] = &["id", "type", "function"];
const TOOL_CALL_FUNCTION: &[&str] = &["name", "arguments"];
const TOOL: &[&str] = &["type", "function"];
const TOOL_FUNCTION: &[&str] = &["name", "description", "parameters", "strict"];
const TOOL_CHOICE: &[&str] = &["type", "function"];
const TOOL_CHOICE_FUNCTION: &[&str] = &["name"];

/// Whether a Chat Completions request asked for a final usage chunk
/// (`stream_options.include_usage: true`). Pass the result to
/// [`MessagesToChatStream::new`](crate::MessagesToChatStream::new). `false` for anything
/// unparsable.
#[must_use]
pub fn chat_wants_usage(req: &[u8]) -> bool {
    serde_json::from_slice::<Value>(req)
        .ok()
        .and_then(|v| v["stream_options"]["include_usage"].as_bool())
        .unwrap_or(false)
}

/// Translate an OpenAI Chat Completions request body into an Anthropic Messages request body.
///
/// - `system` and `developer` messages, wherever they appear, are joined with a blank line into
///   the top-level `system` string.
/// - A text part's `cache_control` is kept on its Anthropic block (a `system` message with one
///   makes `system` an array of blocks instead of a string).
/// - `user` content (string or `text` / `image_url` parts) becomes text and image blocks;
///   `data:` URLs become `base64` sources, `http(s)` URLs `url` sources. Empty and
///   whitespace-only text is removed (Anthropic rejects it); a user message left with nothing is
///   [`TranslateError::Invalid`].
/// - `assistant` `tool_calls` become `tool_use` blocks (`arguments` parsed into the `input`
///   object).
/// - `tool` messages become `tool_result` blocks. Consecutive `tool` and `user` messages are
///   merged into one user turn, tool results first, because Anthropic needs all results of an
///   assistant turn in the next user turn.
/// - `tools` (type `function`) map to Anthropic tools; `tool_choice` maps `auto`, `required`
///   (to `any`), `none` and a named function; `parallel_tool_calls: false` becomes
///   `disable_parallel_tool_use`.
/// - `max_completion_tokens` (else `max_tokens`) becomes `max_tokens`, defaulting to
///   [`DEFAULT_MAX_TOKENS`]. `stop` becomes `stop_sequences`, `user` becomes `metadata.user_id`;
///   `temperature`, `top_p` and `stream` are copied.
/// - Dropped, because they change sampling or bookkeeping, not content: `seed`,
///   `frequency_penalty`, `presence_penalty`, `logit_bias`, `store`, `metadata`,
///   `stream_options` (see [`chat_wants_usage`]), `service_tier`, `prompt_cache_key`,
///   `prompt_cache_retention`, `safety_identifier`, `name` of `tool` messages, assistant
///   `annotations`, `detail` of image URLs, and assistant `reasoning_content` (our own echoed
///   output from [`message_to_chat`](crate::message_to_chat); Anthropic needs signed thinking
///   blocks that cannot be rebuilt). `top_p: 1` is the default and treated as absent.
///
/// # Errors
///
/// [`TranslateError::Unsupported`] (the message names the field) for `n` above 1, `logprobs`,
/// `top_logprobs`, a `response_format` other than `text`, `audio` or audio modalities,
/// `reasoning_effort`, legacy `functions` / `function_call`, non-function tools,
/// `strict: true` tools, audio / file content parts, `temperature` above 1 (Anthropic
/// allows 0 to 1, OpenAI 0 to 2), `temperature` together with a `top_p` other than 1
/// (Anthropic rejects the pair on current models), and every field not mapped here and not dropped above (for example
/// `web_search_options`, `prediction`, the `name` of a non-`tool` message). [`TranslateError::Invalid`] for
/// malformed input, including tool-call `arguments` that are not a JSON object and empty user
/// messages.
pub fn chat_to_messages(req: &[u8]) -> Result<Vec<u8>, TranslateError> {
    let mut r = util::object(req)?;
    reject_unsupported(&r)?;
    util::check_map(&r, TOP, "the request", TARGET)?;
    let mut out = Map::new();
    out.insert("model".into(), util::take_str(&mut r, "model")?);

    let Some(Value::Array(msgs)) = util::take(&mut r, "messages") else {
        return Err(invalid("`messages` must be an array"));
    };
    let mut system = Vec::new();
    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for m in &msgs {
        convert_message(m, &mut system, &mut turns)?;
    }
    if !system.is_empty() {
        // Plain string unless a part carries `cache_control`; then the blocks stay separate so
        // the marker lands on its block.
        let system = if system.iter().any(|b| b.get("cache_control").is_some()) {
            Value::Array(system)
        } else {
            let texts: Vec<&str> = system.iter().filter_map(|b| b["text"].as_str()).collect();
            texts.join("\n\n").into()
        };
        out.insert("system".into(), system);
    }
    let turns = turns
        .into_iter()
        .map(|(role, blocks)| {
            let content = match blocks.as_slice() {
                [only] if only["type"] == "text" && only.get("cache_control").is_none() => {
                    only["text"].clone()
                }
                _ => Value::Array(blocks),
            };
            json!({ "role": role, "content": content })
        })
        .collect();
    out.insert("messages".into(), Value::Array(turns));

    let max =
        util::take(&mut r, "max_completion_tokens").or_else(|| util::take(&mut r, "max_tokens"));
    out.insert(
        "max_tokens".into(),
        max.unwrap_or_else(|| DEFAULT_MAX_TOKENS.into()),
    );
    for key in ["temperature", "top_p", "stream"] {
        // `top_p: 1` is the default; sending it would only trip Anthropic's rule against
        // both samplers being set.
        if let Some(v) = util::take(&mut r, key).filter(|v| key != "top_p" || !is_one(v)) {
            out.insert(key.into(), v);
        }
    }
    match util::take(&mut r, "stop") {
        Some(s @ Value::String(_)) => {
            out.insert("stop_sequences".into(), json!([s]));
        }
        Some(a @ Value::Array(_)) => {
            out.insert("stop_sequences".into(), a);
        }
        Some(_) => return Err(invalid("`stop` must be a string or an array")),
        None => {}
    }
    if let Some(u) = util::take(&mut r, "user") {
        out.insert("metadata".into(), json!({ "user_id": u }));
    }
    if let Some(Value::Array(tools)) = util::take(&mut r, "tools")
        && !tools.is_empty()
    {
        let tools = tools.iter().map(tool).collect::<Result<Vec<_>, _>>()?;
        out.insert("tools".into(), Value::Array(tools));
        let no_parallel = r.get("parallel_tool_calls") == Some(&Value::Bool(false));
        if let Some(c) = tool_choice(util::take(&mut r, "tool_choice"), no_parallel)? {
            out.insert("tool_choice".into(), c);
        }
    }
    util::finish(out)
}

fn is_one(v: &Value) -> bool {
    v.as_f64() == Some(1.0)
}

fn reject_unsupported(r: &Map<String, Value>) -> Result<(), TranslateError> {
    if r.get("n").and_then(Value::as_u64).is_some_and(|n| n > 1) {
        return Err(unsupported(
            "`n` above 1 is not supported for Anthropic models",
        ));
    }
    if r.get("logprobs") == Some(&Value::Bool(true)) || util::has(r, "top_logprobs") {
        return Err(unsupported(
            "`logprobs` is not supported for Anthropic models",
        ));
    }
    if r.get("response_format")
        .and_then(|f| f.get("type"))
        .is_some_and(|t| t != "text")
    {
        return Err(unsupported(
            "`response_format` other than `text` is not supported for Anthropic models",
        ));
    }
    if util::has(r, "audio")
        || r.get("modalities")
            .and_then(Value::as_array)
            .is_some_and(|m| m.iter().any(|x| x != "text"))
    {
        return Err(unsupported(
            "audio output is not supported for Anthropic models",
        ));
    }
    for key in ["reasoning_effort", "functions", "function_call"] {
        if util::has(r, key) {
            return Err(unsupported(format!(
                "`{key}` is not supported for Anthropic models"
            )));
        }
    }
    let temperature = r.get("temperature").and_then(Value::as_f64);
    if temperature.is_some_and(|t| t > 1.0) {
        return Err(unsupported(
            "`temperature` above 1 is not supported for Anthropic models (range 0 to 1)",
        ));
    }
    if temperature.is_some() && r.get("top_p").is_some_and(|p| !p.is_null() && !is_one(p)) {
        return Err(unsupported(
            "`temperature` together with `top_p` is not supported for Anthropic models; send one",
        ));
    }
    Ok(())
}

fn convert_message(
    m: &Value,
    system: &mut Vec<Value>,
    turns: &mut Vec<(&'static str, Vec<Value>)>,
) -> Result<(), TranslateError> {
    util::check_keys(m, MESSAGE, "a message", TARGET)?;
    let role = util::str_of(m, "role", "message")?;
    if role != "tool" && m.get("name").is_some_and(|n| !n.is_null()) {
        return Err(unsupported(
            "`name` in a message is not supported for Anthropic models",
        ));
    }
    match role {
        "system" | "developer" => {
            for p in content_parts(m.get("content"))? {
                if p["type"] != "text" {
                    return Err(unsupported("non-text content in a system message"));
                }
                system.push(p);
            }
        }
        "user" => {
            let parts = content_parts(m.get("content"))?;
            if parts.is_empty() {
                return Err(invalid("user message has no content"));
            }
            push_blocks(turns, "user", parts);
        }
        "tool" => {
            // `name` (the tool's name) is redundant with `tool_call_id` and dropped.
            let id = util::str_of(m, "tool_call_id", "tool message")?;
            let mut text = Vec::new();
            for p in content_parts(m.get("content"))? {
                if p["type"] != "text" {
                    return Err(unsupported("non-text content in a tool message"));
                }
                text.extend(p["text"].as_str().map(str::to_owned));
            }
            let block = json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": text.join("\n"),
            });
            // Tool results go before any user text already merged into this turn.
            match turns.last_mut() {
                Some(("user", blocks)) => {
                    let at = blocks
                        .iter()
                        .take_while(|b| b["type"] == "tool_result")
                        .count();
                    blocks.insert(at, block);
                }
                _ => turns.push(("user", vec![block])),
            }
        }
        "assistant" => {
            // `reasoning_content` is our own echoed output (see `message_to_chat`); Anthropic
            // wants signed thinking blocks we cannot rebuild, so it is dropped.
            if m.get("audio").is_some_and(|a| !a.is_null()) {
                return Err(unsupported(
                    "assistant `audio` is not supported for Anthropic models",
                ));
            }
            let mut blocks = content_parts(m.get("content"))?;
            if let Some(refusal) = m
                .get("refusal")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                blocks.push(json!({ "type": "text", "text": refusal }));
            }
            if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                for c in calls {
                    blocks.push(tool_use(c)?);
                }
            }
            if !blocks.is_empty() {
                push_blocks(turns, "assistant", blocks);
            }
        }
        other => return Err(invalid(format!("unknown message role `{other}`"))),
    }
    Ok(())
}

fn push_blocks(
    turns: &mut Vec<(&'static str, Vec<Value>)>,
    role: &'static str,
    blocks: Vec<Value>,
) {
    match turns.last_mut() {
        Some((r, existing)) if *r == role => existing.extend(blocks),
        _ => turns.push((role, blocks)),
    }
}

/// Content of a message as Anthropic blocks: a string is one text block, `null` is none. Empty
/// and whitespace-only text is dropped.
fn content_parts(c: Option<&Value>) -> Result<Vec<Value>, TranslateError> {
    let mut parts = match c {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
        Some(Value::Array(parts)) => parts.iter().map(part).collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid("message `content` must be a string or an array")),
    };
    parts.retain(|b| {
        b["type"] != "text" || b["text"].as_str().is_some_and(|t| !t.trim().is_empty())
    });
    Ok(parts)
}

fn part(p: &Value) -> Result<Value, TranslateError> {
    match util::str_of(p, "type", "content part")? {
        "text" => {
            util::check_keys(p, TEXT_PART, "a text part", TARGET)?;
            let mut block =
                json!({ "type": "text", "text": util::str_of(p, "text", "text part")? });
            if let Some(cc) = p.get("cache_control").filter(|c| !c.is_null()) {
                block["cache_control"] = cc.clone();
            }
            Ok(block)
        }
        "refusal" => {
            util::check_keys(p, REFUSAL_PART, "a refusal part", TARGET)?;
            Ok(json!({ "type": "text", "text": util::str_of(p, "refusal", "refusal part")? }))
        }
        "image_url" => {
            util::check_keys(p, IMAGE_PART, "an image part", TARGET)?;
            let image_url = p
                .get("image_url")
                .ok_or_else(|| invalid("image_url part without `image_url`"))?;
            util::check_keys(image_url, IMAGE_URL, "`image_url`", TARGET)?;
            let url = image_url
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("image_url part without `image_url.url`"))?;
            let source = if let Some(rest) = url.strip_prefix("data:") {
                let (meta, data) = rest
                    .split_once(',')
                    .ok_or_else(|| invalid("malformed data URL"))?;
                let media_type = meta
                    .strip_suffix(";base64")
                    .ok_or_else(|| invalid("image data URL must be base64"))?;
                json!({ "type": "base64", "media_type": media_type, "data": data })
            } else if url.starts_with("http://") || url.starts_with("https://") {
                json!({ "type": "url", "url": url })
            } else {
                return Err(invalid("image URL must be a data:, http: or https: URL"));
            };
            Ok(json!({ "type": "image", "source": source }))
        }
        other => Err(unsupported(format!(
            "content part type `{other}` is not supported for Anthropic models"
        ))),
    }
}

fn tool_use(c: &Value) -> Result<Value, TranslateError> {
    util::check_keys(c, TOOL_CALL, "a tool call", TARGET)?;
    if c.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t != "function")
    {
        return Err(unsupported("only `function` tool calls are supported"));
    }
    let f = c
        .get("function")
        .ok_or_else(|| invalid("tool call without `function`"))?;
    util::check_keys(f, TOOL_CALL_FUNCTION, "a tool call function", TARGET)?;
    let args = f.get("arguments").and_then(Value::as_str).unwrap_or("");
    let input = crate::mapping::tool_input(args, false)
        .ok_or_else(|| invalid("tool call `arguments` is not a JSON object"))?;
    Ok(json!({
        "type": "tool_use",
        "id": util::str_of(c, "id", "tool call")?,
        "name": util::str_of(f, "name", "tool call function")?,
        "input": input,
    }))
}

fn tool(t: &Value) -> Result<Value, TranslateError> {
    util::check_keys(t, TOOL, "a tool", TARGET)?;
    if t.get("type").and_then(Value::as_str) != Some("function") {
        return Err(unsupported("only `function` tools are supported"));
    }
    let f = t
        .get("function")
        .ok_or_else(|| invalid("tool without `function`"))?;
    util::check_keys(f, TOOL_FUNCTION, "a tool function", TARGET)?;
    if f.get("strict") == Some(&Value::Bool(true)) {
        return Err(unsupported(
            "`strict` tools are not supported for Anthropic models",
        ));
    }
    let mut out = Map::new();
    out.insert(
        "name".into(),
        util::str_of(f, "name", "tool function")?.into(),
    );
    if let Some(d) = f.get("description").filter(|d| d.is_string()) {
        out.insert("description".into(), d.clone());
    }
    out.insert(
        "input_schema".into(),
        f.get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" })),
    );
    Ok(Value::Object(out))
}

fn tool_choice(c: Option<Value>, no_parallel: bool) -> Result<Option<Value>, TranslateError> {
    let mut out = match c {
        None => {
            if !no_parallel {
                return Ok(None);
            }
            json!({ "type": "auto" })
        }
        Some(Value::String(s)) => match s.as_str() {
            "auto" => json!({ "type": "auto" }),
            "required" => json!({ "type": "any" }),
            "none" => return Ok(Some(json!({ "type": "none" }))),
            other => return Err(invalid(format!("unknown tool_choice `{other}`"))),
        },
        Some(v) => {
            util::check_keys(&v, TOOL_CHOICE, "`tool_choice`", TARGET)?;
            let f = v
                .get("function")
                .ok_or_else(|| invalid("tool_choice object needs `function.name`"))?;
            util::check_keys(f, TOOL_CHOICE_FUNCTION, "`tool_choice.function`", TARGET)?;
            json!({ "type": "tool", "name": util::str_of(f, "name", "tool_choice function")? })
        }
    };
    if no_parallel {
        out["disable_parallel_tool_use"] = Value::Bool(true);
    }
    Ok(Some(out))
}
