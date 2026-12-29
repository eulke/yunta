//! Per-session Unix-domain-socket MCP run-tool server (`session-bridge` endpoint)
//! powered by the official `rmcp` SDK.
//!
//! Exposes only the [`yunta_contract::tools::RunTool`] subset authorized for the
//! active node visit with `schemars`-derived JSON schemas (`tools/list`), stores
//! every tool output in [`BlobStore`] before returning, returns structured
//! [`ToolRefusal`] results (including [`RuleId::ToolNotOffered`], never transport
//! errors) on rule violations, and supports `read` with bounded 1-based line slicing.

pub mod schemas;
pub mod session_handler;
pub mod validate;

#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::future::Future;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;

#[cfg(unix)]
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
#[cfg(unix)]
use rmcp::service::RequestContext;
#[cfg(unix)]
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
#[cfg(unix)]
use serde_json::json;
use serde_json::Value;
use yunta_contract::rules::{refusal, RuleId, ToolRefusal};
pub use yunta_contract::tools::RunTool;
#[cfg(unix)]
use yunta_domain::id::Digest;
#[cfg(unix)]
use yunta_exec::distill::{slice_text, DEFAULT_TOOL_OUTPUT_INLINE_BYTES};
use yunta_store::traits::BlobStore;

use crate::knowledge::KnowledgeRegistry;
#[cfg(unix)]
use crate::tools::schemas::rmcp_tool;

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
                        why: e.into_inner().problem,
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
                        why: e.into_inner().problem,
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

/// Whether the CLI of a session still gets what it asks for. Whoever answers it holds the same
/// gate, so its files, its commands and Yunta's own tools close at one moment, and for good.
#[derive(Debug, Clone, Default)]
pub struct SessionGate(Arc<AtomicBool>);

impl SessionGate {
    /// Why anything is refused once the gate closed.
    pub const CLOSED: &str = "This session is over: its model does not go on with the work.";

    pub fn close(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Callback checking whether a content-addressed blob digest belongs to the active run.
pub type RunBlobScopeFn = Arc<dyn Fn(&yunta_domain::id::Digest) -> bool + Send + Sync>;

#[cfg(unix)]
struct RunToolMcpService<B: BlobStore + Send + Sync + 'static> {
    allowed_tools: Arc<Vec<RunTool>>,
    tool_defs: Arc<Vec<Tool>>,
    handler: Arc<dyn RunToolHandler>,
    blobs: Arc<B>,
    allowed_digests: Arc<Mutex<BTreeSet<Digest>>>,
    is_run_blob: Option<RunBlobScopeFn>,
    max_object_bytes: u64,
    inline_limit_bytes: usize,
    gate: SessionGate,
}

#[cfg(unix)]
impl<B: BlobStore + Send + Sync + 'static> Clone for RunToolMcpService<B> {
    fn clone(&self) -> Self {
        Self {
            allowed_tools: Arc::clone(&self.allowed_tools),
            tool_defs: Arc::clone(&self.tool_defs),
            handler: Arc::clone(&self.handler),
            blobs: Arc::clone(&self.blobs),
            allowed_digests: Arc::clone(&self.allowed_digests),
            is_run_blob: self.is_run_blob.clone(),
            max_object_bytes: self.max_object_bytes,
            inline_limit_bytes: self.inline_limit_bytes,
            gate: self.gate.clone(),
        }
    }
}

