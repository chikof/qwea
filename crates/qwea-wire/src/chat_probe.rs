use std::borrow::Cow;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};

use serde::de::{Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize as _};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::ProbeError;

/// The few fields of a Chat Completions request the router reads. Unknown top-level fields are
/// ignored; the body itself is forwarded as received (see [`force_include_usage`]).
#[derive(Deserialize, Debug)]
pub struct ChatProbe<'a> {
    /// Requested model id.
    pub model: String,
    stream: Option<bool>,
    #[serde(borrow)]
    stream_options: Option<&'a RawValue>,
    #[serde(borrow)]
    tools: Option<&'a RawValue>,
    #[serde(borrow, default)]
    messages: Vec<&'a RawValue>,
}

/// Role of one message, only to find the first `user` turn.
#[derive(Deserialize)]
struct Role<'a> {
    #[serde(borrow)]
    role: Option<Cow<'a, str>>,
}

impl<'a> ChatProbe<'a> {
    /// Parse and validate a request body.
    ///
    /// # Errors
    /// [`ProbeError`] when the body is not JSON, or `model` / `messages` is missing or empty.
    pub fn parse(body: &'a [u8]) -> Result<Self, ProbeError> {
        let p: ChatProbe<'a> = serde_json::from_slice(body)?;
        if p.model.is_empty() {
            return Err(ProbeError::MissingModel);
        }
        if p.messages.is_empty() {
            return Err(ProbeError::NoMessages);
        }
        Ok(p)
    }

    /// Whether the client asked for an SSE stream (`stream: true`).
    #[must_use]
    pub fn stream(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    /// Whether the client itself asked for the usage chunk
    /// (`stream_options.include_usage: true`).
    #[must_use]
    pub fn wants_usage(&self) -> bool {
        self.stream_options
            .and_then(|r| serde_json::from_str::<Value>(r.get()).ok())
            .and_then(|v| v["include_usage"].as_bool())
            .unwrap_or(false)
    }

    /// Conversation identity: stable across turns of one conversation, different between
    /// conversations. Hash of model, tools and every message up to and including the first
    /// `user` one (a Chat request carries its system prompt as a message, so the first message
    /// alone would make all conversations with one prompt look alike). In-process only, so a
    /// non-cryptographic hash is fine.
    #[must_use]
    pub fn session_key(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.model.hash(&mut h);
        self.tools.map(RawValue::get).hash(&mut h);
        for m in &self.messages {
            m.get().hash(&mut h);
            let user = serde_json::from_str::<Role<'_>>(m.get())
                .is_ok_and(|r| r.role.as_deref() == Some("user"));
            if user {
                break;
            }
        }
        h.finish()
    }
}

/// Top-level members of a JSON object in order, values kept as raw text.
struct Members(Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Members;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Members, A::Error> {
                let mut v = Vec::new();
                while let Some(kv) = m.next_entry::<String, Box<RawValue>>()? {
                    v.push(kv);
                }
                Ok(Members(v))
            }
        }
        d.deserialize_map(V)
    }
}

const INCLUDE_USAGE: &str = r#"{"include_usage":true}"#;

/// Rewrite a Chat Completions request body so that `stream_options.include_usage` is `true`:
/// the member is added when absent, set to `{"include_usage":true}` when `null`, and gets
/// `include_usage` set when it is an object (its other keys stay). Every member keeps its order
/// and its value text byte for byte, except the `stream_options` object, which is re-serialized
/// (its keys may be reordered); whitespace between members is dropped.
///
/// `None` when the body is not a JSON object, or `stream_options` holds something else (upstream
/// then rejects the request itself, and the caller should send it unchanged).
#[must_use]
pub fn force_include_usage(body: &[u8]) -> Option<Vec<u8>> {
    let Members(mut members) = serde_json::from_slice(body).ok()?;
    let mut found = false;
    for (key, value) in &mut members {
        if key != "stream_options" {
            continue;
        }
        found = true;
        let patched = match serde_json::from_str::<Value>(value.get()).ok()? {
            Value::Object(mut o) => {
                o.insert("include_usage".to_owned(), Value::Bool(true));
                Value::Object(o).to_string()
            }
            Value::Null => INCLUDE_USAGE.to_owned(),
            _ => return None,
        };
        *value = RawValue::from_string(patched).ok()?;
    }
    if !found {
        members.push((
            "stream_options".to_owned(),
            RawValue::from_string(INCLUDE_USAGE.to_owned()).ok()?,
        ));
    }
    let mut out = Vec::with_capacity(body.len() + INCLUDE_USAGE.len() + 20);
    out.push(b'{');
    for (i, (key, value)) in members.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        key.serialize(&mut serde_json::Serializer::new(&mut out))
            .ok()?;
        out.push(b':');
        out.extend_from_slice(value.get().as_bytes());
    }
    out.push(b'}');
    Some(out)
}

