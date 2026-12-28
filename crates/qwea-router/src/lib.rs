//! Anthropic-compatible pooling router server.

mod accounting;
mod admin;
mod api_error;
mod app;
pub mod auth;
mod claude_cli;
mod config;
mod cross;
mod proxy;
mod serve_error;
mod tap_body;
mod upstream;

pub use admin::parse_since;
pub use app::{App, router, serve};
pub use config::{
    AccountConfig, ClaudeCliConfig, ClientKeyConfig, ConfigError, RouterConfig, ServerConfig,
    UpstreamConfig,
};
pub use serve_error::ServeError;
