//! Local Unix domain socket transport for [`crate::core::ClientCore`] with
//! full-duplex request multiplexing and push subscription delivery.

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use serde::{de::DeserializeOwned, Serialize};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
#[cfg(unix)]
use yunta_protocol::error::{ErrorCode, ProtocolError};
#[cfg(unix)]
use yunta_protocol::methods::{InitializeResult, SubscribeParams, SubscribeResult};
#[cfg(unix)]
use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcId, RpcNotification, RpcResponse};

#[cfg(unix)]
use crate::core::ClientCore;

/// Capacity of the client-side broadcast channel for server-pushed notifications.
#[cfg(unix)]
const CLIENT_NOTIFICATION_CAPACITY: usize = 256;

#[cfg(unix)]
struct SocketClientInner {
    core: Mutex<ClientCore>,
    server_info: InitializeResult,
    write_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<RpcId, oneshot::Sender<RpcResponse>>>>,
    notifications_tx: broadcast::Sender<RpcNotification>,
    closed: Arc<AtomicBool>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for SocketClientInner {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

/// Full-duplex line-framed JSON-RPC 2.0 client connected to the local daemon Unix socket.
///
/// Concurrent RPC requests are multiplexed by [`RpcId`] while server-pushed
/// [`RpcNotification`] frames flow independently into [`Self::subscribe_notifications`].
#[cfg(unix)]
#[derive(Clone)]
pub struct UnixSocketClient {
    inner: Arc<SocketClientInner>,
}

#[cfg(unix)]
impl UnixSocketClient {
    /// Connects to `socket_path` and completes the `initialize` handshake.
    pub async fn connect(
        socket_path: &Path,
        client_name: &str,
        client_version: &str,
        surface: yunta_protocol::views::RunViewSurface,
    ) -> Result<Self, ProtocolError> {
        let stream = UnixStream::connect(socket_path).await.map_err(|e| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_unreachable"),
                format!(
                    "cannot connect to daemon at `{}`: {e}",
                    socket_path.display()
                ),
            )
        })?;
        let (read_half, mut write_half) = stream.into_split();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
        let (notifications_tx, _) = broadcast::channel(CLIENT_NOTIFICATION_CAPACITY);
        let pending: Arc<Mutex<HashMap<RpcId, oneshot::Sender<RpcResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let close_notify = Arc::new(Notify::new());

        let closed_writer = Arc::clone(&closed);
        let pending_writer = Arc::clone(&pending);
        let notify_writer = Arc::clone(&close_notify);
        let writer_task = tokio::spawn(async move {
            loop {
                if closed_writer.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    biased;
                    () = notify_writer.notified() => break,
                    maybe_line = write_rx.recv() => {
                        let Some(line) = maybe_line else { break; };
                        if write_half.write_all(line.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
            closed_writer.store(true, Ordering::SeqCst);
            fail_all_pending(&pending_writer, "daemon socket write failed");
        });

        let pending_reader = Arc::clone(&pending);
        let notif_reader = notifications_tx.clone();
        let closed_reader = Arc::clone(&closed);
        let notify_reader = Arc::clone(&close_notify);
        let reader_task = tokio::spawn(async move {
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_frame(trimmed.as_bytes()) {
                    Ok(RpcFrame::Response(resp)) => {
                        let waiter = pending_reader
                            .lock()
                            .ok()
                            .and_then(|mut map| map.remove(&resp.id));
                        if let Some(tx) = waiter {
                            // best-effort: caller may have cancelled its await.
                            let _ = tx.send(resp);
                        }
                    }
                    Ok(RpcFrame::Notification(notif)) => {
                        // best-effort: caller may not have active notification listeners yet.
                        let _ = notif_reader.send(notif);
                    }
                    Ok(RpcFrame::Request(_)) | Err(_) => {}
                }
            }
            closed_reader.store(true, Ordering::SeqCst);
            fail_all_pending(&pending_reader, "daemon closed connection before replying");
            notify_reader.notify_one();
        });

        let mut core = ClientCore::new(client_name, client_version, surface);
        let init_req = core.build_initialize()?;
        let placeholder_info = InitializeResult {
            protocol_version: yunta_protocol::methods::PROTOCOL_VERSION,
            server_version: String::new(),
            capabilities: Vec::new(),
            actor_id: String::new(),
            role: yunta_protocol::methods::Role::Admin,
            build_id: None,
            exe_path: None,
        };
        let client = Self {
            inner: Arc::new(SocketClientInner {
                core: Mutex::new(core),
                server_info: placeholder_info,
                write_tx,
                pending,
                notifications_tx,
                closed,
                reader_task,
                writer_task,
            }),
        };
        let init_resp = client.send_raw(init_req).await?;
        let parsed: InitializeResult = serde_json::from_value(init_resp).map_err(|e| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("invalid_initialize_response"),
                e.to_string(),
            )
        })?;
        // Rebuild inner with the parsed handshake result cleanly (single owner before returning).
        let mut inner = Arc::try_unwrap(client.inner).map_err(|_| {
            ProtocolError::new(
                ErrorCode::Internal,
                Some("socket_client_init"),
                "client reference escaped during initialize",
            )
        })?;
        inner.server_info = parsed;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Returns the [`InitializeResult`] advertised by the daemon during handshake.
    #[must_use]
    pub fn server_info(&self) -> &InitializeResult {
        &self.inner.server_info
    }

    /// Returns `true` when the underlying Unix socket connection has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Subscribes to server-pushed [`RpcNotification`] frames received over this connection.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<RpcNotification> {
        self.inner.notifications_tx.subscribe()
    }

