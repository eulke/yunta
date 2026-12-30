//! One lifecycle by the commands of the CLI and by the keys of the terminal, each over a real
//! daemon: the two leave the same log but for the surface each act came by.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(unix)]
mod at_a_terminal;

#[cfg(unix)]
#[path = "parity/git.rs"]
mod git;

#[cfg(unix)]
mod unix_tui_parity {
    use std::sync::Arc;

    use serde_json::Value;
    use surco_tty::KeyCode;
    use tempfile::TempDir;
    use yunta::commands::run_cli_with_transport;
    use yunta::SocketRpcTransport;
    use yunta_domain::event::{Event, EventBody, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_protocol::views::{ExpectedRevision, WorkflowPlace};
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;
    use yunta_tui::InitialView;

    use crate::at_a_terminal::Person;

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

        super::git::attach_origin(root, &proj, label);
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
                "how",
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

        // 2. Drive the exact same script by keys (`Surface::Tui`).
        let mut person = Person::opens(tui_daemon.socket_path(), InitialView::Inbox);

        // New run says where the run stops for a person, and offers a note for its agents that the
        // workflow does not ask for: right before the workflow, which has the focus.
        person.presses(KeyCode::Char('s'));
        person
            .reads(&["plan ── ◆ approve", "+ Add a note for the agents"])
            .await;
        person.presses(KeyCode::BackTab);
        person.presses(KeyCode::Enter);
        person.types("Ship parity");
        person.presses(KeyCode::Enter);

        // The run opens in its window, and there it asks what the CLI showed.
        person
            .reads(&["Ship parity", "Needs you", "Apply requested change"])
            .await;
        person.approves_with_a_note("Looks sharp", "Ship it").await;

        // The answer is taken before the daemon opens the pull request.
        person
            .reads(&[
                "Opened pull request #",
                "Answers itself once the pull request",
            ])
            .await;
        let tui_run = tui_engine.list_runs().unwrap().remove(0);
        let tui_run_id = tui_run.id.clone();
        let opened = tui_run.pull_request.expect("the run opened a pull request");
        tui_forge
            .set_state(opened.number, PullRequestState::Approved)
            .unwrap();
        person.takes_key('y', "Refresh pull request").await;
        person.reads(&["Delivered"]).await;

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
                    EventBody::ChangeRecorded {
                        commit: sha1,
                        change: c1,
                    },
                    EventBody::ChangeRecorded {
                        commit: sha2,
                        change: c2,
                    },
                ) => {
                    assert_eq!(c1, c2, "both runs changed the same files");
                    assert_eq!(sha1.len(), 40);
                    assert_eq!(sha2.len(), 40);
                }
                (
                    EventBody::NodeStarted {
                        node: n1,
                        visit: visit_a,
                        reads: r1,
                        ..
                    },
                    EventBody::NodeStarted {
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
