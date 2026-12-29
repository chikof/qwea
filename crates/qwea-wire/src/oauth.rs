//! Anthropic OAuth wire helpers: Claude Code request headers, system/billing shaping and the
//! bidirectional `mcp_` tool naming convention.

use std::borrow::Cow;
use std::mem;

use http::header::{self, HeaderMap, HeaderValue, InvalidHeaderValue};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::sse_events::SseEvents;

/// Claude Code version put in the User-Agent and billing header when none is configured.
pub const DEFAULT_CLAUDE_CODE_VERSION: &str = "2.1.336";
/// Identity system block OAuth requests carry.
pub const CLAUDE_CODE_SYSTEM_PROMPT: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";
/// Anthropic OAuth access tokens start with this prefix.
pub const OAUTH_TOKEN_PREFIX: &str = "sk-ant-oat";
/// Beta flags every Claude Code OAuth request carries.
pub const OAUTH_BETAS: &[&str] = &[
    "oauth-2025-04-20",
    "claude-code-20250219",
    "interleaved-thinking-2025-05-14",
    "fine-grained-tool-streaming-2025-05-14",
];

const BILLING_SALT: &str = "59cf53e54c78";
const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const BILLING_SAMPLES: [usize; 3] = [4, 7, 20];

/// Whether `token` is an Anthropic OAuth access token.
#[must_use]
pub fn is_oauth_token(token: &str) -> bool {
    token.starts_with(OAUTH_TOKEN_PREFIX)
}

/// Headers for an Anthropic OAuth `/v1/messages` request.
///
/// Sets `Authorization: Bearer`, `anthropic-version`, `Accept` (SSE when `stream`),
/// `User-Agent: claude-cli/<version> (external, cli)`, `x-app: cli` and the default OAuth
/// `anthropic-beta` set. Never sets `x-api-key`.
///
/// # Errors
/// [`InvalidHeaderValue`] when the token, version or a generated header contains bytes a header
/// cannot carry.
pub fn oauth_headers(
    token: &str,
    stream: bool,
    version: &str,
) -> Result<HeaderMap, InvalidHeaderValue> {
    let mut h = HeaderMap::new();
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))?;
    auth.set_sensitive(true);
    h.insert(header::AUTHORIZATION, auth);
    h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    h.insert(
        header::ACCEPT,
        HeaderValue::from_static(if stream {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
    h.insert(
        header::USER_AGENT,
        HeaderValue::from_str(&format!("claude-cli/{version} (external, cli)"))?,
    );
    h.insert("x-app", HeaderValue::from_static("cli"));
    h.insert(
        "anthropic-beta",
        HeaderValue::from_str(&OAUTH_BETAS.join(","))?,
    );
    Ok(h)
}

/// Merge every inbound `anthropic-beta` value with the OAuth beta set, dropping duplicate flags
/// while preserving first-seen order.
#[must_use]
pub fn merge_beta_header(inbound: &HeaderMap) -> String {
    let mut out: Vec<String> = Vec::new();
    for value in inbound.get_all("anthropic-beta") {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for beta in text.split(',').map(str::trim).filter(|b| !b.is_empty()) {
            if !out.iter().any(|seen| seen == beta) {
                out.push(beta.to_owned());
            }
        }
    }
    for beta in OAUTH_BETAS {
        if !out.iter().any(|seen| seen == beta) {
            out.push((*beta).to_owned());
        }
    }
    out.join(", ")
}

/// Billing suffix: first three hex digits of
/// `SHA256("59cf53e54c78" + first_user_text[4,7,20] + version)`, skipping indices past the end.
#[must_use]
pub fn billing_suffix(first_user_text: &str, version: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(BILLING_SALT);
    let mut chars = first_user_text.chars().enumerate();
    for index in BILLING_SAMPLES {
        if let Some((_, ch)) = chars.find(|&(i, _)| i == index) {
            hash.update(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }
    let digest = hash.chain_update(version).finalize();
    format!("{:02x}{:x}", digest[0], digest[1] >> 4)
}

/// Text of the first system billing block:
/// `x-anthropic-billing-header: cc_version=<version>.<suffix>; cc_entrypoint=sdk-cli;`.
#[must_use]
pub fn billing_header_text(version: &str, suffix: &str) -> String {
    format!("{BILLING_HEADER_PREFIX} cc_version={version}.{suffix}; cc_entrypoint=sdk-cli;")
}

fn text_of_content(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let mut text = String::new();
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = b.get("text").and_then(Value::as_str)
                {
                    text.push_str(t);
                }
            }
            Some(text)
        }
        _ => Some(String::new()),
    }
}

fn first_user_text_of(value: &Value) -> String {
    let Some(messages) = value.get("messages").and_then(Value::as_array) else {
        return String::new();
    };
    for message in messages {
        if message.get("role").and_then(Value::as_str) == Some("user") {
            return text_of_content(message.get("content")).unwrap_or_default();
        }
    }
    String::new()
}

/// Text of the first `role: "user"` message of a Messages request body. Empty when the body is
/// not JSON or has no user message.
#[must_use]
pub fn first_user_message_text(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .map(|v| first_user_text_of(&v))
        .unwrap_or_default()
}

/// Prefix a tool name with `mcp_` unless it already has it.
#[must_use]
pub fn apply_mcp_tool_prefix(name: &str) -> Cow<'_, str> {
    if name.starts_with("mcp_") {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("mcp_{name}"))
    }
}

