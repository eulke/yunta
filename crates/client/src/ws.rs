//! Cross-platform authenticated WebSocket (`wss://` / `ws://`) push subscription client
//! over TLS 1.3 (`rustls` + `aws-lc-rs`) with optional custom CA / mTLS, jittered `backon`
//! reconnect, and automatic topic re-subscription with `since_revision` catch-up.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use futures_util::{SinkExt, StreamExt};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{de::DeserializeOwned, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::Connector;
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{InitializeResult, SubscribeParams, SubscribeResult};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcNotification, RpcRequest};
use yunta_protocol::views::{RunViewSurface, SubscriptionEvent};

use crate::core::ClientCore;
use crate::http::{load_env_pem, normalize_base_url, surface_wire_name, ClientCaBundle};

/// Broadcast channel buffer capacity for incoming remote server push notifications.
const NOTIFICATION_BUFFER_CAP: usize = 256;

/// Bounded command channel capacity for outgoing JSON-RPC requests on one WSS connection.
const OUTBOUND_BUFFER_CAP: usize = 128;

/// Timeout in seconds waiting for the remote server to reply to a single RPC over WSS.
const RPC_TIMEOUT_SECS: u64 = 30;

/// Minimum jittered reconnect delay in milliseconds after a remote WSS disconnect.
const RECONNECT_MIN_DELAY_MS: u64 = 250;

/// Maximum jittered reconnect delay in milliseconds during sustained remote outages.
const RECONNECT_MAX_DELAY_MS: u64 = 15_000;

struct OutboundCall {
    req: RpcRequest,
    reply: oneshot::Sender<Result<serde_json::Value, ProtocolError>>,
}

struct WssShared {
    ws_url: String,
    bearer_token: String,
    surface_header: &'static str,
    tls_connector: Option<Connector>,
    core: Mutex<ClientCore>,
    /// Tracks active subscribed topics and the highest observed revision for `run:<id>` catch-up.
    subscribed_topics: Mutex<BTreeMap<String, Option<u64>>>,
    /// Tracks highest observed revision per topic even when frames arrive before `subscribe()` returns.
    observed_revisions: Mutex<HashMap<String, u64>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
    closed: AtomicBool,
    connected: AtomicBool,
    connected_tx: watch::Sender<bool>,
}

/// Authenticated remote WebSocket client delivering the same live push notification
/// stream (`SubscriptionEvent`) over `wss://` (TLS 1.3 + optional mTLS) as local Unix sockets.
#[derive(Clone)]
pub struct WssClient {
    shared: Arc<WssShared>,
    outbound_tx: mpsc::Sender<OutboundCall>,
    shutdown_tx: Arc<watch::Sender<bool>>,
    server_info: Arc<InitializeResult>,
}

impl WssClient {
    /// Connects to `endpoint` (`https://host:port`, `http://host:port`, or bare `host:port`),
    /// reading optional `YUNTA_CA_CERT` and `YUNTA_CLIENT_IDENTITY_PEM` from the environment,
    /// authenticates via `Authorization: Bearer <bearer_token>`, and completes `initialize`.
    pub async fn connect(
        endpoint: &str,
        bearer_token: &str,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let ca_bundle = ClientCaBundle::from_env().await?;
        let client_identity_pem = load_env_pem("YUNTA_CLIENT_IDENTITY_PEM").await?;
        Self::connect_with_trust(
            endpoint,
            bearer_token,
            &ca_bundle,
            client_identity_pem.as_deref(),
            client_name,
            client_version,
            surface,
        )
        .await
    }

    /// Connects to `endpoint` trusting an additional PEM root certificate `ca_pem`.
    pub async fn connect_with_ca_pem(
        endpoint: &str,
        bearer_token: &str,
        ca_pem: &[u8],
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        Self::connect_with_tls_pem(
            endpoint,
            bearer_token,
            Some(ca_pem),
            None,
            client_name,
            client_version,
            surface,
        )
        .await
    }

