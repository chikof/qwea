use qwea_translate::{
    ChatToMessagesStream, MessagesToChatStream, TranslateError, chat_error_to_messages,
    chat_to_message, message_to_chat, messages_error_to_chat,
};
use qwea_wire::{MessageUsage, parse_chat_usage, parse_message_usage};

/// A request whose client API differs from its provider's: the body is translated on the way in
/// and the response on the way out. The ledger reads usage from the provider's untranslated
/// bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Cross {
    /// `/v1/messages` client served by an OpenAI account.
    ToMessages,
    /// `/v1/chat/completions` client served by an Anthropic account. `wants_usage` is whether
    /// the client asked for the final usage chunk, `created` the Unix seconds put in the answer.
    ToChat { wants_usage: bool, created: u64 },
}

impl Cross {
    /// Translator for a fresh SSE stream.
    pub(crate) fn stream(self) -> StreamTranslator {
        match self {
            Self::ToMessages => StreamTranslator::ToMessages(Box::default()),
            Self::ToChat {
                wants_usage,
                created,
            } => {
                StreamTranslator::ToChat(Box::new(MessagesToChatStream::new(wants_usage, created)))
            }
        }
    }

    /// Whole 2xx body, translated into the client's format.
    pub(crate) fn body(self, upstream: &[u8]) -> Result<Vec<u8>, TranslateError> {
        match self {
            Self::ToMessages => chat_to_message(upstream),
            Self::ToChat { created, .. } => message_to_chat(upstream, created),
        }
    }

    /// Non-2xx provider body, translated into the client's error envelope. Infallible.
    pub(crate) fn error(self, status: u16, upstream: &[u8]) -> Vec<u8> {
        match self {
            Self::ToMessages => chat_error_to_messages(status, upstream),
            Self::ToChat { .. } => messages_error_to_chat(status, upstream),
        }
    }

    /// Usage in a whole provider body (the provider's format, not the client's).
    pub(crate) fn upstream_usage(self, upstream: &[u8]) -> Option<MessageUsage> {
        match self {
            Self::ToMessages => parse_chat_usage(upstream),
            Self::ToChat { .. } => parse_message_usage(upstream),
        }
    }

    /// Provider path the translated request goes to.
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::ToMessages => "/v1/chat/completions",
            Self::ToChat { .. } => "/v1/messages",
        }
    }
}

/// [`Cross`] for SSE bodies.
pub(crate) enum StreamTranslator {
    ToMessages(Box<ChatToMessagesStream>),
    ToChat(Box<MessagesToChatStream>),
}

impl StreamTranslator {
    /// Client bytes completed by the next provider bytes.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        match self {
            Self::ToMessages(t) => t.push(chunk),
            Self::ToChat(t) => t.push(chunk),
        }
    }

    /// Closing bytes owed once the provider body ended. Call once.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        match self {
            Self::ToMessages(t) => t.finish(),
            Self::ToChat(t) => t.finish(),
        }
    }
}
