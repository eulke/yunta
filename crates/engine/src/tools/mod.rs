//! Per-session Unix-domain-socket MCP run-tool server (`session-bridge` endpoint).
//!
//! Exposes only the [`yunta_contract::tools::RunTool`] subset authorized for the
//! active node visit with full JSON schemas (`tools/list`), stores every tool
//! output in [`BlobStore`] before returning, returns structured [`ToolRefusal`]
//! results (including [`RuleId::ToolNotOffered`], never transport errors) on
//! rule violations, and supports `read` with bounded 1-based line slicing.

pub mod schemas;
pub mod session_handler;
pub mod validate;

#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
pub use yunta_contract::tools::RunTool;
#[cfg(unix)]
use yunta_domain::id::Digest;
#[cfg(unix)]
use yunta_exec::distill::{slice_text, DEFAULT_TOOL_OUTPUT_INLINE_BYTES};
use yunta_store::traits::BlobStore;

use crate::knowledge::KnowledgeRegistry;
#[cfg(unix)]
use crate::tools::schemas::tool_descriptor;

/// Default line count returned by `read` when `max_lines` is omitted.
#[cfg(unix)]
const DEFAULT_READ_MAX_LINES: usize = 120;

/// Line preview length emitted when a tool output exceeds the inline ceiling.
#[cfg(unix)]
const TRUNCATED_PREVIEW_LINES: usize = 80;

/// Callback trait handled by the engine for stateful run-tool invocations.
pub trait RunToolHandler: Send + Sync {
    fn handle(&self, tool: RunTool, arguments: Value) -> Result<Value, ToolRefusal>;
}

/// Built-in [`RunToolHandler`] serving RBAC-enforced `search_knowledge` and
/// 1-based line-range `read_knowledge` calls directly against [`KnowledgeRegistry`].
pub struct KnowledgeRunToolHandler {
    registry: Arc<KnowledgeRegistry>,
    project_id: String,
    actor_groups: Vec<String>,
}

impl KnowledgeRunToolHandler {
    /// Creates a knowledge run-tool handler scoped to `project_id` and `actor_groups`.
    pub fn new(
        registry: Arc<KnowledgeRegistry>,
        project_id: impl Into<String>,
        actor_groups: Vec<String>,
    ) -> Self {
        Self {
            registry,
            project_id: project_id.into(),
            actor_groups,
        }
    }
}

impl RunToolHandler for KnowledgeRunToolHandler {
    fn handle(&self, tool: RunTool, arguments: Value) -> Result<Value, ToolRefusal> {
        match tool {
            RunTool::SearchKnowledge => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let source_id = arguments
                    .get("source_id")
                    .and_then(Value::as_str)
                    .map(String::from);
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok());
                let res = self
                    .registry
                    .search(
                        &yunta_protocol::methods::KnowledgeSearchParams {
                            query,
                            project_id: Some(self.project_id.clone()),
                            actor_groups: self.actor_groups.clone(),
                            source_id,
                            limit,
                        },
                        None,
                    )
                    .map_err(|e| ToolRefusal {
                        rule: RuleId::Shape,
                        why: e.fix,
                        remedy: "check source_id and query arguments".to_string(),
                    })?;
                serde_json::to_value(res).map_err(|e| ToolRefusal {
                    rule: RuleId::Shape,
                    why: e.to_string(),
                    remedy: "retry with valid UTF-8 query".to_string(),
                })
            }
            RunTool::ReadKnowledge => {
                let source_id = arguments
                    .get("source_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let path = arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let start_line = arguments
                    .get("start_line")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok());
                let max_lines = arguments
                    .get("max_lines")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok());
                let res = self
                    .registry
                    .get(
                        &yunta_protocol::methods::KnowledgeGetParams {
                            source_id,
                            path,
                            start_line,
                            max_lines,
                            project_id: Some(self.project_id.clone()),
                            actor_groups: self.actor_groups.clone(),
                        },
                        None,
                    )
                    .map_err(|e| ToolRefusal {
                        rule: RuleId::Shape,
                        why: e.fix,
                        remedy: "pass a valid authorized source_id and relative document path"
                            .to_string(),
                    })?;
                serde_json::to_value(res).map_err(|e| ToolRefusal {
                    rule: RuleId::Shape,
                    why: e.to_string(),
                    remedy: "retry with valid line range".to_string(),
                })
            }
            other => Err(refusal(
                RuleId::ToolNotOffered,
                Some(&format!(
                    "tool `{}` is not handled by KnowledgeRunToolHandler",
                    other.as_str()
                )),
            )),
        }
    }
}

