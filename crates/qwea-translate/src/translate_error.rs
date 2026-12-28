/// Why a translation failed.
///
/// Request translators ([`messages_to_chat`](crate::messages_to_chat),
/// [`chat_to_messages`](crate::chat_to_messages)) return only [`Json`](Self::Json),
/// [`Invalid`](Self::Invalid) and [`Unsupported`](Self::Unsupported): the client sent something
/// wrong or unsupported, answer HTTP 400. Response translators
/// ([`chat_to_message`](crate::chat_to_message), [`message_to_chat`](crate::message_to_chat))
/// return only [`Upstream`](Self::Upstream): the provider sent something unreadable, which is
/// not the client's fault, answer HTTP 502. Streams never return errors; they emit an in-band
/// error event.
#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    /// The request is not JSON.
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The request is JSON but not a valid request of its API.
    #[error("{0}")]
    Invalid(String),
    /// The request uses a feature the other API cannot express; translating would drop content
    /// or change meaning, so it is refused. The message names the field.
    #[error("{0}")]
    Unsupported(String),
    /// The provider's response could not be read or expressed in the client's API.
    #[error("upstream response: {0}")]
    Upstream(String),
}

pub(crate) fn invalid(msg: impl Into<String>) -> TranslateError {
    TranslateError::Invalid(msg.into())
}

pub(crate) fn unsupported(msg: impl Into<String>) -> TranslateError {
    TranslateError::Unsupported(msg.into())
}

pub(crate) fn upstream(msg: impl Into<String>) -> TranslateError {
    TranslateError::Upstream(msg.into())
}
