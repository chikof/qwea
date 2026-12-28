//! Streaming translators, fed split at every byte position.
#![allow(clippy::unwrap_used, missing_docs)]

use qwea_translate::{ChatToMessagesStream, MessagesToChatStream};
use qwea_wire::SseEvents;
use serde_json::{Value, json};

/// Text deltas of both fixtures, in order: ASCII, raw multibyte, `\u` escapes with a surrogate
/// pair.
const TEXT: &str = "Hello é 世界 😀世😀";

const OPENAI: &str = "\
data: {\"id\":\"chatcmpl-9\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo é 世界 😀\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\\u4e16\\ud83d\\ude00\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"pa\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"é世\\\"}\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"glob\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":9,\"total_tokens\":109,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\n\
data: [DONE]\n\n";

const ANTHROPIC: &str = "\
event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_7\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"usage\":{\"input_tokens\":25,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":10,\"output_tokens\":1}}}\r\n\r\n\
event: ping\ndata: {\"type\":\"ping\"}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hm é\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo é 世界 😀\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"\\u4e16\\ud83d\\ude00\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\",\"input\":{}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":1}\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"glob\",\"input\":{}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":3}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":42}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

/// Two parallel calls announced together, arguments interleaved by index.
const INTERLEAVED: &str = "\
data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"type\":\"function\",\"function\":{\"name\":\"fa\",\"arguments\":\"\"}},{\"index\":1,\"id\":\"b\",\"type\":\"function\",\"function\":{\"name\":\"fb\",\"arguments\":\"\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"x\\\":\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"{\\\"y\\\":\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}},{\"index\":1,\"function\":{\"arguments\":\"2}\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: [DONE]\n\n";

/// Every parallel call reuses `index` 0 and announces itself with a new `id`.
const INDEX_REUSE: &str = "\
data: {\"id\":\"chatcmpl-2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"type\":\"function\",\"function\":{\"name\":\"fa\",\"arguments\":\"{\\\"x\\\":1}\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"b\",\"type\":\"function\",\"function\":{\"name\":\"fb\",\"arguments\":\"{\\\"y\\\":\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"2}\"}}]}}]}\n\n\
data: {\"id\":\"chatcmpl-2\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: [DONE]\n\n";

/// Parse SSE bytes into `(event name, data)`; non-JSON data (`[DONE]`) becomes a string value.
fn events(bytes: &[u8]) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    SseEvents::new().push(bytes, |name, data| {
        let v = serde_json::from_slice(data)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(data).into()));
        out.push((String::from_utf8_lossy(name).into_owned(), v));
    });
    out
}

fn run_chat_to_messages(chunks: &[&[u8]]) -> Vec<u8> {
    let mut t = ChatToMessagesStream::new();
    let mut out: Vec<u8> = chunks.iter().flat_map(|c| t.push(c)).collect();
    out.extend(t.finish());
    out
}

fn run_messages_to_chat(include_usage: bool, chunks: &[&[u8]]) -> Vec<u8> {
    let mut t = MessagesToChatStream::new(include_usage, 1700);
    let mut out: Vec<u8> = chunks.iter().flat_map(|c| t.push(c)).collect();
    out.extend(t.finish());
    out
}

/// Output for the whole input must equal the output for every 2-way split, a coarse 3-way split
/// grid and byte-wise delivery.
fn assert_split_independent(input: &str, run: impl Fn(&[&[u8]]) -> Vec<u8>) {
    let b = input.as_bytes();
    let whole = run(&[b]);
    for at in 0..=b.len() {
        let (x, y) = b.split_at(at);
        assert_eq!(run(&[x, y]), whole, "split at {at}");
    }
    for i in (0..b.len()).step_by(13) {
        for j in (i..b.len()).step_by(17) {
            assert_eq!(
                run(&[&b[..i], &b[i..j], &b[j..]]),
                whole,
                "split at {i},{j}"
            );
        }
    }
    let bytewise: Vec<&[u8]> = b.chunks(1).collect();
    assert_eq!(run(&bytewise), whole, "byte-wise");
}

