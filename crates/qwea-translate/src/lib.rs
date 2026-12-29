//! Pure translation between Anthropic Messages and OpenAI Chat Completions: requests, JSON
//! responses and SSE streams, in both directions. No IO, no clock, no async; callers pass bytes
//! in and get bytes out.
//!
//! Features one API has and the other cannot express are refused with
//! [`TranslateError::Unsupported`] instead of being dropped silently; only fields that do not
//! change the content of the conversation (`cache_control`, `metadata`, penalties) are dropped.

mod chat_to_message;
mod chat_to_messages;
mod chat_to_messages_stream;
mod codex;
mod error_body;
mod mapping;
mod message_to_chat;
mod messages_to_chat;
mod messages_to_chat_stream;
mod translate_error;
mod util;

pub use chat_to_message::chat_to_message;
pub use chat_to_messages::{DEFAULT_MAX_TOKENS, chat_to_messages, chat_wants_usage};
pub use chat_to_messages_stream::ChatToMessagesStream;
pub use codex::{CodexToChatStream, chat_to_codex};
pub use error_body::{chat_error_to_messages, messages_error_to_chat};
pub use message_to_chat::message_to_chat;
pub use messages_to_chat::messages_to_chat;
pub use messages_to_chat_stream::MessagesToChatStream;
pub use translate_error::TranslateError;
