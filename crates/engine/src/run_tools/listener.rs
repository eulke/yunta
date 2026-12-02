//! The socket one session speaks to, and the credential that is the only
//! way in.
//!
//! A listener is minted per session attempt and owned by the value it
//! returns: dropping [`RunToolsSession`] cancels the server task and the
//! port is gone with it, so no listener and no token outlives the
//! session it authenticated. The token is compared against the one
//! string this attempt was born with, which is what keeps the loopback
//! port from being a way into the run for anything else on the machine.
//!
//! The rail's calls arrive on this listener under the same token, and they
//! are answered under the session this listener serves, whatever session a
//! call names in its body.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::host::{NodeScopeAccess, RunToolsAccess, RunToolsHost, TaskAccess};
use super::rail::rail_routes;
use super::session::{Arrivals, SessionTools};
use super::watch::watch_server;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;
use yunta_core::events::{CapabilityDegradedPayload, EventPayload, SessionEvent};
use yunta_core::port::{Policy, RunToolsEndpoint};
use yunta_core::rail::hook::RailFailureCause;
use yunta_core::{AdapterId, Capability, RunTool};

/// One live listener, tied to one session attempt. Dropping it tears
/// the server down — the structured-concurrency shape (the spawner owns
/// the handle; nothing is spawned and forgotten) that also guarantees
/// no listener ever outlives the session it authenticated.
pub struct RunToolsSession {
    pub endpoint: RunToolsEndpoint,
    /// Where the session's hooks reach the engine, on the same socket
    /// and behind the same credential.
    rail: yunta_core::rail::RailEndpoint,
    /// What those hooks are judged against, and the refusal the log could
    /// not keep, if one was.
    rails: Arc<super::rail::SessionRails>,
    /// Whether the session's CLI ever listed these tools or called one.
    listed: Arc<std::sync::atomic::AtomicBool>,
    /// The calls this server was reached by, which say whether a rejection
    /// the CLI reports reached it.
    arrivals: Arc<Arrivals>,
    /// How the session's CLI names these tools to its model.
    naming: yunta_core::ToolNaming,
    /// The tools this session is served, in the order it reads them.
    offered: Vec<RunTool>,
    shutdown: CancellationToken,
    /// Cancels running tool commands when the task cancels or the listener drops.
    tool_stop: CancellationToken,
    /// Stops the server task, whose watcher owns the task itself.
    server: AbortHandle,
}

impl RunToolsSession {
    /// Where the session's hooks reach the engine.
    pub fn rail_endpoint(&self) -> yunta_core::rail::RailEndpoint {
        self.rail.clone()
    }

    /// What the session's hooks are judged against, and the refusal the log
    /// could not keep, if one was.
    pub fn rails(&self) -> &super::rail::SessionRails {
        &self.rails
    }