    /// Connects to `endpoint` with explicit optional root CA PEM and mTLS client identity PEM.
    pub async fn connect_with_tls_pem(
        endpoint: &str,
        bearer_token: &str,
        ca_pem: Option<&[u8]>,
        client_identity_pem: Option<&[u8]>,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let ca_bundle = match ca_pem {
            Some(pem) => ClientCaBundle::from_pem(pem)?,
            None => ClientCaBundle::default(),
        };
        Self::connect_with_trust(
            endpoint,
            bearer_token,
            &ca_bundle,
            client_identity_pem,
            client_name,
            client_version,
            surface,
        )
        .await
    }

    async fn connect_with_trust(
        endpoint: &str,
        bearer_token: &str,
        ca_bundle: &ClientCaBundle,
        client_identity_pem: Option<&[u8]>,
        client_name: &str,
        client_version: &str,
        surface: RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let base_url = normalize_base_url(endpoint)?;
        let ws_url = build_ws_url(&base_url)?;
        let tls_connector = if ws_url.starts_with("wss://") {
            let cfg = build_rustls_client_config(ca_bundle, client_identity_pem)?;
            Some(Connector::Rustls(cfg))
        } else {
            None
        };

        let mut initial_core = ClientCore::new(client_name, client_version, surface);
        let init_req = initial_core.build_initialize()?;
        let surface_header = surface_wire_name(surface);

        // Perform the initial handshake synchronously so TLS, auth, or version errors fail fast.
        let mut initial_stream =
            open_ws_stream(&ws_url, bearer_token, surface_header, tls_connector.clone()).await?;
        let server_info = run_initialize_handshake(&mut initial_stream, &init_req).await?;

        let (notifications_tx, _) = broadcast::channel(NOTIFICATION_BUFFER_CAP);
        let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_BUFFER_CAP);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (connected_tx, _) = watch::channel(true);

        let shared = Arc::new(WssShared {
            ws_url,
            bearer_token: bearer_token.to_string(),
            surface_header,
            tls_connector,
            core: Mutex::new(initial_core),
            subscribed_topics: Mutex::new(BTreeMap::new()),
            observed_revisions: Mutex::new(HashMap::new()),
            notifications_tx,
            closed: AtomicBool::new(false),
            connected: AtomicBool::new(true),
            connected_tx,
        });