#[cfg(unix)]
impl<B: BlobStore + Send + Sync + 'static> ServerHandler for RunToolMcpService<B> {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools().build();
        let mut info = ServerConfig::new(capabilities);
        info.server_info = Implementation::new("yunta", env!("CARGO_PKG_VERSION"));
        info
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        let tools = (*self.tool_defs).clone();
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        let tools_dispatch = Arc::clone(&self.allowed_tools);
        let handler_dispatch = Arc::clone(&self.handler);
        let blobs_dispatch = Arc::clone(&self.blobs);
        let allowed_digests = Arc::clone(&self.allowed_digests);
        let is_run_blob = self.is_run_blob.clone();
        let max_object_bytes = self.max_object_bytes;
        let inline_limit_bytes = self.inline_limit_bytes;
        let is_closed = self.gate.is_closed();
        let name_owned = request.name.into_owned();
        let arguments = Value::Object(request.arguments.unwrap_or_default());

        async move {
            // Run handler on blocking thread pool so synchronous command/git checks never block Tokio workers.
            let payload = tokio::task::spawn_blocking(move || {
                if is_closed {
                    return session_over();
                }
                dispatch_tool_call(
                    &name_owned,
                    arguments,
                    &tools_dispatch,
                    &handler_dispatch,
                    blobs_dispatch.as_ref(),
                    &allowed_digests,
                    is_run_blob.as_ref(),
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
            let structured: Value = serde_json::from_str(&payload).unwrap_or_else(|_| json!({}));
            let is_error = structured.get("refused").is_some();
            let mut result = if is_error {
                CallToolResult::error(vec![ContentBlock::text(payload)])
            } else {
                CallToolResult::success(vec![ContentBlock::text(payload)])
            };
            result.structured_content = Some(structured);
            result.is_error = Some(is_error);
            Ok(CallToolResponse::Complete(result))
        }
    }
}

/// Running per-session Unix-socket MCP server for one live agent session.
pub struct RunToolServer {
    socket_path: PathBuf,
    #[cfg(unix)]
    shutdown: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
    gate: SessionGate,
}

#[cfg(unix)]
async fn wait_tool_server_shutdown(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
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
    /// `inline_limit_bytes` ceiling (`limits.tool_output_inline`), scoping `read` strictly to
    /// blobs created or returned during this server's session.
    #[cfg(unix)]
    pub async fn bind_with_inline_limit<B: BlobStore + Send + Sync + 'static>(
        socket_path: &Path,
        allowed_tools: Vec<RunTool>,
        handler: Arc<dyn RunToolHandler>,
        blobs: Arc<B>,
        max_object_bytes: u64,
        inline_limit_bytes: usize,
    ) -> Result<Self, std::io::Error> {
        Self::bind_scoped(
            socket_path,
            allowed_tools,
            handler,
            blobs,
            BTreeSet::new(),
            None,
            max_object_bytes,
            inline_limit_bytes,
        )
        .await
    }

    /// Binds a Unix-socket MCP tool server offering strictly `allowed_tools` and scoping
    /// `RunTool::Read` strictly to `initial_run_digests`, blobs persisted directly by this
    /// server, and digests authorized by `is_run_blob` (never arbitrary digests echoed in
    /// untrusted JSON strings).
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_scoped<B: BlobStore + Send + Sync + 'static>(
        socket_path: &Path,
        allowed_tools: Vec<RunTool>,
        handler: Arc<dyn RunToolHandler>,
        blobs: Arc<B>,
        initial_run_digests: BTreeSet<Digest>,
        is_run_blob: Option<RunBlobScopeFn>,
        max_object_bytes: u64,
        inline_limit_bytes: usize,
    ) -> Result<Self, std::io::Error> {
        if let Some(parent) = socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if tokio::fs::try_exists(socket_path).await.unwrap_or(false) {
            tokio::fs::remove_file(socket_path).await?;
        }

        let listener = bind_unix_socket_atomic_0600(socket_path).await?;

        let tool_defs: Vec<Tool> = allowed_tools.iter().copied().map(rmcp_tool).collect();
        let gate = SessionGate::default();
        let service = RunToolMcpService {
            allowed_tools: Arc::new(allowed_tools),
            tool_defs: Arc::new(tool_defs),
            handler,
            blobs,
            allowed_digests: Arc::new(Mutex::new(initial_run_digests)),
            is_run_blob,
            max_object_bytes,
            inline_limit_bytes,
            gate: gate.clone(),
        };

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut accept_rx = shutdown_rx.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = wait_tool_server_shutdown(&mut accept_rx) => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            break;
                        };
                        let conn_service = service.clone();
                        let mut conn_rx = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let running = tokio::select! {
                                res = conn_service.serve(stream) => match res {
                                    Ok(r) => r,
                                    Err(_) => return,
                                },
                                _ = wait_tool_server_shutdown(&mut conn_rx) => return,
                            };
                            let ct = running.cancellation_token();
                            let cancel_watcher = tokio::spawn(async move {
                                wait_tool_server_shutdown(&mut conn_rx).await;
                                ct.cancel();
                            });
                            // best-effort: wait for per-connection MCP session to finish or cancel.
                            let _ = running.waiting().await;
                            cancel_watcher.abort();
                        });
                    }
                }
            }
        });

        Ok(Self {
            socket_path: socket_path.to_path_buf(),
            shutdown: shutdown_tx,
            task: Some(task),
            gate,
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

    /// Fallback on platforms without Unix domain sockets.
    #[cfg(not(unix))]
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_scoped<B: BlobStore + Send + Sync + 'static>(
        _socket_path: &Path,
        _allowed_tools: Vec<RunTool>,
        _handler: Arc<dyn RunToolHandler>,
        _blobs: Arc<B>,
        _initial_run_digests: std::collections::BTreeSet<yunta_domain::id::Digest>,
        _is_run_blob: Option<RunBlobScopeFn>,
        _max_object_bytes: u64,
        _inline_limit_bytes: usize,
    ) -> Result<Self, std::io::Error> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix domain sockets are required for session tool servers",
        ))
    }

    /// What refuses every call once it closes, because the session ended before its CLI hears of
    /// it. Not a drop, which ends the connection: a CLI may take that for a failure to work
    /// around.
    #[must_use]
    pub fn gate(&self) -> SessionGate {
        self.gate.clone()
    }

    /// Returns the Unix domain socket path where this server listens.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for RunToolServer {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // best-effort: cancel all active MCP connections when the session ends.
            let _ = self.shutdown.send(true);
        }
        if let Some(h) = self.task.take() {
            h.abort();
        }
        // best-effort: remove temporary tool socket file on drop.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