    /// Whether the session's CLI ever listed these tools or called one —
    /// both CLIs list a server's tools before their first turn.
    pub fn listed(&self) -> bool {
        self.listed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The calls this session's server was reached by, which a stream
    /// reads to tell a rejection that reached it from one that did not.
    pub(crate) fn arrivals(&self) -> &Arrivals {
        &self.arrivals
    }

    /// What this session's model calls `tool` by — the one name every
    /// text it is shown gives that tool.
    pub fn called(&self, tool: RunTool) -> String {
        tool.called(self.naming)
    }

    /// Each tool this session is served, as its model calls it, beside
    /// the tool's own name — empty when the two are the same.
    pub(crate) fn renamed(&self) -> Vec<(String, &'static str)> {
        match self.naming {
            yunta_core::ToolNaming::Bare => Vec::new(),
            _ => self
                .offered
                .iter()
                .map(|tool| (self.called(*tool), tool.name()))
                .collect(),
        }
    }
}

impl Drop for RunToolsSession {
    fn drop(&mut self) {
        self.tool_stop.cancel();
        self.shutdown.cancel();
        self.server.abort();
    }
}

/// Starts the listener for one session attempt: fresh port, fresh
/// per-session token. `task` is `Some` for task sessions — the only ones
/// the task tools exist for; `node_scope` is `Some` for a node's own
/// session when the node declares a scope, which is what `yunta_check_scope`
/// judges. Either can ask with `yunta_request_scope_expansion`; `cwd` is
/// where a request file lands, and the worktree the attempt's end reads
/// it back from.
pub async fn open_session_listener(
    access: RunToolsAccess,
    (task, node_scope): (Option<Arc<TaskAccess>>, Option<Arc<NodeScopeAccess>>),
    cwd: PathBuf,
) -> std::io::Result<RunToolsSession> {
    let token = yunta_core::Secret::from(mint_token());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let shutdown = CancellationToken::new();
    let tool_stop = task
        .as_ref()
        .map_or_else(|| shutdown.child_token(), |t| t.cancel.child_token());
    let access = redacting(access, &token);
    let naming = access.naming;
    let rails = Arc::new(super::rail::SessionRails::default());
    let listed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let arrivals = Arc::new(Arrivals::default());
    let tools = SessionTools::new(
        access,
        (task, node_scope),
        cwd,
        tool_stop.clone(),
        Arc::clone(&rails),
        Arc::clone(&listed),
        Arc::clone(&arrivals),
    );
    let offered = super::catalog::offered(&tools);
    let server = watch_server(
        serve(listener, tools.clone(), &shutdown, token.expose()),
        tools,
    );
    Ok(RunToolsSession {
        endpoint: RunToolsEndpoint {
            url: format!("http://127.0.0.1:{port}/mcp"),
            token: token.clone(),
        },
        rail: yunta_core::rail::RailEndpoint {
            url: format!("http://127.0.0.1:{port}{}", yunta_core::rail::ROUTE),
            token,
        },
        rails,
        listed,
        arrivals,
        naming,
        offered,
        shutdown,
        tool_stop,
        server,
    })
}

/// The record that a session's run tools never reached it. The one
/// constructor of `NoRunTools`: a listener that never bound and a session
/// that never listed its tools both record it through here.
pub(crate) fn run_tools_unreachable(adapter: &AdapterId) -> EventPayload {
    EventPayload::Session(SessionEvent::CapabilityDegraded(
        CapabilityDegradedPayload::new(Capability::RunTools, adapter.clone(), Policy::NoRunTools),
    ))
}

/// `access` with a host whose log also takes `token` out of what it
/// records. Both endpoints of a session hold this one value, so the
/// redactor takes it in once.
fn redacting(access: RunToolsAccess, token: &yunta_core::Secret<String>) -> RunToolsAccess {
    let mut host: RunToolsHost = (*access.host).clone();
    host.redactor = host.redactor.extended([token.clone()]);
    RunToolsAccess {
        host: Arc::new(host),
        ..access
    }
}

/// Serves `tools` on `listener` until `shutdown`: the session's run
/// tools at `/mcp` and its rail beside them, both behind `token`. The
/// handle ends with the server, so an I/O error or a panic is visible to
/// the watcher that owns it.
fn serve(
    listener: tokio::net::TcpListener,
    tools: SessionTools,
    shutdown: &CancellationToken,
    token: &str,
) -> JoinHandle<std::io::Result<()>> {
    let gate = tools.clone();
    let rail = rail_routes(tools.clone());
    let service = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(transport_sessions()),
        StreamableHttpServerConfig::default().with_cancellation_token(shutdown.child_token()),
    );
    let router = behind_bearer(
        axum::Router::new()
            .nest_service("/mcp", service)
            .merge(rail),
        token,
        gate,
    );
    let serve_ct = shutdown.clone();
    tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { serve_ct.cancelled().await })
            .await
    })
}

/// The transport sessions one listener keeps, none of which is ever
/// closed for being quiet.
///
/// A transport session only hears something when a message passes
/// through it, and a tool that runs a task's criteria sends nothing
/// until it answers. Closed after a quiet spell, the session would drop
/// that answer while the client went on waiting for it. What the idle
/// limit is otherwise for — a session nobody will speak to again — the
/// listener already ends: it dies with the session attempt it serves.
fn transport_sessions() -> LocalSessionManager {
    let mut sessions = LocalSessionManager::default();
    sessions.session_config.keep_alive = None;
    sessions
}

/// The credential one session attempt is reachable by.
///
/// High entropy: 2 × 122 random bits, never logged.
fn mint_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Larger than any hook's call, so a refused request is read whole. A longer
/// body is cut off, and the refusal goes out all the same.
const REFUSED_BODY_BYTES: usize = 64 * 1024;

/// `router`, refusing with `401` every request that does not present
/// `token`. The first refusal is recorded once, under no session: a request
/// without the credential names none.
///
/// The gate wraps the whole router rather than the tool handlers, so a
/// request that carries no credential is answered before any session
/// state is touched — including the initialize that would otherwise open
/// a transport session of its own.
fn behind_bearer(router: axum::Router, token: &str, tools: SessionTools) -> axum::Router {
    let expected = yunta_core::Secret::from(format!("Bearer {token}"));
    let refused = Arc::new(AtomicBool::new(false));
    router.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let (expected, tools, refused) =
                (expected.clone(), tools.clone(), Arc::clone(&refused));
            async move {
                let presented = req
                    .headers()
                    .get(axum::http::header::AUTHORIZATION)
                    .map(axum::http::HeaderValue::as_bytes)
                    .unwrap_or_default();
                if presents_the_credential(presented, &expected) {
                    return next.run(req).await;
                }
                if !refused.swap(true, Ordering::Relaxed) {
                    tools
                        .failed(None, None, RailFailureCause::Unauthorized)
                        .await;
                }
                axum::body::to_bytes(req.into_body(), REFUSED_BODY_BYTES)
                    .await
                    // best-effort: a body that cannot be read leaves only the refusal to answer
                    .ok();
                StatusCode::UNAUTHORIZED.into_response()
            }
        },
    ))
}

