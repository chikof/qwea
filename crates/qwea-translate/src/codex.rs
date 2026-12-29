//! Pure conversion between Chat Completions and the streaming Codex Responses API.
use crate::{
    TranslateError,
    translate_error::{invalid, unsupported, upstream},
    util,
};
use qwea_wire::SseEvents;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

type Result<T> = std::result::Result<T, TranslateError>;
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    util::str_of(v, k, "Chat request")
}
fn text(v: &Value) -> Result<String> {
    if let Some(s) = v.as_str() {
        return Ok(s.into());
    }
    let mut out = String::new();
    for part in v.as_array().ok_or_else(|| invalid("content"))? {
        if part["type"] != "text" {
            return Err(unsupported("content.type"));
        }
        out.push_str(field(part, "text")?);
    }
    Ok(out)
}
fn function(v: &Value) -> Result<Value> {
    if v["type"] != "function" {
        return Err(unsupported("tool.type must be function"));
    }
    let mut f = v["function"].clone();
    field(&f, "name")?;
    f["type"] = json!("function");
    Ok(f)
}
fn turn(m: &Value, input: &mut Vec<Value>, instructions: &mut Vec<String>) -> Result<()> {
    util::check_keys(
        m,
        &["role", "content", "tool_calls", "tool_call_id"],
        "message",
        "Codex",
    )?;
    let role = field(m, "role")?;
    let content = &m["content"];
    match role {
        "system"|"developer"=>instructions.push(text(content)?),
        "tool"=>input.push(json!({"type":"function_call_output","call_id":field(m,"tool_call_id")?,"output":text(content)?})),
        "user"|"assistant"=>{
            let kind=if role=="user"{"input_text"}else{"output_text"};
            let mut parts=Vec::new();
            if let Some(s)=content.as_str(){parts.push(json!({"type":kind,"text":s}));}
            else if let Some(items)=content.as_array(){for p in items{
                parts.push(match field(p,"type")?{
                    "text"=>json!({"type":kind,"text":field(p,"text")?}),
                    "image_url" if role=="user"=>json!({"type":"input_image","image_url":field(&p["image_url"],"url")?,"detail":p["image_url"]["detail"].as_str().unwrap_or("auto")}),
                    _=>return Err(unsupported("message.content.type")),
                });
            }}else if !content.is_null(){return Err(invalid("message.content"))}
            if !parts.is_empty(){input.push(json!({"role":role,"content":parts}));}
            else if role!="assistant" || !m["tool_calls"].as_array().is_some_and(|a|!a.is_empty()){return Err(invalid("message.content"))}
            if let Some(calls)=m.get("tool_calls"){
                if role!="assistant"{return Err(invalid("tool_calls role"))}
                for call in calls.as_array().ok_or_else(||invalid("tool_calls"))?{
                    let f=function(call)?;let args=field(&f,"arguments")?;
                    if !serde_json::from_str::<Value>(args).is_ok_and(|v|v.is_object()){return Err(invalid("tool_calls.function.arguments"))}
                    input.push(json!({"type":"function_call","call_id":field(call,"id")?,"name":f["name"],"arguments":args}));
                }
            }
        }
        _=>return Err(unsupported("message.role")),
    }
    Ok(())
}
/// Translate a subscription Chat request. Token budgets are not Codex controls.
/// # Errors
/// Malformed input or unsupported generation options.
pub fn chat_to_codex(req: &[u8]) -> Result<Vec<u8>> {
    let r = util::object(req)?;
    util::check_map(
        &r,
        &[
            "model",
            "messages",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "n",
            "stream",
            "stream_options",
            "max_tokens",
            "max_completion_tokens",
            "user",
        ],
        "request",
        "Codex",
    )?;
    if r.get("n").is_some_and(|n| n != 1) {
        return Err(unsupported("n must be 1"));
    }
    let model = r
        .get("model")
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("chatgpt/"))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("model requires chatgpt/<model>"))?;
    let mut input = Vec::new();
    let mut instructions = Vec::new();
    for m in r
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("messages"))?
    {
        turn(m, &mut input, &mut instructions)?;
    }
    if input.is_empty() {
        return Err(invalid("messages must include input"));
    }
    let mut out = json!({"model":model,"stream":true,"store":false,"instructions":instructions.join("\n\n"),"input":input});
    if let Some(tools) = r.get("tools") {
        out["tools"] = Value::Array(
            tools
                .as_array()
                .ok_or_else(|| invalid("tools"))?
                .iter()
                .map(function)
                .collect::<Result<_>>()?,
        );
    }
    if let Some(choice) = r.get("tool_choice") {
        out["tool_choice"] = match choice.as_str() {
            Some("none" | "auto" | "required") => choice.clone(),
            None => function(choice)?,
            _ => return Err(unsupported("tool_choice")),
        };
    }
    if let Some(parallel) = r.get("parallel_tool_calls") {
        out["parallel_tool_calls"] = Value::Bool(
            parallel
                .as_bool()
                .ok_or_else(|| invalid("parallel_tool_calls"))?,
        );
    }
    Ok(serde_json::to_vec(&out)?)
}
const CAP: usize = 8 * 1024 * 1024;
fn bad() -> TranslateError {
    upstream("invalid or incomplete Codex stream")
}
#[derive(Default)]
struct Transcript {
    text: String,
    calls: Vec<Value>,
    usage: Value,
    reason: String,
    size: usize,
}
impl Transcript {
    fn reserve(&mut self, n: usize) -> Result<()> {
        self.size += n;
        if self.size > CAP {
            return Err(upstream("Codex response exceeds 8 MiB"));
        }
        Ok(())
    }
}
/// A single Responses decoder, emitting Chat SSE or accumulating a JSON response.
pub struct CodexToChatStream {
    events: SseEvents,
    model: String,
    created: u64,
    id: Option<String>,
    done: bool,
    calls: HashMap<u64, (usize, bool)>,
    texts: HashSet<(u64, u64)>,
    aggregate: Option<Transcript>,
}
impl CodexToChatStream {
    /// Stream Chat chunks with the caller's model alias.
    #[must_use]
    pub fn new(model: &str, created: u64) -> Self {
        Self {
            events: SseEvents::new(),
            model: model.into(),
            created,
            id: None,
            done: false,
            calls: HashMap::new(),
            texts: HashSet::new(),
            aggregate: None,
        }
    }
    /// Collect a single capped Chat completion instead of emitting chunks.
    #[must_use]
    pub fn collecting(model: &str, created: u64) -> Self {
        Self {
            aggregate: Some(Transcript::default()),
            ..Self::new(model, created)
        }
    }
    /// Consume arbitrarily fragmented SSE.
    /// # Errors
    /// Invalid, failed or oversized response.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>> {
        let mut events = std::mem::take(&mut self.events);
        let mut out = Vec::new();
        let mut result = Ok(());
        events.push(chunk, |_, data| {
            if result.is_ok() {
                result = self.event(data, &mut out);
            }
        });
        self.events = events;
        result?;
        if self.events.overflowed() {
            return Err(bad());
        }
        Ok(out)
    }
    /// Validate terminal status at EOF.
    /// # Errors
    /// No successful terminal event.
    pub fn finish(&mut self) -> Result<()> {
        if self.done { Ok(()) } else { Err(bad()) }
    }
    /// Consume a complete collecting decoder.
    /// # Errors
    /// Wrong mode, premature EOF or oversized completion.
    pub fn into_json(mut self) -> Result<Vec<u8>> {
        self.finish()?;
        let t = self.aggregate.take().ok_or_else(bad)?;
        let mut msg = json!({"role":"assistant","content":t.text});
        if !t.calls.is_empty() {
            msg["tool_calls"] = Value::Array(t.calls);
        }
        let bytes = serde_json::to_vec(
            &json!({"id":self.id,"object":"chat.completion","created":self.created,"model":self.model,"choices":[{"index":0,"message":msg,"finish_reason":t.reason}],"usage":t.usage}),
        )?;
        if bytes.len() > CAP {
            return Err(bad());
        }
        Ok(bytes)
    }
    fn emit(
        &self,
        out: &mut Vec<u8>,
        delta: Value,
        reason: Option<&str>,
        usage: Option<Value>,
    ) -> Result<()> {
        if self.aggregate.is_some() {
            return Ok(());
        }
        let mut chunk = json!({"id":self.id,"object":"chat.completion.chunk","model":self.model,"created":self.created});
        if let Some(u) = usage {
            chunk["choices"] = json!([]);
            chunk["usage"] = u;
        } else {
            chunk["choices"] = json!([{"index":0,"delta":delta,"finish_reason":reason}]);
        }
        out.extend_from_slice(b"data: ");
        serde_json::to_writer(&mut *out, &chunk)?;
        out.extend_from_slice(b"\n\n");
        Ok(())
    }
    fn text(
        &mut self,
        index: u64,
        part: u64,
        s: &str,
        fallback: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if !self.texts.insert((index, part)) && fallback {
            return Ok(());
        }
        if let Some(t) = &mut self.aggregate {
            t.reserve(s.len())?;
            t.text.push_str(s);
            return Ok(());
        }
        self.emit(out, json!({"content":s}), None, None)
    }
    fn args(&mut self, index: u64, s: &str, fallback: bool, out: &mut Vec<u8>) -> Result<()> {
        let (i, seen) = self.calls.get_mut(&index).ok_or_else(bad)?;
        if *seen && fallback {
            return Ok(());
        }
        *seen = true;
        let i = *i;
        if let Some(t) = &mut self.aggregate {
            t.reserve(s.len())?;
            let args = &mut t.calls[i]["function"]["arguments"];
            if let Value::String(a) = args {
                a.push_str(s);
            }
            return Ok(());
        }
        self.emit(
            out,
            json!({"tool_calls":[{"index":i,"function":{"arguments":s}}]}),
            None,
            None,
        )
    }
    fn item(&mut self, index: u64, item: &Value, done: bool, out: &mut Vec<u8>) -> Result<()> {
        match item["type"].as_str().ok_or_else(bad)? {
            "reasoning" => {}
            "message" => {
                if done {
                    for (n, p) in item["content"]
                        .as_array()
                        .ok_or_else(bad)?
                        .iter()
                        .enumerate()
                    {
                        if p["type"] != "output_text" {
                            return Err(bad());
                        }
                        self.text(
                            index,
                            n as u64,
                            p["text"].as_str().ok_or_else(bad)?,
                            true,
                            out,
                        )?;
                    }
                }
            }
            "function_call" => {
                if !self.calls.contains_key(&index) {
                    let i = self.calls.len();
                    let id = item["call_id"].as_str().ok_or_else(bad)?;
                    let name = item["name"].as_str().ok_or_else(bad)?;
                    self.calls.insert(index, (i, false));
                    let mut call =
                        json!({"id":id,"type":"function","function":{"name":name,"arguments":""}});
                    if let Some(t) = &mut self.aggregate {
                        t.reserve(id.len() + name.len() + 64)?;
                        t.calls.push(call);
                    } else {
                        call["index"] = json!(i);
                        self.emit(out, json!({"tool_calls":[call]}), None, None)?;
                    }
                }
                if done {
                    self.args(
                        index,
                        item["arguments"].as_str().ok_or_else(bad)?,
                        true,
                        out,
                    )?;
                }
            }
            _ => return Err(bad()),
        }
        Ok(())
    }
    fn event(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if self.done && data == b"[DONE]" {
            return Ok(());
        }
        let e: Value = serde_json::from_slice(data).map_err(|_| bad())?;
        let kind = e["type"].as_str().ok_or_else(bad)?;
        let r = &e["response"];
        if self.done || (self.id.is_none() && kind != "response.created") {
            return Err(bad());
        }
        let index = || e["output_index"].as_u64().ok_or_else(bad);
        match kind {
            "response.created" if self.id.is_none() => {
                self.id = Some(r["id"].as_str().ok_or_else(bad)?.into());
                self.emit(out, json!({"role":"assistant"}), None, None)?;
            }
            "response.output_text.delta" | "response.output_text.done" => {
                let done = kind.ends_with(".done");
                self.text(
                    index()?,
                    e["content_index"].as_u64().unwrap_or(0),
                    e[if done { "text" } else { "delta" }]
                        .as_str()
                        .ok_or_else(bad)?,
                    done,
                    out,
                )?;
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.item(index()?, &e["item"], kind.ends_with(".done"), out)?
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let done = kind.ends_with(".done");
                self.args(
                    index()?,
                    e[if done { "arguments" } else { "delta" }]
                        .as_str()
                        .ok_or_else(bad)?,
                    done,
                    out,
                )?;
            }
            "response.completed" | "response.incomplete" => {
                if let Some(items) = r["output"].as_array() {
                    for (i, item) in items.iter().enumerate() {
                        self.item(i as u64, item, true, out)?;
                    }
                }
                let reason = if kind == "response.incomplete" {
                    if r["incomplete_details"]["reason"] != "max_output_tokens" {
                        return Err(bad());
                    }
                    "length"
                } else if self.calls.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                };
                let u = &r["usage"];
                let input = u["input_tokens"].as_u64().ok_or_else(bad)?;
                let output = u["output_tokens"].as_u64().ok_or_else(bad)?;
                let usage = json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":u["total_tokens"].as_u64().unwrap_or(input.saturating_add(output)),"prompt_tokens_details":{"cached_tokens":u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0)}});
                if let Some(t) = &mut self.aggregate {
                    t.usage = usage;
                    t.reason = reason.into();
                } else {
                    self.emit(out, json!({}), Some(reason), None)?;
                    self.emit(out, Value::Null, None, Some(usage))?;
                    out.extend_from_slice(b"data: [DONE]\n\n");
                }
                self.done = true;
            }
            "response.in_progress"
            | "response.queued"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.annotation.added"
            | "rate_limits.updated" => {}
            k if k.starts_with("response.reasoning") => {}
            _ => return Err(bad()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::{CodexToChatStream, chat_to_codex};
    use serde_json::{Value, json};
    #[test]
    fn request() {
        let mut r = json!({"model":"chatgpt/gpt-5","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.org"}}]},{"role":"assistant","tool_calls":[{"type":"function","id":"a","function":{"name":"f","arguments":"{}"}}]},{"role":"tool","tool_call_id":"a","content":"ok"}]});
        let v: Value =
            serde_json::from_slice(&chat_to_codex(r.to_string().as_bytes()).expect("convert"))
                .expect("json");
        assert_eq!(v["input"][2]["output"], "ok");
        assert_eq!(v["model"], "gpt-5");
        r["temperature"] = json!(1);
        assert!(chat_to_codex(r.to_string().as_bytes()).is_err());
    }
    #[test]
    fn interleaved_arguments_are_not_repeated_at_completion() {
        let mut decoder = CodexToChatStream::collecting("chatgpt/gpt-5", 1);
        for event in [
            json!({"type":"response.created","response":{"id":"r"}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"a","name":"first"}}),
            json!({"type":"response.output_item.added","output_index":3,"item":{"type":"function_call","call_id":"b","name":"second"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{"}),
            json!({"type":"response.function_call_arguments.delta","output_index":3,"delta":"{\"n\":1}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"}"}),
            json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":"{}"}),
            json!({"type":"response.completed","response":{"usage":{"input_tokens":8,"output_tokens":4,"input_tokens_details":{"cached_tokens":3}}}}),
        ] {
            decoder
                .push(format!("data: {event}\n\n").as_bytes())
                .expect("event");
        }
        let completion: Value =
            serde_json::from_slice(&decoder.into_json().expect("completion")).expect("JSON");
        let calls = &completion["choices"][0]["message"]["tool_calls"];
        assert_eq!(calls[0]["function"]["arguments"], "{}");
        assert_eq!(calls[1]["function"]["arguments"], "{\"n\":1}");
        assert_eq!(
            completion["usage"]["prompt_tokens_details"]["cached_tokens"],
            3
        );
    }

    #[test]
    fn failed_and_oversized_events_never_complete() {
        for event in [
            "invalid",
            r#"{"type":"response.failed"}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"other"}}}"#,
        ] {
            let mut decoder = CodexToChatStream::new("chatgpt/g", 1);
            decoder
                .push(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n")
                .expect("created");
            assert!(
                decoder
                    .push(format!("data: {event}\n\n").as_bytes())
                    .is_err()
            );
            assert!(decoder.finish().is_err());
        }
        let mut decoder = CodexToChatStream::collecting("chatgpt/g", 1);
        decoder.push(b"data: ").expect("prefix");
        assert!(decoder.push(&vec![b'x'; super::CAP + 1]).is_err());
    }

    #[test]
    fn fragmented() {
        let mut a = CodexToChatStream::collecting("chatgpt/g", 1);
        let mut b = CodexToChatStream::new("chatgpt/g", 1);
        let mut out = vec![];
        for e in [
            json!({"type":"response.created","response":{"id":"r"}}),
            json!({"type":"response.output_text.delta","output_index":0,"delta":"é"}),
            json!({"type":"response.completed","response":{"usage":{"input_tokens":4,"output_tokens":1}}}),
        ] {
            for byte in format!("data: {e}\n\n").bytes() {
                a.push(&[byte]).expect("json");
                out.extend(b.push(&[byte]).expect("sse"));
            }
        }
        b.finish().expect("done");
        assert!(out.ends_with(b"[DONE]\n\n"));
        let v: Value = serde_json::from_slice(&a.into_json().expect("done")).expect("json");
        assert_eq!(v["choices"][0]["message"]["content"], "é");
        assert!(CodexToChatStream::new("m", 0).finish().is_err());
    }
}
