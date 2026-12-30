//! Real end-to-end tests over `LocalDaemon` Unix domain sockets verifying:
//! 1. A terminal that opens reads what the daemon has, globally installed packs included, and
//!    then what the runs do arrives by itself, also while the daemon owes it an answer that takes
//!    long: a side chat that waits, a CLI that does not say its models, a run that goes on.
//! 2. Scoped `config.get` + CAS `config.save` round-trip and stale-revision
//!    conflict detection over a real daemon.
//! 3. `McpServer` over persistent `SocketRpcTransport` returning real typed
//!    `schemars` `inputSchema`s and reusing a single initialized daemon socket
//!    across multiple consecutive tool calls.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(unix)]
mod at_a_terminal;

#[cfg(unix)]
mod unix_live_subscriptions {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{json, Value};
    use surco_tty::{KeyCode, KeyEvent};
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use yunta::SocketRpcTransport;
    use yunta_domain::event::{CapKind, EventBody, RunStatus, Surface};
    use yunta_domain::id::Timestamp;
    use yunta_domain::spend::WrittenLimit;
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::{InMemoryForge, PullRequestState};
    use yunta_mcp::McpServer;
    use yunta_protocol::methods::{AuditExportParams, Method, RunRequest};
    use yunta_protocol::views::RunView;
    use yunta_providers::declaration::{CapabilitySet, ProviderKind};
    use yunta_providers::port::{
        BoxFuture, ProviderError, ProviderRuntime, Session, SessionControl, SessionEvent,
        SessionSpec, Turn,
    };
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;
    use yunta_testkit::parity::until;
    use yunta_tui::{
        DaemonPerformer, Effect, InitialView, News, ScreenId, SettingsScope, TuiApp, TuiTransport,
    };

    use crate::at_a_terminal::{Person, DAEMON_SECS};

    fn fixed_clock() -> Clock {
        Arc::new(|| Timestamp::from_millis(1_700_000_000_000))
    }

    const QUICK_WF: &str = r#"
version: 1
description: Quick command check
defaults:
  on_failure: { "*": ask }
nodes:
  check:
    kind: command
    script: "true"
"#;

    const GATED_WF: &str = r#"
version: 1
description: Gated review workflow
defaults:
  on_failure: { "*": ask }
nodes:
  approve:
    kind: gate
    ask: always
    options:
      - { id: go, label: Proceed }
"#;

    /// Changes a file, waits for its pull request, and has an agent work after that.
    const SHIPS_WF: &str = r#"
version: 1
description: Goes on once its pull request is approved
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  change:
    kind: command
    permissions: edit
    scope: tree
    script: "printf 'ready\n' > README.md"
  open-pr:
    kind: pull_request
    after: [change]
    title: Ready to ship
  wait-pr:
    kind: gate
    after: [open-pr]
    external: pull_request
    options:
      - { id: approved, label: Approved }
      - { id: merged, label: Merged }
      - { id: closed, label: Closed }
  announce:
    kind: agent
    after: [wait-pr]
    prompt: Say what changed.
    outputs: { summary: text }
"#;

    /// `boxed` is a machine where Yunta puts its own sandbox around what it launches.
    async fn setup_daemon_with_global_pack(
        root: &std::path::Path,
        boxed: bool,
    ) -> (LocalDaemon, Arc<Engine>, std::path::PathBuf) {
        setup_daemon_with_forge(root, boxed, Arc::new(InMemoryForge::new())).await
    }

    async fn setup_daemon_with_forge(
        root: &std::path::Path,
        boxed: bool,
        forge: Arc<InMemoryForge>,
    ) -> (LocalDaemon, Arc<Engine>, std::path::PathBuf) {
        let proj = root.join("proj");
        let person = root.join("person");
        let data = root.join("data");
        let sock = root.join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nproject:\n  base: main\nagent_profiles:\n  builder:\n    provider: claude\n    model: sonnet\n",
        )
        .unwrap();
        std::fs::write(proj.join("README.md"), "live subscription test\n").unwrap();

