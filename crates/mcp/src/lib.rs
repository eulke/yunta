//! Yunta control MCP server built on the official `rmcp` SDK.
//!
//! Exposes every non-internal [`Method`] in `yunta-protocol` as an MCP tool
//! named `<group>_<action>` (for example `run_start`, `decision_note`,
//! `decision_resolve`, `workflow_check`), returning both the raw protocol JSON
//! view (`structuredContent`) and a Markdown summary rendered through
//! `yunta-render` and `surco-markdown`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{methods_document, Method, Role};

/// Async transport adapter connecting [`McpServer`] to any Yunta daemon client.
pub trait McpTransport: Send + Sync {
    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>>;
}

/// Converts a protocol [`Method`] name (`run.start`) into its MCP tool name (`run_start`).
#[must_use]
pub fn tool_name(method: Method) -> String {
    method.name().replace('.', "_")
}

/// Resolves an MCP tool name (`run_start`) back into a non-internal [`Method`].
#[must_use]
pub fn method_for_tool(name: &str) -> Option<Method> {
    Method::ALL
        .iter()
        .copied()
        .find(|m| !m.is_internal() && tool_name(*m) == name)
}

/// Returns every protocol method exposed as an MCP tool (every non-internal method).
#[must_use]
pub fn exposed_methods() -> Vec<Method> {
    Method::ALL
        .iter()
        .copied()
        .filter(|m| !m.is_internal())
        .collect()
}

/// Builds the typed `rmcp` [`Tool`] descriptors for all exposed protocol methods,
/// embedding the real `schemars`-generated parameter schema from `yunta-protocol`.
#[must_use]
pub fn mcp_tools() -> Vec<Tool> {
    let doc = methods_document();
    doc.methods
        .into_iter()
        .filter(|spec| !spec.internal)
        .filter_map(|spec| {
            let name = spec.mcp_tool?;
            let schema_desc = spec
                .params_schema
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let description = match schema_desc {
                Some(summary) => format!(
                    "{summary} (protocol method `{}`, minimum role: `{}`)",
                    spec.method,
                    role_label(spec.min_role)
                ),
                None => format!(
                    "Yunta protocol method `{}` (minimum role: `{}`).",
                    spec.method,
                    role_label(spec.min_role)
                ),
            };
            let input_schema = normalize_mcp_input_schema(spec.params_schema);
            Some(Tool::new(name, description, Arc::new(input_schema)))
        })
        .collect()
}

/// Builds the MCP `tools/list` descriptor array as JSON values for inspection and tests.
#[must_use]
pub fn tool_descriptors() -> Vec<Value> {
    mcp_tools()
        .into_iter()
        .filter_map(|tool| serde_json::to_value(tool).ok())
        .collect()
}

fn normalize_mcp_input_schema(schema: Value) -> JsonObject {
    if let Value::Object(mut obj) = schema {
        obj.entry("type".to_string())
            .or_insert_with(|| Value::String("object".to_string()));
        obj.entry("properties".to_string())
            .or_insert_with(|| json!({}));
        return obj;
    }
    let mut fallback = JsonObject::new();
    fallback.insert("type".to_string(), Value::String("object".to_string()));
    fallback.insert("properties".to_string(), json!({}));
    fallback
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::Viewer => "viewer",
        Role::Runner => "runner",
        Role::Approver => "approver",
        Role::Admin => "admin",
        Role::Worker => "worker",
        Role::BridgeRelay => "bridge_relay",
        Role::Deployer => "deployer",
    }
}

/// Renders the protocol JSON result of `method` into Markdown through
/// `yunta-render::method_views` and `surco-markdown`.
#[must_use]
pub fn render_result_markdown(method: Method, result: &Value) -> String {
    if let Some(doc) = yunta_render::method_views::render_method_result(method, result) {
        return surco_markdown::page(&doc);
    }
    let pretty = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    format!("```json\n{pretty}\n```")
}

/// Control MCP server forwarding every exposed tool call through [`McpTransport`].
pub struct McpServer<T: McpTransport + 'static> {
    transport: Arc<T>,
    tools: Arc<Vec<Tool>>,
}

impl<T: McpTransport + 'static> Clone for McpServer<T> {
    fn clone(&self) -> Self {
        Self {
            transport: Arc::clone(&self.transport),
            tools: Arc::clone(&self.tools),
        }
    }
}

impl<T: McpTransport + 'static> McpServer<T> {
    /// Creates a new MCP server backed by `transport`.
    pub fn new(transport: T) -> Self {
        Self {
            transport: Arc::new(transport),
            tools: Arc::new(mcp_tools()),
        }
    }

    /// Serves the MCP server over standard input and standard output using `rmcp`
    /// until the peer closes stdin or cancels the session.
    pub async fn serve_stdio(self) -> std::io::Result<()> {
        let (stdin, stdout) = rmcp::transport::io::stdio();
        self.serve_transport(stdin, stdout).await
    }

    /// Serves the MCP server over any bidirectional async byte stream pair using `rmcp`.
    pub async fn serve_transport<R, W>(self, reader: R, writer: W) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let running = self
            .serve((reader, writer))
            .await
            .map_err(|err| std::io::Error::other(format!("MCP initialize failed: {err}")))?;
        running
            .waiting()
            .await
            .map_err(|err| std::io::Error::other(format!("MCP service join failed: {err}")))?;
        Ok(())
    }
}

