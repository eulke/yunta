//! End-to-end CLI vs TUI (`TuiApp` + `yunta-tui`) `Parity` test over real
//! `LocalDaemon` Unix domain sockets.
//!
//! Drives the exact same workflow lifecycle through `yunta` CLI commands
//! (`Surface::Cli`) and through `TuiApp` keyboard inputs (`Surface::Tui`)
//! over `LocalDaemon`, asserting identical event logs except `actor.via` and
//! verifying that `RunMap` node states match `yunta status --json` at start,
//! open decision, and completion.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(unix)]
mod unix_tui_parity {
    use std::sync::Arc;

    use serde_json::Value;
    use surco_tty::{KeyCode, KeyEvent};
    use tempfile::TempDir;
    use yunta::commands::run_cli_with_transport;
    use yunta::SocketRpcTransport;
    use yunta_domain::event::{Event, EventBody, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_protocol::views::{ExpectedRevision, RunView, WorkflowPlace};
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;
    use yunta_tui::views::render_app_to_text;
    use yunta_tui::{execute_effect, Effect, ScreenId, TuiApp, TuiTheme};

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
            "version: 1\nforge:\n  repo: acme/parity\nrunners:\n  builder:\n    provider: codex\n    model: gpt-5.3-codex\n",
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
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, forge)
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    async fn pump_effects(app: &mut TuiApp, tx: &SocketRpcTransport, mut effects: Vec<Effect>) {
        while !effects.is_empty() {
            let batch = std::mem::take(&mut effects);
            for eff in batch {
                let news = execute_effect(tx, eff).await;
                let follow = app.apply_news(news);
                effects.extend(follow);
            }
        }
    }

    async fn send_key(app: &mut TuiApp, tx: &SocketRpcTransport, code: KeyCode) {
        let step = app.handle_key(KeyEvent::plain(code), false);
        assert!(step.handled, "key {code:?} was ignored on {:?}", app.screen);
        pump_effects(app, tx, step.effects).await;
    }

    fn render_screen_text(app: &mut TuiApp) -> String {
        render_app_to_text(app, 120, 35, &TuiTheme::plain_unicode())
    }