        let bg_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            run_ws_supervisor(bg_shared, initial_stream, outbound_rx, shutdown_rx).await;
        });

        Ok(Self {
            shared,
            outbound_tx,
            shutdown_tx: Arc::new(shutdown_tx),
            server_info: Arc::new(server_info),
        })
    }

    /// Server metadata negotiated during `initialize`.
    #[must_use]
    pub fn server_info(&self) -> &InitializeResult {
        &self.server_info
    }

    /// Returns `true` when the client has been shut down via [`Self::close`].
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Returns `true` while the underlying WebSocket transport is currently connected.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    /// Subscribes to remote WebSocket connected/disconnected state transitions.
    #[must_use]
    pub fn subscribe_connected(&self) -> watch::Receiver<bool> {
        self.shared.connected_tx.subscribe()
    }

    /// Subscribes to live server-pushed JSON-RPC notifications (`SubscriptionEvent`).
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.shared.notifications_tx.subscribe()
    }

    /// Subscribes to `topic` (recording it for automatic re-subscription with `since_revision`
    /// catch-up across reconnects).
    pub async fn subscribe(
        &self,
        topic: &str,
        since_revision: Option<u64>,
    ) -> Result<SubscribeResult, ProtocolError> {
        let res: SubscribeResult = self
            .call(
                "subscribe",
                &SubscribeParams {
                    topic: topic.to_string(),
                    since_revision,
                },
            )
            .await?;
        let observed = self
            .shared
            .observed_revisions
            .lock()
            .ok()
            .and_then(|map| map.get(topic).copied());
        let merged = match (since_revision, observed) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Ok(mut topics) = self.shared.subscribed_topics.lock() {
            topics
                .entry(topic.to_string())
                .and_modify(|rev| {
                    if let Some(r) = merged {
                        *rev = Some((*rev).map_or(r, |cur| cur.max(r)));
                    }
                })
                .or_insert(merged);
        }
        Ok(res)
    }

    /// Unsubscribes from `topic` and removes it from reconnect re-subscription tracking.
    pub async fn unsubscribe(&self, topic: &str) -> Result<SubscribeResult, ProtocolError> {
        if let Ok(mut topics) = self.shared.subscribed_topics.lock() {
            topics.remove(topic);
        }
        self.call(
            "unsubscribe",
            &SubscribeParams {
                topic: topic.to_string(),
                since_revision: None,
            },
        )
        .await
    }

    /// Calls `method` with typed `params` over the multiplexed WSS connection.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ProtocolError> {
        let raw_params = serde_json::to_value(params)
            .map_err(|e| ProtocolError::invalid("serialize_params", e.to_string()))?;
        let val = self.call_raw(method, raw_params).await?;
        serde_json::from_value(val)
            .map_err(|e| ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string()))
    }

    /// Calls `method` with raw JSON parameters over the multiplexed WSS connection.
    pub async fn call_raw(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ProtocolError> {
        if self.is_closed() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("ws_closed"),
                "remote WebSocket client is closed",
            ));
        }
        let req = {
            let mut core = self.shared.core.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock_poisoned"),
                    "WebSocket client core lock poisoned",
                )
            })?;
            core.build_raw_request(method, params)
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        self.outbound_tx
            .send(OutboundCall {
                req,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("ws_closed"),
                    "remote WebSocket supervisor has stopped",
                )
            })?;
        tokio::time::timeout(Duration::from_secs(RPC_TIMEOUT_SECS), reply_rx)
            .await
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("rpc_timeout"),
                    format!("timed out waiting for `{method}` reply over WebSocket"),
                )
            })?
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("ws_disconnected"),
                    format!("remote WebSocket disconnected while awaiting `{method}`"),
                )
            })?
    }

    /// Signals graceful shutdown of the background WebSocket supervisor and stops reconnecting.
    pub fn close(&self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.connected.store(false, Ordering::Release);
        // best-effort: background supervisor may already have exited.
        let _ = self.shutdown_tx.send(true);
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_ws_stream(
    ws_url: &str,
    bearer_token: &str,
    surface_header: &'static str,
    connector: Option<Connector>,
) -> Result<WsStream, ProtocolError> {
    let mut req = ws_url.into_client_request().map_err(|e| {
        ProtocolError::invalid(
            "invalid_ws_url",
            format!("cannot build WebSocket request for `{ws_url}`: {e}"),
        )
    })?;
    let headers = req.headers_mut();
    if !bearer_token.is_empty() {
        let auth_val =
            http::HeaderValue::from_str(&format!("Bearer {bearer_token}")).map_err(|e| {
                ProtocolError::invalid(
                    "invalid_bearer_token",
                    format!("invalid Authorization header value: {e}"),
                )
            })?;
        headers.insert(http::header::AUTHORIZATION, auth_val);
    }
    headers.insert(
        http::header::HeaderName::from_static("x-yunta-surface"),
        http::HeaderValue::from_static(surface_header),
    );
    let (stream, _resp) = tokio::time::timeout(
        Duration::from_secs(RPC_TIMEOUT_SECS),
        tokio_tungstenite::connect_async_tls_with_config(req, None, false, connector),
    )
    .await
    .map_err(|_| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("ws_connect_timeout"),
            format!("timed out connecting WebSocket `{ws_url}` after {RPC_TIMEOUT_SECS}s"),
        )
    })?
    .map_err(map_ws_connect_error)?;
    Ok(stream)
}

