//! Codex App Server startup handshake (`initialize`, `initialized`,
//! `skills/extraRoots/set`, `thread/start`, and `thread/resume`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use yunta_core::port::{PolicyBroker, SessionOpenRequest};
use yunta_core::{AdapterError, Capabilities, ModelName, ProviderId, Result, SessionId};

use crate::driver::policy::OsConfinement;

use super::handlers::HandlerCtx;
use super::router::RouterState;
use super::wire::{
    initialize_params, notification_line_bare, parse_thread_response, request_line,
    skills_extra_roots_params, thread_params, RpcError, ERR_METHOD_NOT_FOUND,
};

/// Maximum time to wait for Codex App Server startup RPCs (`initialize`,
/// `skills/extraRoots/set`, `thread/start`, or `thread/resume`).
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Mode used when opening a Codex App Server session.
pub(super) enum OpenMode<'a> {
    New,
    Resume(&'a SessionId),
}

pub(super) struct HandshakeResult {
    pub session_id: SessionId,
    pub capabilities: Capabilities,
    pub model: Option<ModelName>,
    pub handler_ctx: Arc<HandlerCtx>,
}

pub(super) struct RpcClient<'a> {
    pub id: &'a ProviderId,
    pub stdin_tx: &'a mpsc::UnboundedSender<String>,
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
                "Codex app-server closed stdin before `{method}` could be sent"
            )));
        }
        match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(rpc_err))) => Err(RpcCallError::Rpc(rpc_err)),
            Ok(Err(_)) => Err(RpcCallError::Transport(format!(
                "Codex app-server exited before answering `{method}`"
            ))),
            Err(_) => {
                let mut guard = self
                    .router_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.pending_rpcs.remove(&rpc_id);
                Err(RpcCallError::Transport(format!(
                    "Codex `{method}` timed out after {}s",
                    RPC_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

pub(super) async fn establish_session(
    rpc: RpcClient<'_>,
    req: &SessionOpenRequest,
    minimum: Capabilities,
    broker: &Arc<dyn PolicyBroker>,
    mode: &OpenMode<'_>,
    os: OsConfinement,
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
) -> Result<HandshakeResult> {
    rpc.call("initialize", initialize_params())
        .await
        .map_err(|e| rpc_to_adapter(rpc.id, "initialize", e))?;

    if rpc
        .stdin_tx
        .send(notification_line_bare("initialized"))
        .is_err()
    {
        return Err(AdapterError::Adapter {
            adapter: rpc.id.clone(),
            message: "Codex app-server closed stdin before `initialized` could be sent".to_string(),
        });
    }

    if minimum.skills && !req.skills.is_empty() {
        register_extra_skill_roots(&rpc, req).await?;
    }

    let (method, resume_id) = match mode {
        OpenMode::New => ("thread/start", None),
        OpenMode::Resume(sid) => ("thread/resume", Some(*sid)),
    };
    let params = thread_params(rpc.id, req, resume_id, os)?;
    let result = rpc
        .call(method, params)
        .await
        .map_err(|e| rpc_to_adapter(rpc.id, method, e))?;
    let (session_id, model) = parse_thread_response(rpc.id, method, &result)?;

    let handler_ctx = Arc::new(HandlerCtx::new(
        session_id.clone(),
        req.cwd.clone(),
        req.confinement.clone(),
        Arc::clone(broker),
    ));
    // best-effort: handler context slot is populated once during session handshake
    let _ = handler_ctx_slot.set(Arc::clone(&handler_ctx));

    Ok(HandshakeResult {
        session_id,
        capabilities: minimum,
        model,
        handler_ctx,
    })
}

async fn register_extra_skill_roots(rpc: &RpcClient<'_>, req: &SessionOpenRequest) -> Result<()> {
    match rpc
        .call("skills/extraRoots/set", skills_extra_roots_params(req))
        .await
    {
        Ok(_) => Ok(()),
        Err(RpcCallError::Rpc(RpcError {
            code: ERR_METHOD_NOT_FOUND,
            ..
        })) => {
            tracing::debug!(
                provider = %rpc.id,
                "codex app-server does not implement `skills/extraRoots/set`; continuing with MCP skill resources"
            );
            Ok(())
        }
        Err(other) => Err(rpc_to_adapter(rpc.id, "skills/extraRoots/set", other)),
    }
}

enum RpcCallError {
    Rpc(RpcError),
    Transport(String),
}

fn rpc_to_adapter(id: &ProviderId, method: &str, err: RpcCallError) -> AdapterError {
    let message = match err {
        RpcCallError::Rpc(e) => format!("Codex `{method}` error ({}): {}", e.code, e.message),
        RpcCallError::Transport(msg) => msg,
    };
    AdapterError::Adapter {
        adapter: id.clone(),
        message,
    }
}
