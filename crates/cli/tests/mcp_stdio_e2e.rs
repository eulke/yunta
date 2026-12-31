//! Real stdio Control MCP end-to-end runtime verification gate.
//!
//! Spawns the compiled `yunta` binary in `mcp` mode over real OS stdin/stdout
//! pipes against a live seeded daemon (both local Unix socket and authenticated
//! remote HTTP/RBAC server) to verify JSON-RPC 2.0 error codes, strict schema
//! validation, atomic note anchor refusals, 2-step `decision_resolve`
//! confirmation tokens, `workflow_graph` 1:1 CLI parity, and RBAC refusals.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

#[cfg(unix)]
mod unix_mcp_stdio_e2e {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::{Child, ChildStdin, ChildStdout, Command as TokioCommand};
    use yunta::commands::CliTransport;
    use yunta::SocketRpcTransport;
    use yunta_domain::event::{Actor, Surface};
    use yunta_domain::id::{RunId, Timestamp};
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::{Role, RunRequest, TokenCreateParams, TokenPurpose};
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::http::RemoteServer;
    use yunta_server::socket::LocalDaemon;

    const CFG_YAML: &str = r#"version: 1
agent_profiles:
  builder:
    provider: codex
    model: gpt-5.3-codex
"#;

    const GATED_WF: &str = r#"version: 1
description: Gated workflow for real stdio MCP end-to-end verification
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  plan-gate:
    kind: gate
    after: [plan]
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: approve, label: Approve }
      - { id: revise, label: Revise, to: plan, max: 2 }
"#;

    const FAILED_CHECK: &str = r#"version: 1
defaults:
  on_failure: { command: { retry: 1 }, "*": ask }
nodes:
  check:
    kind: command
    script: "exit 7"
"#;

    const OTHER_WF: &str = r#"version: 1
description: Separate workflow for mismatch testing
defaults:
  on_failure: { "*": ask }
nodes:
  ping:
    kind: command
    script: "true"
