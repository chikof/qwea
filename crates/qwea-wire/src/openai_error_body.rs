use serde::Deserialize;

/// OpenAI error envelope `{"error":{"message","type","param","code"}}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAiErrorBody {
    /// `error.type`, e.g. `insufficient_quota`.
    pub error_type: String,
    /// `error.message`.
    pub message: String,
    /// `error.code`, e.g. `insufficient_quota` or `rate_limit_exceeded`.
    pub code: Option<String>,
}

#[derive(Deserialize)]
struct Envelope {
    error: Inner,
}

/// Fields are loose so that a `null` field or a numeric `code` does not hide the envelope.
#[derive(Deserialize)]
struct Inner {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<serde_json::Value>,
}

impl OpenAiErrorBody {
    /// Parse an error body; `None` when it is not an OpenAI error envelope.
    #[must_use]
    pub fn parse(body: &[u8]) -> Option<OpenAiErrorBody> {
        let e: Envelope = serde_json::from_slice(body).ok()?;
        Some(OpenAiErrorBody {
            error_type: e.error.kind.unwrap_or_default(),
            message: e.error.message.unwrap_or_default(),
            code: e
                .error
                .code
                .as_ref()
                .and_then(|c| c.as_str())
                .map(str::to_owned),
        })
    }
}

#[cfg(test)]
mod test {
    use super::OpenAiErrorBody;

    #[test]
    fn quota_error_and_garbage() {
        let b = OpenAiErrorBody::parse(
            br#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#,
        )
        .expect("parsed");
        assert_eq!(b.error_type, "insufficient_quota");
        assert_eq!(b.code.as_deref(), Some("insufficient_quota"));
        assert!(b.message.starts_with("You exceeded"));
        assert!(OpenAiErrorBody::parse(b"<html>").is_none());
        // An Anthropic envelope has no top-level error object with these fields, but parses loose.
        let n =
            OpenAiErrorBody::parse(br#"{"error":{"code":429,"message":null}}"#).expect("parsed");
        assert_eq!((n.code, n.message.as_str()), (None, ""));
    }
}
