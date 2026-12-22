//! Shared bounded stdio transport, typed JSON-RPC 2.0 client with leak-free
//! pending request tracking, bounded stderr tail capture, and watchdog lifecycle
//! plumbing shared across provider drivers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jsonrpsee_types::params::TwoPointZero;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::ChildStderr;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio_util::codec::{FramedRead, LinesCodec};
use yunta_sandbox::confinement::ResourceLimits;
use yunta_sandbox::process::{
    spawn_watchdog, ActivityTracker, ConfinedChild, ProcessGroupKiller, ProcessMark,
    WatchdogHandle, WATCHDOG_SAMPLE_INTERVAL_MS,
};

use crate::port::{watchdog_violation_to_cause, ProviderError, SessionEnd, SessionEvent};

/// Channel capacity for streaming [`SessionEvent`] values from a provider reader task.
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Maximum stderr bytes retained in failure diagnostics to bound memory.
pub(crate) const STDERR_TAIL_BYTES: usize = 8192;

/// Maximum NDJSON line length accepted from a provider subprocess (16 MiB).
pub(crate) const MAX_PROVIDER_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Chunk size in bytes used when draining provider stderr into the bounded tail buffer.
const STDERR_READ_CHUNK_BYTES: usize = 4096;

/// 2 s post-stdout exit grace allows a cleanly exiting CLI to flush its exit code before force-terminating.
const POST_STDOUT_EXIT_GRACE_MS: u64 = 2_000;

/// 1 s stderr drain cap prevents an inherited grandchild FD from hanging session teardown indefinitely.
const STDERR_DRAIN_TIMEOUT_MS: u64 = 1_000;

/// JSON-RPC 2.0 request/response identifier supporting `null`, signed integers, and strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum JsonRpcId {
    Null,
    Number(i64),
    Text(String),
}

/// Distinguishes an omitted JSON object field (`Missing`) from an explicit
/// `null` (`Present(JsonRpcId::Null)`), which `Option<T>` conflates in Serde.
#[derive(Debug, Default)]
enum FieldPresence<T> {
    #[default]
    Missing,
    Present(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FieldPresence<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        T::deserialize(deserializer).map(Self::Present)
    }
}

impl<T> FieldPresence<T> {
    fn into_option(self) -> Option<T> {
        match self {
            Self::Missing => None,
            Self::Present(v) => Some(v),
        }
    }
}

/// Decoded incoming JSON-RPC 2.0 wire message from a provider stdout line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IncomingJsonRpc {
    Response {
        id: JsonRpcId,
        outcome: Result<Value, Value>,
    },
    Request {
        id: JsonRpcId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

#[derive(Deserialize)]
struct RawJsonRpcFrame {
    #[serde(default, rename = "jsonrpc")]
    _jsonrpc: Option<TwoPointZero>,
    #[serde(default)]
    id: FieldPresence<JsonRpcId>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

/// Parses one NDJSON line into a typed [`IncomingJsonRpc`] frame, supporting
/// integer, negative integer, null, and string request/response identifiers.
pub(crate) fn parse_jsonrpc_line(line: &str) -> Option<IncomingJsonRpc> {
    let raw: RawJsonRpcFrame = serde_json::from_str(line).ok()?;
    match (raw.method, raw.id.into_option()) {
        (None, Some(id)) => {
            let outcome = if let Some(err) = raw.error {
                Err(err)
            } else {
                Ok(raw.result.unwrap_or(Value::Null))
            };
            Some(IncomingJsonRpc::Response { id, outcome })
        }
        (Some(method), Some(id)) => Some(IncomingJsonRpc::Request {
            id,
            method,
            params: raw.params.unwrap_or_else(|| json!({})),
        }),
        (Some(method), None) => Some(IncomingJsonRpc::Notification {
            method,
            params: raw.params.unwrap_or_else(|| json!({})),
        }),
        (None, None) => None,
    }
}

#[derive(Serialize)]
struct OutgoingJsonRpcRequest<'a> {
    jsonrpc: TwoPointZero,
    id: &'a JsonRpcId,
    method: &'a str,
    params: Value,
}

#[derive(Serialize)]
struct OutgoingJsonRpcNotification<'a> {
    jsonrpc: TwoPointZero,
    method: &'a str,
    params: Value,
}

#[derive(Serialize)]
struct OutgoingJsonRpcSuccess<'a> {
    jsonrpc: TwoPointZero,
    id: &'a JsonRpcId,
    result: Value,
}

