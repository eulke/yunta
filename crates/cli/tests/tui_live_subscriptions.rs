//! Real end-to-end tests over `LocalDaemon` Unix domain sockets verifying:
//! 1. Automatic initial bootstrap load (including globally installed packs) and
//!    live push subscriptions (`runs`, `run:<id>`, `run:<id>/voice`) delivering
//!    updates into `TuiApp` without polling.
//! 2. Scoped `config.get` + CAS `config.save` round-trip and stale-revision
//!    conflict detection over a real daemon.
//! 3. `McpServer` over persistent `SocketRpcTransport` returning real typed
//!    `schemars` `inputSchema`s and reusing a single initialized daemon socket
//!    across multiple consecutive tool calls.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[cfg(unix)]
mod unix_live_subscriptions {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{json, Value};
    use surco_tty::{KeyCode, KeyEvent};
    use tempfile::TempDir;
    use tokio::sync::mpsc;
    use yunta::SocketRpcTransport;
    use yunta_domain::event::Surface;
    use yunta_domain::id::{SessionId, Timestamp};
    use yunta_engine::engine::{Clock, Engine};
    use yunta_forge::port::InMemoryForge;
    use yunta_mcp::McpServer;
    use yunta_protocol::methods::{Method, RunRequest};
    use yunta_protocol::views::VoiceMessage;
    use yunta_server::dispatch::Dispatcher;
    use yunta_server::socket::LocalDaemon;
    use yunta_tui::{DaemonPerformer, Effect, News, ScreenId, SettingsScope, TuiApp, TuiTransport};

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

    async fn setup_daemon_with_global_pack(
        root: &std::path::Path,
    ) -> (LocalDaemon, Arc<Engine>, std::path::PathBuf) {
        let proj = root.join("proj");
        let person = root.join("person");
        let data = root.join("data");
        let sock = root.join("daemon.sock");
        std::fs::create_dir_all(proj.join(".yunta")).unwrap();
        std::fs::write(
            proj.join(".yunta/config.yaml"),
            "version: 1\nproject:\n  base: main\n",
        )
        .unwrap();
        std::fs::write(proj.join("README.md"), "live subscription test\n").unwrap();

        // Install a real global workflow pack into person layer (`person/packs/demo`).
        let pack_dir = person.join("packs/demo");
        std::fs::create_dir_all(pack_dir.join("workflows")).unwrap();
        std::fs::write(
            pack_dir.join("pack.yaml"),
            "name: demo\npublisher: demo\nversion: 0.1.0\ndescription: Global demo pack\nlicense: Apache-2.0\ncontents:\n  workflows:\n    - workflows/quick.yaml\n    - workflows/gated.yaml\n",
        )
        .unwrap();
        std::fs::write(pack_dir.join("workflows/quick.yaml"), QUICK_WF).unwrap();
        std::fs::write(pack_dir.join("workflows/gated.yaml"), GATED_WF).unwrap();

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
                data,
                forge,
                fixed_clock(),
                true,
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
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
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

    #[tokio::test]
    async fn tui_boots_with_global_pack_and_receives_live_run_and_voice_pushes() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _proj) = setup_daemon_with_global_pack(tmp.path()).await;

        let tui_tx = Arc::new(SocketRpcTransport::new(
            daemon.socket_path().to_path_buf(),
            Surface::Tui,
            false,
        ));
        let performer =
            DaemonPerformer::new(Arc::clone(&tui_tx), tokio::runtime::Handle::current());
        let (news_tx, mut news_rx) = mpsc::unbounded_channel();
        let mut app = TuiApp::new();