    /// Calls `subscribe` for `topic` (with optional `since_revision` resume cursor).
    pub async fn subscribe(
        &self,
        topic: &str,
        since_revision: Option<u64>,
    ) -> Result<SubscribeResult, ProtocolError> {
        let params = SubscribeParams {
            topic: topic.to_string(),
            since_revision,
        };
        self.call("subscribe", &params).await
    }

    /// Calls `unsubscribe` for `topic`.
    pub async fn unsubscribe(&self, topic: &str) -> Result<SubscribeResult, ProtocolError> {
        let params = SubscribeParams {
            topic: topic.to_string(),
            since_revision: None,
        };
        self.call("unsubscribe", &params).await
    }

    /// Calls `method` with typed `params` and deserializes the typed response `R`.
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

    /// Calls `method` with raw JSON params and returns the raw JSON result value.
    pub async fn call_raw(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, ProtocolError> {
        let req = self
            .inner
            .core
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Internal, Some("lock"), "client lock poisoned")
            })?
            .build_raw_request(method, params);
        self.send_raw(req).await
    }

    async fn send_raw(
        &self,
        req: yunta_protocol::rpc::RpcRequest,
    ) -> Result<serde_json::Value, ProtocolError> {
        let mut line = serde_json::to_string(&req)
            .map_err(|e| ProtocolError::invalid("serialize_request", e.to_string()))?;
        line.push('\n');

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.inner.pending.lock().map_err(|_| {
                ProtocolError::new(ErrorCode::Internal, Some("lock"), "pending lock poisoned")
            })?;
            // Check `closed` inside the `pending` lock so `fail_all_pending` cannot
            // drain the map before this entry is inserted (eliminating hang races).
            if self.inner.closed.load(Ordering::SeqCst) {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    Some("daemon_closed"),
                    "daemon connection is closed",
                ));
            }
            map.insert(req.id.clone(), resp_tx);
        }

        if self.inner.write_tx.send(line).is_err() {
            if let Ok(mut map) = self.inner.pending.lock() {
                map.remove(&req.id);
            }
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_closed"),
                "daemon writer task is closed",
            ));
        }

        let resp = resp_rx.await.map_err(|_| {
            ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_disconnected"),
                "daemon closed connection before replying",
            )
        })?;
        ClientCore::unwrap_response(resp)
    }
}

#[cfg(unix)]
fn fail_all_pending(pending: &Mutex<HashMap<RpcId, oneshot::Sender<RpcResponse>>>, message: &str) {
    let entries: Vec<(RpcId, oneshot::Sender<RpcResponse>)> = pending
        .lock()
        .map(|mut map| map.drain().collect())
        .unwrap_or_default();
    for (id, tx) in entries {
        // best-effort: notify all waiting callers that the connection dropped.
        let _ = tx.send(RpcResponse::err(
            id,
            ProtocolError::new(ErrorCode::Unavailable, Some("daemon_disconnected"), message),
        ));
    }
}
