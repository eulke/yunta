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
use yunta_domain::document::Receipt;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{Method, Role};
use yunta_protocol::views::{
    DaemonStatusView, DecisionView, PackSummary, Page, PreflightReport, ProviderStatusView,
    RunView, StatsView, VerifyReport, WorkflowCheckView, WorkflowGraphView, WorkflowSourceView,
    WorkflowSummaryView,
};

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

/// Builds the MCP `tools/list` descriptor array for all exposed protocol methods.
#[must_use]
pub fn tool_descriptors() -> Vec<Value> {
    exposed_methods()
        .into_iter()
        .map(|m| {
            json!({
                "name": tool_name(m),
                "description": format!(
                    "Yunta protocol method `{}` (minimum role: `{}`).",
                    m.name(),
                    role_label(m.min_role())
                ),
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": true
                }
            })
        })
        .collect()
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

/// Renders the protocol JSON result of `method` into Markdown through `yunta-render`.
#[must_use]
pub fn render_result_markdown(method: Method, result: &Value) -> String {
    match method {
        Method::RunGet
        | Method::RunStart
        | Method::RunStop
        | Method::RunResume
        | Method::RunGrant
        | Method::RunClose
        | Method::RunSync => {
            if let Ok(run) = serde_json::from_value::<RunView>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_run_status(&run));
            }
        }
        Method::RunList => {
            if let Ok(page) = serde_json::from_value::<Page<RunView>>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_run_list(&page.items));
            }
            if let Ok(runs) = serde_json::from_value::<Vec<RunView>>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_run_list(&runs));
            }
        }
        Method::RunPreflight => {
            if let Ok(rep) = serde_json::from_value::<PreflightReport>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_preflight(&rep));
            }
        }
        Method::RunReceipt => {
            if let Ok(receipt) = serde_json::from_value::<Receipt>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_receipt(&receipt));
            }
        }
        Method::RunVerify => {
            if let Ok(rep) = serde_json::from_value::<VerifyReport>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_verify(&rep));
            }
        }
        Method::RunStats => {
            if let Ok(stats) = serde_json::from_value::<StatsView>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_stats(&stats));
            }
        }
        Method::DecisionGet | Method::DecisionNote | Method::DecisionResolve => {
            if let Ok(view) = serde_json::from_value::<DecisionView>(result.clone()) {
                return surco_markdown::page(&yunta_render::plan::render_decision(&view));
            }
        }
        Method::WorkflowList => {
            if let Ok(page) = serde_json::from_value::<Page<WorkflowSummaryView>>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_workflow_list(
                    &page.items,
                ));
            }
            if let Ok(items) = serde_json::from_value::<Vec<WorkflowSummaryView>>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_workflow_list(&items));
            }
        }
        Method::WorkflowGet => {
            if let Ok(view) = serde_json::from_value::<WorkflowSourceView>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_workflow_show(&view));
            }
        }
        Method::WorkflowCheck => {
            if let Ok(view) = serde_json::from_value::<WorkflowCheckView>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_workflow_check(&view));
            }
        }
        Method::WorkflowGraph => {
            if let Ok(view) = serde_json::from_value::<WorkflowGraphView>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_workflow_graph(&view));
            }
        }
        Method::DaemonStatus => {
            if let Ok(view) = serde_json::from_value::<DaemonStatusView>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_daemon_status(&view));
            }
        }
        Method::PackList => {
            if let Ok(page) = serde_json::from_value::<Page<PackSummary>>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_pack_list(&page.items));
            }
            if let Ok(packs) = serde_json::from_value::<Vec<PackSummary>>(result.clone()) {
                return surco_markdown::page(&yunta_render::views::render_pack_list(&packs));
            }
        }
        Method::ProviderList | Method::ProviderStatus => {
            if let Ok(providers) = serde_json::from_value::<Vec<ProviderStatusView>>(result.clone())
            {
                return surco_markdown::page(&yunta_render::views::render_provider_list(
                    &providers,
                ));
            }
        }
        _ => {}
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
}
