//! `ScriptedTurn` implementation for `multi_turn_session` scripted sessions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use futures::StreamExt;
use tokio::sync::Notify;
use yunta_core::port::{
    AgentEvent, AgentOutcome, PolicyBroker, SessionOpenRequest, Turn, TurnRequest,
};
use yunta_core::{ModelName, Result, SessionId};

use super::scripted::{ScriptedCounters, TurnAction};

pub(super) struct ScriptedTurn {
    pub(super) emit_open: bool,
    pub(super) session_id: SessionId,
    pub(super) req: SessionOpenRequest,
    pub(super) broker: Arc<dyn PolicyBroker>,
    pub(super) turn_req: Option<TurnRequest>,
    pub(super) action: Option<TurnAction>,
    pub(super) hang_until_cancel: bool,
    pub(super) ignore_rpc_cancel: bool,
    pub(super) emit_cancelled_end_on_rpc_cancel: bool,
    pub(super) on_stream_start: Option<Arc<Notify>>,
    pub(super) rpc_cancelled: Arc<AtomicBool>,
    pub(super) cancel_notify: Arc<Notify>,
    pub(super) kill_notify: Arc<Notify>,
    pub(super) counters: Arc<ScriptedCounters>,
}

impl ScriptedTurn {
    fn post_cancel_stream(&self) -> BoxStream<'_, AgentEvent> {
        let counters = Arc::clone(&self.counters);
        let rpc_cancelled = Arc::clone(&self.rpc_cancelled);
        let cancel_notify = Arc::clone(&self.cancel_notify);
        let ignore_rpc_cancel = self.ignore_rpc_cancel;
        Box::pin(stream::once(async move {
            if ignore_rpc_cancel {
                futures::future::pending::<()>().await;
            } else {
                if !rpc_cancelled.load(Ordering::SeqCst) {
                    cancel_notify.notified().await;
                }
                tokio::task::yield_now().await;
                counters.call_order.lock().unwrap().push("turn_drained");
            }
            AgentEvent::Completed {
                result: AgentOutcome {
                    summary: "cancelled".to_string(),
                },
            }
        }))
    }
}

#[async_trait]
impl Turn for ScriptedTurn {
    fn events(&mut self) -> BoxStream<'_, AgentEvent> {
        if self.emit_cancelled_end_on_rpc_cancel && self.action.is_none() {
            return self.post_cancel_stream();
        }
        let emit_open = self.emit_open;
        self.emit_open = false;
        let session_id = self.session_id.clone();
        let req = self.req.clone();
        let broker = Arc::clone(&self.broker);
        let turn_req = self.turn_req.take();
        let action = self.action.take();
        let hang = self.hang_until_cancel;
        let on_start = self.on_stream_start.take();
        let cancel_notify = Arc::clone(&self.cancel_notify);
        let kill_notify = Arc::clone(&self.kill_notify);

        let open_events = emit_open.then(|| AgentEvent::SessionOpened {
            session_id,
            model: Some(ModelName::from_static("mock-model")),
            fence: None,
        });
        let action_stream = stream::once(async move {
            if let Some(notify) = on_start {
                notify.notify_one();
            }
            if hang {
                tokio::select! {
                    _ = cancel_notify.notified() => {}
                    _ = kill_notify.notified() => {}
                }
                return stream::iter(Vec::new());
            }
            let mut events = Vec::new();
            if let (Some(turn_req), Some(action)) = (turn_req, action) {
                events.extend(action(req, turn_req, broker).await);
            }
            stream::iter(events)
        })
        .flatten();
        Box::pin(stream::iter(open_events).chain(action_stream))
    }

    async fn cancel(&mut self) -> Result<()> {
        self.counters.turn_cancels.fetch_add(1, Ordering::SeqCst);
        self.counters.call_order.lock().unwrap().push("turn_cancel");
        self.rpc_cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        Ok(())
    }
}