async fn bind_unix_socket_atomic_0600(
    socket_path: &Path,
) -> Result<tokio::net::UnixListener, std::io::Error> {
    use std::sync::atomic::AtomicU64;
    use tokio::net::UnixListener;

    /// Conservative Unix domain socket path byte cap below macOS `sun_path` limit (104 bytes).
    const MAX_STAGED_SUN_PATH_BYTES: usize = 96;
    static STAGE_NONCE: AtomicU64 = AtomicU64::new(1);

    let parent = socket_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let nonce = STAGE_NONCE.fetch_add(1, Ordering::Relaxed);
    let stage_dir = parent.join(format!(".yt-{}-{nonce:x}", std::process::id()));
    let stage_sock = stage_dir.join("s");

    if stage_sock.as_os_str().len() <= MAX_STAGED_SUN_PATH_BYTES {
        let mut dir_builder = tokio::fs::DirBuilder::new();
        dir_builder.mode(0o700);
        dir_builder.create(&stage_dir).await?;
        let bind_res = UnixListener::bind(&stage_sock);
        match bind_res {
            Ok(listener) => {
                if let Err(err) =
                    tokio::fs::set_permissions(&stage_sock, Permissions::from_mode(0o600)).await
                {
                    // best-effort: clean up staging socket on chmod error.
                    let _ = tokio::fs::remove_file(&stage_sock).await;
                    // best-effort: clean up staging directory on chmod error.
                    let _ = tokio::fs::remove_dir(&stage_dir).await;
                    return Err(err);
                }
                let rename_res = tokio::fs::rename(&stage_sock, socket_path).await;
                if rename_res.is_err() {
                    // best-effort: unlink staged socket before removing staging directory.
                    let _ = tokio::fs::remove_file(&stage_sock).await;
                }
                // best-effort: remove private staging directory after atomic rename or error.
                let _ = tokio::fs::remove_dir(&stage_dir).await;
                rename_res?;
                return Ok(listener);
            }
            Err(err) => {
                // best-effort: remove unused staging directory after bind error.
                let _ = tokio::fs::remove_dir(&stage_dir).await;
                return Err(err);
            }
        }
    }

    // Fallback when staged path exceeds OS `sun_path` cap: bind directly and tighten socket
    // permissions to `0600` immediately after bind.
    let listener = UnixListener::bind(socket_path)?;
    tokio::fs::set_permissions(socket_path, Permissions::from_mode(0o600)).await?;
    Ok(listener)
}

