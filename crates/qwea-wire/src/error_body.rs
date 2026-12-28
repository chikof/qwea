use serde::Deserialize;
use serde_json::Value;

/// Anthropic error envelope `{"type":"error","error":{"type","message","details":{"error_code"}}}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorBody {
    /// `error.type`, e.g. `rate_limit_error`.
    pub error_type: String,
    /// `error.message`.
    pub message: String,
    /// `error.details.error_code`, e.g. `enforced_spend_limit_reached`.
    pub error_code: Option<String>,
}

#[derive(Deserialize)]
struct Envelope {
    error: Inner,
}

/// Fields are loose so that a `null` field or odd `details` does not hide the envelope.
#[derive(Deserialize)]
struct Inner {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    details: Option<Value>,
}

impl ErrorBody {
    /// Parse an error body; `None` when it is not an Anthropic error envelope.
    #[must_use]
    pub fn parse(body: &[u8]) -> Option<ErrorBody> {
        let e: Envelope = serde_json::from_slice(body).ok()?;
        Some(ErrorBody {
            error_type: e.error.kind.unwrap_or_default(),
            message: e.error.message.unwrap_or_default(),
            error_code: e
                .error
                .details
                .as_ref()
                .and_then(|d| d.get("error_code")?.as_str())
                .map(str::to_owned),
        })
    }
}

#[cfg(test)]
mod test {
    use super::ErrorBody;

    #[test]
    fn with_details() {
        let b = ErrorBody::parse(
            br#"{"type":"error","error":{"type":"rate_limit_error","message":"m","details":{"error_code":"enforced_spend_limit_reached"}}}"#,
        )
        .expect("parsed");
        assert_eq!(b.error_type, "rate_limit_error");
        assert_eq!(
            b.error_code.as_deref(),
            Some("enforced_spend_limit_reached")
        );
    }

    #[test]
    fn without_details_and_garbage() {
        let b =
            ErrorBody::parse(br#"{"type":"error","error":{"type":"api_error","message":"boom"}}"#)
                .expect("parsed");
        assert_eq!((b.message.as_str(), b.error_code), ("boom", None));
        assert!(ErrorBody::parse(b"<html>").is_none());
    }

    #[test]
    fn null_message_keeps_type_and_code() {
        let b = ErrorBody::parse(
            br#"{"error":{"type":"rate_limit_error","message":null,"details":{"error_code":"enforced_spend_limit_reached"}}}"#,
        )
        .expect("parsed");
        assert_eq!(
            (b.error_type.as_str(), b.message.as_str()),
            ("rate_limit_error", "")
        );
        assert_eq!(
            b.error_code.as_deref(),
            Some("enforced_spend_limit_reached")
        );
        let b = ErrorBody::parse(br#"{"error":{"type":null,"details":"x"}}"#).expect("parsed");
        assert_eq!((b.error_type.as_str(), b.error_code), ("", None));
    }
}
