use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use serde_json::json;
use tokio::sync::mpsc;
use yunta_core::port::{AgentEvent, Turn};
use yunta_core::{Result, SessionId};

use super::router::RouterState;
use super::wire::request_line;

pub(super) struct CodexAppServerTurn {
    pub rx: Option<mpsc::UnboundedReceiver<AgentEvent>>,
    pub stdin_tx: Option<mpsc::UnboundedSender<String>>,
    pub session_id: SessionId,
    pub router_state: Arc<Mutex<RouterState>>,
    pub next_id: Arc<AtomicU64>,
}

#[async_trait]
impl Turn for CodexAppServerTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        match self.rx.take() {
            Some(rx) => Box::pin(stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|ev| (ev, rx))
            })),
            None => Box::pin(stream::empty()),
        }
    }

    async fn cancel(&mut self) -> Result<()> {
        let Some(tx) = &self.stdin_tx else {
            return Ok(());
        };
        let turn_id = {
            let mut state = self
                .router_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(turn) = state.active_turn.as_mut() else {
                return Ok(());
            };
            match turn.turn_id.clone() {
                Some(id) => Some(id),
                None => {
                    turn.pending_cancel = true;
                    None
                }
            }
        };
        if let Some(turn_id) = turn_id {
            let rpc_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let line = request_line(
                rpc_id,
                "turn/interrupt",
                json!({
                    "threadId": self.session_id.as_str(),
                    "turnId": turn_id,
                }),
            );
            // best-effort: child stdin may already be closed before cancellation
            let _ = tx.send(line);
        }
        Ok(())
    }
}
