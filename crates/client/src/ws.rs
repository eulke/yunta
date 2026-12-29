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
use yunta_protocol::error::{rule, ErrorCode, ProtocolError};
use yunta_protocol::methods::{InitializeResult, SubscribeParams, SubscribeResult};
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcNotification, RpcRequest};
use yunta_protocol::views::{RunViewSurface, SubscriptionEvent};

use crate::core::ClientCore;
use crate::http::{
    format_retry_wait, load_env_pem, normalize_base_url, parse_retry_after_ms, rustls_error_in,
    surface_wire_name, tls_error_to_protocol, try_parse_protocol_error_body, ClientCaBundle,
    CA_CERT_ENV,
};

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
        let raw_params = serde_json::to_value(params).map_err(|_| {
            ProtocolError::invalid(
                "serialize_params",
                "Failed to encode RPC request parameters.",
            )
        })?;
        let val = self.call_raw(method, raw_params).await?;
        serde_json::from_value(val).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("decode"),
                "Remote server returned a response with an unexpected shape.",
            )
        })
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
                Some(rule::DAEMON_CLOSED),
                "Remote WebSocket client is closed.",
            )
            .with_fix("Reconnect to the remote server."));
        }
        let req = {
            let mut core = self.shared.core.lock().map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Internal,
                    Some(rule::INTERNAL),
                    "Remote client state became unavailable after an unexpected internal failure.",
                )
                .with_fix("Reconnect to the remote server.")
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
                    Some(rule::DAEMON_CLOSED),
                    "Remote WebSocket connection closed before sending the request.",
                )
                .with_fix("Reconnect to the remote server.")
            })?;
        tokio::time::timeout(Duration::from_secs(RPC_TIMEOUT_SECS), reply_rx)
            .await
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::REQUEST_TIMEOUT),
                    format!("Timed out waiting for `{method}` reply over WebSocket."),
                )
                .with_fix("Check server status before retrying if the action modifies state.")
            })?
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::DAEMON_DISCONNECTED),
                    format!("Remote WebSocket disconnected while awaiting `{method}`."),
                )
                .with_fix("Check server status before retrying if the action modifies state.")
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
    let mut req = ws_url.into_client_request().map_err(|_| {
        ProtocolError::invalid(
            "invalid_ws_url",
            format!("WebSocket URL `{ws_url}` is not valid."),
        )
        .with_fix("Verify the configured server URL.")
    })?;
    let headers = req.headers_mut();
    if !bearer_token.is_empty() {
        let auth_val =
            http::HeaderValue::from_str(&format!("Bearer {bearer_token}")).map_err(|_| {
                ProtocolError::invalid(
                    "invalid_bearer_token",
                    "Authorization bearer token contains invalid characters.",
                )
                .with_fix("Sign in again with `yunta login` or verify `YUNTA_TOKEN`.")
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
            Some(rule::REQUEST_TIMEOUT),
            format!("Timed out connecting WebSocket `{ws_url}` after {RPC_TIMEOUT_SECS}s."),
        )
        .with_fix("Check network connectivity and server availability.")
    })?
    .map_err(|err| map_ws_connect_error(ws_url, err))?;
    Ok(stream)
}

