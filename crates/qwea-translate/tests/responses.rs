//! Golden non-stream response pairs, both directions.
#![allow(clippy::unwrap_used, missing_docs)]

use qwea_translate::{TranslateError, chat_to_message, message_to_chat};
use serde_json::{Value, json};

fn c2m(v: &Value) -> Result<Value, TranslateError> {
    Ok(serde_json::from_slice(&chat_to_message(&serde_json::to_vec(v).unwrap())?).unwrap())
}

fn m2c(v: &Value) -> Result<Value, TranslateError> {
    Ok(serde_json::from_slice(&message_to_chat(&serde_json::to_vec(v).unwrap(), 1700)?).unwrap())
}

#[test]
fn chat_text_response_with_cached_usage() {
    let got = c2m(&json!({
        "id": "chatcmpl-abc", "object": "chat.completion", "created": 1, "model": "gpt-5",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 7, "total_tokens": 107,
                  "prompt_tokens_details": {"cached_tokens": 40}}
    }))
    .unwrap();
    assert_eq!(
        got,
        json!({
            "id": "msg_abc", "type": "message", "role": "assistant", "model": "gpt-5",
            "content": [{"type": "text", "text": "Hello"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 60, "output_tokens": 7,
                      "cache_creation_input_tokens": 0, "cache_read_input_tokens": 40}
        })
    );
}

#[test]
fn chat_tool_call_response() {
    let got = c2m(&json!({
        "id": "chatcmpl-1", "model": "gpt-5",
        "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}}]
        }}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2}
    }))
    .unwrap();
    assert_eq!(
        got["content"],
        json!([{"type": "tool_use", "id": "c1", "name": "read", "input": {"path": "a"}}])
    );
    assert_eq!(got["stop_reason"], "tool_use");
}

#[test]
fn finish_reason_table_chat_to_message() {
    for (finish, stop) in [
        ("stop", "end_turn"),
        ("length", "max_tokens"),
        ("tool_calls", "tool_use"),
        ("content_filter", "refusal"),
    ] {
        let got = c2m(&json!({"id": "x", "choices": [{"message": {"content": "t"}, "finish_reason": finish}]})).unwrap();
        assert_eq!(got["stop_reason"], stop, "{finish}");
    }
}

#[test]
fn chat_response_bad_inputs() {
    assert!(matches!(
        c2m(&json!({"choices": []})),
        Err(TranslateError::Upstream(_))
    ));
    let bad = json!({"choices": [{"message": {"tool_calls": [{"id": "c", "function": {"name": "f", "arguments": "{x"}}]}}]});
    assert!(matches!(c2m(&bad), Err(TranslateError::Upstream(_))));
}

#[test]
fn message_text_and_tool_response() {
    let got = m2c(&json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5",
        "content": [
            {"type": "thinking", "thinking": "hm", "signature": "s"},
            {"type": "text", "text": "Let me "},
            {"type": "text", "text": "look."},
            {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a"}}
        ],
        "stop_reason": "tool_use", "stop_sequence": null,
        "usage": {"input_tokens": 10, "cache_creation_input_tokens": 20, "cache_read_input_tokens": 30, "output_tokens": 4}
    }))
    .unwrap();
    assert_eq!(
        got,
        json!({
            "id": "chatcmpl-01", "object": "chat.completion", "created": 1700, "model": "claude-sonnet-4-5",
            "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": "Let me look.", "reasoning_content": "hm",
                "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}}]
            }}],
            "usage": {"prompt_tokens": 60, "completion_tokens": 4, "total_tokens": 64,
                      "prompt_tokens_details": {"cached_tokens": 30}}
        })
    );
}

#[test]
fn stop_reason_table_message_to_chat() {
    for (stop, finish) in [
        ("end_turn", "stop"),
        ("stop_sequence", "stop"),
        ("max_tokens", "length"),
        ("tool_use", "tool_calls"),
        ("refusal", "content_filter"),
    ] {
        let got = m2c(
            &json!({"id": "m", "content": [{"type": "text", "text": "t"}], "stop_reason": stop}),
        )
        .unwrap();
        assert_eq!(got["choices"][0]["finish_reason"], finish, "{stop}");
    }
}

#[test]
fn message_cache_creation_breakdown_counts_as_prompt() {
    let got = m2c(&json!({"id": "m", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1, "cache_creation": {"ephemeral_5m_input_tokens": 2, "ephemeral_1h_input_tokens": 3}}}))
    .unwrap();
    assert_eq!(got["usage"]["prompt_tokens"], 6);
    assert_eq!(got["choices"][0]["message"]["content"], Value::Null);
}

#[test]
fn message_unknown_block_is_unsupported() {
    let r = m2c(
        &json!({"id": "m", "content": [{"type": "server_tool_use"}], "stop_reason": "end_turn"}),
    );
    assert!(matches!(r, Err(TranslateError::Upstream(_))), "{r:?}");
}

