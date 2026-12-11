//! Yunta control MCP server over stdio.
//!
//! Exposes every non-internal [`Method`] in `yunta-protocol` as an MCP tool
//! named `<group>_<action>` (for example `run_start`, `decision_note`,
//! `decision_resolve`, `workflow_check`), returning both the raw protocol JSON
//! view (`structuredContent`) and a Markdown summary rendered through
//! `yunta-render` and `surco-markdown`.

use std::future::Future;
use std::pin::Pin;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{methods_document, Method, Role};

/// MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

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

/// Builds the MCP `tools/list` descriptor array for all exposed protocol methods,
/// embedding the real `schemars`-generated parameter schema from `yunta-protocol`.
#[must_use]
pub fn tool_descriptors() -> Vec<Value> {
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
            Some(json!({
                "name": name,
                "description": description,
                "inputSchema": input_schema
            }))
        })
        .collect()
}

fn normalize_mcp_input_schema(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        obj.entry("type".to_string())
            .or_insert_with(|| Value::String("object".to_string()));
        obj.entry("properties".to_string())
            .or_insert_with(|| json!({}));
        return schema;
    }
    json!({
        "type": "object",
        "properties": {}
    })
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
pub struct McpServer<T: McpTransport> {
    transport: T,
}

impl<T: McpTransport> McpServer<T> {
    /// Creates a new MCP server backed by `transport`.
    pub const fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Processes a single JSON-RPC 2.0 request line, returning `Some(response)` for
    /// requests with an `id` and `None` for notifications.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            return Some(
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "parse error" }
                })
                .to_string(),
            );
        };
        let id = req.get("id").cloned();
        let method_name = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications carry no `id` and expect no reply.
        let req_id = id?;

        let response = match method_name {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "yunta",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": tool_descriptors()
                }
            }),
            "tools/call" => self.handle_tool_call(req_id, params).await,
            other => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            }),
        };
        Some(response.to_string())
    }

    async fn handle_tool_call(&self, req_id: Value, params: Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32602, "message": "missing tool name" }
            });
        };
        let Some(method) = method_for_tool(name) else {
            return json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("unknown tool: {name}") }
            });
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match self.transport.invoke(method, arguments).await {
            Ok(result) => {
                let summary = render_result_markdown(method, &result);
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": summary }],
                        "structuredContent": result,
                        "isError": false
                    }
                })
            }
            Err(err) => {
                let md = surco_markdown::page(&yunta_render::views::render_error(&err));
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": md }],
                        "structuredContent": err,
                        "isError": true
                    }
                })
            }
        }
    }

    /// Serves JSON-RPC 2.0 MCP messages line-by-line over stdio until EOF.
    pub async fn serve_stdio(&self) -> std::io::Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut reader = BufReader::new(stdin).lines();
        while let Some(line) = reader.next_line().await? {
            if let Some(reply) = self.handle_line(&line).await {
                stdout.write_all(reply.as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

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
    async fn mcp_server_handles_initialize_list_and_call() {
        let server = McpServer::new(EchoTransport);
        let init = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .await
            .unwrap();
        assert!(init.contains("protocolVersion"));

        let list = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#)
            .await
            .unwrap();
        assert!(list.contains("run_start"));
        assert!(list.contains("decision_note"));

        let call = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_start","arguments":{"workflow":"fragua"}}}"#,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&call).unwrap();
        assert_eq!(parsed["result"]["isError"], Value::Bool(false));
        assert_eq!(parsed["result"]["structuredContent"]["method"], "run.start");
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
