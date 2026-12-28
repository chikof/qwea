//! Golden request pairs, both directions.
#![allow(clippy::unwrap_used, missing_docs)]

use qwea_translate::{TranslateError, chat_to_messages, messages_to_chat};
use serde_json::{Value, json};

fn m2c(v: &Value) -> Result<Value, TranslateError> {
    let out = messages_to_chat(&serde_json::to_vec(v).unwrap())?;
    Ok(serde_json::from_slice(&out).unwrap())
}

fn c2m(v: &Value) -> Result<Value, TranslateError> {
    let out = chat_to_messages(&serde_json::to_vec(v).unwrap())?;
    Ok(serde_json::from_slice(&out).unwrap())
}

fn unsupported(r: Result<Value, TranslateError>, needle: &str) {
    match r {
        Err(TranslateError::Unsupported(m)) => assert!(m.contains(needle), "{m}"),
        other => panic!("expected Unsupported({needle}), got {other:?}"),
    }
}

#[test]
fn messages_text_system_and_options() {
    let got = m2c(&json!({
        "model": "gpt-5",
        "max_tokens": 256,
        "system": [
            {"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "Be kind."}
        ],
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
            {"role": "user", "content": [{"type": "text", "text": "bye", "cache_control": {"type": "ephemeral"}}]}
        ],
        "temperature": 0.5,
        "top_p": 0.9,
        "stop_sequences": ["END"],
        "metadata": {"user_id": "u1"},
        "stream": true
    }))
    .unwrap();
    assert_eq!(
        got,
        json!({
            "model": "gpt-5",
            "max_completion_tokens": 256,
            "messages": [
                {"role": "system", "content": "Be brief.\n\nBe kind."},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                {"role": "user", "content": "bye"}
            ],
            "temperature": 0.5,
            "top_p": 0.9,
            "stop": ["END"],
            "user": "u1",
            "stream": true,
            "stream_options": {"include_usage": true}
        })
    );
}

