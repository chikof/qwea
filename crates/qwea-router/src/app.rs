use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, post};
use http::{HeaderValue, StatusCode};
use qwea_ledger::{FootprintTable, Ledger, PriceTable};
use qwea_oauth::anthropic::{billing_suffix, first_user_message_text, is_oauth_token};
use qwea_oauth::{OAuthCredential, OAuthError};
use qwea_pool::{AccountId, Pool, PoolConfig};
use qwea_wire::Provider;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::watch;

use crate::accounting::Accounting;
use crate::api_error::api_error;
use crate::auth::ClientKeys;
use crate::claude_cli::ClaudeCli;
use crate::config::RouterConfig;
use crate::serve_error::ServeError;
use crate::upstream::Upstream;
use crate::{admin, claude_cli, proxy};

pub(crate) struct Limits {
    pub(crate) max_attempts: u8,
    pub(crate) queue_wait: Duration,
    pub(crate) upstream_timeout: Duration,
}

/// How a pooled account authenticates upstream.
pub(crate) enum AccountAuth {
    /// Precomputed header value for `x-api-key` or `Authorization: Bearer` (API keys).
    ApiKey(HeaderValue),
    /// Static `sk-ant-oat...` token from `api_key`; Claude Code headers, no refresh.
    OAuthStatic(SecretString),
    /// Stored OAuth credential refreshed and persisted by the ledger.
    OAuthStored(OAuthCredential),
    ChatGpt(OAuthCredential<qwea_oauth::chatgpt::ChatGpt>),
}

/// Auth material resolved for one upstream attempt.
pub(crate) enum ResolvedAuth {
    /// API key header value and header name supplied by the provider.
    ApiKey(HeaderValue),
    /// OAuth access token.
    OAuth(SecretString),
    ChatGpt(qwea_oauth::Access),
}

impl AccountAuth {
    pub(crate) fn is_oauth(&self) -> bool {
        !matches!(self, Self::ApiKey(_))
    }

    pub(crate) async fn resolve(&self) -> Result<ResolvedAuth, OAuthError> {
        match self {
            Self::ApiKey(key) => Ok(ResolvedAuth::ApiKey(key.clone())),
            Self::OAuthStatic(token) => Ok(ResolvedAuth::OAuth(token.clone())),
            Self::ChatGpt(c) => Ok(ResolvedAuth::ChatGpt(c.access().await?)),
            Self::OAuthStored(credential) => {
                Ok(ResolvedAuth::OAuth(credential.access_token().await?))
            }
        }
    }
}

/// A pooled account's ledger label and auth method.
pub(crate) struct AccountEntry {
    pub(crate) label: Arc<str>,
    pub(crate) auth: AccountAuth,
}

pub(crate) struct AppState {
    pub(crate) pool: Pool,
    pub(crate) upstream: Upstream,
    pub(crate) keys: ClientKeys,
    pub(crate) accounts: HashMap<AccountId, AccountEntry>,
    pub(crate) accounting: Arc<Accounting>,
    pub(crate) limits: Limits,
    /// `None` when `[claude_cli]` is not configured.
    pub(crate) claude_cli: Option<ClaudeCli>,
    /// At least one `provider = "openai"` account is configured.
    pub(crate) has_openai: bool,
    /// Set once the shutdown grace period is over.
    pub(crate) drain: watch::Sender<bool>,
    /// Billing suffix pinned per conversation session for OAuth accounts.
    pub(crate) oauth_suffix: std::sync::Mutex<HashMap<u64, String>>,
}

impl AppState {
    /// Billing suffix for an OAuth request, pinned per conversation session.
    pub(crate) fn pinned_oauth_suffix(
        &self,
        session: Option<u64>,
        body: &[u8],
        version: &str,
    ) -> String {
        let compute = || billing_suffix(&first_user_message_text(body), version);
        let Some(session) = session else {
            return compute();
        };
        let mut pinned = self
            .oauth_suffix
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(suffix) = pinned.get(&session) {
            return suffix.clone();
        }
        let suffix = compute();
        pinned.insert(session, suffix.clone());
        suffix
    }
}

/// Shared router state. Cheap to clone.
#[derive(Clone)]
pub struct App {
    pub(crate) s: Arc<AppState>,
}

