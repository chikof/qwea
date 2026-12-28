use std::path::PathBuf;

use crate::agent_error::AgentError;
use crate::claude_code::{self, ClaudeCode};
use crate::client::Client;
use crate::content_block::{ContentBlock, Message};
use crate::request::{self, ToolDef};
use crate::sink::{AgentEvent, Sink};
use crate::stream_reader::Turn;

fn refuses_input(e: &AgentError) -> bool {
    // llama.cpp answers 500 to an image it cannot take.
    matches!(
        e,
        AgentError::Api {
            status: 400 | 413 | 415 | 422 | 500,
            ..
        }
    )
}

fn has_images(messages: &[Message]) -> bool {
    messages.iter().flat_map(|m| &m.content).any(|b| match b {
        ContentBlock::Image { .. } => true,
        ContentBlock::ToolResult { content, .. } => !content.images.is_empty(),
        _ => false,
    })
}

/// Where model answers come from. The agent's loop is the same for all of them.
#[derive(Debug)]
pub struct Provider(Kind);

#[derive(Debug)]
enum Kind {
    Api(Client),
    ClaudeCode(Box<ClaudeCode>),
}

impl From<Client> for Provider {
    fn from(c: Client) -> Self {
        Self(Kind::Api(c))
    }
}

impl Provider {
    /// The user's own Claude Code `binary` with whatever it is logged in with.
    #[must_use]
    pub fn claude_code(binary: PathBuf) -> Self {
        Self(Kind::ClaudeCode(Box::new(ClaudeCode::new(binary))))
    }

    /// Whether calls go through the user's Claude Code.
    pub(crate) fn is_claude_code(&self) -> bool {
        matches!(self.0, Kind::ClaudeCode(_))
    }

    /// Whether the model can see images.
    pub(crate) fn vision(&self) -> bool {
        match &self.0 {
            Kind::Api(c) => c.vision,
            Kind::ClaudeCode(_) => true,
        }
    }

    /// Send no images from now on.
    pub(crate) fn blind(&mut self) {
        if let Kind::Api(c) = &mut self.0 {
            c.vision = false;
        }
    }

    /// Largest tool result in bytes that reaches the model as it is.
    pub(crate) fn result_limit(&self) -> usize {
        match &self.0 {
            Kind::Api(_) => usize::MAX,
            Kind::ClaudeCode(_) => claude_code::RESULT_MAX,
        }
    }

    /// End what still runs. Needed before `std::process::exit`, which drops nothing.
    pub(crate) fn close(&mut self) {
        if let Kind::ClaudeCode(c) = &mut self.0 {
            c.close();
        }
    }

    /// The same source for another conversation.
    pub(crate) fn fork(&self) -> Self {
        Self(match &self.0 {
            Kind::Api(c) => Kind::Api(c.clone()),
            Kind::ClaudeCode(c) => Kind::ClaudeCode(Box::new(c.fork())),
        })
    }

    /// One model answer to `messages`, whose last one is the user's.
    pub(crate) async fn turn(
        &mut self,
        model: &str,
        system: &str,
        messages: &[Message],
        tools: &[ToolDef],
        sink: &Sink,
    ) -> Result<Turn, AgentError> {
        match &mut self.0 {
            Kind::Api(c) => {
                let body = request::body(model, system, messages, tools, c.vision)?;
                let refused = match c.turn(body, sink).await {
                    Err(e) if c.vision && refuses_input(&e) && has_images(messages) => e,
                    r => return r,
                };
                // Maybe a model that cannot see, on a server that does not say so. The images
                // are in the history to stay, so every later request would fail as well.
                let body = request::body(model, system, messages, tools, false)?;
                let turn = c.turn(body, sink).await.map_err(|_| refused)?;
                c.vision = false;
                sink.emit(&AgentEvent::Warning(
                    "the server refuses images; the model gets only their paths",
                ));
                Ok(turn)
            }
            Kind::ClaudeCode(c) => c.turn(model, system, messages, tools, sink).await,
        }
    }
}
