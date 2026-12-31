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
mod at_a_terminal;

#[cfg(unix)]
mod unix_cross_surface_parity {
    use std::net::SocketAddr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::{json, Value};
    use surco_tty::KeyCode;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;
    use yunta::commands::{run_cli_with_transport, CliTransport};
    use yunta::SocketRpcTransport;
    use yunta_client::socket::{connect_local_daemon_with_handoff, LocalDaemonConnectOptions};
    use yunta_domain::document::Part;
    use yunta_domain::event::{Event, EventBody, Surface};
    use yunta_domain::id::{DecisionId, OptionId, RunId, Timestamp};
    use yunta_domain::outside_plan::OutsidePlan;
    use yunta_domain::plan::approval::PlanApproval;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_mcp::McpServer;
    use yunta_protocol::methods::{
        DecisionNoteParams, DecisionResolveParams, DecisionResolveResult, Method,
        ProjectInitParams, Role, RunIdParams, RunRequest, TokenCreateParams, TokenPurpose,
    };
    use yunta_protocol::views::{
        ExpectedRevision, PreflightIssueKind, PreflightReport, ProjectInitView, RunView,
        WorkflowPlace,
    };
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::http::RemoteServer;
    use yunta_server::socket::LocalDaemon;
    use yunta_testkit::parity::{assert_canonical_event_logs_match, CanonicalizeOptions};
    use yunta_tui::InitialView;

    use crate::at_a_terminal::Person;

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const PARITY_WF: &str = r#"
version: 1
description: Five-surface canonical parity workflow
defaults:
  role: builder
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
            "version: 1\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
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