impl App {
    /// Build the state from a validated config and an open ledger.
    ///
    /// # Errors
    /// [`ServeError`] when the base URL or an account key is unusable, or the HTTP client cannot
    /// be built.
    pub fn new(
        cfg: &RouterConfig,
        ledger: Ledger,
        prices: PriceTable,
        footprint: FootprintTable,
    ) -> Result<Self, ServeError> {
        let store = ledger.oauth_store();
        let mut accounts = HashMap::new();
        for a in &cfg.accounts {
            let auth = if a.provider == Provider::ChatGpt {
                AccountAuth::ChatGpt(
                    OAuthCredential::new(
                        qwea_oauth::chatgpt::ChatGpt::default(),
                        a.label.as_str(),
                        store.clone(),
                    )
                    .map_err(|source| ServeError::AccountOAuth {
                        label: a.label.clone(),
                        source: Box::new(source),
                    })?,
                )
            } else if a.oauth {
                let tokens = OAuthCredential::new(
                    qwea_oauth::Anthropic::default(),
                    a.label.as_str(),
                    store.clone(),
                )
                .map_err(|source| ServeError::AccountOAuth {
                    label: a.label.clone(),
                    source: Box::new(source),
                })?;
                AccountAuth::OAuthStored(tokens)
            } else {
                let key = a
                    .api_key
                    .as_ref()
                    .ok_or_else(|| ServeError::BadAccountKey(a.label.clone()))?;
                if a.provider == Provider::Anthropic && is_oauth_token(key.expose_secret()) {
                    HeaderValue::from_str(key.expose_secret())
                        .map_err(|_| ServeError::BadAccountKey(a.label.clone()))?;
                    AccountAuth::OAuthStatic(key.clone())
                } else {
                    let mut value = a
                        .provider
                        .auth_value(key.expose_secret())
                        .map_err(|_| ServeError::BadAccountKey(a.label.clone()))?;
                    value.set_sensitive(true);
                    AccountAuth::ApiKey(value)
                }
            };
            let entry = AccountEntry {
                label: a.label.as_str().into(),
                auth,
            };
            accounts.insert(AccountId::new(&a.label), entry);
        }
        let ids = cfg
            .accounts
            .iter()
            .map(|a| (AccountId::new(&a.label), a.provider))
            .collect();
        Ok(Self {
            s: Arc::new(AppState {
                pool: Pool::new(ids, PoolConfig::default()),
                upstream: Upstream::new(
                    &cfg.upstream.anthropic_base_url,
                    &cfg.upstream.openai_base_url,
                    Duration::from_secs(cfg.server.upstream_timeout_secs),
                    &cfg.upstream.claude_code_version,
                )?,
                keys: ClientKeys::new(&cfg.client_keys),
                accounts,
                accounting: Arc::new(Accounting {
                    ledger,
                    prices,
                    footprint,
                }),
                limits: Limits {
                    max_attempts: cfg.server.max_attempts,
                    queue_wait: Duration::from_secs(cfg.server.queue_wait_secs),
                    upstream_timeout: Duration::from_secs(cfg.server.upstream_timeout_secs),
                },
                has_openai: cfg.accounts.iter().any(|a| a.provider == Provider::OpenAi),
                claude_cli: cfg.claude_cli.as_ref().map(ClaudeCli::new),
                drain: watch::channel(false).0,
                oauth_suffix: std::sync::Mutex::new(HashMap::new()),
            }),
        })
    }

    /// Resolves once the shutdown grace period is over; in-flight work then gives up.
    pub(crate) fn drained(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut rx = self.s.drain.subscribe();
        async move {
            if rx.wait_for(|d| *d).await.is_err() {
                // State dropped without a drain: nothing left to cut.
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Cut a handler still running when the shutdown grace period ends.
async fn until_drained(State(app): State<App>, req: Request, next: Next) -> Response {
    tokio::select! {
        r = next.run(req) => r,
        () = app.drained() => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "api_error",
            "router is shutting down",
        ),
    }
}

/// The HTTP routes.
pub fn router(app: App) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/messages", post(proxy::messages))
        .route("/v1/chat/completions", post(proxy::chat_completions))
        .route("/v1/messages/count_tokens", post(proxy::count_tokens))
        .route("/v1/models", get(proxy::models))
        .route("/admin/status", get(admin::status))
        .route("/admin/usage", get(admin::usage))
        .route("/claude-cli/v1/messages", post(claude_cli::messages))
        .route(
            "/claude-cli/v1/messages/count_tokens",
            post(claude_cli::not_supported),
        )
        .route("/claude-cli/v1/models", get(claude_cli::not_supported))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            until_drained,
        ))
        .with_state(app)
}

fn override_path(base: Option<&PathBuf>, name: &str) -> Option<PathBuf> {
    base.map(|b| b.join(name)).filter(|p| p.exists())
}