/// Remove one leading `mcp_` from a tool name, if present.
#[must_use]
pub fn strip_mcp_tool_prefix(name: &str) -> &str {
    name.strip_prefix("mcp_").unwrap_or(name)
}

fn rewrite_name(block: &mut Value) {
    let Some(name) = block.get("name").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let prefixed = apply_mcp_tool_prefix(&name).into_owned();
    if prefixed != name
        && let Some(obj) = block.as_object_mut()
    {
        obj.insert("name".to_owned(), Value::String(prefixed));
    }
}

fn normalize_system(system: Option<Value>) -> Vec<Value> {
    match system {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => json!({ "type": "text", "text": s }),
                other => other,
            })
            .collect(),
        Some(other) => vec![other],
    }
}

/// Shape an Anthropic Messages request for an OAuth account: normalize `system` to text blocks,
/// prepend the billing header and Claude Code identity blocks, and prefix outbound tool names
/// (`tools[].name`, `tool_choice.name`, `tool_use` blocks) with `mcp_` unless already prefixed.
///
/// `suffix` pins the billing suffix per conversation; `None` computes it from the request's
/// first user message.
///
/// # Errors
/// [`serde_json::Error`] when `body` is not JSON.
pub fn shape_oauth_request(
    body: &[u8],
    version: &str,
    suffix: Option<&str>,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut value: Value = serde_json::from_slice(body)?;
    let computed;
    let suffix = match suffix {
        Some(s) => s,
        None => {
            computed = billing_suffix(&first_user_text_of(&value), version);
            &computed
        }
    };
    let Some(root) = value.as_object_mut() else {
        return Ok(body.to_vec());
    };
    let existing = normalize_system(root.remove("system"));
    let mut blocks = Vec::with_capacity(existing.len() + 2);
    blocks.push(json!({
        "type": "text",
        "text": billing_header_text(version, suffix),
    }));
    blocks.push(json!({
        "type": "text",
        "text": CLAUDE_CODE_SYSTEM_PROMPT,
    }));
    blocks.extend(existing);
    root.insert("system".to_owned(), Value::Array(blocks));
    if let Some(Value::Array(tools)) = root.get_mut("tools") {
        for tool in tools {
            rewrite_name(tool);
        }
    }
    if let Some(choice) = root.get_mut("tool_choice") {
        rewrite_name(choice);
    }
    if let Some(Value::Array(messages)) = root.get_mut("messages") {
        for message in messages {
            if let Some(Value::Array(blocks)) = message.get_mut("content") {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        rewrite_name(block);
                    }
                }
            }
        }
    }
    serde_json::to_vec(&value)
}

/// Strip `mcp_` from `tool_use` block names in a non-streaming Anthropic response body.
///
/// # Errors
/// [`serde_json::Error`] when `body` is not JSON.
pub fn strip_mcp_tool_names_json(body: &[u8]) -> Result<Vec<u8>, serde_json::Error> {
    let mut value: Value = serde_json::from_slice(body)?;
    if let Some(blocks) = value.get_mut("content").and_then(Value::as_array_mut) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("tool_use")
                && let Some(name) = block.get("name").and_then(Value::as_str).map(str::to_owned)
            {
                let stripped = strip_mcp_tool_prefix(&name).to_owned();
                if stripped.len() != name.len()
                    && let Some(obj) = block.as_object_mut()
                {
                    obj.insert("name".to_owned(), Value::String(stripped));
                }
            }
        }
    }
    serde_json::to_vec(&value)
}

