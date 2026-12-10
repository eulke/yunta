//! End-to-end CLI vs MCP `Parity` test over real `LocalDaemon` Unix domain sockets.
//!
//! Runs the exact same workflow lifecycle (workflow creation, run start, gate note,
//! gate approval, external PR approval + sync, receipt verification) once through
//! `yunta` CLI commands and once through `yunta mcp` JSON-RPC tool calls, and asserts
//! that the resulting event logs match event-by-event except `actor.via` (`cli` vs `mcp`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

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
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    shows: [nodes.plan.tasks]
    ask: always
    options:
      - { id: go, label: Approve }
      - { id: adjust, label: Adjust, to: plan, max: 2 }
  open-pr:
    kind: pull_request
    after: [approve]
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
            "version: 1\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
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

        let forge = Arc::new(InMemoryForge::new());
        let engine =
            Arc::new(Engine::open(proj, person, data, forge.clone(), fixed_clock(), true).unwrap());
        engine
            .workflows()
            .save(
                "parity",
                &WorkflowPlace::Project,
                PARITY_WF,
                &ExpectedRevision::Absent,
            )
            .unwrap();
        let dispatcher = Arc::new(Dispatcher::new(
            engine.clone(),
            sock.clone(),
            "alice".to_string(),
        ));
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, forge)
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    async fn mcp_call(
        server: &McpServer<SocketRpcTransport>,
        id: u64,
        name: &str,
        args: Value,
    ) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": args
            }
        });
        let raw = server.handle_line(&req.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["result"]["isError"],
            Value::Bool(false),
            "MCP call `{name}` failed: {parsed}"
        );
        parsed["result"]["structuredContent"].clone()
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
            cli_start.exit_code, 0,
            "cli run failed: {}",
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
        let cli_pr_num = cli_after_go["pull_request"]["number"].as_u64().unwrap();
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
        let mcp = McpServer::new(mcp_tx);
        let mcp_run = mcp_call(
            &mcp,
            1,
            "run_start",
            json!({ "workflow": "parity", "request": "Ship parity" }),
        )
        .await;
        let mcp_run_id = mcp_run["id"].as_str().unwrap().to_string();
        let mcp_dec_id = mcp_run["decisions"][0]["id"].as_str().unwrap().to_string();

        let _ = mcp_call(
            &mcp,
            2,
            "decision_note",
            json!({
                "run_id": mcp_run_id,
                "decision_id": mcp_dec_id,
                "part": { "kind": "plan" },
                "passage": null,
                "text": "Looks sharp"
            }),
        )
        .await;
        let mcp_after_go = mcp_call(
            &mcp,
            3,
            "decision_resolve",
            json!({
                "run_id": mcp_run_id,
                "decision_id": mcp_dec_id,
                "option": "go",
                "text": "Ship it"
            }),
        )
        .await;
        let mcp_pr_num = mcp_after_go["pull_request"]["number"].as_u64().unwrap();
        mcp_forge
            .set_state(mcp_pr_num, PullRequestState::Approved)
            .unwrap();

        let _ = mcp_call(&mcp, 4, "run_sync", json!({ "run_id": mcp_run_id })).await;
        let mcp_ver = mcp_call(&mcp, 5, "run_verify", json!({ "run_id": mcp_run_id })).await;
        assert_eq!(mcp_ver["ok"], Value::Bool(true));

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
        assert_eq!(cli_receipt.delivered_commit, mcp_receipt.delivered_commit);
        assert_eq!(cli_receipt.sessions, mcp_receipt.sessions);
        assert_eq!(cli_receipt.tokens, mcp_receipt.tokens);
        assert_eq!(cli_receipt.cited_objects, mcp_receipt.cited_objects);
        assert_eq!(cli_receipt.created_at, mcp_receipt.created_at);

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

    #[tokio::test]
    async fn cli_init_check_config_and_pack_discovery_work_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _forge) = setup_daemon(tmp.path(), "init-cfg").await;
        let tx = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);

        // `yunta init --force` installs bundled starter pack and writes valid config.
        let init = run_cli_with_transport(&argv(&["init", "--force"]), &tx).await;
        assert_eq!(init.exit_code, 0, "init failed: {}", init.stderr);
        assert!(
            init.stdout.contains("Project initialized")
                && !init.stdout.trim_start().starts_with('{'),
            "expected Surco rendered output, got: {}",
            init.stdout
        );

        // `yunta list` discovers starter pack workflows in aligned Surco output.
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
            bad.exit_code, 1,
            "invalid config must fail check; stdout={}, stderr={}",
            bad.stdout, bad.stderr
        );

        // `yunta project add/show/remove` round-trips real arguments.
        let add =
            run_cli_with_transport(&argv(&["project", "add", "alpha", "/tmp/alpha"]), &tx).await;
        assert_eq!(add.exit_code, 0, "project add failed: {}", add.stderr);
        let show = run_cli_with_transport(&argv(&["project", "show", "alpha"]), &tx).await;
        assert_eq!(show.exit_code, 0, "project show failed: {}", show.stderr);
        assert!(
            show.stdout.contains("/tmp/alpha"),
            "show output: {}",
            show.stdout
        );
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

        daemon.stop().await;
    }
}