/// Wraps a provider subprocess `stdout` pipe in a length-bounded [`LinesCodec`].
pub(crate) fn bounded_line_reader<R: AsyncRead>(reader: R) -> FramedRead<R, LinesCodec> {
    FramedRead::new(
        reader,
        LinesCodec::new_with_max_length(MAX_PROVIDER_FRAME_BYTES),
    )
}

type BoxedWriter = Box<dyn AsyncWrite + Unpin + Send>;

/// Synchronized NDJSON writer over a provider subprocess `stdin` pipe.
#[derive(Clone)]
pub(crate) struct StdioWriter {
    stdin: Arc<AsyncMutex<Option<BoxedWriter>>>,
}

impl StdioWriter {
    pub(crate) fn new<W: AsyncWrite + Unpin + Send + 'static>(writer: W) -> Self {
        Self {
            stdin: Arc::new(AsyncMutex::new(Some(Box::new(writer)))),
        }
    }

    /// Writes a single newline-terminated line to the child's stdin and flushes immediately.
    pub(crate) async fn write_line(&self, line: &str) -> Result<(), ProviderError> {
        let mut guard = self.stdin.lock().await;
        let Some(pipe) = guard.as_mut() else {
            return Err(ProviderError::Closed);
        };
        pipe.write_all(line.as_bytes()).await?;
        if !line.ends_with('\n') {
            pipe.write_all(b"\n").await?;
        }
        pipe.flush().await?;
        Ok(())
    }

    /// Serializes `value` as a single JSON line and flushes it to the child's stdin.
    pub(crate) async fn write_json<T: Serialize>(&self, value: &T) -> Result<(), ProviderError> {
        let line =
            serde_json::to_string(value).map_err(|e| ProviderError::Protocol(e.to_string()))?;
        self.write_line(&line).await
    }

    /// Closes the child's stdin pipe to signal EOF.
    pub(crate) async fn close(&self) {
        let mut guard = self.stdin.lock().await;
        guard.take();
    }
}

type PendingRpcMap = Arc<Mutex<HashMap<JsonRpcId, oneshot::Sender<Result<Value, Value>>>>>;

/// Removes an in-flight RPC waiter if the call returns early on write error,
/// timeout, or task cancellation, preventing unbounded `pending` map leaks.
struct PendingRpcGuard {
    pending: PendingRpcMap,
    id: Option<JsonRpcId>,
}

impl PendingRpcGuard {
    fn new(pending: PendingRpcMap, id: JsonRpcId) -> Self {
        Self {
            pending,
            id: Some(id),
        }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for PendingRpcGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
        }
    }
}

/// Shared JSON-RPC 2.0 client over [`StdioWriter`] with RAII pending-request cleanup.
#[derive(Clone)]
pub(crate) struct JsonRpcClient {
    writer: StdioWriter,
    pending: PendingRpcMap,
    next_id: Arc<AtomicI64>,
    label: &'static str,
}

impl JsonRpcClient {
    pub(crate) fn new(writer: StdioWriter, label: &'static str) -> Self {
        Self {
            writer,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicI64::new(1)),
            label,
        }
    }

    /// Sends a JSON-RPC 2.0 request and waits up to `timeout` for its matching response.
    /// Automatically cleans up the pending entry if writing, awaiting, or cancellation fails.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ProviderError> {
        let id = JsonRpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.pending.lock() {
            map.insert(id.clone(), tx);
        }
        let mut guard = PendingRpcGuard::new(Arc::clone(&self.pending), id.clone());

        let frame = OutgoingJsonRpcRequest {
            jsonrpc: TwoPointZero,
            id: &id,
            method,
            params,
        };
        self.writer.write_json(&frame).await?;

        let waited = tokio::time::timeout(timeout, rx).await.map_err(|_| {
            ProviderError::Protocol(format!("{} RPC `{method}` timed out", self.label))
        })?;
        guard.disarm();

        match waited {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err_val)) => {
                let msg = err_val
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("RPC error");
                Err(ProviderError::Protocol(format!("{method}: {msg}")))
            }
            Err(_) => Err(ProviderError::Closed),
        }
    }

    /// Sends a JSON-RPC 2.0 notification (no response expected).
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), ProviderError> {
        let frame = OutgoingJsonRpcNotification {
            jsonrpc: TwoPointZero,
            method,
            params,
        };
        self.writer.write_json(&frame).await
    }

    /// Replies to a server-initiated JSON-RPC 2.0 request with a `result` object.
    pub(crate) async fn respond_ok(
        &self,
        id: &JsonRpcId,
        result: Value,
    ) -> Result<(), ProviderError> {
        let frame = OutgoingJsonRpcSuccess {
            jsonrpc: TwoPointZero,
            id,
            result,
        };
        self.writer.write_json(&frame).await
    }

    /// Routes an incoming JSON-RPC response to its waiting caller.
    pub(crate) fn resolve_response(&self, id: &JsonRpcId, outcome: Result<Value, Value>) -> bool {
        let waiter = self.pending.lock().ok().and_then(|mut map| map.remove(id));
        if let Some(sender) = waiter {
            // best-effort: caller may have dropped its receiver on timeout.
            let _ = sender.send(outcome);
            true
        } else {
            false
        }
    }

    /// Fails every outstanding pending request (called when stdout reaches EOF).
    pub(crate) fn fail_all_pending(&self, message: &str) {
        if let Ok(mut map) = self.pending.lock() {
            for (_, waiter) in map.drain() {
                // best-effort: wake pending callers on stream EOF.
                let _ = waiter.send(Err(json!({ "message": message })));
            }
        }
    }

    /// Closes the underlying stdin pipe.
    pub(crate) async fn close_stdin(&self) {
        self.writer.close().await;
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.lock().map(|m| m.len()).unwrap_or(0)
    }
}