async fn run_initialize_handshake(
    stream: &mut WsStream,
    init_req: &RpcRequest,
) -> Result<InitializeResult, ProtocolError> {
    let text = serde_json::to_string(init_req)
        .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
    stream
        .send(WsMessage::Text(text.into()))
        .await
        .map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("ws_send"),
                format!("failed to send `initialize` over WebSocket: {e}"),
            )
        })?;
    let deadline = Duration::from_secs(RPC_TIMEOUT_SECS);
    tokio::time::timeout(deadline, async {
        while let Some(frame) = stream.next().await {
            let msg = frame.map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("ws_recv"),
                    format!("WebSocket closed during `initialize`: {e}"),
                )
            })?;
            let payload = match msg {
                WsMessage::Text(t) => t.as_bytes().to_vec(),
                WsMessage::Binary(b) => b.to_vec(),
                WsMessage::Ping(p) => {
                    stream.send(WsMessage::Pong(p)).await.map_err(|e| {
                        ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("ws_send"),
                            format!("failed to send WebSocket pong during `initialize`: {e}"),
                        )
                    })?;
                    continue;
                }
                WsMessage::Pong(_) => continue,
                WsMessage::Close(_) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("ws_closed"),
                        "server closed WebSocket during `initialize`",
                    ));
                }
                WsMessage::Frame(_) => continue,
            };
            if let RpcFrame::Response(resp) = parse_frame(&payload)? {
                if resp.id == init_req.id {
                    let val = ClientCore::unwrap_response(resp)?;
                    return serde_json::from_value(val).map_err(|e| {
                        ProtocolError::new(ErrorCode::Internal, Some("decode"), e.to_string())
                    });
                }
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("ws_eof"),
            "WebSocket ended before `initialize` response",
        ))
    })
    .await
    .map_err(|_| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some("rpc_timeout"),
            "timed out waiting for `initialize` over WebSocket",
        )
    })?
}