fn rewrite_sse_data(data: &[u8]) -> Datum<'_> {
    let Ok(mut value) = serde_json::from_slice::<Value>(data) else {
        return Datum::Borrowed(data);
    };
    if value.get("type").and_then(Value::as_str) != Some("content_block_start") {
        return Datum::Borrowed(data);
    }
    let Some(block) = value.get_mut("content_block") else {
        return Datum::Borrowed(data);
    };
    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        return Datum::Borrowed(data);
    }
    let Some(name) = block.get("name").and_then(Value::as_str).map(str::to_owned) else {
        return Datum::Borrowed(data);
    };
    let stripped = strip_mcp_tool_prefix(&name).to_owned();
    if stripped.len() == name.len() {
        return Datum::Borrowed(data);
    }
    if let Some(obj) = block.as_object_mut() {
        obj.insert("name".to_owned(), Value::String(stripped));
    }
    match serde_json::to_vec(&value) {
        Ok(out) => Datum::Owned(out),
        Err(_) => Datum::Borrowed(data),
    }
}

enum Datum<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl Datum<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(b) => b,
            Self::Owned(v) => v,
        }
    }
}

/// Incremental rewrite of an Anthropic SSE response stream, stripping `mcp_` from `tool_use`
/// `content_block_start` names. Events are re-framed canonically.
#[derive(Default)]
pub struct OAuthSseRewriter {
    sse: SseEvents,
}

impl OAuthSseRewriter {
    /// Empty rewriter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed upstream bytes; returns the rewritten SSE bytes completed by this chunk.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut sse = mem::take(&mut self.sse);
        sse.push(chunk, |event, data| {
            if !event.is_empty() {
                out.extend_from_slice(b"event: ");
                out.extend_from_slice(event);
                out.push(b'\n');
            }
            let data = rewrite_sse_data(data);
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(data.bytes());
            out.extend_from_slice(b"\n\n");
        });
        self.sse = sse;
        out
    }

    /// Flush remaining bytes at end of body (currently nothing: partial events are dropped).
    #[must_use]
    pub fn finish(&mut self) -> Vec<u8> {
        Vec::new()
    }
}

#[cfg(test)]
mod test {
    use http::HeaderMap;
    use serde_json::{Value, json};

    use super::{
        CLAUDE_CODE_SYSTEM_PROMPT, OAUTH_BETAS, OAuthSseRewriter, apply_mcp_tool_prefix,
        billing_header_text, billing_suffix, is_oauth_token, merge_beta_header, oauth_headers,
        shape_oauth_request, strip_mcp_tool_names_json, strip_mcp_tool_prefix,
    };

    #[test]
    fn token_prefix_detection() {
        assert!(is_oauth_token("sk-ant-oat01-abc"));
        assert!(!is_oauth_token("sk-ant-api03-abc"));
    }

    #[test]
    fn oauth_headers_toggle_stream_and_never_send_api_key() {
        let h = oauth_headers("sk-ant-oat01-tok", true, "2.1.336").expect("headers");
        assert_eq!(h["authorization"], "Bearer sk-ant-oat01-tok");
        assert_eq!(h["anthropic-version"], "2023-06-01");
        assert_eq!(h["accept"], "text/event-stream");
        assert_eq!(h["user-agent"], "claude-cli/2.1.336 (external, cli)");
        assert_eq!(h["x-app"], "cli");
        assert!(h.get("x-api-key").is_none());
        assert_eq!(h["anthropic-beta"], OAUTH_BETAS.join(","));
        let h = oauth_headers("tok", false, "2.1.331").expect("headers");
        assert_eq!(h["accept"], "application/json");
        assert_eq!(h["user-agent"], "claude-cli/2.1.331 (external, cli)");
    }

