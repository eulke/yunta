//! End-to-end CLI vs MCP `Parity` test over real `LocalDaemon` Unix domain sockets.
//!
//! Runs the exact same workflow lifecycle (workflow creation, run start, gate approval
//! with a note, external PR approval + sync, receipt verification) once through
//! `yunta` CLI commands and once through `yunta mcp` JSON-RPC tool calls, and asserts
//! that the resulting event logs match event-by-event except `actor.via` (`cli` vs `mcp`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(unix)]
#[path = "parity/git.rs"]
mod git;

#[cfg(unix)]
mod unix_parity {
    use std::sync::Arc;

    use serde_json::{json, Value};
    use tempfile::TempDir;
    use yunta::commands::run_cli_with_transport;
    use yunta::SocketRpcTransport;
    use yunta_domain::event::{Event, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_mcp::McpServer;
    use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const PARITY_WF: &str = r#"
version: 1
description: Plan, approve, PR, external sync
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write plan.
    max_tokens: 2M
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
    script: "printf 'parity-updated\n' > README.md"
  open-pr:
    kind: pull_request
    after: [apply]
    title: Parity PR
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
"#;

    async fn setup_daemon(
        root: &std::path::Path,
        label: &str,
    ) -> (LocalDaemon, Arc<Engine>, Arc<InMemoryForge>) {
        let proj = root.join(format!("{label}-proj"));
        let person = root.join(format!("{label}-person"));
        let data = root.join(format!("{label}-data"));
        let sock = root.join(format!("{label}.sock"));
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n  reviewer:\n    provider: claude\n",
        )
        .unwrap();
        std::fs::write(proj.join("README.md"), "parity repo\n").unwrap();
        let status = std::process::Command::new("git")
            .current_dir(&proj)
            .env("GIT_AUTHOR_NAME", "Yunta")
            .env("GIT_AUTHOR_EMAIL", "yunta@example.invalid")
            .env("GIT_COMMITTER_NAME", "Yunta")
            .env("GIT_COMMITTER_EMAIL", "yunta@example.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .args(["init", "-b", "main"])
            .status()
            .unwrap();
        assert!(status.success());
        for git_args in [&["add", "."][..], &["commit", "-m", "init"][..]] {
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

        super::git::attach_origin(root, &proj, label);
        let fake_bin = root.join(format!("{label}-bin"));
        std::fs::create_dir_all(&fake_bin).unwrap();
        let fake_claude = fake_bin.join("claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let forge = Arc::new(InMemoryForge::new());
        let host = yunta_testkit::host::host_paths(root.join("home"));
        let engine = Arc::new(
            Engine::open(
                proj,
                person,
                data,
                forge.clone(),
                fixed_clock(),
                true,
                yunta_sandbox::host_paths::HostPaths {
                    path_var: format!("{}:{}", fake_bin.display(), host.path_var),
                    ..host
                },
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
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, forge)
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    struct McpSession {
        reader: tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        task: tokio::task::JoinHandle<()>,
    }

    impl McpSession {
        async fn start(transport: SocketRpcTransport) -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (server_rd, server_wr) = tokio::io::split(server_io);
            let (client_rd, mut client_wr) = tokio::io::split(client_io);
            let mut reader = tokio::io::BufReader::new(client_rd);
            let task = tokio::spawn(async move {
                let _ = McpServer::new(transport)
                    .serve_transport(server_rd, server_wr)
                    .await;
            });
            let init = json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "parity-test", "version": "0.1.0" }
                }
            });
            client_wr
                .write_all(format!("{init}\n").as_bytes())
                .await
                .unwrap();
            client_wr.flush().await.unwrap();
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert!(n > 0, "MCP initialize EOF");
            client_wr
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                .await
                .unwrap();
            client_wr.flush().await.unwrap();
            Self {
                reader,
                writer: client_wr,
                task,
            }
        }

        async fn call_raw(&mut self, id: u64, name: &str, args: Value) -> Value {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": name,
                    "arguments": args
                }
            });
            self.writer
                .write_all(format!("{req}\n").as_bytes())
                .await
                .unwrap();
            self.writer.flush().await.unwrap();
            let mut raw = String::new();
            let n = self.reader.read_line(&mut raw).await.unwrap();
            assert!(n > 0, "unexpected EOF on MCP call `{name}`");
            serde_json::from_str(raw.trim()).unwrap()
        }

        async fn call(&mut self, id: u64, name: &str, args: Value) -> Value {
            let parsed = self.call_raw(id, name, args).await;
            assert_eq!(
                parsed["result"]["isError"],
                Value::Bool(false),
                "MCP call `{name}` failed: {parsed}"
            );
            parsed["result"]["structuredContent"].clone()
        }

        async fn close(mut self) {
            use tokio::io::AsyncWriteExt;
            let _ = self.writer.shutdown().await;
            drop(self.writer);
            drop(self.reader);
            let _ = self.task.await;
        }
    }

    #[tokio::test]
    async fn cli_and_mcp_produce_identical_event_logs_except_actor_via() {
        let tmp = TempDir::new().unwrap();
        let (cli_daemon, cli_engine, cli_forge) = setup_daemon(tmp.path(), "cli").await;
        let (mcp_daemon, mcp_engine, mcp_forge) = setup_daemon(tmp.path(), "mcp").await;

        // Drive script via CLI over Unix socket (`Surface::Cli`).
        let cli_tx =
            SocketRpcTransport::new(cli_daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let cli_start =
            run_cli_with_transport(&argv(&["--json", "run", "parity", "Ship parity"]), &cli_tx)
                .await;
        assert_eq!(
            cli_start.exit_code, 3,
            "attached run settling on waiting gate must exit 3: {}",
            cli_start.stderr
        );
        let cli_run: Value = serde_json::from_str(&cli_start.stdout).unwrap();
        let cli_run_id = cli_run["id"].as_str().unwrap().to_string();

        let cli_decide = run_cli_with_transport(
            &argv(&[
                "--json",
                "decide",
                &cli_run_id,
                "go",
                "--note",
                "plan",
                "Looks sharp",
                "--text",
                "Ship it",
            ]),
            &cli_tx,
        )
        .await;
        assert_eq!(
            cli_decide.exit_code, 0,
            "cli decide failed: {}",
            cli_decide.stderr
        );
        let cli_after_go: Value = serde_json::from_str(&cli_decide.stdout).unwrap();
        let cli_pr_num = cli_after_go["run"]["pull_request"]["number"]
            .as_u64()
            .unwrap();
        cli_forge
            .set_state(cli_pr_num, PullRequestState::Approved)
            .unwrap();

        let cli_sync =
            run_cli_with_transport(&argv(&["--json", "sync", &cli_run_id]), &cli_tx).await;
        assert_eq!(
            cli_sync.exit_code, 0,
            "cli sync failed: {}",
            cli_sync.stderr
        );

        let cli_verify =
            run_cli_with_transport(&argv(&["--json", "verify", &cli_run_id]), &cli_tx).await;
        assert_eq!(cli_verify.exit_code, 0);
        let cli_ver_json: Value = serde_json::from_str(&cli_verify.stdout).unwrap();
        assert_eq!(cli_ver_json["ok"], Value::Bool(true));

        // Drive exact same script via MCP over Unix socket (`Surface::Mcp`).
        let mcp_tx =
            SocketRpcTransport::new(mcp_daemon.socket_path().to_path_buf(), Surface::Mcp, false);
        let mut mcp = McpSession::start(mcp_tx).await;
        let mcp_run = mcp
            .call(
                1,
                "run_start",
                json!({ "workflow": "parity", "request": "Ship parity" }),
            )
            .await;
        let mcp_run_id = mcp_run["id"].as_str().unwrap().to_string();
        let mcp_dec_id = mcp_run["decisions"][0]["id"].as_str().unwrap().to_string();

        let notes = json!([{ "part": { "kind": "plan" }, "text": "Looks sharp" }]);
        let step1 = mcp
            .call_raw(
                3,
                "decision_resolve",
                json!({
                    "run_id": mcp_run_id,
                    "decision_id": mcp_dec_id,
                    "option": "go",
                    "text": "Ship it",
                    "notes": notes
                }),
            )
            .await;
        assert_eq!(
            step1["error"]["code"],
            json!(-32002),
            "decision_resolve without confirmation_token must return -32002: {step1}"
        );
        let confirm_tok = step1["error"]["data"]["confirmation_token"]
            .as_str()
            .expect("step-1 confirmation_token")
            .to_string();
        let mcp_after_go = mcp
            .call(
                30,
                "decision_resolve",
                json!({
                    "run_id": mcp_run_id,
                    "decision_id": mcp_dec_id,
                    "option": "go",
                    "text": "Ship it",
                    "notes": notes,
                    "confirmation_token": confirm_tok
                }),
            )
            .await;
        let mcp_pr_num = mcp_after_go["run"]["pull_request"]["number"]
            .as_u64()
            .unwrap();
        mcp_forge
            .set_state(mcp_pr_num, PullRequestState::Approved)
            .unwrap();

        let _ = mcp
            .call(4, "run_sync", json!({ "run_id": mcp_run_id }))
            .await;
        let mcp_ver = mcp
            .call(5, "run_verify", json!({ "run_id": mcp_run_id }))
            .await;
        assert_eq!(mcp_ver["ok"], Value::Bool(true));
        mcp.close().await;

        // Compare full event logs event-by-event: identical except `actor.via`!
        let cli_events: Vec<Event> = cli_engine
            .events_for_run(&yunta_domain::id::RunId::parse(&cli_run_id).unwrap())
            .unwrap();
        let mcp_events: Vec<Event> = mcp_engine
            .events_for_run(&yunta_domain::id::RunId::parse(&mcp_run_id).unwrap())
            .unwrap();
        assert_eq!(cli_events.len(), mcp_events.len());
        assert!(cli_events.len() >= 10);

        let mut saw_surface_diff = false;
        for (a, b) in cli_events.iter().zip(mcp_events.iter()) {
            assert_eq!(a.seq, b.seq);
            assert_eq!(a.at, b.at);
            match (&a.body, &b.body) {
                (
                    yunta_domain::event::EventBody::TreeLeased {
                        lease_id: l1,
                        tree: t1,
                        commit: c1,
                        writable: w1,
                        warm: wa1,
                    },
                    yunta_domain::event::EventBody::TreeLeased {
                        lease_id: l2,
                        tree: t2,
                        commit: c2,
                        writable: w2,
                        warm: wa2,
                    },
                ) => {
                    assert_eq!(l1, l2);
                    assert_eq!(c1.len(), c2.len());
                    assert_eq!(w1, w2);
                    assert_eq!(wa1, wa2);
                    assert_eq!(
                        std::path::Path::new(t1).file_name(),
                        std::path::Path::new(t2).file_name()
                    );
                }
                (
                    yunta_domain::event::EventBody::TreeReleased {
                        lease_id: l1,
                        tree: t1,
                    },
                    yunta_domain::event::EventBody::TreeReleased {
                        lease_id: l2,
                        tree: t2,
                    },
                ) => {
                    assert_eq!(l1, l2);
                    assert_eq!(
                        std::path::Path::new(t1).file_name(),
                        std::path::Path::new(t2).file_name()
                    );
                }
                (
                    yunta_domain::event::EventBody::CommitRecorded {
                        node: n1,
                        task: t1,
                        step: s1,
                        sha: sha1,
                    },
                    yunta_domain::event::EventBody::CommitRecorded {
                        node: n2,
                        task: t2,
                        step: s2,
                        sha: sha2,
                    },
                ) => {
                    assert_eq!(n1, n2);
                    assert_eq!(t1, t2);
                    assert_eq!(s1, s2);
                    assert_eq!(sha1.len(), 40);
                    assert_eq!(sha2.len(), 40);
                }
                (
                    yunta_domain::event::EventBody::ChangeRecorded {
                        commit: sha1,
                        change: c1,
                    },
                    yunta_domain::event::EventBody::ChangeRecorded {
                        commit: sha2,
                        change: c2,
                    },
                ) => {
                    assert_eq!(c1, c2, "both runs changed the same files");
                    assert_eq!(sha1.len(), 40);
                    assert_eq!(sha2.len(), 40);
                }
                (
                    yunta_domain::event::EventBody::NodeStarted {
                        node: n1,
                        visit: visit_a,
                        reads: r1,
                        ..
                    },
                    yunta_domain::event::EventBody::NodeStarted {
                        node: n2,
                        visit: visit_b,
                        reads: r2,
                        ..
                    },
                ) => {
                    assert_eq!(n1, n2);
                    assert_eq!(visit_a, visit_b);
                    assert_eq!(r1, r2);
                }
                (
                    yunta_domain::event::EventBody::DeliveryJudged {
                        step: s1,
                        delivery_point: dp1,
                        results: res1,
                        ..
                    },
                    yunta_domain::event::EventBody::DeliveryJudged {
                        step: s2,
                        delivery_point: dp2,
                        results: res2,
                        ..
                    },
                ) => {
                    assert_eq!(s1, s2);
                    assert_eq!(dp1, dp2);
                    assert_eq!(res1.len(), res2.len());
                    for (j1, j2) in res1.iter().zip(res2.iter()) {
                        assert_eq!(j1.name, j2.name);
                        assert_eq!(j1.verdict, j2.verdict);
                        assert_eq!(j1.phase, j2.phase);
                    }
                }
                (
                    yunta_domain::event::EventBody::DecisionOpened {
                        decision: d1,
                        decision_kind: k1,
                        node: n1,
                        menu: m1,
                        ..
                    },
                    yunta_domain::event::EventBody::DecisionOpened {
                        decision: d2,
                        decision_kind: k2,
                        node: n2,
                        menu: m2,
                        ..
                    },
                ) => {
                    assert_eq!(d1, d2);
                    assert_eq!(k1, k2);
                    assert_eq!(n1, n2);
                    assert_eq!(m1, m2);
                }
                (
                    yunta_domain::event::EventBody::PullRequestOpened {
                        number: n1,
                        url: u1,
                        ..
                    },
                    yunta_domain::event::EventBody::PullRequestOpened {
                        number: n2,
                        url: u2,
                        ..
                    },
                ) => {
                    // PR `receipt` hashes the log prefix (which includes `actor.via`).
                    assert_eq!(n1, n2);
                    assert_eq!(u1, u2);
                }
                (
                    yunta_domain::event::EventBody::RunFinished { outcome: o1, .. },
                    yunta_domain::event::EventBody::RunFinished { outcome: o2, .. },
                ) => {
                    // `receipt` digest hashes the event log (which includes `actor.via`),
                    // so compare outcome here and verify receipt fields below.
                    assert_eq!(o1, o2);
                }
                _ => assert_eq!(a.body, b.body, "event body mismatch at seq {}", a.seq),
            }
            if a.actor.via != b.actor.via {
                assert_eq!(a.actor.via, Surface::Cli);
                assert_eq!(b.actor.via, Surface::Mcp);
                saw_surface_diff = true;
            }
            assert_eq!(a.actor.kind, b.actor.kind);
            assert_eq!(a.actor.id, b.actor.id);
        }
        assert!(
            saw_surface_diff,
            "expected person-initiated events to distinguish Surface::Cli vs Surface::Mcp"
        );
        let cli_receipt = cli_engine
            .get_receipt(&yunta_domain::id::RunId::parse(&cli_run_id).unwrap())
            .unwrap();
        let mcp_receipt = mcp_engine
            .get_receipt(&yunta_domain::id::RunId::parse(&mcp_run_id).unwrap())
            .unwrap();
        assert_eq!(cli_receipt.run, mcp_receipt.run);
        assert_eq!(cli_receipt.through, mcp_receipt.through);
        // Each run creates its own real git commit whose hash includes wall-clock time;
        // verify both receipts carry their own recorded commit SHA.
        let cli_commit = cli_events.iter().rev().find_map(|e| match &e.body {
            yunta_domain::event::EventBody::CommitRecorded { sha, .. } => Some(sha.clone()),
            _ => None,
        });
        let mcp_commit = mcp_events.iter().rev().find_map(|e| match &e.body {
            yunta_domain::event::EventBody::CommitRecorded { sha, .. } => Some(sha.clone()),
            _ => None,
        });
        assert!(cli_commit.as_ref().is_some_and(|c| c.len() == 40));
        assert!(mcp_commit.as_ref().is_some_and(|c| c.len() == 40));
        assert_eq!(cli_receipt.delivered_commit, cli_commit);
        assert_eq!(mcp_receipt.delivered_commit, mcp_commit);
        assert_eq!(cli_receipt.sessions, mcp_receipt.sessions);
        assert_eq!(cli_receipt.spent, mcp_receipt.spent);
        assert_eq!(
            cli_receipt.cited_objects.len(),
            mcp_receipt.cited_objects.len()
        );
        // Workflow and document digests match verbatim; only the PR receipt digest differs
        // because it hashes the log prefix containing `actor.via` (`cli` vs `mcp`).
        let cli_pr_receipt = cli_events.iter().find_map(|e| match &e.body {
            yunta_domain::event::EventBody::PullRequestOpened { receipt, .. } => {
                Some(receipt.clone())
            }
            _ => None,
        });
        let mcp_pr_receipt = mcp_events.iter().find_map(|e| match &e.body {
            yunta_domain::event::EventBody::PullRequestOpened { receipt, .. } => {
                Some(receipt.clone())
            }
            _ => None,
        });
        let cli_non_pr: Vec<_> = cli_receipt
            .cited_objects
            .iter()
            .filter(|d| Some(*d) != cli_pr_receipt.as_ref())
            .collect();
        let mcp_non_pr: Vec<_> = mcp_receipt
            .cited_objects
            .iter()
            .filter(|d| Some(*d) != mcp_pr_receipt.as_ref())
            .collect();
        assert_eq!(cli_non_pr, mcp_non_pr);
        assert_eq!(cli_receipt.created_at, mcp_receipt.created_at);
        assert!(
            cli_engine
                .verify_run(&yunta_domain::id::RunId::parse(&cli_run_id).unwrap())
                .unwrap()
                .ok
        );
        assert!(
            mcp_engine
                .verify_run(&yunta_domain::id::RunId::parse(&mcp_run_id).unwrap())
                .unwrap()
                .ok
        );

        // Also test `yunta new`, `--force`, and `--global` over the real daemon.
        let new1 = run_cli_with_transport(&argv(&["--json", "new", "smoke"]), &cli_tx).await;
        assert_eq!(new1.exit_code, 0, "new smoke failed: {}", new1.stderr);
        let dup = run_cli_with_transport(&argv(&["--json", "new", "smoke"]), &cli_tx).await;
        assert_ne!(
            dup.exit_code, 0,
            "duplicate new without --force must fail with conflict"
        );
        let forced = run_cli_with_transport(
            &argv(&["--json", "new", "smoke", "--shape", "tasks", "--force"]),
            &cli_tx,
        )
        .await;
        assert_eq!(forced.exit_code, 0, "new --force failed: {}", forced.stderr);
        let global =
            run_cli_with_transport(&argv(&["--json", "new", "smoke", "--global"]), &cli_tx).await;
        assert_eq!(
            global.exit_code, 0,
            "new --global failed: {}",
            global.stderr
        );

        cli_daemon.stop().await;
        mcp_daemon.stop().await;
    }

    /// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/packs.rs`
    #[tokio::test]
    async fn cli_init_check_config_and_pack_discovery_work_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "init-cfg").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);

        let packs = engine.project_root().join(".yunta/packs");
        let preview = run_cli_with_transport(&argv(&["init", "--dry-run"]), &tx).await;
        assert_eq!(preview.exit_code, 0, "{}", preview.stderr);
        assert!(
            preview.stdout.contains("workflow-builder"),
            "{}",
            preview.stdout
        );
        assert!(!packs.join("workflow-builder").exists());

        let init = run_cli_with_transport(&argv(&["init", "--force"]), &tx).await;
        assert_eq!(init.exit_code, 0, "init failed: {}", init.stderr);
        assert!(
            init.stdout.contains("Project initialized")
                && !init.stdout.trim_start().starts_with('{'),
            "expected Surco rendered output, got: {}",
            init.stdout
        );

        assert!(init.stdout.contains("workflow-builder"), "{}", init.stdout);
        let list = run_cli_with_transport(&argv(&["list"]), &tx).await;
        assert_eq!(list.exit_code, 0, "list failed: {}", list.stderr);
        assert!(
            list.stdout.contains("yunta/fix"),
            "list output: {}",
            list.stdout
        );
        assert!(
            list.stdout.contains("yunta/review"),
            "list output: {}",
            list.stdout
        );
        assert!(
            list.stdout.contains("yunta/workflow-builder"),
            "list output: {}",
            list.stdout
        );
        let check = run_cli_with_transport(&argv(&["check", "yunta/workflow-builder"]), &tx).await;
        assert_eq!(check.exit_code, 0, "{}", check.stderr);
        let audit = run_cli_with_transport(&argv(&["pack", "audit"]), &tx).await;
        assert_eq!(audit.exit_code, 0, "{}", audit.stderr);
        assert!(
            !list.stdout.trim_start().starts_with('{'),
            "list must not dump raw JSON"
        );

        // `yunta check --config <valid>` passes, and `yunta check --config <invalid>` fails!
        let valid_cfg = engine.project_root().join(".yunta/config.yaml");
        let ok = run_cli_with_transport(
            &argv(&["check", "--config", valid_cfg.to_str().unwrap()]),
            &tx,
        )
        .await;
        assert_eq!(ok.exit_code, 0, "valid config check failed: {}", ok.stderr);

        let bad_cfg = tmp.path().join("bad-config.yaml");
        std::fs::write(&bad_cfg, "version: 99\nunknown_key: true\n").unwrap();
        let bad = run_cli_with_transport(
            &argv(&["check", "--config", bad_cfg.to_str().unwrap()]),
            &tx,
        )
        .await;
        assert_eq!(
            bad.exit_code, 2,
            "invalid config must fail check with exit 2; stdout={}, stderr={}",
            bad.stdout, bad.stderr
        );

        // `yunta project add/show/remove` round-trips real arguments.
        let alpha = tmp.path().join("alpha");
        std::fs::create_dir_all(&alpha).unwrap();
        let path = alpha.display().to_string();
        let add = run_cli_with_transport(&argv(&["project", "add", "alpha", &path]), &tx).await;
        assert_eq!(add.exit_code, 0, "project add failed: {}", add.stderr);
        let show = run_cli_with_transport(&argv(&["project", "show", "alpha"]), &tx).await;
        assert_eq!(show.exit_code, 0, "project show failed: {}", show.stderr);
        for said in [
            "alpha",
            "path",
            "yunta init",
            "runs start from",
            "uncommitted files",
        ] {
            assert!(show.stdout.contains(said), "show output: {}", show.stdout);
        }
        let rm = run_cli_with_transport(&argv(&["project", "remove", "alpha"]), &tx).await;
        assert_eq!(rm.exit_code, 0, "project remove failed: {}", rm.stderr);

        // `yunta config show` renders Surco output, never raw JSON.
        let cfg_show = run_cli_with_transport(&argv(&["config", "show"]), &tx).await;
        assert_eq!(
            cfg_show.exit_code, 0,
            "config show failed: {}",
            cfg_show.stderr
        );
        assert!(
            !cfg_show.stdout.trim_start().starts_with('{'),
            "config show must render Surco output, not raw JSON: {}",
            cfg_show.stdout
        );

        // `yunta check --config` without a path validates default person + project layers.
        let default_check = run_cli_with_transport(&argv(&["check", "--config"]), &tx).await;
        assert_eq!(
            default_check.exit_code, 0,
            "default layer config check failed: {}",
            default_check.stderr
        );

        // `yunta doctor` checks daemon status, providers, and config layers together.
        let doc_json = run_cli_with_transport(&argv(&["--json", "doctor"]), &tx).await;
        assert_eq!(doc_json.exit_code, 0, "doctor failed: {}", doc_json.stderr);
        let doctor_val: Value = serde_json::from_str(&doc_json.stdout).unwrap();
        assert!(doctor_val["daemon"]["version"].is_string());
        assert!(doctor_val["providers"].is_array());
        assert_eq!(doctor_val["config"]["ok"], Value::Bool(true));

        let doc_human = run_cli_with_transport(&argv(&["doctor"]), &tx).await;
        assert_eq!(
            doc_human.exit_code, 0,
            "doctor human failed: {}",
            doc_human.stderr
        );
        assert!(doc_human.stdout.contains("Doctor check"));
        assert!(doc_human.stdout.contains("Providers"));
        assert!(doc_human.stdout.contains("Configuration"));

        daemon.stop().await;
    }

    /// Reached by: `packs/workflow-builder/workflows/workflow-builder.yaml`, `crates/engine/src/exec_loop/judge.rs`
    #[tokio::test]
    async fn workflow_builder_saves_only_the_accepted_revision_under_a_new_name() {
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "builder").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let project = engine.project_root().join(".yunta");
        let config = project.join("config.yaml");
        let original = std::fs::read(&config).unwrap();
        let init = run_cli_with_transport(&argv(&["init"]), &tx).await;
        assert_eq!(init.exit_code, 0, "{}", init.stderr);
        assert_eq!(std::fs::read(&config).unwrap(), original);

        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AskQuestions,
            TestProviderTrace::new(),
        ));
        let start = run_cli_with_transport(
            &argv(&[
                "--json",
                "run",
                "yunta/workflow-builder",
                "Check the README.",
            ]),
            &tx,
        )
        .await;
        assert_eq!(start.exit_code, 3, "{}", start.stderr);
        let run: Value = serde_json::from_str(&start.stdout).unwrap();
        let id = run["id"].as_str().unwrap();
        assert_eq!(run["target"]["writable_paths"], json!([]));
        assert_eq!(run["decisions"][0]["kind"], "questions");
        let answers = tmp.path().join("answers.json");
        std::fs::write(
            &answers,
            r#"{"q-bool":true,"q-choice":"strict","q-text":"Check the README."}"#,
        )
        .unwrap();
        let answered = run_cli_with_transport(
            &argv(&[
                "--json",
                "decide",
                id,
                "answer",
                "--answers",
                answers.to_str().unwrap(),
            ]),
            &tx,
        )
        .await;
        assert_eq!(answered.exit_code, 0, "{}", answered.stderr);
        let review: Value = serde_json::from_str(&answered.stdout).unwrap();
        assert_eq!(review["run"]["decisions"][1]["node"], "review");
        let save = argv(&["new", "check-readme", "--from-run", id]);
        let path = project.join("workflows/check-readme.yaml");
        assert_ne!(run_cli_with_transport(&save, &tx).await.exit_code, 0);
        assert!(!path.exists());

        let yaml = r#"version: 1
