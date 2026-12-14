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
    use std::path::Path;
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
    use yunta_domain::event::{Event, Surface};
    use yunta_domain::id::{DecisionId, OptionId, RunId, Timestamp};
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_mcp::McpServer;
    use yunta_protocol::methods::{
        DecisionNoteParams, DecisionResolveParams, Role, RunActionParams, RunRequest,
        TokenCreateParams, TokenPurpose,
    };
    use yunta_protocol::views::{ExpectedRevision, RunView, WorkflowPlace};
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::http::RemoteServer;
    use yunta_server::socket::LocalDaemon;
    use yunta_testkit::parity::{assert_canonical_event_logs_match, CanonicalizeOptions};
    use yunta_tui::{execute_effect, Effect, ScreenId, TuiApp};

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
        let engine =
            Arc::new(Engine::open(proj, person, data, forge.clone(), fixed_clock(), true).unwrap());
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

        let decide = run_cli_with_transport(
            &argv(&[
                "--json",
                "decide",
                &run_id,
                "go",
                "--note",
                "plan",
                "Looks sharp",
                "--text",
                "Ship it",
            ]),
            &tx,
        )
        .await;
        assert_eq!(decide.exit_code, 0, "stderr: {}", decide.stderr);
        let after_go: Value = serde_json::from_str(&decide.stdout).unwrap();
        let pr_num = after_go["pull_request"]["number"].as_u64().unwrap();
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

    async fn mcp_send_recv(
        wr: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
        rd: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        msg: Value,
    ) -> Value {
        wr.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
        wr.flush().await.unwrap();
        let mut line = String::new();
        let n = rd.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected MCP EOF");
        serde_json::from_str::<Value>(line.trim()).unwrap()
    }

    async fn drive_mcp(fix: &DaemonFixture) -> Vec<Event> {
        let tx =
            SocketRpcTransport::new(fix.daemon.socket_path().to_path_buf(), Surface::Mcp, false);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_rd, server_wr) = tokio::io::split(server_io);
        let (client_rd, mut client_wr) = tokio::io::split(client_io);
        let mut reader = BufReader::new(client_rd);
        let task = tokio::spawn(async move {
            let _ = McpServer::new(tx)
                .serve_transport(server_rd, server_wr)
                .await;
        });

        let _ = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "parity-mcp", "version": "0.1.0" }
                }
            }),
        )
        .await;
        client_wr
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        client_wr.flush().await.unwrap();

        let started = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "run_start",
                    "arguments": { "workflow": "parity", "request": "Ship parity" }
                }
            }),
        )
        .await;
        assert_eq!(started["result"]["isError"], Value::Bool(false));
        let run_view = &started["result"]["structuredContent"];
        let run_id = run_view["id"].as_str().unwrap().to_string();
        let dec_id = run_view["decisions"][0]["id"].as_str().unwrap().to_string();

        let noted = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "decision_note",
                    "arguments": {
                        "run_id": run_id,
                        "decision_id": dec_id,
                        "part": { "kind": "plan" },
                        "passage": null,
                        "text": "Looks sharp"
                    }
                }
            }),
        )
        .await;
        assert_eq!(noted["result"]["isError"], Value::Bool(false));

        let step1 = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "decision_resolve",
                    "arguments": {
                        "run_id": run_id,
                        "decision_id": dec_id,
                        "option": "go",
                        "text": "Ship it"
                    }
                }
            }),
        )
        .await;
        let token = step1["error"]["data"]["confirmation_token"]
            .as_str()
            .expect("MCP step-1 confirmation_token")
            .to_string();

        let resolved = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "decision_resolve",
                    "arguments": {
                        "run_id": run_id,
                        "decision_id": dec_id,
                        "option": "go",
                        "text": "Ship it",
                        "confirmation_token": token
                    }
                }
            }),
        )
        .await;
        assert_eq!(resolved["result"]["isError"], Value::Bool(false));
        let pr_num = resolved["result"]["structuredContent"]["pull_request"]["number"]
            .as_u64()
            .unwrap();
        fix.forge
            .set_state(pr_num, PullRequestState::Approved)
            .unwrap();

        let synced = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "run_sync", "arguments": { "run_id": run_id } }
            }),
        )
        .await;
        assert_eq!(synced["result"]["isError"], Value::Bool(false));

        let verified = mcp_send_recv(
            &mut client_wr,
            &mut reader,
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "run_verify", "arguments": { "run_id": run_id } }
            }),
        )
        .await;
        assert_eq!(
            verified["result"]["structuredContent"]["ok"],
            Value::Bool(true)
        );

        let _ = client_wr.shutdown().await;
        drop(client_wr);
        drop(reader);
        let _ = task.await;

        fix.engine
            .events_for_run(&RunId::parse(&run_id).unwrap())
            .unwrap()
    }

    async fn drive_tui(fix: &DaemonFixture) -> Vec<Event> {
        let tx =
            SocketRpcTransport::new(fix.daemon.socket_path().to_path_buf(), Surface::Tui, false);
        let mut app = TuiApp::new();
        let boot = app.bootstrap();
        pump_tui_effects(&mut app, &tx, boot).await;

        send_tui_key(&mut app, &tx, KeyCode::Char('s')).await;
        assert_eq!(app.screen, ScreenId::StartForm);
        send_tui_key(&mut app, &tx, KeyCode::Char('i')).await;
        for ch in "Ship parity".chars() {
            send_tui_key(&mut app, &tx, KeyCode::Char(ch)).await;
        }
        send_tui_key(&mut app, &tx, KeyCode::Enter).await;
        send_tui_key(&mut app, &tx, KeyCode::Enter).await;
        assert_eq!(app.screen, ScreenId::RunMap);
        let run_id = app.active_run.as_ref().unwrap().id.clone();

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
        let pr_num = after_go["pull_request"]["number"].as_u64().unwrap();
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
            },
            || false,
        )
        .await
        .unwrap();

        let started: RunView = client
            .call(
                "run.start",
                &RunRequest {
                    workflow: "parity".into(),
                    request: Some("Ship parity".into()),
                    inputs: Default::default(),
                    gates: Default::default(),
                    ask_always: false,
                    base: None,
                    with_changes: false,
                    runners: Default::default(),
                    idempotency_key: None,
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
            .call(
                "decision.resolve",
                &DecisionResolveParams {
                    run_id: run_id.clone(),
                    decision_id: dec_id,
                    option: OptionId::parse("go").unwrap(),
                    text: Some("Ship it".into()),
                    answers: Default::default(),
                    expected_revision: Some(started.revision + 1),
                    delegated_actor: None,
                },
            )
            .await
            .unwrap();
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
}
