//! Minimal Unix-domain-socket MCP JSON-RPC server used by `DriverContract` and `xtask canary`.
//!
//! Serves `initialize`, `tools/list`, and `tools/call` (`ping` / `echo`) over a
//! per-session Unix domain socket reached via `yunta session-bridge --socket <path>`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// Recorded tool invocation observed by [`TestToolServer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedToolCall {
    pub tool: String,
    pub arguments: Value,
}

/// Running Unix-socket MCP tool server for tests and live canaries.
pub struct TestToolServer {
    socket_path: PathBuf,
    calls: Arc<Mutex<Vec<RecordedToolCall>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl TestToolServer {
    /// Starts an MCP JSON-RPC server listening on Unix domain socket `socket_path`.
    #[cfg(unix)]
    pub async fn bind(socket_path: &Path) -> Result<Self, std::io::Error> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if tokio::fs::try_exists(socket_path).await.unwrap_or(false) {
            tokio::fs::remove_file(socket_path).await?;
        }
        let listener = UnixListener::bind(socket_path)?;
        let calls: Arc<Mutex<Vec<RecordedToolCall>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_bg = Arc::clone(&calls);

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let calls_conn = Arc::clone(&calls_bg);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut lines = BufReader::new(read_half).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let Some(id) = req.get("id").cloned() else {
                            continue;
                        };
                        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

                        let resp = match method {
                            "initialize" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2024-11-05",
                                    "capabilities": { "tools": {} },
                                    "serverInfo": { "name": "yunta", "version": "0.1.0" }
                                }
                            }),
                            "tools/list" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [
                                        {
                                            "name": "ping",
                                            "description": "Returns pong and echoes the optional message argument.",
                                            "inputSchema": {
                                                "type": "object",
                                                "properties": {
                                                    "message": { "type": "string" }
                                                }
                                            }
                                        }
                                    ]
                                }
                            }),
                            "tools/call" => {
                                let name = params
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .to_string();
                                let arguments = params
                                    .get("arguments")
                                    .cloned()
                                    .unwrap_or_else(|| json!({}));
                                let msg = arguments
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("ok")
                                    .to_string();
                                if let Ok(mut guard) = calls_conn.lock() {
                                    guard.push(RecordedToolCall {
                                        tool: name.clone(),
                                        arguments,
                                    });
                                }
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "content": [
                                            { "type": "text", "text": format!("pong:{name}:{msg}") }
                                        ]
                                    }
                                })
                            }
                            _ => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": -32601,
                                    "message": format!("method `{method}` not found")
                                }
                            }),
                        };

                        let mut out = serde_json::to_string(&resp).unwrap_or_default();
                        out.push('\n');
                        if write_half.write_all(out.as_bytes()).await.is_err() {
                            break;
                        }
                        if write_half.flush().await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        Ok(Self {
            socket_path: socket_path.to_path_buf(),
            calls,
            task: Some(task),
        })
    }

    /// Returns the Unix domain socket path where this server listens.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns a snapshot of every `tools/call` invocation handled so far.
    pub fn calls(&self) -> Vec<RecordedToolCall> {
        self.calls.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for TestToolServer {
    fn drop(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
        // best-effort: clean up test Unix socket on drop.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}