nodes:
  check:
    kind: command
    script: test -s README.md
    on_failure: { command: ask }
"#;
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AutoFulfillWithText { value: yaml.into() },
            TestProviderTrace::new(),
        ));
        let revise = run_cli_with_transport(
            &argv(&[
                "--json",
                "decide",
                id,
                "revise",
                "--text",
                "Require a nonempty file.",
            ]),
            &tx,
        )
        .await;
        assert_eq!(revise.exit_code, 0, "{}", revise.stderr);
        let accept = run_cli_with_transport(&argv(&["--json", "decide", id, "accept"]), &tx).await;
        assert_eq!(accept.exit_code, 0, "{}", accept.stderr);
        assert!(!path.exists());

        let saved = run_cli_with_transport(&save, &tx).await;
        assert_eq!(saved.exit_code, 0, "{} {}", saved.stdout, saved.stderr);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
        let duplicate = run_cli_with_transport(&save, &tx).await;
        assert_ne!(duplicate.exit_code, 0);
        assert!(
            duplicate.stderr.contains("another name"),
            "{}",
            duplicate.stderr
        );
        assert!(!duplicate.stderr.contains("--force"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
        daemon.stop().await;
    }

    #[tokio::test]
    async fn cli_resume_grant_records_exactly_one_grant_with_exact_cap() {
        use yunta_domain::event::{CapKind, EventBody};
        use yunta_domain::id::RunId;
        use yunta_testkit::agent_double::{
            ProtocolTestMode, ProtocolTestProvider, TestProviderTrace,
        };

        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "resume-grant").await;
        // The step fails, so the agent profile of the second resume has it to take.
        engine.set_provider_factory(ProtocolTestProvider::factory(
            ProtocolTestMode::AlwaysQuotaExhausted,
            TestProviderTrace::new(),
        ));
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);

        let started = run_cli_with_transport(
            // A grant raises the limits a run has, and sets none.
            &argv(&[
                "--json",
                "run",
                "parity",
                "Grant test",
                "--max-cost",
                "$25",
                "--max-tokens",
                "600,000",
            ]),
            &tx,
        )
        .await;
        assert_eq!(
            started.exit_code, 3,
            "attached run settling on the question of its failure must exit 3: {}",
            started.stderr
        );
        let run_json: Value = serde_json::from_str(&started.stdout).unwrap();
        let run_id_str = run_json["id"].as_str().unwrap().to_string();
        let run_id = RunId::parse(&run_id_str).unwrap();
        assert_eq!(
            run_json["usage"]["meter"]["limit"],
            json!({ "cost": "25", "tokens": 600_000 })
        );

        // Check `yunta status <run> --node plan` and missing node error on real daemon.
        let node_status =
            run_cli_with_transport(&argv(&["status", &run_id_str, "--node", "plan"]), &tx).await;
        assert_eq!(
            node_status.exit_code, 0,
            "status --node failed: {}",
            node_status.stderr
        );
        assert!(node_status.stdout.contains("plan"));
        let bad_node =
            run_cli_with_transport(&argv(&["status", &run_id_str, "--node", "missing"]), &tx).await;
        assert_eq!(bad_node.exit_code, 1);

        // Stop run, then resume with `--grant 50000`, which is in tokens.
        let stop1 = run_cli_with_transport(&argv(&["stop", &run_id_str]), &tx).await;
        assert_eq!(stop1.exit_code, 0, "stop failed: {}", stop1.stderr);

        let resume1 =
            run_cli_with_transport(&argv(&["resume", &run_id_str, "--grant", "50000"]), &tx).await;
        assert_eq!(
            resume1.exit_code, 3,
            "a followed resume settling on that question exits as a run does: {}",
            resume1.stderr
        );

        let events1 = engine.events_for_run(&run_id).unwrap();
        let grants1: Vec<(CapKind, u64)> = events1
            .iter()
            .filter_map(|ev| match &ev.body {
                EventBody::GrantRecorded { cap, amount, node } => {
                    assert_eq!(node, &None);
                    Some((*cap, *amount))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            grants1,
            vec![(CapKind::Tokens, 50_000)],
            "expected exactly one Tokens grant, got: {grants1:?}"
        );

        // Stop again, then resume with `--grant 3 --cap visits --agent-profile reviewer`.
        let stop2 = run_cli_with_transport(&argv(&["stop", &run_id_str]), &tx).await;
        assert_eq!(stop2.exit_code, 0, "stop2 failed: {}", stop2.stderr);

        let resume2 = run_cli_with_transport(
            &argv(&[
                "resume",
                &run_id_str,
                "--grant",
                "3",
                "--cap",
                "visits",
                "--agent-profile",
                "reviewer",
            ]),
            &tx,
        )
        .await;
        assert_eq!(resume2.exit_code, 3, "resume2 failed: {}", resume2.stderr);

        let events2 = engine.events_for_run(&run_id).unwrap();
        let grants2: Vec<(CapKind, u64)> = events2
            .iter()
            .filter_map(|ev| match &ev.body {
                EventBody::GrantRecorded { cap, amount, .. } => Some((*cap, *amount)),
                _ => None,
            })
            .collect();
        assert_eq!(
            grants2,
            vec![(CapKind::Tokens, 50_000), (CapKind::Visits, 3)],
            "visits grant must never emit a stray Tokens grant: {grants2:?}"
        );
        let resumed_with_reviewer = events2.iter().any(|ev| {
            matches!(
                &ev.body,
                EventBody::RunResumed {
                    agent_profile_override: Some(r), ..
                } if r.as_str() == "reviewer"
            )
        });
        assert!(
            resumed_with_reviewer,
            "expected agent_profile_override=reviewer"
        );

        let grant = |more: &'static [&'static str]| {
            let mut line = argv(&["--json", "grant", &run_id_str]);
            line.extend(argv(more));
            line
        };
        let before = engine.events_for_run(&run_id).unwrap().len();
        let shown = run_cli_with_transport(&grant(&["$7", "--preview"]), &tx).await;
        assert_eq!(shown.exit_code, 0, "preview failed: {}", shown.stderr);
        let shown: Value = serde_json::from_str(&shown.stdout).unwrap();
        assert_eq!(shown["cap"], "cost");
        assert_eq!(shown["written"]["kind"], "grants", "{shown}");
        assert_eq!(engine.events_for_run(&run_id).unwrap().len(), before);
        let signed = run_cli_with_transport(&grant(&["$7"]), &tx).await;
        assert_eq!(signed.exit_code, 0, "grant failed: {}", signed.stderr);
        let signed: Value = serde_json::from_str(&signed.stdout).unwrap();
        assert_eq!(signed["run"]["usage"]["meter"]["limit"]["cost"], "32");

        // `yunta grant --node` raises one node's cap; what the whole run may use takes no node, and
        // the refusal names the cap that a node does take.
        let node_grant = run_cli_with_transport(
            &argv(&[
                "grant",
                &run_id_str,
                "20000",
                "--cap",
                "session_tokens",
                "--node",
                "plan",
            ]),
            &tx,
        )
        .await;
        assert_eq!(
            node_grant.exit_code, 0,
            "node grant failed: {}",
            node_grant.stderr
        );
        let last = engine.events_for_run(&run_id).unwrap();
        assert!(last.iter().any(|ev| matches!(
            &ev.body,
            EventBody::GrantRecorded { cap: CapKind::SessionTokens, amount: 20_000, node: Some(node) }
                if node.as_str() == "plan"
        )));
        let refused = run_cli_with_transport(
            &argv(&[
                "grant",
                &run_id_str,
                "5",
                "--cap",
                "tokens",
                "--node",
                "plan",
            ]),
            &tx,
        )
        .await;
        assert_ne!(refused.exit_code, 0);
        assert!(
            refused.stderr.contains("session_tokens"),
            "the refusal names the cap a node takes: {}",
            refused.stderr
        );

        daemon.stop().await;
    }

    #[tokio::test]
    async fn cli_config_save_enforces_absent_cas_and_force_overwrite() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "cfg-cas").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);

        let new_cfg = tmp.path().join("updated.yaml");
        std::fs::write(
            &new_cfg,
            "version: 1\nagent_profiles:\n  builder:\n    provider: claude\n    model: claude-sonnet-4-6\n",
        )
        .unwrap();

        // `.yunta/config.yaml` already exists -> omitting `--expected` and `--force` must fail with conflict (exit 2).
        let conflict =
            run_cli_with_transport(&argv(&["config", "save", new_cfg.to_str().unwrap()]), &tx)
                .await;
        assert_eq!(
            conflict.exit_code, 2,
            "expected CAS conflict when config already exists; stdout={}, stderr={}",
            conflict.stdout, conflict.stderr
        );

        // Wrong `--expected` revision must also fail with conflict (exit 2).
        let wrong_rev = run_cli_with_transport(
            &argv(&[
                "config",
                "save",
                new_cfg.to_str().unwrap(),
                "--expected",
                "0000deadbeef",
            ]),
            &tx,
        )
        .await;
        assert_eq!(wrong_rev.exit_code, 2);

        // Matching `--expected` SHA-256 succeeds and updates `.yunta/config.yaml`.
        let orig_bytes = std::fs::read(engine.project_root().join(".yunta/config.yaml")).unwrap();
        let orig_sha = yunta_engine::workflows::sha256_hex(&orig_bytes);
        let ok_cas = run_cli_with_transport(
            &argv(&[
                "config",
                "save",
                new_cfg.to_str().unwrap(),
                "--expected",
                &orig_sha,
            ]),
            &tx,
        )
        .await;
        assert_eq!(
            ok_cas.exit_code, 0,
            "matching CAS save failed: {}",
            ok_cas.stderr
        );
        let on_disk =
            std::fs::read_to_string(engine.project_root().join(".yunta/config.yaml")).unwrap();
        assert!(on_disk.contains("claude-sonnet-4-6"));

        // `--force` performs a checked overwrite of the existing file.
        let force_cfg = tmp.path().join("forced.yaml");
        std::fs::write(
            &force_cfg,
            "version: 1\nagent_profiles:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
        )
        .unwrap();
        let ok_force = run_cli_with_transport(
            &argv(&["config", "save", force_cfg.to_str().unwrap(), "--force"]),
            &tx,
        )
        .await;
        assert_eq!(
            ok_force.exit_code, 0,
            "--force config save failed: {}",
            ok_force.stderr
        );
        let after_force =
            std::fs::read_to_string(engine.project_root().join(".yunta/config.yaml")).unwrap();
        assert!(after_force.contains("gpt-5.3-codex"));

        // Absent person config succeeds on first save, then conflicts on second save without `--force`.
        let first_person = run_cli_with_transport(
            &argv(&[
                "config",
                "save",
                new_cfg.to_str().unwrap(),
                "--scope",
                "person",
            ]),
            &tx,
        )
        .await;
        assert_eq!(
            first_person.exit_code, 0,
            "first person config save failed: {}",
            first_person.stderr
        );
        let second_person = run_cli_with_transport(
            &argv(&[
                "config",
                "save",
                new_cfg.to_str().unwrap(),
                "--scope",
                "person",
            ]),
            &tx,
        )
        .await;
        assert_eq!(second_person.exit_code, 2);

        daemon.stop().await;
    }

    #[tokio::test]
    async fn nonexistent_run_mutations_return_not_found_and_write_zero_events() {
        use yunta_domain::id::RunId;

        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "no-orphan").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let ghost = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

        for args in [
            &["stop", ghost][..],
            &["grant", ghost, "100"][..],
            &["close", ghost][..],
            &["resume", ghost][..],
        ] {
            let out = run_cli_with_transport(&argv(args), &tx).await;
            assert_eq!(
                out.exit_code, 1,
                "expected not_found error for {args:?}; stdout={} stderr={}",
                out.stdout, out.stderr
            );
        }

        let ghost_id = RunId::parse(ghost).unwrap();
        let events = engine.events_for_run(&ghost_id).unwrap();
        assert!(
            events.is_empty(),
            "mutations on nonexistent run must write zero events: {events:?}"
        );

        daemon.stop().await;
    }

    #[tokio::test]
    async fn doctor_and_scoped_config_check_catch_invalid_project_config_and_init_keeps_existing() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "scoped-cfg").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);

        // `yunta init` without `--force` preserves existing `.yunta/config.yaml`.
        let init_keep = run_cli_with_transport(&argv(&["init"]), &tx).await;
        assert_eq!(init_keep.exit_code, 0, "init failed: {}", init_keep.stderr);
        assert!(
            init_keep.stdout.contains("existing config kept"),
            "expected existing config kept: {}",
            init_keep.stdout
        );

        // Write valid person config, break project config.
        std::fs::create_dir_all(engine.person_root()).unwrap();
        std::fs::write(engine.person_root().join("config.yaml"), "version: 1\n").unwrap();
        std::fs::write(
            engine.project_root().join(".yunta/config.yaml"),
            "version: 99\nbogus_key: 1\n",
        )
        .unwrap();

        // `--scope person` passes because only person layer is checked.
        let person_ok =
            run_cli_with_transport(&argv(&["check", "--config", "--scope", "person"]), &tx).await;
        assert_eq!(
            person_ok.exit_code, 0,
            "person-scoped check should pass: {}",
            person_ok.stderr
        );

        // `--scope project` fails validation (exit 2) on broken project config.
        let proj_bad =
            run_cli_with_transport(&argv(&["check", "--config", "--scope", "project"]), &tx).await;
        assert_eq!(proj_bad.exit_code, 2);

        // `yunta doctor` fails (exit 1) when default config layers have diagnostics.
        let doc_bad = run_cli_with_transport(&argv(&["doctor"]), &tx).await;
        assert_eq!(doc_bad.exit_code, 1);

        daemon.stop().await;
    }

    #[tokio::test]
    async fn provider_probe_exits_zero_or_one_across_human_json_and_tsv() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "provider-probe").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);

        let fake_acp = tmp.path().join("fake-cli-probe");
        std::fs::write(
            &fake_acp,
            "#!/bin/sh\nwhile IFS= read -r line; do\n  printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{}}}\\n'\n  break\ndone\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake_acp, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::create_dir_all(engine.person_root()).unwrap();
        std::fs::write(
            engine.person_root().join("config.yaml"),
            format!(
                "version: 1\nproviders:\n  ok-acp:\n    acp: [\"{}\"]\n  bad-acp:\n    acp: [\"definitely-missing-cli-probe-xyz\"]\n",
                fake_acp.display()
            ),
        )
        .unwrap();

        // A ready provider exits 0 across human, --json, and --tsv.
        let ok_json = run_cli_with_transport(
            &argv(&["--json", "provider", "probe", "ok-acp", "--loads", "run"]),
            &tx,
        )
        .await;
        assert_eq!(
            ok_json.exit_code, 0,
            "a ready provider must exit 0; stdout={} stderr={}",
            ok_json.stdout, ok_json.stderr
        );
        let parsed: Value = serde_json::from_str(&ok_json.stdout).unwrap();
        assert_eq!(parsed["problems"], json!(0));
        assert_eq!(parsed["verdict"], json!("Ready."));
        assert_eq!(parsed["plan"]["loads"], json!("run"));

        let ok_human = run_cli_with_transport(&argv(&["provider", "probe", "ok-acp"]), &tx).await;
        assert_eq!(ok_human.exit_code, 0);
        assert!(ok_human.stdout.contains("Proof"), "{}", ok_human.stdout);
        assert!(ok_human.stdout.contains("Ready."), "{}", ok_human.stdout);

        let ok_tsv =
            run_cli_with_transport(&argv(&["--tsv", "provider", "probe", "ok-acp"]), &tx).await;
        assert_eq!(ok_tsv.exit_code, 0);
        assert!(
            ok_tsv.stdout.contains("proof\tstarts\tpassed\t"),
            "{}",
            ok_tsv.stdout
        );

        // A provider whose plan has a problem exits 1 across human, --json, and --tsv.
        let bad_json =
            run_cli_with_transport(&argv(&["--json", "provider", "probe", "bad-acp"]), &tx).await;
        assert_eq!(bad_json.exit_code, 1);
        let bad_parsed: Value = serde_json::from_str(&bad_json.stdout).unwrap();
        assert_eq!(bad_parsed["verdict"], json!("Not ready: 1 problem."));

        let bad_human = run_cli_with_transport(&argv(&["provider", "probe", "bad-acp"]), &tx).await;
        assert_eq!(bad_human.exit_code, 1);
        // Like every check that fails, the human answer goes to stderr.
        assert!(
            bad_human.stderr.contains("Not ready: 1 problem."),
            "{}",
            bad_human.stderr
        );

        let bad_tsv =
            run_cli_with_transport(&argv(&["--tsv", "provider", "probe", "bad-acp"]), &tx).await;
        assert_eq!(bad_tsv.exit_code, 1);
        assert!(
            bad_tsv.stdout.contains("plan\tcli\tproblem\t"),
            "{}",
            bad_tsv.stdout
        );

        // `--provider` alone is a usage error; it only shapes `doctor --box`.
        let doctor_provider =
            run_cli_with_transport(&argv(&["doctor", "--provider", "ok-acp"]), &tx).await;
        assert_eq!(doctor_provider.exit_code, 2);
        let doctor_loads = run_cli_with_transport(
            &argv(&[
                "doctor",
                "--box",
                "--provider",
                "ok-acp",
                "--loads",
                "run",
                "--",
                "true",
            ]),
            &tx,
        )
        .await;
        assert_eq!(doctor_loads.exit_code, 2);
        let conflict_rebuild =
            run_cli_with_transport(&argv(&["doctor", "--rebuild", "--provider", "ok-acp"]), &tx)
                .await;
        assert_eq!(conflict_rebuild.exit_code, 2);

        daemon.stop().await;
    }
}