    #[test]
    fn beta_merge_dedups_preserves_order_and_appends_required() {
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-beta",
            "prompt-caching-2024-07-31".parse().expect("v"),
        );
        let merged = merge_beta_header(&h);
        assert!(merged.starts_with("prompt-caching-2024-07-31, "));
        assert_eq!(merged.matches("oauth-2025-04-20").count(), 1);
        let mut h = HeaderMap::new();
        h.insert(
            "anthropic-beta",
            "claude-code-20250219,oauth-2025-04-20".parse().expect("v"),
        );
        h.append("anthropic-beta", "custom".parse().expect("v"));
        let merged = merge_beta_header(&h);
        assert_eq!(
            merged,
            "claude-code-20250219, oauth-2025-04-20, custom, interleaved-thinking-2025-05-14, fine-grained-tool-streaming-2025-05-14"
        );
    }

    #[test]
    fn billing_suffix_samples_chars_and_skips_oob() {
        // Empty text: SHA256("59cf53e54c781.2.336") starts with c4a.
        assert_eq!(billing_suffix("", "1.2.336"), "c4a");
        // Chars at indices 4, 7 and 20 of abcdefghijklmnopqrstuvwxy are e, h, u.
        assert_eq!(
            billing_suffix("abcdefghijklmnopqrstuvwxy", "1.2.336"),
            "069"
        );
        // Indices past the end are skipped: "abcde" only contributes e (index 4).
        assert_eq!(billing_suffix("abcde", "1.2.336"), "bfd");
        assert_eq!(
            billing_header_text("2.1.336", "abc"),
            "x-anthropic-billing-header: cc_version=2.1.336.abc; cc_entrypoint=sdk-cli;"
        );
    }

    #[test]
    fn caller_billing_text_cannot_displace_oauth_blocks() {
        let req = json!({
            "system": ["existing", {"type":"text", "text":"x-anthropic-billing-header: stale", "cache_control":{"type":"ephemeral"}}],
            "messages": [
                {"role":"assistant", "content":"not sampled"},
                {"role":"user", "content":[{"type":"text","text":"éabc"},{"type":"text","text":"e"}]}
            ]
        });
        let out = shape_oauth_request(req.to_string().as_bytes(), "1.2.336", None).expect("shape");
        let v: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(
            v["system"][0]["text"],
            billing_header_text("1.2.336", "bfd")
        );
        assert_eq!(v["system"][1]["text"], CLAUDE_CODE_SYSTEM_PROMPT);
        assert_eq!(v["system"][2]["text"], "existing");
        assert_eq!(v["system"][3], req["system"][1]);
    }

    #[test]
    fn shape_prepends_system_blocks_and_prefixes_tool_names() {
        let req = json!({
            "model": "claude-sonnet-5",
            "system": "be nice",
            "tools": [{"name": "read", "input_schema": {}}, {"name": "mcp_search", "input_schema": {}}],
            "tool_choice": {"type": "tool", "name": "read"},
            "messages": [
                {"role": "user", "content": "hello world, this is a message"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t", "name": "read", "input": {}},
                    {"type": "tool_use", "id": "u", "name": "mcp_x", "input": {}}
                ]}
            ]
        });
        let out = shape_oauth_request(
            &serde_json::to_vec(&req).expect("json"),
            "2.1.336",
            Some("abc"),
        )
        .expect("shape");
        let v: Value = serde_json::from_slice(&out).expect("json");
        let sys = v["system"].as_array().expect("array");
        assert_eq!(sys.len(), 3);
        assert_eq!(
            sys[0],
            json!({"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.336.abc; cc_entrypoint=sdk-cli;"})
        );
        assert_eq!(
            sys[1],
            json!({"type": "text", "text": CLAUDE_CODE_SYSTEM_PROMPT})
        );
        assert_eq!(sys[2], json!({"type": "text", "text": "be nice"}));
        assert_eq!(v["tools"][0]["name"], "mcp_read");
        assert_eq!(v["tools"][1]["name"], "mcp_search");
        assert_eq!(v["tool_choice"]["name"], "mcp_read");
        assert_eq!(v["messages"][1]["content"][0]["name"], "mcp_read");
        assert_eq!(v["messages"][1]["content"][1]["name"], "mcp_x");
    }

    #[test]
    fn mcp_prefix_helpers_and_response_json_strip() {
        assert_eq!(apply_mcp_tool_prefix("read"), "mcp_read");
        assert_eq!(apply_mcp_tool_prefix("mcp_read"), "mcp_read");
        assert_eq!(strip_mcp_tool_prefix("mcp_read"), "read");
        assert_eq!(strip_mcp_tool_prefix("read"), "read");
        let resp = br#"{"content":[{"type":"tool_use","id":"t","name":"mcp_read","input":{}},{"type":"text","text":"x"}]}"#;
        let out = strip_mcp_tool_names_json(resp).expect("strip");
        let v: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(v["content"][0]["name"], "read");
    }

    #[test]
    fn sse_rewriter_strips_tool_use_start_and_is_split_independent() {
        let stream = "event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp_read\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        let run = |chunks: &[&[u8]]| {
            let mut rw = OAuthSseRewriter::new();
            let mut out = Vec::new();
            for c in chunks {
                out.extend(rw.push(c));
            }
            String::from_utf8(out).expect("utf8")
        };
        let whole = run(&[stream.as_bytes()]);
        assert!(whole.contains("\"name\":\"read\""), "{whole}");
        assert!(whole.contains("text_delta"), "{whole}");
        let bytes = stream.as_bytes();
        let split = run(&[&bytes[..17], &bytes[17..]]);
        assert_eq!(whole, split);
    }
}