async fn run_ws_supervisor(
    shared: Arc<WssShared>,
    initial_stream: WsStream,
    mut outbound_rx: mpsc::Receiver<OutboundCall>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut current_stream = Some(initial_stream);
    let mut backoff = ExponentialBuilder::default()
        .with_min_delay(Duration::from_millis(RECONNECT_MIN_DELAY_MS))
        .with_max_delay(Duration::from_millis(RECONNECT_MAX_DELAY_MS))
        .with_jitter()
        .without_max_times()
        .build();

    loop {
        if *shutdown_rx.borrow() || shared.closed.load(Ordering::Acquire) || outbound_rx.is_closed()
        {
            break;
        }
        let stream = match current_stream.take() {
            Some(s) => s,
            None => {
                let Some(delay) = backoff.next() else {
                    break;
                };
                tokio::select! {
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                if *shutdown_rx.borrow()
                    || shared.closed.load(Ordering::Acquire)
                    || outbound_rx.is_closed()
                {
                    break;
                }
                let Ok(mut reconnected) = open_ws_stream(
                    &shared.ws_url,
                    &shared.bearer_token,
                    shared.surface_header,
                    shared.tls_connector.clone(),
                )
                .await
                else {
                    continue;
                };
                let init_req = {
                    let Ok(mut core) = shared.core.lock() else {
                        break;
                    };
                    match core.build_initialize() {
                        Ok(r) => r,
                        Err(_) => continue,
                    }
                };
                if run_initialize_handshake(&mut reconnected, &init_req)
                    .await
                    .is_err()
                {
                    continue;
                }
                if replay_subscriptions(&shared, &mut reconnected)
                    .await
                    .is_err()
                {
                    continue;
                }
                // Reset backoff once a fresh authenticated session is established.
                backoff = ExponentialBuilder::default()
                    .with_min_delay(Duration::from_millis(RECONNECT_MIN_DELAY_MS))
                    .with_max_delay(Duration::from_millis(RECONNECT_MAX_DELAY_MS))
                    .with_jitter()
                    .without_max_times()
                    .build();
                reconnected
            }
        };

        shared.connected.store(true, Ordering::Release);
        // best-effort: notify transport listeners that remote WSS is connected.
        let _ = shared.connected_tx.send(true);
        let stop =
            drive_connected_stream(&shared, stream, &mut outbound_rx, &mut shutdown_rx).await;
        shared.connected.store(false, Ordering::Release);
        // best-effort: notify transport listeners immediately on disconnect.
        let _ = shared.connected_tx.send(false);
        if stop {
            break;
        }
    }

    shared.closed.store(true, Ordering::Release);
    shared.connected.store(false, Ordering::Release);
    // best-effort: notify transport listeners on permanent supervisor shutdown.
    let _ = shared.connected_tx.send(false);
}

async fn replay_subscriptions(
    shared: &WssShared,
    stream: &mut WsStream,
) -> Result<(), ProtocolError> {
    let observed_map = shared
        .observed_revisions
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let snapshot: Vec<(String, Option<u64>)> = shared
        .subscribed_topics
        .lock()
        .map(|g| {
            g.iter()
                .map(|(k, v)| {
                    let merged = match (*v, observed_map.get(k).copied()) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    (k.clone(), merged)
                })
                .collect()
        })
        .unwrap_or_default();
    for (topic, since_revision) in snapshot {
        let req = {
            let mut core = shared.core.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some("lock_poisoned"),
                    "WebSocket core lock poisoned",
                )
            })?;
            core.build_raw_request(
                "subscribe",
                serde_json::to_value(SubscribeParams {
                    topic: topic.clone(),
                    since_revision,
                })
                .unwrap_or_default(),
            )
        };
        let text = serde_json::to_string(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        stream
            .send(WsMessage::Text(text.into()))
            .await
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("ws_resubscribe"),
                    format!("failed to re-subscribe `{topic}`: {e}"),
                )
            })?;
        // Await and validate the matching `subscribe` response before proceeding so
        // server errors aren't dropped and interleaved push frames are forwarded cleanly.
        let req_id = req.id.clone();
        tokio::time::timeout(Duration::from_secs(RPC_TIMEOUT_SECS), async {
            while let Some(frame_res) = stream.next().await {
                let msg = frame_res.map_err(|e| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some("ws_resubscribe"),
                        format!("WebSocket error waiting for re-subscribe `{topic}`: {e}"),
                    )
                })?;
                let payload = match msg {
                    WsMessage::Text(t) => t.as_bytes().to_vec(),
                    WsMessage::Binary(b) => b.to_vec(),
                    WsMessage::Ping(p) => {
                        stream.send(WsMessage::Pong(p)).await.map_err(|e| {
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("ws_send"),
                                format!("failed to send pong during re-subscribe: {e}"),
                            )
                        })?;
                        continue;
                    }
                    WsMessage::Pong(_) | WsMessage::Frame(_) => continue,
                    WsMessage::Close(_) => {
                        return Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("ws_closed"),
                            format!("server closed WebSocket while re-subscribing `{topic}`"),
                        ));
                    }
                };
                match parse_frame(&payload) {
                    Ok(RpcFrame::Response(resp)) if resp.id == req_id => {
                        match ClientCore::unwrap_response(resp) {
                            Ok(_) => return Ok(()),
                            Err(err)
                                if matches!(
                                    err.code,
                                    ErrorCode::Forbidden | ErrorCode::NotFound | ErrorCode::Invalid
                                ) =>
                            {
                                // Prune permanently rejected or deleted-run topics so reconnect
                                // stays alive and replays all remaining valid subscriptions.
                                if let Ok(mut topics) = shared.subscribed_topics.lock() {
                                    topics.remove(&topic);
                                }
                                if let Ok(mut observed) = shared.observed_revisions.lock() {
                                    observed.remove(&topic);
                                }
                                return Ok(());
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    Ok(RpcFrame::Notification(notif)) => {
                        record_observed_revision(shared, &notif);
                        // best-effort: broadcast channel returns Err only when zero receivers exist.
                        let _ = shared.notifications_tx.send(notif);
                    }
                    Ok(RpcFrame::Response(_) | RpcFrame::Request(_)) | Err(_) => {}
                }
            }
            Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("ws_eof"),
                format!("WebSocket ended before re-subscribe confirmation for `{topic}`"),
            ))
        })
        .await
        .map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("rpc_timeout"),
                format!("timed out waiting for re-subscribe confirmation for `{topic}`"),
            )
        })??;
    }
    Ok(())
}