/// Running per-session Unix-socket MCP server for one live agent session.
pub struct RunToolServer {
    socket_path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RunToolServer {
    /// Binds a Unix-socket MCP tool server offering strictly `allowed_tools` with the default
    /// inline response ceiling.
    #[cfg(unix)]
    pub async fn bind<B: BlobStore + Send + Sync + 'static>(
        socket_path: &Path,
        allowed_tools: Vec<RunTool>,
        handler: Arc<dyn RunToolHandler>,
        blobs: Arc<B>,
        max_object_bytes: u64,
    ) -> Result<Self, std::io::Error> {
        Self::bind_with_inline_limit(
            socket_path,
            allowed_tools,
            handler,
            blobs,
            max_object_bytes,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
        )
        .await
    }

    /// Binds a Unix-socket MCP tool server offering strictly `allowed_tools` with a configured
    /// `inline_limit_bytes` ceiling (`limits.tool_output_inline`).
    #[cfg(unix)]
    pub async fn bind_with_inline_limit<B: BlobStore + Send + Sync + 'static>(
        socket_path: &Path,
        allowed_tools: Vec<RunTool>,
        handler: Arc<dyn RunToolHandler>,
        blobs: Arc<B>,
        max_object_bytes: u64,
        inline_limit_bytes: usize,
    ) -> Result<Self, std::io::Error> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if tokio::fs::try_exists(socket_path).await.unwrap_or(false) {
            tokio::fs::remove_file(socket_path).await?;
        }

        let listener = UnixListener::bind(socket_path)?;
        let perms = Permissions::from_mode(0o600);
        tokio::fs::set_permissions(socket_path, perms).await?;

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let tools_c = allowed_tools.clone();
                let handler_c = Arc::clone(&handler);
                let blobs_c = Arc::clone(&blobs);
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
                                    "serverInfo": { "name": "yunta", "version": env!("CARGO_PKG_VERSION") }
                                }
                            }),
                            "tools/list" => {
                                let tool_defs: Vec<Value> = tools_c
                                    .iter()
                                    .map(|&t| {
                                        let (desc, schema) = tool_descriptor(t);
                                        json!({
                                            "name": t.as_str(),
                                            "description": desc,
                                            "inputSchema": schema
                                        })
                                    })
                                    .collect();
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "tools": tool_defs }
                                })
                            }
                            "tools/call" => {
                                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                                let arguments = params
                                    .get("arguments")
                                    .cloned()
                                    .unwrap_or_else(|| json!({}));
                                let tools_dispatch = tools_c.clone();
                                let handler_dispatch = Arc::clone(&handler_c);
                                let blobs_dispatch = Arc::clone(&blobs_c);
                                let name_owned = name.to_string();
                                // Run handler on blocking thread pool so synchronous command/git checks never block Tokio workers.
                                let payload = tokio::task::spawn_blocking(move || {
                                    dispatch_tool_call(
                                        &name_owned,
                                        arguments,
                                        &tools_dispatch,
                                        &handler_dispatch,
                                        blobs_dispatch.as_ref(),
                                        max_object_bytes,
                                        inline_limit_bytes,
                                    )
                                })
                                .await
                                .unwrap_or_else(|e| {
                                    serde_json::to_string(&json!({
                                        "refused": refusal(RuleId::Shape, Some(&e.to_string()))
                                    }))
                                    .unwrap_or_default()
                                });
                                let structured: Value =
                                    serde_json::from_str(&payload).unwrap_or_else(|_| json!({}));
                                let is_error = structured.get("refused").is_some();
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "isError": is_error,
                                        "structuredContent": structured,
                                        "content": [{ "type": "text", "text": payload }]
                                    }
                                })
                            }
                            _ => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32601, "message": format!("unknown method `{method}`") }
                            }),
                        };

                        let mut raw = serde_json::to_string(&resp).unwrap_or_default();
                        raw.push('\n');
                        if write_half.write_all(raw.as_bytes()).await.is_err() {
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
            task: Some(task),
        })
    }

    /// Fallback on platforms without Unix domain sockets.
    #[cfg(not(unix))]
    pub async fn bind<B: BlobStore + Send + Sync + 'static>(
        socket_path: &Path,
        allowed_tools: Vec<RunTool>,
        handler: Arc<dyn RunToolHandler>,
        blobs: Arc<B>,
        max_object_bytes: u64,
    ) -> Result<Self, std::io::Error> {
        Self::bind_with_inline_limit(
            socket_path,
            allowed_tools,
            handler,
            blobs,
            max_object_bytes,
            0,
        )
        .await
    }

    /// Fallback on platforms without Unix domain sockets.
    #[cfg(not(unix))]
    pub async fn bind_with_inline_limit<B: BlobStore + Send + Sync + 'static>(
        _socket_path: &Path,
        _allowed_tools: Vec<RunTool>,
        _handler: Arc<dyn RunToolHandler>,
        _blobs: Arc<B>,
        _max_object_bytes: u64,
        _inline_limit_bytes: usize,
    ) -> Result<Self, std::io::Error> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix domain sockets are required for session tool servers",
        ))
    }

    /// Returns the Unix domain socket path where this server listens.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for RunToolServer {
    fn drop(&mut self) {
        if let Some(h) = self.task.take() {
            h.abort();
        }
        // best-effort: remove temporary tool socket file on drop.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
fn dispatch_tool_call<B: BlobStore>(
    name: &str,
    arguments: Value,
    allowed: &[RunTool],
    handler: &Arc<dyn RunToolHandler>,
    blobs: &B,
    max_object_bytes: u64,
    inline_limit_bytes: usize,
) -> String {
    let inline_limit = if inline_limit_bytes == 0 {
        DEFAULT_TOOL_OUTPUT_INLINE_BYTES
    } else {
        inline_limit_bytes
    };
    let Some(tool) = allowed.iter().copied().find(|t| t.as_str() == name) else {
        let r = refusal(
            RuleId::ToolNotOffered,
            Some(&format!("tool `{name}` is not offered for this node visit")),
        );
        return serde_json::to_string(&json!({ "refused": r })).unwrap_or_default();
    };

    if tool == RunTool::Read {
        return handle_read_tool(&arguments, blobs, inline_limit);
    }

    match handler.handle(tool, arguments) {
        Ok(val) => {
            let serialized = serde_json::to_string(&val).unwrap_or_default();
            // Store every tool result before answering so `read` can re-read it by digest.
            let digest = blobs
                .put(serialized.as_bytes(), max_object_bytes)
                .ok()
                .map(|d| d.to_string());
            if serialized.len() <= inline_limit {
                serde_json::to_string(&json!({
                    "ok": true,
                    "digest": digest,
                    "result": val,
                }))
                .unwrap_or_default()
            } else {
                let preview =
                    slice_text(&serialized, 1, TRUNCATED_PREVIEW_LINES, None, inline_limit);
                serde_json::to_string(&json!({
                    "ok": true,
                    "digest": digest,
                    "truncated": true,
                    "preview": preview,
                }))
                .unwrap_or_default()
            }
        }
        Err(r) => serde_json::to_string(&json!({ "refused": r })).unwrap_or_default(),
    }
}

#[cfg(unix)]
fn handle_read_tool<B: BlobStore>(arguments: &Value, blobs: &B, inline_limit: usize) -> String {
    let digest_str = arguments
        .get("digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(digest) = Digest::parse(digest_str) else {
        let r = ToolRefusal {
            rule: RuleId::Shape,
            why: format!("`{digest_str}` is not a valid sha256 digest"),
            remedy: "pass a `sha256:...` digest returned by an earlier tool call".to_string(),
        };
        return serde_json::to_string(&json!({ "refused": r })).unwrap_or_default();
    };
    let Ok(bytes) = blobs.get(&digest) else {
        let r = ToolRefusal {
            rule: RuleId::Shape,
            why: format!("object `{digest}` was not found"),
            remedy: "verify the digest came from this run".to_string(),
        };
        return serde_json::to_string(&json!({ "refused": r })).unwrap_or_default();
    };
    let text = String::from_utf8_lossy(&bytes);
    let start = arguments
        .get("start_line")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(1);
    let max_lines = arguments
        .get("max_lines")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(DEFAULT_READ_MAX_LINES);
    let grep = arguments.get("grep").and_then(Value::as_str);
    let sliced = slice_text(&text, start, max_lines, grep, inline_limit);
    serde_json::to_string(&json!({
        "ok": true,
        "digest": digest.as_str(),
        "content": sliced,
    }))
    .unwrap_or_default()
}