#[test]
fn messages_tool_round_trip_turns() {
    let got = m2c(&json!({
        "model": "gpt-5",
        "max_tokens": 10,
        "tools": [{"name": "read", "description": "Read a file", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
        "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
        "messages": [
            {"role": "user", "content": "read a and b"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "ok"},
                {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a"}},
                {"type": "tool_use", "id": "t2", "name": "read", "input": {"path": "b"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "A"},
                {"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "no"}, {"type": "text", "text": "file"}], "is_error": true},
                {"type": "text", "text": "thanks"}
            ]}
        ]
    }))
    .unwrap();
    assert_eq!(
        got,
        json!({
            "model": "gpt-5",
            "max_completion_tokens": 10,
            "tools": [{"type": "function", "function": {"name": "read", "description": "Read a file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}],
            "tool_choice": "required",
            "parallel_tool_calls": false,
            "messages": [
                {"role": "user", "content": "read a and b"},
                {"role": "assistant", "content": "ok", "tool_calls": [
                    {"id": "t1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}},
                    {"id": "t2", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"b\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "t1", "content": "A"},
                {"role": "tool", "tool_call_id": "t2", "content": "Error: no\nfile"},
                {"role": "user", "content": "thanks"}
            ]
        })
    );
}

#[test]
fn messages_tool_use_without_text_has_null_content() {
    let got = m2c(&json!({
        "model": "gpt-5", "max_tokens": 1,
        "messages": [{"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "n", "input": {}}]}]
    }))
    .unwrap();
    assert_eq!(got["messages"][0]["content"], Value::Null);
    assert_eq!(
        got["messages"][0]["tool_calls"][0]["function"]["arguments"],
        "{}"
    );
}

#[test]
fn messages_tool_choice_variants() {
    let base = |tc: Value| {
        m2c(&json!({
            "model": "gpt-5", "max_tokens": 1, "messages": [],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}],
            "tool_choice": tc
        }))
        .unwrap()
    };
    assert_eq!(base(json!({"type": "auto"}))["tool_choice"], "auto");
    assert_eq!(base(json!({"type": "none"}))["tool_choice"], "none");
    assert_eq!(
        base(json!({"type": "tool", "name": "f"}))["tool_choice"],
        json!({"type": "function", "function": {"name": "f"}})
    );
}

#[test]
fn messages_images() {
    let got = m2c(&json!({
        "model": "gpt-5", "max_tokens": 1,
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what?"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
            {"type": "image", "source": {"type": "url", "url": "https://x/y.jpg"}}
        ]}]
    }))
    .unwrap();
    assert_eq!(
        got["messages"][0]["content"],
        json!([
            {"type": "text", "text": "what?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            {"type": "image_url", "image_url": {"url": "https://x/y.jpg"}}
        ])
    );
}

#[test]
fn messages_unsupported_features() {
    let req = |extra: Value| {
        let mut v = json!({"model": "gpt-5", "max_tokens": 1, "messages": [{"role": "user", "content": "x"}]});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    unsupported(
        m2c(&req(
            json!({"thinking": {"type": "enabled", "budget_tokens": 1024}}),
        )),
        "thinking",
    );
    unsupported(m2c(&req(json!({"top_k": 5}))), "top_k");
    assert!(m2c(&req(json!({"thinking": {"type": "disabled"}}))).is_ok());
    let hist = |block: Value| json!({"model": "gpt-5", "max_tokens": 1, "messages": [{"role": "assistant", "content": [block]}]});
    unsupported(
        m2c(&hist(
            json!({"type": "thinking", "thinking": "hm", "signature": "s"}),
        )),
        "thinking",
    );
    unsupported(
        m2c(&hist(json!({"type": "redacted_thinking", "data": "s"}))),
        "thinking",
    );
    let doc = json!({"model": "gpt-5", "max_tokens": 1, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "AA"}}
    ]}]});
    unsupported(m2c(&doc), "document");
    let server_tool = json!({"model": "gpt-5", "max_tokens": 1, "messages": [], "tools": [{"type": "web_search_20250305", "name": "web_search"}]});
    unsupported(m2c(&server_tool), "web_search");
}

#[test]
fn messages_malformed_input_is_invalid() {
    assert!(matches!(
        messages_to_chat(b"nope"),
        Err(TranslateError::Json(_))
    ));
    assert!(matches!(
        messages_to_chat(b"[]"),
        Err(TranslateError::Invalid(_))
    ));
    assert!(matches!(
        m2c(&json!({"model": "x"})),
        Err(TranslateError::Invalid(_))
    ));
}

#[test]
fn chat_text_system_developer_and_options() {
    let got = c2m(&json!({
        "model": "claude-sonnet-4-5",
        "max_completion_tokens": 100,
        "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "developer", "content": [{"type": "text", "text": "Be kind."}]},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
            {"role": "user", "content": "again"}
        ],
        "temperature": 0.2,
        "stop": "END",
        "user": "u1",
        "stream": true,
        "stream_options": {"include_usage": true},
        "seed": 7
    }))
    .unwrap();
    assert_eq!(
        got,
        json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 100,
            "system": "Be brief.\n\nBe kind.",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
                {"role": "user", "content": "again"}
            ],
            "temperature": 0.2,
            "stop_sequences": ["END"],
            "metadata": {"user_id": "u1"},
            "stream": true
        })
    );
}

#[test]
fn chat_default_and_legacy_max_tokens() {
    let msgs = json!([{"role": "user", "content": "x"}]);
    let a = c2m(&json!({"model": "m", "messages": msgs})).unwrap();
    assert_eq!(a["max_tokens"], qwea_translate::DEFAULT_MAX_TOKENS);
    let b = c2m(&json!({"model": "m", "messages": msgs, "max_tokens": 5})).unwrap();
    assert_eq!(b["max_tokens"], 5);
    let c =
        c2m(&json!({"model": "m", "messages": msgs, "max_tokens": 5, "max_completion_tokens": 9}))
            .unwrap();
    assert_eq!(c["max_tokens"], 9);
}