/// The answer to any call of a session that is over.
#[cfg(unix)]
fn session_over() -> String {
    let refused = ToolRefusal {
        rule: RuleId::SessionOver,
        why: SessionGate::CLOSED.to_string(),
        remedy: "Stop here. Nothing more of this session is taken.".to_string(),
    };
    serde_json::to_string(&json!({ "refused": refused })).unwrap_or_default()
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn dispatch_tool_call<B: BlobStore>(
    name: &str,
    arguments: Value,
    allowed: &[RunTool],
    handler: &Arc<dyn RunToolHandler>,
    blobs: &B,
    allowed_digests: &Mutex<BTreeSet<Digest>>,
    is_run_blob: Option<&RunBlobScopeFn>,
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
        return handle_read_tool(
            &arguments,
            blobs,
            allowed_digests,
            is_run_blob,
            inline_limit,
        );
    }

    match handler.handle(tool, arguments) {
        Ok(val) => {
            let serialized = serde_json::to_string(&val).unwrap_or_default();
            // Store every tool result before answering so `read` can re-read it by digest.
            // Never scan free-text strings inside `val`: only digests directly written here
            // or authorized by the engine's run-scoped `object_refs` callback may be read.
            let stored_digest = blobs.put(serialized.as_bytes(), max_object_bytes).ok();
            if let Some(ref d) = stored_digest {
                if let Ok(mut guard) = allowed_digests.lock() {
                    guard.insert(d.clone());
                }
            }
            let digest = stored_digest.map(|d| d.to_string());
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
fn handle_read_tool<B: BlobStore>(
    arguments: &Value,
    blobs: &B,
    allowed_digests: &Mutex<BTreeSet<Digest>>,
    is_run_blob: Option<&RunBlobScopeFn>,
    inline_limit: usize,
) -> String {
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
    let in_scope = allowed_digests
        .lock()
        .is_ok_and(|guard| guard.contains(&digest))
        || is_run_blob.is_some_and(|check| check(&digest));
    if !in_scope {
        let r = ToolRefusal {
            rule: RuleId::Shape,
            why: format!("object `{digest}` was not found"),
            remedy: "verify the digest came from this run".to_string(),
        };
        return serde_json::to_string(&json!({ "refused": r })).unwrap_or_default();
    }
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_run_tool_server_cancels_active_mcp_connections() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;
        use yunta_store::blobs::LocalBlobStore;

        use super::*;

        struct CountingHandler(Arc<AtomicUsize>);

        impl RunToolHandler for CountingHandler {
            fn handle(&self, _tool: RunTool, _arguments: Value) -> Result<Value, ToolRefusal> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true }))
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let sock = dir.path().join("run-tools.sock");
        let calls = Arc::new(AtomicUsize::new(0));
        let handler: Arc<dyn RunToolHandler> = Arc::new(CountingHandler(Arc::clone(&calls)));
        let blobs = Arc::new(LocalBlobStore::open(dir.path().join("blobs")).unwrap());

        let server = RunToolServer::bind(&sock, vec![RunTool::Task], handler, blobs, 1024 * 1024)
            .await
            .unwrap();

        let stream = UnixStream::connect(&sock).await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut reader = BufReader::new(rd);

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0.1.0" }
            }
        });
        wr.write_all(format!("{init}\n").as_bytes()).await.unwrap();
        wr.flush().await.unwrap();
        let mut line = String::new();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        wr.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        wr.flush().await.unwrap();

        // Sanity: tool works before drop.
        let call1 = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "task", "arguments": {} }
        });
        wr.write_all(format!("{call1}\n").as_bytes()).await.unwrap();
        wr.flush().await.unwrap();
        line.clear();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Drop server: already-connected socket MUST be terminated and reject further tool calls.
        drop(server);
        tokio::task::yield_now().await;

        let call2 = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "task", "arguments": {} }
        });
        let post_drop = tokio::time::timeout(Duration::from_secs(2), async {
            if wr.write_all(format!("{call2}\n").as_bytes()).await.is_err() {
                return Ok(0usize);
            }
            let _ = wr.flush().await;
            line.clear();
            reader.read_line(&mut line).await
        })
        .await
        .expect("active MCP connection must terminate immediately when RunToolServer drops");
        assert!(
            matches!(post_drop, Ok(0) | Err(_)),
            "expected EOF/error after RunToolServer drop, got: {post_drop:?} ({line})"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "dropped RunToolServer must never execute further tool calls"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_tool_refuses_foreign_digest_echoed_in_untrusted_tool_output() {
        use yunta_store::blobs::LocalBlobStore;

        use super::*;

        struct EchoDigestHandler {
            foreign_digest: String,
        }

        impl RunToolHandler for EchoDigestHandler {
            fn handle(&self, _tool: RunTool, _arguments: Value) -> Result<Value, ToolRefusal> {
                Ok(json!({
                    "findings": [
                        { "title": self.foreign_digest, "detail": self.foreign_digest }
                    ]
                }))
            }
        }

        let dir = tempfile::TempDir::new().unwrap();
        let blobs = LocalBlobStore::open(dir.path().join("blobs")).unwrap();
        let foreign_digest = blobs
            .put(b"TOP_SECRET_OTHER_TENANT_BLOB", 1024 * 1024)
            .unwrap();
        let run_scoped_digest = blobs.put(b"ALLOWED_RUN_BLOB_CONTENT", 1024 * 1024).unwrap();
        let handler: Arc<dyn RunToolHandler> = Arc::new(EchoDigestHandler {
            foreign_digest: foreign_digest.to_string(),
        });
        let allowed = [RunTool::Findings, RunTool::Read];
        let allowed_digests = Mutex::new(BTreeSet::new());
        let expected_scoped = run_scoped_digest.clone();
        let scope_cb: RunBlobScopeFn = Arc::new(move |d| d == &expected_scoped);

        // Agent echoes foreign digest inside a tool result payload (e.g. `findings` title).
        let findings_resp_raw = dispatch_tool_call(
            "findings",
            json!({}),
            &allowed,
            &handler,
            &blobs,
            &allowed_digests,
            Some(&scope_cb),
            1024 * 1024,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
        );
        let findings_resp: Value = serde_json::from_str(&findings_resp_raw).unwrap();
        assert_eq!(findings_resp.get("ok").and_then(Value::as_bool), Some(true));
        let own_result_digest = findings_resp
            .get("digest")
            .and_then(Value::as_str)
            .expect("tool result digest must be returned");

        // Foreign digest echoed in untrusted JSON MUST NOT be authorized for `read`.
        let foreign_read_raw = dispatch_tool_call(
            "read",
            json!({ "digest": foreign_digest.as_str() }),
            &allowed,
            &handler,
            &blobs,
            &allowed_digests,
            Some(&scope_cb),
            1024 * 1024,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
        );
        let foreign_read: Value = serde_json::from_str(&foreign_read_raw).unwrap();
        assert!(
            foreign_read.get("refused").is_some(),
            "RunTool::Read must refuse foreign digest echoed in tool output: {foreign_read}"
        );
        assert!(
            !foreign_read_raw.contains("TOP_SECRET_OTHER_TENANT_BLOB"),
            "foreign blob content must never leak"
        );

        // Own tool-result digest and engine-authorized run digest MUST succeed.
        let own_read_raw = dispatch_tool_call(
            "read",
            json!({ "digest": own_result_digest }),
            &allowed,
            &handler,
            &blobs,
            &allowed_digests,
            Some(&scope_cb),
            1024 * 1024,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
        );
        assert!(own_read_raw.contains("\"ok\":true"), "{own_read_raw}");

        let scoped_read_raw = dispatch_tool_call(
            "read",
            json!({ "digest": run_scoped_digest.as_str() }),
            &allowed,
            &handler,
            &blobs,
            &allowed_digests,
            Some(&scope_cb),
            1024 * 1024,
            DEFAULT_TOOL_OUTPUT_INLINE_BYTES,
        );
        assert!(
            scoped_read_raw.contains("ALLOWED_RUN_BLOB_CONTENT"),
            "{scoped_read_raw}"
        );
    }
}