    /// Starts the workflow on New run, which asks for nothing, with `note` for its agents: from
    /// the workflow back to what offers the note. The run opens in its window.
    async fn starts_with_a_note(person: &mut Person, note: &str) {
        person.reads(&["+ Add a note for the agents"]).await;
        person.presses(KeyCode::BackTab);
        person.presses(KeyCode::Enter);
        person.types(note);
        person.presses(KeyCode::Enter);
        person.reads(&[note, "Side chat"]).await;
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
            &argv(&["--json", "decide", &run_id, "--note", "how", "Looks sharp"]),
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
                    "part": { "kind": "how" },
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

    /// Whoever says yes to a plan from a terminal, through an agent or with a program of their own
    /// reads the same two lines and the same ways to go on. All three are refused what the
    /// organization does not allow, with its words, and each can pick a choice no option has.
    /// Reached by: `crates/domain/src/plan/telling/approval.rs`, `crates/engine/src/thread.rs`,
    /// `crates/render/src/plan.rs`, `crates/cli/src/commands/runs.rs`, `crates/mcp/src/lib.rs`
    #[tokio::test]
    async fn a_yes_to_a_plan_says_and_takes_the_same_on_every_interface() {
        let tmp = TempDir::new().unwrap();
        let fix = setup_daemon(tmp.path(), "outside").await;
        let floor = "version: 1\npermissions: { outside_plan: { ask_in: [migrations/**] } }\n";
        std::fs::write(tmp.path().join("outside-data/org-config.yaml"), floor).unwrap();
        let built = "    kind: command\n    after: [approve]\n    permissions: edit\n    scope: tree\n    script: \"printf 'five-surface-parity\\n' > README.md\"\n";
        assert_eq!(PARITY_WF.matches(built).count(), 1);
        let builds = "    kind: tasks\n    after: [approve]\n    plan: nodes.plan.tasks\n    prompt: Build one step.\n";
        let workflow = PARITY_WF.replace(built, builds);
        let place = WorkflowPlace::Project;
        let workflows = fix.engine.workflows();
        let new = ExpectedRevision::Absent;
        workflows.save("planned", &place, &workflow, &new).unwrap();

        let tx =
            SocketRpcTransport::new(fix.daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let mut mcp = McpClient::connect(&fix.daemon).await;
        let written = "{ ask_in: [migrations/**, src/**], ask_after_files: 2 }";
        let picked: OutsidePlan = written.parse().unwrap();
        let mut said = Vec::new();
        for interface in ["daemon", "cli", "mcp"] {
            let start =
                run_cli_with_transport(&argv(&["--json", "run", "planned", "Ship it"]), &tx).await;
            let run: RunView = serde_json::from_str(&start.stdout).unwrap();
            let gate = run.decisions.iter().find(|gate| gate.open).unwrap();
            let (run, gate) = (run.id.to_string(), gate.id.to_string());
            let of_gate = json!({ "run_id": run, "decision_id": gate });
            let answer = |picks: &OutsidePlan| {
                let mut answer = of_gate.clone();
                answer["option"] = json!("go");
                answer["outside_plan"] = json!(picks);
                answer
            };
            let invoke = |method, params| CliTransport::invoke(&tx, method, params);

            // What it reads, as text for whoever has no other way to see it.
            let read = invoke(Method::DecisionGet, of_gate.clone()).await.unwrap();
            let (read, text) = match interface {
                "cli" => {
                    let read =
                        run_cli_with_transport(&argv(&["--json", "decide", &run]), &tx).await;
                    let text = run_cli_with_transport(&argv(&["decide", &run]), &tx).await;
                    let read: Value = serde_json::from_str(&read.stdout).unwrap();
                    (read, Some(text.stdout))
                }
                "mcp" => {
                    let read = mcp.call("decision_get", of_gate.clone()).await;
                    let text = read["result"]["content"][0]["text"].as_str().unwrap();
                    let read = &read["result"]["structuredContent"];
                    (read.clone(), Some(text.to_owned()))
                }
                _ => (read, None),
            };
            let approval = &read["approval"];
            let approval: PlanApproval = serde_json::from_value(approval.clone()).unwrap();
            let words = |text: &str| {
                let text = text.replace('\\', "");
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            };
            for text in text.iter().map(|text| words(text)) {
                let ways = approval.options.iter().flat_map(|way| {
                    let reason = way.blocked.as_ref().unwrap_or(&way.says);
                    [&way.name, reason].map(Clone::clone)
                });
                for line in approval.lines(None).into_iter().chain(ways) {
                    assert!(text.contains(&words(&line)), "{line}\n{text}");
                }
            }

            // What it cannot pick.
            let loosest = &approval.options[0];
            let why = loosest.blocked.as_deref().unwrap();
            let refused = match interface {
                "cli" => {
                    let picks = loosest.value.to_string();
                    let yes = ["--json", "decide", &run, "go", "--outside-plan", &picks];
                    let refused = run_cli_with_transport(&argv(&yes), &tx).await;
                    assert_ne!(refused.exit_code, 0);
                    refused.stderr + &refused.stdout
                }
                "mcp" => {
                    let refused = mcp.call("decision_resolve", answer(&loosest.value)).await;
                    refused["error"].to_string()
                }
                _ => {
                    let sent = answer(&loosest.value);
                    let refused = invoke(Method::DecisionResolve, sent).await;
                    json!(refused.unwrap_err()).to_string()
                }
            };
            for told in ["outside_plan_too_loose", why] {
                assert!(refused.contains(told), "{refused}");
            }

            // What it picks.
            match interface {
                "cli" => {
                    let yes = ["decide", &run, "go", "--outside-plan", written];
                    let done = run_cli_with_transport(&argv(&yes), &tx).await;
                    let [_, line] = approval.lines(Some(&picked));
                    assert!(
                        done.stdout.contains(&line),
                        "{} {}",
                        done.stdout,
                        done.stderr
                    );
                }
                "mcp" => {
                    let mut sent = answer(&picked);
                    let preview = mcp.call("decision_resolve", sent.clone()).await;
                    let preview = &preview["error"]["data"];
                    let consequences = preview["consequences"].as_array().unwrap();
                    for line in approval.lines(Some(&picked)) {
                        assert!(consequences.contains(&json!(line)), "{preview}");
                    }
                    sent["confirmation_token"] = preview["confirmation_token"].clone();
                    // Approval is of the choice shown.
                    let mut other = sent.clone();
                    other["outside_plan"] = json!("never");
                    let other = mcp.call("decision_resolve", other).await;
                    let code = &other["error"]["data"]["code"];
                    assert_eq!(code, "confirmation_token_mismatch");
                    let done = mcp.call("decision_resolve", sent).await;
                    assert_eq!(done["result"]["isError"], false, "{done}");
                }
                _ => {
                    invoke(Method::DecisionResolve, answer(&picked))
                        .await
                        .unwrap();
                }
            }
            let events = fix
                .engine
                .events_for_run(&RunId::parse(&run).unwrap())
                .unwrap();
            let recorded = events.iter().find_map(|event| match &event.body {
                EventBody::DecisionResolved { outside_plan, .. } => outside_plan.clone(),
                _ => None,
            });
            assert_eq!(recorded.unwrap().picked, picked);
            said.push(approval);
        }
        mcp.close().await;
        assert!(said.iter().all(|approval| *approval == said[0]), "{said:?}");
    }

    async fn drive_tui(fix: &DaemonFixture) -> Vec<Event> {
        let mut person = Person::opens(fix.daemon.socket_path(), InitialView::Inbox);
        person.presses(KeyCode::Char('s'));
        starts_with_a_note(&mut person, "Ship parity").await;
        person.reads(&["Needs you", "Apply requested change"]).await;
        person.approves_with_a_note("Looks sharp", "Ship it").await;

        // The decision response acknowledges the durable answer. Delivery follows on the driver.
        person
            .reads(&[
                "Opened pull request #",
                "Answers itself once the pull request",
            ])
            .await;
        let run = fix.engine.list_runs().unwrap().remove(0);
        let opened = run.pull_request.expect("the run opened a pull request");
        fix.forge
            .set_state(opened.number, PullRequestState::Approved)
            .unwrap();
        person.takes_key('y', "Refresh pull request").await;
        person.reads(&["Delivered"]).await;
        fix.engine.events_for_run(&run.id).unwrap()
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
                "part": { "kind": "how" },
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
                    agent_profiles: Default::default(),
                    limit: Default::default(),
                    models: Vec::new(),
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
                    part: Part::How,
                    passage: None,
                    text: "Looks sharp".into(),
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
                    model: None,
                    expected_revision: Some(started.revision + 1),
                    notes: Vec::new(),
                    outside_plan: None,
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
                &RunIdParams {
                    run_id: run_id.clone(),
                },
            )
            .await
            .unwrap();
        let verified: Value = client
            .call(
                "run.verify",
                &RunIdParams {
                    run_id: run_id.clone(),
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
  role: builder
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
            EventBody::SessionModelResolved { said, .. } => said.model == RESOLVED_AUTO_MODEL,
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
            const WAY_OUT: &str = "[ Initialize project config ]";
            let mut person = Person::opens(tui_fix.daemon.socket_path(), InitialView::Inbox);
            person.presses(KeyCode::Char('s'));
            person
                .reads(&["Repository is not initialized", WAY_OUT])
                .await;

            // The way out is right before the workflow, which has the focus. It shows what it
            // writes, and then writes it.
            person.presses(KeyCode::BackTab);
            person.presses(KeyCode::Enter);
            person.reads(&["Enter confirm"]).await;
            person.presses(KeyCode::Enter);
            let set_up = |grid: &str| !grid.contains("not initialized") && !grid.contains(WAY_OUT);
            person
                .reads_until("that nothing stops a start", set_up)
                .await;

            starts_with_a_note(&mut person, "Onboard parity").await;
            person
                .reads_until("the run to settle", |grid| !grid.contains("Running"))
                .await;
            let run_id = tui_fix.engine.list_runs().unwrap().remove(0).id;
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