/// Bounded background `stderr` tail capture handle that returns whatever bytes were
/// already collected if the pipe fails to close within the drain timeout.
pub(crate) struct StderrTailHandle {
    buf: Arc<Mutex<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
}

impl StderrTailHandle {
    /// Awaits clean `stderr` EOF up to `timeout`; on timeout, aborts the reader task and
    /// returns the rolling tail captured so far so inherited grandchild FDs never hang exit.
    pub(crate) async fn drain_bounded(mut self, timeout: Duration) -> String {
        if tokio::time::timeout(timeout, &mut self.task).await.is_err() {
            self.task.abort();
        }
        let bytes = self.buf.lock().map(|g| g.clone()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Drains `stderr` asynchronously while keeping peak memory bounded to the final
/// [`STDERR_TAIL_BYTES`] bytes.
pub(crate) fn spawn_stderr_tail_task(mut stderr: ChildStderr) -> StderrTailHandle {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_bg = Arc::clone(&buf);
    let task = tokio::spawn(async move {
        let mut chunk = [0u8; STDERR_READ_CHUNK_BYTES];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let slice = chunk.get(..n).unwrap_or(&[]);
                    if let Ok(mut tail) = buf_bg.lock() {
                        tail.extend_from_slice(slice);
                        if tail.len() > STDERR_TAIL_BYTES.saturating_mul(2) {
                            let keep_from = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                            tail.drain(..keep_from);
                        }
                    }
                }
            }
        }
        if let Ok(mut tail) = buf_bg.lock() {
            if tail.len() > STDERR_TAIL_BYTES {
                let keep_from = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                tail.drain(..keep_from);
            }
        }
    });
    StderrTailHandle { buf, task }
}

/// Reaps the confined provider child without holding any shared mutex, terminates and
/// sweeps the entire process group before draining `stderr` with a bounded timeout,
/// and returns `(exit_code, raw_stderr_tail)`.
pub(crate) async fn finalize_session_process(
    mut child: ConfinedChild,
    killer: &ProcessGroupKiller,
    stderr_handle: StderrTailHandle,
    force_terminate: bool,
) -> (Option<i32>, String) {
    let exit_code = if force_terminate {
        child.terminate_and_sweep().await;
        None
    } else {
        match tokio::time::timeout(
            Duration::from_millis(POST_STDOUT_EXIT_GRACE_MS),
            child.wait_exit_code(),
        )
        .await
        {
            Ok(code) => {
                // Sweep any orphaned descendants (which may still hold the stderr pipe open)
                // BEFORE draining stderr so inherited FDs never stall teardown.
                killer.sweep_descendants().await;
                code
            }
            Err(_) => {
                child.terminate_and_sweep().await;
                None
            }
        }
    };
    drop(child);
    let stderr_tail = stderr_handle
        .drain_bounded(Duration::from_millis(STDERR_DRAIN_TIMEOUT_MS))
        .await;
    (exit_code, stderr_tail)
}