"#;

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    async fn setup_seeded_daemon(base: &Path) -> (LocalDaemon, Arc<Engine>, PathBuf) {
        let project = base.join("proj");
        let person = base.join("person");
        let data = base.join("data");
        std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
        std::fs::create_dir_all(&person).unwrap();
        std::fs::write(project.join("README.md"), "mcp-e2e\n").unwrap();
        std::fs::write(project.join(".yunta/config.yaml"), CFG_YAML).unwrap();
        std::fs::write(project.join(".yunta/workflows/gated.yaml"), GATED_WF).unwrap();
        std::fs::write(project.join(".yunta/workflows/other.yaml"), OTHER_WF).unwrap();
        std::fs::write(project.join(".yunta/workflows/check.yaml"), FAILED_CHECK).unwrap();

        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.email", "test@yunta.invalid"][..],
            &["config", "user.name", "Test"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = Command::new("git")
                .current_dir(&project)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                project.clone(),
                person,
                data.clone(),
                forge,
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(base.join("home")),
            )
            .unwrap(),
        );
        engine.set_provider_factory(
            yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
        );
        let sock = data.join("daemon.sock");
        let dispatcher =
            Arc::new(Dispatcher::new(Arc::clone(&engine), sock.clone(), "admin".into()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, project)
    }

    struct StdioMcpProcess {
        child: Child,
        stdin: Option<ChildStdin>,
        stdout: BufReader<ChildStdout>,
    }

    impl StdioMcpProcess {
        async fn spawn(cwd: &Path, args: &[&str]) -> Self {
            let mut cmd = TokioCommand::new(env!("CARGO_BIN_EXE_yunta"));
            cmd.current_dir(cwd)
                .env("HOME", cwd.with_file_name("home"))
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().expect("spawn yunta mcp binary");
            let stdin = Some(child.stdin.take().expect("mcp stdin"));
            let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
            let mut proc = Self {
                child,
                stdin,
                stdout,
            };
            proc.handshake().await;
            proc
        }

        async fn send(&mut self, msg: &Value) {
            let mut line = serde_json::to_string(msg).unwrap();
            line.push('\n');
            let stdin = self.stdin.as_mut().expect("mcp stdin still open");
            stdin.write_all(line.as_bytes()).await.unwrap();
            stdin.flush().await.unwrap();
        }

        async fn recv(&mut self) -> Value {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).await.unwrap();
            assert!(n > 0, "unexpected EOF from real yunta mcp process");
            serde_json::from_str(line.trim())
                .unwrap_or_else(|err| panic!("non-JSON-RPC bleed on MCP stdout ({err}): {line:?}"))
        }

        async fn handshake(&mut self) {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": "init-1",
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "mcp-e2e", "version": "0.1.0" }
                }
            }))
            .await;
            let init_resp = self.recv().await;
            assert_eq!(init_resp["id"], "init-1");
            assert_eq!(init_resp["result"]["serverInfo"]["name"], "yunta");
            let guide = init_resp["result"]["instructions"].as_str().unwrap();
            assert!(
                guide.contains("project_init")
                    && guide.contains("run_preflight")
                    && guide.contains("explicit approval")
            );
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .await;
        }

        async fn call_tool(&mut self, id: Value, name: &str, arguments: Value) -> Value {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": arguments
                }
            }))
            .await;
            let resp = self.recv().await;
            assert_eq!(
                resp["id"], id,
                "MCP response must preserve exact request id"
            );
            resp
        }

        async fn close(mut self) {
            // best-effort: close stdin to trigger clean EOF exit.
            if let Some(mut stdin) = self.stdin.take() {
                let _ = stdin.shutdown().await;
            }
            let status = self.child.wait().await.unwrap();
            assert!(status.success(), "yunta mcp exited with {status}");
        }
    }

    impl Drop for StdioMcpProcess {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = self.child.start_kill();
            }
        }
    }

    /// A successful read of a failed check does not imply a successful run.
    /// Reached by: `crates/mcp/src/lib.rs`, `crates/server/src/dispatch.rs`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stdio_failure_evidence_precedes_explicit_stop_and_replay_refusal() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, project) = setup_seeded_daemon(tmp.path()).await;
        let socket = daemon.socket_path().to_str().unwrap();
        let mut client = StdioMcpProcess::spawn(&project, &["--socket", socket, "mcp"]).await;
        let start = client
            .call_tool(json!(1), "run_start", json!({"workflow":"check"}))
            .await;
        let run = &start["result"]["structuredContent"];
        assert_eq!(run["status"], "waiting", "{start}");
        let run_id = &run["id"];
        let decision_id = &run["decisions"][0]["id"];
        let read = client
            .call_tool(json!(2), "run_get", json!({"run_id":run_id}))
            .await;
        assert_eq!(read["result"]["isError"], false);
        let handoff = read["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            handoff.contains("decision_get")
                && handoff.contains(decision_id.as_str().unwrap())
                && handoff.contains("pause for the user"),
            "{handoff}"
        );
        let attempts = &read["result"]["structuredContent"]["failures"];
        assert_eq!(attempts.as_array().unwrap().len(), 2);
        assert_eq!(attempts[1]["exit_code"], 7);
        let request = |option: &str, token: &Value| {
            json!({
                "run_id":run_id, "decision_id":decision_id, "option":option,
                "confirmation_token":token
            })
        };
        let preview = client
            .call_tool(
                json!(3),
                "decision_resolve",
                json!({
                    "run_id":run_id, "decision_id":decision_id, "option":"retry"
                }),
            )
            .await;
        let data = &preview["error"]["data"];
        assert_eq!(data["failure"], attempts[1], "{preview}");
        assert_eq!(data["answers"], json!({}));
        assert!(preview["error"]["message"]
            .as_str()
            .unwrap()
            .contains("approval"));
        let target = &read["result"]["structuredContent"]["target"];
        assert!(target.is_object(), "{read}");
        assert_eq!(&data["target"], target, "{preview}");
        assert!(preview["error"]["message"]
            .as_str()
            .unwrap()
            .contains(target["project_id"].as_str().unwrap()));
        assert!(data["consequences"].to_string().contains("same commit"));
        let change = client
            .call_tool(
                json!(4),
                "decision_resolve",
                request("stop", &data["confirmation_token"]),
            )
            .await;
        assert_eq!(
            change["error"]["data"]["code"],
            "confirmation_token_mismatch"
        );
        assert!(change["error"]["data"]["remedy"]
            .as_str()
            .unwrap()
            .contains("preview"));
        let stop = client
            .call_tool(
                json!(5),
                "decision_resolve",
                json!({
                    "run_id":run_id, "decision_id":decision_id, "option":"stop"
                }),
            )
            .await;
        let payload = request("stop", &stop["error"]["data"]["confirmation_token"]);
        let accepted = client
            .call_tool(json!(6), "decision_resolve", payload.clone())
            .await;
        assert_eq!(
            accepted["result"]["structuredContent"]["run"]["status"], "stopped",
            "{accepted}"
        );
        let duplicate = client
            .call_tool(json!(7), "decision_resolve", payload)
            .await;
        assert_eq!(duplicate["error"]["code"], -32002, "{duplicate}");
        assert!(duplicate["error"]["data"]["remedy"]
            .as_str()
            .unwrap()
            .contains("run_get"));
        let outcome = client
            .call_tool(json!(8), "run_get", json!({"run_id":run_id}))
            .await;
        assert_eq!(outcome["result"]["structuredContent"]["status"], "stopped");
        assert_eq!(
            outcome["result"]["structuredContent"]["failures"],
            *attempts
        );
        client.close().await;
        daemon.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_stdio_binary_enforces_error_codes_validation_two_step_confirm_and_graph_parity() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, proj) = setup_seeded_daemon(tmp.path()).await;
        let sock = daemon.socket_path().to_str().unwrap().to_string();

        let seeded = engine
            .start_run(
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "gated".into(),
                    request: Some("Seed stdio MCP test".into()),
                    gates: Default::default(),
                    inputs: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
                    idempotency_key: None,
                    project: None,
                },
                Actor::person("alice", Surface::Cli),
            )
            .await
            .unwrap();
        let run_id = seeded.id.as_str().to_string();
        let dec_id = seeded
            .decisions
            .iter()
            .find(|d| d.open)
            .expect("open gate")
            .id
            .as_str()
            .to_string();

        let mut mcp = StdioMcpProcess::spawn(&proj, &["--socket", &sock, "mcp"]).await;

        // 1. tools/list advertises exact 1:1 parity with every non-internal protocol method
        //    plus hardened schemas (`execute`, `confirmation_token`, `format`).
        mcp.send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/list",
            "params": {}
        }))
        .await;
        let list = mcp.recv().await;
        assert_eq!(list["id"], 10);
        let tools = list["result"]["tools"].as_array().unwrap();
        let advertised_names: std::collections::BTreeSet<String> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        let expected_names: std::collections::BTreeSet<String> =
            yunta_protocol::methods::Method::ALL
                .iter()
                .copied()
                .filter(|m| !m.is_internal())
                .map(yunta_mcp::tool_name)
                .collect();
        assert_eq!(
            advertised_names, expected_names,
            "live MCP tools/list must match every non-internal yunta-protocol method 1:1"
        );
        let schema_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../protocol/schemas/methods.json");
        let schema_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&schema_path).unwrap()).unwrap();
        let schema_public_tools: std::collections::BTreeSet<String> = schema_json["methods"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| !entry["internal"].as_bool().unwrap_or(false))
            .map(|entry| entry["mcp_tool"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            advertised_names, schema_public_tools,
            "live MCP tools/list must match crates/protocol/schemas/methods.json 1:1"
        );
        let prune_tool = tools.iter().find(|t| t["name"] == "run_prune").unwrap();
        assert_eq!(
            prune_tool["inputSchema"]["properties"]["execute"]["type"],
            "boolean"
        );
        let resolve_tool = tools
            .iter()
            .find(|t| t["name"] == "decision_resolve")
            .unwrap();
        assert_eq!(
            resolve_tool["inputSchema"]["properties"]["confirmation_token"]["type"],
            "string"
        );
        assert!(resolve_tool["description"]
            .as_str()
            .unwrap()
            .contains("preview"));
        let graph_tool = tools
            .iter()
            .find(|t| t["name"] == "workflow_graph")
            .unwrap();
        assert!(graph_tool["inputSchema"]["properties"]
            .get("format")
            .is_some());

        // 2. Unknown tool -> exact JSON-RPC -32601.
        let unknown = mcp.call_tool(json!(11), "no_such_tool", json!({})).await;
        assert_eq!(
            unknown["error"]["code"],
            json!(-32601),
            "unknown tool must return -32601: {unknown}"
        );

        // 3. Strict validation -> exact JSON-RPC -32602 (never coerces non-bools or partial anchors!).
        for (id, tool, args, label) in [
            (
                json!(12),
                "run_prune",
                json!({ "execute": "true" }),
                "string execute",
            ),
            (
                json!(13),
                "run_prune",
                json!({ "execute": true, "dry_run": true }),
                "conflicting execute+dry_run",
            ),
            (
                json!(14),
                "decision_note",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "plan" },
                    "passage": { "start": 1 },
                    "text": "Partial passage"
                }),
                "partial passage missing end",
            ),
            (
                json!(15),
                "decision_note",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "change", "step": "t1" },
                    "text": "Partial change part missing path"
                }),
                "partial part missing path",
            ),
            (
                json!(16),
                "decision_note",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "text": "Missing part must not default"
                }),
                "missing part",
            ),
            (
                json!(17),
                "workflow_graph",
                json!({ "workflow": "other", "run_id": run_id }),
                "workflow/run mismatch",
            ),
            (
                json!(18),
                "run_list",
                json!({ "unexpected_extra_key": true }),
                "unknown key on generic tool",
            ),
            (
                json!(19),
                "run_start",
                json!({ "workflow": "gated", "inputs": { "bad_type": 12345 } }),
                "nested schema type violation",
            ),
        ] {
            let resp = mcp.call_tool(id, tool, args).await;
            assert_eq!(
                resp["error"]["code"],
                json!(-32602),
                "{label} must return -32602: {resp}"
            );
        }

        // 4. Anchor & note refusals -> exact JSON-RPC -32001 (zero state mutation!).
        let rev_before_bad_notes = engine
            .get_run(&RunId::parse(&run_id).unwrap())
            .unwrap()
            .revision;
        for (id, args, label) in [
            (
                json!(20),
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "plan" },
                    "text": "   "
                }),
                "empty note text",
            ),
            (
                json!(21),
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "plan" },
                    "passage": { "start": 9, "end": 2 },
                    "text": "Inverted range"
                }),
                "inverted passage",
            ),
            (
                json!(22),
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "plan" },
                    "passage": { "start": 999, "end": 1000 },
                    "text": "Out of bounds passage"
                }),
                "out of bounds passage",
            ),
            (
                json!(23),
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "step", "step": "nonexistent-step" },
                    "text": "Unknown step part"
                }),
                "unknown part",
            ),
        ] {
            let resp = mcp.call_tool(id, "decision_note", args).await;
            assert_eq!(
                resp["error"]["code"],
                json!(-32001),
                "{label} must return -32001: {resp}"
            );
        }
        assert_eq!(
            engine
                .get_run(&RunId::parse(&run_id).unwrap())
                .unwrap()
                .revision,
            rev_before_bad_notes,
            "refused decision_note calls must not mutate run revision"
        );

        // 5. Missing run AND missing decision on decision_note -> exact JSON-RPC -32004.
        let missing = mcp
            .call_tool(
                json!(24),
                "run_get",
                json!({ "run_id": RunId::example().as_str() }),
            )
            .await;
        assert_eq!(
            missing["error"]["code"],
            json!(-32004),
            "missing run must return -32004: {missing}"
        );
        let missing_msg = missing["error"]["message"].as_str().unwrap_or("");
        assert!(
            !missing_msg.is_empty()
                && !missing_msg.contains("not_found (")
                && !missing_msg.contains("[not_found]"),
            "missing run message must be human-readable without raw code/rule prefix: {missing_msg}"
        );
        let missing_dec = mcp
            .call_tool(
                json!("24b"),
                "decision_note",
                json!({
                    "run_id": run_id,
                    "decision_id": yunta_domain::id::DecisionId::example().as_str(),
                    "part": { "kind": "plan" },
                    "text": "Missing decision must be -32004"
                }),
            )
            .await;
        assert_eq!(
            missing_dec["error"]["code"],
            json!(-32004),
            "missing decision on decision_note must return -32004: {missing_dec}"
        );

        // 5c. Refused `run_start` preserves `-32602` / `-32003`, PreflightReport in `data`,
        //     and readable summary in `message` without `{code} ({rule}):`.
        let unknown_wf = mcp
            .call_tool(
                json!("24d"),
                "run_start",
                json!({ "workflow": "no-such-workflow" }),
            )
            .await;
        assert_eq!(
            unknown_wf["error"]["code"],
            json!(-32602),
            "unknown workflow start must return -32602: {unknown_wf}"
        );
        let unknown_wf_msg = unknown_wf["error"]["message"].as_str().unwrap_or("");
        assert!(
            !unknown_wf_msg.contains("invalid (preflight_blocked):")
                && !unknown_wf_msg.contains("[preflight_blocked]")
                && unknown_wf["error"]["data"]["data"]["issues"]
                    .as_array()
                    .is_some_and(|issues| !issues.is_empty()),
            "refused run_start must carry PreflightReport data and clean message: {unknown_wf}"
        );
        let bad_base = mcp
            .call_tool(
                json!("24e"),
                "run_start",
                json!({ "workflow": "check", "base": "no-such-branch" }),
            )
            .await;
        assert_eq!(
            bad_base["error"]["code"],
            json!(-32003),
            "invalid base ref start must return -32003: {bad_base}"
        );
        let bad_base_msg = bad_base["error"]["message"].as_str().unwrap_or("");
        assert!(
            !bad_base_msg.is_empty()
                && !bad_base_msg.contains("refused (preflight_blocked):")
                && !bad_base_msg.contains("[preflight_blocked]")
                && bad_base["error"]["data"]["data"]["issues"]
                    .as_array()
                    .is_some_and(|issues| !issues.is_empty()),
            "refused run_start with bad base must carry PreflightReport data and clean message: {bad_base}"
        );

        // 5b. Short 6-character RunRef suffix works on workflow_graph and decision_note!
        let short_ref = &run_id[run_id.len() - 6..];
        let short_graph = mcp
            .call_tool(
                json!("24c"),
                "workflow_graph",
                json!({ "run_id": short_ref, "format": "json" }),
            )
            .await;
        assert_eq!(
            short_graph["result"]["isError"],
            Value::Bool(false),
            "short RunRef suffix must work on workflow_graph: {short_graph}"
        );

        // 6. Live `workflow_graph` 1:1 parity with CLI JSON AND Mermaid!
        let mcp_graph = mcp
            .call_tool(
                json!(25),
                "workflow_graph",
                json!({ "workflow": "gated", "run_id": run_id, "format": "mermaid" }),
            )
            .await;
        assert_eq!(mcp_graph["result"]["isError"], Value::Bool(false));
        let mcp_graph_json = &mcp_graph["result"]["structuredContent"];
        let mcp_graph_mermaid = mcp_graph["result"]["content"][0]["text"]
            .as_str()
            .expect("mermaid text");

        let cli_json_out = Command::new(env!("CARGO_BIN_EXE_yunta"))
            .current_dir(&proj)
            .env("HOME", tmp.path().join("home"))
            .args([
                "--socket", &sock, "--json", "graph", "gated", "--run", &run_id,
            ])
            .output()
            .unwrap();
        assert!(cli_json_out.status.success());
        let cli_graph_json: Value = serde_json::from_slice(&cli_json_out.stdout).unwrap();
        assert_eq!(
            mcp_graph_json, &cli_graph_json,
            "MCP workflow_graph structuredContent must match CLI --json graph 1:1"
        );

        let cli_mermaid_out = Command::new(env!("CARGO_BIN_EXE_yunta"))
            .current_dir(&proj)
            .env("HOME", tmp.path().join("home"))
            .args([
                "--socket", &sock, "graph", "gated", "--run", &run_id, "--format", "mermaid",
            ])
            .output()
            .unwrap();
        assert!(cli_mermaid_out.status.success());
        let cli_graph_mermaid = String::from_utf8_lossy(&cli_mermaid_out.stdout);
        assert_eq!(
            mcp_graph_mermaid.trim(),
            cli_graph_mermaid.trim(),
            "MCP workflow_graph mermaid output must match CLI --format mermaid 1:1"
        );

        // 7. 2-step `decision_resolve`: step 1 (-32002) -> stale token invalidation -> valid commit -> closed (-32005).
        let step1 = mcp
            .call_tool(
                json!(30),
                "decision_resolve",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "option": "approve"
                }),
            )
            .await;
        assert_eq!(step1["error"]["code"], json!(-32002));
        let stale_tok = step1["error"]["data"]["confirmation_token"]
            .as_str()
            .expect("step-1 confirmation_token")
            .to_string();
        let step1_msg = step1["error"]["message"].as_str().unwrap_or("");
        assert!(
            step1_msg.contains(&stale_tok) && step1_msg.contains("consequences:"),
            "step-1 -32002 error.message must surface confirmation_token and consequences for standard MCP hosts: {step1_msg}"
        );
        assert!(
            !step1["error"]["data"]["consequences"]
                .as_array()
                .unwrap()
                .is_empty(),
            "step-1 -32002 payload must disclose consequences"
        );

        let web = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Web, false);
        web.invoke(
            yunta_protocol::methods::Method::DecisionNote,
            json!({
                "run_id": run_id,
                "decision_id": dec_id,
                "part": { "kind": "plan" },
                "text": "Advance review revision"
            }),
        )
        .await
        .unwrap();

        let stale_attempt = mcp
            .call_tool(
                json!(32),
                "decision_resolve",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "option": "approve",
                    "confirmation_token": stale_tok
                }),
            )
            .await;
        assert_eq!(
            stale_attempt["error"]["code"],
            json!(-32002),
            "stale confirmation token must return -32002: {stale_attempt}"
        );
        assert_eq!(
            stale_attempt["error"]["data"]["code"],
            "stale_confirmation_token"
        );
        assert!(stale_attempt["error"]["data"]["remedy"]
            .as_str()
            .unwrap()
            .contains("decision_get"));
        let replay = mcp.call_tool(json!("32-replay"), "decision_resolve",
            json!({"run_id": run_id, "decision_id": dec_id, "option":"approve", "confirmation_token":stale_tok})).await;
        assert_eq!(
            replay["error"]["data"]["code"],
            "invalid_confirmation_token"
        );
        let fresh_tok = stale_attempt["error"]["data"]["confirmation_token"]
            .as_str()
            .expect("fresh confirmation_token")
            .to_string();

        // Tampering `text` with an otherwise valid confirmation_token MUST be rejected -32002!
        let tampered_text = mcp
            .call_tool(
                json!("32b"),
                "decision_resolve",
                json!({
                    "run_id": short_ref,
                    "decision_id": dec_id,
                    "option": "approve",
                    "text": "Injected unconfirmed text!",
                    "confirmation_token": fresh_tok
                }),
            )
            .await;
        assert_eq!(
            tampered_text["error"]["code"],
            json!(-32002),
            "tampered text must be rejected -32002: {tampered_text}"
        );
        assert_eq!(
            tampered_text["error"]["data"]["code"],
            "confirmation_token_mismatch"
        );

        let committed = mcp
            .call_tool(
                json!(33),
                "decision_resolve",
                json!({
                    "run_id": short_ref,
                    "decision_id": dec_id,
                    "option": "approve",
                    "confirmation_token": fresh_tok
                }),
            )
            .await;
        assert_eq!(
            committed["result"]["isError"],
            Value::Bool(false),
            "step-2 commit with fresh token must succeed: {committed}"
        );

        let verified = mcp
            .call_tool(json!("33-verify"), "run_verify", json!({"run_id":run_id}))
            .await;
        assert_eq!(
            verified["result"]["structuredContent"]["ok"], true,
            "{verified}"
        );

        // Re-sending the identical option on an already-resolved decision is idempotent (succeeds).
        let idempotent_retry = mcp
            .call_tool(
                json!("34a"),
                "decision_resolve",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "option": "approve"
                }),
            )
            .await;
        assert_eq!(
            idempotent_retry["result"]["isError"],
            Value::Bool(false),
            "idempotent retry with identical option must succeed: {idempotent_retry}"
        );

        // Resolving an already-resolved decision with a conflicting option returns -32005 (unavailable action).
        let already_closed = mcp
            .call_tool(
                json!(34),
                "decision_resolve",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "option": "revise"
                }),
            )
            .await;
        assert_eq!(
            already_closed["error"]["code"],
            json!(-32005),
            "resolving closed decision with conflicting option must return -32005: {already_closed}"
        );
        let closed_msg = already_closed["error"]["message"].as_str().unwrap_or("");
        assert!(
            !closed_msg.is_empty()
                && !closed_msg.contains("refused (")
                && !closed_msg.contains("[decision_already_resolved]"),
            "closed decision error message must not expose raw code/rule prefix: {closed_msg}"
        );

        // `workflow_graph` accepts `"dot"` format and emits Graphviz DOT output.
        let dot_graph = mcp
            .call_tool(
                json!("35a"),
                "workflow_graph",
                json!({
                    "run_id": run_id,
                    "format": "dot"
                }),
            )
            .await;
        assert_eq!(dot_graph["result"]["isError"], Value::Bool(false));
        let dot_text = dot_graph["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            dot_text.contains("digraph"),
            "workflow_graph format=dot must emit Graphviz DOT: {dot_text}"
        );

        // 8. `run_prune` strict boolean `execute: false` preview vs `execute: true` apply.
        let preview_prune = mcp
            .call_tool(
                json!(40),
                "run_prune",
                json!({ "include_finished": true, "execute": false }),
            )
            .await;
        assert_eq!(preview_prune["result"]["isError"], Value::Bool(false));
        assert_eq!(
            preview_prune["result"]["structuredContent"]["dry_run"],
            Value::Bool(true)
        );
        assert_eq!(
            preview_prune["result"]["structuredContent"]["deleted_runs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let exec_prune = mcp
            .call_tool(
                json!(41),
                "run_prune",
                json!({ "include_finished": true, "execute": true }),
            )
            .await;
        assert_eq!(exec_prune["result"]["isError"], Value::Bool(false));
        assert_eq!(
            exec_prune["result"]["structuredContent"]["dry_run"],
            Value::Bool(false)
        );

        let waiting = mcp
            .call_tool(json!("pending"), "run_start", json!({"workflow":"check"}))
            .await;
        let waiting = &waiting["result"]["structuredContent"];
        assert_eq!(waiting["status"], "waiting");
        mcp.close().await;

        // 9. RBAC / policy refusal -> exact JSON-RPC -32003 using Viewer token over remote HTTP!
        let disp = Arc::new(
            Dispatcher::new(
                Arc::clone(&engine),
                daemon.socket_path().to_path_buf(),
                "admin".into(),
            )
            .unwrap(),
        );
        let viewer_tok = disp
            .tokens()
            .create(&TokenCreateParams {
                name: "readonly-viewer".into(),
                role: Role::Viewer,
                project: None,
                purpose: TokenPurpose::Service,
                expires_at_ms: None,
            })
            .unwrap()
            .token;
        let remote = RemoteServer::bind("127.0.0.1:0".parse().unwrap(), disp)
            .await
            .unwrap();
        let remote_url = format!("http://{}", remote.local_addr());

        let mut viewer_mcp = StdioMcpProcess::spawn(
            &proj,
            &["--server", &remote_url, "--token", &viewer_tok, "mcp"],
        )
        .await;
        let read_only = viewer_mcp
            .call_tool(
                json!("viewer-read"),
                "run_get",
                json!({"run_id":waiting["id"]}),
            )
            .await;
        let snapshot = &read_only["result"]["structuredContent"];
        assert_eq!(
            snapshot["decisions"][0]["can_resolve"], false,
            "{read_only}"
        );
        assert_eq!(snapshot["failures"][1]["exit_code"], 7, "{read_only}");
        assert!(
            read_only["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("waiting for an approver"),
            "{read_only}"
        );
        let refusal = viewer_mcp.call_tool(json!("viewer-preview"), "decision_resolve", json!({
            "run_id": waiting["id"], "decision_id": waiting["decisions"][0]["id"], "option":"retry"
        })).await;
        assert_eq!(refusal["error"]["code"], -32003, "{refusal}");
        assert!(refusal["error"]["data"].get("confirmation_token").is_none());
        let denied = viewer_mcp
            .call_tool(
                json!("rbac-1"),
                "run_prune",
                json!({ "include_finished": true, "execute": true }),
            )
            .await;
        assert_eq!(
            denied["error"]["code"],
            json!(-32003),
            "Viewer token calling run_prune must fail with -32003: {denied}"
        );
        let denied_msg = denied["error"]["message"].as_str().unwrap_or("");
        assert!(
            !denied_msg.is_empty()
                && !denied_msg.contains("forbidden (")
                && !denied_msg.contains("[forbidden]"),
            "RBAC refusal message must not expose raw code/rule prefix: {denied_msg}"
        );

        // 10. Live daemon disconnect returns -32005 (unavailable action).
        remote.stop().await;
        let disconnected = viewer_mcp
            .call_tool(json!("disc-1"), "run_list", json!({}))
            .await;
        assert_eq!(
            disconnected["error"]["code"],
            json!(-32005),
            "live daemon disconnect must return -32005: {disconnected}"
        );
        let disc_msg = disconnected["error"]["message"].as_str().unwrap_or("");
        assert!(
            !disc_msg.is_empty()
                && !disc_msg.contains("unavailable (")
                && !disc_msg.contains("[server_unreachable]"),
            "disconnect error message must not expose raw code/rule prefix: {disc_msg}"
        );
        viewer_mcp.close().await;

        daemon.stop().await;
    }
}