async fn run_initialize_handshake(
    stream: &mut WsStream,
    init_req: &RpcRequest,
) -> Result<InitializeResult, ProtocolError> {
    let text = serde_json::to_string(init_req).map_err(|_| {
        ProtocolError::invalid("serialize_request", "Failed to encode JSON-RPC request.")
    })?;
    stream
        .send(WsMessage::Text(text.into()))
        .await
        .map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::DAEMON_CLOSED),
                "Failed to send `initialize` over WebSocket.",
            )
            .with_fix("Verify the remote server is reachable and retry.")
        })?;
    let deadline = Duration::from_secs(RPC_TIMEOUT_SECS);
    tokio::time::timeout(deadline, async {
        while let Some(frame) = stream.next().await {
            let msg = frame.map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::DAEMON_DISCONNECTED),
                    "WebSocket connection closed during `initialize`.",
                )
                .with_fix("Reconnect to the remote server.")
            })?;
            let payload = match msg {
                WsMessage::Text(t) => t.as_bytes().to_vec(),
                WsMessage::Binary(b) => b.to_vec(),
                WsMessage::Ping(p) => {
                    stream.send(WsMessage::Pong(p)).await.map_err(|_| {
                        ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some(rule::DAEMON_DISCONNECTED),
                            "WebSocket connection interrupted during `initialize`.",
                        )
                        .with_fix("Reconnect to the remote server.")
                    })?;
                    continue;
                }
                WsMessage::Pong(_) => continue,
                WsMessage::Close(_) => {
                    return Err(ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some(rule::DAEMON_DISCONNECTED),
                        "Remote server closed the WebSocket during `initialize`.",
                    )
                    .with_fix("Reconnect to the remote server."));
                }
                WsMessage::Frame(_) => continue,
            };
            if let RpcFrame::Response(resp) = parse_frame(&payload)? {
                if resp.id == init_req.id {
                    let val = ClientCore::unwrap_response(resp)?;
                    return serde_json::from_value(val).map_err(|_| {
                        ProtocolError::new(
                            ErrorCode::Internal,
                            Some("decode"),
                            "Remote server returned an invalid initialize response.",
                        )
                    });
                }
            }
        }
        Err(ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::DAEMON_DISCONNECTED),
            "WebSocket ended before `initialize` response.",
        )
        .with_fix("Reconnect to the remote server."))
    })
    .await
    .map_err(|_| {
        ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::REQUEST_TIMEOUT),
            "Timed out waiting for `initialize` over WebSocket.",
        )
        .with_fix("Check network connectivity and retry.")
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
                    Some(rule::INTERNAL),
                    "Remote client state became unavailable after an unexpected internal failure.",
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
        let text = serde_json::to_string(&req).map_err(|_| {
            ProtocolError::invalid("serialize_request", "Failed to encode JSON-RPC request.")
        })?;
        stream
            .send(WsMessage::Text(text.into()))
            .await
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::DAEMON_DISCONNECTED),
                    format!("Failed to re-subscribe `{topic}` over WebSocket."),
                )
            })?;
        // Await and validate the matching `subscribe` response before proceeding so
        // server errors aren't dropped and interleaved push frames are forwarded cleanly.
        let req_id = req.id.clone();
        tokio::time::timeout(Duration::from_secs(RPC_TIMEOUT_SECS), async {
            while let Some(frame_res) = stream.next().await {
                let msg = frame_res.map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some(rule::DAEMON_DISCONNECTED),
                        format!("WebSocket interrupted while re-subscribing `{topic}`."),
                    )
                })?;
                let payload = match msg {
                    WsMessage::Text(t) => t.as_bytes().to_vec(),
                    WsMessage::Binary(b) => b.to_vec(),
                    WsMessage::Ping(p) => {
                        stream.send(WsMessage::Pong(p)).await.map_err(|_| {
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some(rule::DAEMON_DISCONNECTED),
                                "WebSocket interrupted while re-subscribing.",
                            )
                        })?;
                        continue;
                    }
                    WsMessage::Pong(_) | WsMessage::Frame(_) => continue,
                    WsMessage::Close(_) => {
                        return Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some(rule::DAEMON_DISCONNECTED),
                            format!("Server closed WebSocket while re-subscribing `{topic}`."),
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
                Some(rule::DAEMON_DISCONNECTED),
                format!("WebSocket ended before re-subscribe confirmation for `{topic}`."),
            ))
        })
        .await
        .map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::REQUEST_TIMEOUT),
                format!("Timed out waiting for re-subscribe confirmation for `{topic}`."),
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
                    Err(_) => {
                        // best-effort: caller may have timed out and dropped its oneshot receiver.
                        let _ = call.reply.send(Err(ProtocolError::invalid(
                            "serialize_request",
                            "Failed to encode JSON-RPC request.",
                        )));
                        continue;
                    }
                };
                pending.insert(call.req.id.clone(), call.reply);
                if sink.send(WsMessage::Text(text.into())).await.is_err() {
                    if let Some(tx) = pending.remove(&call.req.id) {
                        // best-effort: caller may have timed out and dropped its oneshot receiver.
                        let _ = tx.send(Err(ProtocolError::new(
                            ErrorCode::Unavailable,
                            Some(rule::DAEMON_DISCONNECTED),
                            "Failed to send request over remote WebSocket.",
                        )
                        .with_fix("Check server status before retrying if the action modifies state.")));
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
            Some(rule::DAEMON_DISCONNECTED),
            "Remote WebSocket connection interrupted before receiving a reply.",
        )
        .with_fix(
            "Check server status before retrying if the action modifies state.",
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
    let mut parsed = url::Url::parse(base_url).map_err(|_| {
        ProtocolError::invalid(
            "invalid_server_url",
            format!("Server URL `{base_url}` is not valid."),
        )
        .with_fix("Use an `https://` or `http://` server URL.")
    })?;
    let ws_scheme = match parsed.scheme() {
        "https" => "wss",
        "http" => "ws",
        other => {
            return Err(ProtocolError::invalid(
                "unsupported_scheme",
                format!("Unsupported WebSocket base scheme `{other}`."),
            )
            .with_fix("Use an `https://` or `http://` server URL."));
        }
    };
    parsed.set_scheme(ws_scheme).map_err(|()| {
        ProtocolError::invalid(
            "invalid_ws_url",
            "Failed to convert server URL scheme to WebSocket.",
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
    .map_err(|_| {
        ProtocolError::new(
            ErrorCode::Internal,
            Some("tls_init"),
            "Failed to load the platform TLS trust store.",
        )
        .with_fix("Verify your system TLS certificates and `YUNTA_CA_CERT` file.")
    })?;
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("tls_init"),
                "Failed to configure TLS 1.3 for WebSocket client.",
            )
        })?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));

    let cfg = if let Some(id_pem) = client_identity_pem {
        let mut certs = Vec::new();
        for cert in CertificateDer::pem_slice_iter(id_pem) {
            certs.push(cert.map_err(|_| {
                ProtocolError::invalid(
                    rule::INVALID_CLIENT_IDENTITY,
                    "Client TLS identity PEM contains malformed certificate data.",
                )
                .with_fix("Verify `YUNTA_CLIENT_IDENTITY_PEM` contains valid PEM certificates.")
            })?);
        }
        if certs.is_empty() {
            return Err(ProtocolError::invalid(
                rule::INVALID_CLIENT_IDENTITY,
                "Client TLS identity PEM contains no certificates.",
            )
            .with_fix("Provide a PEM file with a client certificate and private key."));
        }
        let key = PrivateKeyDer::from_pem_slice(id_pem).map_err(|_| {
            ProtocolError::invalid(
                rule::INVALID_CLIENT_IDENTITY,
                "Client TLS identity PEM contains a missing or invalid private key.",
            )
            .with_fix("Verify `YUNTA_CLIENT_IDENTITY_PEM` includes a valid PEM private key.")
        })?;
        builder.with_client_auth_cert(certs, key).map_err(|_| {
            ProtocolError::invalid(
                rule::INVALID_CLIENT_IDENTITY,
                "Client TLS certificate and private key do not match.",
            )
            .with_fix("Ensure the certificate and key in `YUNTA_CLIENT_IDENTITY_PEM` match.")
        })?
    } else {
        builder.with_no_client_auth()
    };

    Ok(Arc::new(cfg))
}

