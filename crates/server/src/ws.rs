//! WebSocket session handler for live browser and remote client subscriptions
//! (`/ws`), built on `axum::extract::ws` (`tokio-tungstenite`) and reusing the
//! same JSON-RPC 2.0 `initialize`/`subscribe`/`unsubscribe` protocol and live
//! push fan-out as the local Unix socket transport.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast;
use yunta_domain::event::Surface;
use yunta_protocol::methods::{InitializeParams, SubscribeParams};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcResponse};
use yunta_protocol::views::SubscriptionEvent;

use crate::auth::{AuthContext, WebSocketSessionGuard};
use crate::maintenance::DaemonService;
use crate::requests::{changes_its_connection, Requests};

/// Maximum accepted WebSocket payload length per message (4 MiB).
pub const MAX_WS_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

/// RFC 6455 close code indicating session policy/authentication revocation (`1008 Policy Violation`).
const WS_CLOSE_POLICY_VIOLATION: u16 = 1008;

/// Minimum interval (in milliseconds) between background WebSocket session liveness checks (`1 s`).
const MIN_WS_SESSION_CHECK_MS: i64 = 1_000;

/// Maximum interval (in milliseconds) between background WebSocket session liveness checks (`30 s`).
const MAX_WS_SESSION_CHECK_MS: i64 = 30_000;

/// Fraction divisor (`1/2` of idle timeout) used to schedule periodic session keepalive ticks.
const WS_SESSION_CHECK_DIVISOR: i64 = 2;

/// Runs an authenticated bidirectional JSON-RPC 2.0 + live push WebSocket session
/// until client close, session revocation/expiry, or daemon shutdown.
pub async fn serve_axum_ws(
    socket: WebSocket,
    service: Arc<DaemonService>,
    auth: AuthContext,
    session_guard: Option<WebSocketSessionGuard>,
) {
    // Active client accounting is already tracked for the entire connection by `TrackingAcceptor`.
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut conn_shutdown = service.subscribe_shutdown();
    let mut notif_rx = service.subscribe_notifications();
    let mut voice_rx = service.subscribe_voice();
    let mut revoked_rx = service.web_sessions().subscribe_revocations();
    let check_ms = (service.web_sessions().idle_timeout_ms() / WS_SESSION_CHECK_DIVISOR)
        .clamp(MIN_WS_SESSION_CHECK_MS, MAX_WS_SESSION_CHECK_MS);
    let mut session_check = tokio::time::interval(Duration::from_millis(
        u64::try_from(check_ms).unwrap_or(1_000),
    ));
    session_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    session_check.tick().await;
    let mut subscribed: HashSet<String> = HashSet::new();
    let mut surface = Surface::Web;
    let mut requests = Requests::default();

    let close_policy = |reason: &'static str| {
        Message::Close(Some(CloseFrame {
            code: WS_CLOSE_POLICY_VIOLATION,
            reason: reason.into(),
        }))
    };

    // Re-validate cookie-backed sessions after subscribing to `revoked_rx` so a revocation
    // arriving between HTTP upgrade authentication and `serve_axum_ws` entry cannot slip
    // through until the first periodic tick.
    if let Some(ref guard) = session_guard {
        let now_ms = jiff::Timestamp::now().as_millisecond();
        if !matches!(
            service
                .web_sessions()
                .validate_and_touch_hash(guard.session_hash(), now_ms),
            Ok(true)
        ) {
            // best-effort: close WebSocket immediately if session was revoked during upgrade.
            let _ = ws_tx.send(close_policy("session expired or revoked")).await;
            return;
        }
    }

    loop {
        if service.is_shutting_down() {
            answer_and_close(requests, &mut ws_tx).await;
            break;
        }
        tokio::select! {
            biased;
            _ = conn_shutdown.recv() => {
                answer_and_close(requests, &mut ws_tx).await;
                break;
            }
            revoked = revoked_rx.recv(), if session_guard.is_some() => {
                let Some(ref guard) = session_guard else {
                    continue;
                };
                let should_close = match revoked {
                    Ok(hash) => hash == guard.session_hash(),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let now_ms = jiff::Timestamp::now().as_millisecond();
                        !matches!(
                            service.web_sessions().validate_and_touch_hash(guard.session_hash(), now_ms),
                            Ok(true)
                        )
                    }
                    Err(broadcast::error::RecvError::Closed) => true,
                };
                if should_close {
                    // best-effort: notify client that its web session was revoked.
                    let _ = ws_tx.send(close_policy("session revoked")).await;
                    break;
                }
            }
            _ = session_check.tick(), if session_guard.is_some() => {
                if let Some(ref guard) = session_guard {
                    let now_ms = jiff::Timestamp::now().as_millisecond();
                    if !matches!(
                        service.web_sessions().validate_and_touch_hash(guard.session_hash(), now_ms),
                        Ok(true)
                    ) {
                        // best-effort: close WebSocket when durable web session expired or was revoked.
                        let _ = ws_tx.send(close_policy("session expired or revoked")).await;
                        break;
                    }
                }
            }
            Some(answer) = requests.next_answer() => {
                let encoded = serde_json::to_string(&answer).unwrap_or_default();
                if ws_tx.send(Message::Text(encoded.into())).await.is_err() {
                    break;
                }
            }
            incoming = ws_rx.next(), if requests.has_room() => {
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
                        if let Some(ref guard) = session_guard {
                            let now_ms = jiff::Timestamp::now().as_millisecond();
                            if !matches!(
                                service
                                    .web_sessions()
                                    .validate_and_touch_hash(guard.session_hash(), now_ms),
                                Ok(true)
                            ) {
                                // best-effort: refuse RPC and close WebSocket after session revocation or expiry.
                                let _ = ws_tx.send(close_policy("session expired or revoked")).await;
                                break;
                            }
                        }
                        let trimmed = text.as_str().trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let mut post_subscribe: Option<SubscribeParams> = None;
                        let resp = match parse_frame(trimmed.as_bytes()) {
                            Ok(RpcFrame::Request(req)) if !changes_its_connection(&req.method) => {
                                let (service, auth) = (Arc::clone(&service), auth.clone());
                                requests.start(req.id.clone(), async move {
                                    service.handle_with_auth(req, surface, &auth).await
                                });
                                continue;
                            }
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
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if subscribed.iter().any(|topic| topic.ends_with("/voice")) {
                            let resync = crate::dispatch::voice_resync();
                            let raw = serde_json::to_string(&resync).unwrap_or_default();
                            if ws_tx.send(Message::Text(raw.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Answers what was asked before the daemon began to stop, and tells the client that it goes.
async fn answer_and_close(mut requests: Requests, ws_tx: &mut SplitSink<WebSocket, Message>) {
    while let Some(answer) = requests.next_answer().await {
        let encoded = serde_json::to_string(&answer).unwrap_or_default();
        // best-effort: whoever hung up hears no answer.
        let _ = ws_tx.send(Message::Text(encoded.into())).await;
    }
    // best-effort: notify client cleanly on daemon shutdown.
    let _ = ws_tx.send(Message::Close(None)).await;
}
