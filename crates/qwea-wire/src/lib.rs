//! Provider wire subset: provider enum, OAuth header and request shaping, usage, SSE usage taps, SSE event parser, request probes, error bodies, rate-limit headers.
//!
//! The router forwards request and response bytes untouched (bar the one `include_usage`
//! rewrite of [`force_include_usage`]); this crate only reads the few fields it needs for
//! accounting and scheduling.

mod chat_probe;
mod chat_sse_tap;
mod chat_usage_wire;
mod error_body;
mod oauth;
mod openai_duration;
mod openai_error_body;
mod provider;
mod rate_limit_snapshot;
mod request_probe;
mod sse_events;
mod sse_usage_tap;
mod token_counts;
mod usage_wire;

pub use chat_probe::{ChatProbe, force_include_usage};
pub use chat_sse_tap::ChatSseTap;
pub use chat_usage_wire::parse_chat_usage;
pub use error_body::ErrorBody;
pub use oauth::{
    CLAUDE_CODE_SYSTEM_PROMPT, DEFAULT_CLAUDE_CODE_VERSION, OAUTH_BETAS, OAUTH_TOKEN_PREFIX,
    OAuthSseRewriter, apply_mcp_tool_prefix, billing_header_text, billing_suffix,
    first_user_message_text, is_oauth_token, merge_beta_header, oauth_headers, shape_oauth_request,
    strip_mcp_tool_names_json, strip_mcp_tool_prefix,
};
pub use openai_error_body::OpenAiErrorBody;
pub use provider::{ParseProviderError, Provider};
pub use rate_limit_snapshot::{Bucket, RateLimitSnapshot, openai_retry_after, retry_after};
pub use request_probe::{ProbeError, RequestProbe};
pub use sse_events::SseEvents;
pub use sse_usage_tap::{SseUsageTap, TapResult};
pub use token_counts::TokenCounts;
pub use usage_wire::{MessageUsage, UsageWire, parse_message_usage};