#[test]
fn chat_truncated_tool_arguments_are_kept() {
    let resp = |args: &str, finish: &str| {
        json!({"id": "x", "choices": [{"finish_reason": finish, "message": {
            "content": "hi", "tool_calls": [{"id": "c", "function": {"name": "f", "arguments": args}}]}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4}})
    };
    let got = c2m(&resp("{\"a\":", "length")).unwrap();
    assert_eq!(got["stop_reason"], "max_tokens");
    assert_eq!(got["content"][0], json!({"type": "text", "text": "hi"}));
    assert_eq!(
        got["content"][1]["input"],
        json!({"_partial_arguments": "{\"a\":"})
    );
    assert_eq!(got["usage"]["output_tokens"], 4);
    let r = c2m(&resp("{\"a\":", "tool_calls"));
    assert!(matches!(r, Err(TranslateError::Upstream(_))), "{r:?}");
    let r = c2m(&resp("[1]", "stop"));
    assert!(matches!(r, Err(TranslateError::Upstream(_))), "{r:?}");
}

#[test]
fn message_thinking_becomes_reasoning_content() {
    let got = m2c(&json!({"id": "m", "stop_reason": "end_turn", "content": [
        {"type": "thinking", "thinking": "step 1. ", "signature": "s"},
        {"type": "redacted_thinking", "data": "xx"},
        {"type": "thinking", "thinking": " step 2", "signature": "s"},
        {"type": "text", "text": "answer"}
    ]}))
    .unwrap();
    let msg = &got["choices"][0]["message"];
    assert_eq!(msg["reasoning_content"], "step 1. [redacted] step 2");
    assert_eq!(msg["content"], "answer");
    let none = m2c(
        &json!({"id": "m", "stop_reason": "end_turn", "content": [{"type": "text", "text": "a"}]}),
    )
    .unwrap();
    assert!(
        none["choices"][0]["message"]
            .get("reasoning_content")
            .is_none()
    );
}

#[test]
fn response_faults_are_upstream_errors() {
    assert!(matches!(
        chat_to_message(b"<html>"),
        Err(TranslateError::Upstream(_))
    ));
    assert!(matches!(
        message_to_chat(b"[]", 0),
        Err(TranslateError::Upstream(_))
    ));
    assert!(matches!(
        m2c(&json!({"id": "m", "content": "not an array"})),
        Err(TranslateError::Upstream(_))
    ));
}

#[test]
fn error_bodies_translate_both_ways() {
    use qwea_translate::{chat_error_to_messages, messages_error_to_chat};
    let v = |b: Vec<u8>| serde_json::from_slice::<Value>(&b).unwrap();
    let openai = br#"{"error":{"message":"Rate limit reached","type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;
    assert_eq!(
        v(chat_error_to_messages(429, openai)),
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Rate limit reached"}})
    );
    for (status, kind) in [
        (400, "invalid_request_error"),
        (401, "authentication_error"),
        (403, "permission_error"),
        (404, "not_found_error"),
        (500, "api_error"),
        (503, "api_error"),
    ] {
        assert_eq!(
            v(chat_error_to_messages(status, openai))["error"]["type"],
            kind,
            "{status}"
        );
    }
    assert_eq!(
        v(chat_error_to_messages(502, b"<html>bad gateway</html>"))["error"]["message"],
        "<html>bad gateway</html>"
    );
    assert_eq!(
        v(chat_error_to_messages(500, b""))["error"]["message"],
        "upstream error"
    );

    let anthropic =
        br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
    assert_eq!(
        v(messages_error_to_chat(529, anthropic)),
        json!({"error": {"message": "Overloaded", "type": "server_error", "param": null, "code": "overloaded_error"}})
    );
    assert_eq!(
        v(messages_error_to_chat(429, anthropic))["error"]["type"],
        "rate_limit_error"
    );
    assert_eq!(
        v(messages_error_to_chat(401, anthropic))["error"]["type"],
        "invalid_request_error"
    );
    assert_eq!(
        v(messages_error_to_chat(500, b"oops"))["error"]["code"],
        Value::Null
    );
}

#[test]
fn chat_tool_call_without_id_or_name_is_upstream_fault() {
    for call in [
        json!({"function": {"name": "f", "arguments": "{}"}}),
        json!({"id": "c", "function": {"arguments": "{}"}}),
        json!({"id": "", "function": {"name": "f", "arguments": "{}"}}),
    ] {
        let r = c2m(
            &json!({"id": "x", "choices": [{"finish_reason": "tool_calls", "message": {"tool_calls": [call]}}]}),
        );
        assert!(matches!(r, Err(TranslateError::Upstream(_))), "{r:?}");
    }
}

#[test]
fn message_consecutive_redacted_thinking_is_one_marker() {
    let got = m2c(&json!({"id": "m", "stop_reason": "end_turn", "content": [
        {"type": "redacted_thinking", "data": "a"},
        {"type": "redacted_thinking", "data": "b"},
        {"type": "thinking", "thinking": "t", "signature": "s"},
        {"type": "redacted_thinking", "data": "c"},
        {"type": "text", "text": "x"}
    ]}))
    .unwrap();
    assert_eq!(
        got["choices"][0]["message"]["reasoning_content"],
        "[redacted]t[redacted]"
    );
}