fn map_ws_connect_error(target: &str, err: tokio_tungstenite::tungstenite::Error) -> ProtocolError {
    use tokio_tungstenite::tungstenite::Error as WsError;

    if let Some(tls) = rustls_error_in(&err) {
        return tls_error_to_protocol(target, tls);
    }

    match &err {
        WsError::Http(resp) => {
            let status = resp.status().as_u16();
            if let Some(mut proto) = resp
                .body()
                .as_deref()
                .and_then(try_parse_protocol_error_body)
            {
                if status == 429 && proto.retry_after_ms.is_none() {
                    if let Some(ms) = parse_retry_after_ms(resp.headers(), jiff::Timestamp::now()) {
                        proto = proto.with_retry_after_ms(ms);
                    }
                }
                return proto;
            }
            match status {
                401 => ProtocolError::new(
                    ErrorCode::Unauthenticated,
                    Some(rule::WS_HTTP_STATUS),
                    "WebSocket authentication failed or your session token expired (HTTP 401).",
                )
                .with_fix("Sign in again with `yunta login` or set a valid `YUNTA_TOKEN`."),
                403 => ProtocolError::new(
                    ErrorCode::Forbidden,
                    Some(rule::WS_HTTP_STATUS),
                    "WebSocket access denied by the remote server (HTTP 403).",
                )
                .with_fix(
                    "Verify your account permissions or token scope, or sign in again with `yunta login`.",
                ),
                429 => {
                    let retry_after_ms =
                        parse_retry_after_ms(resp.headers(), jiff::Timestamp::now());
                    let base = ProtocolError::new(
                        ErrorCode::Unavailable,
                        Some(rule::RATE_LIMITED),
                        "Remote server rate limit exceeded during WebSocket connect (HTTP 429).",
                    );
                    if let Some(ms) = retry_after_ms {
                        base.with_retry_after_ms(ms)
                            .with_fix(format!("Wait {} before retrying.", format_retry_wait(ms)))
                    } else {
                        base.with_fix("Wait briefly before retrying.")
                    }
                }
                408 | 504 => ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::REQUEST_TIMEOUT),
                    format!("Remote WebSocket handshake timed out (HTTP {status})."),
                )
                .with_fix("Retry the connection, or check network connectivity and server load."),
                502 | 503 => ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::SERVER_UNREACHABLE),
                    format!("Remote server is temporarily unavailable (HTTP {status})."),
                )
                .with_fix("Retry in a moment, or verify the remote server and proxy are running."),
                400 => ProtocolError::new(
                    ErrorCode::Invalid,
                    Some(rule::WS_HTTP_STATUS),
                    "Remote server rejected the WebSocket upgrade request (HTTP 400).",
                ),
                _ => ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::WS_HTTP_STATUS),
                    format!("Remote WebSocket upgrade failed with HTTP {status}."),
                ),
            }
        }
        WsError::Tls(_) => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::TLS_UNTRUSTED),
            format!("TLS handshake failed while connecting WebSocket to `{target}`."),
        )
        .with_fix(format!(
            "Verify the server's TLS certificate or set `{CA_CERT_ENV}` to the server's root CA PEM file."
        )),
        WsError::Io(io_err) => match io_err.kind() {
            std::io::ErrorKind::TimedOut => ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::REQUEST_TIMEOUT),
                format!("Timed out connecting WebSocket to `{target}`."),
            )
            .with_fix("Check network connectivity and retry."),
            std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable => {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some(rule::NETWORK_UNREACHABLE),
                    format!("Network is unreachable while connecting WebSocket to `{target}`."),
                )
                .with_fix("Check your network connection and server address.")
            }
            kind => ProtocolError::new(
                ErrorCode::Unavailable,
                Some(rule::WS_CONNECT),
                format!(
                    "Could not connect WebSocket to `{target}` ({}).",
                    crate::io_kind_description(kind)
                ),
            )
            .with_fix("Verify the remote server is running and reachable."),
        },
        WsError::Url(_) => ProtocolError::invalid(
            "invalid_ws_url",
            format!("WebSocket URL `{target}` is not valid."),
        )
        .with_fix("Verify the configured server URL."),
        _ => ProtocolError::new(
            ErrorCode::Unavailable,
            Some(rule::WS_CONNECT),
            format!("WebSocket handshake with `{target}` failed."),
        )
        .with_fix("Verify the remote server supports WebSocket connections and retry."),
    }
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

    #[test]
    fn map_ws_connect_error_classifies_http_tls_timeout_and_connect_cleanly() {
        use tokio_tungstenite::tungstenite::error::TlsError;
        use tokio_tungstenite::tungstenite::Error as WsError;

        let target = "wss://yunta.internal/ws";

        // 1. 401 -> Unauthenticated + yunta login / YUNTA_TOKEN.
        let resp_401 = http::Response::builder().status(401).body(None).unwrap();
        let err_401 = map_ws_connect_error(target, WsError::Http(Box::new(resp_401)));
        assert_eq!(err_401.code, ErrorCode::Unauthenticated);
        assert_eq!(err_401.rule.as_deref(), Some(rule::WS_HTTP_STATUS));
        let fix_401 = err_401.fix.as_deref().unwrap();
        assert!(fix_401.contains("yunta login") && fix_401.contains("YUNTA_TOKEN"));

        // 2. 403 -> Forbidden.
        let resp_403 = http::Response::builder().status(403).body(None).unwrap();
        let err_403 = map_ws_connect_error(target, WsError::Http(Box::new(resp_403)));
        assert_eq!(err_403.code, ErrorCode::Forbidden);
        assert_eq!(err_403.rule.as_deref(), Some(rule::WS_HTTP_STATUS));

        // 3. 429 with Retry-After -> RATE_LIMITED + retry_after_ms.
        let resp_429 = http::Response::builder()
            .status(429)
            .header(http::header::RETRY_AFTER, "12")
            .body(None)
            .unwrap();
        let err_429 = map_ws_connect_error(target, WsError::Http(Box::new(resp_429)));
        assert_eq!(err_429.code, ErrorCode::Unavailable);
        assert_eq!(err_429.rule.as_deref(), Some(rule::RATE_LIMITED));
        assert_eq!(err_429.retry_after_ms, Some(12_000));

        // 4. Structured ProtocolError JSON in upgrade rejection body is preserved.
        let proto = ProtocolError::refused(rule::FEATURE_DISABLED, "WebSocket disabled.")
            .with_fix("Enable remote WebSocket support.");
        let resp_proto = http::Response::builder()
            .status(403)
            .body(Some(serde_json::to_vec(&proto).unwrap()))
            .unwrap();
        let err_proto = map_ws_connect_error(target, WsError::Http(Box::new(resp_proto)));
        assert_eq!(err_proto.code, ErrorCode::Refused);
        assert_eq!(err_proto.rule.as_deref(), Some(rule::FEATURE_DISABLED));
        assert_eq!(err_proto.problem, "WebSocket disabled.");

        // 5. TLS -> TLS_UNTRUSTED advising YUNTA_CA_CERT without raw rustls text.
        let err_tls = map_ws_connect_error(
            target,
            WsError::Tls(TlsError::Rustls(Box::new(
                rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
            ))),
        );
        assert_eq!(err_tls.code, ErrorCode::Unavailable);
        assert_eq!(err_tls.rule.as_deref(), Some(rule::TLS_UNTRUSTED));
        assert!(crate::reached_no_daemon(&err_tls));
        assert!(err_tls.fix.as_deref().unwrap().contains("YUNTA_CA_CERT"));
        assert!(!err_tls.problem.contains("UnknownIssuer"));

        // 6. Timeout and network/connect IO errors without raw OS or tungstenite strings.
        let err_to = map_ws_connect_error(
            target,
            WsError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        );
        assert_eq!(err_to.rule.as_deref(), Some(rule::REQUEST_TIMEOUT));

        let err_conn = map_ws_connect_error(
            target,
            WsError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
        );
        assert_eq!(err_conn.rule.as_deref(), Some(rule::WS_CONNECT));
        assert!(crate::reached_no_daemon(&err_conn));
        assert!(!err_conn.problem.contains("os error"));

        let err_net = map_ws_connect_error(
            target,
            WsError::Io(std::io::Error::from(std::io::ErrorKind::NetworkUnreachable)),
        );
        assert_eq!(err_net.rule.as_deref(), Some(rule::NETWORK_UNREACHABLE));

        let err_drop = map_ws_connect_error(target, WsError::ConnectionClosed);
        assert_eq!(err_drop.rule.as_deref(), Some(rule::WS_CONNECT));
        assert!(!err_drop.problem.contains("tungstenite"));
    }

    #[tokio::test]
    async fn wss_connect_against_http_401_and_429_listeners_classifies_cleanly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let server_task = tokio::spawn(async move {
            // Connection 1: 401
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
            // Connection 2: 429 with Retry-After
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 9\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });

        let endpoint = format!("http://{addr}");
        let err_401 = WssClient::connect(
            &endpoint,
            "bad-token",
            "yunta-test",
            "0.1.0",
            RunViewSurface::Cli,
        )
        .await
        .err()
        .expect("401 must fail");
        assert_eq!(err_401.code, ErrorCode::Unauthenticated);
        assert_eq!(err_401.rule.as_deref(), Some(rule::WS_HTTP_STATUS));

        let err_429 = WssClient::connect(
            &endpoint,
            "token",
            "yunta-test",
            "0.1.0",
            RunViewSurface::Cli,
        )
        .await
        .err()
        .expect("429 must fail");
        assert_eq!(err_429.code, ErrorCode::Unavailable);
        assert_eq!(err_429.rule.as_deref(), Some(rule::RATE_LIMITED));
        assert_eq!(err_429.retry_after_ms, Some(9_000));

        let _ = server_task.await;
    }
}
