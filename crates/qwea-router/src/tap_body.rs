use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::{Stream, TryStreamExt as _};
use qwea_pool::Lease;
use qwea_wire::{
    ChatSseTap, OAuthSseRewriter, SseUsageTap, parse_chat_usage, parse_message_usage,
    strip_mcp_tool_names_json,
};

use crate::accounting::{Accounting, CLIENT_CLOSED, RecordTemplate, UPSTREAM_BROKE};
use crate::cross::StreamTranslator;

/// Largest non-streaming body kept for usage parsing.
const JSON_CAP: usize = 8 * 1024 * 1024;

/// Wire format of the relayed response body, which decides how usage is read from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyKind {
    /// Anthropic Messages JSON.
    MessagesJson,
    /// Anthropic Messages SSE.
    MessagesSse,
    /// OpenAI Chat Completions JSON.
    ChatJson,
    /// OpenAI Chat Completions SSE. `strip_usage` removes the usage-only chunk the router asked
    /// for with `stream_options.include_usage` and the client did not.
    ChatSse { strip_usage: bool },
}

enum Mode {
    Sse(SseUsageTap),
    ChatSse(ChatSseTap),
    Json {
        buf: Vec<u8>,
        overflow: bool,
        chat: bool,
    },
}

/// Relays the upstream body byte for byte while reading usage out of it (the one exception is
/// [`BodyKind::ChatSse`] with `strip_usage`). Dropping it, whether the stream ended or the
/// client went away, writes the ledger row, so partial usage is never lost. A response cut
/// short is recorded as [`CLIENT_CLOSED`] (client left first) or [`UPSTREAM_BROKE`] (read error,
/// SSE `error` event, or end without `message_stop` / `[DONE]`) instead of the upstream 2xx; a
/// body cut by the shutdown drain deadline counts as [`CLIENT_CLOSED`]. It also holds the
/// account's [`Lease`], if any, until then.
pub(crate) struct TapBody {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>,
    /// Shutdown drain deadline; `None` once it fired and the body was cut.
    drain: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    mode: Mode,
    failed: bool,
    /// Upstream signalled end of body.
    ended: bool,
    /// `inner` returned `None`; it is not polled again.
    inner_done: bool,
    /// Cross-format: turns the upstream bytes into the client's format after the usage tap has
    /// read them, so the ledger sees the provider's own wire.
    translator: Option<StreamTranslator>,
    /// OAuth response rewrite: strips `mcp_` from streaming `tool_use` block starts.
    oauth_sse: Option<OAuthSseRewriter>,
    /// OAuth non-streaming JSON response is rewritten whole once the body ends.
    oauth_json: bool,
    template: RecordTemplate,
    accounting: Arc<Accounting>,
    _lease: Option<Lease>,
}

impl TapBody {
    pub(crate) fn new<E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static>(
        upstream: impl Stream<Item = Result<Bytes, E>> + Send + 'static,
        drain: impl Future<Output = ()> + Send + 'static,
        kind: BodyKind,
        lease: Option<Lease>,
        template: RecordTemplate,
        accounting: Arc<Accounting>,
    ) -> Self {
        let mode = match kind {
            BodyKind::MessagesSse => Mode::Sse(SseUsageTap::new()),
            BodyKind::ChatSse { strip_usage } => Mode::ChatSse(ChatSseTap::new(strip_usage)),
            BodyKind::MessagesJson | BodyKind::ChatJson => Mode::Json {
                buf: Vec::new(),
                overflow: false,
                chat: kind == BodyKind::ChatJson,
            },
        };
        Self {
            inner: Box::pin(upstream.map_err(io::Error::other)),
            drain: Some(Box::pin(drain)),
            mode,
            failed: false,
            ended: false,
            inner_done: false,
            translator: None,
            oauth_sse: None,
            oauth_json: false,
            template,
            accounting,
            _lease: lease,
        }
    }

    /// Translate the relayed stream. Usage is still read from the untranslated bytes.
    pub(crate) fn with_translator(mut self, t: StreamTranslator) -> Self {
        self.translator = Some(t);
        self
    }

    /// Rewrite `mcp_`-prefixed tool names back to their unprefixed form for an OAuth account.
    pub(crate) fn with_oauth_rewrite(mut self) -> Self {
        match &self.mode {
            Mode::Sse(_) => self.oauth_sse = Some(OAuthSseRewriter::new()),
            Mode::Json { chat: false, .. } => self.oauth_json = true,
            Mode::ChatSse(_) | Mode::Json { chat: true, .. } => {}
        }
        self
    }
}

