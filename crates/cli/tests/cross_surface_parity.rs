//! Cross-surface canonical event-log parity suite across all five interactive
//! surfaces: CLI, Control MCP, Native Ratatui TUI, Native Web (HTTP loopback
//! cookie `/rpc` + `/internal/opened-places`), and Native Desktop (Unix socket
//! `Surface::Desktop` protocol client).
//!
//! Runs the exact same multi-step gated workflow (`plan` agent -> `approve`
//! gate -> `decision.note` -> `decision.resolve` -> `apply` command ->
//! `open-pr` -> external PR approval -> `run.sync` -> `run.verify`) across all
//! five surfaces against real daemons and verifies that all five canonicalized
//! `EventLog`s are byte-identical, differing only in `actor.via`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

#[cfg(unix)]
mod unix_cross_surface_parity {
    use std::net::SocketAddr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::{json, Value};
    use surco_tty::{KeyCode, KeyEvent};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;
    use yunta::commands::run_cli_with_transport;
    use yunta::SocketRpcTransport;
    use yunta_client::socket::{connect_local_daemon_with_handoff, LocalDaemonConnectOptions};
    use yunta_domain::document::Part;
    use yunta_domain::event::{Event, EventBody, RunStatus, Surface};
    use yunta_domain::id::{DecisionId, OptionId, RunId, Timestamp};
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_mcp::McpServer;
    use yunta_protocol::methods::{
        DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, ProjectInitParams, Role,
        RunActionParams, RunRequest, TokenCreateParams, TokenPurpose,
    };
    use yunta_protocol::views::{
        ExpectedRevision, PreflightIssueKind, PreflightReport, ProjectInitView, RunView,
        WorkflowPlace,
    };
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::http::RemoteServer;
    use yunta_server::socket::LocalDaemon;
    use yunta_testkit::parity::{assert_canonical_event_logs_match, CanonicalizeOptions};
    use yunta_tui::views::render_app_to_text;
    use yunta_tui::{execute_effect, Effect, News, ScreenId, TuiApp, TuiTheme};

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const PARITY_WF: &str = r#"
version: 1
description: Five-surface canonical parity workflow
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Draft implementation plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: go, label: Approve }
      - { id: adjust, label: Adjust, to: plan, max: 2 }
  apply:
    kind: command
    after: [approve]
    permissions: edit
    scope: tree
    script: "printf 'five-surface-parity\n' > README.md"
  open-pr:
    kind: pull_request
    after: [apply]
    title: Cross-Surface Parity PR
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
"#;

    struct DaemonFixture {
        daemon: LocalDaemon,
        dispatcher: Arc<Dispatcher>,
        engine: Arc<Engine>,
        forge: Arc<InMemoryForge>,
    }

    async fn setup_daemon(root: &Path, label: &str) -> DaemonFixture {
        let proj = root.join(format!("{label}-proj"));
        let person = root.join(format!("{label}-person"));
        let data = root.join(format!("{label}-data"));
        let sock = root.join(format!("{label}.sock"));
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
        )
        .unwrap();
        std::fs::write(proj.join("README.md"), "parity repo\n").unwrap();
        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                proj,
                person,
                data,
                forge.clone(),
                fixed_clock(),
                true,
                yunta_testkit::host::host_paths(root.join("home")),
            )
            .unwrap(),
        );
        engine.set_provider_factory(
            yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_factory(),
        );
        engine
            .workflows()
            .save(
                "parity",
                &WorkflowPlace::Project,
                PARITY_WF,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher.clone()).await.unwrap();
        DaemonFixture {
            daemon,
            dispatcher,
            engine,
            forge,
        }
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    async fn pump_tui_effects(app: &mut TuiApp, tx: &SocketRpcTransport, mut effects: Vec<Effect>) {
        while !effects.is_empty() {
            let batch = std::mem::take(&mut effects);
            for eff in batch {
                let news = execute_effect(tx, eff).await;
                let follow = app.apply_news(news);
                effects.extend(follow);
            }
        }
    }

    async fn send_tui_key(app: &mut TuiApp, tx: &SocketRpcTransport, code: KeyCode) {
        let step = app.handle_key(KeyEvent::plain(code), false);
        assert!(step.handled, "key {code:?} ignored on {:?}", app.screen);
        pump_tui_effects(app, tx, step.effects).await;
    }

    /// Starts the workflow on New run, which asks for nothing, with `note` for its agents: from
    /// the workflow back to what offers the note. The run opens ready to write to its agent, and
    /// `Esc` closes that box.
    async fn start_tui_run_with_a_note(app: &mut TuiApp, tx: &SocketRpcTransport, note: &str) {
        send_tui_key(app, tx, KeyCode::BackTab).await;
        send_tui_key(app, tx, KeyCode::Enter).await;
        for ch in note.chars() {
            send_tui_key(app, tx, KeyCode::Char(ch)).await;
        }
        send_tui_key(app, tx, KeyCode::Enter).await;
        assert_eq!(app.screen, ScreenId::RunMap);
        send_tui_key(app, tx, KeyCode::Esc).await;
        assert_eq!(app.screen, ScreenId::RunMap);
    }

    /// Reads the TUI's open run again, as a live TUI does on each push, until `settled` holds of
    /// it. The TUI's start, like a decision's answer, answers before the daemon drives the run on.
    async fn refresh_tui_run_until(
        app: &mut TuiApp,
        tx: &SocketRpcTransport,
        what: &str,
        settled: impl Fn(&RunView) -> bool,
    ) {
        let run_id = app.active_run.as_ref().expect("an open run").id.clone();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while app.active_run.as_ref().is_none_or(|run| !settled(run)) {
                pump_tui_effects(
                    app,
                    tx,
                    vec![Effect::GetRun {
                        run_id: run_id.clone(),
                    }],
                )
                .await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    async fn send_http(addr: SocketAddr, raw_req: &str) -> (u16, String, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
            headers.push_str(&line);
        }
        let mut body = Vec::new();
        reader.read_to_end(&mut body).await.unwrap();
        (status, headers, body)
    }

    fn extract_set_cookie(headers: &str) -> String {
        for line in headers.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("set-cookie") {
                    return v.trim().split(';').next().unwrap().to_string();
                }
            }
        }
        panic!("missing Set-Cookie header in:\n{headers}");
    }

    async fn web_rpc(
        addr: SocketAddr,
        cookie: &str,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let body = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        let req = format!(
            "POST /rpc HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (status, _, resp_bytes) = send_http(addr, &req).await;
        assert_eq!(status, 200, "web POST /rpc `{method}` HTTP status {status}");
        let parsed: Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert!(
            parsed.get("error").is_none(),
            "web POST /rpc `{method}` failed: {parsed}"
        );
        parsed["result"].clone()
    }

    async fn drive_cli(fix: &DaemonFixture) -> Vec<Event> {
        let tx =
            SocketRpcTransport::new(fix.daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let start =
            run_cli_with_transport(&argv(&["--json", "run", "parity", "Ship parity"]), &tx).await;
        assert_eq!(start.exit_code, 3, "stderr: {}", start.stderr);
        let run: Value = serde_json::from_str(&start.stdout).unwrap();
        let run_id = run["id"].as_str().unwrap().to_string();

        let noted = run_cli_with_transport(
            &argv(&["--json", "decide", &run_id, "--note", "plan", "Looks sharp"]),
            &tx,
        )
        .await;
        assert_eq!(noted.exit_code, 0, "stderr: {}", noted.stderr);
        let decide = run_cli_with_transport(
            &argv(&["--json", "decide", &run_id, "go", "--text", "Ship it"]),
            &tx,
        )
        .await;
        assert_eq!(decide.exit_code, 0, "stderr: {}", decide.stderr);
        let after_go: Value = serde_json::from_str(&decide.stdout).unwrap();
        let pr_num = after_go["run"]["pull_request"]["number"].as_u64().unwrap();
        fix.forge
            .set_state(pr_num, PullRequestState::Approved)
            .unwrap();

        let sync = run_cli_with_transport(&argv(&["--json", "sync", &run_id]), &tx).await;
        assert_eq!(sync.exit_code, 0, "stderr: {}", sync.stderr);
        let verify = run_cli_with_transport(&argv(&["--json", "verify", &run_id]), &tx).await;
        assert_eq!(verify.exit_code, 0);
        let ver_json: Value = serde_json::from_str(&verify.stdout).unwrap();
        assert_eq!(ver_json["ok"], Value::Bool(true));

        fix.engine
            .events_for_run(&RunId::parse(&run_id).unwrap())
            .unwrap()
    }

    /// An MCP client on a server of its own over `daemon`.
    struct McpClient {
        requests: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        replies: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        server: tokio::task::JoinHandle<()>,
        asked: u64,
    }

    impl McpClient {
        async fn connect(daemon: &LocalDaemon) -> Self {
            let tx =
                SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Mcp, false);
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (server_rd, server_wr) = tokio::io::split(server_io);
            let (client_rd, requests) = tokio::io::split(client_io);
            let server = tokio::spawn(async move {
                let _ = McpServer::new(tx)
                    .serve_transport(server_rd, server_wr)
                    .await;
            });
            let mut client = Self {
                requests,
                replies: BufReader::new(client_rd),
                server,
                asked: 0,
            };
            client
                .ask(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": { "name": "parity-mcp", "version": "0.1.0" }
                    }),
                )
                .await;
            client
                .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .await;
            client
        }

        async fn send(&mut self, message: Value) {
            self.requests
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
            self.requests.flush().await.unwrap();
        }

        async fn ask(&mut self, method: &str, params: Value) -> Value {
            let id = self.asked;
            self.asked += 1;
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await;
            let mut line = String::new();
            let n = self.replies.read_line(&mut line).await.unwrap();
            assert!(n > 0, "unexpected MCP EOF");
            serde_json::from_str::<Value>(line.trim()).unwrap()
        }

        async fn call(&mut self, tool: &str, arguments: Value) -> Value {
            self.ask("tools/call", json!({"name": tool, "arguments": arguments}))
                .await
        }

        async fn close(mut self) {
            let _ = self.requests.shutdown().await;
            drop(self.requests);
            drop(self.replies);
            let _ = self.server.await;
        }
    }

    async fn drive_mcp(fix: &DaemonFixture) -> Vec<Event> {
        let mut mcp = McpClient::connect(&fix.daemon).await;
        let started = mcp
            .call(
                "run_start",
                json!({ "workflow": "parity", "request": "Ship parity" }),
            )
            .await;
        assert_eq!(started["result"]["isError"], Value::Bool(false));
        let run_view = &started["result"]["structuredContent"];
        let run_id = run_view["id"].as_str().unwrap().to_string();
        let dec_id = run_view["decisions"][0]["id"].as_str().unwrap().to_string();

        let noted = mcp
            .call(
                "decision_note",
                json!({
                    "run_id": run_id,
                    "decision_id": dec_id,
                    "part": { "kind": "plan" },
                    "passage": null,
                    "text": "Looks sharp"
                }),
            )
            .await;
        assert_eq!(noted["result"]["isError"], Value::Bool(false));

        let mut answer = json!({
            "run_id": run_id,
            "decision_id": dec_id,
            "option": "go",
            "text": "Ship it"
        });
        let step1 = mcp.call("decision_resolve", answer.clone()).await;
        answer["confirmation_token"] = step1["error"]["data"]["confirmation_token"].clone();
        assert!(answer["confirmation_token"].is_string(), "{step1}");
        let resolved = mcp.call("decision_resolve", answer).await;
        assert_eq!(resolved["result"]["isError"], Value::Bool(false));
        let pr_num = resolved["result"]["structuredContent"]["run"]["pull_request"]["number"]
            .as_u64()
            .unwrap();
        fix.forge
            .set_state(pr_num, PullRequestState::Approved)
            .unwrap();

        let synced = mcp.call("run_sync", json!({ "run_id": run_id })).await;
        assert_eq!(synced["result"]["isError"], Value::Bool(false));
        let verified = mcp.call("run_verify", json!({ "run_id": run_id })).await;
        assert_eq!(
            verified["result"]["structuredContent"]["ok"],
            Value::Bool(true)
        );
        mcp.close().await;

        fix.engine
            .events_for_run(&RunId::parse(&run_id).unwrap())
            .unwrap()
    }

    /// Whoever answers from a terminal or through an agent reads where the text and each note go,
    /// and both record the notes with the answer.
    /// Reached by: `crates/engine/src/projection.rs`, `crates/render/src/plan.rs`
    #[tokio::test]
    async fn an_answer_that_sends_work_back_says_where_its_words_go() {
        let tmp = TempDir::new().unwrap();
        let fix = setup_daemon(tmp.path(), "answer").await;
        let tx =
            SocketRpcTransport::new(fix.daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let start =
            run_cli_with_transport(&argv(&["--json", "run", "parity", "Ship it"]), &tx).await;
        let run: Value = serde_json::from_str(&start.stdout).unwrap();
        let run_id = run["id"].as_str().unwrap().to_string();
        let recorded = || {
            let id = RunId::parse(&run_id).unwrap();
            fix.engine.events_for_run(&id).unwrap()
        };
        let destinations = ["Your text -> node `plan`.", "Note plan -> node `plan`."];

        let answered = run_cli_with_transport(
            &argv(&[
                "decide",
                &run_id,
                "adjust",
                "--text",
                "Start from the tests.",
                "--note",
                "plan",
                "Shorter summary.",
            ]),
            &tx,
        )
        .await;
        assert_eq!(answered.exit_code, 0, "{}", answered.stderr);
        for line in destinations {
            assert!(answered.stdout.contains(line), "{}", answered.stdout);
        }

        let gate = fix.engine.get_run(&RunId::parse(&run_id).unwrap()).unwrap();
        let gate = gate.decisions.iter().find(|d| d.open).unwrap().id.clone();
        let mut mcp = McpClient::connect(&fix.daemon).await;
        let mut answer = json!({
            "run_id": run_id,
            "decision_id": gate,
            "option": "adjust",
            "text": "Now the errors.",
            "notes": [{ "part": { "kind": "plan" }, "text": "One more thing." }],
        });
        let before = recorded().len();
        let preview = mcp.call("decision_resolve", answer.clone()).await;
        let consequences = preview["error"]["data"]["consequences"].to_string();
        for line in destinations
            .into_iter()
            .chain(["One more thing.", "Now the errors."])
        {
            assert!(consequences.contains(line), "{preview}");
        }
        assert_eq!(recorded().len(), before);

        // Approval is of the words shown, so changed notes need another preview.
        answer["confirmation_token"] = preview["error"]["data"]["confirmation_token"].clone();
        let mut changed = answer.clone();
        changed["notes"][0]["text"] = json!("Another thing.");
        let refused = mcp.call("decision_resolve", changed).await;
        assert_eq!(
            refused["error"]["data"]["code"],
            "confirmation_token_mismatch"
        );
        assert_eq!(recorded().len(), before);
        let resolved = mcp.call("decision_resolve", answer).await;
        assert_eq!(resolved["result"]["isError"], false, "{resolved}");
        mcp.close().await;

        let events = recorded();
        for pair in events.windows(2) {
            if let EventBody::DecisionResolved { .. } = pair[1].body {
                assert!(matches!(pair[0].body, EventBody::DecisionNoted { .. }));
            }
        }
    }

    async fn drive_tui(fix: &DaemonFixture) -> Vec<Event> {
        let tx =
            SocketRpcTransport::new(fix.daemon.socket_path().to_path_buf(), Surface::Tui, false);
        let mut app = TuiApp::new();
        let boot = app.bootstrap();
        pump_tui_effects(&mut app, &tx, boot).await;

        send_tui_key(&mut app, &tx, KeyCode::Char('s')).await;
        assert_eq!(app.screen, ScreenId::NewRun);
        start_tui_run_with_a_note(&mut app, &tx, "Ship parity").await;
        let run_id = app.active_run.as_ref().unwrap().id.clone();
        refresh_tui_run_until(&mut app, &tx, "the plan gate to open", |run| {
            run.decisions.iter().any(|decision| decision.open)
        })
        .await;

        send_tui_key(&mut app, &tx, KeyCode::Char('d')).await;
        assert_eq!(app.screen, ScreenId::PlanReview);
        send_tui_key(&mut app, &tx, KeyCode::Char('n')).await;
        for ch in "Looks sharp".chars() {
            send_tui_key(&mut app, &tx, KeyCode::Char(ch)).await;
        }
        send_tui_key(&mut app, &tx, KeyCode::Enter).await;

        send_tui_key(&mut app, &tx, KeyCode::Char('1')).await;
        while app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some_and(|c| !c.read_all)
        {
            send_tui_key(&mut app, &tx, KeyCode::Down).await;
        }
        for ch in "Ship it".chars() {
            send_tui_key(&mut app, &tx, KeyCode::Char(ch)).await;
        }
        send_tui_key(&mut app, &tx, KeyCode::Enter).await;

        // The decision response acknowledges the durable answer. Delivery
        // follows on the driver, observed through the same refresh as a live TUI.
        refresh_tui_run_until(
            &mut app,
            &tx,
            "delivery after decision acknowledgement",
            |run| run.pull_request.is_some(),
        )
        .await;
        let pr_num = app
            .active_run
            .as_ref()
            .unwrap()
            .pull_request
            .as_ref()
            .unwrap()
            .number;
        fix.forge
            .set_state(pr_num, PullRequestState::Approved)
            .unwrap();
        assert_eq!(app.screen, ScreenId::RunMap);
        send_tui_key(&mut app, &tx, KeyCode::Char('y')).await;

        fix.engine.events_for_run(&run_id).unwrap()
    }

    async fn drive_web(fix: &DaemonFixture) -> Vec<Event> {
        let srv = RemoteServer::bind_local_web(
            "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            fix.dispatcher.clone(),
        )
        .await
        .unwrap();
        let addr = srv.local_addr();

        let web_tok = fix
            .dispatcher
            .tokens()
            .create_with_locality(
                &TokenCreateParams {
                    name: "alice".into(),
                    role: Role::Admin,
                    project: None,
                    purpose: TokenPurpose::Web,
                    expires_at_ms: None,
                },
                true,
            )
            .unwrap()
            .token;
        let (st, hdrs, _) = send_http(
            addr,
            &format!("GET /?t={web_tok} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(st, 303);
        let cookie = extract_set_cookie(&hdrs);

        let started = web_rpc(
            addr,
            &cookie,
            1,
            "run.start",
            json!({ "workflow": "parity", "request": "Ship parity" }),
        )
        .await;
        let run_id = started["id"].as_str().unwrap().to_string();
        let dec_id = started["decisions"][0]["id"].as_str().unwrap().to_string();

        // Sync visited review place via cookie POST /internal/opened-places (`no-store`).
        let open_body =
            serde_json::to_string(&json!({ "decision_id": dec_id, "place": "overview" })).unwrap();
        let (op_st, op_hdrs, _) = send_http(
            addr,
            &format!(
                "POST /internal/opened-places HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{open_body}",
                open_body.len()
            ),
        )
        .await;
        assert_eq!(op_st, 200);
        assert!(op_hdrs
            .to_ascii_lowercase()
            .contains("cache-control: no-store"));

        let _ = web_rpc(
            addr,
            &cookie,
            2,
            "decision.note",
            json!({
                "run_id": run_id,
                "decision_id": dec_id,
                "part": { "kind": "plan" },
                "passage": null,
                "text": "Looks sharp"
            }),
        )
        .await;
        let after_go = web_rpc(
            addr,
            &cookie,
            3,
            "decision.resolve",
            json!({
                "run_id": run_id,
                "decision_id": dec_id,
                "option": "go",
                "text": "Ship it"
            }),
        )
        .await;
        let pr_num = after_go["run"]["pull_request"]["number"].as_u64().unwrap();
        fix.forge
            .set_state(pr_num, PullRequestState::Approved)
            .unwrap();

        let _ = web_rpc(addr, &cookie, 4, "run.sync", json!({ "run_id": run_id })).await;
        let verified = web_rpc(addr, &cookie, 5, "run.verify", json!({ "run_id": run_id })).await;
        assert_eq!(verified["ok"], Value::Bool(true));

        srv.stop().await;
        fix.engine
            .events_for_run(&RunId::parse(&run_id).unwrap())
            .unwrap()
    }

    async fn drive_desktop(fix: &DaemonFixture) -> Vec<Event> {
        let (client, _) = connect_local_daemon_with_handoff(
            &LocalDaemonConnectOptions {
                socket_path: fix.daemon.socket_path().to_path_buf(),
                client_name: "yunta-desktop".to_string(),
                client_version: "0.1.0".to_string(),
                surface: Surface::Desktop,
                auto_start: false,
                auto_spawn_idle_exit: "30m".to_string(),
                daemon_exe: None,
                expected_build_id: None,
                expected_exe_path: None,
                expected_exe_fingerprint: None,
                skip_upgrade_check: true,
                allow_any_exe: false,
                project_root: None,
            },
            || false,
        )
        .await
        .unwrap();

        let started: RunView = client
            .call(
                "run.start",
                &RunRequest {
                    workspace: None,
                    work_item: None,
                    workflow: "parity".into(),
                    request: Some("Ship parity".into()),
                    inputs: Default::default(),
                    gates: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    runners: Default::default(),
                    idempotency_key: None,
                    project: None,
                },
            )
            .await
            .unwrap();
        let run_id = started.id.clone();
        let dec_id: DecisionId = started.decisions[0].id.clone();

        let _: Value = client
            .call(
                "decision.note",
                &DecisionNoteParams {
                    run_id: run_id.clone(),
                    decision_id: dec_id.clone(),
                    part: Part::Plan,
                    passage: None,
                    text: "Looks sharp".into(),
                    delegated_actor: None,
                },
            )
            .await
            .unwrap();
        let after_go: RunView = client
            .call::<_, DecisionResolveResult>(
                "decision.resolve",
                &DecisionResolveParams {
                    run_id: run_id.clone(),
                    decision_id: dec_id,
                    option: OptionId::parse("go").unwrap(),
                    text: Some("Ship it".into()),
                    answers: Default::default(),
                    expected_revision: Some(started.revision + 1),
                    notes: Vec::new(),
                    delegated_actor: None,
                },
            )
            .await
            .unwrap()
            .run;
        let pr_num = after_go.pull_request.as_ref().unwrap().number;
        fix.forge
            .set_state(pr_num, PullRequestState::Approved)
            .unwrap();

        let _: RunView = client
            .call(
                "run.sync",
                &RunActionParams {
                    run_id: run_id.clone(),
                    delegated_actor: None,
                },
            )
            .await
            .unwrap();
        let verified: Value = client
            .call(
                "run.verify",
                &RunActionParams {
                    run_id: run_id.clone(),
                    delegated_actor: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(verified["ok"], Value::Bool(true));

        fix.engine.events_for_run(&run_id).unwrap()
    }

    #[tokio::test]
    async fn all_five_surfaces_produce_byte_identical_canonical_event_logs() {
        let tmp = TempDir::new().unwrap();
        let cli_fix = setup_daemon(tmp.path(), "cli").await;
        let mcp_fix = setup_daemon(tmp.path(), "mcp").await;
        let tui_fix = setup_daemon(tmp.path(), "tui").await;
        let web_fix = setup_daemon(tmp.path(), "web").await;
        let desktop_fix = setup_daemon(tmp.path(), "desktop").await;

        let cli_events = drive_cli(&cli_fix).await;
        let mcp_events = drive_mcp(&mcp_fix).await;
        let tui_events = drive_tui(&tui_fix).await;
        let web_events = drive_web(&web_fix).await;
        let desktop_events = drive_desktop(&desktop_fix).await;

        assert!(
            cli_events.len() >= 10,
            "expected multi-step workflow log, got {} events",
            cli_events.len()
        );

        let opts = CanonicalizeOptions::default();
        for (label, events, surface) in [
            ("mcp", &mcp_events, Surface::Mcp),
            ("tui", &tui_events, Surface::Tui),
            ("web", &web_events, Surface::Web),
            ("desktop", &desktop_events, Surface::Desktop),
        ] {
            assert_canonical_event_logs_match(
                "cli",
                &cli_events,
                Surface::Cli,
                label,
                events,
                surface,
                opts,
            );
        }
    }

    const ONBOARD_AUTO_WF: &str = r#"
version: 1
description: Auto-model onboarding parity workflow
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Draft a minimal onboarding plan.
    outputs: { tasks: tasks }
  finish:
    kind: command
    after: [plan]
    permissions: read
    script: "printf 'auto-onboard-ok\n'"
"#;

    const RESOLVED_AUTO_MODEL: &str = "claude-auto-resolved-2026";

    struct UninitDaemonFixture {
        daemon: LocalDaemon,
        dispatcher: Arc<Dispatcher>,
        engine: Arc<Engine>,
        project_dir: PathBuf,
        data_dir: PathBuf,
    }

    async fn setup_uninitialized_daemon(
        root: &Path,
        fake_bin_dir: &Path,
        label: &str,
    ) -> UninitDaemonFixture {
        let proj = root.join(format!("uninit-{label}-proj"));
        let person = root.join(format!("uninit-{label}-person"));
        let data = root.join(format!("uninit-{label}-data"));
        let sock = root.join(format!("uninit-{label}.sock"));
        std::fs::create_dir_all(proj.join(".yunta/workflows")).unwrap();
        std::fs::create_dir_all(&person).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        // Deliberately DO NOT write `.yunta/config.yaml`!
        std::fs::write(proj.join("README.md"), "uninit parity repo\n").unwrap();
        std::fs::write(
            proj.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(proj.join(".yunta/workflows/onboard.yaml"), ONBOARD_AUTO_WF).unwrap();
        for git_args in [
            &["init", "-b", "main"][..],
            &["add", "."][..],
            &["commit", "-m", "init"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&proj)
                .env("GIT_AUTHOR_NAME", "Yunta")
                .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
                .env("GIT_COMMITTER_NAME", "Yunta")
                .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
                .env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000")
                .args(git_args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let forge = Arc::new(InMemoryForge::new());
        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                person,
                data.clone(),
                forge,
                fixed_clock(),
                true,
                yunta_sandbox::host_paths::HostPaths {
                    path_var: format!("{}:/usr/bin:/bin", fake_bin_dir.display()),
                    ..yunta_testkit::host::host_paths(root.join("home"))
                },
            )
            .unwrap(),
        );
        engine.set_provider_factory(
            yunta_testkit::agent_double::ProtocolTestProvider::auto_fulfill_with_resolved_model_factory(
                RESOLVED_AUTO_MODEL,
            ),
        );
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher.clone()).await.unwrap();
        UninitDaemonFixture {
            daemon,
            dispatcher,
            engine,
            project_dir: proj,
            data_dir: data,
        }
    }

    fn assert_project_not_initialized_report(surface: &str, report: &PreflightReport) {
        assert!(
            !report.ok() && !report.project_initialized,
            "{surface}: expected blocked uninitialized preflight report, got {report:?}"
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| matches!(i.kind, PreflightIssueKind::ProjectNotInitialized)),
            "{surface}: missing PreflightIssueKind::ProjectNotInitialized in {report:?}"
        );
    }

    fn assert_starter_config_has_zero_hardcoded_models(surface: &str, yaml: &str) {
        assert!(
            yaml.contains("provider: claude"),
            "{surface}: expected detected claude provider in starter config:\n{yaml}"
        );
        for forbidden in ["model:", "claude-", "gpt-", "gemini-"] {
            assert!(
                !yaml.to_ascii_lowercase().contains(forbidden),
                "{surface}: starter config must not contain hardcoded `{forbidden}`:\n{yaml}"
            );
        }
    }

    fn assert_auto_model_run_artifacts(
        surface: &str,
        fix: &UninitDaemonFixture,
        run_id: &RunId,
        events: &[Event],
    ) {
        let created = events
            .iter()
            .find_map(|e| match &e.body {
                EventBody::RunCreated { spend_project, .. } => spend_project.as_deref(),
                _ => None,
            })
            .expect("RunCreated.spend_project must be populated");
        assert!(
            !created.is_empty(),
            "{surface}: RunCreated.spend_project must be non-empty"
        );
        let saw_resolved_model = events.iter().any(|e| match &e.body {
            EventBody::SessionOpened { model, .. } => model == RESOLVED_AUTO_MODEL,
            EventBody::SessionModelResolved { model, .. } => model == RESOLVED_AUTO_MODEL,
            _ => false,
        });
        assert!(
            saw_resolved_model,
            "{surface}: EventLog must record concrete resolved model `{RESOLVED_AUTO_MODEL}` in SessionOpened/SessionModelResolved"
        );

        let conn = rusqlite::Connection::open(fix.data_dir.join("yunta.db")).unwrap();
        let starter_row: (String, String) = conn
            .query_row(
                "SELECT actor_id, project_id FROM run_starters WHERE run_id = ?1",
                [run_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("durable run_starters row");
        assert!(
            !starter_row.0.is_empty(),
            "{surface}: empty run_starters.actor_id"
        );
        assert!(
            !starter_row.1.is_empty(),
            "{surface}: empty run_starters.project_id"
        );
    }

    #[tokio::test]
    async fn all_five_surfaces_uninitialized_guided_init_and_auto_model_run_parity() {
        let tmp = TempDir::new().unwrap();
        let fake_bin = tmp.path().join("fake-bin");
        std::fs::create_dir_all(&fake_bin).unwrap();
        let claude_stub = fake_bin.join("claude");
        std::fs::write(&claude_stub, "#!/bin/sh\necho 'claude 2.1.0'\n").unwrap();
        std::fs::set_permissions(&claude_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cli_fix = setup_uninitialized_daemon(tmp.path(), &fake_bin, "cli").await;
        let mcp_fix = setup_uninitialized_daemon(tmp.path(), &fake_bin, "mcp").await;
        let tui_fix = setup_uninitialized_daemon(tmp.path(), &fake_bin, "tui").await;
        let web_fix = setup_uninitialized_daemon(tmp.path(), &fake_bin, "web").await;
        let desktop_fix = setup_uninitialized_daemon(tmp.path(), &fake_bin, "desktop").await;

        // 1. CLI: `yunta --json run` fails uninit -> `yunta --json check` preflight -> `yunta --json init` -> `yunta --json run`.
        let cli_events = {
            let tx = SocketRpcTransport::new(
                cli_fix.daemon.socket_path().to_path_buf(),
                Surface::Cli,
                false,
            );
            let pre_run =
                run_cli_with_transport(&argv(&["--json", "run", "onboard", "Onboard parity"]), &tx)
                    .await;
            assert_ne!(
                pre_run.exit_code, 0,
                "uninitialized CLI run must be refused"
            );
            assert!(
                pre_run.stderr.contains("project_not_initialized")
                    || pre_run.stdout.contains("project_not_initialized"),
                "CLI refusal must report project_not_initialized: out={} err={}",
                pre_run.stdout,
                pre_run.stderr
            );
            let preflight_val = yunta::commands::CliTransport::invoke(
                &tx,
                yunta_protocol::methods::Method::RunPreflight,
                json!({ "workflow": "onboard" }),
            )
            .await
            .unwrap();
            let preflight: PreflightReport = serde_json::from_value(preflight_val).unwrap();
            assert_project_not_initialized_report("cli", &preflight);

            let init_out = run_cli_with_transport(&argv(&["--json", "init"]), &tx).await;
            assert_eq!(init_out.exit_code, 0, "stderr: {}", init_out.stderr);
            let init_view: ProjectInitView = serde_json::from_str(&init_out.stdout).unwrap();
            assert!(init_view.wrote_config);
            assert_eq!(
                init_view.detected_providers,
                vec!["claude".to_string()],
                "init_project must probe the PATH the engine was opened with rather than the test process's"
            );

            let started =
                run_cli_with_transport(&argv(&["--json", "run", "onboard", "Onboard parity"]), &tx)
                    .await;
            assert_eq!(started.exit_code, 0, "stderr: {}", started.stderr);
            let run: RunView = serde_json::from_str(&started.stdout).unwrap();
            let events = cli_fix.engine.events_for_run(&run.id).unwrap();
            assert_auto_model_run_artifacts("cli", &cli_fix, &run.id, &events);
            events
        };

        // 2. MCP: `run_preflight` -> `project_init` -> `run_start`.
        let mcp_events = {
            let mut mcp = McpClient::connect(&mcp_fix.daemon).await;
            let pre = mcp
                .call("run_preflight", json!({ "workflow": "onboard" }))
                .await;
            let pre_report: PreflightReport =
                serde_json::from_value(pre["result"]["structuredContent"].clone()).unwrap();
            assert_project_not_initialized_report("mcp", &pre_report);

            let init_resp = mcp
                .call("project_init", json!({ "force": false, "dry_run": false }))
                .await;
            assert_eq!(init_resp["result"]["isError"], Value::Bool(false));

            let started = mcp
                .call(
                    "run_start",
                    json!({ "workflow": "onboard", "request": "Onboard parity" }),
                )
                .await;
            assert_eq!(started["result"]["isError"], Value::Bool(false));
            let run: RunView =
                serde_json::from_value(started["result"]["structuredContent"].clone()).unwrap();
            mcp.close().await;
            let events = mcp_fix.engine.events_for_run(&run.id).unwrap();
            assert_auto_model_run_artifacts("mcp", &mcp_fix, &run.id, &events);
            events
        };

        // 3. TUI: New run says the project is not set up -> its way out + `Enter` init -> start.
        let tui_events = {
            let tx = SocketRpcTransport::new(
                tui_fix.daemon.socket_path().to_path_buf(),
                Surface::Tui,
                false,
            );
            let mut app = TuiApp::new();
            app.on_focus(true);
            let _ = app.apply_news(News::ConnectedRole(Some(Role::Admin)));
            let boot = app.bootstrap();
            pump_tui_effects(&mut app, &tx, boot).await;
            send_tui_key(&mut app, &tx, KeyCode::Char('s')).await;
            assert_eq!(app.screen, ScreenId::NewRun);
            const WAY_OUT: &str = "[ Initialize project config ]";
            let shown =
                |app: &mut TuiApp| render_app_to_text(app, 120, 35, &TuiTheme::plain_unicode());
            let not_set_up = shown(&mut app);
            assert!(
                not_set_up.contains("Repository is not initialized")
                    && not_set_up.contains(WAY_OUT),
                "{not_set_up}"
            );

            // The way out is right before the workflow, which has the focus.
            send_tui_key(&mut app, &tx, KeyCode::BackTab).await;
            send_tui_key(&mut app, &tx, KeyCode::Enter).await;
            assert!(app.lifecycle_confirm.is_some());
            send_tui_key(&mut app, &tx, KeyCode::Enter).await;
            let set_up = shown(&mut app);
            assert!(
                !set_up.contains("not initialized") && !set_up.contains(WAY_OUT),
                "nothing stops a start once the project is set up:\n{set_up}"
            );

            start_tui_run_with_a_note(&mut app, &tx, "Onboard parity").await;
            let run_id = app.active_run.as_ref().unwrap().id.clone();
            refresh_tui_run_until(&mut app, &tx, "the run to settle", |run| {
                run.status != RunStatus::Running
            })
            .await;
            let events = tui_fix.engine.events_for_run(&run_id).unwrap();
            assert_auto_model_run_artifacts("tui", &tui_fix, &run_id, &events);
            events
        };

        // 4. Web: loopback cookie `/rpc`: `run.preflight` -> `project.init` -> `run.start`.
        let web_events = {
            let srv = RemoteServer::bind_local_web(
                "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
                web_fix.dispatcher.clone(),
            )
            .await
            .unwrap();
            let addr = srv.local_addr();
            let web_tok = web_fix
                .dispatcher
                .tokens()
                .create_with_locality(
                    &TokenCreateParams {
                        name: "alice".into(),
                        role: Role::Admin,
                        project: None,
                        purpose: TokenPurpose::Web,
                        expires_at_ms: None,
                    },
                    true,
                )
                .unwrap()
                .token;
            let (st, hdrs, _) = send_http(
                addr,
                &format!("GET /?t={web_tok} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert_eq!(st, 303);
            let cookie = extract_set_cookie(&hdrs);

            let pre_val = web_rpc(
                addr,
                &cookie,
                1,
                "run.preflight",
                json!({ "workflow": "onboard" }),
            )
            .await;
            let pre_report: PreflightReport = serde_json::from_value(pre_val).unwrap();
            assert_project_not_initialized_report("web", &pre_report);

            let _ = web_rpc(
                addr,
                &cookie,
                2,
                "project.init",
                json!({ "force": false, "dry_run": false }),
            )
            .await;
            let started_val = web_rpc(
                addr,
                &cookie,
                3,
                "run.start",
                json!({ "workflow": "onboard", "request": "Onboard parity" }),
            )
            .await;
            let run: RunView = serde_json::from_value(started_val).unwrap();
            srv.stop().await;
            let events = web_fix.engine.events_for_run(&run.id).unwrap();
            assert_auto_model_run_artifacts("web", &web_fix, &run.id, &events);
            events
        };

        // 5. Desktop: Unix socket `Surface::Desktop`: `run.preflight` -> `project.init` -> `run.start`.
        let desktop_events = {
            let (client, _) = connect_local_daemon_with_handoff(
                &LocalDaemonConnectOptions {
                    socket_path: desktop_fix.daemon.socket_path().to_path_buf(),
                    client_name: "yunta-desktop".to_string(),
                    client_version: "0.1.0".to_string(),
                    surface: Surface::Desktop,
                    auto_start: false,
                    auto_spawn_idle_exit: "30m".to_string(),
                    daemon_exe: None,
                    expected_build_id: None,
                    expected_exe_path: None,
                    expected_exe_fingerprint: None,
                    skip_upgrade_check: true,
                    allow_any_exe: false,
                    project_root: None,
                },
                || false,
            )
            .await
            .unwrap();

            let pre_report: PreflightReport = client
                .call(
                    "run.preflight",
                    &RunRequest {
                        workflow: "onboard".into(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_project_not_initialized_report("desktop", &pre_report);

            let init_view: ProjectInitView = client
                .call(
                    "project.init",
                    &ProjectInitParams {
                        force: false,
                        dry_run: false,
                        project: None,
                    },
                )
                .await
                .unwrap();
            assert!(init_view.wrote_config);

            let run: RunView = client
                .call(
                    "run.start",
                    &RunRequest {
                        workflow: "onboard".into(),
                        request: Some("Onboard parity".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let events = desktop_fix.engine.events_for_run(&run.id).unwrap();
            assert_auto_model_run_artifacts("desktop", &desktop_fix, &run.id, &events);
            events
        };

        // Assert byte-identical starter `.yunta/config.yaml` with zero hardcoded versioned models across all 5 surfaces.
        let cli_cfg =
            std::fs::read_to_string(cli_fix.project_dir.join(".yunta/config.yaml")).unwrap();
        assert_starter_config_has_zero_hardcoded_models("cli", &cli_cfg);
        for (label, fix) in [
            ("mcp", &mcp_fix),
            ("tui", &tui_fix),
            ("web", &web_fix),
            ("desktop", &desktop_fix),
        ] {
            let cfg = std::fs::read_to_string(fix.project_dir.join(".yunta/config.yaml")).unwrap();
            assert_starter_config_has_zero_hardcoded_models(label, &cfg);
            assert_eq!(
                cfg, cli_cfg,
                "{label} starter .yunta/config.yaml diverged from CLI byte-for-byte"
            );
        }

        // Assert canonicalized EventLogs are byte-identical across all 5 surfaces differing ONLY in `actor.via`.
        let opts = CanonicalizeOptions::default();
        for (label, events, surface) in [
            ("mcp", &mcp_events, Surface::Mcp),
            ("tui", &tui_events, Surface::Tui),
            ("web", &web_events, Surface::Web),
            ("desktop", &desktop_events, Surface::Desktop),
        ] {
            assert_canonical_event_logs_match(
                "cli",
                &cli_events,
                Surface::Cli,
                label,
                events,
                surface,
                opts,
            );
        }
    }
}