/// Drives one live WebSocket connection until disconnect or explicit shutdown.
/// Returns `true` when the supervisor should stop completely.
async fn drive_connected_stream(
    shared: &WssShared,
    stream: WsStream,
    outbound_rx: &mut mpsc::Receiver<OutboundCall>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let (mut sink, mut reader) = stream.split();
    let mut pending: HashMap<RpcId, oneshot::Sender<Result<serde_json::Value, ProtocolError>>> =
        HashMap::new();
    let mut stop_permanently = false;

    loop {
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    // best-effort: peer may already have closed the WebSocket.
                    let _ = sink.send(WsMessage::Close(None)).await;
                    stop_permanently = true;
                    break;
                }
            }
            maybe_call = outbound_rx.recv() => {
                let Some(call) = maybe_call else {
                    // best-effort: peer may already have closed the WebSocket.
                    let _ = sink.send(WsMessage::Close(None)).await;
                    stop_permanently = true;
                    break;
                };
                if call.reply.is_closed() {
                    continue;
                }
                let text = match serde_json::to_string(&call.req) {
                    Ok(s) => s,
                    Err(e) => {
                        // best-effort: caller may have timed out and dropped its oneshot receiver.
                        let _ = call.reply.send(Err(ProtocolError::invalid("serialize_request", e.to_string())));
                        continue;
                    }
                };
                pending.insert(call.req.id.clone(), call.reply);
                if let Err(e) = sink.send(WsMessage::Text(text.into())).await {
                    if let Some(tx) = pending.remove(&call.req.id) {
                        // best-effort: caller may have timed out and dropped its oneshot receiver.
                        let _ = tx.send(Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some("ws_send"),
                            format!("failed to send WebSocket request: {e}"),
                        )));
                    }
                    break;
                }
            }
            maybe_frame = reader.next() => {
                let Some(Ok(msg)) = maybe_frame else {
                    break;
                };
                let payload = match msg {
                    WsMessage::Text(t) => t.as_bytes().to_vec(),
                    WsMessage::Binary(b) => b.to_vec(),
                    WsMessage::Ping(p) => {
                        if sink.send(WsMessage::Pong(p)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    WsMessage::Pong(_) | WsMessage::Frame(_) => continue,
                    WsMessage::Close(_) => break,
                };
                match parse_frame(&payload) {
                    Ok(RpcFrame::Response(resp)) => {
                        if let Some(tx) = pending.remove(&resp.id) {
                            // best-effort: caller may have timed out and dropped its oneshot receiver.
                            let _ = tx.send(ClientCore::unwrap_response(resp));
                        }
                    }
                    Ok(RpcFrame::Notification(notif)) => {
                        record_observed_revision(shared, &notif);
                        // best-effort: broadcast channel returns Err only when zero receivers exist.
                        let _ = shared.notifications_tx.send(notif);
                    }
                    Ok(RpcFrame::Request(_)) | Err(_) => {}
                }
            }
        }
    }

    for (_, tx) in pending.drain() {
        // best-effort: caller may have already timed out before disconnect.
        let _ = tx.send(Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("ws_disconnected"),
            "remote WebSocket connection interrupted",
        )));
    }
    stop_permanently
}

fn record_observed_revision(shared: &WssShared, notif: &RpcNotification) {
    match SubscriptionEvent::from_notification(notif) {
        Some(SubscriptionEvent::RunChanged { topic, change }) => {
            if let Ok(mut core) = shared.core.lock() {
                // best-effort: record_revision reports monotonic gap; reconnect catch-up reconciles it.
                let _ = core.record_revision(change.run_id.as_str(), change.revision);
            }
            if let Ok(mut observed) = shared.observed_revisions.lock() {
                observed
                    .entry(topic.clone())
                    .and_modify(|cur| *cur = (*cur).max(change.revision))
                    .or_insert(change.revision);
            }
            if let Ok(mut topics) = shared.subscribed_topics.lock() {
                if let Some(slot) = topics.get_mut(&topic) {
                    *slot = Some(slot.map_or(change.revision, |cur| cur.max(change.revision)));
                }
            }
        }
        Some(SubscriptionEvent::RunDeleted { run_id, .. }) => {
            let run_topic = format!("run:{}", run_id.as_str());
            let voice_topic = format!("run:{}/voice", run_id.as_str());
            if let Ok(mut topics) = shared.subscribed_topics.lock() {
                topics.remove(&run_topic);
                topics.remove(&voice_topic);
            }
            if let Ok(mut observed) = shared.observed_revisions.lock() {
                observed.remove(&run_topic);
                observed.remove(&voice_topic);
            }
        }
        _ => {}
    }
}