impl<T: McpTransport + 'static> ServerHandler for McpServer<T> {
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
        let tools = (*self.tools).clone();
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        let transport = Arc::clone(&self.transport);
        async move {
            let Some(method) = method_for_tool(request.name.as_ref()) else {
                return Err(McpError::invalid_params(
                    format!("unknown tool: {}", request.name),
                    None,
                ));
            };
            let arguments = Value::Object(request.arguments.unwrap_or_default());
            let mut result = match transport.invoke(method, arguments).await {
                Ok(val) => {
                    let summary = render_result_markdown(method, &val);
                    let mut res = CallToolResult::success(vec![ContentBlock::text(summary)]);
                    res.structured_content = Some(val);
                    res
                }
                Err(err) => {
                    let md = surco_markdown::page(&yunta_render::views::render_error(&err));
                    let mut res = CallToolResult::error(vec![ContentBlock::text(md)]);
                    res.structured_content = serde_json::to_value(&err).ok();
                    res
                }
            };
            result.is_error = Some(result.is_error.unwrap_or(false));
            Ok(CallToolResponse::Complete(result))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Notify;

    struct EchoTransport;

    impl McpTransport for EchoTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
            Box::pin(async move {
                Ok(json!({
                    "method": method.name(),
                    "params": params
                }))
            })
        }
    }

    struct ConcurrentGateTransport {
        slow_entered: Arc<Notify>,
        release_slow: Arc<Notify>,
    }

    impl McpTransport for ConcurrentGateTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
            let slow_entered = Arc::clone(&self.slow_entered);
            let release_slow = Arc::clone(&self.release_slow);
            Box::pin(async move {
                if method == Method::RunStart {
                    slow_entered.notify_one();
                    release_slow.notified().await;
                }
                Ok(json!({
                    "method": method.name(),
                    "params": params
                }))
            })
        }
    }

    async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, payload: &Value) {
        let mut raw = serde_json::to_string(payload).unwrap();
        raw.push('\n');
        writer.write_all(raw.as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn read_json_line<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF from MCP server");
        serde_json::from_str(line.trim()).unwrap()
    }

    async fn perform_mcp_handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        reader: &mut BufReader<R>,
        writer: &mut W,
    ) -> Value {
        write_json_line(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "0.1.0" }
                }
            }),
        )
        .await;
        let init = read_json_line(reader).await;
        write_json_line(
            writer,
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
        )
        .await;
        init
    }

    #[test]
    fn exposes_every_non_internal_protocol_method_as_unique_tool() {
        let tools = tool_descriptors();
        let expected = exposed_methods();
        assert_eq!(tools.len(), expected.len());
        let mut seen = BTreeSet::new();
        for m in expected {
            let name = tool_name(m);
            assert!(seen.insert(name.clone()), "duplicate MCP tool name {name}");
            assert_eq!(method_for_tool(&name), Some(m));
        }
        // Internal transport methods are never exposed as MCP tools.
        assert_eq!(method_for_tool("hello"), None);
        assert_eq!(method_for_tool("subscribe"), None);

        // Every tool must carry a real schemars-derived object inputSchema (never blank additionalProperties stubs).
        for tool in &tools {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object", "tool {tool} missing object type");
            assert!(
                schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some(),
                "tool {tool} missing schema properties"
            );
            assert_ne!(
                schema.get("additionalProperties"),
                Some(&Value::Bool(true)),
                "tool {tool} must not use untyped additionalProperties stub"
            );
        }
        let run_start = tools
            .iter()
            .find(|t| t["name"] == "run_start")
            .expect("run_start descriptor");
        assert!(run_start["inputSchema"]["properties"]
            .get("workflow")
            .is_some());
        let decision_note = tools
            .iter()
            .find(|t| t["name"] == "decision_note")
            .expect("decision_note descriptor");
        assert!(decision_note["inputSchema"]["properties"]
            .get("part")
            .is_some());
        assert!(decision_note["inputSchema"]["properties"]
            .get("text")
            .is_some());
        let config_save = tools
            .iter()
            .find(|t| t["name"] == "config_save")
            .expect("config_save descriptor");
        assert!(config_save["inputSchema"]["properties"]
            .get("expected")
            .is_some());
    }

    #[tokio::test]
    async fn mcp_server_enforces_handshake_and_handles_list_and_call() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_rd, server_wr) = tokio::io::split(server_io);
        let (client_rd, mut client_wr) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_rd);

        let srv_task = tokio::spawn(async move {
            McpServer::new(EchoTransport)
                .serve_transport(server_rd, server_wr)
                .await
        });

        let init = perform_mcp_handshake(&mut reader, &mut client_wr).await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "yunta");

        write_json_line(
            &mut client_wr,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        )
        .await;
        let list = read_json_line(&mut reader).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "run_start"));
        assert!(tools.iter().any(|t| t["name"] == "decision_note"));

        write_json_line(
            &mut client_wr,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "run_start", "arguments": {"workflow": "fragua"}}
            }),
        )
        .await;
        let parsed = read_json_line(&mut reader).await;
        assert_eq!(parsed["result"]["isError"], Value::Bool(false));
        assert_eq!(parsed["result"]["structuredContent"]["method"], "run.start");

        client_wr.shutdown().await.unwrap();
        drop(client_wr);
        drop(reader);
        srv_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mcp_server_rejects_requests_before_initialize() {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (server_rd, server_wr) = tokio::io::split(server_io);
        let (client_rd, mut client_wr) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_rd);

        let srv_task = tokio::spawn(async move {
            McpServer::new(EchoTransport)
                .serve_transport(server_rd, server_wr)
                .await
        });

        write_json_line(
            &mut client_wr,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
        )
        .await;
        let err_reply = read_json_line(&mut reader).await;
        assert!(
            err_reply.get("error").is_some(),
            "MCP server must return a JSON-RPC error when client calls tools/list before initialize, got {err_reply}"
        );
        client_wr.shutdown().await.unwrap();
        drop(client_wr);
        drop(reader);

        let res = srv_task.await.unwrap();
        assert!(
            res.is_err(),
            "MCP server must exit with initialize error when stream closes before initialize"
        );
    }

    #[tokio::test]
    async fn mcp_server_dispatches_tool_calls_concurrently_without_head_of_line_blocking() {
        let slow_entered = Arc::new(Notify::new());
        let release_slow = Arc::new(Notify::new());
        let transport = ConcurrentGateTransport {
            slow_entered: Arc::clone(&slow_entered),
            release_slow: Arc::clone(&release_slow),
        };

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_rd, server_wr) = tokio::io::split(server_io);
        let (client_rd, mut client_wr) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_rd);

        let srv_task = tokio::spawn(async move {
            McpServer::new(transport)
                .serve_transport(server_rd, server_wr)
                .await
        });

        let _init = perform_mcp_handshake(&mut reader, &mut client_wr).await;

        // Start a slow `run_start` request (id=10) that blocks on `release_slow`.
        write_json_line(
            &mut client_wr,
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "run_start", "arguments": {"workflow": "fragua"}}
            }),
        )
        .await;
        slow_entered.notified().await;

        // While id=10 is still blocked, send a fast `daemon_status` call (id=11);
        // it must complete and respond before id=10 is released!
        write_json_line(
            &mut client_wr,
            &json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {"name": "daemon_status", "arguments": {}}
            }),
        )
        .await;
        let fast_resp = read_json_line(&mut reader).await;
        assert_eq!(fast_resp["id"], 11);
        assert_eq!(
            fast_resp["result"]["structuredContent"]["method"],
            "daemon.status"
        );

        // Now release id=10 and confirm its reply arrives cleanly.
        release_slow.notify_one();
        let slow_resp = read_json_line(&mut reader).await;
        assert_eq!(slow_resp["id"], 10);
        assert_eq!(
            slow_resp["result"]["structuredContent"]["method"],
            "run.start"
        );

        client_wr.shutdown().await.unwrap();
        drop(client_wr);
        drop(reader);
        srv_task.await.unwrap().unwrap();
    }

    #[test]
    fn decision_resolve_renders_run_view_markdown_not_json_fence() {
        let run = yunta_protocol::views::RunView {
            id: yunta_domain::id::RunId::example(),
            revision: 3,
            workflow: "fragua".into(),
            status: yunta_domain::event::RunStatus::Running,
            stop_reason: None,
            outcome: None,
            request: Some("Ship feature".into()),
            base_sha: "abc1234".into(),
            head_commit: "def5678".into(),
            branch: Some("feature/demo".into()),
            route: yunta_protocol::views::RouteView { nodes: Vec::new() },
            tasks: Vec::new(),
            decisions: Vec::new(),
            findings: Vec::new(),
            sessions: Vec::new(),
            usage: yunta_protocol::views::UsageView::default(),
            trees: Vec::new(),
            delivery: Vec::new(),
            pull_request: None,
            receipt: None,
            worker_recovery: None,
        };
        let val = serde_json::to_value(&run).unwrap();
        let md = render_result_markdown(Method::DecisionResolve, &val);
        assert!(
            !md.trim_start().starts_with("```json"),
            "decision.resolve must render RunView Markdown via yunta-render, got:\n{md}"
        );
        assert!(md.contains(run.id.as_str()));
        assert!(md.contains(&run.workflow));
    }
}
