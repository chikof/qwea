use std::hash::{DefaultHasher, Hash, Hasher};

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

/// Why a request body is not routable.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// Body is not a JSON object of the expected shape.
    #[error("invalid JSON body: {0}")]
    Json(#[from] serde_json::Error),
    /// `model` is empty. An absent `model` is a [`ProbeError::Json`] error.
    #[error("missing model")]
    MissingModel,
    /// `messages` is absent or empty.
    #[error("messages must not be empty")]
    NoMessages,
}

/// The few request fields the router reads. Unknown top-level fields are ignored; the body
/// itself is forwarded as received.
#[derive(Deserialize, Debug)]
pub struct RequestProbe<'a> {
    /// Requested model id.
    pub model: String,
    /// Whether the client asked for an SSE stream.
    #[serde(default)]
    pub stream: bool,
    #[serde(borrow)]
    system: Option<&'a RawValue>,
    #[serde(borrow)]
    tools: Option<&'a RawValue>,
    #[serde(borrow, default)]
    messages: Vec<&'a RawValue>,
}

impl<'a> RequestProbe<'a> {
    /// Parse and validate a request body.
    ///
    /// # Errors
    /// [`ProbeError`] when the body is not JSON, or `model` / `messages` is missing or empty.
    pub fn parse(body: &'a [u8]) -> Result<Self, ProbeError> {
        let p: RequestProbe<'a> = serde_json::from_slice(body)?;
        if p.model.is_empty() {
            return Err(ProbeError::MissingModel);
        }
        if p.messages.is_empty() {
            return Err(ProbeError::NoMessages);
        }
        Ok(p)
    }

    /// Conversation identity: stable across turns of one conversation, different between
    /// conversations. Hash of model, tools, system and the first message without its
    /// `cache_control` markers, which clients move to the latest message each turn. In-process
    /// only, so a non-cryptographic hash is fine.
    #[must_use]
    pub fn session_key(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.model.hash(&mut h);
        self.tools.map(RawValue::get).hash(&mut h);
        self.system.map(RawValue::get).hash(&mut h);
        self.messages.first().map(|m| first_message(m)).hash(&mut h);
        h.finish()
    }
}

/// The first message with `cache_control` removed from its content blocks; raw text when it is
/// not JSON this crate can normalize. Only this one message is parsed into a [`Value`].
fn first_message(m: &RawValue) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(m.get()) else {
        return m.get().to_owned();
    };
    if let Some(Value::Array(blocks)) = v.get_mut("content") {
        for b in blocks.iter_mut().filter_map(Value::as_object_mut) {
            b.remove("cache_control");
        }
    }
    v.to_string()
}

#[cfg(test)]
mod test {
    use super::{ProbeError, RequestProbe};

    #[test]
    fn rejects_missing_model_and_empty_messages() {
        assert!(matches!(
            RequestProbe::parse(br#"{"messages":[{"role":"user","content":"x"}]}"#),
            Err(ProbeError::Json(_))
        ));
        assert!(matches!(
            RequestProbe::parse(br#"{"model":"","messages":[{}]}"#),
            Err(ProbeError::MissingModel)
        ));
        assert!(matches!(
            RequestProbe::parse(br#"{"model":"m","messages":[]}"#),
            Err(ProbeError::NoMessages)
        ));
        assert!(matches!(
            RequestProbe::parse(br#"{"model":"m"}"#),
            Err(ProbeError::NoMessages)
        ));
        assert!(matches!(
            RequestProbe::parse(b"nope"),
            Err(ProbeError::Json(_))
        ));
    }

    #[test]
    fn extra_fields_ignored_stream_defaults_false() {
        let p = RequestProbe::parse(br#"{"model":"m","max_tokens":5,"messages":[{"a":1}],"x":{}}"#)
            .expect("parsed");
        assert!(!p.stream);
        let p = RequestProbe::parse(br#"{"model":"m","stream":true,"messages":[{"a":1}]}"#)
            .expect("parsed");
        assert!(p.stream);
    }

    #[test]
    fn session_key_tracks_conversation_not_turn() {
        let key = |b: &str| {
            RequestProbe::parse(b.as_bytes())
                .expect("parsed")
                .session_key()
        };
        let turn1 = r#"{"model":"m","system":"s","messages":[{"r":"u","c":"hi"}]}"#;
        let turn2 = r#"{"model":"m","system":"s","messages":[{"r":"u","c":"hi"},{"r":"a","c":"yo"},{"r":"u","c":"more"}]}"#;
        let other_system = r#"{"model":"m","system":"t","messages":[{"r":"u","c":"hi"}]}"#;
        let other_first = r#"{"model":"m","system":"s","messages":[{"r":"u","c":"different"}]}"#;
        assert_eq!(key(turn1), key(turn2));
        assert_ne!(key(turn1), key(other_system));
        assert_ne!(key(turn1), key(other_first));
    }

    #[test]
    fn session_key_ignores_moved_cache_control() {
        let key = |b: &str| {
            RequestProbe::parse(b.as_bytes())
                .expect("parsed")
                .session_key()
        };
        let cc = r#"{"type":"ephemeral"}"#;
        let turn1 = format!(
            r#"{{"model":"m","messages":[{{"role":"user","content":[{{"type":"text","text":"hi","cache_control":{cc}}}]}}]}}"#
        );
        let turn2 = format!(
            r#"{{"model":"m","messages":[{{"role":"user","content":[{{"type":"text","text":"hi"}}]}},{{"role":"assistant","content":[{{"type":"text","text":"yo","cache_control":{cc}}}]}}]}}"#
        );
        let other = r#"{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"bye"}]}]}"#;
        let string_form = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        assert_eq!(key(&turn1), key(&turn2));
        assert_ne!(key(&turn1), key(other));
        assert_ne!(key(string_form), key(other));
    }
}