/// Run the router until `shutdown` resolves, then flush the ledger.
///
/// # Errors
/// [`ServeError`] when the config is unusable, the ledger or listener cannot be opened, or the
/// server fails.
pub async fn serve(
    cfg: RouterConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    cfg.validate()?;
    if cfg.accounts.is_empty() && cfg.claude_cli.is_none() {
        return Err(ServeError::NoAccounts);
    }
    let addr: SocketAddr = cfg.server.listen.parse().map_err(|_| {
        crate::ConfigError::Invalid(format!(
            "server.listen `{}` is not host:port",
            cfg.server.listen
        ))
    })?;
    let prices = PriceTable::load(
        PriceTable::EMBEDDED,
        override_path(cfg.base_dir.as_ref(), "prices.toml").as_deref(),
    )?;
    let footprint = FootprintTable::load(
        FootprintTable::EMBEDDED,
        override_path(cfg.base_dir.as_ref(), "footprint.toml").as_deref(),
    )?;
    let (ledger, writer) = Ledger::open(&RouterConfig::data_dir().join("ledger.db"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let writer_thread = std::thread::Builder::new()
        .name("qwea-ledger".to_owned())
        .spawn(move || writer.run())?;
    // The writer exits once every Ledger clone is gone, so close it on every path.
    let served = run(&cfg, listener, ledger.clone(), prices, footprint, shutdown).await;
    let closed = ledger.close(writer_thread);
    served?;
    closed?;
    Ok(())
}

async fn run(
    cfg: &RouterConfig,
    listener: tokio::net::TcpListener,
    ledger: Ledger,
    prices: PriceTable,
    footprint: FootprintTable,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    use axum::serve::ListenerExt as _;

    let app = App::new(cfg, ledger, prices, footprint)?;
    let drain = app.s.drain.clone();
    let grace = Duration::from_secs(cfg.server.shutdown_grace_secs);
    let signal = async move {
        shutdown.await;
        tracing::info!(?grace, "shutting down, draining in-flight requests");
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            drain.send_replace(true);
        });
    };
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() {
        // Also enforced by `validate`; this covers callers that skip it.
        if cfg.claude_cli.is_some() {
            return Err(crate::ConfigError::Invalid(format!(
                "[claude_cli] requires a loopback server.listen, got `{addr}`"
            ))
            .into());
        }
        tracing::warn!(%addr, "listening on a non-loopback address: plain HTTP; put a TLS terminator or tunnel in front");
    }
    tracing::info!(%addr, accounts = cfg.accounts.len(), "qwea router listening");
    // Small SSE writes must not wait on Nagle and delayed ACK.
    let listener = listener.tap_io(|s| {
        if let Err(e) = s.set_nodelay(true) {
            tracing::debug!(error = %e, "set TCP_NODELAY failed");
        }
    });
    axum::serve(listener, router(app))
        .with_graceful_shutdown(signal)
        .await?;
    Ok(())
}

#[cfg(test)]
mod test {
    use std::time::{Duration, Instant};

    use axum::Router;
    use axum::body::Body;
    use axum::routing::post;
    use bytes::Bytes;
    use qwea_ledger::{FootprintTable, GroupBy, Ledger, PriceTable};

    use super::run;
    use crate::auth;
    use crate::config::RouterConfig;

    const START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n";