#[cfg(test)]
mod test {
    use serde_json::Value;

    use super::{ChatProbe, force_include_usage};
    use crate::ProbeError;

    fn key(b: &str) -> u64 {
        ChatProbe::parse(b.as_bytes())
            .expect("parsed")
            .session_key()
    }

    #[test]
    fn probe_reads_model_stream_and_usage_flag() {
        let p =
            ChatProbe::parse(br#"{"model":"gpt-4o","messages":[{"role":"user","content":"x"}]}"#)
                .expect("parsed");
        assert_eq!(
            (p.model.as_str(), p.stream(), p.wants_usage()),
            ("gpt-4o", false, false)
        );
        let p = ChatProbe::parse(
            br#"{"model":"m","stream":true,"stream_options":{"include_usage":true},"messages":[{}]}"#,
        )
        .expect("parsed");
        assert_eq!((p.stream(), p.wants_usage()), (true, true));
        let p = ChatProbe::parse(
            br#"{"model":"m","stream":null,"stream_options":null,"tools":null,"messages":[{}]}"#,
        )
        .expect("parsed");
        assert_eq!((p.stream(), p.wants_usage()), (false, false));
        let p = ChatProbe::parse(
            br#"{"model":"m","stream_options":{"include_usage":false},"messages":[{}]}"#,
        )
        .expect("parsed");
        assert!(!p.wants_usage());
    }

    #[test]
    fn probe_rejects_unroutable_bodies() {
        assert!(matches!(
            ChatProbe::parse(b"nope"),
            Err(ProbeError::Json(_))
        ));
        assert!(matches!(
            ChatProbe::parse(br#"{"messages":[{}]}"#),
            Err(ProbeError::Json(_))
        ));
        assert!(matches!(
            ChatProbe::parse(br#"{"model":"","messages":[{}]}"#),
            Err(ProbeError::MissingModel)
        ));
        assert!(matches!(
            ChatProbe::parse(br#"{"model":"m","messages":[]}"#),
            Err(ProbeError::NoMessages)
        ));
    }

    #[test]
    fn session_key_tracks_conversation_not_turn() {
        let sys = r#"{"role":"system","content":"s"}"#;
        let turn1 =
            format!(r#"{{"model":"m","messages":[{sys},{{"role":"user","content":"hi"}}]}}"#);
        let turn2 = format!(
            r#"{{"model":"m","messages":[{sys},{{"role":"user","content":"hi"}},{{"role":"assistant","content":"yo"}},{{"role":"user","content":"more"}}]}}"#
        );
        let other_user =
            format!(r#"{{"model":"m","messages":[{sys},{{"role":"user","content":"bye"}}]}}"#);
        let other_system = r#"{"model":"m","messages":[{"role":"system","content":"t"},{"role":"user","content":"hi"}]}"#;
        assert_eq!(key(&turn1), key(&turn2));
        assert_ne!(
            key(&turn1),
            key(&other_user),
            "same system prompt, other conversation"
        );
        assert_ne!(key(&turn1), key(other_system));
    }

    #[test]
    fn injection_adds_sets_and_keeps_everything_else() {
        let body = br#" { "model" : "gpt-4o", "n": 1.0e0, "messages": [ {"role":"user","content":"h\u00e9"} ], "stream": true } "#;
        let out = force_include_usage(body).expect("object");
        let text = String::from_utf8(out.clone()).expect("utf8");
        assert_eq!(
            text,
            r#"{"model":"gpt-4o","n":1.0e0,"messages":[ {"role":"user","content":"h\u00e9"} ],"stream":true,"stream_options":{"include_usage":true}}"#
        );
        let p = ChatProbe::parse(&out).expect("still routable");
        assert!(p.wants_usage());

        let out = force_include_usage(
            br#"{"stream_options":{"include_usage":false,"x":1},"model":"m","messages":[{}]}"#,
        )
        .expect("object");
        let v: Value = serde_json::from_slice(&out).expect("json");
        assert_eq!(
            v["stream_options"],
            serde_json::json!({"include_usage":true,"x":1})
        );
        assert!(out.starts_with(br#"{"stream_options""#), "order kept");

        let out = force_include_usage(br#"{"model":"m","stream_options":null}"#).expect("object");
        assert_eq!(
            out,
            br#"{"model":"m","stream_options":{"include_usage":true}}"#
        );
        assert_eq!(
            force_include_usage(b"{}").expect("object"),
            br#"{"stream_options":{"include_usage":true}}"#
        );
    }

    #[test]
    fn injection_refuses_what_it_cannot_patch() {
        assert!(force_include_usage(br#"{"stream_options":3}"#).is_none());
        assert!(force_include_usage(b"[1]").is_none());
        assert!(force_include_usage(b"nope").is_none());
    }
}