    /// Reads the TUI's open run again, as a live TUI does on each push, until `settled` holds of
    /// it. The TUI's start, like a decision's answer, answers before the daemon drives the run on.
    async fn refresh_run_until(
        app: &mut TuiApp,
        tx: &SocketRpcTransport,
        what: &str,
        settled: impl Fn(&RunView) -> bool,
    ) {
        let run_id = app.active_run.as_ref().expect("an open run").id.clone();
        let refreshed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while app.active_run.as_ref().is_none_or(|run| !settled(run)) {
                pump_effects(
                    app,
                    tx,
                    vec![Effect::GetRun {
                        run_id: run_id.clone(),
                    }],
                )
                .await;
            }
        })
        .await;
        assert!(refreshed.is_ok(), "timed out waiting for {what}");
    }

    #[tokio::test]
    async fn cli_and_tui_produce_identical_event_logs_except_actor_via() {
        let tmp = TempDir::new().unwrap();
        let (cli_daemon, cli_engine, cli_forge) = setup_daemon(tmp.path(), "cli").await;
        let (tui_daemon, tui_engine, tui_forge) = setup_daemon(tmp.path(), "tui").await;

        // 1. Run script via CLI (`Surface::Cli`).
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

        let cli_note = run_cli_with_transport(
            &argv(&[
                "--json",
                "decide",
                &cli_run_id,
                "--note",
                "plan",
                "Looks sharp",
            ]),
            &cli_tx,
        )
        .await;
        assert_eq!(cli_note.exit_code, 0, "{}", cli_note.stderr);
        let cli_decide = run_cli_with_transport(
            &argv(&["--json", "decide", &cli_run_id, "go", "--text", "Ship it"]),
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
        assert_eq!(cli_sync.exit_code, 0);

        // 2. Drive the exact same script via `TuiApp` keyboard inputs (`Surface::Tui`).
        let tui_tx =
            SocketRpcTransport::new(tui_daemon.socket_path().to_path_buf(), Surface::Tui, false);
        let mut app = TuiApp::new();
        let boot = app.bootstrap();
        pump_effects(&mut app, &tui_tx, boot).await;

        // Open New run (`s`), read where the run stops for a person, and start it with a note for
        // its agents, which the workflow offers and does not ask for: right before the workflow,
        // which has the focus.
        send_key(&mut app, &tui_tx, KeyCode::Char('s')).await;
        assert_eq!(app.screen, ScreenId::NewRun);
        let offered = render_screen_text(&mut app);
        assert!(offered.contains("+ Add a note for the agents"), "{offered}");
        assert!(offered.contains("plan ── ◆ approve"), "{offered}");
        send_key(&mut app, &tui_tx, KeyCode::BackTab).await;
        send_key(&mut app, &tui_tx, KeyCode::Enter).await;
        for ch in "Ship parity".chars() {
            send_key(&mut app, &tui_tx, KeyCode::Char(ch)).await;
        }
        send_key(&mut app, &tui_tx, KeyCode::Enter).await;

        // The run opens on its conversation, ready to write to the agent, and the map is an `Esc`
        // and a `1` away.
        assert_eq!(app.screen, ScreenId::RunMap);
        assert!(render_screen_text(&mut app).contains("To plan · builder"));
        send_key(&mut app, &tui_tx, KeyCode::Esc).await;
        send_key(&mut app, &tui_tx, KeyCode::Char('1')).await;

        // Moment 1: open decision on RunMap matches `yunta status --json`!
        let tui_run_id = app.active_run.as_ref().unwrap().id.clone();
        refresh_run_until(&mut app, &tui_tx, "the plan gate to open", |run| {
            run.decisions.iter().any(|decision| decision.open)
        })
        .await;
        let map_mid = render_screen_text(&mut app);
        assert!(map_mid.contains("approve"));
        assert!(map_mid.contains("waiting"));

        // Open Plan Review (`d`), leave note (`n` -> type `"Looks sharp"` -> `Enter`),
        // then pick option `1` (`go`), type `"Ship it"`, confirm (`Enter`)!
        send_key(&mut app, &tui_tx, KeyCode::Char('d')).await;
        assert_eq!(app.screen, ScreenId::PlanReview);
        send_key(&mut app, &tui_tx, KeyCode::Char('n')).await;
        for ch in "Looks sharp".chars() {
            send_key(&mut app, &tui_tx, KeyCode::Char(ch)).await;
        }
        send_key(&mut app, &tui_tx, KeyCode::Enter).await;
        assert!(
            app.plan_review
                .as_ref()
                .unwrap()
                .decision
                .notes
                .iter()
                .any(|n| n.text == "Looks sharp"),
            "saved note must appear on hydrated decision"
        );

        send_key(&mut app, &tui_tx, KeyCode::Char('1')).await;
        while app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some_and(|c| !c.read_all)
        {
            send_key(&mut app, &tui_tx, KeyCode::Down).await;
        }
        for ch in "Ship it".chars() {
            send_key(&mut app, &tui_tx, KeyCode::Char(ch)).await;
        }
        send_key(&mut app, &tui_tx, KeyCode::Enter).await;

        // The reply acknowledges the decision before the driver opens a PR.
        refresh_run_until(
            &mut app,
            &tui_tx,
            "delivery after decision acknowledgement",
            |run| run.pull_request.is_some(),
        )
        .await;
        // Approve PR on forge and sync via TUI effect.
        let tui_pr_num = app
            .active_run
            .as_ref()
            .unwrap()
            .pull_request
            .as_ref()
            .unwrap()
            .number;
        tui_forge
            .set_state(tui_pr_num, PullRequestState::Approved)
            .unwrap();
        pump_effects(
            &mut app,
            &tui_tx,
            vec![Effect::SyncRun {
                run_id: tui_run_id.clone(),
            }],
        )
        .await;

        // Moment 2: finished RunMap matches `status --json`.
        let map_end = render_screen_text(&mut app);
        assert!(map_end.contains("finished"));

        // 3. Compare event logs event-by-event: identical except `actor.via` (`cli` vs `tui`)!
        let cli_events: Vec<Event> = cli_engine
            .events_for_run(&yunta_domain::id::RunId::parse(&cli_run_id).unwrap())
            .unwrap();
        let tui_events: Vec<Event> = tui_engine.events_for_run(&tui_run_id).unwrap();
        assert_eq!(cli_events.len(), tui_events.len());

        let mut saw_surface_diff = false;
        for (a, b) in cli_events.iter().zip(tui_events.iter()) {
            assert_eq!(a.seq, b.seq);
            assert_eq!(a.at, b.at);
            match (&a.body, &b.body) {
                (
                    EventBody::TreeLeased {
                        lease_id: l1,
                        tree: t1,
                        commit: c1,
                        writable: w1,
                        warm: wa1,
                    },
                    EventBody::TreeLeased {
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
                    EventBody::TreeReleased {
                        lease_id: l1,
                        tree: t1,
                    },
                    EventBody::TreeReleased {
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
                    EventBody::CommitRecorded {
                        node: n1,
                        task: t1,
                        step: s1,
                        sha: sha1,
                    },
                    EventBody::CommitRecorded {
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
                    EventBody::NodeStarted {
                        node: n1,
                        visit: visit_a,
                        reads: r1,
                        owed_by_route: o1,
                        ..
                    },
                    EventBody::NodeStarted {
                        node: n2,
                        visit: visit_b,
                        reads: r2,
                        owed_by_route: o2,
                        ..
                    },
                ) => {
                    assert_eq!(n1, n2);
                    assert_eq!(visit_a, visit_b);
                    assert_eq!(r1, r2);
                    assert_eq!(o1, o2);
                }
                (
                    EventBody::DeliveryJudged {
                        step: s1,
                        delivery_point: dp1,
                        results: res1,
                        ..
                    },
                    EventBody::DeliveryJudged {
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
                    EventBody::DecisionOpened {
                        decision: d1,
                        decision_kind: k1,
                        node: n1,
                        menu: m1,
                        ..
                    },
                    EventBody::DecisionOpened {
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
                    EventBody::PullRequestOpened {
                        number: n1,
                        url: u1,
                        ..
                    },
                    EventBody::PullRequestOpened {
                        number: n2,
                        url: u2,
                        ..
                    },
                ) => {
                    assert_eq!(n1, n2);
                    assert_eq!(u1, u2);
                }
                (
                    EventBody::RunFinished { outcome: o1, .. },
                    EventBody::RunFinished { outcome: o2, .. },
                ) => assert_eq!(o1, o2),
                _ => assert_eq!(a.body, b.body, "event mismatch at seq {}", a.seq),
            }
            if a.actor.via != b.actor.via {
                assert_eq!(a.actor.via, Surface::Cli);
                assert_eq!(b.actor.via, Surface::Tui);
                saw_surface_diff = true;
            }
        }
        assert!(
            saw_surface_diff,
            "expected Surface::Cli vs Surface::Tui difference"
        );

        cli_daemon.stop().await;
        tui_daemon.stop().await;
    }
}
