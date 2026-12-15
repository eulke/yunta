//! WebSocket session handler for live browser and remote client subscriptions
//! (`/ws`), built on `axum::extract::ws` (`tokio-tungstenite`) and reusing the
//! same JSON-RPC 2.0 `initialize`/`subscribe`/`unsubscribe` protocol and live
//! push fan-out as the local Unix socket transport.

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast;
use yunta_domain::event::Surface;
use yunta_protocol::methods::{InitializeParams, SubscribeParams};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};
use yunta_protocol::views::SubscriptionEvent;

use crate::auth::{AuthContext, WebSocketSessionGuard};
use crate::maintenance::DaemonService;

/// Maximum accepted WebSocket payload length per message (4 MiB).
pub const MAX_WS_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Runs an authenticated bidirectional JSON-RPC 2.0 + live push WebSocket session
/// until client close or daemon shutdown.
pub async fn serve_axum_ws(
    socket: WebSocket,
    service: Arc<DaemonService>,
    auth: AuthContext,
    _session_guard: Option<WebSocketSessionGuard>,
) {
    // Active client accounting is already tracked for the entire connection by `TrackingAcceptor`.
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut conn_shutdown = service.subscribe_shutdown();
    let mut notif_rx = service.subscribe_notifications();
    let mut voice_rx = service.subscribe_voice();
    let mut subscribed: HashSet<String> = HashSet::new();
    let mut surface = Surface::Web;

    loop {
        if service.is_shutting_down() {
            // best-effort: notify client cleanly on daemon shutdown.
            let _ = ws_tx.send(Message::Close(None)).await;
            break;
        }
        tokio::select! {
            biased;
            _ = conn_shutdown.recv() => {
                // best-effort: notify client cleanly on daemon shutdown.
                let _ = ws_tx.send(Message::Close(None)).await;
                break;
            }
            incoming = ws_rx.next() => {
                let Some(frame_res) = incoming else {
                    break;
                };
                let msg = match frame_res {
                    Ok(m) => m,
                    Err(_) => {
                        // best-effort: send close frame on WebSocket protocol violation.
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                };
                match msg {
                    Message::Close(_) => {
                        // best-effort: echo RFC 6455 close frame.
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                    Message::Ping(payload) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Text(text) => {
                        let trimmed = text.as_str().trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let mut post_subscribe: Option<SubscribeParams> = None;
                        let resp = match parse_frame(trimmed.as_bytes()) {
                            Ok(RpcFrame::Request(req)) => {
                                let pending_init = (req.method == "initialize")
                                    .then(|| serde_json::from_value::<InitializeParams>(req.params.clone()).ok())
                                    .flatten();
                                let pending_sub = (req.method == "subscribe")
                                    .then(|| serde_json::from_value::<SubscribeParams>(req.params.clone()).ok())
                                    .flatten();
                                let pending_unsub = (req.method == "unsubscribe")
                                    .then(|| serde_json::from_value::<SubscribeParams>(req.params.clone()).ok())
                                    .flatten();
                                let call_surface = pending_init.as_ref().map_or(surface, |i| i.surface);
                                let resp = service.handle_with_auth(req, call_surface, &auth).await;
                                if resp.error.is_none() {
                                    if let Some(init) = pending_init {
                                        surface = init.surface;
                                    }
                                    if let Some(sub) = pending_sub {
                                        subscribed.insert(sub.topic.clone());
                                        post_subscribe = Some(sub);
                                    }
                                    if let Some(unsub) = pending_unsub {
                                        subscribed.remove(&unsub.topic);
                                    }
                                }
                                resp
                            }
                            Ok(_) => continue,
                            Err(err) => RpcResponse::err(RpcId::Null, err),
                        };
                        let encoded = serde_json::to_string(&resp).unwrap_or_default();
                        if ws_tx.send(Message::Text(encoded.into())).await.is_err() {
                            break;
                        }
                        if let Some(sub) = post_subscribe {
                            let initial = service.build_initial_subscription_frames(&auth, &sub);
                            for notif in initial {
                                let raw = serde_json::to_string(&notif).unwrap_or_default();
                                if ws_tx.send(Message::Text(raw.into())).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Message::Binary(_) => {
                        // best-effort: close on unsupported binary WebSocket frames.
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            pushed = notif_rx.recv() => {
                match pushed {
                    Ok(notif) => {
                        if let Some(filtered) =
                            service.filter_notification_for_auth(&auth, &subscribed, notif)
                        {
                            let raw = serde_json::to_string(&filtered).unwrap_or_default();
                            if ws_tx.send(Message::Text(raw.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if !subscribed.is_empty() {
                            let resync = SubscriptionEvent::ResyncRequired {
                                topic: "*".to_string(),
                                reason: "broadcast_lagged".to_string(),
                            }
                            .into_notification();
                            let raw = serde_json::to_string(&resync).unwrap_or_default();
                            if ws_tx.send(Message::Text(raw.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            voice_pushed = voice_rx.recv() => {
                match voice_pushed {
                    Ok(notif) => {
                        if let Some(filtered) =
                            service.filter_notification_for_auth(&auth, &subscribed, notif)
                        {
                            let raw = serde_json::to_string(&filtered).unwrap_or_default();
                            if ws_tx.send(Message::Text(raw.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}
