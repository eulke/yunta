//! ACP startup handshake (`initialize`, `session/new`, `session/load`, `session/resume`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;
use yunta_core::port::session::SessionEnv;
use yunta_core::port::{PolicyBroker, SessionOpenRequest};
use yunta_core::{
    AdapterError, Capabilities, Capability, ModelName, ProviderId, Result, SessionId,
};

use crate::driver::policy::OsConfinement;

use super::handlers::HandlerCtx;
use super::router::{RouterState, WriterTx};
use super::wire::{
    extract_model, init_v1_params, init_v2_params, mcp_servers_value, parse_init_result,
    request_line, NegotiatedInit, RpcError, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
    ERR_UNSUPPORTED_VERSION,
};

/// Maximum time to wait for ACP startup RPCs (`initialize`, `session/new`,
/// `session/load`, or `session/resume`).
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Client version sent in ACP `initialize` handshakes.
const CLIENT_VERSION: &str = "0.0.8";

/// Mode used when opening an [`AcpSession`](super::session::AcpSession).
pub(super) enum OpenMode<'a> {
    New,
    Load(&'a SessionId),
    Resume(&'a SessionId),
}

pub(super) struct HandshakeResult {
    pub session_id: SessionId,
    pub negotiated: Capabilities,
    pub model: Option<ModelName>,
    pub handler_ctx: Arc<HandlerCtx>,
}

pub(super) struct RpcClient<'a> {
    pub id: &'a ProviderId,
    pub stdin_tx: &'a WriterTx,
    pub router_state: &'a Arc<Mutex<RouterState>>,
    pub next_id: &'a AtomicU64,
}