pub(crate) fn build_ws_url(base_url: &str) -> Result<String, ProtocolError> {
    let mut parsed = url::Url::parse(base_url).map_err(|e| {
        ProtocolError::invalid(
            "invalid_server_url",
            format!("invalid server URL `{base_url}`: {e}"),
        )
    })?;
    let ws_scheme = match parsed.scheme() {
        "https" => "wss",
        "http" => "ws",
        other => {
            return Err(ProtocolError::invalid(
                "unsupported_scheme",
                format!("unsupported WebSocket base scheme `{other}`"),
            ));
        }
    };
    parsed.set_scheme(ws_scheme).map_err(|()| {
        ProtocolError::invalid(
            "invalid_ws_url",
            "failed to convert URL scheme to WebSocket",
        )
    })?;
    let trimmed_path = parsed.path().trim_end_matches('/');
    let ws_path = if trimmed_path.is_empty() {
        "/ws".to_string()
    } else {
        format!("{trimmed_path}/ws")
    };
    parsed.set_path(&ws_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

/// TLS 1.3 for the websocket, verified by the platform like every HTTP client of the process:
/// the system's roots plus `ca_bundle`.
pub(crate) fn build_rustls_client_config(
    ca_bundle: &ClientCaBundle,
    client_identity_pem: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, ProtocolError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
        ca_bundle.extra_roots().iter().cloned(),
        Arc::clone(&provider),
    )
    .map_err(|e| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("tls_init"),
            format!("failed to load the platform's TLS roots: {e}"),
        )
    })?;
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("tls_init"),
                format!("failed to configure TLS 1.3: {e}"),
            )
        })?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));

    let cfg = if let Some(id_pem) = client_identity_pem {
        let mut certs = Vec::new();
        for cert in CertificateDer::pem_slice_iter(id_pem) {
            certs.push(cert.map_err(|e| {
                ProtocolError::invalid(
                    "invalid_client_identity",
                    format!("invalid mTLS client certificate PEM: {e}"),
                )
            })?);
        }
        if certs.is_empty() {
            return Err(ProtocolError::invalid(
                "invalid_client_identity",
                "mTLS client identity PEM contains no certificates",
            ));
        }
        let key = PrivateKeyDer::from_pem_slice(id_pem).map_err(|e| {
            ProtocolError::invalid(
                "invalid_client_identity",
                format!("invalid mTLS client private key PEM: {e}"),
            )
        })?;
        builder.with_client_auth_cert(certs, key).map_err(|e| {
            ProtocolError::invalid(
                "invalid_client_identity",
                format!("mTLS client certificate and private key mismatch: {e}"),
            )
        })?
    } else {
        builder.with_no_client_auth()
    };

    Ok(Arc::new(cfg))
}

fn map_ws_connect_error(err: tokio_tungstenite::tungstenite::Error) -> ProtocolError {
    if let tokio_tungstenite::tungstenite::Error::Http(resp) = &err {
        let code = match resp.status().as_u16() {
            401 => ErrorCode::Unauthenticated,
            403 => ErrorCode::Forbidden,
            400 => ErrorCode::Invalid,
            _ => ErrorCode::Unavailable,
        };
        return ProtocolError::new(
            code,
            Some("ws_http_status"),
            format!(
                "remote WebSocket upgrade refused with HTTP {}",
                resp.status()
            ),
        );
    }
    ProtocolError::new(
        ErrorCode::Unavailable,
        Some("ws_connect"),
        format!("cannot connect WebSocket to remote server: {err}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ws_url_maps_https_to_wss_and_http_to_ws_without_downgrade() {
        assert_eq!(
            build_ws_url("https://factory.example.com:8443").unwrap(),
            "wss://factory.example.com:8443/ws"
        );
        assert_eq!(
            build_ws_url("http://127.0.0.1:9000/").unwrap(),
            "ws://127.0.0.1:9000/ws"
        );
        assert_eq!(
            build_ws_url("https://factory.example.com/yunta").unwrap(),
            "wss://factory.example.com/yunta/ws"
        );
        assert!(build_ws_url("ftp://example.com").is_err());
    }

    #[test]
    fn build_rustls_client_config_constructs_tls13_with_explicit_aws_lc_provider() {
        let cfg = build_rustls_client_config(&ClientCaBundle::default(), None)
            .expect("platform roots TLS 1.3");
        assert!(Arc::strong_count(&cfg) == 1);
        assert!(ClientCaBundle::from_pem(b"not-a-cert").is_err());
        assert!(
            build_rustls_client_config(&ClientCaBundle::default(), Some(b"not-an-identity"))
                .is_err()
        );
    }
}