impl Stream for TapBody {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(drain) = this.drain.as_mut().filter(|_| !this.failed) else {
            return Poll::Ready(None);
        };
        if drain.as_mut().poll(cx).is_ready() {
            this.drain = None;
            tracing::warn!(account = %this.template.account, "response cut by shutdown");
            // An error, not a clean end, so the client sees the body is incomplete.
            return Poll::Ready(Some(Err(io::Error::other("router shutting down"))));
        }
        loop {
            let polled = if this.inner_done {
                Poll::Ready(None)
            } else {
                this.inner.as_mut().poll_next(cx)
            };
            return match polled {
                Poll::Ready(Some(Ok(chunk))) => {
                    let oauth_json = this.oauth_json;
                    let mut stop_holding = false;
                    let out = match &mut this.mode {
                        Mode::Sse(tap) => {
                            tap.push(&chunk);
                            match &mut this.oauth_sse {
                                Some(rewriter) => Bytes::from(rewriter.push(&chunk)),
                                None => chunk,
                            }
                        }
                        Mode::ChatSse(tap) => tap.push(chunk),
                        Mode::Json { buf, overflow, .. } => {
                            if !*overflow && buf.len() + chunk.len() <= JSON_CAP {
                                buf.extend_from_slice(&chunk);
                                if oauth_json {
                                    continue;
                                }
                                chunk
                            } else {
                                *overflow = true;
                                if oauth_json {
                                    stop_holding = true;
                                    let mut held = std::mem::take(buf);
                                    held.extend_from_slice(&chunk);
                                    Bytes::from(held)
                                } else {
                                    buf.clear();
                                    chunk
                                }
                            }
                        }
                    };
                    if stop_holding {
                        this.oauth_json = false;
                    }
                    let out = match &mut this.translator {
                        Some(t) => Bytes::from(t.push(&out)),
                        None => out,
                    };
                    if out.is_empty() {
                        // A stripped chunk, a held event or an unfinished translated event:
                        // nothing to relay yet.
                        continue;
                    }
                    Poll::Ready(Some(Ok(out)))
                }
                Poll::Ready(Some(Err(e))) => {
                    this.failed = true;
                    tracing::warn!(account = %this.template.account, error = %e, "upstream stream error");
                    // Cross-format: the client gets an error event in its own format and a clean
                    // end instead of an aborted connection. The ledger row is still the 502.
                    if let Some(mut t) = this.translator.take() {
                        let rest = t.finish();
                        if !rest.is_empty() {
                            return Poll::Ready(Some(Ok(Bytes::from(rest))));
                        }
                    }
                    Poll::Ready(Some(Err(e)))
                }
                Poll::Ready(None) => {
                    this.inner_done = true;
                    this.ended = true;
                    let mut rest = Vec::new();
                    if std::mem::take(&mut this.oauth_json) {
                        if let Mode::Json { buf, overflow, .. } = &this.mode
                            && !*overflow
                        {
                            match strip_mcp_tool_names_json(buf) {
                                Ok(b) => rest.extend(b),
                                Err(_) => rest.extend_from_slice(buf),
                            }
                        }
                    } else {
                        if let Some(rewriter) = &mut this.oauth_sse {
                            rest.extend(rewriter.finish());
                        }
                        if let Mode::ChatSse(tap) = &mut this.mode {
                            rest.extend_from_slice(&tap.flush());
                        }
                    }
                    if let Some(mut t) = this.translator.take() {
                        let mut out = t.push(&rest);
                        out.extend_from_slice(&t.finish());
                        rest = out;
                    }
                    if rest.is_empty() {
                        Poll::Ready(None)
                    } else {
                        Poll::Ready(Some(Ok(Bytes::from(rest))))
                    }
                }
                Poll::Pending => Poll::Pending,
            };
        }
    }
}

impl Drop for TapBody {
    fn drop(&mut self) {
        let broke = if self.failed {
            Some(UPSTREAM_BROKE)
        } else if !self.ended {
            Some(CLIENT_CLOSED)
        } else {
            None
        };
        let (counts, model, broke) = match &self.mode {
            Mode::Sse(tap) => {
                let r = tap.finish();
                let cut = r.error_type.is_some() || !r.completed;
                (
                    Some(r.counts),
                    r.model,
                    broke.or(cut.then_some(UPSTREAM_BROKE)),
                )
            }
            Mode::ChatSse(tap) => {
                let r = tap.finish();
                let cut = r.error_type.is_some() || !r.completed;
                // No usage object (a gateway that ignores include_usage, or a cut stream):
                // counts are unknown, not zero.
                (
                    tap.has_usage().then_some(r.counts),
                    r.model,
                    broke.or(cut.then_some(UPSTREAM_BROKE)),
                )
            }
            // A partial body has no usage; an overflowing one was not kept.
            Mode::Json {
                buf,
                overflow,
                chat,
            } if broke.is_none() && !*overflow => {
                let parsed = if *chat {
                    parse_chat_usage(buf)
                } else {
                    parse_message_usage(buf)
                };
                parsed.map_or((None, None, None), |m| (Some(m.counts), m.model, None))
            }
            Mode::Json { .. } => (None, None, broke),
        };
        if let Some(s) = broke {
            self.template.status = s;
        }
        self.accounting
            .record(&self.template, counts, model.as_deref(), false);
    }
}