/// Whether `presented` is the credential, compared in time that does
/// not depend on how much of it is right.
///
/// A `==` on two strings stops at the first differing byte, so a caller
/// that can time the answer learns how long a prefix it guessed and can
/// walk the whole credential out one byte at a time. The lengths are
/// compared first and in the clear, which says only how long the
/// credential is — a constant of this build, not a secret.
fn presents_the_credential(presented: &[u8], expected: &yunta_core::Secret<String>) -> bool {
    use subtle::ConstantTimeEq;
    let expected = expected.expose().as_bytes();
    presented.len() == expected.len() && bool::from(presented.ct_eq(expected))
}

#[cfg(test)]
mod quiet_session_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ServerCapabilities,
        ServerConfig,
    };
    use rmcp::service::{RequestContext, RunningService};
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::{ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt};
    use tokio::sync::Notify;

    /// A tool that sends nothing until the test lets it answer — the
    /// shape of a check running a suite.
    #[derive(Clone, Default)]
    struct Held {
        entered: Arc<AtomicBool>,
        release: Arc<Notify>,
    }

    impl ServerHandler for Held {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn call_tool(
            &self,
            _request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            self.entered.store(true, Ordering::SeqCst);
            self.release.notified().await;
            Ok(CallToolResult::success(vec![ContentBlock::text("done")]).into())
        }
    }

    /// A client connected to a server whose transport sessions are
    /// `sessions`, and whose one tool is `held`.
    async fn serve(
        sessions: Arc<LocalSessionManager>,
        held: Held,
    ) -> RunningService<RoleClient, ()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://127.0.0.1:{}/mcp",
            listener.local_addr().unwrap().port()
        );
        let service = StreamableHttpService::new(
            move || Ok(held.clone()),
            sessions,
            StreamableHttpServerConfig::default(),
        );
        tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
                .await
                .expect("the test server serves until the test ends");
        });
        let transport = StreamableHttpClientTransport::with_client(
            reqwest::Client::default(),
            StreamableHttpClientTransportConfig::with_uri(url),
        );
        ().serve(transport).await.unwrap()
    }

    /// Starts one call on `client`, and returns once `held` is running it.
    async fn call_held(
        client: Arc<RunningService<RoleClient, ()>>,
        held: &Held,
    ) -> tokio::task::JoinHandle<bool> {
        let call = tokio::spawn(async move {
            client
                .call_tool(CallToolRequestParams::new("held".to_string()))
                .await
                .is_ok()
        });
        let entered = held.entered.clone();
        yunta_testkit::wait_until_async(
            || {
                let entered = entered.clone();
                async move { entered.load(Ordering::SeqCst) }
            },
            || "the call never reached the tool".to_string(),
        )
        .await;
        call
    }

    #[tokio::test]
    async fn a_session_closed_for_being_quiet_drops_the_answer_of_a_call_still_running() {
        let mut closes_when_quiet = LocalSessionManager::default();
        closes_when_quiet.session_config.keep_alive = Some(Duration::from_millis(200));
        let sessions = Arc::new(closes_when_quiet);
        let held = Held::default();
        let client = Arc::new(serve(sessions.clone(), held.clone()).await);
        let call = call_held(client, &held).await;

        yunta_testkit::wait_until_async(
            || {
                let sessions = sessions.clone();
                async move { sessions.sessions.read().await.is_empty() }
            },
            || "the quiet session was never closed".to_string(),
        )
        .await;
        held.release.notify_one();

        let answered = tokio::time::timeout(Duration::from_secs(2), call).await;
        assert!(
            !matches!(answered, Ok(Ok(true))),
            "the tool answered after its session closed, and the answer went nowhere"
        );
    }

    #[tokio::test]
    async fn the_listener_s_sessions_are_never_closed_for_being_quiet() {
        assert_eq!(super::transport_sessions().session_config.keep_alive, None);
        let held = Held::default();
        let client = Arc::new(serve(Arc::new(super::transport_sessions()), held.clone()).await);
        let call = call_held(client, &held).await;
        held.release.notify_one();
        assert!(call.await.unwrap(), "a held call answers once it is let go");
    }
}

#[cfg(test)]
mod bearer_tests {
    use super::presents_the_credential;
    use yunta_core::Secret;

    /// The comparison is constant time, which no test can assert by
    /// timing. What a test can hold is the shape that makes it so: the
    /// expected value stays wrapped, and the bytes go through
    /// `subtle::ConstantTimeEq` rather than `==`. A rewrite back to
    /// `==` would not compile against a `Secret<String>` without first
    /// exposing it, which is the line this keeps visible.
    #[test]
    fn the_bearer_check_is_constant_time() {
        let expected = Secret::from("Bearer abcdef".to_string());

        assert!(presents_the_credential(b"Bearer abcdef", &expected));
        assert!(!presents_the_credential(b"Bearer abcdeg", &expected));
        assert!(
            !presents_the_credential(b"Bearer abcde", &expected),
            "a prefix is not the credential"
        );
        assert!(
            !presents_the_credential(b"Bearer abcdefg", &expected),
            "and neither is something longer that starts with it"
        );
        assert!(!presents_the_credential(b"", &expected));
    }
}