#[test]
fn chat_tool_calls_and_results_merge_into_one_user_turn() {
    let got = c2m(&json!({
        "model": "claude-sonnet-4-5",
        "tools": [{"type": "function", "function": {"name": "read", "description": "Read", "parameters": {"type": "object"}}}],
        "tool_choice": "required",
        "parallel_tool_calls": false,
        "messages": [
            {"role": "user", "content": "read a and b"},
            {"role": "assistant", "content": "ok", "tool_calls": [
                {"id": "t1", "type": "function", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}},
                {"id": "t2", "type": "function", "function": {"name": "read", "arguments": ""}}
            ]},
            {"role": "tool", "tool_call_id": "t1", "content": "A"},
            {"role": "tool", "tool_call_id": "t2", "content": [{"type": "text", "text": "B"}]},
            {"role": "user", "content": "thanks"}
        ]
    }))
    .unwrap();
    assert_eq!(
        got,
        json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4096,
            "tools": [{"name": "read", "description": "Read", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
            "messages": [
                {"role": "user", "content": "read a and b"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "ok"},
                    {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a"}},
                    {"type": "tool_use", "id": "t2", "name": "read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "A"},
                    {"type": "tool_result", "tool_use_id": "t2", "content": "B"},
                    {"type": "text", "text": "thanks"}
                ]}
            ]
        })
    );
}

#[test]
fn chat_tool_choice_variants() {
    let tools = json!([{"type": "function", "function": {"name": "f"}}]);
    let with = |tc: Value| {
        c2m(&json!({"model": "m", "messages": [], "tools": tools, "tool_choice": tc})).unwrap()["tool_choice"].clone()
    };
    assert_eq!(with(json!("auto")), json!({"type": "auto"}));
    assert_eq!(with(json!("none")), json!({"type": "none"}));
    assert_eq!(
        with(json!({"type": "function", "function": {"name": "f"}})),
        json!({"type": "tool", "name": "f"})
    );
}

#[test]
fn chat_images() {
    let got = c2m(&json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            {"type": "image_url", "image_url": {"url": "https://x/y.jpg"}}
        ]}]
    }))
    .unwrap();
    assert_eq!(
        got["messages"][0]["content"],
        json!([
            {"type": "text", "text": "what?"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
            {"type": "image", "source": {"type": "url", "url": "https://x/y.jpg"}}
        ])
    );
}

#[test]
fn chat_unsupported_features() {
    let req = |extra: Value| {
        let mut v = json!({"model": "m", "messages": [{"role": "user", "content": "x"}]});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    unsupported(c2m(&req(json!({"n": 2}))), "`n`");
    unsupported(c2m(&req(json!({"logprobs": true}))), "logprobs");
    unsupported(
        c2m(&req(
            json!({"response_format": {"type": "json_schema", "json_schema": {}}}),
        )),
        "response_format",
    );
    unsupported(
        c2m(&req(json!({"audio": {"voice": "x", "format": "mp3"}}))),
        "audio",
    );
    unsupported(c2m(&req(json!({"modalities": ["text", "audio"]}))), "audio");
    assert!(
        c2m(&req(
            json!({"n": 1, "logprobs": false, "response_format": {"type": "text"}})
        ))
        .is_ok()
    );
    let part = json!({"model": "m", "messages": [{"role": "user", "content": [{"type": "input_audio", "input_audio": {}}]}]});
    unsupported(c2m(&part), "input_audio");
}

#[test]
fn chat_bad_tool_arguments_is_invalid() {
    let r = c2m(&json!({"model": "m", "messages": [
        {"role": "assistant", "tool_calls": [{"id": "t", "type": "function", "function": {"name": "f", "arguments": "{oops"}}]}
    ]}));
    assert!(matches!(r, Err(TranslateError::Invalid(_))), "{r:?}");
    let r = c2m(&json!({"model": "m", "messages": [
        {"role": "assistant", "tool_calls": [{"id": "t", "type": "function", "function": {"name": "f", "arguments": "[1]"}}]}
    ]}));
    assert!(matches!(r, Err(TranslateError::Invalid(_))), "{r:?}");
}

/// Messages -> Chat -> Messages keeps the conversation (modulo `cache_control` and defaults).
#[test]
fn round_trip_messages_chat_messages() {
    let original = json!({
        "model": "gpt-5",
        "max_tokens": 64,
        "system": "sys",
        "tools": [{"name": "read", "description": "Read", "input_schema": {"type": "object", "properties": {"p": {"type": "string"}}}}],
        "tool_choice": {"type": "tool", "name": "read"},
        "temperature": 1.0,
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "ok"},
                {"type": "tool_use", "id": "t1", "name": "read", "input": {"p": "a"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "A"},
                {"type": "text", "text": "thanks"}
            ]}
        ]
    });
    assert_eq!(c2m(&m2c(&original).unwrap()).unwrap(), original);
}