        // 1. Booting automatically emits initial load effects (no `r` press!).
        let boot = app.bootstrap();
        assert!(!boot.is_empty());
        performer.dispatch_all(boot, &news_tx);

        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.workflows.iter().any(|w| w.name == "demo/quick") && a.daemon_status.is_some()
        })
        .await;
        assert!(app.runs.is_empty());

        // 2. Another client starts a run on the same daemon -> TUI receives live push WITHOUT polling!
        let cli_tx =
            SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let start_val = cli_tx
            .invoke(
                Method::RunStart,
                serde_json::to_value(RunRequest {
                    workflow: "demo/quick".into(),
                    request: Some("Live push verification".into()),
                    ..Default::default()
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let started_id: yunta_domain::id::RunId =
            serde_json::from_value(start_val["id"].clone()).unwrap();

        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.runs.iter().any(|r| r.id == started_id)
        })
        .await;

        // 3. `demo/quick` finishes immediately; toggle `a` (All runs) so finished runs are visible,
        // then press `Enter` -> DaemonPerformer automatically subscribes to `run:<id>` and `run:<id>/voice`.
        let show_all = app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
        performer.dispatch_all(show_all.effects, &news_tx);
        let open_step = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        performer.dispatch_all(open_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.active_run.as_ref().is_some_and(|r| r.id == started_id)
        })
        .await;

        // Wait until the daemon has handled DaemonPerformer's automatic `subscribe` calls
        // (`runs`, `decisions`, `merge_queue`, `initiatives`, `run:<id>`, `run:<id>/voice`).
        let sub_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let sub_count = daemon
                .ready_dispatcher()
                .expect("ready dispatcher")
                .audit()
                .export(&yunta_protocol::methods::AuditExportParams::default())
                .unwrap()
                .records
                .iter()
                .filter(|r| r.method == "subscribe" && r.allowed)
                .count();
            if sub_count >= 6 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < sub_deadline,
                "timed out waiting for DaemonPerformer automatic subscriptions (got {sub_count})"
            );
            tokio::task::yield_now().await;
        }

        // Emit a live voice message via Dispatcher::publish_voice AFTER subscription is active
        // (zero manual `subscribe` calls -> proves pure live push delivery over Unix socket!).
        let voice_msg = VoiceMessage {
            run_id: started_id.clone(),
            session_id: SessionId::example(),
            seq: 1,
            at: yunta_domain::id::Timestamp::example(),
            tool_call: None,
            turn: Some(1),
            kind: "voice".into(),
            text: "Checking repository status live".into(),
        };
        daemon
            .ready_dispatcher()
            .expect("ready dispatcher")
            .publish_voice(voice_msg);

        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.voice
                .iter()
                .any(|v| v.text == "Checking repository status live")
        })
        .await;

        for (seq, kind) in [
            (2, "tool_started"),
            (3, "tool_finished"),
            (2, "tool_started"),
        ] {
            daemon
                .ready_dispatcher()
                .unwrap()
                .publish_voice(VoiceMessage {
                    run_id: started_id.clone(),
                    session_id: SessionId::example(),
                    seq,
                    at: yunta_domain::id::Timestamp::example(),
                    turn: Some(1),
                    kind: kind.into(),
                    text: "Bash".into(),
                    tool_call: Some(Box::new(yunta_protocol::views::ToolCallView {
                        id: 2,
                        name: "Bash".into(),
                        command: Some("test api".into()),
                        result: (seq == 3).then(|| "passed".into()),
                        ..Default::default()
                    })),
                });
        }
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.voice
                .iter()
                .any(|v| v.tool_call.as_ref().and_then(|t| t.result.as_deref()) == Some("passed"))
        })
        .await;
        assert_eq!(
            app.voice.iter().filter(|m| m.tool_call.is_some()).count(),
            1
        );

        drop(engine);
        daemon.stop().await;

        // 4. Stopping the local daemon propagates `TransportEvent::Disconnected` -> TUI flips offline!
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            !a.connection.connected
        })
        .await;
    }

    #[tokio::test]
    async fn run_map_lifecycle_actions_execute_against_local_daemon() {
        let tmp = TempDir::new().unwrap();
        let (daemon, engine, _proj) = setup_daemon_with_global_pack(tmp.path()).await;

        let tui_tx = Arc::new(SocketRpcTransport::new(
            daemon.socket_path().to_path_buf(),
            Surface::Tui,
            false,
        ));
        let performer =
            DaemonPerformer::new(Arc::clone(&tui_tx), tokio::runtime::Handle::current());
        let (news_tx, mut news_rx) = mpsc::unbounded_channel();
        let mut app = TuiApp::new();

        let boot = app.bootstrap();
        performer.dispatch_all(boot, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.workflows.iter().any(|w| w.name == "demo/quick")
        })
        .await;

        // Start a gated run via CLI so it enters `Waiting` and exercises Grant, Sync, Stop, Resume, Close.
        let cli_tx =
            SocketRpcTransport::new(daemon.socket_path().to_path_buf(), Surface::Cli, false);
        let start_val = cli_tx
            .invoke(
                Method::RunStart,
                serde_json::to_value(RunRequest {
                    workflow: "demo/gated".into(),
                    request: Some("Lifecycle action verification".into()),
                    ..Default::default()
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let run_id: yunta_domain::id::RunId =
            serde_json::from_value(start_val["id"].clone()).unwrap();

        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.runs.iter().any(|r| r.id == run_id)
        })
        .await;

        assert_eq!(app.screen, ScreenId::Inbox);
        let open_step = app.handle_key(KeyEvent::plain(KeyCode::Char('m')), false);
        performer.dispatch_all(open_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.screen == ScreenId::RunMap && a.active_run.as_ref().is_some_and(|r| r.id == run_id)
        })
        .await;
        let initial_cap = app.active_run.as_ref().unwrap().usage.cap;
        let rev_before_grant = app.active_run.as_ref().unwrap().revision;

        // 1. Press `g` (GrantRun) -> real daemon persists GrantRecorded(CapKind::Tokens) and raises cap!
        let grant_step = app.handle_key(KeyEvent::plain(KeyCode::Char('g')), false);
        performer.dispatch_all(grant_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.last_error.is_some()
                || a.active_run
                    .as_ref()
                    .is_some_and(|r| r.revision > rev_before_grant && r.usage.cap > initial_cap)
        })
        .await;
        assert!(
            app.last_error.is_none(),
            "RunMap `g` grant failed against LocalDaemon: {:?}",
            app.last_error
        );
        let events = engine.events_for_run(&run_id).unwrap();
        assert!(
            events.iter().any(|e| matches!(
                e.body,
                yunta_domain::event::EventBody::GrantRecorded {
                    cap: yunta_domain::event::CapKind::Tokens,
                    ..
                }
            )),
            "GrantRun must persist CapKind::Tokens in EventLog"
        );

        // 2. Press `y` (SyncRun) -> succeeds cleanly with zero error.
        let sync_step = app.handle_key(KeyEvent::plain(KeyCode::Char('y')), false);
        performer.dispatch_all(sync_step.effects, &news_tx);
        let sync_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let sync_done = daemon
                .ready_dispatcher()
                .expect("ready dispatcher")
                .audit()
                .export(&yunta_protocol::methods::AuditExportParams::default())
                .unwrap()
                .records
                .iter()
                .any(|r| r.method == "run.sync" && r.allowed);
            if sync_done {
                break;
            }
            assert!(tokio::time::Instant::now() < sync_deadline);
            tokio::task::yield_now().await;
        }
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.active_run.as_ref().is_some_and(|r| r.id == run_id)
        })
        .await;
        assert!(app.last_error.is_none());

        let confirm_after_cancel = |app: &mut TuiApp, key: char| {
            let key = KeyEvent::plain(KeyCode::Char(key));
            assert!(app.handle_key(key, false).effects.is_empty());
            assert!(app.lifecycle_confirm.is_some());
            assert!(app
                .handle_key(KeyEvent::plain(KeyCode::Esc), false)
                .effects
                .is_empty());
            assert!(app.lifecycle_confirm.is_none());
            assert!(app.handle_key(key, false).effects.is_empty());
            let action = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert_eq!(action.effects.len(), 1);
            action
        };
        let stop_step = confirm_after_cancel(&mut app, 'x');
        performer.dispatch_all(stop_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.last_error.is_some()
                || a.active_run
                    .as_ref()
                    .is_some_and(|r| r.status == yunta_domain::event::RunStatus::Stopped)
        })
        .await;
        assert!(
            app.last_error.is_none(),
            "RunMap `x` stop failed against LocalDaemon: {:?}",
            app.last_error
        );

        let resume_step = confirm_after_cancel(&mut app, 'u');
        performer.dispatch_all(resume_step.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.last_error.is_some()
                || a.active_run
                    .as_ref()
                    .is_some_and(|r| r.status != yunta_domain::event::RunStatus::Stopped)
        })
        .await;
        assert!(
            app.last_error.is_none(),
            "RunMap `u` resume failed against LocalDaemon: {:?}",
            app.last_error
        );

        // 5. Press `c` (arms 2-step lifecycle confirm) then `Enter` -> transitions persisted RunStatus to Closed!
        let arm_close = app.handle_key(KeyEvent::plain(KeyCode::Char('c')), false);
        assert!(app.lifecycle_confirm.is_some());
        assert!(arm_close.effects.is_empty());
        let confirm_close = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        performer.dispatch_all(confirm_close.effects, &news_tx);
        drain_news_until(&mut app, &performer, &news_tx, &mut news_rx, |a| {
            a.last_error.is_some()
                || a.active_run
                    .as_ref()
                    .is_some_and(|r| r.status == yunta_domain::event::RunStatus::Closed)
        })
        .await;
        assert!(
            app.last_error.is_none(),
            "RunMap `c` close failed against LocalDaemon: {:?}",
            app.last_error
        );
        assert_eq!(
            engine.get_run(&run_id).unwrap().status,
            yunta_domain::event::RunStatus::Closed
        );

        daemon.stop().await;
    }

    #[tokio::test]
    async fn settings_loads_real_config_and_enforces_cas_against_local_daemon() {
        let tmp = TempDir::new().unwrap();
        let (daemon, _engine, proj) = setup_daemon_with_global_pack(tmp.path()).await;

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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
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
            a.last_error.is_some()
        })
        .await;
        assert_eq!(
            app.last_error.as_ref().unwrap().code,
            yunta_protocol::error::ErrorCode::Conflict
        );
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
        let (daemon, _engine, _proj) = setup_daemon_with_global_pack(tmp.path()).await;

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