#[test]
fn chat_to_messages_event_sequence() {
    let out = run_chat_to_messages(&[OPENAI.as_bytes()]);
    let ev = events(&out);
    let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
    );
    assert_eq!(ev[0].1["message"]["id"], "msg_9");
    assert_eq!(ev[0].1["message"]["model"], "gpt-5");
    assert_eq!(
        ev[1].1["content_block"],
        json!({"type": "text", "text": ""})
    );
    assert_eq!(
        ev[2].1["delta"],
        json!({"type": "text_delta", "text": "Hel"})
    );
    let text: String = ev[2..5]
        .iter()
        .map(|(_, e)| e["delta"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(text, TEXT);
    assert_eq!(ev[6].1["index"], 1);
    assert_eq!(
        ev[6].1["content_block"],
        json!({"type": "tool_use", "id": "c1", "name": "read", "input": {}})
    );
    assert_eq!(
        ev[7].1["delta"],
        json!({"type": "input_json_delta", "partial_json": "{\"path\":\"é世\"}"})
    );
    assert_eq!(ev[9].1["index"], 2);
    assert_eq!(ev[9].1["content_block"]["id"], "c2");
    assert_eq!(ev[10].1["delta"]["partial_json"], "{}");
    assert_eq!(ev[12].1["delta"]["stop_reason"], "tool_use");
    assert_eq!(
        ev[12].1["usage"],
        json!({"input_tokens": 60, "output_tokens": 9, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 40})
    );
}

#[test]
fn chat_to_messages_is_split_independent() {
    assert_split_independent(OPENAI, run_chat_to_messages);
    assert_split_independent(INTERLEAVED, run_chat_to_messages);
    assert_split_independent(INDEX_REUSE, run_chat_to_messages);
}

/// `(id, name, input)` of every `tool_use` block in an Anthropic event list, with the invariant
/// that blocks never overlap and indices are dense.
fn tool_uses(ev: &[(String, Value)]) -> Vec<(String, String, Value)> {
    let mut out = Vec::new();
    let mut open: Option<(u64, String, String, String)> = None;
    let mut next = 0;
    for (name, e) in ev {
        match name.as_str() {
            "content_block_start" => {
                assert!(open.is_none(), "overlapping blocks: {ev:#?}");
                assert_eq!(e["index"], next);
                let b = &e["content_block"];
                open = Some((
                    next,
                    b["id"].as_str().unwrap_or("").into(),
                    b["name"].as_str().unwrap_or("").into(),
                    String::new(),
                ));
                next += 1;
            }
            "content_block_delta" => {
                let o = open.as_mut().unwrap();
                assert_eq!(e["index"], o.0);
                if let Some(p) = e["delta"]["partial_json"].as_str() {
                    o.3.push_str(p);
                }
            }
            "content_block_stop" => {
                let (_, id, name, json) = open.take().unwrap();
                if !id.is_empty() {
                    out.push((id, name, serde_json::from_str(&json).unwrap()));
                }
            }
            _ => {}
        }
    }
    assert!(open.is_none());
    out
}

#[test]
fn chat_to_messages_interleaved_parallel_calls() {
    let ev = events(&run_chat_to_messages(&[INTERLEAVED.as_bytes()]));
    assert_eq!(
        tool_uses(&ev),
        [
            ("a".into(), "fa".into(), json!({"x": 1})),
            ("b".into(), "fb".into(), json!({"y": 2})),
        ]
    );
    assert_eq!(ev.last().unwrap().0, "message_stop");
    assert!(!ev.iter().any(|(n, _)| n == "error"));
}

#[test]
fn chat_to_messages_index_reuse_with_new_ids() {
    let ev = events(&run_chat_to_messages(&[INDEX_REUSE.as_bytes()]));
    // `b` gets a new id on index 0, so it is a new call; its later arguments (no id) belong to
    // the newest call on that index.
    assert_eq!(
        tool_uses(&ev),
        [
            ("a".into(), "fa".into(), json!({"x": 1})),
            ("b".into(), "fb".into(), json!({"y": 2})),
        ]
    );
}

fn chunk(delta: &Value, finish: Option<&str>) -> String {
    let c = json!({"id": "chatcmpl-3", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    format!("data: {c}\n\n")
}

fn last_error(input: &str) -> Value {
    let ev = events(&run_chat_to_messages(&[input.as_bytes()]));
    let (name, v) = ev.last().unwrap();
    assert_eq!(name, "error", "{ev:#?}");
    assert!(!ev.iter().any(|(n, _)| n == "message_stop"));
    v["error"]["message"].clone()
}

#[test]
fn chat_to_messages_never_invents_ids_or_names() {
    // Arguments for an index that never announced a name.
    let s = chunk(
        &json!({"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}),
        None,
    ) + &chunk(&json!({}), Some("tool_calls"))
        + "data: [DONE]\n\n";
    assert!(last_error(&s).as_str().unwrap().contains("id or a name"));
    // No fabricated `call_0` block was ever started.
    let ev = events(&run_chat_to_messages(&[s.as_bytes()]));
    assert!(!ev.iter().any(|(n, _)| n == "content_block_start"));
}

#[test]
fn chat_to_messages_data_for_finished_call_is_an_error() {
    let call = |id: &str, args: &str| {
        chunk(
            &json!({"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": "f", "arguments": args}}]}),
            None,
        )
    };
    let s = call("a", "{}")
        + &call("b", "{}")
        + &chunk(
            &json!({"tool_calls": [{"index": 0, "id": "a", "function": {"arguments": "{}"}}]}),
            None,
        );
    // `a` was closed when `b` appeared; a late delta naming `a` again starts a third call, which
    // is fine, but args for a closed call without an id are refused. Here index 0 now means `b`.
    let ev = events(&run_chat_to_messages(&[s.as_bytes()]));
    assert!(tool_uses(&ev).len() <= 3);
    let s = chunk(
        &json!({"tool_calls": [{"index": 0, "id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}),
        None,
    ) + &chunk(&json!({"content": "text"}), None)
        + &chunk(
            &json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"late\":1}"}}]}),
            None,
        );
    assert!(
        last_error(&s)
            .as_str()
            .unwrap()
            .contains("after the call finished")
    );
}

#[test]
fn chat_to_messages_bad_tool_arguments() {
    let call = |args: &str, finish: &str| {
        chunk(
            &json!({"tool_calls": [{"index": 0, "id": "a", "type": "function", "function": {"name": "f", "arguments": args}}]}),
            None,
        ) + &chunk(&json!({}), Some(finish))
            + "data: [DONE]\n\n"
    };
    let ev = events(&run_chat_to_messages(&[
        call("{\"a\":", "length").as_bytes()
    ]));
    assert_eq!(
        tool_uses(&ev),
        [(
            "a".into(),
            "f".into(),
            json!({"_partial_arguments": "{\"a\":"})
        )]
    );
    assert_eq!(
        ev.iter().find(|(n, _)| n == "message_delta").unwrap().1["delta"]["stop_reason"],
        "max_tokens"
    );
    assert!(
        last_error(&call("{\"a\":", "tool_calls"))
            .as_str()
            .unwrap()
            .contains("not a JSON object")
    );
    assert!(
        last_error(&call("[1]", "tool_calls"))
            .as_str()
            .unwrap()
            .contains("not a JSON object")
    );
}

#[test]
fn chat_to_messages_truncated_error_and_garbage() {
    let cut = &OPENAI[..OPENAI.find("data: {\"id\":\"chatcmpl-9\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},").unwrap()];
    let ev = events(&run_chat_to_messages(&[cut.as_bytes()]));
    assert_eq!(ev.last().unwrap().0, "error");
    assert!(!ev.iter().any(|(n, _)| n == "message_stop"));
    // The open tool block is stopped before the error.
    let names: Vec<&str> = ev.iter().map(|(n, _)| n.as_str()).collect();
    let starts = names
        .iter()
        .filter(|n| **n == "content_block_start")
        .count();
    let stops = names.iter().filter(|n| **n == "content_block_stop").count();
    assert_eq!(starts, stops);

    let err = "data: {\"error\":{\"message\":\"boom\",\"type\":\"server_error\"}}\n\n";
    let ev = events(&run_chat_to_messages(&[err.as_bytes()]));
    assert_eq!(ev[0].0, "message_start");
    assert_eq!(ev[1].0, "error");
    assert_eq!(
        ev[1].1["error"],
        json!({"type": "server_error", "message": "boom"})
    );

    let garbage = chunk(&json!({"content": "hi"}), None)
        + "data: {not json\n\n"
        + &chunk(&json!({"content": "x"}), None);
    let ev = events(&run_chat_to_messages(&[garbage.as_bytes()]));
    assert_eq!(ev.last().unwrap().0, "error");
    assert_eq!(
        ev.iter()
            .filter(|(n, _)| n == "content_block_delta")
            .count(),
        1
    );
}

#[test]
fn messages_to_chat_chunks_with_usage() {
    let out = run_messages_to_chat(true, &[ANTHROPIC.as_bytes()]);
    assert!(out.ends_with(b"data: [DONE]\n\n"));
    let ev = events(&out);
    let data: Vec<&Value> = ev.iter().map(|(_, v)| v).collect();
    // role, reasoning, "Hel", "lo ..", "\u.." , tool 1 start + 2 deltas, tool 2 start + 1 delta,
    // finish, usage, [DONE]
    assert_eq!(data.len(), 13, "{data:#?}");
    assert_eq!(data[0]["id"], "chatcmpl-7");
    assert_eq!(data[0]["object"], "chat.completion.chunk");
    assert_eq!(data[0]["created"], 1700);
    assert_eq!(data[0]["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(data[1]["choices"][0]["delta"]["reasoning_content"], "hm é");
    let text: String = data[2..5]
        .iter()
        .map(|d| d["choices"][0]["delta"]["content"].as_str().unwrap())
        .collect();
    assert_eq!(text, TEXT);
    assert_eq!(
        data[5]["choices"][0]["delta"]["tool_calls"][0],
        json!({"index": 0, "id": "t1", "type": "function", "function": {"name": "read", "arguments": ""}})
    );
    assert_eq!(
        data[6]["choices"][0]["delta"]["tool_calls"][0],
        json!({"index": 0, "function": {"arguments": "{\"pa"}})
    );
    assert_eq!(data[8]["choices"][0]["delta"]["tool_calls"][0]["index"], 1);
    assert_eq!(data[8]["choices"][0]["delta"]["tool_calls"][0]["id"], "t2");
    assert_eq!(
        data[9]["choices"][0]["delta"]["tool_calls"][0],
        json!({"index": 1, "function": {"arguments": "{}"}})
    );
    assert_eq!(data[10]["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(data[11]["choices"], json!([]));
    assert_eq!(
        data[11]["usage"],
        json!({"prompt_tokens": 40, "completion_tokens": 42, "total_tokens": 82, "prompt_tokens_details": {"cached_tokens": 5}})
    );
    assert_eq!(data[12], &Value::String("[DONE]".into()));
}

#[test]
fn messages_to_chat_omits_usage_chunk_unless_asked() {
    let out = run_messages_to_chat(false, &[ANTHROPIC.as_bytes()]);
    let ev = events(&out);
    assert_eq!(ev.len(), 12);
    assert!(ev.iter().all(|(_, v)| v.get("usage").is_none()));
    assert!(out.ends_with(b"data: [DONE]\n\n"));
}

#[test]
fn messages_to_chat_is_split_independent() {
    assert_split_independent(ANTHROPIC, |c| run_messages_to_chat(true, c));
    assert_split_independent(ANTHROPIC, |c| run_messages_to_chat(false, c));
}

#[test]
fn messages_to_chat_redacted_thinking_and_errors() {
    let red = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"m\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"x\"}}\n\n\
event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let ev = events(&run_messages_to_chat(false, &[red.as_bytes()]));
    assert_eq!(
        ev[1].1["choices"][0]["delta"]["reasoning_content"],
        "[redacted]"
    );

    let err = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
    let ev = events(&run_messages_to_chat(true, &[err.as_bytes()]));
    assert_eq!(
        ev[0].1["error"],
        json!({"type": "overloaded_error", "message": "Overloaded"})
    );
    assert_eq!(ev[1].1, Value::String("[DONE]".into()));

    let cut = &ANTHROPIC[..ANTHROPIC.find("event: message_delta").unwrap()];
    let ev = events(&run_messages_to_chat(true, &[cut.as_bytes()]));
    assert!(ev.iter().any(|(_, v)| v.get("error").is_some()));

    // A text_delta with a lone surrogate escape is not valid JSON for serde_json: loud, not silent.
    let bad = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"a\\ud83d\"}}\n\n";
    let ev = events(&run_messages_to_chat(true, &[bad.as_bytes()]));
    assert!(
        ev.iter()
            .any(|(_, v)| v["error"]["message"] == "unparsable event in upstream stream"),
        "{ev:#?}"
    );
}

/// OpenAI stream -> Anthropic events -> OpenAI chunks keeps text and each tool call, grouped by
/// `index`.
#[test]
fn stream_round_trip_keeps_content() {
    let mid = run_chat_to_messages(&[OPENAI.as_bytes()]);
    let back = events(&run_messages_to_chat(true, &[&mid]));
    let text: String = back
        .iter()
        .filter_map(|(_, v)| v["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, TEXT);
    let mut calls: Vec<(u64, String)> = Vec::new();
    for (_, v) in &back {
        for c in v["choices"][0]["delta"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let i = c["index"].as_u64().unwrap();
            if calls.len() as u64 <= i {
                calls.push((i, String::new()));
            }
            calls[i as usize]
                .1
                .push_str(c["function"]["arguments"].as_str().unwrap());
        }
    }
    assert_eq!(
        calls,
        [(0, "{\"path\":\"é世\"}".to_owned()), (1, "{}".to_owned())]
    );
    assert!(
        back.iter()
            .any(|(_, v)| v["choices"][0]["finish_reason"] == "tool_calls")
    );
}

#[test]
fn messages_to_chat_stream_collapses_redacted_blocks() {
    let block = |i: u32| {
        format!(
            "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"redacted_thinking\",\"data\":\"x\"}}}}\n\n\
event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{i}}}\n\n"
        )
    };
    let s = format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\"}}}}\n\n{}{}\
event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
        block(0),
        block(1)
    );
    let ev = events(&run_messages_to_chat(false, &[s.as_bytes()]));
    let marks = ev
        .iter()
        .filter(|(_, v)| v["choices"][0]["delta"]["reasoning_content"] == "[redacted]")
        .count();
    assert_eq!(marks, 1);
}

/// 1 MB of arguments in 8-byte deltas while a second call is open must stay linear: the old
/// per-delta full parse made this quadratic. Output is checked, not timed.
#[test]
fn chat_to_messages_large_arguments_in_tiny_deltas() {
    let value = "x".repeat(1_000_000 - 20);
    let args = format!("{{\"k\":\"{value}\",\"n\":[1,{{\"a\":\"\\\"}}\"}}]}}");
    let mut s = chunk(
        &json!({"tool_calls": [
            {"index": 0, "id": "a", "type": "function", "function": {"name": "big", "arguments": ""}},
            {"index": 1, "id": "b", "type": "function", "function": {"name": "small", "arguments": ""}}
        ]}),
        None,
    );
    let mut at = 0;
    while at < args.len() {
        let mut end = (at + 8).min(args.len());
        while !args.is_char_boundary(end) {
            end += 1;
        }
        s += &chunk(
            &json!({"tool_calls": [{"index": 0, "function": {"arguments": &args[at..end]}}]}),
            None,
        );
        at = end;
    }
    s += &chunk(
        &json!({"tool_calls": [{"index": 1, "function": {"arguments": "{\"y\":2}"}}]}),
        None,
    );
    s += &chunk(&json!({}), Some("tool_calls"));
    s += "data: [DONE]\n\n";
    let mut t = ChatToMessagesStream::new();
    let mut out = Vec::new();
    for c in s.as_bytes().chunks(4096) {
        out.extend(t.push(c));
    }
    out.extend(t.finish());
    let ev = events(&out);
    let uses = tool_uses(&ev);
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].0, "a");
    assert_eq!(uses[0].2, serde_json::from_str::<Value>(&args).unwrap());
    assert_eq!(uses[1], ("b".into(), "small".into(), json!({"y": 2})));
    // One input_json_delta per call.
    assert_eq!(
        ev.iter()
            .filter(|(n, _)| n == "content_block_delta")
            .count(),
        2
    );
    assert_eq!(ev.last().unwrap().0, "message_stop");
}