impl RpcClient<'_> {
    async fn call(&self, method: &str, params: Value) -> std::result::Result<Value, RpcCallError> {
        let rpc_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .router_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.stdout_closed {
                return Err(RpcCallError::Transport(format!(
                    "ACP stdout closed before `{method}` could be sent"
                )));
            }
            guard.pending_rpcs.insert(rpc_id, tx);
        }
        let line = request_line(rpc_id, method, params);
        if self.stdin_tx.send(line).is_err() {
            let mut guard = self
                .router_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.pending_rpcs.remove(&rpc_id);
            return Err(RpcCallError::Transport(format!(
                "ACP process closed stdin before `{method}` could be sent"
            )));
        }
        match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => Err(RpcCallError::Rpc(rpc_err)),
            Ok(Err(_)) => Err(RpcCallError::Transport(format!(
                "ACP process exited before answering `{method}`"
            ))),
            Err(_) => {
                let mut guard = self
                    .router_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.pending_rpcs.remove(&rpc_id);
                Err(RpcCallError::Transport(format!(
                    "ACP `{method}` timed out after {}s",
                    RPC_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

struct SessionContext<'a> {
    req: &'a SessionOpenRequest,
    env: &'a SessionEnv,
    broker: &'a Arc<dyn PolicyBroker>,
    slot: &'a Arc<OnceLock<Arc<HandlerCtx>>>,
    cwd_str: &'a str,
    mcp: &'a Value,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn establish_session(
    rpc: RpcClient<'_>,
    req: &SessionOpenRequest,
    env: &SessionEnv,
    minimum: Capabilities,
    os: OsConfinement,
    broker: &Arc<dyn PolicyBroker>,
    mode: &OpenMode<'_>,
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
) -> Result<HandshakeResult> {
    let mut init = negotiate_initialize(&rpc, minimum).await?;
    if !req.confinement.network && !os.network {
        init.capabilities.network_isolation = false;
    }
    let mcp = mcp_servers_value(req.run_tools_endpoint.as_ref(), init.capabilities.run_tools);
    let cwd_str = req.cwd.display().to_string();
    let sctx = SessionContext {
        req,
        env,
        broker,
        slot: handler_ctx_slot,
        cwd_str: &cwd_str,
        mcp: &mcp,
    };

    let (session_id, model) = match mode {
        OpenMode::New => return open_new_session(&rpc, &sctx, init).await,
        OpenMode::Load(sid) => load_existing_session(&rpc, sid, &sctx, &init).await?,
        OpenMode::Resume(sid) => resume_existing_session(&rpc, sid, &sctx, &init).await?,
    };

    let handler_ctx = handler_ctx_slot
        .get()
        .cloned()
        .unwrap_or_else(|| build_handler_ctx(&session_id, req, env, broker));
    Ok(HandshakeResult {
        session_id,
        negotiated: init.capabilities,
        model,
        handler_ctx,
    })
}

async fn load_existing_session(
    rpc: &RpcClient<'_>,
    sid: &SessionId,
    sctx: &SessionContext<'_>,
    init: &NegotiatedInit,
) -> Result<(SessionId, Option<ModelName>)> {
    if !init.load_session {
        return Err(AdapterError::Unsupported {
            adapter: rpc.id.clone(),
            what: Capability::ResumeSession,
        });
    }
    bind_handler_ctx(sid, sctx.req, sctx.env, sctx.broker, sctx.slot);
    let result = rpc
        .call(
            "session/load",
            json!({ "sessionId": sid.as_str(), "cwd": sctx.cwd_str, "mcpServers": sctx.mcp }),
        )
        .await
        .map_err(|e| rpc_to_adapter(rpc.id, "session/load", e))?;
    Ok((sid.clone(), extract_model(&result)))
}

async fn resume_existing_session(
    rpc: &RpcClient<'_>,
    sid: &SessionId,
    sctx: &SessionContext<'_>,
    init: &NegotiatedInit,
) -> Result<(SessionId, Option<ModelName>)> {
    if !init.capabilities.resume_session {
        return Err(AdapterError::Unsupported {
            adapter: rpc.id.clone(),
            what: Capability::ResumeSession,
        });
    }
    bind_handler_ctx(sid, sctx.req, sctx.env, sctx.broker, sctx.slot);
    let result = try_resume_or_load(rpc, sid, sctx.cwd_str, sctx.mcp, init).await?;
    Ok((sid.clone(), extract_model(&result)))
}

async fn open_new_session(
    rpc: &RpcClient<'_>,
    sctx: &SessionContext<'_>,
    init: NegotiatedInit,
) -> Result<HandshakeResult> {
    let result = rpc
        .call(
            "session/new",
            json!({ "cwd": sctx.cwd_str, "mcpServers": sctx.mcp }),
        )
        .await
        .map_err(|e| rpc_to_adapter(rpc.id, "session/new", e))?;
    let sid_str = result
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| AdapterError::Adapter {
            adapter: rpc.id.clone(),
            message: "ACP `session/new` response omitted `sessionId`".to_string(),
        })?;
    let session_id = sid_str
        .parse::<SessionId>()
        .map_err(|e| AdapterError::Adapter {
            adapter: rpc.id.clone(),
            message: format!("invalid ACP `sessionId`: {e}"),
        })?;
    let handler_ctx = bind_handler_ctx(&session_id, sctx.req, sctx.env, sctx.broker, sctx.slot);
    Ok(HandshakeResult {
        session_id,
        negotiated: init.capabilities,
        model: extract_model(&result),
        handler_ctx,
    })
}

fn bind_handler_ctx(
    sid: &SessionId,
    req: &SessionOpenRequest,
    env: &SessionEnv,
    broker: &Arc<dyn PolicyBroker>,
    slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
) -> Arc<HandlerCtx> {
    let ctx = build_handler_ctx(sid, req, env, broker);
    // best-effort: handler context slot is populated once during session handshake
    let _ = slot.set(Arc::clone(&ctx));
    ctx
}

async fn try_resume_or_load(
    rpc: &RpcClient<'_>,
    sid: &SessionId,
    cwd_str: &str,
    mcp: &Value,
    init: &NegotiatedInit,
) -> Result<Value> {
    let params = json!({ "sessionId": sid.as_str(), "cwd": cwd_str, "mcpServers": mcp });
    if init.session_resume {
        match rpc.call("session/resume", params.clone()).await {
            Ok(val) => return Ok(val),
            Err(RpcCallError::Rpc(RpcError {
                code: ERR_METHOD_NOT_FOUND,
                ..
            })) => {}
            Err(other) => return Err(rpc_to_adapter(rpc.id, "session/resume", other)),
        }
    }
    if init.load_session {
        return rpc.call("session/load", params).await.map_err(|e| match e {
            RpcCallError::Rpc(RpcError {
                code: ERR_METHOD_NOT_FOUND,
                ..
            }) => AdapterError::Unsupported {
                adapter: rpc.id.clone(),
                what: Capability::ResumeSession,
            },
            other => rpc_to_adapter(rpc.id, "session/load", other),
        });
    }
    Err(AdapterError::Unsupported {
        adapter: rpc.id.clone(),
        what: Capability::ResumeSession,
    })
}

async fn negotiate_initialize(
    rpc: &RpcClient<'_>,
    minimum: Capabilities,
) -> Result<NegotiatedInit> {
    let v2 = rpc.call("initialize", init_v2_params(CLIENT_VERSION)).await;
    let raw = match v2 {
        Ok(result) => result,
        Err(RpcCallError::Rpc(RpcError { code, .. }))
            if code == ERR_UNSUPPORTED_VERSION || code == ERR_INVALID_PARAMS =>
        {
            rpc.call("initialize", init_v1_params(CLIENT_VERSION))
                .await
                .map_err(|e| rpc_to_adapter(rpc.id, "initialize", e))?
        }
        Err(err) => return Err(rpc_to_adapter(rpc.id, "initialize", err)),
    };
    parse_init_result(&raw, minimum).map_err(|message| AdapterError::Adapter {
        adapter: rpc.id.clone(),
        message,
    })
}

enum RpcCallError {
    Rpc(RpcError),
    Transport(String),
}

fn rpc_to_adapter(id: &ProviderId, method: &str, err: RpcCallError) -> AdapterError {
    let message = match err {
        RpcCallError::Rpc(e) => format!("ACP `{method}` error ({}): {}", e.code, e.message),
        RpcCallError::Transport(msg) => msg,
    };
    AdapterError::Adapter {
        adapter: id.clone(),
        message,
    }
}

fn build_handler_ctx(
    session_id: &SessionId,
    req: &SessionOpenRequest,
    env: &SessionEnv,
    broker: &Arc<dyn PolicyBroker>,
) -> Arc<HandlerCtx> {
    let mut readable_roots = req.skills.clone();
    if let Some(dir) = &req.artifact_dir {
        readable_roots.push(dir.clone());
    }
    Arc::new(HandlerCtx::new(
        session_id.clone(),
        req.cwd.clone(),
        env.clone(),
        req.mark.clone(),
        req.confinement.clone(),
        req.search_path.clone(),
        readable_roots,
        Arc::clone(broker),
    ))
}