#[test]
fn messages_unknown_fields_are_refused_by_name() {
    let base = |extra: Value| {
        let mut v = json!({"model": "gpt-5", "max_tokens": 1, "messages": [{"role": "user", "content": "x"}]});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    unsupported(
        m2c(&base(
            json!({"output_config": {"format": {"type": "json_schema"}}}),
        )),
        "output_config",
    );
    unsupported(m2c(&base(json!({"mcp_servers": []}))), "mcp_servers");
    unsupported(
        m2c(&base(json!({"metadata": {"user_id": "u", "other": 1}}))),
        "other",
    );
    assert!(m2c(&base(json!({"service_tier": "auto"}))).is_ok());
    let nested = |msg: Value| json!({"model": "gpt-5", "max_tokens": 1, "messages": [msg]});
    unsupported(
        m2c(&nested(
            json!({"role": "user", "content": [{"type": "text", "text": "x", "citations": []}]}),
        )),
        "citations",
    );
    unsupported(
        m2c(&nested(
            json!({"role": "user", "name": "bob", "content": "x"}),
        )),
        "name",
    );
    unsupported(
        m2c(
            &json!({"model": "gpt-5", "max_tokens": 1, "messages": [], "tools": [{"name": "f", "input_schema": {}, "strict": true}]}),
        ),
        "strict",
    );
    assert!(
        m2c(&json!({"model": "gpt-5", "max_tokens": 1, "messages": [], "tools": [{"name": "f", "input_schema": {}, "strict": false}]}))
            .is_ok()
    );
}

#[test]
fn chat_unknown_fields_are_refused_by_name() {
    let base = |extra: Value| {
        let mut v = json!({"model": "m", "messages": [{"role": "user", "content": "x"}]});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    unsupported(
        c2m(&base(json!({"web_search_options": {}}))),
        "web_search_options",
    );
    unsupported(
        c2m(&base(
            json!({"prediction": {"type": "content", "content": "x"}}),
        )),
        "prediction",
    );
    unsupported(c2m(&base(json!({"verbosity": "low"}))), "verbosity");
    let ok = json!({"seed": 1, "frequency_penalty": 0.1, "presence_penalty": 0.1, "logit_bias": {}, "store": false, "metadata": {"a": "b"}, "stream_options": {"include_usage": true}, "service_tier": "auto"});
    assert!(c2m(&base(ok)).is_ok());
    unsupported(
        c2m(&json!({"model": "m", "messages": [{"role": "user", "name": "bob", "content": "x"}]})),
        "name",
    );
    unsupported(
        c2m(
            &json!({"model": "m", "messages": [], "tools": [{"type": "function", "function": {"name": "f", "strict": true}}]}),
        ),
        "strict",
    );
    assert!(
        c2m(&json!({"model": "m", "messages": [], "tools": [{"type": "function", "function": {"name": "f", "strict": false}}]}))
            .is_ok()
    );
    unsupported(
        c2m(
            &json!({"model": "m", "messages": [{"role": "user", "content": [{"type": "text", "text": "x", "cache": 1}]}]}),
        ),
        "cache",
    );
}

#[test]
fn chat_sampling_rules_toward_anthropic() {
    let with = |extra: Value| {
        let mut v = json!({"model": "m", "messages": [{"role": "user", "content": "x"}]});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        c2m(&v)
    };
    unsupported(with(json!({"temperature": 1.3})), "temperature");
    unsupported(with(json!({"temperature": 0.5, "top_p": 0.9})), "top_p");
    assert!(with(json!({"temperature": 1.0})).is_ok());
    assert!(with(json!({"top_p": 0.9})).is_ok());
    assert!(with(json!({"temperature": 0.5, "top_p": null})).is_ok());
}

#[test]
fn chat_empty_content_handling() {
    let empty = |content: Value| {
        c2m(&json!({"model": "m", "messages": [{"role": "user", "content": content}]}))
    };
    for c in [
        json!(""),
        json!("  \n"),
        json!([]),
        json!([{"type": "text", "text": ""}]),
        Value::Null,
    ] {
        assert!(
            matches!(empty(c.clone()), Err(TranslateError::Invalid(_))),
            "{c}"
        );
    }
    // Whitespace-only text after a tool call is dropped, not forwarded.
    let got = c2m(&json!({"model": "m", "messages": [
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": "\n", "tool_calls": [{"id": "t", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t", "content": "ok"}
    ]}))
    .unwrap();
    assert_eq!(
        got["messages"][1]["content"],
        json!([{"type": "tool_use", "id": "t", "name": "f", "input": {}}])
    );
}

#[test]
fn chat_reasoning_content_in_history_is_dropped() {
    // Turn 2 of a tool loop: the client echoes the assistant message with our `reasoning_content`.
    let got = c2m(&json!({"model": "m", "messages": [
        {"role": "user", "content": "go"},
        {"role": "assistant", "content": null, "reasoning_content": "I should call f",
         "tool_calls": [{"id": "t", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "t", "name": "f", "content": "ok"},
        {"role": "assistant", "content": "done", "reasoning_content": "", "annotations": []},
        {"role": "user", "content": "thanks"}
    ]}))
    .unwrap();
    assert_eq!(
        got["messages"],
        json!([
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "f", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]},
            {"role": "assistant", "content": "done"},
            {"role": "user", "content": "thanks"}
        ])
    );
    assert!(!got.to_string().contains("I should call f"));
}

#[test]
fn chat_accepts_and_drops_bookkeeping_fields() {
    let got = c2m(
        &json!({"model": "m", "messages": [{"role": "user", "content": "x"}],
        "prompt_cache_key": "k", "prompt_cache_retention": "24h", "safety_identifier": "s"}),
    )
    .unwrap();
    assert_eq!(got.as_object().unwrap().len(), 3); // model, messages, max_tokens
}

#[test]
fn chat_text_part_cache_control_is_kept() {
    let got = c2m(&json!({"model": "m", "messages": [
        {"role": "system", "content": [
            {"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "more"}
        ]},
        {"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}
    ]}))
    .unwrap();
    assert_eq!(
        got["system"],
        json!([
            {"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "more"}
        ])
    );
    assert_eq!(
        got["messages"][0]["content"],
        json!([{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}])
    );
}

#[test]
fn chat_top_p_one_counts_as_absent() {
    let r = |extra: Value| {
        let mut v = json!({"model": "m", "messages": [{"role": "user", "content": "x"}]});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        c2m(&v)
    };
    let got = r(json!({"temperature": 0.5, "top_p": 1})).unwrap();
    assert_eq!(got["temperature"], 0.5);
    assert!(got.get("top_p").is_none());
    assert!(r(json!({"top_p": 1.0})).unwrap().get("top_p").is_none());
    unsupported(r(json!({"temperature": 0.5, "top_p": 0.95})), "top_p");
}

#[test]
fn chat_wants_usage_reads_stream_options() {
    use qwea_translate::chat_wants_usage;
    assert!(chat_wants_usage(
        br#"{"stream":true,"stream_options":{"include_usage":true}}"#
    ));
    assert!(!chat_wants_usage(
        br#"{"stream":true,"stream_options":{"include_usage":false}}"#
    ));
    assert!(!chat_wants_usage(br#"{"stream":true}"#));
    assert!(!chat_wants_usage(b"garbage"));
}
