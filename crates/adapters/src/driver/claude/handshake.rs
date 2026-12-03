//! Claude control-protocol startup handshake (`initialize`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use yunta_core::port::{PolicyBroker, SessionOpenRequest};
use yunta_core::{AdapterError, Capabilities, ProviderId, Result, SessionId};

use super::handlers::HandlerCtx;
use super::router::RouterState;
use super::wire::{initialize_line, ControlError};
use crate::driver::policy::OsConfinement;

/// Maximum time to wait for Claude's `initialize` control response.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Mode used when opening a Claude session.
pub(super) enum OpenMode<'a> {
    New,
    Resume(&'a SessionId),
}

pub(super) struct HandshakeResult {
    pub capabilities: Capabilities,
    pub handler_ctx: Arc<HandlerCtx>,
}

pub(super) struct ControlClient<'a> {
    pub id: &'a ProviderId,
    pub stdin_tx: &'a mpsc::UnboundedSender<String>,
    pub router_state: &'a Arc<Mutex<RouterState>>,
    pub next_id: &'a AtomicU64,
}

impl ControlClient<'_> {
    async fn call_initialize(&self) -> std::result::Result<Value, ControlCallError> {
        let req_num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("req-{req_num}");
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .router_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.pending_controls.insert(request_id.clone(), tx);
        }
        let line = initialize_line(&request_id);
        if self.stdin_tx.send(line).is_err() {
            let mut guard = self
                .router_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.pending_controls.remove(&request_id);
            return Err(ControlCallError::Transport(
                "Claude closed stdin before `initialize` could be sent".to_string(),
            ));
        }
        match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(err))) => Err(ControlCallError::Control(err)),
            Ok(Err(_)) => Err(ControlCallError::Transport(
                "Claude exited before answering `initialize`".to_string(),
            )),
            Err(_) => {
                let mut guard = self
                    .router_state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.pending_controls.remove(&request_id);
                Err(ControlCallError::Transport(format!(
                    "Claude `initialize` timed out after {}s",
                    RPC_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

pub(super) async fn establish_session(
    client: ControlClient<'_>,
    req: &SessionOpenRequest,
    minimum: Capabilities,
    os: OsConfinement,
    broker: &Arc<dyn PolicyBroker>,
    mode: &OpenMode<'_>,
    handler_ctx_slot: &Arc<OnceLock<Arc<HandlerCtx>>>,
) -> Result<HandshakeResult> {
    let _init_resp = client
        .call_initialize()
        .await
        .map_err(|e| call_to_adapter(client.id, "initialize", e))?;

    let initial_id = match mode {
        OpenMode::New => None,
        OpenMode::Resume(sid) => Some((*sid).clone()),
    };
    let handler_ctx = Arc::new(HandlerCtx::new(
        initial_id,
        req.cwd.clone(),
        req.confinement.clone(),
        Arc::clone(broker),
    ));
    // best-effort: handler context slot is populated once during session handshake
    let _ = handler_ctx_slot.set(Arc::clone(&handler_ctx));

    let mut capabilities = minimum;
    if !req.confinement.network && !os.network {
        capabilities.network_isolation = false;
    }

    Ok(HandshakeResult {
        capabilities,
        handler_ctx,
    })
}

enum ControlCallError {
    Control(ControlError),
    Transport(String),
}

fn call_to_adapter(id: &ProviderId, subtype: &str, err: ControlCallError) -> AdapterError {
    let message = match err {
        ControlCallError::Control(e) => match e.code {
            Some(code) => format!("Claude `{subtype}` error ({code}): {}", e.message),
            None => format!("Claude `{subtype}` error: {}", e.message),
        },
        ControlCallError::Transport(msg) => msg,
    };
    AdapterError::Adapter {
        adapter: id.clone(),
        message,
    }
}