/// Spawns the sandbox resource/idle watchdog and hooks its termination callback
/// to close stdin, optionally fire a shutdown signal, sweep the confined process group
/// via [`ProcessGroupKiller`], and emit a single terminal failure event.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_session_watchdog(
    process_mark: ProcessMark,
    limits: ResourceLimits,
    activity: ActivityTracker,
    writer: StdioWriter,
    shutdown_signal: Option<Arc<Mutex<Option<oneshot::Sender<()>>>>>,
    killer: ProcessGroupKiller,
    terminal_emitted: Arc<AtomicBool>,
    events_tx: mpsc::Sender<SessionEvent>,
) -> WatchdogHandle {
    let (wd_handle, wd_rx) = spawn_watchdog(
        process_mark,
        limits,
        activity,
        Duration::from_millis(WATCHDOG_SAMPLE_INTERVAL_MS),
    );
    tokio::spawn(async move {
        if let Ok(violation) = wd_rx.await {
            let cause = watchdog_violation_to_cause(violation);
            if !terminal_emitted.swap(true, Ordering::SeqCst) {
                if let Some(sig) = shutdown_signal {
                    if let Ok(mut guard) = sig.lock() {
                        if let Some(tx) = guard.take() {
                            // best-effort: signal ACP connection shutdown on watchdog trip.
                            let _ = tx.send(());
                        }
                    }
                }
                writer.close().await;
                killer.terminate_and_sweep().await;
                // best-effort: emit watchdog termination failure.
                let _ = events_tx
                    .send(SessionEvent::Ended(SessionEnd::Failed(cause)))
                    .await;
            }
        }
    });
    wd_handle
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[test]
    fn parse_jsonrpc_line_handles_string_and_negative_ids() {
        let req = parse_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":"req-abc","method":"item/approval","params":{"k":1}}"#,
        )
        .unwrap();
        assert_eq!(
            req,
            IncomingJsonRpc::Request {
                id: JsonRpcId::Text("req-abc".to_string()),
                method: "item/approval".to_string(),
                params: json!({"k": 1}),
            }
        );

        let resp_str =
            parse_jsonrpc_line(r#"{"jsonrpc":"2.0","id":"req-abc","result":{"ok":true}}"#).unwrap();
        assert_eq!(
            resp_str,
            IncomingJsonRpc::Response {
                id: JsonRpcId::Text("req-abc".to_string()),
                outcome: Ok(json!({"ok": true})),
            }
        );

        let resp_neg = parse_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":-7,"error":{"code":-32600,"message":"bad"}}"#,
        )
        .unwrap();
        assert_eq!(
            resp_neg,
            IncomingJsonRpc::Response {
                id: JsonRpcId::Number(-7),
                outcome: Err(json!({"code": -32600, "message": "bad"})),
            }
        );

        let notif = parse_jsonrpc_line(r#"{"jsonrpc":"2.0","method":"turn/completed"}"#).unwrap();
        assert_eq!(
            notif,
            IncomingJsonRpc::Notification {
                method: "turn/completed".to_string(),
                params: json!({}),
            }
        );

        let resp_null = parse_jsonrpc_line(
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#,
        )
        .unwrap();
        assert_eq!(
            resp_null,
            IncomingJsonRpc::Response {
                id: JsonRpcId::Null,
                outcome: Err(json!({"code": -32700, "message": "Parse error"})),
            }
        );

        let req_null =
            parse_jsonrpc_line(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#).unwrap();
        assert_eq!(
            req_null,
            IncomingJsonRpc::Request {
                id: JsonRpcId::Null,
                method: "ping".to_string(),
                params: json!({}),
            }
        );
    }

    #[tokio::test]
    async fn pending_rpc_entry_is_cleaned_up_on_timeout_and_closed_stdin() {
        let (writer_end, _reader_end) = tokio::io::duplex(4096);
        let client = JsonRpcClient::new(StdioWriter::new(writer_end), "test");

        // Timed-out call must remove its waiter from `pending`.
        let err = client
            .call("slow/method", json!({}), Duration::from_millis(25))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert_eq!(
            client.pending_len(),
            0,
            "timed-out RPC waiter must not leak in pending map"
        );

        // Write error after stdin closes must also remove its waiter from `pending`.
        client.close_stdin().await;
        let err2 = client
            .call("after/close", json!({}), Duration::from_millis(25))
            .await
            .unwrap_err();
        assert!(matches!(err2, ProviderError::Closed));
        assert_eq!(
            client.pending_len(),
            0,
            "failed-write RPC waiter must not leak in pending map"
        );
    }

    #[tokio::test]
    async fn bounded_line_reader_rejects_oversized_frame() {
        let (mut writer_end, reader_end) = tokio::io::duplex(4096);
        let payload = format!("{}\n", "a".repeat(2048));
        writer_end.write_all(payload.as_bytes()).await.unwrap();
        drop(writer_end);

        let mut reader = FramedRead::new(reader_end, LinesCodec::new_with_max_length(512));
        let item = reader.next().await.unwrap();
        assert!(item.is_err(), "oversized frame must error instead of OOM");
    }
}