        // Install a real global workflow pack into person layer (`person/packs/demo`).
        let pack_dir = person.join("packs/demo");
        std::fs::create_dir_all(pack_dir.join("workflows")).unwrap();
        std::fs::write(
            pack_dir.join("pack.yaml"),
            "name: demo\npublisher: demo\nversion: 0.1.0\ndescription: Global demo pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/quick.yaml\n    - workflows/gated.yaml\n    - workflows/ships.yaml\n",
        )
        .unwrap();
        std::fs::write(pack_dir.join("workflows/quick.yaml"), QUICK_WF).unwrap();
        std::fs::write(pack_dir.join("workflows/gated.yaml"), GATED_WF).unwrap();
        std::fs::write(pack_dir.join("workflows/ships.yaml"), SHIPS_WF).unwrap();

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

        let engine = Arc::new(
            Engine::open(
                proj.clone(),
                person,
                data,
                forge,
                fixed_clock(),
                !boxed,
                yunta_testkit::host::host_paths(root.join("home")),
            )
            .unwrap(),
        );
        let dispatcher =
            Arc::new(Dispatcher::new(engine.clone(), sock.clone(), "alice".to_string()).unwrap());
        let daemon = LocalDaemon::bind(sock, dispatcher).await.unwrap();
        (daemon, engine, proj)
    }

    async fn drain_news_until(
        app: &mut TuiApp,
        performer: &DaemonPerformer<SocketRpcTransport>,
        news_tx: &mpsc::UnboundedSender<News>,
        news_rx: &mut mpsc::UnboundedReceiver<News>,
        mut pred: impl FnMut(&TuiApp) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(DAEMON_SECS);
        loop {
            while let Ok(news) = news_rx.try_recv() {
                let effects = app.apply_news(news);
                performer.dispatch_all(effects, news_tx);
            }
            if pred(app) {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for expected TuiApp state (last_error={:?}, notice={:?})",
                app.last_error,
                app.notice
            );
            if let Ok(Some(news)) = tokio::time::timeout(remaining, news_rx.recv()).await {
                let effects = app.apply_news(news);
                performer.dispatch_all(effects, news_tx);
            }
        }
    }

    /// Says the start of an answer and never ends it, which is an agent at work and also a side
    /// chat that answers.
    #[derive(Clone, Default)]
    struct NeverEnds;

    struct Control {
        _events: mpsc::Sender<SessionEvent>,
    }

    impl ProviderRuntime for NeverEnds {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Claude
        }

        fn open(&self, _: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
            Box::pin(async {
                let (events_in, events) = mpsc::channel(4);
                let delta = "It waits for you to answer.".to_string();
                events_in.send(SessionEvent::Voice { delta }).await.unwrap();
                Ok(Session {
                    control: Arc::new(Control { _events: events_in }),
                    events,
                    capabilities: CapabilitySet::default(),
                    backend: yunta_domain::launch::SandboxBackend::External,
                })
            })
        }
    }

    impl SessionControl for Control {
        fn send(&self, _: Turn) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }

        fn interrupt(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }

        fn close(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }

        fn resume_handle(&self) -> Option<String> {
            None
        }
    }

    async fn starts(daemon: &LocalDaemon, workflow: &str, request: &str) -> RunView {
        starts_within(daemon, workflow, request, WrittenLimit::default()).await
    }

    async fn starts_within(
        daemon: &LocalDaemon,
        workflow: &str,
        request: &str,
        limit: WrittenLimit,
    ) -> RunView {
        let cli = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let asked = RunRequest {
            workflow: workflow.into(),
            request: Some(request.into()),
            limit,
            ..Default::default()
        };
        let started = cli
            .invoke(Method::RunStart, serde_json::to_value(asked).unwrap())
            .await;
        serde_json::from_value(started.unwrap()).unwrap()
    }

    /// What a terminal with one run open subscribes to: the runs, the decisions, the merge queue,
    /// the initiatives, the run and its voice.
    const TOPICS: usize = 6;

    /// How many times the daemon answered `method` to the person's terminal.
    fn answered(daemon: &LocalDaemon, method: &str) -> usize {
        let dispatcher = daemon.ready_dispatcher().expect("ready dispatcher");
        let audit = dispatcher
            .audit()
            .export(&AuditExportParams::default())
            .unwrap();
        let records = audit.records.iter();
        records
            .filter(|record| record.method == method && record.allowed)
            .count()
    }

    /// The terminal hears of a run somebody else starts, and of what it does, with no key pressed
    /// and no list asked for again. When the daemon goes, it says so.
    #[tokio::test]
    async fn a_run_of_somebody_else_arrives_and_moves_by_itself() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _proj) = setup_daemon_with_global_pack(tmp.path(), false).await;
        let mut person = Person::opens(daemon.socket_path(), InitialView::Runs);
        person.presses(KeyCode::Char('s'));
        person.reads(&["New run in", "demo/gated"]).await;
        person.presses(KeyCode::Esc);

        let run = starts(&daemon, "demo/gated", "Watch it from here").await;
        person.reads(&["Watch it from here"]).await;
        person.presses(KeyCode::Enter);
        person
            .reads(&["Watch it from here", "Needs you", "[Proceed]"])
            .await;

        let decision = run.decisions.first().expect("the gate is open").id.clone();
        let answer = json!({"run_id": run.id, "decision_id": decision, "option": "go"});
        let cli = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        cli.invoke(Method::DecisionResolve, answer).await.unwrap();
        person
            .reads(&["Proceed · you signed", "Finished without changes"])
            .await;

        drop(engine);
        daemon.stop().await;
        person.reads(&["Offline"]).await;
    }

    /// While the side chat waits for its answer, the person reads the rest of the run and hears what
    /// it does, over the one connection and the one subscription their terminal had.
    ///
    /// Reached by: `crates/server/src/requests.rs`, `crates/server/src/socket.rs`, `crates/server/src/dispatch.rs`, `crates/tui/src/runtime.rs`, `crates/tui/src/state/run.rs`
    #[tokio::test]
    async fn a_side_chat_that_waits_leaves_the_run_live() {
        let tmp = TempDir::new().unwrap();
        // A question is answered only where Yunta has its own sandbox.
        let (daemon, engine, _proj) = setup_daemon_with_global_pack(tmp.path(), true).await;
        engine.set_provider_factory(Arc::new(|_| Box::new(NeverEnds)));
        let run = starts(&daemon, "demo/gated", "Ask while it moves").await;
        let mut person = Person::opens(daemon.socket_path(), InitialView::Run(run.id.clone()));
        person.reads(&["Ask while it moves", "Needs you"]).await;

        person.presses(KeyCode::Char('a'));
        person.reads(&["Side chat"]).await;
        person.types("What does it wait for?");
        person.presses(KeyCode::Enter);
        person.reads(&["It waits for you to answer.", "Stop"]).await;

        // The answer never ends, so the daemon still owes the terminal more of it.
        let told = answered(&daemon, "side_chat.get");
        person.presses(KeyCode::Esc);
        person.presses(KeyCode::Char('r'));
        person.reads(&["Record", "run_created"]).await;
        assert_eq!(
            answered(&daemon, "side_chat.get"),
            told,
            "the record came once the chat had stopped waiting"
        );
        until("the terminal having one connection", || {
            daemon.service().active_clients() == 1
        })
        .await;
        person.presses(KeyCode::Esc);
        person.presses(KeyCode::Char('a'));
        person.reads(&["It waits for you to answer.", "Stop"]).await;

        let decision = run.decisions.first().expect("the gate is open").id.clone();
        let answer = json!({"run_id": run.id, "decision_id": decision, "option": "go"});
        let cli = SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        cli.invoke(Method::DecisionResolve, answer).await.unwrap();
        let grid = person.reads(&["Finished without changes"]).await;
        assert!(grid.contains("It waits for you to answer."), "{grid}");
        assert_eq!(answered(&daemon, "subscribe"), TOPICS);
        assert_eq!(answered(&daemon, "unsubscribe"), 0);
        // What is asked beside a run is no part of it.
        let events = engine.events_for_run(&run.id).unwrap();
        let log = serde_json::to_string(&events).unwrap();
        assert!(!log.contains("What does it wait for?"), "{log}");
        daemon.stop().await;
    }

    /// A person answers their run while a CLI is asked for its models and says nothing.
    ///
    /// Reached by: `crates/server/src/requests.rs`, `crates/server/src/socket.rs`, `crates/tui/src/runtime.rs`
    #[tokio::test]
    async fn a_cli_that_does_not_say_its_models_leaves_the_terminal_live() {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, _proj) = setup_daemon_with_global_pack(tmp.path(), false).await;
        // It says who it is, and then nothing for longer than the daemon waits for it.
        let started = tmp.path().join("started");
        let silent = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            started.display()
        );
        let claude = tmp.path().join("home/.local/bin/claude");
        std::fs::write(&claude, silent).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let silent_cli = || {
            let wrote = std::fs::read_to_string(&started).ok()?;
            let pid = Pid::from_raw(wrote.trim().parse().ok()?);
            kill(pid, None).is_ok().then_some(pid)
        };

        starts(&daemon, "demo/gated", "Go on without the list").await;
        let mut person = Person::opens(daemon.socket_path(), InitialView::Runs);
        person.reads(&["Go on without the list"]).await;
        // New run shows models, so opening it asks each CLI for the ones it has now.
        person.presses(KeyCode::Char('s'));
        person
            .reads_until("New run while the CLI is asked", |grid| {
                grid.contains("New run in") && silent_cli().is_some()
            })
            .await;
        person.presses(KeyCode::Esc);
        person.presses(KeyCode::Enter);
        person.reads(&["Needs you", "[Proceed]"]).await;
        person.presses(KeyCode::Char('1'));
        person.signs("Proceed").await;
        person.reads(&["Finished without changes"]).await;
        let still_asked = silent_cli();
        let cli = still_asked.expect("the run waited for the daemon to give the CLI up");
        kill(cli, Signal::SIGKILL).unwrap();
        daemon.stop().await;
    }

    /// Whoever refreshes a pull request that lets its run go on is answered while the run's agent
    /// works, sees what the run does next, and can stop it.
    ///
    /// Reached by: `crates/server/src/requests.rs`, `crates/server/src/socket.rs`, `crates/server/src/dispatch.rs`, `crates/engine/src/engine.rs`, `crates/tui/src/runtime.rs`
    #[tokio::test]
    async fn a_run_that_goes_on_after_its_pull_request_can_be_stopped() {
        let tmp = TempDir::new().unwrap();
        let forge = Arc::new(InMemoryForge::new());
        let (daemon, engine, _proj) =
            setup_daemon_with_forge(tmp.path(), false, Arc::clone(&forge)).await;
        engine.set_provider_factory(Arc::new(|_| Box::new(NeverEnds)));
        let run = starts(&daemon, "demo/ships", "Ship it and say so").await;
        let opened = run.pull_request.expect("the run opened a pull request");
        let mut person = Person::opens(daemon.socket_path(), InitialView::Run(run.id.clone()));
        person
            .reads(&["Answers itself once the pull request"])
            .await;

        forge
            .set_state(opened.number, PullRequestState::Approved)
            .unwrap();
        person.takes_key('y', "Refresh pull request").await;
        person.reads(&["It waits for you to answer."]).await;
        until("the refresh being answered", || {
            answered(&daemon, "run.sync") == 1
        })
        .await;
        person.takes_key('x', "Stop run").await;
        person.signs("Stop run").await;
        person.reads(&["This run is stopped."]).await;
        assert_eq!(engine.get_run(&run.id).unwrap().status, RunStatus::Stopped);
        daemon.stop().await;
    }

    /// Each act of the header asks once more, does nothing when the person goes back, and then
    /// does it on the daemon and shows what came of it.
    #[tokio::test]
    async fn the_acts_of_a_run_reach_the_daemon() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _proj) = setup_daemon_with_global_pack(tmp.path(), false).await;
        let limit = WrittenLimit {
            tokens: Some("2M".into()),
            ..WrittenLimit::default()
        };
        let run = starts_within(&daemon, "demo/gated", "Act on it", limit).await;
        let mut person = Person::opens(daemon.socket_path(), InitialView::Run(run.id.clone()));
        person.reads(&["Act on it", "Needs you"]).await;
        let status = || engine.get_run(&run.id).unwrap().status;

        person.takes_key('g', "Raise a limit").await;
        person
            .reads(&["This run has used 0 of 2M tokens.", "New limit 2.5M"])
            .await;
        person.presses(KeyCode::Up);
        person.reads(&["New limit 3M"]).await;
        person.presses(KeyCode::Enter);
        person.signs("Grant the run 1M more tokens").await;
        person.reads(&["You granted the run 1M more tokens"]).await;
        let raised = |event: &yunta_domain::event::Event| {
            matches!(
                event.body,
                EventBody::GrantRecorded {
                    cap: CapKind::Tokens,
                    ..
                }
            )
        };
        assert!(engine.events_for_run(&run.id).unwrap().iter().any(raised));

        for (key, confirm, then, says) in [
            ('x', "Stop run", RunStatus::Stopped, "This run is stopped."),
            (
                'u',
                "Resume",
                RunStatus::Waiting,
                "Add a note to your answer",
            ),
            (
                'c',
                "Close run",
                RunStatus::Closed,
                "You can read this run.",
            ),
        ] {
            let before = status();
            person.takes_key(key, confirm).await;
            person.reads(&[&format!("Enter {confirm}")]).await;
            person.presses(KeyCode::Esc);
            assert_eq!(status(), before, "`{key}` and Esc");
            person.presses(KeyCode::Char(key));
            person.signs(confirm).await;
            // What stands at the bottom follows the run, and has the keys of what comes next.
            person.reads(&[says]).await;
            assert_eq!(status(), then, "`{key}`");
        }
        daemon.stop().await;
    }

    #[tokio::test]
    async fn settings_loads_real_config_and_enforces_cas_against_local_daemon() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj) = setup_daemon_with_global_pack(tmp.path(), false).await;

        let tx = Arc::new(SocketRpcTransport::new(
            daemon.socket_path().to_path_buf(),
            Surface::Tui,
            false,
        ));
        let performer = DaemonPerformer::new(tx, tokio::runtime::Handle::current());
        let (news_tx, mut news_rx) = mpsc::unbounded_channel();
        let mut app = TuiApp::new();
        app.bootstrapped = true;
        app.screen = ScreenId::Settings;
        app.settings_scope = SettingsScope::Project;

        // Pressing `w` before load fetches real `.yunta/config.yaml` first.
        let step1 = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert_eq!(
            step1.effects,
            vec![Effect::GetConfig {
                scope: Some("project".into()),
                req_id: app.project_config.latest_req_id,
            }]
        );
        performer.dispatch_all(step1.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.project_config.loaded
        })
        .await;
        assert!(app.project_config.source.contains("base: main"));
        let rev1 = app.project_config.revision.clone().unwrap();

        // Append a valid comment via interactive edit (`i`) and save (`w`) with exact CAS revision.
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        for ch in "# updated via tui".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let save_step = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        performer.dispatch_all(save_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.project_config.revision.as_deref() != Some(rev1.as_str())
        })
        .await;

        let disk_after = std::fs::read_to_string(proj.join(".yunta/config.yaml")).unwrap();
        assert!(disk_after.contains("# updated via tui"));
        let rev2 = app.project_config.revision.clone().unwrap();

        // Make a dirty local draft in Settings, then receive an external edit + reconnect reload.
        // A dirty draft MUST keep its base revision so CAS detects the conflict instead of overwriting disk.
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        for ch in "# unsaved dirty draft".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(app.project_config.dirty);

        // External concurrent edit invalidates cached revision -> CAS save fails cleanly with Conflict.
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nproject:\n  base: develop\n",
        )
        .unwrap();
        // Simulate lag recovery completing while Settings holds a dirty draft.
        let _ = app.apply_news(News::ConnectionChanged {
            connected: true,
            resyncing: true,
            detail: None,
        });
        let reconnect_effects = app.apply_news(News::ConnectionChanged {
            connected: true,
            resyncing: false,
            detail: None,
        });
        performer.dispatch_all(reconnect_effects, &news_tx);
        // Drain the reconnect ConfigLoaded response and confirm dirty source + base revision stayed intact.
        let mut saw_config_loaded = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(DAEMON_SECS);
        while !saw_config_loaded && std::time::Instant::now() < deadline {
            if let Ok(Some(news)) =
                tokio::time::timeout(std::time::Duration::from_millis(200), news_rx.recv()).await
            {
                if matches!(news, News::ConfigLoaded { .. }) {
                    saw_config_loaded = true;
                }
                let more = app.apply_news(news);
                performer.dispatch_all(more, &news_tx);
            }
        }
        assert!(saw_config_loaded, "expected reconnect ConfigLoaded reply");
        assert!(app.project_config.dirty);
        assert_eq!(app.project_config.revision.as_deref(), Some(rev2.as_str()));
        assert!(app.project_config.source.contains("# unsaved dirty draft"));

        let conflict_step = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        performer.dispatch_all(conflict_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.editor_recovery
                .as_ref()
                .and_then(|r| r.conflict_notice.as_deref())
                .is_some()
        })
        .await;
        assert_eq!(app.last_error, None);
        assert!(
            std::fs::read_to_string(proj.join(".yunta/config.yaml"))
                .unwrap()
                .contains("base: develop"),
            "stale CAS save must not overwrite concurrent disk changes"
        );
        // Inline Settings 409 Conflict must open the EditorDiagnostics conflict recovery screen,
        // and confirming discard clears dirty state and reloads the current server revision.
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        assert!(app
            .editor_recovery
            .as_ref()
            .and_then(|r| r.conflict_notice.as_deref())
            .is_some());
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        let discard_step = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert_eq!(app.screen, ScreenId::Settings);
        assert!(!app.project_config.dirty);
        performer.dispatch_all(discard_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.project_config.source.contains("base: develop")
                && a.project_config.revision.as_deref() != Some(rev2.as_str())
        })
        .await;

        // Switching to Organization scope (`Tab`) loads read-only policy via `policy.status` cleanly
        // with zero Invalid("config_scope") error and clears the prior error banner!
        let tab_org = app.handle_key(KeyEvent::plain(KeyCode::Tab), false);
        assert_eq!(app.settings_scope, SettingsScope::Organization);
        assert_eq!(tab_org.effects, vec![Effect::GetPolicyStatus]);
        performer.dispatch_all(tab_org.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.org_config.loaded
        })
        .await;
        assert!(
            app.last_error.is_none(),
            "Organization scope must load policy.status cleanly without error: {:?}",
            app.last_error
        );

        daemon.stop().await;
    }

    #[tokio::test]
    async fn mcp_server_returns_real_schemas_and_reuses_persistent_socket() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, _proj) = setup_daemon_with_global_pack(tmp.path(), false).await;

        let transport =
            SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Mcp, false);
        let (client_io, server_io) = tokio::io::duplex(128 * 1024);
        let (server_rd, server_wr) = tokio::io::split(server_io);
        let (client_rd, mut client_wr) = tokio::io::split(client_io);
        let mut reader = tokio::io::BufReader::new(client_rd);
        let srv_task = tokio::spawn(async move {
            McpServer::new(transport)
                .serve_transport(server_rd, server_wr)
                .await
        });

        // 0. Complete MCP initialize + notifications/initialized handshake.
        let init = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "tui-sub-test", "version": "0.1.0" }
            }
        });
        client_wr
            .write_all(format!("{init}\n").as_bytes())
            .await
            .unwrap();
        client_wr.flush().await.unwrap();
        let mut init_raw = String::new();
        assert!(reader.read_line(&mut init_raw).await.unwrap() > 0);
        client_wr
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .unwrap();
        client_wr.flush().await.unwrap();

        // 1. tools/list returns real schemars schemas (properties/required, not blank stubs).
        client_wr
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        client_wr.flush().await.unwrap();
        let mut list_raw = String::new();
        assert!(reader.read_line(&mut list_raw).await.unwrap() > 0);
        let list_json: Value = serde_json::from_str(list_raw.trim()).unwrap();
        let tools = list_json["result"]["tools"].as_array().unwrap();
        let run_start = tools.iter().find(|t| t["name"] == "run_start").unwrap();
        assert!(run_start["inputSchema"]["properties"]
            .get("workflow")
            .is_some());
        assert_ne!(
            run_start["inputSchema"].get("additionalProperties"),
            Some(&Value::Bool(true))
        );

        // 2. Three consecutive tools/call invocations reuse ONE initialized socket connection.
        for (id, tool) in [
            (2, "daemon_status"),
            (3, "workflow_list"),
            (4, "config_get"),
        ] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": tool, "arguments": {} }
            });
            client_wr
                .write_all(format!("{req}\n").as_bytes())
                .await
                .unwrap();
            client_wr.flush().await.unwrap();
            let mut resp_raw = String::new();
            assert!(reader.read_line(&mut resp_raw).await.unwrap() > 0);
            let resp: Value = serde_json::from_str(resp_raw.trim()).unwrap();
            assert_eq!(resp["result"]["isError"], Value::Bool(false));
        }

        client_wr.shutdown().await.unwrap();
        drop(client_wr);
        drop(reader);
        srv_task.await.unwrap().unwrap();

        let audit = daemon
            .ready_dispatcher()
            .expect("ready dispatcher")
            .audit()
            .export(&yunta_protocol::methods::AuditExportParams::default())
            .unwrap();
        let init_count = audit
            .records
            .iter()
            .filter(|r| r.method == "initialize")
            .count();
        assert_eq!(
            init_count, 1,
            "persistent MCP transport must initialize the daemon socket exactly once across 3 tool calls"
        );

        daemon.stop().await;
    }
}