    /// Shutdown waits for a never-ending stream only for the grace period, then cuts it, records
    /// it as 499 and lets the ledger flush.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_cuts_streams_after_grace_and_flushes_ledger() {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let up_addr = upstream.local_addr().expect("addr");
        let fake = Router::new().route(
            "/v1/messages",
            post(|| async {
                let first =
                    futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(START))]);
                let s = futures_util::StreamExt::chain(first, futures_util::stream::pending());
                Body::from_stream(s)
            }),
        );
        tokio::spawn(async move { axum::serve(upstream, fake).await });

        let (key, hash) = auth::generate();
        let cfg: RouterConfig = toml::from_str(&format!(
            "[server]\nshutdown_grace_secs = 1\n[upstream]\nanthropic_base_url = \"http://{up_addr}\"\n\
             [[client_key]]\nlabel = \"u\"\nsha256 = \"{hash}\"\n\
             [[account]]\nlabel = \"a\"\napi_key = \"k\"\n"
        ))
        .expect("config");
        let dir = std::env::temp_dir().join(format!("qwea-drain-{}", std::process::id()));
        let (ledger, writer) = Ledger::open(&dir.join("ledger.db")).expect("ledger");
        let writer = std::thread::spawn(move || writer.run());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn({
            let ledger = ledger.clone();
            async move {
                run(
                    &cfg,
                    listener,
                    ledger,
                    PriceTable::load(PriceTable::EMBEDDED, None).expect("prices"),
                    FootprintTable::load(FootprintTable::EMBEDDED, None).expect("footprint"),
                    async {
                        let _ = stopped.await;
                    },
                )
                .await
            }
        });

        let mut r = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client")
            .post(format!("http://{addr}/v1/messages"))
            .header("x-api-key", key)
            .body(r#"{"model":"m","max_tokens":1,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
            .send()
            .await
            .expect("send");
        assert_eq!(r.status(), 200);
        assert!(r.chunk().await.expect("first chunk").is_some());
        let started = Instant::now();
        stop.send(()).expect("signal");
        assert!(r.chunk().await.is_err(), "cut stream ends with an error");
        drop(r);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("drained within the grace period")
            .expect("join")
            .expect("run");
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "grace honoured"
        );
        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = ledger.usage(0, GroupBy::Account).expect("usage");
            if !rows.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            (rows[0].requests, rows[0].errors),
            (1, 1),
            "499 row written"
        );
        assert_eq!(rows[0].counts.input, 5);
        // Every other Ledger clone went away with the server, so this does not block.
        ledger.close(writer).expect("close");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// `run` refuses a non-loopback listener with `[claude_cli]` even if `validate` was skipped.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_refuses_claude_cli_on_non_loopback_listener() {
        let cfg: RouterConfig = toml::from_str("[claude_cli]\n").expect("config");
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
            .await
            .expect("bind");
        let dir = std::env::temp_dir().join(format!("qwea-run-guard-{}", std::process::id()));
        let (ledger, writer) = Ledger::open(&dir.join("ledger.db")).expect("ledger");
        let writer = std::thread::spawn(move || writer.run());
        let err = run(
            &cfg,
            listener,
            ledger.clone(),
            PriceTable::load(PriceTable::EMBEDDED, None).expect("prices"),
            FootprintTable::load(FootprintTable::EMBEDDED, None).expect("footprint"),
            std::future::pending(),
        )
        .await
        .expect_err("refused");
        assert!(err.to_string().contains("requires a loopback"), "{err}");
        ledger.close(writer).expect("close");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}

#[cfg(test)]
mod subscription_test {
    use super::{App, Arc, FootprintTable, Ledger, PriceTable, Router, RouterConfig, post, router};
    use qwea_ledger::OAuthTokens;
    use serde_json::{Value, json};
    #[tokio::test]
    async fn subscription_both_wires_and_modes() {
        let upstream=Router::new().route("/responses",post(|headers:http::HeaderMap,axum::Json(body):axum::Json<Value>|async move{
            assert_eq!(headers["authorization"],"Bearer bearer");assert_eq!(headers["chatgpt-account-id"],"account");assert!(!headers.contains_key("x-api-key"));
            assert_eq!(body["model"],"gpt-5");assert_eq!(body["stream"],true);assert_eq!(body["store"],false);
            r#"data: {"type":"response.created","response":{"id":"resp_1"}}

data: {"type":"response.output_text.delta","output_index":0,"delta":"hello"}

data: {"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}}}}

"#
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, upstream).await.expect("serve") });
        let (key, hash) = crate::auth::generate();
        let cfg:RouterConfig=toml::from_str(&format!("[[client_key]]\nlabel='u'\nsha256='{hash}'\n[[account]]\nlabel='sub'\nprovider='chatgpt'\noauth=true")).expect("config");
        cfg.validate().expect("valid");
        let dir = std::env::temp_dir().join(format!("qwea-sub-{}", std::process::id()));
        let (ledger, writer) = Ledger::open(&dir.join("ledger.db")).expect("db");
        std::thread::spawn(move || writer.run());
        let mut tokens = OAuthTokens::new(
            String::from("bearer").into(),
            String::from("refresh").into(),
            jiff::Timestamp::MAX,
        );
        tokens.provider = qwea_wire::Provider::ChatGpt;
        tokens.account_id = Some("account".into());
        ledger.oauth_store().save("sub", &tokens).expect("save");
        let mut app = App::new(
            &cfg,
            ledger,
            PriceTable::load(PriceTable::EMBEDDED, None).expect("prices"),
            FootprintTable::load(FootprintTable::EMBEDDED, None).expect("fp"),
        )
        .expect("app");
        Arc::get_mut(&mut app.s).expect("unique").upstream.codex_url =
            Some(format!("http://{addr}/responses").parse().expect("url"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, router(app)).await.expect("serve") });
        let client = reqwest::Client::builder().no_proxy().build().expect("http");
        for path in ["messages", "chat/completions"] {
            for stream in [false, true] {
                let response=client.post(format!("http://{addr}/v1/{path}")).header("x-api-key",&key).json(&json!({"model":"chatgpt/gpt-5","max_tokens":16,"stream":stream,"messages":[{"role":"user","content":"hi"}]})).send().await.expect("send");
                let body = response.text().await.expect("response");
                assert!(
                    body.contains("hello") && body.contains("chatgpt/gpt-5"),
                    "{body}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
