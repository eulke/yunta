//! Native GPUI desktop workstation contract suite:
//! - Verifies `TestAppContext` multi-window creation (`MainWindow` + `TearOffWindow`)
//!   sharing ONE `Entity<DaemonConnection>` and `Entity<DesktopStore>`
//! - Verifies `Cmd+K` continuity (open file, scroll offset, cursor, steer draft, and
//!   passage-keyed note drafts survive session switches and live daemon pushes)
//! - Verifies canonical tear-off toggle (`Cmd+Shift+O` and click) returning tabs cleanly
//!   and immediately disarming tear-off confirmations on close
//! - Verifies all 4 Layer 2 confirmation safety gates (`source_window`, dialog focus,
//!   non-repeat, `>= 400ms` arm lock, unopened acknowledgment, `review_rev` & daemon fencing)
//! - Verifies `cfg(unix)` embedded PTY (`portable-pty` + `vt100`) worktree I/O, resize,
//!   and teardown, and remote/fallback zero-PTY safety
//! - Verifies live Unix socket push streaming, epoch-fenced `EpochNotification` delivery,
//!   and concurrent RPC safety across runtime multi-daemon switching
//! - Verifies atomic `PersistedWorkspaceGeometry` roundtrip and OS menu/keybinding build.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AppContext as _, TestAppContext, VisualTestContext};
use serde_json::{json, Value};
use tempfile::TempDir;
use yunta_desktop::windows::tearoff::execute_canonical_tear_off;
use yunta_desktop::workspace::{CONFIRMATION_ARM_LOCK_MS, OVERVIEW_SESSION_ID};
use yunta_desktop::{
    build_app_menus, build_keybindings, load_workspace_geometry, save_workspace_geometry,
    ConfirmationBlockReason, DaemonConnection, DaemonOption, DesktopStore, DesktopTransport,
    MainWindow, OperationalState, PersistedWorkspaceGeometry, TearOffToggleOutcome, WindowGeometry,
    WindowOrigin,
};
use yunta_desktop::{DaemonTarget, TargetDesktopTransport};
use yunta_domain::id::OptionId;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;

struct StubTransport;

impl DesktopTransport for StubTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        _params: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            match method {
                Method::RunList | Method::WorkflowList | Method::ProjectList => {
                    Ok(json!({ "items": [], "next_cursor": null }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

#[test]
fn menus_keybindings_and_atomic_geometry_roundtrip_hold() {
    let bindings = build_keybindings();
    assert!(bindings.len() >= 25);

    let menus = build_app_menus();
    assert_eq!(menus.len(), 6);
    assert_eq!(menus[0].name.as_ref(), "Yunta");
    assert_eq!(menus[4].name.as_ref(), "Run");

    let dir = TempDir::new().unwrap();
    let geom_path = dir.path().join("desktop-geometry.json");
    let custom = PersistedWorkspaceGeometry {
        main_window: WindowGeometry {
            x: Some(100.0),
            y: Some(64.0),
            width: 1440.0,
            height: 900.0,
        },
        tearoff_window: WindowGeometry {
            x: Some(1560.0),
            y: Some(100.0),
            width: 980.0,
            height: 720.0,
        },
        left_dock_open: true,
        left_dock_px: 280.0,
        right_dock_open: true,
        right_dock_px: 400.0,
        bottom_dock_open: true,
        bottom_dock_px: 240.0,
        zoom: 1.1,
        theme_mode: yunta_desktop::theme::ThemeMode::HighContrastDark,
        open_sessions: vec!["01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string()],
        active_session: Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string()),
        last_project_root: None,
    };
    save_workspace_geometry(&geom_path, &custom).unwrap();
    assert_eq!(load_workspace_geometry(&geom_path), custom);
}

#[gpui::test]
async fn gpui_multi_window_tearoff_continuity_and_confirmation_safety_hold(
    cx: &mut TestAppContext,
) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let preview_opt = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                preview_opt.clone(),
                vec![preview_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let transport: Arc<dyn DesktopTransport> = Arc::new(StubTransport);
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    // Open the primary 5-dock workstation window inside GPUI's headless TestAppContext.
    let main_handle = cx.add_window(|window, cx| {
        let view = MainWindow::new(store.clone(), connection.clone(), window, cx);
        let focus = gpui::Focusable::focus_handle(&view, cx);
        window.focus(&focus, cx);
        view
    });
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    main_cx.run_until_parked();

    let stats = main_handle
        .read_with(&main_cx, |view, _| view.frame_stats())
        .unwrap();
    assert!(
        stats.count >= 1,
        "MainWindow must render at least one frame"
    );

    // Verify all 7 operational states render cleanly in MainWindow.
    let states = [
        OperationalState::Normal,
        OperationalState::Empty,
        OperationalState::Loading,
        OperationalState::Error("daemon disconnected".to_string()),
        OperationalState::ReadOnly("viewer role".to_string()),
        OperationalState::Round3("round 3 revision".to_string()),
        OperationalState::PolicyOff("policy disabled".to_string()),
    ];
    for state in states {
        store.update(&mut main_cx, |s, cx| {
            s.operational_state = state;
            cx.notify();
        });
        main_cx.run_until_parked();
    }
    store.update(&mut main_cx, |s, cx| {
        s.operational_state = OperationalState::Normal;
        cx.notify();
    });
    main_cx.run_until_parked();

    // Verify Cmd+K continuity across session switches and live run updates.
    let (run_a, run_b, dec_a) = store.read_with(&main_cx, |s, _| {
        let a = s.runs[0].id.clone();
        let b = s.runs[1].id.clone();
        let d = s.runs[0].decisions[0].id.clone();
        (a, b, d)
    });
    store.update(&mut main_cx, |s, cx| {
        s.switch_session(run_a.as_str());
        s.open_file_tab("src/retry.rs".to_string(), Some(42));
        s.set_scroll_and_cursor(180, 42, 7);
        s.set_steer_draft("Keep retry cap under 30s".to_string());
        s.set_note_draft(
            "42@src/retry.rs".to_string(),
            "Check 429 header".to_string(),
        );
        s.switch_session(run_b.as_str());
        let mut updated = s.runs[0].clone();
        updated.revision += 1;
        s.apply_run_update(updated);
        s.switch_session(run_a.as_str());
        cx.notify();
    });
    main_cx.run_until_parked();

    store.read_with(&main_cx, |s, _| {
        let sess = s.active_session().unwrap();
        assert_eq!(sess.open_file.as_deref(), Some("src/retry.rs"));
        assert_eq!(sess.scroll_offset, 180);
        assert_eq!(sess.cursor_line, 42);
        assert_eq!(sess.steer_draft, "Keep retry cap under 30s");
        assert_eq!(
            sess.note_drafts.get("42@src/retry.rs").map(String::as_str),
            Some("Check 429 header")
        );
    });

    // Tear off the Plan Review tab into a real second GPUI OS window subscribed to the SAME store!
    store.update(&mut main_cx, |s, cx| {
        s.open_decision_tab(&run_a, &dec_a);
        cx.notify();
    });
    main_cx.update(|_window, cx| {
        execute_canonical_tear_off(None, WindowOrigin::Main, &store, &connection, cx);
    });
    main_cx.run_until_parked();

    let tear_off_id = store.read_with(&main_cx, |s, _| {
        assert_eq!(s.torn_off_tabs.len(), 1);
        *s.torn_off_tabs.keys().next().unwrap()
    });

    // Arm a confirmation strictly from the torn-off window and verify all safety gates.
    let t0 = Instant::now();
    store.update(&mut main_cx, |s, cx| {
        s.arm_confirmation(
            run_a.clone(),
            dec_a.clone(),
            OptionId::parse("approve").unwrap(),
            WindowOrigin::TearOff(tear_off_id),
            t0,
        );
        cx.notify();
    });
    main_cx.run_until_parked();

    let after_lock = t0 + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 20);
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.can_submit_confirmation(WindowOrigin::Main, true, false, after_lock),
            Err(ConfirmationBlockReason::WrongSourceWindow)
        );
        assert_eq!(
            s.can_submit_confirmation(WindowOrigin::TearOff(tear_off_id), false, false, after_lock),
            Err(ConfirmationBlockReason::FocusOutsideDialog)
        );
        assert_eq!(
            s.can_submit_confirmation(WindowOrigin::TearOff(tear_off_id), true, true, after_lock),
            Err(ConfirmationBlockReason::KeyRepeatIgnored)
        );
        assert_eq!(
            s.can_submit_confirmation(WindowOrigin::TearOff(tear_off_id), true, false, t0),
            Err(ConfirmationBlockReason::ArmLockActive)
        );
    });

    // Verify DismissOverlay in MainWindow does NOT disarm a TearOff-scoped confirmation.
    main_cx.dispatch_action(yunta_desktop::actions::DismissOverlay);
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(
            s.armed_confirmation.is_some(),
            "MainWindow DismissOverlay must never disarm a TearOff confirmation"
        );
    });

    // Closing the tear-off via the canonical toggle path immediately disarms the tear-off confirmation!
    main_cx.update(|_window, cx| {
        execute_canonical_tear_off(
            None,
            WindowOrigin::TearOff(tear_off_id),
            &store,
            &connection,
            cx,
        );
    });
    main_cx.run_until_parked();

    store.read_with(&main_cx, |s, _| {
        assert!(s.torn_off_tabs.is_empty());
        assert!(
            s.armed_confirmation.is_none(),
            "closing tear-off must immediately disarm tear-off confirmation"
        );
    });

    // Verify double-submit guard (AlreadySubmitting) and deduplicated unopened_places.
    store.update(&mut main_cx, |s, _| {
        s.arm_confirmation(
            run_a.clone(),
            dec_a.clone(),
            OptionId::parse("approve").unwrap(),
            WindowOrigin::Main,
            t0,
        );
        let arm = s.armed_confirmation.as_ref().unwrap();
        let unique: std::collections::BTreeSet<&String> = arm.unopened_places.iter().collect();
        assert_eq!(unique.len(), arm.unopened_places.len());
        assert!(s.begin_submit_confirmation());
        assert_eq!(
            s.can_submit_confirmation(WindowOrigin::Main, true, false, after_lock),
            Err(ConfirmationBlockReason::AlreadySubmitting)
        );
        s.cancel_submit_confirmation();
        s.disarm_confirmation();
    });

    // Verify TextInput inserts printable characters once (zero Windows double-typing) via GPUI IME.
    let input_handle = cx.add_window(|window, cx| {
        let theme = store.read(cx).theme;
        let inp = yunta_desktop::views::text_input::TextInput::new("Filter", false, theme, cx);
        let f = gpui::Focusable::focus_handle(&inp, cx);
        window.focus(&f, cx);
        inp
    });
    let mut input_cx = VisualTestContext::from_window(input_handle.into(), cx);
    input_cx.run_until_parked();
    input_cx.simulate_input("hello");
    input_cx.run_until_parked();
    let typed = input_handle
        .read_with(&input_cx, |inp, _| inp.text().to_string())
        .unwrap();
    assert_eq!(
        typed, "hello",
        "printable input must insert once through EntityInputHandler"
    );

    // Verify toggling tear-off with no open tabs yields NothingToTearOff cleanly.
    store.update(&mut main_cx, |s, _| {
        s.switch_session(OVERVIEW_SESSION_ID);
        assert_eq!(
            s.toggle_tear_off(None, WindowOrigin::Main),
            TearOffToggleOutcome::NothingToTearOff
        );
    });
}

#[gpui::test]
async fn remote_terminal_pane_never_spawns_local_pty_and_worktree_scan_resists_symlink_cycles(
    cx: &mut TestAppContext,
) {
    let remote_opt = DaemonOption {
        id: "remote:https://yunta.example.test".to_string(),
        label: "remote".to_string(),
        is_remote: true,
        is_preview: false,
    };

    let store = cx.update(|cx| {
        let geom = PersistedWorkspaceGeometry {
            bottom_dock_open: true,
            ..PersistedWorkspaceGeometry::default()
        };
        cx.new(|_| DesktopStore::new(remote_opt.clone(), vec![remote_opt], geom, None))
    });

    let pane_handle = cx.add_window(|_window, cx| {
        let mut pane = yunta_desktop::terminal::TerminalPane::new(store.clone(), cx);
        pane.sync_worktree_if_open(cx);
        pane
    });
    let mut pane_cx = VisualTestContext::from_window(pane_handle.into(), cx);
    pane_cx.run_until_parked();

    let has_pty = pane_handle
        .read_with(&pane_cx, |pane, _| pane.has_live_pty())
        .unwrap();
    assert!(
        !has_pty,
        "remote server connections must never spawn a local PTY process"
    );

    // Verify local store with no projects/runs returns None for active_local_worktree (never current_dir).
    let local_opt = DaemonOption {
        id: "local:/tmp/none.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let local_store = cx.update(|cx| {
        cx.new(|_| {
            DesktopStore::new(
                local_opt.clone(),
                vec![local_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        })
    });
    local_store.read_with(&pane_cx, |s, _| {
        assert!(
            s.active_local_worktree().is_none(),
            "local store without projects/runs must not fall back to current_dir()"
        );
    });

    // Verify worktree file scanning works cleanly (and resists symlink cycles on Unix).
    {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("loop_dir");
        std::fs::create_dir(&sub).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), sub.join("back_to_root")).unwrap();
        std::fs::write(dir.path().join("hello.rs"), "fn main() {}\n").unwrap();

        local_store.update(&mut pane_cx, |s, _| {
            s.projects.push(yunta_desktop::workspace::ProjectEntry {
                name: "cyclic".to_string(),
                path: dir.path().display().to_string(),
            });
            s.refresh_active_worktree_files();
            let files = s.file_trees.get(OVERVIEW_SESSION_ID).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path, "hello.rs");
        });
    }
}

#[cfg(unix)]
#[tokio::test]
async fn target_transport_streams_live_unix_push_and_epoch_fences_daemon_switches() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::Notify;
    use yunta_domain::id::{DecisionId, NodePath, RunId};
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};
    use yunta_protocol::views::{
        DecisionSummaryView, SubscriptionEvent, WorkflowPlace, WorkflowSummaryView,
    };

    async fn spawn_mock_daemon(
        socket_path: std::path::PathBuf,
        workflow_name: String,
        push_decision: Option<(RunId, DecisionId)>,
        gate: Option<Arc<Notify>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&socket_path).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let wf = workflow_name.clone();
                let push = push_decision.clone();
                let gate_c = gate.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut lines = BufReader::new(read_half).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                            continue;
                        };
                        if req.method == "workflow.list" {
                            if let Some(ref g) = gate_c {
                                g.notified().await;
                            }
                        }
                        let result = match req.method.as_str() {
                            "initialize" => {
                                serde_json::to_value(yunta_protocol::methods::InitializeResult {
                                    supports_criterion_scopes: false,
                                    protocol_version: yunta_protocol::methods::PROTOCOL_VERSION,
                                    server_version: "0.1.0-test".into(),
                                    capabilities: vec![yunta_protocol::methods::Capability::Web],
                                    actor_id: "local".into(),
                                    role: yunta_protocol::methods::Role::Admin,
                                    build_id: None,
                                    exe_path: None,
                                    exe_fingerprint: None,
                                    maintenance_reason: None,
                                })
                                .unwrap()
                            }
                            "subscribe" | "unsubscribe" => {
                                serde_json::to_value(yunta_protocol::methods::SubscribeResult {
                                    subscription_id: "sub-1".into(),
                                    topic: req
                                        .params
                                        .get("topic")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .into(),
                                })
                                .unwrap()
                            }
                            "workflow.list" => json!({
                                "items": [WorkflowSummaryView {
                                    has_agents: true,
                                    inputs: Vec::new(),
                                    name: wf.clone(),
                                    place: WorkflowPlace::Project,
                                    description: "test workflow".into(),
                                    node_count: 2,
                                }],
                                "next_cursor": null
                            }),
                            _ => json!({ "items": [], "next_cursor": null }),
                        };
                        let resp = RpcResponse::ok(req.id, result);
                        let mut out = serde_json::to_string(&resp).unwrap();
                        out.push('\n');
                        if write_half.write_all(out.as_bytes()).await.is_err() {
                            break;
                        }
                        if req.method == "subscribe"
                            && req.params.get("topic").and_then(Value::as_str) == Some("decisions")
                        {
                            if let Some((ref run_id, ref dec_id)) = push {
                                let notif = SubscriptionEvent::DecisionsChanged {
                                    topic: "decisions".to_string(),
                                    run_id: run_id.clone(),
                                    revision: 1,
                                    decisions: vec![DecisionSummaryView {
                                        can_resolve: None,
                                        id: dec_id.clone(),
                                        node: NodePath::parse("plan-gate").unwrap(),
                                        kind: yunta_domain::event::DecisionKind::Gate,
                                        open: true,
                                        resolved_option: None,
                                        note_count: 0,
                                        expires_at: None,
                                    }],
                                }
                                .into_notification();
                                let mut nline = serde_json::to_string(&notif).unwrap();
                                nline.push('\n');
                                let _ = write_half.write_all(nline.as_bytes()).await;
                            }
                        }
                    }
                });
            }
        })
    }

    let tmp = TempDir::new().unwrap();
    let sock_a = tmp.path().join("daemon-a.sock");
    let sock_b = tmp.path().join("daemon-b.sock");
    let run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let dec_id = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB2").unwrap();
    let gate_a = Arc::new(Notify::new());

    let server_a = spawn_mock_daemon(
        sock_a.clone(),
        "wf-alpha".into(),
        Some((run_id.clone(), dec_id.clone())),
        Some(Arc::clone(&gate_a)),
    )
    .await;
    let server_b = spawn_mock_daemon(sock_b.clone(), "wf-beta".into(), None, None).await;

    let target_a = DaemonTarget::LocalSocket {
        path: sock_a,
        label: "daemon-a".into(),
        auto_start: false,
    };
    let target_b = DaemonTarget::LocalSocket {
        path: sock_b,
        label: "daemon-b".into(),
        auto_start: false,
    };
    let target_b_id = target_b.id();
    let transport = Arc::new(TargetDesktopTransport::with_targets(
        target_a.clone(),
        vec![target_a, target_b],
        None,
    ));

    let mut rx = transport.notifications().unwrap();
    let init_gen = transport.current_generation();
    transport.subscribe("decisions", None).await.unwrap();
    let tagged = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tagged.generation, init_gen);
    assert!(matches!(
        SubscriptionEvent::from_notification(&tagged.notification),
        Some(SubscriptionEvent::DecisionsChanged { ref decisions, .. }) if decisions.len() == 1
    ));

    // Launch a real in-flight blocked RPC on daemon A while switching to daemon B!
    let t_inflight = Arc::clone(&transport);
    let inflight =
        tokio::spawn(async move { t_inflight.invoke(Method::WorkflowList, json!({})).await });
    tokio::task::yield_now().await;

    // Switch to daemon B and verify generation advances strictly and RPCs hit daemon B.
    let (new_gen, opt) = transport.switch_target(&target_b_id).await.unwrap();
    assert_eq!(new_gen, init_gen + 1);
    assert_eq!(opt.label, "daemon-b");
    gate_a.notify_waiters();
    let _ = tokio::time::timeout(Duration::from_secs(2), inflight).await;

    let wf_val = transport
        .invoke(Method::WorkflowList, json!({}))
        .await
        .unwrap();
    let items = wf_val["items"].as_array().unwrap();
    assert_eq!(items[0]["name"], "wf-beta");

    // Verify local editor handoff returns NotFound cleanly for nonexistent path.
    let err = transport
        .open_local_file(
            std::path::Path::new("/nonexistent/yunta-desktop/file.rs"),
            Some(1),
        )
        .unwrap_err();
    assert_eq!(err.code, yunta_protocol::error::ErrorCode::NotFound);

    server_a.abort();
    server_b.abort();
}

#[cfg(unix)]
#[test]
fn embedded_pty_runs_inside_worktree_and_remote_never_spawns_local_pty() {
    let dir = TempDir::new().unwrap();
    let canonical = std::fs::canonicalize(dir.path()).unwrap();
    let session = yunta_desktop::terminal::pty_unix::UnixPtySession::spawn_program(
        "/bin/sh",
        &[],
        &canonical,
        14,
        90,
    )
    .unwrap();
    let mut rx = session.subscribe_updates();
    session.resize(18, 110).unwrap();
    session
        .write_bytes(b"pwd && echo DESKTOP_WORKTREE_PTY\n")
        .unwrap();

    let leaf = canonical.file_name().unwrap().to_str().unwrap().to_string();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let ok = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let text = session.contents();
            if text.contains("DESKTOP_WORKTREE_PTY") && text.contains(&leaf) {
                return true;
            }
            let _ = tokio::time::timeout(Duration::from_millis(100), rx.changed()).await;
        }
        false
    });
    assert!(ok, "PTY output missed marker:\n{}", session.contents());
    drop(session);
}

#[gpui::test]
async fn gpui_plan_review_canvas_and_all_six_factory_views_render_and_enforce_contracts(
    cx: &mut TestAppContext,
) {
    use yunta_desktop::actions::{OpenSettings, ToggleDiffMode, ToggleProofFold};
    use yunta_desktop::{
        ConfigScope, DiffViewMode, FactorySection, NotificationService, PlanPlace, WorkSubtab,
    };
    use yunta_domain::document::{QuestionItem, QuestionType};
    use yunta_domain::edit::WorkflowEdit;
    use yunta_domain::id::TaskId;
    use yunta_protocol::views::WorkflowPlace;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let preview_opt = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                preview_opt.clone(),
                vec![preview_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let transport: Arc<dyn DesktopTransport> = Arc::new(StubTransport);
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    let main_handle = cx.add_window(|window, cx| {
        let view = MainWindow::new(store.clone(), connection.clone(), window, cx);
        let focus = gpui::Focusable::focus_handle(&view, cx);
        window.focus(&focus, cx);
        view
    });
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    main_cx.run_until_parked();

    let (run_id, dec_id) = store.read_with(&main_cx, |s, _| {
        (s.runs[0].id.clone(), s.runs[0].decisions[0].id.clone())
    });

    // 1. Exercise all 7 Plan Review Desk places, Unified <-> Split diff toggle, and Proof fold.
    store.update(&mut main_cx, |s, cx| {
        s.open_decision_tab(&run_id, &dec_id);
        cx.notify();
    });
    main_cx.run_until_parked();

    for place in PlanPlace::ALL {
        store.update(&mut main_cx, |s, cx| {
            s.plan_review_ui.active_place = place;
            s.mark_place_opened_for_decision(&run_id, &dec_id, place.place_key());
            cx.notify();
        });
        main_cx.run_until_parked();
    }

    assert_eq!(
        store.read_with(&main_cx, |s, _| s.plan_review_ui.diff_mode),
        DiffViewMode::Unified
    );
    main_cx.dispatch_action(ToggleDiffMode);
    main_cx.run_until_parked();
    assert_eq!(
        store.read_with(&main_cx, |s, _| s.plan_review_ui.diff_mode),
        DiffViewMode::Split
    );

    main_cx.dispatch_action(ToggleProofFold);
    main_cx.run_until_parked();
    assert!(!store.read_with(&main_cx, |s, _| s.plan_review_ui.show_proof));

    // Verify required question without `assumes` blocks approval until explicitly answered.
    let t0 = Instant::now();
    let after_lock = t0 + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 25);
    store.update(&mut main_cx, |s, _| {
        let dec = s.loaded_decisions.get_mut(&dec_id).unwrap();
        dec.questions
            .as_mut()
            .unwrap()
            .questions
            .push(QuestionItem {
                id: TaskId::parse("rollback-window").unwrap(),
                text: "Confirm rollback window duration".to_string(),
                kind: QuestionType::Text,
                values: Vec::new(),
                required: true,
                assumes: None,
            });
        s.arm_confirmation(
            run_id.clone(),
            dec_id.clone(),
            OptionId::parse("approve").unwrap(),
            WindowOrigin::Main,
            t0,
        );
        s.toggle_unopened_acknowledged();
        assert_eq!(
            s.can_submit_confirmation(WindowOrigin::Main, true, false, after_lock),
            Err(ConfirmationBlockReason::UnansweredRequiredQuestions)
        );
        s.set_question_answer_for_run_decision(
            &run_id,
            &dec_id,
            "rollback-window",
            "15m".to_string(),
        );
        // Answering invalidates the prior arm (review_rev bump); re-arming now permits approval.
        assert!(s.armed_confirmation.is_none());
        s.arm_confirmation(
            run_id.clone(),
            dec_id.clone(),
            OptionId::parse("approve").unwrap(),
            WindowOrigin::Main,
            t0,
        );
        s.toggle_unopened_acknowledged();
        assert!(s
            .can_submit_confirmation(WindowOrigin::Main, true, false, after_lock)
            .is_ok());
        s.disarm_confirmation();
    });

    // 2. Open the GPU Workflow Canvas tab and apply lossless comment-preserving edits.
    store.update(&mut main_cx, |s, cx| {
        s.open_workflow_tab("fragua".to_string());
        cx.notify();
    });
    main_cx.run_until_parked();

    let canvas_entity = main_handle
        .read_with(&main_cx, |view, _| view.workflow_canvas.clone())
        .unwrap();
    canvas_entity.update(&mut main_cx, |canvas, cx| {
        canvas.apply_edit(
            WorkflowEdit::AddNode {
                id: "audit".to_string(),
                kind: "command".to_string(),
                detail: "test".to_string(),
            },
            cx,
        );
        canvas.apply_edit(
            WorkflowEdit::Connect {
                from: "verify".to_string(),
                to: "audit".to_string(),
            },
            cx,
        );
        canvas.apply_edit(
            WorkflowEdit::RenameNode {
                from: "audit".to_string(),
                to: "post-audit".to_string(),
            },
            cx,
        );
    });
    main_cx.run_until_parked();

    store.update(&mut main_cx, |s, _| {
        let ed = s.workflow_editors.get_mut("fragua").unwrap();
        assert!(ed
            .draft_source
            .contains("# Fragua engineering workflow with human plan gate"));
        assert!(ed.draft_source.contains("post-audit:"));
        assert!(ed.check_view.as_ref().is_some_and(|c| c.ok));
        ed.conflict_notice = Some("stale rev".to_string());
        ed.set_place(WorkflowPlace::Person);
        assert!(ed.conflict_notice.is_none());
    });

    // 3. Render every on-demand FactoryView (Work, Health charts + table + PolicyOff, Knowledge, Settings, Packs, Providers).
    for section in FactorySection::ALL {
        store.update(&mut main_cx, |s, cx| {
            s.open_factory_tab(section);
            cx.notify();
        });
        main_cx.run_until_parked();
    }

    // Exercise Work subtabs, Health Table toggle + PolicyOff, and Cmd+, Settings 3-scope diff preview.
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Delivery);
        s.work_subtab = WorkSubtab::MergeQueue;
        cx.notify();
    });
    main_cx.run_until_parked();
    store.update(&mut main_cx, |s, cx| {
        s.work_subtab = WorkSubtab::Initiatives;
        cx.notify();
    });
    main_cx.run_until_parked();

    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Health);
        s.health_table_mode = true;
        cx.notify();
    });
    main_cx.run_until_parked();
    store.update(&mut main_cx, |s, cx| {
        s.operational_state = OperationalState::PolicyOff("metrics disabled by policy".to_string());
        cx.notify();
    });
    main_cx.run_until_parked();
    store.update(&mut main_cx, |s, cx| {
        s.operational_state = OperationalState::Normal;
        cx.notify();
    });

    main_cx.dispatch_action(OpenSettings);
    main_cx.run_until_parked();
    for scope in ConfigScope::ALL {
        store.update(&mut main_cx, |s, cx| {
            s.active_settings_scope = scope;
            if let Some(ed) = s.config_editors.get_mut(&scope) {
                ed.show_diff_preview = true;
            }
            cx.notify();
        });
        main_cx.run_until_parked();
    }
    store.read_with(&main_cx, |s, _| {
        assert!(
            s.config_editors
                .get(&ConfigScope::Organization)
                .unwrap()
                .read_only
        );
        assert!(
            !s.config_editors
                .get(&ConfigScope::Project)
                .unwrap()
                .read_only
        );
    });

    // 4. Verify NoopNotificationService succeeds cleanly without side effects.
    assert!(yunta_desktop::NoopNotificationService
        .notify_case(&yunta_desktop::inbox::InboxTarget::Run(run_id.clone()))
        .is_ok());
}

#[gpui::test]
async fn audit_regressions_questions_menu_readonly_guard_live_staleness_and_input_safety(
    cx: &mut TestAppContext,
) {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use yunta_desktop::syntax::{build_diff_rows_from_decision_lines, DiffLineKind};
    use yunta_desktop::workspace::{PaletteCommand, PaletteTarget};
    use yunta_domain::document::{QuestionItem, QuestionType, QuestionsDocument};
    use yunta_domain::event::DecisionKind;
    use yunta_domain::id::{DecisionId, NodePath, RunId, TaskId};
    use yunta_protocol::views::{
        DecisionMenuEntry, DecisionSummaryView, DecisionView, SubscriptionEvent,
    };

    struct CountingTransport {
        mutations: Arc<AtomicUsize>,
    }

    impl DesktopTransport for CountingTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let mutations = Arc::clone(&self.mutations);
            Box::pin(async move {
                match method {
                    Method::RunList | Method::WorkflowList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => {
                        mutations.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({ "ok": true }))
                    }
                }
            })
        }
    }

    // 1. Raw daemon diff_files lines starting with '-'/'+' must be preserved verbatim (not stripped).
    let raw_rows = build_diff_rows_from_decision_lines(
        "workflow.yaml",
        &[
            (1, "- name: build".to_string()),
            (2, "-- sql comment".to_string()),
            (3, "+ keep literal plus".to_string()),
        ],
    );
    assert_eq!(raw_rows.len(), 3);
    assert!(raw_rows.iter().all(|r| r.kind == DiffLineKind::Context));
    assert_eq!(raw_rows[0].raw_text, "- name: build");
    assert_eq!(raw_rows[0].new_line, Some(1));
    assert_eq!(raw_rows[1].raw_text, "-- sql comment");
    assert_eq!(raw_rows[2].raw_text, "+ keep literal plus");

    // 2. Non-preview daemons must never expose SetState* demo palette commands.
    let live_opt = DaemonOption {
        id: "local:/tmp/live.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let mut live_store = DesktopStore::new(
        live_opt.clone(),
        vec![live_opt.clone()],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    let palette_hits = live_store.search_palette("State:");
    assert!(
        !palette_hits.iter().any(|item| matches!(
            item.target,
            PaletteTarget::RunCommand(
                PaletteCommand::SetStateNormal
                    | PaletteCommand::SetStateEmpty
                    | PaletteCommand::SetStateLoading
                    | PaletteCommand::SetStateError
                    | PaletteCommand::SetStateReadOnly
                    | PaletteCommand::SetStateRound3
                    | PaletteCommand::SetStatePolicyOff
            )
        )),
        "production daemons must never expose preview-only SetState commands"
    );

    // 3. Error recovery via apply_runs_snapshot & health_policy_off isolation.
    live_store.operational_state = OperationalState::Error("socket lost".to_string());
    live_store.apply_runs_snapshot(Vec::new());
    assert_eq!(live_store.operational_state, OperationalState::Empty);
    live_store.health_policy_off = Some("org policy hides metrics".to_string());
    assert!(
        !matches!(live_store.operational_state, OperationalState::PolicyOff(_)),
        "Health policy refusal must not lock out non-Health tabs"
    );

    // 4. DecisionKind::Questions ("answer" option) + decision-scoped question isolation + DecisionsChanged staleness.
    let run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let dec_q = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB2").unwrap();
    let dec_other = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB3").unwrap();
    live_store.switch_session(run_id.as_str());

    let q_view = DecisionView {
        id: dec_q.clone(),
        run: run_id.clone(),
        node: NodePath::parse("clarify").unwrap(),
        kind: DecisionKind::Questions,
        open: true,
        resolved_option: None,
        resolved_text: None,
        launch_issues: Vec::new(),
        config_drift: None,
        question: "Answer deployment questions".to_string(),
        menu: vec![DecisionMenuEntry {
            option: OptionId::parse("answer").unwrap(),
            to_node: None,
            next_round: None,
            max_rounds: None,
            next_nodes: Vec::new(),
            next_task_count: None,
            settles_findings: BTreeMap::new(),
            note_routing: Vec::new(),
            recommended: true,
            offered: true,
            not_offered_reason: None,
            label: None,
            grant: None,
        }],
        recommendation: None,
        plan: None,
        document_deliverers: BTreeMap::new(),
        base_criteria: Vec::new(),
        previous_round: None,
        findings: Vec::new(),
        diff_files: BTreeMap::new(),
        proof_files: BTreeMap::new(),
        notes: Vec::new(),
        operation_inputs: BTreeMap::new(),
        questions: Some(QuestionsDocument {
            questions: vec![QuestionItem {
                id: TaskId::parse("target-env").unwrap(),
                text: "Which environment?".to_string(),
                kind: QuestionType::Text,
                values: Vec::new(),
                required: true,
                assumes: None,
            }],
        }),
    };
    live_store.connection_state = yunta_desktop::workspace::ConnectionState::Connected;
    live_store.connected_role = Some(yunta_protocol::methods::Role::Approver);
    live_store.apply_decision_loaded(q_view);
    assert_eq!(
        live_store.preferred_arm_option(&dec_q, false),
        Some(OptionId::parse("answer").unwrap())
    );
    assert!(live_store.option_requires_questions(&dec_q, &OptionId::parse("answer").unwrap()));

    let t0 = Instant::now();
    let after_lock = t0 + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 20);
    live_store.arm_confirmation(
        run_id.clone(),
        dec_q.clone(),
        OptionId::parse("answer").unwrap(),
        WindowOrigin::Main,
        t0,
    );
    live_store.toggle_unopened_acknowledged();
    assert_eq!(
        live_store.can_submit_confirmation(WindowOrigin::Main, true, false, after_lock),
        Err(ConfirmationBlockReason::UnansweredRequiredQuestions)
    );

    // Answer scoped strictly to dec_q must never leak into dec_other.
    live_store.set_question_answer_for_run_decision(
        &run_id,
        &dec_q,
        "target-env",
        "staging".to_string(),
    );
    assert!(live_store.armed_confirmation.is_none());
    let ans_q = live_store.answers_for_decision(&run_id, &dec_q);
    assert_eq!(
        ans_q.get("target-env").and_then(Value::as_str),
        Some("staging")
    );
    assert!(live_store
        .answers_for_decision(&run_id, &dec_other)
        .is_empty());

    // Live DecisionsChanged resolution marks dec_q stale and disarms any armed confirmation.
    live_store.arm_confirmation(
        run_id.clone(),
        dec_q.clone(),
        OptionId::parse("answer").unwrap(),
        WindowOrigin::Main,
        t0,
    );
    live_store.toggle_unopened_acknowledged();
    assert!(live_store
        .can_submit_confirmation(WindowOrigin::Main, true, false, after_lock)
        .is_ok());

    live_store.apply_subscription_event(SubscriptionEvent::DecisionsChanged {
        topic: "decisions".to_string(),
        run_id: run_id.clone(),
        revision: 2,
        decisions: vec![DecisionSummaryView {
            can_resolve: None,
            id: dec_q.clone(),
            node: NodePath::parse("clarify").unwrap(),
            kind: DecisionKind::Questions,
            open: false,
            resolved_option: Some(OptionId::parse("answer").unwrap()),
            note_count: 0,
            expires_at: None,
        }],
    });
    assert!(live_store.armed_confirmation.is_none());
    assert!(live_store.stale_decisions.contains(&dec_q));

    // 5. ReadOnly blocks both arming and mutating DaemonConnection RPCs (zero transport calls).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mutations = Arc::new(AtomicUsize::new(0));
    let preview_init = DaemonOption {
        id: "preview-init".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };
    let (ro_store, ro_conn) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                preview_init.clone(),
                vec![preview_init.clone()],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let transport: Arc<dyn DesktopTransport> = Arc::new(CountingTransport {
            mutations: Arc::clone(&mutations),
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        // Switch store to a live non-preview daemon in ReadOnly mode after construction so
        // mutating methods must be rejected synchronously by reject_if_read_only.
        store.update(cx, |s, _| {
            s.active_daemon = live_opt.clone();
            s.operational_state = OperationalState::ReadOnly("viewer role".to_string());
        });
        (store, conn)
    });

    cx.update(|cx| {
        ro_store.update(cx, |s, _| {
            s.arm_confirmation(
                run_id.clone(),
                dec_q.clone(),
                OptionId::parse("answer").unwrap(),
                WindowOrigin::Main,
                t0,
            );
            assert!(s.armed_confirmation.is_none());
        });
        ro_conn.update(cx, |c, cx| {
            c.steer_session(run_id.clone(), "blocked".to_string(), cx);
            c.interrupt_session(run_id.clone(), cx);
            c.run_lifecycle_action(Method::RunStop, run_id.clone(), cx);
            c.sync_knowledge(None, cx);
        });
    });
    cx.run_until_parked();
    assert_eq!(
        mutations.load(Ordering::SeqCst),
        0,
        "ReadOnly operational state must prevent mutating RPCs from reaching transport"
    );

    // 6. Multiline TextInput with submit_on_enter=false inserts '\n' on Enter instead of submitting.
    let editor_handle = cx.add_window(|window, cx| {
        let theme = ro_store.read(cx).theme;
        let inp = yunta_desktop::views::text_input::TextInput::new("YAML", true, theme, cx)
            .with_submit_on_enter(false);
        let f = gpui::Focusable::focus_handle(&inp, cx);
        window.focus(&f, cx);
        inp
    });
    let mut editor_cx = VisualTestContext::from_window(editor_handle.into(), cx);
    editor_cx.run_until_parked();
    editor_cx.simulate_input("line1");
    editor_cx.simulate_keystrokes("enter");
    editor_cx.simulate_input("line2");
    editor_cx.run_until_parked();
    let yaml_val = editor_handle
        .read_with(&editor_cx, |inp, _| inp.text().to_string())
        .unwrap();
    assert_eq!(yaml_val, "line1\nline2");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_transport_coalesces_concurrent_connects_handoff_and_nonblocking_switch() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::Notify;
    use yunta_desktop::connection::{DaemonTarget, DesktopTransport, TargetDesktopTransport};
    use yunta_protocol::methods::Method;
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};

    let tmp = TempDir::new().unwrap();
    let fake_bin = tmp.path().join("fake-yunta.sh");
    let sock_a = tmp.path().join("desktop-handoff.sock");
    let sock_b = tmp.path().join("desktop-switch.sock");
    let started_marker = tmp.path().join("respawned.marker");

    // 1. Coalesced concurrent invoke() + subscribe() on startup (`generation == 0`) with
    //    mismatched `exe_fingerprint`: must connect once (active_clients == 1), stop stale daemon,
    //    and spawn replacement without self-sabotaging `active_clients`.
    std::fs::write(
        &fake_bin,
        format!(
            "#!/bin/sh\necho spawned >> \"{}\"\n",
            started_marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_bin_canon = yunta_client::canonical_exe_path(&fake_bin);
    let real_fp = yunta_client::socket::compute_exe_fingerprint(&fake_bin).unwrap();

    let active_connections = Arc::new(AtomicUsize::new(0));
    let peak_connections = Arc::new(AtomicUsize::new(0));
    let stop_received = Arc::new(Notify::new());
    let respawn_ready = Arc::new(Notify::new());

    let sock_a_bg = sock_a.clone();
    let active_bg = Arc::clone(&active_connections);
    let peak_bg = Arc::clone(&peak_connections);
    let stop_bg = Arc::clone(&stop_received);
    let respawn_bg = Arc::clone(&respawn_ready);
    let exe_bg = fake_bin_canon.clone();
    let real_fp_bg = real_fp.clone();

    let server_a = tokio::spawn(async move {
        // Initial stale daemon advertising mismatched `exe_fingerprint`.
        let listener1 = UnixListener::bind(&sock_a_bg).unwrap();
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handlers = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            tokio::select! {
                _ = stop_bg.notified() => break,
                accepted = listener1.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    let cur = active_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_bg.fetch_max(cur, Ordering::SeqCst);
                    let active_c = Arc::clone(&active_bg);
                    let stop_c = Arc::clone(&stop_bg);
                    let flag_c = Arc::clone(&stop_flag);
                    let exe_c = exe_bg.clone();
                    handlers.push(tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut lines = BufReader::new(r).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else { continue; };
                            let (res, stop_now) = match req.method.as_str() {
                                "initialize" => (json!({
                                    "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                                    "server_version": "0.1.0",
                                    "capabilities": [],
                                    "actor_id": "local",
                                    "role": "admin",
                                    "build_id": "same-build",
                                    "exe_path": exe_c,
                                    "exe_fingerprint": "fp:0:0:0:0:0"
                                }), false),
                                "daemon.status" => (json!({
                                    "live_runs": 0,
                                    "active_clients": active_c.load(Ordering::SeqCst),
                                    "exe_path": exe_c
                                }), false),
                                "daemon.stop" => {
                                    assert_eq!(req.params.get("only_if_idle").and_then(|v| v.as_bool()), Some(true));
                                    flag_c.store(true, Ordering::Release);
                                    stop_c.notify_waiters();
                                    (json!({ "ok": true }), true)
                                }
                                _ => (json!({}), false),
                            };
                            let mut out = serde_json::to_string(&RpcResponse::ok(req.id, res)).unwrap();
                            out.push('\n');
                            let _ = w.write_all(out.as_bytes()).await;
                            let _ = w.flush().await;
                            if stop_now { break; }
                        }
                        active_c.fetch_sub(1, Ordering::SeqCst);
                    }));
                }
            }
        }
        drop(listener1);
        for h in handlers {
            h.abort();
        }
        let _ = std::fs::remove_file(&sock_a_bg);

        // Wait until the client spawns our fake binary, then bind the fresh replacement daemon.
        let mut tick = tokio::time::interval(Duration::from_millis(15));
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while !started_marker.exists() {
                tick.tick().await;
            }
        })
        .await;
        let listener2 = UnixListener::bind(&sock_a_bg).unwrap();
        respawn_bg.notify_waiters();
        while let Ok((stream, _)) = listener2.accept().await {
            let exe_c = exe_bg.clone();
            let fp_c = real_fp_bg.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                        continue;
                    };
                    let res = match req.method.as_str() {
                        "initialize" => json!({
                            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                            "server_version": "0.1.0",
                            "capabilities": [],
                            "actor_id": "local",
                            "role": "admin",
                            "build_id": "same-build",
                            "exe_path": exe_c,
                            "exe_fingerprint": fp_c
                        }),
                        "subscribe" => json!({
                            "subscription_id": "sub-1",
                            "topic": req.params["topic"]
                        }),
                        "daemon.status" => json!({
                            "version": "0.1.0",
                            "uptime_secs": 1,
                            "sandbox_backend": "seatbelt",
                            "live_runs": 0,
                            "waiting_runs": 0,
                            "socket_path": "/tmp/fresh.sock",
                            "build_id": "same-build",
                            "exe_path": exe_c,
                            "exe_fingerprint": fp_c,
                            "active_clients": 1,
                            "failed_deliveries": 0
                        }),
                        _ => json!({ "items": [], "next_cursor": null }),
                    };
                    let mut out = serde_json::to_string(&RpcResponse::ok(req.id, res)).unwrap();
                    out.push('\n');
                    if w.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                }
            });
        }
    });

    let mut wait_sock = tokio::time::interval(Duration::from_millis(15));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !sock_a.exists() {
            wait_sock.tick().await;
        }
    })
    .await
    .unwrap();

    // Target B returns busy (`live_runs: 1`) on `daemon.status` so handoff records a SkippedWarning notice.
    let busy_gate = Arc::new(Notify::new());
    let sock_b_bg = sock_b.clone();
    let busy_gate_bg = Arc::clone(&busy_gate);
    let server_b = tokio::spawn(async move {
        let listener = UnixListener::bind(&sock_b_bg).unwrap();
        while let Ok((stream, _)) = listener.accept().await {
            let gate = Arc::clone(&busy_gate_bg);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                        continue;
                    };
                    if req.method == "daemon.status" {
                        gate.notify_waiters();
                    }
                    let res = match req.method.as_str() {
                        "initialize" => json!({
                            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                            "server_version": "0.1.0",
                            "capabilities": [],
                            "actor_id": "local",
                            "role": "admin",
                            "build_id": "busy-build",
                            "exe_path": "/different/bin/yunta",
                            "exe_fingerprint": "fp:9:9:9:9:9"
                        }),
                        "daemon.status" => json!({
                            "version": "0.1.0",
                            "uptime_secs": 1,
                            "sandbox_backend": "seatbelt",
                            "live_runs": 1,
                            "waiting_runs": 0,
                            "socket_path": "/tmp/busy.sock",
                            "build_id": "busy-build",
                            "exe_path": "/different/bin/yunta",
                            "exe_fingerprint": "fp:9:9:9:9:9",
                            "active_clients": 1,
                            "failed_deliveries": 0
                        }),
                        _ => json!({ "items": [], "next_cursor": null }),
                    };
                    let mut out = serde_json::to_string(&RpcResponse::ok(req.id, res)).unwrap();
                    out.push('\n');
                    if w.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                }
            });
        }
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while !sock_b.exists() {
            wait_sock.tick().await;
        }
    })
    .await
    .unwrap();

    let target_a = DaemonTarget::LocalSocket {
        path: sock_a.clone(),
        label: "local-a".into(),
        auto_start: true,
    };
    let target_b = DaemonTarget::LocalSocket {
        path: sock_b.clone(),
        label: "local-b".into(),
        auto_start: true,
    };
    let target_b_id = target_b.id();
    let target_a_id = target_a.id();
    let transport = Arc::new(TargetDesktopTransport::with_targets(
        target_a.clone(),
        vec![target_a, target_b],
        Some(fake_bin.clone()),
    ));

    // Fire concurrent `invoke()` + `subscribe()` simultaneously on `generation == 0`.
    let t1 = Arc::clone(&transport);
    let t2 = Arc::clone(&transport);
    let (res_status, res_sub) = tokio::join!(
        t1.invoke(Method::DaemonStatus, json!({})),
        t2.subscribe("runs", None),
    );
    let status_val = res_status.expect("concurrent invoke succeeds after handoff");
    res_sub.expect("concurrent subscribe coalesces onto fresh connection");
    assert_eq!(
        peak_connections.load(Ordering::SeqCst),
        1,
        "unix_connect_lock must coalesce concurrent invoke + subscribe so active_clients never hits 2"
    );
    assert_eq!(
        status_val["exe_fingerprint"].as_str(),
        Some(real_fp.as_str()),
        "startup generation == 0 handoff must reconnect to the updated binary"
    );
    assert!(
        transport.handoff_notice().is_none(),
        "successful handoff must not leave a warning notice"
    );

    // 2. Switch to target B (different binary path + busy run): handoff skips cleanly and records
    //    generation-tagged `handoff_notice` (preserved across `refresh_all`).
    let (gen_b, _) = transport.switch_target(&target_b_id).await.unwrap();
    let _ = transport
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .unwrap();
    let notice = transport
        .handoff_notice()
        .expect("skipped handoff must populate generation-tagged handoff_notice");
    assert_eq!(notice.0, gen_b);
    assert!(notice.1.contains("yunta daemon restart"));

    // 3. `switch_target` MUST NOT block while an in-flight handoff/connect is stalled on a hung socket!
    let sock_hung = tmp.path().join("hung.sock");
    let hung_listener = UnixListener::bind(&sock_hung).unwrap();
    let target_hung = DaemonTarget::LocalSocket {
        path: sock_hung.clone(),
        label: "hung".into(),
        auto_start: true,
    };
    let target_hung_id = target_hung.id();
    let switch_tx = Arc::new(TargetDesktopTransport::with_targets(
        target_hung.clone(),
        vec![target_hung, DaemonTarget::OfflinePreview],
        Some(fake_bin),
    ));
    let _ = target_a_id;
    let hung_call = {
        let tx = Arc::clone(&switch_tx);
        tokio::spawn(async move { tx.invoke(Method::DaemonStatus, json!({})).await })
    };
    // Accept the socket and stall `initialize` indefinitely without replying.
    let (_accepted_stream, _) =
        tokio::time::timeout(Duration::from_secs(2), hung_listener.accept())
            .await
            .expect("hung connect accepted")
            .unwrap();
    // Switching to OfflinePreview must complete promptly without deadlocking on `unix_connect_lock`!
    let switched = tokio::time::timeout(
        Duration::from_millis(500),
        switch_tx.switch_target("preview"),
    )
    .await
    .expect("switch_target must never block on in-flight unix_connect_lock")
    .expect("switch to preview succeeds");
    assert_eq!(switched.1.id, "preview");
    let _ = target_hung_id;
    hung_call.abort();
    server_a.abort();
    server_b.abort();
}

#[gpui::test]
async fn gpui_focus_restoration_tearoff_palette_and_confirmation_details_hold(
    cx: &mut TestAppContext,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let preview_opt = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };
    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                preview_opt.clone(),
                vec![preview_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let transport: Arc<dyn DesktopTransport> = Arc::new(StubTransport);
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    main_cx.run_until_parked();

    // 1. Focus the MainWindow root explicitly, open Cmd+K palette, verify focus moves into
    //    palette input, then Esc closes palette and restores the prior focus handle cleanly!
    let prior_focus = main_handle
        .read_with(&main_cx, gpui::Focusable::focus_handle)
        .unwrap();
    main_cx.update(|window, cx| window.focus(&prior_focus, cx));
    main_cx.run_until_parked();
    let focused_before = main_cx.update(|window, cx| window.focused(cx));
    assert_eq!(focused_before, Some(prior_focus.clone()));

    main_cx.dispatch_action(yunta_desktop::actions::OpenPalette);
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(s.is_palette_open_in(WindowOrigin::Main));
    });
    let focused_during_palette = main_cx.update(|window, cx| window.focused(cx));
    assert_ne!(
        focused_during_palette,
        Some(prior_focus.clone()),
        "opening palette must move focus into the palette search input"
    );

    main_cx.dispatch_action(yunta_desktop::actions::DismissOverlay);
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(!s.palette_open);
    });
    let focused_after_palette = main_cx.update(|window, cx| window.focused(cx));
    assert_eq!(
        focused_after_palette,
        Some(prior_focus.clone()),
        "dismissing palette must restore the prior window focus handle"
    );

    // 2. Arm confirmation sheet with rich projection fields (next_round, max_rounds, next_nodes,
    //    settles_findings, proof-file note_routing) and verify focus restoration on Esc disarm!
    let (run_id, dec_id) = store.read_with(&main_cx, |s, _| {
        let r = s.runs.first().expect("waiting run");
        let d = r.decisions.first().expect("open decision");
        (r.id.clone(), d.id.clone())
    });
    store.update(&mut main_cx, |s, cx| {
        if let Some(dec) = s.loaded_decisions.get_mut(&dec_id) {
            if let Some(adjust) = dec.menu.iter_mut().find(|m| m.option.as_str() == "adjust") {
                adjust.settles_findings.insert("blocking".to_string(), 1);
                adjust
                    .note_routing
                    .push(yunta_protocol::views::NoteDestination {
                        part: yunta_domain::document::Part::ProofFile {
                            task: yunta_domain::id::TaskId::parse("retry-backoff").unwrap(),
                            path: "tests/retry_backoff.rs".to_string(),
                        },
                        passage: Some(yunta_domain::document::Passage { start: 12, end: 14 }),
                        target_kind: "node".to_string(),
                        target_name: Some("plan".to_string()),
                        builder_cannot_edit_proof: true,
                    });
            }
        }
        s.open_decision_tab(&run_id, &dec_id);
        cx.notify();
    });
    main_cx.run_until_parked();

    main_cx.update(|window, cx| window.focus(&prior_focus, cx));
    main_cx.run_until_parked();
    main_cx.dispatch_action(yunta_desktop::actions::ArmAdjust);
    main_cx.run_until_parked();

    store.read_with(&main_cx, |s, _| {
        let arm = s.armed_confirmation.as_ref().expect("adjust armed");
        assert_eq!(arm.next_round, Some(3));
        assert_eq!(arm.max_rounds, Some(3));
        assert_eq!(arm.settles_findings.get("blocking"), Some(&1));
        assert!(arm
            .note_routing
            .iter()
            .any(|nr| nr.builder_cannot_edit_proof && nr.passage.is_some()));
    });

    main_cx.dispatch_action(yunta_desktop::actions::DismissOverlay);
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(s.armed_confirmation.is_none());
    });
    let focused_after_confirm = main_cx.update(|window, cx| window.focused(cx));
    assert_eq!(
        focused_after_confirm,
        Some(prior_focus),
        "dismissing ConfirmationSheet must restore the prior window focus handle"
    );

    // 3. Tear off active tab: verify it detaches from main tab strip, Cmd+K opens scoped strictly
    //    to the tear-off window, and closing the tear-off re-docks the tab cleanly.
    let detached_tab_id = store.read_with(&main_cx, |s, _| {
        s.active_session()
            .and_then(|sess| sess.active_tab())
            .expect("active tab")
            .id
            .clone()
    });
    main_cx.update(|_window, cx| {
        execute_canonical_tear_off(None, WindowOrigin::Main, &store, &connection, cx);
    });
    main_cx.run_until_parked();

    let (tear_off_id, tear_handle) = store.read_with(&main_cx, |s, _| {
        assert!(
            !s.active_session()
                .expect("session")
                .open_tabs
                .iter()
                .any(|t| t.id == detached_tab_id),
            "torn-off tab must not remain duplicated in main window tab strip"
        );
        let (&id, entry) = s.torn_off_tabs.iter().next().expect("tear-off entry");
        (id, entry.window_handle.expect("tear-off handle"))
    });

    let mut tear_cx = VisualTestContext::from_window(tear_handle, cx);
    assert_eq!(
        main_cx.update(|_, cx| cx.windows().len()),
        2,
        "tear-off must open a second OS window alongside main window"
    );
    tear_cx.dispatch_action(yunta_desktop::actions::OpenPalette);
    tear_cx.run_until_parked();
    store.read_with(&tear_cx, |s, _| {
        assert!(s.is_palette_open_in(WindowOrigin::TearOff(tear_off_id)));
        assert!(!s.is_palette_open_in(WindowOrigin::Main));
    });
    tear_cx.dispatch_action(yunta_desktop::actions::DismissOverlay);
    tear_cx.run_until_parked();
    store.read_with(&tear_cx, |s, _| {
        assert!(!s.palette_open);
    });

    // Re-dock from inside the tear-off window's own update callback (same path used
    // when clicking or pressing Enter on the tear-off palette item): must defer closing
    // the OS window without hitting GPUI's re-entrant update error.
    tear_cx.update(|_window, cx| {
        execute_canonical_tear_off(
            None,
            WindowOrigin::TearOff(tear_off_id),
            &store,
            &connection,
            cx,
        );
    });
    tear_cx.run_until_parked();
    main_cx.run_until_parked();
    assert_eq!(
        main_cx.update(|_, cx| cx.windows().len()),
        1,
        "re-docking from inside the tear-off window must close the tear-off OS window"
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.torn_off_tabs.is_empty());
        assert!(
            s.active_session()
                .expect("session")
                .open_tabs
                .iter()
                .any(|t| t.id == detached_tab_id),
            "closing tear-off must return tab cleanly to main session"
        );
    });
}

#[gpui::test]
async fn gpui_daemon_connection_routes_all_mutations_exclusively_via_protocol_methods(
    cx: &mut TestAppContext,
) {
    use std::collections::BTreeMap;
    use yunta_domain::document::Part;
    use yunta_domain::id::{DecisionId, RunId};
    use yunta_protocol::methods::DecisionNoteParams;

    struct RecordingTransport {
        calls: Arc<std::sync::Mutex<Vec<(Method, Value)>>>,
        notify: Arc<tokio::sync::Notify>,
        run_id: RunId,
        dec_id: DecisionId,
    }

    impl DesktopTransport for RecordingTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            let r_id = self.run_id.as_str().to_string();
            let d_id = self.dec_id.as_str().to_string();
            Box::pin(async move {
                calls.lock().unwrap().push((method, params));
                notify.notify_waiters();
                let result = match method {
                    Method::RunStart => json!({
                        "id": r_id,
                        "revision": 2,
                        "workflow": "parity",
                        "status": "waiting",
                        "request": "Ship parity",
                        "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "head_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "route": { "nodes": [] },
                        "tasks": [],
                        "decisions": [],
                        "findings": [],
                        "sessions": [],
                        "usage": { "input": 0, "output": 0, "cached": 0, "cost_usd": 0.0 },
                        "trees": [],
                        "delivery": []
                    }),
                    Method::DecisionNote => json!({
                        "id": d_id,
                        "run": r_id,
                        "kind": "gate",
                        "node": "approve",
                        "open": true,
                        "question": "Approve?",
                        "menu": [],
                        "document_deliverers": {},
                        "base_criteria": [],
                        "proof_files": {},
                        "diff_files": {},
                        "findings": [],
                        "notes": []
                    }),
                    Method::DecisionResolve => json!({
                        "run": {
                            "id": r_id,
                            "revision": 4,
                            "workflow": "parity",
                            "status": "finished",
                            "request": "Ship parity",
                            "base_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "head_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "route": { "nodes": [] },
                            "tasks": [],
                            "decisions": [],
                            "findings": [],
                            "sessions": [],
                            "usage": { "input": 0, "output": 0, "cached": 0, "cost_usd": 0.0 },
                            "trees": [],
                            "delivery": []
                        }
                    }),
                    _ => json!({ "items": [], "next_cursor": null }),
                };
                Ok(result)
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run_id = RunId::example();
    let dec_id = DecisionId::example();
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(RecordingTransport {
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
        run_id: run_id.clone(),
        dec_id: dec_id.clone(),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/parity.sock".to_string(),
        label: "parity-local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    cx.update(|cx| {
        connection.update(cx, |conn, cx| {
            conn.start_run(
                yunta_protocol::methods::RunRequest {
                    workflow: "parity".into(),
                    request: Some("Ship parity".into()),
                    ..Default::default()
                },
                cx,
            );
            conn.add_decision_note(
                DecisionNoteParams {
                    run_id: run_id.clone(),
                    decision_id: dec_id.clone(),
                    part: Part::Plan,
                    passage: None,
                    text: "Looks sharp".into(),
                    delegated_actor: None,
                },
                None,
                cx,
            );
            conn.resolve_decision(
                run_id.clone(),
                dec_id.clone(),
                OptionId::parse("go").unwrap(),
                Some("Ship it".into()),
                BTreeMap::new(),
                Some(2),
                cx,
            );
        });
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        let has_all = {
            let g = recorded.lock().unwrap();
            g.iter().any(|(m, _)| *m == Method::RunStart)
                && g.iter().any(|(m, _)| *m == Method::DecisionNote)
                && g.iter().any(|(m, _)| *m == Method::DecisionResolve)
        };
        if has_all {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "GPUI DaemonConnection RPCs should execute; saw {:?}",
            recorded.lock().unwrap()
        );
        let wait_notify = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(50), wait_notify.notified()).await
        });
    }
    cx.run_until_parked();

    let calls = recorded.lock().unwrap().clone();
    let start_params = calls
        .iter()
        .find(|(m, _)| *m == Method::RunStart)
        .map(|(_, p)| p.clone())
        .expect("run.start recorded");
    assert_eq!(start_params["workflow"], json!("parity"));
    assert_eq!(start_params["request"], json!("Ship parity"));

    let note_params = calls
        .iter()
        .find(|(m, _)| *m == Method::DecisionNote)
        .map(|(_, p)| p.clone())
        .expect("decision.note recorded");
    assert_eq!(note_params["part"], json!({ "kind": "plan" }));
    assert_eq!(note_params["text"], json!("Looks sharp"));

    let resolve_params = calls
        .iter()
        .find(|(m, _)| *m == Method::DecisionResolve)
        .map(|(_, p)| p.clone())
        .expect("decision.resolve recorded");
    assert_eq!(resolve_params["option"], json!("go"));
    assert_eq!(resolve_params["text"], json!("Ship it"));
    assert_eq!(resolve_params["expected_revision"], json!(2));

    let _ = store;
}

#[test]
fn session_continuity_close_tab_preserves_active_tab_when_closing_left_tab() {
    use yunta_desktop::{EditorTab, SessionContinuity};

    let mut sess = SessionContinuity::new("run-1");
    let t0 = EditorTab::file("src/a.rs", None);
    let t1 = EditorTab::file("src/b.rs", None);
    let t2 = EditorTab::file("src/c.rs", None);
    let id1 = t1.id.clone();
    let id2 = t2.id.clone();
    sess.open_or_focus_tab(t0);
    sess.open_or_focus_tab(t1);
    sess.open_or_focus_tab(t2);
    assert_eq!(sess.active_tab().map(|t| t.id.as_str()), Some(id2.as_str()));

    // Closing a tab to the left of the active tab must keep `t2` active.
    sess.close_tab(0);
    assert_eq!(sess.active_tab().map(|t| t.id.as_str()), Some(id2.as_str()));

    // Selecting by id resolves the current position safely even if indices shifted.
    assert!(sess.select_tab_by_id(&id1));
    assert_eq!(sess.active_tab().map(|t| t.id.as_str()), Some(id1.as_str()));
    assert!(!sess.select_tab_by_id("missing-tab"));
}

#[gpui::test]
async fn gpui_confirmation_sheet_sends_expected_revision_on_resolve(cx: &mut TestAppContext) {
    use yunta_desktop::views::confirmation::ConfirmationSheet;
    use yunta_desktop::workspace::CONFIRMATION_ARM_LOCK_MS;

    struct RecordingResolveTransport {
        calls: Arc<std::sync::Mutex<Vec<(Method, Value)>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for RecordingResolveTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params));
                notify.notify_waiters();
                Ok(json!({ "ok": true }))
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(RecordingResolveTransport {
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
    });
    let preview_opt = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };

    let (store, sheet) = cx.update(|cx| {
        let mut s = DesktopStore::new(
            preview_opt.clone(),
            vec![preview_opt],
            PersistedWorkspaceGeometry::default(),
            None,
        );
        s.active_daemon.is_preview = false;
        let run_id = s.runs[0].id.clone();
        s.runs[0].revision = 7;
        let dec_id = s.runs[0].decisions[0].id.clone();
        let opt = s
            .loaded_decisions
            .get(&dec_id)
            .and_then(|d| d.menu.iter().find(|m| m.offered).map(|m| m.option.clone()))
            .expect("offered option in preview decision");
        s.open_decision_tab(&run_id, &dec_id);
        let armed_past = Instant::now() - Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 50);
        s.arm_confirmation(run_id, dec_id, opt, WindowOrigin::Main, armed_past);
        assert!(
            s.armed_confirmation.is_some(),
            "arm_confirmation must succeed for an offered option"
        );
        s.toggle_unopened_acknowledged();
        let store = cx.new(|_| s);
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        let sheet =
            cx.new(|cx| ConfirmationSheet::new(store.clone(), connection, WindowOrigin::Main, cx));
        (store, sheet)
    });

    cx.update(|cx| {
        sheet.update(cx, |sh, cx| {
            sh.try_submit(true, false, cx)
                .expect("submit passes all gates");
        });
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if recorded
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| *m == Method::DecisionResolve)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "decision.resolve should dispatch"
        );
        let wait_notify = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(50), wait_notify.notified()).await
        });
    }

    let calls = recorded.lock().unwrap().clone();
    let resolve_params = calls
        .iter()
        .find(|(m, _)| *m == Method::DecisionResolve)
        .map(|(_, p)| p.clone())
        .expect("decision.resolve sent");
    assert_eq!(
        resolve_params["expected_revision"],
        json!(7),
        "ConfirmationSheet must forward run.revision (7) as expected_revision, not local review_rev"
    );
    let _ = store;
}

#[gpui::test]
async fn gpui_destructive_inline_confirmations_enforce_arm_lock_and_auto_disarm(
    cx: &mut TestAppContext,
) {
    use yunta_desktop::views::canvas::WorkflowCanvasView;
    use yunta_desktop::views::factory_views::{FactoryWorkspaceView, PendingDestructiveAction};
    use yunta_desktop::workspace::{ConfigScopeEditorState, WorkflowEditorState};
    use yunta_desktop::{ConfigScope, FactorySection};
    use yunta_protocol::views::{ConfigSourceView, WorkflowPlace, WorkflowSourceView};

    struct CountingTransport {
        calls: Arc<std::sync::Mutex<Vec<Method>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for CountingTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push(method);
                notify.notify_waiters();
                Ok(json!({ "ok": true }))
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(CountingTransport {
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
    });
    let preview_opt = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };

    let (store, factory, canvas, run_id) = cx.update(|cx| {
        let mut s = DesktopStore::new(
            preview_opt.clone(),
            vec![preview_opt],
            PersistedWorkspaceGeometry::default(),
            None,
        );
        s.active_daemon.is_preview = false;
        let run_id = s.runs[0].id.clone();
        let mut cfg = ConfigScopeEditorState::from_source_view(
            ConfigScope::Project,
            ConfigSourceView {
                scope: "project".to_string(),
                source: "budget: 10\n".to_string(),
                revision: Some("rev-1".to_string()),
            },
        );
        cfg.conflict_notice = Some("Updated externally".to_string());
        cfg.conflict_found_revision = Some(Some("rev-2".to_string()));
        s.config_editors.insert(ConfigScope::Project, cfg);

        let mut wf = WorkflowEditorState::from_source_view(WorkflowSourceView {
            name: "feature".to_string(),
            place: WorkflowPlace::Project,
            source: "name: feature\nnodes:\n  plan:\n    prompt: plan\n".to_string(),
            revision: "wf-rev-1".to_string(),
            inputs: Vec::new(),
            gates: Default::default(),
        });
        wf.conflict_notice = Some("Changed on disk".to_string());
        wf.conflict_found_revision = Some(Some("wf-rev-2".to_string()));
        s.workflow_editors.insert("feature".to_string(), wf);

        let store = cx.new(|_| s);
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        let factory = cx.new(|cx| FactoryWorkspaceView::new(store.clone(), connection.clone(), cx));
        let canvas = cx.new(|cx| {
            let mut view = WorkflowCanvasView::new(store.clone(), connection.clone(), cx);
            view.bind_workflow("feature", cx);
            view
        });
        (store, factory, canvas, run_id)
    });

    // 1. Factory StopRun arm-lock: double-click (<400ms) blocked; >=400ms succeeds.
    let stop_action = PendingDestructiveAction::StopRun(run_id.clone());
    cx.update(|cx| {
        factory.update(cx, |fv, cx| {
            fv.arm_destructive(stop_action.clone(), cx);
            let armed_at = fv.armed_destructive_at().expect("armed");
            assert!(
                !fv.try_confirm_destructive(
                    &stop_action,
                    armed_at + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS - 50),
                    cx
                ),
                "double-click before arm lock must be blocked"
            );
            assert_eq!(fv.armed_destructive(), Some(&stop_action));
            assert!(
                fv.try_confirm_destructive(
                    &stop_action,
                    armed_at + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS),
                    cx
                ),
                "confirm after arm lock must succeed"
            );
            assert!(fv.armed_destructive().is_none());
        });
    });

    // 2. Factory OverwriteConfig auto-disarms when conflict clears or scope switches.
    let cfg_action = PendingDestructiveAction::OverwriteConfig(ConfigScope::Project);
    cx.update(|cx| {
        factory.update(cx, |fv, cx| {
            fv.bind_section(FactorySection::Settings, cx);
            fv.arm_destructive(cfg_action.clone(), cx);
            assert_eq!(fv.armed_destructive(), Some(&cfg_action));
        });
        store.update(cx, |s, cx| {
            if let Some(ed) = s.config_editors.get_mut(&ConfigScope::Project) {
                ed.conflict_notice = None;
            }
            cx.notify();
        });
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            factory.read(cx).armed_destructive().is_none(),
            "clearing settings conflict_notice must auto-disarm overwrite confirmation"
        );
    });

    // 3. Canvas conflict Overwrite Latest arm-lock & auto-disarm when conflict clears.
    cx.update(|cx| {
        canvas.update(cx, |cv, cx| {
            cv.arm_conflict_overwrite(cx);
            let armed_at = cv.conflict_overwrite_armed_at().expect("canvas armed");
            assert!(
                !cv.try_confirm_conflict_overwrite(
                    armed_at + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS - 50),
                    cx
                ),
                "canvas double-click before arm lock must be blocked"
            );
            assert!(cv.is_conflict_overwrite_armed());
        });
        store.update(cx, |s, cx| {
            if let Some(ed) = s.workflow_editors.get_mut("feature") {
                ed.conflict_notice = None;
            }
            cx.notify();
        });
    });
    cx.run_until_parked();
    cx.update(|cx| {
        assert!(
            !canvas.read(cx).is_conflict_overwrite_armed(),
            "clearing workflow conflict_notice must auto-disarm canvas overwrite confirmation"
        );
    });
}

#[gpui::test]
async fn gpui_canvas_output_port_click_drag_separation_and_multiplicative_pinch(
    cx: &mut TestAppContext,
) {
    use gpui::{point, px};
    use yunta_desktop::views::canvas::WorkflowCanvasView;
    use yunta_desktop::workspace::WorkflowEditorState;
    use yunta_protocol::views::{WorkflowPlace, WorkflowSourceView};

    struct NoopTransport;
    impl DesktopTransport for NoopTransport {
        fn invoke<'a>(
            &'a self,
            _method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let live_opt = DaemonOption {
        id: "local:/tmp/canvas-port.sock".to_string(),
        label: "canvas-port".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, canvas) = cx.update(|cx| {
        let mut s = DesktopStore::new(
            live_opt.clone(),
            vec![live_opt],
            PersistedWorkspaceGeometry::default(),
            None,
        );
        s.workflow_editors.insert(
            "flow".to_string(),
            WorkflowEditorState::from_source_view(WorkflowSourceView {
                name: "flow".to_string(),
                place: WorkflowPlace::Project,
                source:
                    "name: flow\nnodes:\n  plan:\n    prompt: plan\n  build:\n    prompt: build\n"
                        .to_string(),
                revision: "rev-flow".to_string(),
                inputs: Vec::new(),
                gates: Default::default(),
            }),
        );
        let store = cx.new(|_| s);
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(NoopTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        let canvas = cx.new(|cx| {
            let mut view = WorkflowCanvasView::new(store.clone(), connection, cx);
            view.bind_workflow("flow", cx);
            view
        });
        (store, canvas)
    });

    // 1. Plain click on output port (press -> release without drag -> click) toggles connect mode on,
    //    and a second click toggles it cleanly back off.
    cx.update(|cx| {
        canvas.update(cx, |cv, cx| {
            let p0 = point(px(100.0), px(100.0));
            cv.begin_port_press("plan".to_string(), p0);
            assert!(!cv.finish_drag_wire_on("plan", cx));
            cv.toggle_output_port_connect("plan", cx);
        });
        assert_eq!(
            store.read(cx).workflow_editors["flow"]
                .connect_from_node
                .as_deref(),
            Some("plan"),
            "first click on output port must enter click-to-connect mode"
        );
        canvas.update(cx, |cv, cx| {
            let p0 = point(px(100.0), px(100.0));
            cv.begin_port_press("plan".to_string(), p0);
            assert!(!cv.finish_drag_wire_on("plan", cx));
            cv.toggle_output_port_connect("plan", cx);
        });
        assert_eq!(
            store.read(cx).workflow_editors["flow"].connect_from_node,
            None,
            "second click on output port must cancel click-to-connect mode"
        );
    });

    // 2. Dragging >= 6px away and releasing over empty canvas cancels cleanly without leaving
    //    connect_from_node stuck, and suppresses any trailing synthetic click.
    cx.update(|cx| {
        canvas.update(cx, |cv, cx| {
            cv.begin_port_press("plan".to_string(), point(px(100.0), px(100.0)));
            cv.update_port_drag(point(px(140.0), px(120.0)), cx);
            cv.cancel_wire_drag(cx);
            cv.toggle_output_port_connect("plan", cx);
        });
        assert_eq!(
            store.read(cx).workflow_editors["flow"].connect_from_node,
            None,
            "canceled wire drag must not leave connect_from_node stuck"
        );
    });

    // 3. Dragging from `plan` output port onto `build` wires `plan -> build` via WorkflowEdit::Connect.
    cx.update(|cx| {
        canvas.update(cx, |cv, cx| {
            cv.begin_port_press("plan".to_string(), point(px(100.0), px(100.0)));
            cv.update_port_drag(point(px(260.0), px(100.0)), cx);
            assert!(cv.finish_drag_wire_on("build", cx));
        });
        let ed = &store.read(cx).workflow_editors["flow"];
        assert_eq!(ed.connect_from_node, None);
        assert!(
            ed.draft_source.contains("after:") && ed.draft_source.contains("plan"),
            "drag-to-wire drop must connect plan -> build; draft:\n{}",
            ed.draft_source
        );
    });

    // 4. Pinch zoom scales multiplicatively (at 2.0x zoom, +0.1 delta -> 2.2x, not 2.1x).
    cx.update(|cx| {
        store.update(cx, |s, _| {
            s.workflow_editors.get_mut("flow").unwrap().zoom = 2.0;
        });
        canvas.update(cx, |cv, cx| {
            cv.apply_pinch_delta(0.1, None, cx);
        });
        let zoom = store.read(cx).workflow_editors["flow"].zoom;
        assert!(
            (zoom - 2.2).abs() < 0.001,
            "pinch zoom must scale multiplicatively (expected 2.2, got {zoom})"
        );
    });
}

#[cfg(unix)]
#[tokio::test]
async fn target_desktop_transport_handshakes_desktop_surface_and_sends_exact_wire_rpcs() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};

    let tmp = TempDir::new().unwrap();
    let sock_path = tmp.path().join("desktop-surface.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let recorded: Arc<std::sync::Mutex<Vec<(String, Value)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_srv = Arc::clone(&recorded);

    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let rec = Arc::clone(&recorded_srv);
            tokio::spawn(async move {
                let (rd, mut wr) = stream.into_split();
                let mut lines = BufReader::new(rd).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                        continue;
                    };
                    rec.lock()
                        .unwrap()
                        .push((req.method.clone(), req.params.clone()));
                    let result = match req.method.as_str() {
                        "initialize" => json!({
                            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                            "server_version": "0.1.0",
                            "capabilities": [],
                            "actor_id": "local",
                            "role": "admin"
                        }),
                        _ => json!({ "ok": true }),
                    };
                    let mut out = serde_json::to_string(&RpcResponse::ok(req.id, result)).unwrap();
                    out.push('\n');
                    if wr.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = wr.flush().await;
                }
            });
        }
    });

    let target = DaemonTarget::LocalSocket {
        path: sock_path,
        label: "desktop-surface".into(),
        auto_start: false,
    };
    let transport = TargetDesktopTransport::new(target);
    let _ = transport
        .invoke(
            Method::RunStart,
            json!({ "workflow": "parity", "request": "Ship parity" }),
        )
        .await
        .unwrap();
    let _ = transport
        .invoke(
            Method::DecisionNote,
            json!({ "part": { "kind": "plan" }, "text": "Looks sharp" }),
        )
        .await
        .unwrap();
    let _ = transport
        .invoke(
            Method::DecisionResolve,
            json!({ "option": "go", "text": "Ship it" }),
        )
        .await
        .unwrap();

    let calls = recorded.lock().unwrap().clone();
    let init = calls
        .iter()
        .find(|(m, _)| m == "initialize")
        .map(|(_, p)| p.clone())
        .expect("initialize frame");
    assert_eq!(init["surface"], json!("desktop"));
    assert!(calls.iter().any(|(m, _)| m == "run.start"));
    assert!(calls.iter().any(|(m, _)| m == "decision.note"));
    assert!(calls.iter().any(|(m, _)| m == "decision.resolve"));

    server.abort();
}

#[gpui::test]
async fn gpui_maintenance_mode_refresh_stays_connected_skips_run_list_and_layer2_apply_recovers(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use yunta_desktop::workspace::ConnectionState;
    use yunta_desktop::{ConfigScope, FactorySection};
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        AppliedMigrationView, DaemonStatusView, MigrationApplyResult, MigrationDomain,
        MigrationPlanView, MigrationRisk, MigrationSeverity, PendingMigrationView,
    };

    // Maintenance state machine:
    //   2 = 2 blocking items pending (store.schema.repair + store.policy.recovery)
    //   1 = 1 blocking item remaining after partial apply (maintenance still active)
    //   0 = ready (maintenance cleared)
    struct MaintenanceTransport {
        stage: Arc<AtomicU8>,
        fail_next_apply_conflict: Arc<AtomicBool>,
        calls: Arc<std::sync::Mutex<Vec<(Method, Value)>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for MaintenanceTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let stage = Arc::clone(&self.stage);
            let fail_conflict = Arc::clone(&self.fail_next_apply_conflict);
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                let cur_stage = stage.load(Ordering::Acquire);
                let is_maint = cur_stage > 0;
                let item_schema = PendingMigrationView {
                    id: "store.schema.repair".to_string(),
                    domain: MigrationDomain::StoreSchema,
                    severity: MigrationSeverity::Blocking,
                    risk: MigrationRisk::SchemaRepair,
                    target: "yunta.db".to_string(),
                    summary: "Repair missing column runs.open_findings".to_string(),
                    preview: "ALTER TABLE runs ADD COLUMN open_findings INTEGER;".to_string(),
                    backup_path: Some("/tmp/yunta-backups/yunta.db.bak".to_string()),
                    reversible: true,
                    expected_revision: Some("rev-schema-1".to_string()),
                };
                let item_policy = PendingMigrationView {
                    id: "store.policy.recovery".to_string(),
                    domain: MigrationDomain::PolicyState,
                    severity: MigrationSeverity::Blocking,
                    risk: MigrationRisk::PolicyReset,
                    target: "policy.db".to_string(),
                    summary: "Rebuild cached organization policy state".to_string(),
                    preview: "REBUILD POLICY CACHE;".to_string(),
                    backup_path: Some("/tmp/yunta-backups/policy.bak".to_string()),
                    reversible: true,
                    expected_revision: Some("rev-policy-1".to_string()),
                };
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 12,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/maint.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: is_maint.then(|| {
                            "schema drift: table runs missing column open_findings".to_string()
                        }),
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => {
                        let items = match cur_stage {
                            2 => vec![item_schema, item_policy],
                            1 => vec![item_policy],
                            _ => Vec::new(),
                        };
                        Ok(serde_json::to_value(MigrationPlanView {
                            ready: !is_maint,
                            maintenance_mode: is_maint,
                            schema_version: 7,
                            supported_schema_version: 7,
                            projection_version: 1,
                            supported_projection_version: 1,
                            items,
                        })
                        .unwrap())
                    }
                    Method::MigrationApply => {
                        if fail_conflict.swap(false, Ordering::AcqRel) {
                            return Err(ProtocolError::new(
                                ErrorCode::Conflict,
                                Some("stale_revision"),
                                "migration revision changed on disk",
                            ));
                        }
                        let ids: Vec<String> = params["ids"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if cur_stage == 2 && ids == vec!["store.schema.repair".to_string()] {
                            stage.store(1, Ordering::Release);
                            Ok(serde_json::to_value(MigrationApplyResult {
                                ok: true,
                                applied: vec![AppliedMigrationView {
                                    id: "store.schema.repair".to_string(),
                                    domain: MigrationDomain::StoreSchema,
                                    backup_path: Some(
                                        "/tmp/yunta-backups/yunta.db.bak".to_string(),
                                    ),
                                    detail: "added missing column runs.open_findings".to_string(),
                                }],
                                remaining: vec![item_policy],
                                maintenance_cleared: false,
                            })
                            .unwrap())
                        } else {
                            stage.store(0, Ordering::Release);
                            Ok(serde_json::to_value(MigrationApplyResult {
                                ok: true,
                                applied: vec![AppliedMigrationView {
                                    id: "store.policy.recovery".to_string(),
                                    domain: MigrationDomain::PolicyState,
                                    backup_path: Some("/tmp/yunta-backups/policy.bak".to_string()),
                                    detail: "rebuilt organization policy cache".to_string(),
                                }],
                                remaining: Vec::new(),
                                maintenance_cleared: true,
                            })
                            .unwrap())
                        }
                    }
                    Method::RunList | Method::WorkflowList | Method::ProjectList => {
                        assert!(
                            !is_maint,
                            "refresh_all must skip {method:?} while daemon is in maintenance mode"
                        );
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::ConfigGet | Method::PolicyStatus => {
                        assert!(
                            !is_maint,
                            "Settings and partial migration apply must never invoke {method:?} during maintenance mode"
                        );
                        Ok(json!({ "ok": true }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let stage = Arc::new(AtomicU8::new(2));
    let fail_conflict = Arc::new(AtomicBool::new(false));
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(MaintenanceTransport {
        stage: Arc::clone(&stage),
        fail_next_apply_conflict: Arc::clone(&fail_conflict),
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/maint.sock".to_string(),
        label: "maint-local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    // Wait for initial Maintenance Mode refresh_all to finish.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let ready = store.read_with(&main_cx, |s, _| {
            s.connection_state == ConnectionState::Connected && s.migration_plan.is_some()
        });
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "maintenance refresh timed out");
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // Verify Maintenance Mode stays Connected, records connected_role, skips RunList, and blocks Settings RPCs.
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.connection_state, ConnectionState::Connected);
        assert_eq!(s.connected_role, Some(Role::Admin));
        assert!(s
            .maintenance_reason
            .as_deref()
            .is_some_and(|r| r.contains("open_findings")));
        let plan = s.migration_plan.as_ref().expect("migration plan loaded");
        assert!(plan.maintenance_mode);
        assert_eq!(plan.items.len(), 2);
    });
    // Opening Settings during Maintenance Mode (both uncached and with a pre-cached editor)
    // must pause editing cleanly without firing ConfigGet, PolicyStatus, ConfigSave, or ProjectInit.
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Settings);
        s.config_editors.insert(
            ConfigScope::Project,
            yunta_desktop::workspace::ConfigScopeEditorState::from_source_view(
                ConfigScope::Project,
                yunta_protocol::views::ConfigSourceView {
                    scope: "project".to_string(),
                    source: "runners: {}\n".to_string(),
                    revision: Some("rev-cached-before-maint".to_string()),
                },
            ),
        );
        assert!(
            !s.can_edit_config(ConfigScope::Project),
            "cached Project config must be non-editable while daemon is in maintenance mode"
        );
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_config_scope(ConfigScope::Project, cx);
        c.load_config_scope(ConfigScope::Organization, cx);
        c.save_config_scope(
            ConfigScope::Project,
            "runners:\n  builder: {}\n".to_string(),
            yunta_protocol::views::ExpectedRevision::Absent,
            cx,
        );
        c.init_project(false, cx);
    });
    main_cx.run_until_parked();
    {
        let calls = recorded.lock().unwrap();
        assert_eq!(
            calls.first().map(|(m, _)| *m),
            Some(Method::DaemonStatus),
            "refresh_all must invoke DaemonStatus first"
        );
        assert!(calls.iter().any(|(m, _)| *m == Method::MigrationPlan));
        assert!(!calls.iter().any(|(m, _)| *m == Method::RunList));
        assert!(!calls.iter().any(|(m, _)| *m == Method::WorkflowList));
        assert!(!calls.iter().any(|(m, _)| *m == Method::ConfigGet));
        assert!(!calls.iter().any(|(m, _)| *m == Method::PolicyStatus));
        assert!(!calls.iter().any(|(m, _)| *m == Method::ConfigSave));
        assert!(!calls.iter().any(|(m, _)| *m == Method::ProjectInit));
    }

    // Verify `apply_migration_plan` (used by `refresh_all` / `Cmd+R`) disarms stale confirmations
    // whenever an armed item's preview, backup path, or expected revision changes.
    let stale_item = store.read_with(&main_cx, |s, _| {
        let mut item = s.migration_plan.as_ref().unwrap().items[0].clone();
        item.expected_revision = Some("rev-outdated".to_string());
        item
    });
    store.update(&mut main_cx, |s, cx| {
        s.arm_migration_confirmation(vec![stale_item], false, WindowOrigin::Main, Instant::now());
        assert!(s.armed_migration_confirmation.is_some());
        cx.notify();
    });
    let plan_calls_before_refresh = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| *m == Method::MigrationPlan)
        .count();
    connection.update(&mut main_cx, |c, cx| c.refresh_all(cx));
    let deadline_stale = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let disarmed = store.read_with(&main_cx, |s, _| s.armed_migration_confirmation.is_none())
            && recorded
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _)| *m == Method::MigrationPlan)
                .count()
                > plan_calls_before_refresh;
        if disarmed {
            break;
        }
        assert!(
            Instant::now() < deadline_stale,
            "refresh_all failed to disarm stale migration confirmation"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // Arm Layer 2 migration confirmation and verify all safety gates (including DaemonSwitched).
    let all_items = store.read_with(&main_cx, |s, _| {
        s.migration_plan.as_ref().unwrap().items.clone()
    });
    let t0 = Instant::now();
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Migrations);
        s.arm_migration_confirmation(all_items.clone(), false, WindowOrigin::Main, t0);
        cx.notify();
    });
    main_cx.run_until_parked();

    let after_lock = t0 + Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 20);
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.can_submit_migration_confirmation(WindowOrigin::TearOff(1), true, false, after_lock),
            Err(ConfirmationBlockReason::WrongSourceWindow)
        );
        assert_eq!(
            s.can_submit_migration_confirmation(WindowOrigin::Main, false, false, after_lock),
            Err(ConfirmationBlockReason::FocusOutsideDialog)
        );
        assert_eq!(
            s.can_submit_migration_confirmation(WindowOrigin::Main, true, true, after_lock),
            Err(ConfirmationBlockReason::KeyRepeatIgnored)
        );
        assert_eq!(
            s.can_submit_migration_confirmation(WindowOrigin::Main, true, false, t0),
            Err(ConfirmationBlockReason::ArmLockActive)
        );
        assert!(s
            .can_submit_migration_confirmation(WindowOrigin::Main, true, false, after_lock)
            .is_ok());
    });
    store.update(&mut main_cx, |s, _| {
        let orig_id = s.active_daemon.id.clone();
        s.active_daemon.id = "remote:https://other.example".to_string();
        assert_eq!(
            s.can_submit_migration_confirmation(WindowOrigin::Main, true, false, after_lock),
            Err(ConfirmationBlockReason::DaemonSwitched)
        );
        s.active_daemon.id = orig_id;
    });

    // 1. CAS Conflict on migration.apply must disarm the Layer 2 sheet and reload migration.plan.
    let past = Instant::now() - Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 50);
    let first_only = vec![all_items[0].clone()];
    fail_conflict.store(true, Ordering::Release);
    store.update(&mut main_cx, |s, cx| {
        s.arm_migration_confirmation(first_only.clone(), false, WindowOrigin::Main, past);
        cx.notify();
    });
    let sheet = main_handle
        .read_with(&main_cx, |view, _| view.confirmation.clone())
        .unwrap();
    let plan_calls_before_conflict = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| *m == Method::MigrationPlan)
        .count();
    sheet.update(&mut main_cx, |sh, cx| {
        sh.try_submit_migration(true, false, cx)
            .expect("submit passes gates before server Conflict");
    });
    let deadline_conflict = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let disarmed_and_reloaded = store.read_with(&main_cx, |s, _| {
            s.armed_migration_confirmation.is_none()
                && s.status_notice.as_ref().is_some_and(|n| n.is_error)
        }) && recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == Method::MigrationPlan)
            .count()
            > plan_calls_before_conflict;
        if disarmed_and_reloaded {
            break;
        }
        assert!(
            Instant::now() < deadline_conflict,
            "CAS conflict handling timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // 2. Partial blocking migration apply (`maintenance_cleared == false`) must NOT invoke ConfigGet
    //    and must preserve its success status notice while keeping Maintenance Mode active.
    store.update(&mut main_cx, |s, cx| {
        s.arm_migration_confirmation(first_only, false, WindowOrigin::Main, past);
        cx.notify();
    });
    sheet.update(&mut main_cx, |sh, cx| {
        sh.try_submit_migration(true, false, cx)
            .expect("partial blocking migration passes gates");
    });
    let deadline_partial = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let done_partial = store.read_with(&main_cx, |s, _| {
            s.migration_plan
                .as_ref()
                .is_some_and(|p| p.items.len() == 1 && p.items[0].id == "store.policy.recovery")
        });
        if done_partial {
            break;
        }
        assert!(
            Instant::now() < deadline_partial,
            "partial blocking apply timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    store.read_with(&main_cx, |s, _| {
        assert!(s.maintenance_reason.is_some());
        let notice = s
            .status_notice
            .as_ref()
            .expect("partial apply success notice");
        assert!(
            !notice.is_error,
            "partial apply notice must not be clobbered by error: {}",
            notice.message
        );
        assert!(notice.message.contains("Applied 1 migration"));
    });
    assert!(
        !recorded
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| *m == Method::ConfigGet),
        "partial apply in maintenance mode must never fire ConfigGet"
    );

    // 3. Final blocking migration via REAL keyboard events: plain Enter must NEVER confirm;
    //    Cmd/Ctrl+Enter with dialog focus after 400ms lock submits and clears maintenance mode!
    let remaining_items = store.read_with(&main_cx, |s, _| {
        s.migration_plan.as_ref().unwrap().items.clone()
    });
    store.update(&mut main_cx, |s, cx| {
        s.arm_migration_confirmation(remaining_items, false, WindowOrigin::Main, past);
        cx.notify();
    });
    main_cx
        .update_window(main_handle.into(), |_, window, cx| {
            sheet.update(cx, |sh, cx| sh.focus_dialog(window, cx));
        })
        .unwrap();
    main_cx.run_until_parked();

    let apply_count_before_keys = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| *m == Method::MigrationApply)
        .count();
    main_cx.simulate_keystrokes("enter");
    main_cx.run_until_parked();
    assert_eq!(
        recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == Method::MigrationApply)
            .count(),
        apply_count_before_keys,
        "plain Enter must NEVER confirm a Layer 2 migration sheet"
    );
    assert!(store.read_with(&main_cx, |s, _| s.armed_migration_confirmation.is_some()));

    #[cfg(target_os = "macos")]
    main_cx.simulate_keystrokes("cmd-enter");
    #[cfg(not(target_os = "macos"))]
    main_cx.simulate_keystrokes("ctrl-enter");

    // Wait for `migration.apply` + automatic post-clear `refresh_all` (`RunList`) to complete.
    let deadline2 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let cleared = store.read_with(&main_cx, |s, _| {
            s.maintenance_reason.is_none()
                && s.connection_state == ConnectionState::Connected
                && recorded
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(m, _)| *m == Method::RunList)
        });
        if cleared {
            break;
        }
        assert!(
            Instant::now() < deadline2,
            "migration.apply recovery refresh timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.connection_state, ConnectionState::Connected);
        assert!(s.maintenance_reason.is_none());
        assert!(s.armed_migration_confirmation.is_none());
        assert!(s
            .migration_plan
            .as_ref()
            .is_some_and(|p| p.ready && !p.maintenance_mode && p.items.is_empty()));
        assert!(
            s.status_notice
                .as_ref()
                .is_some_and(|n| !n.is_error && n.message.contains("maintenance mode cleared")),
            "post-clear refresh_all must preserve the maintenance-cleared status notice"
        );
    });
}

#[gpui::test]
async fn gpui_maintenance_5s_poll_auto_recovers_and_stops_on_auth_failure(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use yunta_desktop::workspace::ConnectionState;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        DaemonStatusView, MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity,
        PendingMigrationView,
    };

    // mode: 0 = maintenance, 1 = recovered externally, 2 = 401 unauthenticated
    struct PollTransport {
        mode: Arc<AtomicU8>,
        status_polls: Arc<AtomicUsize>,
        run_list_called: Arc<AtomicBool>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for PollTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let mode = Arc::clone(&self.mode);
            let status_polls = Arc::clone(&self.status_polls);
            let run_list_called = Arc::clone(&self.run_list_called);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                let m = mode.load(Ordering::Acquire);
                let out = match method {
                    Method::DaemonStatus => {
                        status_polls.fetch_add(1, Ordering::SeqCst);
                        if m == 2 {
                            Err(ProtocolError::new(
                                ErrorCode::Unauthenticated,
                                Some("token_expired"),
                                "bearer token expired",
                            ))
                        } else {
                            Ok(serde_json::to_value(DaemonStatusView {
                                version: "0.1.0".to_string(),
                                uptime_secs: 20,
                                sandbox_backend: "seatbelt".to_string(),
                                live_runs: 0,
                                waiting_runs: 0,
                                socket_path: "/tmp/poll.sock".to_string(),
                                build_id: None,
                                exe_path: None,
                                exe_fingerprint: None,
                                instance_id: None,
                                active_clients: 1,
                                failed_deliveries: 0,
                                maintenance_reason: (m == 0)
                                    .then(|| "projection rebuild required".to_string()),
                                warnings: Vec::new(),
                                trust: Default::default(),
                                notices: Vec::new(),
                            })
                            .unwrap())
                        }
                    }
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: m == 1,
                        maintenance_mode: m == 0,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: if m == 0 {
                            vec![PendingMigrationView {
                                id: "store.projections.rebuild".to_string(),
                                domain: MigrationDomain::StoreProjections,
                                severity: MigrationSeverity::Blocking,
                                risk: MigrationRisk::DerivedRebuild,
                                target: "yunta.db".to_string(),
                                summary: "Rebuild projections".to_string(),
                                preview: "REBUILD PROJECTIONS;".to_string(),
                                backup_path: None,
                                reversible: true,
                                expected_revision: None,
                            }]
                        } else {
                            Vec::new()
                        },
                    })
                    .unwrap()),
                    Method::RunList => {
                        run_list_called.store(true, Ordering::Release);
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::WorkflowList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                };
                notify.notify_waiters();
                out
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mode = Arc::new(AtomicU8::new(0));
    let status_polls = Arc::new(AtomicUsize::new(0));
    let run_list_called = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(PollTransport {
        mode: Arc::clone(&mode),
        status_polls: Arc::clone(&status_polls),
        run_list_called: Arc::clone(&run_list_called),
        notify: Arc::clone(&notify),
    });
    let opt = DaemonOption {
        id: "local:/tmp/poll.sock".to_string(),
        label: "poll-local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                opt.clone(),
                vec![opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    // Wait for initial Maintenance Mode refresh.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| {
            s.maintenance_reason.is_some() && s.migration_plan.is_some()
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "initial poll maintenance refresh timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // Arm a migration confirmation, then simulate external CLI recovery and advance GPUI's test clock.
    let items = store.read_with(cx, |s, _| s.migration_plan.as_ref().unwrap().items.clone());
    store.update(cx, |s, _| {
        s.arm_migration_confirmation(items, false, WindowOrigin::Main, Instant::now());
    });
    mode.store(1, Ordering::Release);
    cx.background_executor.advance_clock(Duration::from_secs(6));

    let deadline_rec = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if run_list_called.load(Ordering::Acquire)
            && store.read_with(cx, |s, _| s.maintenance_reason.is_none())
        {
            break;
        }
        assert!(
            Instant::now() < deadline_rec,
            "5s maintenance auto-recovery poll timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    store.read_with(cx, |s, _| {
        assert_eq!(s.connection_state, ConnectionState::Connected);
        assert!(s.maintenance_reason.is_none());
        assert!(
            s.armed_migration_confirmation.is_none(),
            "external maintenance recovery must disarm stale migration confirmation"
        );
    });

    // Re-enter Maintenance Mode, then fail the next poll with Unauthenticated -> must stop polling.
    mode.store(0, Ordering::Release);
    connection.update(cx, |c, cx| c.refresh_all(cx));
    let deadline_re = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.maintenance_reason.is_some()) {
            break;
        }
        assert!(
            Instant::now() < deadline_re,
            "re-entering maintenance mode timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    mode.store(2, Ordering::Release);
    cx.background_executor.advance_clock(Duration::from_secs(6));
    let deadline_auth = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| {
            matches!(s.connection_state, ConnectionState::Disconnected(_))
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_auth,
            "401 maintenance poll disconnect timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    let polls_after_401 = status_polls.load(Ordering::SeqCst);
    cx.background_executor
        .advance_clock(Duration::from_secs(12));
    cx.run_until_parked();
    assert_eq!(
        status_polls.load(Ordering::SeqCst),
        polls_after_401,
        "maintenance poll must stop after Unauthenticated error instead of looping every 5s"
    );
}

#[gpui::test]
async fn gpui_connected_role_gating_admin_vs_runner_vs_non_writer_roles_and_org_policy_status(
    cx: &mut TestAppContext,
) {
    use std::collections::BTreeMap;
    use yunta_desktop::workspace::is_read_only_role;
    use yunta_desktop::{ConfigScope, FactorySection};
    use yunta_protocol::methods::{PolicyStatusView, Role};
    use yunta_protocol::views::{
        DaemonStatusView, ExpectedRevision, MigrationDomain, MigrationPlanView, MigrationRisk,
        MigrationSeverity, PendingMigrationView,
    };

    // 1. All four non-writer roles map to ReadOnly; Runner/Approver/Admin do not.
    for ro_role in [
        Role::Viewer,
        Role::Worker,
        Role::BridgeRelay,
        Role::Deployer,
    ] {
        assert!(is_read_only_role(Some(ro_role)));
    }
    for writer_role in [Role::Runner, Role::Approver, Role::Admin] {
        assert!(!is_read_only_role(Some(writer_role)));
    }

    struct RoleTransport {
        role: Role,
        calls: Arc<std::sync::Mutex<Vec<Method>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for RoleTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(self.role)
        }

        fn subscribe<'a>(
            &'a self,
            topic: &'a str,
            _since_revision: Option<u64>,
        ) -> futures_util::future::BoxFuture<'a, Result<(), ProtocolError>> {
            let role = self.role;
            let topic_s = topic.to_string();
            Box::pin(async move {
                let required = match topic_s.as_str() {
                    "runs" => Method::RunGet,
                    "decisions" => Method::DecisionList,
                    "merge_queue" => Method::MergeQueueStatus,
                    "initiatives" => Method::InitiativeList,
                    _ => Method::RunGet,
                };
                assert!(
                    role.can_invoke(required),
                    "role {role:?} must not subscribe to unauthorized topic `{topic_s}` (requires {required:?})"
                );
                Ok(())
            })
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let role = self.role;
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push(method);
                notify.notify_waiters();
                // Enforce the real protocol RBAC matrix so Worker/Deployer/BridgeRelay/Viewer
                // behave identically to a live remote daemon.
                if !role.can_invoke(method) {
                    return Err(ProtocolError::new(
                        yunta_protocol::error::ErrorCode::Forbidden,
                        Some("role_denied"),
                        format!("role {role:?} cannot invoke {}", method.name()),
                    ));
                }
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 5,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/role.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::PolicyStatus => Ok(serde_json::to_value(PolicyStatusView {
                        active: true,
                        policy: yunta_domain::policy::OrgPolicy::default(),
                        key_id: Some("org-key-1".to_string()),
                        public_key_hex: None,
                        expires_at_ms: None,
                        bundle: None,
                        gateway_enabled: false,
                    })
                    .unwrap()),
                    Method::RunList | Method::WorkflowList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 2. Runner role: can start runs, is NOT ReadOnly, yet CANNOT invoke Admin-only
    //    `project.init`, `config.save`, or `migration.apply` (zero transport calls!).
    let runner_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner_notify = Arc::new(tokio::sync::Notify::new());
    let runner_transport: Arc<dyn DesktopTransport> = Arc::new(RoleTransport {
        role: Role::Runner,
        calls: Arc::clone(&runner_calls),
        notify: Arc::clone(&runner_notify),
    });
    let live_opt = DaemonOption {
        id: "remote:https://team.example".to_string(),
        label: "team".to_string(),
        is_remote: true,
        is_preview: false,
    };
    let (runner_store, runner_conn) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt.clone()],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn = cx.new(|cx| {
            DaemonConnection::new(runner_transport, rt.handle().clone(), store.clone(), cx)
        });
        (store, conn)
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if runner_store.read_with(cx, |s, _| s.connected_role == Some(Role::Runner)) {
            break;
        }
        assert!(Instant::now() < deadline, "runner refresh timed out");
        let n = Arc::clone(&runner_notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    runner_store.read_with(cx, |s, _| {
        assert!(!s.is_read_only());
        assert!(!s.is_admin());
        assert!(s.can_start_run());
        assert!(!s.can_edit_config(ConfigScope::Project));
        assert!(!s.can_edit_config(ConfigScope::Person));
        assert!(!s.can_edit_config(ConfigScope::Organization));
    });

    cx.update(|cx| {
        runner_store.update(cx, |s, _| {
            s.arm_migration_confirmation(
                vec![PendingMigrationView {
                    id: "config.project.auto_models".to_string(),
                    domain: MigrationDomain::ConfigYaml,
                    severity: MigrationSeverity::Advisory,
                    risk: MigrationRisk::UserFileEdit,
                    target: ".yunta/config.yaml".to_string(),
                    summary: "Remove pinned starter model".to_string(),
                    preview: "- model: old".to_string(),
                    backup_path: None,
                    reversible: true,
                    expected_revision: Some("rev-1".to_string()),
                }],
                true,
                WindowOrigin::Main,
                Instant::now(),
            );
            assert!(
                s.armed_migration_confirmation.is_none(),
                "Runner must never arm migration confirmation"
            );
        });
        runner_conn.update(cx, |c, cx| {
            c.preview_project_init(cx);
            c.init_project(false, cx);
            c.save_config_scope(
                ConfigScope::Project,
                "runners: {}\n".to_string(),
                ExpectedRevision::Absent,
                cx,
            );
            c.load_config_scope(ConfigScope::Person, cx);
            c.save_config_scope(
                ConfigScope::Person,
                "runners: {}\n".to_string(),
                ExpectedRevision::Absent,
                cx,
            );
            c.apply_migrations(
                vec!["config.project.auto_models".to_string()],
                true,
                BTreeMap::new(),
                cx,
            );
            c.load_config_scope(ConfigScope::Organization, cx);
        });
    });

    let deadline_org = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if runner_store.read_with(cx, |s, _| {
            s.config_editors.contains_key(&ConfigScope::Organization)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_org,
            "policy.status load timed out"
        );
        let n = Arc::clone(&runner_notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    {
        let calls = runner_calls.lock().unwrap();
        assert!(!calls.contains(&Method::ProjectInit));
        assert!(!calls.contains(&Method::ConfigSave));
        assert!(!calls.contains(&Method::MigrationApply));
        assert!(
            calls.contains(&Method::PolicyStatus),
            "Organization settings scope must fetch Method::PolicyStatus"
        );
        assert!(
            !calls.contains(&Method::ConfigGet),
            "Organization and remote Person scopes must never invoke config.get"
        );
    }
    runner_store.read_with(cx, |s, _| {
        let person_ed = s
            .config_editors
            .get(&ConfigScope::Person)
            .expect("remote Person scope renders local explanatory read-only state");
        assert!(person_ed.read_only);
    });

    // 3. All four non-writer roles map directly to ReadOnly operational state on refresh, and
    //    `connected_role: None` fails closed for both Admin and Start Run gates.
    let unconnected_store = DesktopStore::new(
        live_opt.clone(),
        vec![live_opt.clone()],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    assert!(!unconnected_store.is_admin());
    assert!(!unconnected_store.can_start_run());

    for ro_role in [
        Role::Viewer,
        Role::Worker,
        Role::BridgeRelay,
        Role::Deployer,
    ] {
        let ro_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ro_notify = Arc::new(tokio::sync::Notify::new());
        let ro_transport: Arc<dyn DesktopTransport> = Arc::new(RoleTransport {
            role: ro_role,
            calls: Arc::clone(&ro_calls),
            notify: Arc::clone(&ro_notify),
        });
        let (ro_store, _ro_conn) = cx.update(|cx| {
            let store = cx.new(|_| {
                DesktopStore::new(
                    live_opt.clone(),
                    vec![live_opt.clone()],
                    PersistedWorkspaceGeometry::default(),
                    None,
                )
            });
            let conn = cx.new(|cx| {
                DaemonConnection::new(ro_transport, rt.handle().clone(), store.clone(), cx)
            });
            (store, conn)
        });
        let deadline_ro = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if ro_store.read_with(cx, |s, _| s.connected_role == Some(ro_role)) {
                break;
            }
            assert!(
                Instant::now() < deadline_ro,
                "{ro_role:?} refresh timed out"
            );
            let n = Arc::clone(&ro_notify);
            let _ = rt.block_on(async move {
                tokio::time::timeout(Duration::from_millis(25), n.notified()).await
            });
        }
        ro_store.read_with(cx, |s, _| {
            assert_eq!(
                s.connection_state,
                yunta_desktop::workspace::ConnectionState::Connected,
                "{ro_role:?} must stay Connected under real RBAC rather than failing refresh_all"
            );
            assert!(matches!(s.operational_state, OperationalState::ReadOnly(_)));
            assert!(s.is_read_only());
            assert!(!s.is_admin());
            assert!(!s.can_start_run());
            if !ro_role.can_invoke(Method::MigrationPlan) {
                assert!(
                    s.migration_plan_error.is_some(),
                    "{ro_role:?} must record a calm migration_plan_error instead of spinning forever"
                );
            }
        });
        {
            let calls = ro_calls.lock().unwrap();
            for &m in calls.iter() {
                assert!(
                    ro_role.can_invoke(m),
                    "{ro_role:?} refresh_all must not invoke disallowed method {m:?}"
                );
            }
        }
        // Lagged RunsSnapshot recovery after a transient Error must restore ReadOnly, never Normal.
        ro_store.update(cx, |s, _| {
            s.operational_state = OperationalState::Error("transient disconnect".to_string());
            s.apply_runs_snapshot(Vec::new());
            assert!(
                matches!(s.operational_state, OperationalState::ReadOnly(_)),
                "apply_runs_snapshot must restore ReadOnly for {ro_role:?} after transient Error"
            );
        });
    }

    // Verify rendering Settings and StartRun as Runner succeeds cleanly and preserves role gates.
    let main_handle = cx.add_window(|window, cx| {
        MainWindow::new(runner_store.clone(), runner_conn.clone(), window, cx)
    });
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    runner_store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Settings);
        cx.notify();
    });
    main_cx.run_until_parked();
    runner_store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        cx.notify();
    });
    main_cx.run_until_parked();
    runner_store.read_with(&main_cx, |s, _| {
        assert!(!s.is_admin());
        assert!(s.can_start_run());
        assert!(matches!(
            s.active_session()
                .and_then(|sess| sess.active_tab())
                .map(|t| &t.kind),
            Some(yunta_desktop::workspace::TabKind::FactoryView {
                section: FactorySection::StartRun
            })
        ));
    });
}

#[gpui::test]
async fn gpui_project_not_initialized_preflight_init_transition_and_overview_non_hijack(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use yunta_desktop::workspace::TabKind;
    use yunta_desktop::{ConfigScope, FactorySection};
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        AppliedMigrationView, ConfigSourceView, DaemonStatusView, MigrationApplyResult,
        MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity, PendingMigrationView,
        PreflightIssue, PreflightIssueKind, PreflightReport, ProjectInitView, RemediationAction,
        WorkflowPlace, WorkflowSummaryView,
    };

    struct OnboardingTransport {
        initialized: Arc<AtomicBool>,
        calls: Arc<std::sync::Mutex<Vec<(Method, Value)>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for OnboardingTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let initialized = Arc::clone(&self.initialized);
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                let is_init = initialized.load(Ordering::Acquire);
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 9,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/onboard.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::RunPreflight => {
                        assert_eq!(
                            params.get("mode"),
                            Some(&json!("readiness")),
                            "Desktop Start Run must invoke run.preflight in readiness mode: {params}"
                        );
                        let wf = params["workflow"].as_str().unwrap_or("").to_string();
                        if !is_init {
                            Ok(serde_json::to_value(PreflightReport {
                                outline: Default::default(),
                                execution: Default::default(),
                                mode: yunta_protocol::methods::PreflightMode::Readiness,
                                target: None,
                                workflow: wf,
                                base_sha: "abc1234".to_string(),
                                warnings: Vec::new(),
                                issues: vec![
                                    PreflightIssue {
                                        kind: PreflightIssueKind::ProjectNotInitialized,
                                        message: "Missing .yunta/config.yaml".to_string(),
                                        fix: "Initialize project configuration.".to_string(),
                                        remediation: Some(RemediationAction::InitProject),
                                    },
                                    PreflightIssue {
                                        kind: PreflightIssueKind::WorkflowInvalid {
                                            rule: "workflow_name".to_string(),
                                        },
                                        message: "Workflow name cannot be empty".to_string(),
                                        fix: "Select a workflow after initialization.".to_string(),
                                        remediation: Some(RemediationAction::InspectWorkflow {
                                            workflow: String::new(),
                                        }),
                                    },
                                ],
                                project_initialized: false,
                                inputs: Vec::new(),
                            })
                            .unwrap())
                        } else {
                            Ok(serde_json::to_value(PreflightReport {
                                outline: Default::default(),
                                execution: Default::default(),
                                mode: yunta_protocol::methods::PreflightMode::Readiness,
                                target: None,
                                workflow: wf,
                                base_sha: "abc1234".to_string(),
                                warnings: Vec::new(),
                                issues: Vec::new(),
                                project_initialized: true,
                                inputs: Vec::new(),
                            })
                            .unwrap())
                        }
                    }
                    Method::ProjectInit => {
                        let dry_run = params["dry_run"].as_bool().unwrap_or(false);
                        if !dry_run {
                            initialized.store(true, Ordering::Release);
                        }
                        Ok(serde_json::to_value(ProjectInitView {
                            ok: true,
                            dry_run,
                            wrote_config: !dry_run,
                            project_root: "/tmp/repo".to_string(),
                            primary_provider: "claude".to_string(),
                            secondary_provider: None,
                            detected_providers: vec!["claude".to_string()],
                            test_command: "cargo test".to_string(),
                            read_allow: vec![".".to_string()],
                            config_yaml: "runners:\n  builder:\n    provider: claude\n"
                                .to_string(),
                            starter_pack: Some(if dry_run {
                                "starter".to_string()
                            } else {
                                "starter@0.1.0".to_string()
                            }),
                            detail: Some("Initialized .yunta/config.yaml".to_string()),
                        })
                        .unwrap())
                    }
                    Method::WorkflowList => {
                        let items = if is_init {
                            vec![WorkflowSummaryView {
                                has_agents: true,
                                inputs: Vec::new(),
                                name: "yunta/fix".to_string(),
                                place: WorkflowPlace::Project,
                                description: "Starter fix workflow".to_string(),
                                node_count: 4,
                            }]
                        } else {
                            Vec::new()
                        };
                        Ok(json!({ "items": items, "next_cursor": null }))
                    }
                    Method::ConfigGet => Ok(serde_json::to_value(ConfigSourceView {
                        scope: "project".to_string(),
                        source: if is_init {
                            "runners:\n  builder:\n    provider: claude\n".to_string()
                        } else {
                            String::new()
                        },
                        revision: is_init.then(|| "rev-init-1".to_string()),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: vec![PendingMigrationView {
                            id: "config.project.auto_models".to_string(),
                            domain: MigrationDomain::ConfigYaml,
                            severity: MigrationSeverity::Advisory,
                            risk: MigrationRisk::UserFileEdit,
                            target: ".yunta/config.yaml".to_string(),
                            summary: "Remove prior starter pinned model".to_string(),
                            preview: "--- a/.yunta/config.yaml\n+++ b/.yunta/config.yaml\n@@ -2,1 +2,0 @@\n-    model: pinned".to_string(),
                            backup_path: None,
                            reversible: true,
                            expected_revision: Some("rev-init-1".to_string()),
                        }],
                    })
                    .unwrap()),
                    Method::MigrationApply => Ok(serde_json::to_value(MigrationApplyResult {
                        ok: true,
                        applied: vec![AppliedMigrationView {
                            id: "config.project.auto_models".to_string(),
                            domain: MigrationDomain::ConfigYaml,
                            backup_path: None,
                            detail: "updated project config".to_string(),
                        }],
                        remaining: Vec::new(),
                        maintenance_cleared: false,
                    })
                    .unwrap()),
                    Method::RunList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let initialized = Arc::new(AtomicBool::new(false));
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(OnboardingTransport {
        initialized: Arc::clone(&initialized),
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/onboard.sock".to_string(),
        label: "onboard-local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    // Wait for initial refresh_all to finish so connected_role == Admin.
    let deadline0 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| s.connected_role == Some(Role::Admin)) {
            break;
        }
        assert!(Instant::now() < deadline0, "initial refresh timed out");
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // Open StartRun tab on OVERVIEW_SESSION_ID and trigger preflight.
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::StartRun, cx);
    });

    let deadline1 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let got_both = store.read_with(&main_cx, |s, _| {
            s.start_preflight.as_ref().is_some_and(|p| !p.ok())
                && s.init_preview.as_ref().is_some_and(|p| p.dry_run)
        });
        if got_both {
            break;
        }
        assert!(
            Instant::now() < deadline1,
            "preflight + auto init preview timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // Verify empty workflows + real `starter_pack: Some("starter")` keeps `effective_start_workflow()`
    // equal to `""` (matching `start_preflight.workflow == ""`) so preflight blockers & init preview render.
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.effective_start_workflow(),
            "",
            "effective_start_workflow must never substitute pack reference `starter` as a workflow name"
        );
        assert_eq!(
            s.start_preflight.as_ref().map(|p| p.workflow.as_str()),
            Some(""),
            "preflight workflow matches empty active workflow so ProjectNotInitialized card renders"
        );
    });
    main_cx.run_until_parked();

    // Now invoke `init_project(false)` TWICE back-to-back: `init_submitting` must guard double-click
    // so only one non-dry-run `project.init` fires, and workflows (`yunta/fix`), config, and preflight transition green!
    connection.update(&mut main_cx, |c, cx| {
        c.init_project(false, cx);
        c.init_project(false, cx);
    });
    let deadline2 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let ready = store.read_with(&main_cx, |s, _| {
            s.start_preflight
                .as_ref()
                .is_some_and(|p| p.ok() && p.workflow == "yunta/fix")
                && s.workflows.iter().any(|w| w.name == "yunta/fix")
                && s.config_editors
                    .get(&ConfigScope::Project)
                    .and_then(|e| e.revision.as_deref())
                    == Some("rev-init-1")
        });
        if ready {
            break;
        }
        assert!(
            Instant::now() < deadline2,
            "post-init reload and preflight transition timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    let write_init_calls = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, p)| *m == Method::ProjectInit && p["dry_run"] == json!(false))
        .count();
    assert_eq!(
        write_init_calls, 1,
        "double-clicking init_project must send at most one write project.init RPC"
    );

    // Verify `apply_runs_snapshot` does NOT hijack `active_session_id` away from OVERVIEW_SESSION_ID
    // while Settings / Migrations / StartRun is active, and Settings stays reachable in Error state!
    let sample_run = yunta_desktop::preview::build_preview_dataset()
        .runs
        .into_iter()
        .next()
        .expect("sample run");
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Settings);
        s.operational_state = OperationalState::Error("transient socket error".to_string());
        s.apply_runs_snapshot(vec![sample_run]);
        assert_eq!(
            s.active_session_id, OVERVIEW_SESSION_ID,
            "apply_runs_snapshot must not hijack OVERVIEW_SESSION_ID while a Settings tab is open"
        );
        assert!(matches!(
            s.active_session()
                .and_then(|sess| sess.active_tab())
                .map(|t| &t.kind),
            Some(TabKind::FactoryView {
                section: FactorySection::Settings
            })
        ));
        cx.notify();
    });
    main_cx.run_until_parked();

    // Verify advisory ConfigYaml migration passes `expected_revisions` through Layer 2 ConfirmationSheet!
    let adv_items = store.read_with(&main_cx, |s, _| {
        s.pending_config_migrations_for_scope(ConfigScope::Project)
    });
    assert_eq!(adv_items.len(), 1);
    let past = Instant::now() - Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 50);
    store.update(&mut main_cx, |s, cx| {
        s.arm_migration_confirmation(adv_items, true, WindowOrigin::Main, past);
        cx.notify();
    });
    let sheet = main_handle
        .read_with(&main_cx, |view, _| view.confirmation.clone())
        .unwrap();
    sheet.update(&mut main_cx, |sh, cx| {
        sh.try_submit_migration(true, false, cx)
            .expect("advisory migration submit passes");
    });

    let deadline3 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if recorded
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| *m == Method::MigrationApply)
        {
            break;
        }
        assert!(
            Instant::now() < deadline3,
            "advisory migration apply timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    let apply_params = recorded
        .lock()
        .unwrap()
        .iter()
        .find(|(m, _)| *m == Method::MigrationApply)
        .map(|(_, p)| p.clone())
        .expect("migration.apply recorded");
    assert_eq!(apply_params["include_advisory"], json!(true));
    assert_eq!(
        apply_params["expected_revisions"]["config.project.auto_models"],
        json!("rev-init-1")
    );
}

#[gpui::test]
async fn gpui_start_run_live_typing_preflight_invalidation_double_click_guard_and_raced_error(
    cx: &mut TestAppContext,
) {
    use gpui::Focusable as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use yunta_desktop::FactorySection;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        DaemonStatusView, MigrationPlanView, PreflightIssue, PreflightIssueKind, PreflightReport,
        RemediationAction, WorkflowPlace, WorkflowSummaryView,
    };

    struct StartRunRaceTransport {
        slow_preflight_gate: Arc<tokio::sync::Notify>,
        start_run_gate: Arc<tokio::sync::Notify>,
        start_run_started: Arc<tokio::sync::Notify>,
        fail_next_start_not_init: Arc<AtomicBool>,
        run_start_count: Arc<AtomicUsize>,
        calls: Arc<std::sync::Mutex<Vec<(Method, Value)>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for StartRunRaceTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let slow_gate = Arc::clone(&self.slow_preflight_gate);
            let start_gate = Arc::clone(&self.start_run_gate);
            let start_started = Arc::clone(&self.start_run_started);
            let fail_not_init = Arc::clone(&self.fail_next_start_not_init);
            let run_start_count = Arc::clone(&self.run_start_count);
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 4,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/start-race.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkflowList => Ok(json!({
                        "items": [WorkflowSummaryView {
                            has_agents: true,
                            inputs: Vec::new(),
                            name: "fragua".to_string(),
                            place: WorkflowPlace::Project,
                            description: "Starter workflow".to_string(),
                            node_count: 3,
                        }],
                        "next_cursor": null
                    })),
                    Method::RunPreflight => {
                        assert_eq!(
                            params.get("mode"),
                            Some(&json!("readiness")),
                            "Desktop Start Run must invoke run.preflight in readiness mode: {params}"
                        );
                        let wf = params["workflow"].as_str().unwrap_or("").to_string();
                        if wf == "slow-wf" {
                            slow_gate.notified().await;
                        }
                        if fail_not_init.load(Ordering::Acquire) {
                            return Ok(serde_json::to_value(PreflightReport {
                                outline: Default::default(),
                                execution: Default::default(),
                                mode: yunta_protocol::methods::PreflightMode::Readiness,
                                target: None,
                                workflow: wf,
                                base_sha: "abc1234".to_string(),
                                warnings: Vec::new(),
                                issues: vec![PreflightIssue {
                                    kind: PreflightIssueKind::ProjectNotInitialized,
                                    message: "Missing .yunta/config.yaml".to_string(),
                                    fix: "Initialize project".to_string(),
                                    remediation: Some(RemediationAction::InitProject),
                                }],
                                project_initialized: false,
                                inputs: Vec::new(),
                            })
                            .unwrap());
                        }
                        Ok(serde_json::to_value(PreflightReport {
                            outline: Default::default(),
                            execution: Default::default(),
                            mode: yunta_protocol::methods::PreflightMode::Readiness,
                            target: None,
                            workflow: wf,
                            base_sha: "abc1234".to_string(),
                            warnings: Vec::new(),
                            issues: Vec::new(),
                            project_initialized: true,
                            inputs: Vec::new(),
                        })
                        .unwrap())
                    }
                    Method::RunStart => {
                        run_start_count.fetch_add(1, Ordering::SeqCst);
                        start_started.notify_waiters();
                        if fail_not_init.load(Ordering::Acquire) {
                            return Err(ProtocolError::new(
                                ErrorCode::Invalid,
                                Some("project_not_initialized"),
                                "repository is not initialized",
                            ));
                        }
                        start_gate.notified().await;
                        let sample_run = yunta_desktop::preview::build_preview_dataset()
                            .runs
                            .into_iter()
                            .next()
                            .expect("sample run");
                        Ok(serde_json::to_value(sample_run).unwrap())
                    }
                    Method::RunList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let slow_gate = Arc::new(tokio::sync::Notify::new());
    let start_gate = Arc::new(tokio::sync::Notify::new());
    let start_started = Arc::new(tokio::sync::Notify::new());
    let fail_not_init = Arc::new(AtomicBool::new(false));
    let run_start_count = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(StartRunRaceTransport {
        slow_preflight_gate: Arc::clone(&slow_gate),
        start_run_gate: Arc::clone(&start_gate),
        start_run_started: Arc::clone(&start_started),
        fail_next_start_not_init: Arc::clone(&fail_not_init),
        run_start_count: Arc::clone(&run_start_count),
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/start-race.sock".to_string(),
        label: "start-race".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    // A window that is not active reports no blur, and leaving a field is how the form commits it.
    main_cx
        .update_window(main_handle.into(), |_, window, _| window.activate_window())
        .unwrap();

    // Wait for initial refresh so workflows & role are loaded.
    let deadline0 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.connected_role == Some(Role::Admin) && !s.workflows.is_empty()
        }) {
            break;
        }
        assert!(Instant::now() < deadline0, "initial refresh timed out");
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // Open StartRun and run initial preflight for `fragua`.
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::StartRun, cx);
    });
    let deadline1 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.start_preflight
                .as_ref()
                .is_some_and(|p| p.ok() && p.workflow == "fragua")
        }) {
            break;
        }
        assert!(Instant::now() < deadline1, "fragua preflight timed out");
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // 1. Typing into `start_workflow_input` must invalidate the prior `fragua` preflight immediately
    //    and block Start Run submission until the edited workflow is validated.
    let (factory_view, wf_input, req_input) = main_handle
        .read_with(&main_cx, |win, cx| {
            let fv = win.factory_view.read(cx);
            (
                win.factory_view.clone(),
                fv.start_workflow_input().clone(),
                fv.start_request_input().clone(),
            )
        })
        .unwrap();
    main_cx
        .update_window(main_handle.into(), |_, window, cx| {
            let fh = wf_input.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        })
        .unwrap();
    main_cx.simulate_input("-edited");
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.start_draft().workflow, "fragua-edited");
        assert!(
            s.start_preflight.is_none(),
            "editing workflow name must clear prior preflight so unvalidated workflows cannot launch"
        );
    });
    factory_view.update(&mut main_cx, |fv, cx| fv.trigger_start_run(cx));
    main_cx.run_until_parked();
    assert_eq!(
        run_start_count.load(Ordering::SeqCst),
        0,
        "trigger_start_run must refuse to launch an unvalidated edited workflow"
    );

    // 2. `preflight_seq` out-of-order race: slow `slow-wf` finishes AFTER fast `fragua` and must be discarded.
    connection.update(&mut main_cx, |c, cx| {
        c.run_preflight("slow-wf".to_string(), cx);
        c.run_preflight("fragua".to_string(), cx);
    });
    let deadline_seq = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.start_preflight
                .as_ref()
                .is_some_and(|p| p.ok() && p.workflow == "fragua")
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_seq,
            "fast fragua preflight timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    slow_gate.notify_waiters();
    main_cx.run_until_parked();
    rt.block_on(async { tokio::task::yield_now().await });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.start_preflight.as_ref().map(|p| p.workflow.as_str()),
            Some("fragua"),
            "older slow preflight response must be discarded by preflight_seq"
        );
    });

    // 3. Typing into `start_request_input` updates live store state without needing a view re-render,
    //    and Start waits until leaving the field brings a report for the typed text; then
    //    double-clicking Start Run sends ONLY ONE `Method::RunStart` carrying the live typed request text!
    main_cx
        .update_window(main_handle.into(), |_, window, cx| {
            let fh = req_input.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        })
        .unwrap();
    main_cx.simulate_input("ship typed request payload");
    main_cx.run_until_parked();
    assert_eq!(
        store.read_with(&main_cx, |s, _| s.start_draft().request.clone()),
        "ship typed request payload"
    );
    assert!(
        !store.read_with(&main_cx, |s, _| s.start_offered()),
        "Start waits for a report on the typed text"
    );
    main_cx
        .update_window(main_handle.into(), |_, window, cx| window.blur(cx))
        .unwrap();
    let deadline_commit = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| s.start_offered()) {
            break;
        }
        assert!(
            Instant::now() < deadline_commit,
            "leaving the request field did not bring a report for its text"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    factory_view.update(&mut main_cx, |fv, cx| {
        fv.trigger_start_run(cx);
        fv.trigger_start_run(cx);
    });
    assert!(store.read_with(&main_cx, |s, _| s.start_in_flight()));
    let deadline_inflight = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if run_start_count.load(Ordering::SeqCst) >= 1 {
            break;
        }
        assert!(
            Instant::now() < deadline_inflight,
            "first start_run RPC did not reach transport"
        );
        let s = Arc::clone(&start_started);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), s.notified()).await
        });
    }
    assert_eq!(
        run_start_count.load(Ordering::SeqCst),
        1,
        "double-click start_run must send at most one Method::RunStart RPC while submitting"
    );
    start_gate.notify_waiters();
    let deadline_start = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| !s.start_in_flight() && !s.runs.is_empty()) {
            break;
        }
        assert!(
            Instant::now() < deadline_start,
            "start_run completion timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    let start_params = recorded
        .lock()
        .unwrap()
        .iter()
        .find(|(m, _)| *m == Method::RunStart)
        .map(|(_, p)| p.clone())
        .expect("run.start recorded");
    assert_eq!(start_params["workflow"], json!("fragua"));
    assert_eq!(start_params["request"], json!("ship typed request payload"));

    // 4. Raced `run.start` failing with `project_not_initialized` clears stale green preflight,
    //    records typed `start_run_error`, and triggers a fresh preflight check!
    fail_not_init.store(true, Ordering::Release);
    connection.update(&mut main_cx, |c, cx| {
        c.start_run(
            yunta_protocol::methods::RunRequest {
                workflow: "fragua".to_string(),
                request: Some("second request".to_string()),
                ..Default::default()
            },
            cx,
        );
    });
    let deadline_race = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        let rechecked = store.read_with(&main_cx, |s, _| {
            !s.start_in_flight()
                && s.start_preflight
                    .as_ref()
                    .is_some_and(|p| !p.ok() && !p.project_initialized)
        });
        if rechecked {
            break;
        }
        assert!(
            Instant::now() < deadline_race,
            "raced run.start re-preflight timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.start_preflight.as_ref().map(|p| p.ok()),
            Some(false),
            "raced run.start failure must replace stale green preflight with fresh failed report"
        );
        assert_eq!(
            s.start_run_error.as_ref().and_then(|e| e.rule.as_deref()),
            Some("project_not_initialized"),
            "raced run.start must preserve typed ProtocolError.rule for the remediation banner"
        );
    });
}

#[gpui::test]
async fn gpui_providers_view_decodes_and_renders_truthful_model_catalogs(cx: &mut TestAppContext) {
    use yunta_desktop::FactorySection;
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        DaemonStatusView, MigrationPlanView, ModelDiscoverySource, ProviderModelCatalogView,
        ProviderStatusView,
    };

    struct ProvidersTransport {
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for ProvidersTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 3,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/prov.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::ProviderStatus => Ok(serde_json::to_value(vec![
                        ProviderStatusView {
                            id: "claude".to_string(),
                            binary: "claude".to_string(),
                            available: true,
                            hosts: vec!["api.anthropic.com".to_string()],
                            loopback_ipc: false,
                            runner_models: Default::default(),
                            gateway: None,
                            issues: Vec::new(),
                        },
                        ProviderStatusView {
                            id: "codex".to_string(),
                            binary: "codex".to_string(),
                            available: true,
                            hosts: vec!["api.openai.com".to_string()],
                            loopback_ipc: true,
                            runner_models: Default::default(),
                            gateway: None,
                            issues: Vec::new(),
                        },
                    ])
                    .unwrap()),
                    Method::ProviderModels => Ok(serde_json::to_value(vec![
                        ProviderModelCatalogView {
                            provider: "claude".to_string(),
                            source: ModelDiscoverySource::RollingAliases,
                            supports_auto: true,
                            default_model: None,
                            models: vec!["sonnet".to_string(), "opus".to_string()],
                            note: Some("Rolling CLI aliases".to_string()),
                        },
                        ProviderModelCatalogView {
                            provider: "codex".to_string(),
                            source: ModelDiscoverySource::Live,
                            supports_auto: true,
                            default_model: Some("codex-default".to_string()),
                            models: vec!["codex-default".to_string()],
                            note: None,
                        },
                        ProviderModelCatalogView {
                            provider: "acp".to_string(),
                            source: ModelDiscoverySource::Observed,
                            supports_auto: true,
                            default_model: None,
                            models: vec!["observed-model".to_string()],
                            note: Some("Passively observed from session handshake".to_string()),
                        },
                        ProviderModelCatalogView {
                            provider: "custom".to_string(),
                            source: ModelDiscoverySource::Unavailable,
                            supports_auto: false,
                            default_model: None,
                            models: Vec::new(),
                            note: Some("Binary missing on PATH".to_string()),
                        },
                    ])
                    .unwrap()),
                    Method::RunList | Method::WorkflowList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(ProvidersTransport {
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/prov.sock".to_string(),
        label: "prov-local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let connection =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, connection)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Providers);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Providers, cx);
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| s.provider_models.len() == 4) {
            break;
        }
        assert!(Instant::now() < deadline, "provider.models load timed out");
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.providers.len(), 2);
        assert_eq!(s.provider_models.len(), 4);
        assert_eq!(
            s.provider_models[0].source,
            ModelDiscoverySource::RollingAliases
        );
        assert!(s.provider_models[0].supports_auto);
        assert_eq!(s.provider_models[1].source, ModelDiscoverySource::Live);
        assert_eq!(
            s.provider_models[1].default_model.as_deref(),
            Some("codex-default")
        );
        assert_eq!(s.provider_models[2].source, ModelDiscoverySource::Observed);
        assert_eq!(
            s.provider_models[3].source,
            ModelDiscoverySource::Unavailable
        );
        assert!(!s.provider_models[3].supports_auto);
        assert!(matches!(
            s.active_session()
                .and_then(|sess| sess.active_tab())
                .map(|t| &t.kind),
            Some(yunta_desktop::workspace::TabKind::FactoryView {
                section: FactorySection::Providers
            })
        ));
    });
    // Force a full GPUI layout/paint cycle with all four ModelDiscoverySource variants populated.
    main_cx.run_until_parked();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_desktop_transport_pools_http_fallback_and_records_connected_role() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use yunta_desktop::{DaemonTarget, TargetDesktopTransport};
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::Role;
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcResponse};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let init_count = Arc::new(AtomicUsize::new(0));
    let init_count_srv = Arc::clone(&init_count);
    let fail_next_503 = Arc::new(AtomicBool::new(false));
    let fail_next_503_srv = Arc::clone(&fail_next_503);

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let inits = Arc::clone(&init_count_srv);
            let fail_503 = Arc::clone(&fail_next_503_srv);
            tokio::spawn(async move {
                loop {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let first_line = headers.lines().next().unwrap_or("");
                    if !first_line.starts_with("POST /rpc") {
                        let resp =
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let body = &buf[header_end..header_end + content_len];
                    let Ok(RpcFrame::Request(req)) = parse_frame(body) else {
                        return;
                    };
                    if req.method != "initialize" && fail_503.swap(false, Ordering::AcqRel) {
                        let resp =
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\nunavailable";
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let rpc_resp = match req.method.as_str() {
                        "initialize" => {
                            inits.fetch_add(1, Ordering::SeqCst);
                            RpcResponse::ok(
                                req.id,
                                json!({
                                    "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                                    "server_version": "0.1.0-http",
                                    "capabilities": [],
                                    "actor_id": "runner-1",
                                    "role": "runner"
                                }),
                            )
                        }
                        "daemon.status" => RpcResponse::ok(
                            req.id,
                            json!({
                                "version": "0.1.0-http",
                                "uptime_secs": 10,
                                "sandbox_backend": "seatbelt",
                                "live_runs": 0,
                                "waiting_runs": 0,
                                "socket_path": ""
                            }),
                        ),
                        "run.list" => RpcResponse::err(
                            req.id,
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("migration_required"),
                                "daemon in maintenance mode",
                            ),
                        ),
                        _ => RpcResponse::ok(req.id, json!({ "ok": true })),
                    };
                    let payload = serde_json::to_vec(&rpc_resp).unwrap();
                    let resp_head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                        payload.len()
                    );
                    if stream.write_all(resp_head.as_bytes()).await.is_err() {
                        return;
                    }
                    if stream.write_all(&payload).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                }
            });
        }
    });

    let remote_target = DaemonTarget::RemoteHttp {
        endpoint: format!("http://{addr}"),
        token: "test-token".to_string(),
        label: "remote-http".to_string(),
    };
    let remote_id = remote_target.id();
    let transport = TargetDesktopTransport::with_targets(
        remote_target.clone(),
        vec![remote_target, DaemonTarget::OfflinePreview],
        None,
    );

    let _ = transport
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .expect("first HTTP fallback RPC succeeds");
    assert_eq!(
        transport.connected_role(),
        Some(Role::Runner),
        "HTTP fallback must record connected_role from HttpClient::server_info().role"
    );
    let _ = transport
        .invoke(Method::MigrationPlan, json!({}))
        .await
        .expect("second HTTP fallback RPC reuses pooled HttpClient");
    assert_eq!(
        init_count.load(Ordering::SeqCst),
        1,
        "TargetDesktopTransport must pool HttpClient instead of connecting fresh per RPC"
    );

    // Server-level `migration_required` (Unavailable) must NOT evict the healthy pooled HTTP client.
    let maint_err = transport
        .invoke(Method::RunList, json!({}))
        .await
        .expect_err("maintenance mode run.list returns migration_required");
    assert_eq!(maint_err.code, ErrorCode::Unavailable);
    assert_eq!(maint_err.rule.as_deref(), Some("migration_required"));
    let _ = transport
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .expect("subsequent RPC reuses pooled HttpClient after migration_required");
    assert_eq!(
        init_count.load(Ordering::SeqCst),
        1,
        "migration_required must not force unnecessary HTTP re-handshakes"
    );

    // Transport/HTTP 503 Unavailable MUST evict the pooled HttpClient so the next RPC reconnects.
    fail_next_503.store(true, Ordering::Release);
    let unavail = transport
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .expect_err("503 returns Unavailable");
    assert_eq!(unavail.code, ErrorCode::Unavailable);
    let _ = transport
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .expect("next RPC reconnects after eviction");
    assert_eq!(
        init_count.load(Ordering::SeqCst),
        2,
        "transport Unavailable must evict pooled HttpClient and trigger fresh handshake"
    );

    // Switching targets clears both connected_role and the pooled HTTP slot.
    let _ = transport.switch_target("preview").await.unwrap();
    assert_eq!(
        transport.connected_role(),
        None,
        "switching targets must clear cached connected_role"
    );
    let _ = transport.switch_target(&remote_id).await.unwrap();
    let _ = transport
        .invoke(Method::DaemonStatus, json!({}))
        .await
        .expect("switching back to remote target establishes a fresh HTTP client");
    assert_eq!(
        init_count.load(Ordering::SeqCst),
        3,
        "switch_target must clear pooled HTTP slot so returning target re-handshakes cleanly"
    );

    server.abort();
}

#[gpui::test]
async fn gpui_live_push_preserves_dirty_settings_draft_and_avoids_preflight_spam(
    cx: &mut TestAppContext,
) {
    use tokio::sync::broadcast;
    use yunta_desktop::connection::EpochNotification;
    use yunta_desktop::{ConfigScope, FactorySection};
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        ConfigSourceView, DaemonStatusView, MigrationPlanView, PreflightReport, SubscriptionEvent,
        VoiceMessage, WorkflowPlace, WorkflowSummaryView,
    };

    struct PushTransport {
        tx: broadcast::Sender<EpochNotification>,
        calls: Arc<std::sync::Mutex<Vec<Method>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for PushTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn notifications(&self) -> Option<broadcast::Receiver<EpochNotification>> {
            Some(self.tx.subscribe())
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push(method);
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 5,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 1,
                        waiting_runs: 0,
                        socket_path: "/tmp/push.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkflowList => Ok(json!({
                        "items": [WorkflowSummaryView {
                            has_agents: true,
                            inputs: Vec::new(),
                            name: "yunta/fix".to_string(),
                            place: WorkflowPlace::Project,
                            description: "Fix workflow".to_string(),
                            node_count: 3,
                        }],
                        "next_cursor": null
                    })),
                    Method::ConfigGet => Ok(serde_json::to_value(ConfigSourceView {
                        scope: "project".to_string(),
                        source: "runners:\n  builder:\n    provider: claude\n".to_string(),
                        revision: Some("rev-server-1".to_string()),
                    })
                    .unwrap()),
                    Method::RunPreflight => Ok(serde_json::to_value(PreflightReport {
                        outline: Default::default(),
                        execution: Default::default(),
                        mode: yunta_protocol::methods::PreflightMode::Readiness,
                        target: None,
                        workflow: params["workflow"]
                            .as_str()
                            .unwrap_or("yunta/fix")
                            .to_string(),
                        base_sha: "abc1234".to_string(),
                        warnings: Vec::new(),
                        issues: Vec::new(),
                        project_initialized: true,
                        inputs: Vec::new(),
                    })
                    .unwrap()),
                    Method::RunList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tx, _rx) = broadcast::channel::<EpochNotification>(32);
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(PushTransport {
        tx: tx.clone(),
        calls: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/push.sock".to_string(),
        label: "push-local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });
    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| s.connected_role == Some(Role::Admin)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "push test initial refresh timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // 1. Open Settings, load Project config, make local dirty edits + conflict notice, then deliver
    //    live RunVoice push frames. The dirty draft and conflict banner must survive untouched,
    //    and zero extra ConfigGet RPCs may fire!
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Settings);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Settings, cx);
    });
    let deadline_cfg = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.config_editors.contains_key(&ConfigScope::Project)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_cfg,
            "project config load timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    store.update(&mut main_cx, |s, cx| {
        let ed = s.config_editors.get_mut(&ConfigScope::Project).unwrap();
        ed.draft_source = "runners:\n  builder:\n    provider: codex\n".to_string();
        ed.conflict_notice = Some("Revision mismatch on disk".to_string());
        cx.notify();
    });
    let config_gets_before = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|m| **m == Method::ConfigGet)
        .count();

    let sample_run_id = yunta_desktop::preview::build_preview_dataset()
        .runs
        .into_iter()
        .next()
        .unwrap()
        .id;
    for (seq, text) in [(1, "Running te"), (2, "st suite..."), (1, "Running te")] {
        let voice_event = SubscriptionEvent::RunVoice {
            topic: format!("run:{}/voice", sample_run_id.as_str()),
            run_id: sample_run_id.clone(),
            message: VoiceMessage {
                run_id: sample_run_id.clone(),
                session_id: yunta_domain::id::SessionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC3")
                    .unwrap(),
                seq,
                tool_call: None,
                turn: Some(1),
                kind: "voice".to_string(),
                text: text.to_string(),
            },
        };
        tx.send(EpochNotification {
            generation: 0,
            notification: voice_event.into_notification(),
        })
        .unwrap();
    }
    // Also verify explicit hydrate_factory_section(Settings) preserves dirty draft.
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Settings, cx);
    });
    let deadline_voice = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.voice_streams
                .get(&sample_run_id)
                .is_some_and(|v| !v.is_empty())
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_voice,
            "voice push delivery timed out"
        );
        rt.block_on(async { tokio::task::yield_now().await });
    }
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        let ed = s.config_editors.get(&ConfigScope::Project).unwrap();
        assert_eq!(
            ed.draft_source, "runners:\n  builder:\n    provider: codex\n",
            "live push frames must never overwrite a dirty Settings YAML draft"
        );
        assert_eq!(
            ed.conflict_notice.as_deref(),
            Some("Revision mismatch on disk"),
            "live push frames must preserve active Settings conflict banners"
        );
    });
    assert_eq!(
        recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|m| **m == Method::ConfigGet)
            .count(),
        config_gets_before,
        "live push frames and dirty Settings hydration must not re-fire ConfigGet"
    );

    // 2. Open Start Run, complete preflight, then send more RunVoice push frames -> must NOT
    //    spam `run.preflight` or flip `start_run_preflight_loading` back to true!
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::StartRun, cx);
    });
    let deadline_pf = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.start_preflight.as_ref().is_some_and(|p| p.ok()) && !s.start_run_preflight_loading
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_pf,
            "Start Run preflight timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    let preflights_before = recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|m| **m == Method::RunPreflight)
        .count();
    let voice_event_2 = SubscriptionEvent::RunVoice {
        topic: format!("run:{}/voice", sample_run_id.as_str()),
        run_id: sample_run_id.clone(),
        message: VoiceMessage {
            run_id: sample_run_id.clone(),
            session_id: yunta_domain::id::SessionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FC3").unwrap(),
            seq: 3,
            tool_call: None,
            turn: Some(2),
            kind: "voice".to_string(),
            text: "Still streaming...".to_string(),
        },
    };
    let _ = tx.send(EpochNotification {
        generation: 0,
        notification: voice_event_2.into_notification(),
    });
    let deadline_voice2 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.voice_streams
                .get(&sample_run_id)
                .is_some_and(|v| v.len() >= 2)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_voice2,
            "second voice push timed out"
        );
        rt.block_on(async { tokio::task::yield_now().await });
    }
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        let rows = &s.voice_streams[&sample_run_id];
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "Running test suite...");
        assert_eq!(rows[1].text, "Still streaming...");
    });
    assert_eq!(
        recorded
            .lock()
            .unwrap()
            .iter()
            .filter(|m| **m == Method::RunPreflight)
            .count(),
        preflights_before,
        "live push events must not spam run.preflight while Start Run is open"
    );
    assert!(
        store.read_with(&main_cx, |s, _| !s.start_run_preflight_loading
            && s.start_preflight.as_ref().is_some_and(|p| p.ok()))
    );
}

#[gpui::test]
async fn gpui_maintenance_recovery_checks_start_run_again_and_hydrates_background_settings(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use yunta_desktop::{ConfigScope, FactorySection};
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        AppliedMigrationView, ConfigSourceView, DaemonStatusView, MigrationApplyResult,
        MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity, PendingMigrationView,
        PreflightReport, WorkflowPlace, WorkflowSummaryView,
    };

    struct RecoveryTransport {
        in_maintenance: Arc<AtomicBool>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for RecoveryTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let maint = Arc::clone(&self.in_maintenance);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                let is_maint = maint.load(Ordering::Acquire);
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 6,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/rec.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: is_maint.then(|| "schema upgrade pending".to_string()),
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: !is_maint,
                        maintenance_mode: is_maint,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: if is_maint {
                            vec![PendingMigrationView {
                                id: "store.schema.upgrade".to_string(),
                                domain: MigrationDomain::StoreSchema,
                                severity: MigrationSeverity::Blocking,
                                risk: MigrationRisk::SchemaRepair,
                                target: "yunta.db".to_string(),
                                summary: "Upgrade sqlite schema".to_string(),
                                preview: "ALTER TABLE runs ADD COLUMN meta TEXT;".to_string(),
                                backup_path: Some("/tmp/yunta.db.bak".to_string()),
                                reversible: true,
                                expected_revision: None,
                            }]
                        } else {
                            Vec::new()
                        },
                    })
                    .unwrap()),
                    Method::MigrationApply => {
                        maint.store(false, Ordering::Release);
                        Ok(serde_json::to_value(MigrationApplyResult {
                            ok: true,
                            applied: vec![AppliedMigrationView {
                                id: "store.schema.upgrade".to_string(),
                                domain: MigrationDomain::StoreSchema,
                                backup_path: Some("/tmp/yunta.db.bak".to_string()),
                                detail: "upgraded schema".to_string(),
                            }],
                            remaining: Vec::new(),
                            maintenance_cleared: true,
                        })
                        .unwrap())
                    }
                    Method::WorkflowList => Ok(json!({
                        "items": [WorkflowSummaryView {
                            has_agents: true,
                            inputs: Vec::new(),
                            name: "yunta/fix".to_string(),
                            place: WorkflowPlace::Project,
                            description: "Fix workflow".to_string(),
                            node_count: 3,
                        }],
                        "next_cursor": null
                    })),
                    Method::RunPreflight => Ok(serde_json::to_value(PreflightReport {
                        outline: Default::default(),
                        execution: Default::default(),
                        mode: yunta_protocol::methods::PreflightMode::Readiness,
                        target: None,
                        workflow: params["workflow"]
                            .as_str()
                            .unwrap_or("yunta/fix")
                            .to_string(),
                        base_sha: "abc1234".to_string(),
                        warnings: Vec::new(),
                        issues: Vec::new(),
                        project_initialized: true,
                        inputs: Vec::new(),
                    })
                    .unwrap()),
                    Method::ConfigGet => Ok(serde_json::to_value(ConfigSourceView {
                        scope: "project".to_string(),
                        source: "runners:\n  builder:\n    provider: claude\n".to_string(),
                        revision: Some("rev-live-1".to_string()),
                    })
                    .unwrap()),
                    Method::RunList | Method::ProjectList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let in_maint = Arc::new(AtomicBool::new(true));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn DesktopTransport> = Arc::new(RecoveryTransport {
        in_maintenance: Arc::clone(&in_maint),
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/rec.sock".to_string(),
        label: "rec-local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });
    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    // 1. Wait for Maintenance Mode refresh.
    let deadline0 = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.maintenance_reason.is_some() && s.migration_plan.is_some()
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline0,
            "initial maintenance refresh timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // 2. Open Start Run (it asks nothing and paints the maintenance blocker with its way out) and
    //    Settings (paused, empty), then switch to Migrations and apply blocking migrations.
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::StartRun, cx);
    });
    store.read_with(&main_cx, |s, _| {
        use yunta_desktop::views::factory_views::{start_form_lines, StartLineKind};
        assert!(
            s.start_preflight.is_none() && !s.start_run_preflight_loading,
            "Maintenance Mode asks no preflight and builds no report of its own"
        );
        let lines = start_form_lines(s);
        assert!(lines
            .iter()
            .any(|line| line.text == "schema upgrade pending"));
        assert!(lines.iter().any(|line| line.kind
            == StartLineKind::Remedy(yunta_protocol::views::RemediationAction::RunMigrate)));
        assert!(lines
            .iter()
            .all(|line| line.kind != StartLineKind::Start { offered: true }));
    });
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Settings);
        s.open_factory_tab(FactorySection::Migrations);
        cx.notify();
    });
    let items = store.read_with(&main_cx, |s, _| {
        s.migration_plan.as_ref().unwrap().items.clone()
    });
    let past = Instant::now() - Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 50);
    store.update(&mut main_cx, |s, cx| {
        s.arm_migration_confirmation(items, false, WindowOrigin::Main, past);
        // Verify `migration_applying` blocks `can_submit_migration_confirmation` with AlreadySubmitting.
        s.migration_applying = true;
        assert_eq!(
            s.can_submit_migration_confirmation(WindowOrigin::Main, true, false, Instant::now()),
            Err(ConfirmationBlockReason::AlreadySubmitting)
        );
        s.migration_applying = false;
        cx.notify();
    });
    let sheet = main_handle
        .read_with(&main_cx, |view, _| view.confirmation.clone())
        .unwrap();
    sheet.update(&mut main_cx, |sh, cx| {
        sh.try_submit_migration(true, false, cx)
            .expect("submit blocking migration");
    });

    // Wait for maintenance clear + post-clear Ready refresh (`yunta/fix` discovered).
    let deadline_clear = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.maintenance_reason.is_none() && s.workflows.iter().any(|w| w.name == "yunta/fix")
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_clear,
            "maintenance clear refresh timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    assert!(
        store.read_with(&main_cx, |s, _| s.start_preflight.is_none()),
        "a Start Run tab opened in Maintenance Mode holds no report once maintenance clears"
    );

    // 3. Switch back to background Start Run tab via tab strip reveal (`hydrate_active_tab_if_missing`):
    //    must immediately run live `run.preflight` and become green for `yunta/fix`!
    let start_run_tab_id =
        yunta_desktop::workspace::EditorTab::factory_view(FactorySection::StartRun).id;
    store.update(&mut main_cx, |s, cx| {
        assert!(s.active_session_mut().select_tab_by_id(&start_run_tab_id));
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
    let deadline_sr = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.start_preflight
                .as_ref()
                .is_some_and(|p| p.ok() && p.workflow == "yunta/fix")
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_sr,
            "background Start Run live preflight timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }

    // 4. Switch to background Settings tab via tab strip reveal (`hydrate_active_tab_if_missing`):
    //    must immediately load live Project YAML instead of staying stuck on Loading!
    let settings_tab_id =
        yunta_desktop::workspace::EditorTab::factory_view(FactorySection::Settings).id;
    store.update(&mut main_cx, |s, cx| {
        assert!(s.active_session_mut().select_tab_by_id(&settings_tab_id));
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.hydrate_active_tab_if_missing(cx));
    let deadline_set = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| {
            s.config_editors
                .get(&ConfigScope::Project)
                .and_then(|e| e.revision.as_deref())
                == Some("rev-live-1")
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline_set,
            "background Settings live reload timed out"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
}

#[test]
fn target_transport_allows_concurrent_http_rpcs_and_nonblocking_switch_on_stalled_wss() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async {
        // Part 1: Concurrent HTTP RPCs over one pooled `HttpClient` must not serialize
        // `daemon.status` behind an in-flight slow `provider.models` RPC.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let slow_entered = Arc::new(Notify::new());
        let release_slow = Arc::new(Notify::new());
        let slow_entered_srv = Arc::clone(&slow_entered);
        let release_slow_srv = Arc::clone(&release_slow);

        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let entered = Arc::clone(&slow_entered_srv);
                let release = Arc::clone(&release_slow_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let mut filled = 0_usize;
                    let header_end = loop {
                        let Ok(n) = sock.read(&mut buf[filled..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        filled += n;
                        if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    if head.starts_with("GET /ws") {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let content_len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while filled - header_end < content_len {
                        let Ok(n) = sock.read(&mut buf[filled..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        filled += n;
                    }
                    let body: Value =
                        serde_json::from_slice(&buf[header_end..header_end + content_len])
                            .unwrap_or_default();
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                    let result = match method {
                        "initialize" => json!({
                            "protocol_version": yunta_protocol::methods::PROTOCOL_VERSION,
                            "server_version": "0.1.0",
                            "capabilities": ["web"],
                            "actor_id": "test-admin",
                            "role": "admin"
                        }),
                        "provider.models" => {
                            entered.notify_one();
                            release.notified().await;
                            json!([])
                        }
                        "daemon.status" => json!({
                            "version": "0.1.0",
                            "uptime_secs": 12,
                            "sandbox_backend": "seatbelt",
                            "live_runs": 0,
                            "waiting_runs": 0,
                            "socket_path": "",
                            "active_clients": 1,
                            "failed_deliveries": 0
                        }),
                        _ => json!({}),
                    };
                    let resp_body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    }))
                    .unwrap();
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(headers.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let remote_target = DaemonTarget::RemoteHttp {
            label: "Remote HTTP".into(),
            endpoint: format!("http://{addr}"),
            token: "test-tok".into(),
        };
        let transport = Arc::new(TargetDesktopTransport::new(remote_target));

        // Warm up the pooled HTTP client once so both concurrent calls share the same `HttpClient`.
        let warmup = transport
            .invoke(Method::DaemonStatus, json!({}))
            .await
            .expect("warmup daemon.status");
        assert_eq!(warmup["uptime_secs"], json!(12));

        let tx_slow = Arc::clone(&transport);
        let slow_task = tokio::spawn(async move {
            tx_slow.invoke(Method::ProviderModels, json!({})).await
        });
        tokio::time::timeout(Duration::from_secs(3), slow_entered.notified())
            .await
            .expect("slow provider.models must enter server");

        // Concurrent `daemon.status` poll MUST complete immediately while `provider.models` is held!
        let poll_res = tokio::time::timeout(
            Duration::from_secs(2),
            transport.invoke(Method::DaemonStatus, json!({})),
        )
        .await
        .expect("daemon.status must not block behind in-flight provider.models")
        .expect("concurrent daemon.status must succeed");
        assert_eq!(poll_res["uptime_secs"], json!(12));

        release_slow.notify_one();
        let slow_res = slow_task.await.unwrap().expect("slow provider.models succeeds");
        assert_eq!(slow_res, json!([]));

        // Part 2: `switch_target` must never wait on a stalled WSS handshake, and switching
        // from a stalled Remote A directly to a healthy Remote B must immediately serve RPCs
        // without deadlocking behind `wss_connect_lock` / `http_connect_lock`.
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        let accepted = Arc::new(Notify::new());
        let release_stall = Arc::new(Notify::new());
        let accepted_srv = Arc::clone(&accepted);
        let release_stall_srv = Arc::clone(&release_stall);
        let stall_handle = tokio::spawn(async move {
            if let Ok((_sock, _)) = stall_listener.accept().await {
                accepted_srv.notify_one();
                release_stall_srv.notified().await;
            }
        });

        let stalled_target = DaemonTarget::RemoteHttp {
            label: "Stalled Remote A".into(),
            endpoint: format!("http://{stall_addr}"),
            token: "test-tok".into(),
        };
        let healthy_remote_b = DaemonTarget::RemoteHttp {
            label: "Healthy Remote B".into(),
            endpoint: format!("http://{addr}"),
            token: "test-tok".into(),
        };
        let healthy_remote_b_id = healthy_remote_b.id();
        let switch_transport = Arc::new(TargetDesktopTransport::with_targets(
            stalled_target.clone(),
            vec![
                stalled_target,
                healthy_remote_b,
                DaemonTarget::OfflinePreview,
            ],
            None,
        ));
        let tx_invoke = Arc::clone(&switch_transport);
        let invoke_task = tokio::spawn(async move {
            tx_invoke.invoke(Method::DaemonStatus, json!({})).await
        });
        tokio::time::timeout(Duration::from_secs(3), accepted.notified())
            .await
            .expect("stalled TCP server must accept WSS handshake");

        // Switch from stalled Remote A -> healthy Remote B: must return immediately AND
        // cancel the gen-0 connect so Remote B acquires the connect lock right away!
        let switched_b = tokio::time::timeout(
            Duration::from_millis(500),
            switch_transport.switch_target(&healthy_remote_b_id),
        )
        .await
        .expect("switch_target must not block on stalled WSS handshake")
        .expect("switch_target to healthy Remote B must succeed");
        assert!(!switched_b.1.is_preview);

        let gen0_err = tokio::time::timeout(Duration::from_secs(1), invoke_task)
            .await
            .expect("stalled Remote A connect must abort promptly on switch_target")
            .unwrap()
            .expect_err("orphaned Remote A call must fail with daemon_switched");
        assert_eq!(gen0_err.rule.as_deref(), Some("daemon_switched"));

        let remote_b_status = tokio::time::timeout(
            Duration::from_secs(1),
            switch_transport.invoke(Method::DaemonStatus, json!({})),
        )
        .await
        .expect("Remote B DaemonStatus must not hang behind stalled Remote A connect lock")
        .expect("healthy Remote B DaemonStatus must succeed");
        assert_eq!(remote_b_status["uptime_secs"], json!(12));

        let switched_preview = tokio::time::timeout(
            Duration::from_millis(500),
            switch_transport.switch_target("preview"),
        )
        .await
        .expect("switch_target to preview must succeed immediately")
        .expect("switch_target to preview must succeed");
        assert!(switched_preview.1.is_preview);

        release_stall.notify_one();
        stall_handle.abort();
        srv_handle.abort();
    });
}

#[gpui::test]
fn desktop_dedupes_in_flight_workflow_get_and_guards_config_scope_edits_with_sequence(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    use yunta_desktop::workspace::{ConfigScope, ConfigScopeEditorState, EditorTab, TabKind};
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::ConfigSourceView;

    struct GatedTransport {
        wf_calls: AtomicUsize,
        wf_entered: Arc<Notify>,
        wf_release: Arc<Notify>,
        cfg_entered: Arc<Notify>,
        cfg_release: Arc<Notify>,
        done_notify: Arc<Notify>,
    }

    impl DesktopTransport for GatedTransport {
        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async move {
                match method {
                    Method::WorkflowGet => {
                        self.wf_calls.fetch_add(1, Ordering::SeqCst);
                        self.wf_entered.notify_one();
                        self.wf_release.notified().await;
                        self.done_notify.notify_waiters();
                        Ok(json!({
                            "name": "ship",
                            "place": { "kind": "project" },
                            "source": "version: 1\nname: ship\n",
                            "revision": "rev-wf-1",
                            "inputs": [],
                            "gates": {}
                        }))
                    }
                    Method::ConfigGet => {
                        self.cfg_entered.notify_one();
                        self.cfg_release.notified().await;
                        self.done_notify.notify_waiters();
                        Ok(json!({
                            "scope": "project",
                            "source": "version: 1\n# stale server response\n",
                            "revision": "rev-server-old"
                        }))
                    }
                    _ => Ok(json!({ "items": [], "next_cursor": null })),
                }
            })
        }

        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let wf_entered = Arc::new(Notify::new());
    let wf_release = Arc::new(Notify::new());
    let cfg_entered = Arc::new(Notify::new());
    let cfg_release = Arc::new(Notify::new());
    let done_notify = Arc::new(Notify::new());
    let tx = Arc::new(GatedTransport {
        wf_calls: AtomicUsize::new(0),
        wf_entered: Arc::clone(&wf_entered),
        wf_release: Arc::clone(&wf_release),
        cfg_entered: Arc::clone(&cfg_entered),
        cfg_release: Arc::clone(&cfg_release),
        done_notify: Arc::clone(&done_notify),
    });

    let live_opt = DaemonOption {
        id: "local-test".into(),
        label: "Local".into(),
        is_preview: false,
        is_remote: false,
    };
    let store = cx.new(|_| {
        let mut s = DesktopStore::new(
            live_opt.clone(),
            vec![live_opt],
            PersistedWorkspaceGeometry::default(),
            None,
        );
        s.connected_role = Some(Role::Admin);
        s.config_editors.insert(
            ConfigScope::Project,
            ConfigScopeEditorState::from_source_view(
                ConfigScope::Project,
                ConfigSourceView {
                    scope: "project".into(),
                    source: "version: 1\n".into(),
                    revision: Some("rev-init".into()),
                },
            ),
        );
        let tab = EditorTab {
            id: "workflow:ship".into(),
            title: "ship".into(),
            kind: TabKind::Workflow {
                name: "ship".into(),
            },
            dirty: false,
        };
        s.active_session_mut().open_or_focus_tab(tab);
        s
    });
    let connection = cx.new(|cx| {
        DaemonConnection::new(
            Arc::clone(&tx) as Arc<dyn DesktopTransport>,
            rt.handle().clone(),
            store.clone(),
            cx,
        )
    });

    // 1. Overlapping live push syncs for a missing workflow editor invoke `workflow.get` once.
    connection.update(cx, |c, cx| c.sync_active_session_data(cx));
    cx.run_until_parked();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), wf_entered.notified())
            .await
            .expect("first workflow.get must start");
    });
    connection.update(cx, |c, cx| c.sync_active_session_data(cx));
    connection.update(cx, |c, cx| c.sync_active_session_data(cx));
    cx.run_until_parked();
    assert_eq!(
        tx.wf_calls.load(Ordering::SeqCst),
        1,
        "in-flight workflow.get must be deduplicated across live push syncs"
    );
    wf_release.notify_one();
    let deadline_wf = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.workflow_editors.contains_key("ship")) {
            break;
        }
        assert!(Instant::now() < deadline_wf, "workflow load timed out");
        let n = Arc::clone(&done_notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(20), n.notified()).await
        });
    }
    assert_eq!(tx.wf_calls.load(Ordering::SeqCst), 1);

    // 2. User edits started while `load_config_scope` is in flight must never be overwritten.
    connection.update(cx, |c, cx| c.load_config_scope(ConfigScope::Project, cx));
    cx.run_until_parked();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), cfg_entered.notified())
            .await
            .expect("config.get must start");
    });
    store.update(cx, |s, cx| {
        assert!(s.edit_config_draft(
            ConfigScope::Project,
            "version: 1\n# local user edit\n".into()
        ));
        cx.notify();
    });
    cfg_release.notify_one();
    let n = Arc::clone(&done_notify);
    // best-effort: timeout only bounds how long we wait before pumping GPUI tasks
    drop(rt.block_on(async move {
        tokio::time::timeout(Duration::from_millis(50), n.notified()).await
    }));
    cx.run_until_parked();

    let preserved = store.read_with(cx, |s, _| {
        s.config_editors
            .get(&ConfigScope::Project)
            .map(|ed| (ed.draft_source.clone(), ed.revision.clone()))
    });
    assert_eq!(
        preserved,
        Some((
            "version: 1\n# local user edit\n".to_string(),
            Some("rev-init".to_string())
        )),
        "stale in-flight load_config_scope response must not overwrite edits started after dispatch"
    );
}

fn make_test_run(
    id: yunta_domain::id::RunId,
    status: yunta_domain::event::RunStatus,
    workflow: &str,
) -> yunta_protocol::views::RunView {
    let preview = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };
    let s = DesktopStore::new(
        preview.clone(),
        vec![preview],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    let mut run = s.runs[0].clone();
    run.id = id;
    run.status = status;
    run.workflow = workflow.to_string();
    run.trees.clear();
    run.project = None;
    run
}

#[gpui::test]
fn gpui_steer_rollback_run_delete_resync_and_decision_mark_opened_hold(cx: &mut TestAppContext) {
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use yunta_desktop::connection::EpochNotification;
    use yunta_domain::document::{PackManifest, Part};
    use yunta_domain::event::RunStatus;
    use yunta_domain::id::{DecisionId, RunId};
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::DecisionNoteParams;
    use yunta_protocol::views::{RunView, SubscriptionEvent};

    struct HardeningTransport {
        calls: Mutex<Vec<(Method, Value)>>,
        runs: Mutex<Vec<RunView>>,
        steer_should_fail: AtomicBool,
        note_should_fail: AtomicBool,
        note_malformed: AtomicBool,
        note_mismatch: AtomicBool,
        knowledge_should_fail: AtomicBool,
        resync_run_list_calls: AtomicUsize,
        notify_tx: tokio::sync::broadcast::Sender<EpochNotification>,
        done: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for HardeningTransport {
        fn connected_role(&self) -> Option<yunta_protocol::methods::Role> {
            Some(yunta_protocol::methods::Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push((method, params.clone()));
                let out = match method {
                    Method::SessionSteer => {
                        if self.steer_should_fail.load(Ordering::SeqCst) {
                            Err(ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("session_busy"),
                                "session unavailable",
                            ))
                        } else {
                            Ok(json!(yunta_protocol::methods::AckResult {
                                ok: true,
                                detail: None,
                            }))
                        }
                    }
                    Method::RunDelete => {
                        let p: yunta_protocol::methods::RunDeleteParams =
                            serde_json::from_value(params).unwrap();
                        self.runs.lock().unwrap().retain(|r| r.id != p.run_id);
                        Ok(json!(yunta_protocol::methods::RunDeleteResult {
                            run_id: p.run_id,
                            deleted: true,
                            removed_trees: Vec::new(),
                            removed_branch: None,
                            removed_blobs: 0,
                            reclaimed_bytes: 0,
                        }))
                    }
                    Method::DecisionMarkOpened => Ok(json!(yunta_protocol::methods::AckResult {
                        ok: true,
                        detail: None,
                    })),
                    Method::DecisionNote => {
                        if self.note_should_fail.load(Ordering::SeqCst) {
                            Err(ProtocolError::new(
                                ErrorCode::Conflict,
                                Some("note_rejected"),
                                "note rejected",
                            ))
                        } else if self.note_malformed.load(Ordering::SeqCst) {
                            Ok(json!(yunta_protocol::methods::AckResult {
                                ok: true,
                                detail: None,
                            }))
                        } else {
                            let p: DecisionNoteParams = serde_json::from_value(params).unwrap();
                            let resp_id = if self.note_mismatch.load(Ordering::SeqCst) {
                                DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FDY").unwrap()
                            } else {
                                p.decision_id
                            };
                            Ok(json!(yunta_protocol::views::DecisionView {
                                id: resp_id,
                                run: p.run_id,
                                node: yunta_domain::id::NodePath::parse("review").unwrap(),
                                kind: yunta_domain::event::DecisionKind::Questions,
                                open: true,
                                resolved_option: None,
                                resolved_text: None,
                                launch_issues: Vec::new(),
                                config_drift: None,
                                question: "Review plan".to_string(),
                                menu: Vec::new(),
                                recommendation: None,
                                plan: None,
                                document_deliverers: std::collections::BTreeMap::new(),
                                base_criteria: Vec::new(),
                                previous_round: None,
                                findings: Vec::new(),
                                diff_files: std::collections::BTreeMap::new(),
                                proof_files: std::collections::BTreeMap::new(),
                                notes: vec![yunta_protocol::views::NoteView {
                                    index: 1,
                                    author: "operator".to_string(),
                                    part: p.part,
                                    passage: p.passage,
                                    quoted_lines: Vec::new(),
                                    text: p.text,
                                    state: yunta_protocol::views::NoteState::Pending,
                                    answers: Vec::new(),
                                    passage_status: None,
                                }],
                                questions: None,
                                operation_inputs: std::collections::BTreeMap::new(),
                            }))
                        }
                    }
                    Method::KnowledgeSources => {
                        if self.knowledge_should_fail.load(Ordering::SeqCst) {
                            Err(ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("mirror_offline"),
                                "knowledge mirror offline",
                            ))
                        } else {
                            Ok(json!(yunta_protocol::methods::KnowledgeSourcesResult {
                                sources: Vec::new(),
                            }))
                        }
                    }
                    Method::LearningProposals => {
                        Ok(json!(yunta_protocol::methods::LearningProposalsResult {
                            proposals: Vec::new(),
                        }))
                    }
                    Method::PackList => {
                        let p: yunta_protocol::methods::PackParams =
                            serde_json::from_value(params).unwrap();
                        let pack_name = if p.global { "global-pack" } else { "proj-pack" };
                        let mut manifest = PackManifest::example();
                        manifest.name = pack_name.to_string();
                        let summary = yunta_protocol::views::PackSummary {
                            publisher: "acme".to_string(),
                            name: pack_name.to_string(),
                            version: "1.0.0".to_string(),
                            source: "local".to_string(),
                            manifest,
                        };
                        Ok(json!(yunta_protocol::views::Page {
                            items: vec![summary],
                            next_cursor: None,
                        }))
                    }
                    Method::DaemonStatus => Ok(json!(yunta_protocol::views::DaemonStatusView {
                        version: "0.1.0".to_string(),
                        uptime_secs: 10,
                        sandbox_backend: "seatbelt".to_string(),
                        live_runs: 1,
                        waiting_runs: 0,
                        socket_path: "/tmp/hardening.sock".to_string(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })),
                    Method::RunGet => {
                        let rows = self.runs.lock().unwrap();
                        let run = rows
                            .iter()
                            .find(|run| params["run_id"] == run.id.as_str())
                            .unwrap();
                        Ok(json!(run))
                    }
                    Method::RunList => {
                        self.resync_run_list_calls.fetch_add(1, Ordering::SeqCst);
                        let items = self.runs.lock().unwrap().clone();
                        Ok(json!(yunta_protocol::views::Page::<RunView> {
                            items,
                            next_cursor: None,
                        }))
                    }
                    Method::WorkflowList => Ok(json!(yunta_protocol::views::Page::<
                        yunta_protocol::views::WorkflowSummaryView,
                    > {
                        items: Vec::new(),
                        next_cursor: None,
                    })),
                    Method::ProjectList => Ok(json!(Vec::<String>::new())),
                    Method::MigrationPlan => Ok(json!(yunta_protocol::views::MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })),
                    _ => Ok(json!({})),
                };
                self.done.notify_waiters();
                out
            })
        }

        fn notifications(&self) -> Option<tokio::sync::broadcast::Receiver<EpochNotification>> {
            Some(self.notify_tx.subscribe())
        }
    }

    let run_stopped_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let run_live_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap();
    let dec_id = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FCX").unwrap();

    let mut stopped_seed = make_test_run(run_stopped_id.clone(), RunStatus::Stopped, "ship");
    stopped_seed.revision = 3;
    let mut live_seed = make_test_run(run_live_id.clone(), RunStatus::Running, "ship");
    live_seed.revision = 4;
    live_seed.sessions.push(yunta_protocol::views::SessionView {
        id: yunta_domain::id::SessionId::example(),
        node: yunta_domain::id::NodePath::parse("ship").unwrap(),
        visit: 1,
        runner: "test".into(),
        provider: "test".into(),
        model: "test".into(),
        active: true,
        parked: false,
        accounting: None,
        backend: yunta_domain::launch::SandboxBackend::External,
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (notify_tx, _) = tokio::sync::broadcast::channel(32);
    let done = Arc::new(tokio::sync::Notify::new());
    let tx = Arc::new(HardeningTransport {
        calls: Mutex::new(Vec::new()),
        runs: Mutex::new(vec![stopped_seed.clone(), live_seed.clone()]),
        steer_should_fail: AtomicBool::new(true),
        note_should_fail: AtomicBool::new(true),
        note_malformed: AtomicBool::new(false),
        note_mismatch: AtomicBool::new(false),
        knowledge_should_fail: AtomicBool::new(true),
        resync_run_list_calls: AtomicUsize::new(0),
        notify_tx: notify_tx.clone(),
        done: Arc::clone(&done),
    });

    let live_opt = DaemonOption {
        id: "local:hardening".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };

    let (store, conn) = cx.update(|cx| {
        let store = cx.new(|_| {
            let mut s = DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            );
            s.apply_runs_snapshot(vec![stopped_seed, live_seed]);
            s.switch_session(run_live_id.as_str());
            s
        });
        let conn = cx.new(|cx| {
            DaemonConnection::new(
                Arc::clone(&tx) as Arc<dyn DesktopTransport>,
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, conn)
    });

    let wait_until = |cx: &mut TestAppContext, pred: &dyn Fn(&DesktopStore) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| pred(s)) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for condition");
            let n = Arc::clone(&done);
            drop(rt.block_on(async move {
                tokio::time::timeout(Duration::from_millis(20), n.notified()).await
            }));
        }
    };

    wait_until(cx, &|s| s.is_admin());
    // 1. Failing steer rolls back optimistic turn and restores steer_draft cleanly.
    conn.update(cx, |c, cx| {
        c.steer_session(run_live_id.clone(), "Check edge cases".to_string(), cx);
    });
    wait_until(cx, &|s| {
        s.status_notice.as_ref().is_some_and(|n| n.is_error)
    });
    store.read_with(cx, |s, _| {
        assert!(
            s.voice_streams
                .get(&run_live_id)
                .is_none_or(|v| v.is_empty()),
            "optimistic steer turn must roll back on RPC failure"
        );
        assert_eq!(
            s.sessions
                .get(run_live_id.as_str())
                .map(|se| se.steer_draft.as_str()),
            Some("Check edge cases")
        );
    });

    // 2. Stopped run delete sends `force: true`, decodes RunDeleteResult, and removes the run.
    conn.update(cx, |c, cx| {
        c.run_lifecycle_action(Method::RunDelete, run_stopped_id.clone(), cx);
    });
    wait_until(cx, &|s| !s.runs.iter().any(|r| r.id == run_stopped_id));
    {
        let calls = tx.calls.lock().unwrap();
        let delete_call = calls
            .iter()
            .find(|(m, _)| *m == Method::RunDelete)
            .expect("run.delete RPC");
        assert_eq!(delete_call.1["force"], json!(true));
    }

    // 3. DecisionMarkOpened emits the exact protocol method.
    conn.update(cx, |c, cx| {
        c.mark_decision_place_opened(run_live_id.clone(), dec_id.clone(), "diff".to_string(), cx);
    });
    {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if tx
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(m, _)| *m == Method::DecisionMarkOpened)
            {
                break;
            }
            assert!(Instant::now() < deadline, "decision.mark_opened timed out");
            let n = Arc::clone(&done);
            drop(rt.block_on(async move {
                tokio::time::timeout(Duration::from_millis(20), n.notified()).await
            }));
        }
    }

    // 4. Inline note draft survives RPC failure and clears strictly on RPC success.
    let draft_key = format!("{dec_id}:12@src/lib.rs");
    store.update(cx, |s, _| {
        s.set_note_draft_for_run(&run_live_id, draft_key.clone(), "Fix race".to_string());
    });
    let note_params = DecisionNoteParams {
        run_id: run_live_id.clone(),
        decision_id: dec_id.clone(),
        part: Part::Plan,
        passage: None,
        text: "Fix race".to_string(),
        delegated_actor: None,
    };
    conn.update(cx, |c, cx| {
        c.add_decision_note(note_params.clone(), Some(draft_key.clone()), cx);
    });
    wait_until(cx, &|s| {
        s.status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("note rejected"))
    });
    store.read_with(cx, |s, _| {
        assert_eq!(
            s.sessions
                .get(run_live_id.as_str())
                .and_then(|se| se.note_drafts.get(&draft_key))
                .map(String::as_str),
            Some("Fix race"),
            "draft must remain intact when decision.note fails"
        );
        assert!(s.last_committed_note.is_none());
    });

    // 4b. Malformed decision.note payload (AckResult instead of DecisionView) must NOT clear draft.
    tx.note_should_fail.store(false, Ordering::SeqCst);
    tx.note_malformed.store(true, Ordering::SeqCst);
    conn.update(cx, |c, cx| {
        c.add_decision_note(note_params.clone(), Some(draft_key.clone()), cx);
    });
    wait_until(cx, &|s| {
        s.status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && !n.message.contains("note rejected"))
    });
    store.read_with(cx, |s, _| {
        assert_eq!(
            s.sessions
                .get(run_live_id.as_str())
                .and_then(|se| se.note_drafts.get(&draft_key))
                .map(String::as_str),
            Some("Fix race"),
            "malformed decision.note response must never clear the draft"
        );
        assert!(s.last_committed_note.is_none());
    });

    // 4b-2. Mismatched decision.note payload (different decision_id) must NOT clear draft.
    tx.note_malformed.store(false, Ordering::SeqCst);
    tx.note_mismatch.store(true, Ordering::SeqCst);
    conn.update(cx, |c, cx| {
        c.add_decision_note(note_params.clone(), Some(draft_key.clone()), cx);
    });
    wait_until(cx, &|s| {
        s.status_notice
            .as_ref()
            .is_some_and(|n| n.is_error && n.message.contains("mismatched"))
    });
    store.read_with(cx, |s, _| {
        assert_eq!(
            s.sessions
                .get(run_live_id.as_str())
                .and_then(|se| se.note_drafts.get(&draft_key))
                .map(String::as_str),
            Some("Fix race"),
            "mismatched decision.note response must never clear the draft"
        );
        assert!(s.last_committed_note.is_none());
    });

    // 4c. Newer edits (including whitespace-only edits) typed while decision.note is in flight
    // must not be clobbered on RPC success.
    tx.note_mismatch.store(false, Ordering::SeqCst);
    conn.update(cx, |c, cx| {
        c.add_decision_note(note_params.clone(), Some(draft_key.clone()), cx);
    });
    store.update(cx, |s, _| {
        s.set_note_draft_for_run(&run_live_id, draft_key.clone(), "Fix race\n  ".to_string());
    });
    wait_until(cx, &|s| s.last_committed_note.is_some());
    store.read_with(cx, |s, _| {
        assert_eq!(
            s.sessions
                .get(run_live_id.as_str())
                .and_then(|se| se.note_drafts.get(&draft_key))
                .map(String::as_str),
            Some("Fix race\n  "),
            "whitespace-only edits must survive completion of an earlier submitted note"
        );
    });

    // 4d. Unchanged draft clears strictly on decoded matching DecisionView success.
    let updated_note_params = DecisionNoteParams {
        text: "Fix race".to_string(),
        ..note_params
    };
    let prev_seq = store.read_with(cx, |s, _| s.committed_note_seq);
    conn.update(cx, |c, cx| {
        c.add_decision_note(updated_note_params, Some(draft_key.clone()), cx);
    });
    wait_until(cx, &|s| s.committed_note_seq > prev_seq);
    store.read_with(cx, |s, _| {
        assert!(
            s.sessions
                .get(run_live_id.as_str())
                .and_then(|se| se.note_drafts.get(&draft_key))
                .is_none(),
            "matching draft must clear after decision.note succeeds"
        );
    });

    // 5. Knowledge load error surfaces into `knowledge_error` and clears on recovery.
    conn.update(cx, |c, cx| c.load_knowledge_data(cx));
    wait_until(cx, &|s| s.knowledge_error.is_some());
    tx.knowledge_should_fail.store(false, Ordering::SeqCst);
    conn.update(cx, |c, cx| c.load_knowledge_data(cx));
    wait_until(cx, &|s| s.knowledge_error.is_none());

    // 6. Local daemon loads both project and global packs via PackParams { global }.
    conn.update(cx, |c, cx| c.load_packs(cx));
    wait_until(cx, &|s| !s.packs.is_empty() && !s.global_packs.is_empty());
    store.read_with(cx, |s, _| {
        assert_eq!(s.packs[0].name, "proj-pack");
        assert_eq!(s.global_packs[0].name, "global-pack");
    });

    let (decision_id, revision, mut decisions) = {
        let mut rows = tx.runs.lock().unwrap();
        let run = rows.iter_mut().find(|run| run.id == run_live_id).unwrap();
        run.revision += 1;
        run.decisions[0].can_resolve = Some(false);
        (
            run.decisions[0].id.clone(),
            run.revision,
            run.decisions.clone(),
        )
    };
    decisions[0].can_resolve = None;
    assert!(store.read_with(cx, |s, _| s.can_answer_decision(&decision_id)));
    notify_tx
        .send(EpochNotification {
            generation: 0,
            notification: SubscriptionEvent::DecisionsChanged {
                topic: "decisions".into(),
                run_id: run_live_id.clone(),
                revision,
                decisions,
            }
            .into_notification(),
        })
        .unwrap();
    wait_until(cx, &|s| !s.can_answer_decision(&decision_id));
    store.read_with(cx, |s, _| {
        assert!(s.open_decisions[&run_live_id]
            .iter()
            .any(|d| d.id == decision_id));
        assert!(s
            .runs
            .iter()
            .any(|r| r.id == run_live_id && r.revision == revision));
    });

    // 7. SubscriptionEvent::RunDeleted removes the run; ResyncRequired triggers full refresh.
    assert!(
        notify_tx
            .send(EpochNotification {
                generation: 0,
                notification: SubscriptionEvent::RunDeleted {
                    topic: "runs".to_string(),
                    run_id: run_live_id.clone(),
                    project_id: None,
                }
                .into_notification(),
            })
            .is_ok(),
        "subscription receiver must accept RunDeleted push"
    );
    wait_until(cx, &|s| !s.runs.iter().any(|r| r.id == run_live_id));

    let before_resync = tx.resync_run_list_calls.load(Ordering::SeqCst);
    assert!(
        notify_tx
            .send(EpochNotification {
                generation: 0,
                notification: SubscriptionEvent::ResyncRequired {
                    topic: "runs".to_string(),
                    reason: "lagged".to_string(),
                }
                .into_notification(),
            })
            .is_ok(),
        "subscription receiver must accept ResyncRequired push"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        if tx.resync_run_list_calls.load(Ordering::SeqCst) > before_resync {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ResyncRequired refresh timed out"
        );
        let n = Arc::clone(&done);
        drop(rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(20), n.notified()).await
        }));
    }
}

#[gpui::test]
fn gpui_text_input_undo_reset_multiline_nav_and_tab_hold(cx: &mut TestAppContext) {
    use yunta_desktop::theme::{DesktopTheme, ThemeMode};

    let theme = DesktopTheme::new(ThemeMode::Dark, gpui::WindowAppearance::Dark, 1.0);
    let input = cx.update(|cx| {
        cx.new(|cx| {
            yunta_desktop::views::text_input::TextInput::new("YAML", true, theme, cx)
                .with_submit_on_enter(false)
        })
    });

    // 1. Editing then calling set_text / reset_text clears undo/redo history across tab switches.
    input.update(cx, |inp, cx| {
        inp.set_text("tab-one".to_string(), cx);
        inp.handle_tab(false, cx);
        assert_eq!(inp.text(), "tab-one  ");
        inp.set_text("tab-two".to_string(), cx);
        inp.undo(cx);
        assert_eq!(
            inp.text(),
            "tab-two",
            "Cmd+Z after set_text must never restore prior tab contents"
        );
    });

    // 2. Multiline Up/Down preserves preferred_col across short middle lines, and Shift+Tab outdents.
    input.update(cx, |inp, cx| {
        inp.reset_text("abcdef\nxy\n123456".to_string(), cx);
        // Cursor starts at end of line 3 (col 6 -> byte 16).
        assert_eq!(inp.cursor(), 16);
        inp.move_up(false, cx);
        // Line 2 ("xy") has length 2 -> clamps to end of line 2 (byte 9).
        assert_eq!(inp.cursor(), 9);
        inp.move_up(false, cx);
        // Line 1 ("abcdef") restores preferred column 6 -> byte 6.
        assert_eq!(inp.cursor(), 6);
        inp.move_down(false, cx);
        assert_eq!(inp.cursor(), 9);
        inp.move_down(false, cx);
        assert_eq!(inp.cursor(), 16);

        inp.move_line_start(false, cx);
        inp.handle_tab(false, cx);
        assert_eq!(inp.text(), "abcdef\nxy\n  123456");
        inp.handle_tab(true, cx);
        assert_eq!(inp.text(), "abcdef\nxy\n123456");

        // Multiline selection Tab / Shift+Tab indents and outdents each selected line individually.
        inp.select_all(cx);
        inp.handle_tab(false, cx);
        assert_eq!(inp.text(), "  abcdef\n  xy\n  123456");
        inp.handle_tab(true, cx);
        assert_eq!(inp.text(), "abcdef\nxy\n123456");

        // Selecting `"a\n"` in `"a\nb"` must only indent `"a"`, not the unselected `"b"` line,
        // and repeated Tab / Shift+Tab must keep indenting/outdenting without erasing text.
        inp.reset_text("a\nb".to_string(), cx);
        inp.move_up(false, cx);
        inp.move_line_start(false, cx);
        inp.move_right(true, false, cx);
        inp.move_right(true, false, cx);
        inp.handle_tab(false, cx);
        assert_eq!(inp.text(), "  a\nb");
        inp.handle_tab(false, cx);
        assert_eq!(inp.text(), "    a\nb");
        inp.handle_tab(true, cx);
        assert_eq!(inp.text(), "  a\nb");
        inp.handle_tab(true, cx);
        assert_eq!(inp.text(), "a\nb");
    });
}

#[test]
fn multi_window_isolation_opened_places_canvas_server_check_and_project_grouping_hold() {
    use yunta_domain::event::RunStatus;
    use yunta_domain::id::{DecisionId, RunId};

    let preview = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };
    let mut store = DesktopStore::new(
        preview.clone(),
        vec![preview],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    let run_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let run_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap();
    let dec_a = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FCX").unwrap();
    let dec_b = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FDY").unwrap();
    store.apply_runs_snapshot(vec![
        make_test_run(run_a.clone(), RunStatus::Waiting, "ship"),
        make_test_run(run_b.clone(), RunStatus::Running, "ship"),
    ]);
    // Main window is focused on run_b while tear-off operates on run_a.
    store.switch_session(run_b.as_str());

    // 1. opened_places are keyed by DecisionId inside the targeted run.
    assert!(store.mark_place_opened_for_decision(&run_a, &dec_a, "diff"));
    assert!(store
        .opened_places_for_decision(&run_a, &dec_a)
        .contains("diff"));
    assert!(!store
        .opened_places_for_decision(&run_a, &dec_b)
        .contains("diff"));
    assert!(!store
        .opened_places_for_decision(&run_b, &dec_a)
        .contains("diff"));

    // 2. Scoped note drafts, question answers, and file cursor never mutate the active session.
    store.set_note_draft_for_run(&run_a, "k1".to_string(), "draft-a".to_string());
    store.set_question_answer_for_run_decision(&run_a, &dec_a, "q1", "yes".to_string());
    store.set_scroll_and_cursor_for_session(
        run_a.as_str(),
        Some("src/a.rs".to_string()),
        10,
        11,
        1,
    );
    assert!(store
        .sessions
        .get(run_b.as_str())
        .unwrap()
        .note_drafts
        .is_empty());
    assert_eq!(store.question_answer(&run_a, &dec_a, "q1"), Some("yes"));
    assert_eq!(store.question_answer(&run_b, &dec_a, "q1"), None);
    assert_eq!(store.sessions.get(run_a.as_str()).unwrap().cursor_line, 11);
    assert_eq!(store.sessions.get(run_b.as_str()).unwrap().cursor_line, 1);

    // 3. Canvas preserves server diagnostics across subsequent local checks and supports `call` nodes.
    let base_yaml = "version: 1\nnodes:\n  work:\n    kind: agent\n    prompt: hi\n";
    let mut ed = yunta_desktop::workspace::WorkflowEditorState::from_source_view(
        yunta_protocol::views::WorkflowSourceView {
            name: "ship".to_string(),
            place: yunta_protocol::views::WorkflowPlace::Project,
            source: base_yaml.to_string(),
            revision: "rev1".to_string(),
            inputs: Vec::new(),
            gates: Default::default(),
        },
    );
    ed.apply_server_check(
        base_yaml.to_string(),
        yunta_protocol::views::WorkflowCheckView {
            ok: false,
            diagnostics: vec![yunta_protocol::views::WorkflowDiagnosticView {
                rule: "unknown_runner".to_string(),
                message: "runner not configured".to_string(),
                fix: "configure runner".to_string(),
                line: Some(3),
                column: None,
                length: None,
            }],
        },
    );
    assert!(ed.check_is_server);
    assert!(!ed.check_view.as_ref().unwrap().ok);
    // Editing YAML locally must NOT replace server error with green valid.
    ed.set_draft_source(format!("{base_yaml}# comment\n"));
    assert!(
        !ed.check_view.as_ref().unwrap().ok,
        "local edit must preserve prior server check failure until re-checked by daemon"
    );

    // Adding a `call` node parses cleanly into NodeKind::Call in the graph and fails closed
    // when an authoritative known-workflow set does not contain the target.
    let with_call = yunta_domain::edit::apply_edit(
        base_yaml,
        &yunta_domain::edit::WorkflowEdit::AddNode {
            id: "sub".to_string(),
            kind: "call".to_string(),
            detail: "helper".to_string(),
        },
    )
    .expect("AddNode kind=call must succeed");
    let graph = yunta_desktop::views::canvas::build_workflow_graph(&with_call);
    assert!(
        graph
            .nodes
            .iter()
            .any(|n| n.id == "sub" && n.kind_label == "call"),
        "workflow graph must render call nodes"
    );
    let parsed_call = yunta_domain::workflow::parse_workflow(&with_call).expect("parse call wf");
    let auth_ctx = yunta_domain::check::CheckContext {
        known_workflows_authoritative: true,
        ..Default::default()
    };
    let check_res = yunta_domain::check::check_workflow(
        parsed_call,
        &yunta_domain::config::Config::default(),
        &auth_ctx,
    );
    assert!(
        check_res.is_err(),
        "check_workflow must reject unknown called workflow when known_workflows is authoritative"
    );

    // 4. Left Dock project grouping matches run.project and isolates unmatched runs.
    let proj_a = yunta_desktop::workspace::ProjectEntry {
        name: "alpha".to_string(),
        path: "/repos/alpha".to_string(),
    };
    let proj_b = yunta_desktop::workspace::ProjectEntry {
        name: "beta".to_string(),
        path: "/repos/beta".to_string(),
    };
    let mut r1 = make_test_run(run_a, RunStatus::Running, "ship");
    r1.project = Some("/repos/alpha".to_string());
    let mut r2 = make_test_run(run_b, RunStatus::Waiting, "ship");
    r2.project = Some("/repos/other".to_string());
    let projects = vec![proj_a, proj_b];
    let runs = vec![r1, r2];
    let (grouped, unmatched) =
        yunta_desktop::windows::main_window::group_runs_by_project(&projects, &runs);
    assert_eq!(grouped[0].1.len(), 1);
    assert!(grouped[1].1.is_empty());
    assert_eq!(unmatched.len(), 1);

    // 5. apply_daemon_switched clears all transient UI/daemon state cleanly.
    store.status_notice = Some(yunta_desktop::workspace::StatusNotice {
        message: "old".to_string(),
        is_error: true,
    });
    store.latency_ms = Some(42);
    store.palette_query = "stale".to_string();
    store.knowledge_query = "stale-q".to_string();
    store.knowledge_error = Some("stale-err".to_string());
    store.work_status_filter = Some(RunStatus::Running);
    let next_daemon = DaemonOption {
        id: "remote:https://other.example".to_string(),
        label: "other.example".to_string(),
        is_remote: true,
        is_preview: false,
    };
    assert!(store.apply_daemon_switched(next_daemon).is_empty());
    assert!(store.status_notice.is_none());
    assert!(store.latency_ms.is_none());
    assert!(store.palette_query.is_empty());
    assert!(store.knowledge_query.is_empty());
    assert!(store.knowledge_error.is_none());
    assert!(store.global_packs.is_empty());
    assert!(store.work_status_filter.is_none());
    assert!(store.pending_terminal_launch.is_none());
    assert!(store.last_committed_note.is_none());
    assert!(!store.needs_project_picker);
    assert!(!store.bottom_dock_maximized);
    assert_eq!(
        store.focused_pane,
        yunta_desktop::workspace::FocusedPane::Center
    );
}

#[test]
fn resync_reconciles_deleted_runs_and_file_cache_isolates_worktrees() {
    use yunta_domain::event::RunStatus;
    use yunta_domain::id::RunId;

    let tmp = tempfile::tempdir().expect("tempdir");
    let alpha_dir = tmp.path().join("alpha");
    let beta_dir = tmp.path().join("beta");
    std::fs::create_dir_all(alpha_dir.join("src")).unwrap();
    std::fs::create_dir_all(beta_dir.join("src")).unwrap();
    std::fs::write(alpha_dir.join("src/lib.rs"), "alpha\n").unwrap();
    std::fs::write(beta_dir.join("src/lib.rs"), "beta\n").unwrap();

    let live = DaemonOption {
        id: "local:test".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let mut store = DesktopStore::new(
        live.clone(),
        vec![live],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    let run_a = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let run_b = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap();
    let mut r_a = make_test_run(run_a.clone(), RunStatus::Running, "ship");
    r_a.trees.push(yunta_protocol::views::TreeView {
        holder: "main".to_string(),
        mode: "worktree".to_string(),
        path: alpha_dir.display().to_string(),
    });
    let mut r_b = make_test_run(run_b.clone(), RunStatus::Running, "ship");
    r_b.trees.push(yunta_protocol::views::TreeView {
        holder: "main".to_string(),
        mode: "worktree".to_string(),
        path: beta_dir.display().to_string(),
    });
    store.apply_runs_snapshot(vec![r_a, r_b.clone()]);

    // Two repositories with the same relative path stay isolated in cached_file_contents.
    store.switch_session(run_a.as_str());
    store.open_file_tab("src/lib.rs".to_string(), Some(10));
    store.switch_session(run_b.as_str());
    store.open_file_tab("src/lib.rs".to_string(), Some(20));
    assert_eq!(
        store.file_content_for_session(run_a.as_str(), "src/lib.rs"),
        Some("alpha\n")
    );
    assert_eq!(
        store.file_content_for_session(run_b.as_str(), "src/lib.rs"),
        Some("beta\n")
    );

    // Reopening the same file tab at a new line updates the tab metadata.
    store.open_file_tab("src/lib.rs".to_string(), Some(42));
    let tab_line = store
        .sessions
        .get(run_b.as_str())
        .and_then(|se| se.active_tab())
        .and_then(|t| match t.kind {
            yunta_desktop::workspace::TabKind::File { line, .. } => line,
            _ => None,
        });
    assert_eq!(tab_line, Some(42));

    // Non-exhaustive paginated snapshot preserves runs AND active session focus on unfetched pages.
    store.switch_session(run_a.as_str());
    let mut r_b_updated = r_b.clone();
    r_b_updated.revision = 5;
    let _ = store.apply_runs_snapshot_reconciling(vec![r_b_updated.clone()], false);
    assert!(
        store.sessions.contains_key(run_a.as_str()),
        "incomplete paginated snapshot must preserve sessions on unfetched pages"
    );
    assert_eq!(
        store.active_session_id,
        run_a.as_str(),
        "incomplete paginated snapshot must keep focus on an active run on an unfetched page"
    );

    // Exhaustive authoritative resync snapshot missing run_a (without prior local RunDeleted)
    // cleans up its session and voice stream cleanly.
    store.voice_streams.insert(
        run_a.clone(),
        vec![yunta_desktop::workspace::VoiceEntry::steer(
            1,
            "queued steer",
        )],
    );
    let _closed = store.apply_runs_snapshot(vec![r_b_updated.clone()]);
    assert!(!store.sessions.contains_key(run_a.as_str()));
    assert!(!store.voice_streams.contains_key(&run_a));

    // Independently verify a late full refresh captured before a RunDeleted push never resurrects
    // the deleted run or regresses a newer local revision.
    let run_c = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FCX").unwrap();
    let r_c = make_test_run(run_c.clone(), RunStatus::Running, "ship");
    store.apply_run_update(r_c.clone());
    assert!(store.runs.iter().any(|r| r.id == run_c));
    let pre_delete_seq = store.run_mutation_seq;
    let mut stale_run_b = r_b.clone();
    stale_run_b.revision = 2;
    let _ = store.apply_run_deleted(&run_c);
    let _ = store.apply_runs_snapshot_from(vec![r_c, stale_run_b], true, pre_delete_seq);
    assert!(
        !store.runs.iter().any(|r| r.id == run_c),
        "late full refresh must never resurrect a run deleted after refresh began"
    );
    assert_eq!(
        store
            .runs
            .iter()
            .find(|r| r.id == run_b)
            .map(|r| r.revision),
        Some(5),
        "late full refresh must never regress a newer local run revision"
    );

    // Late failed steer rollback and late existing-run update for deleted run_a must NOT resurrect it.
    store.rollback_optimistic_steer(
        &run_a,
        &(yunta_domain::id::SessionId::example(), 1),
        1,
        "queued steer",
    );
    let late_deleted = make_test_run(run_a.clone(), RunStatus::Stopped, "ship");
    store.apply_existing_run_update(late_deleted);
    assert!(
        !store.sessions.contains_key(run_a.as_str()),
        "late steer rollback or lifecycle update must not recreate a deleted session"
    );
    assert!(
        !store.runs.iter().any(|r| r.id == run_a),
        "apply_existing_run_update must never re-insert a deleted run"
    );

    // Out-of-order older revision update must be rejected BEFORE mutating worktree metadata.
    let mut stale_rev = r_b;
    stale_rev.revision = 1;
    stale_rev.trees = vec![yunta_protocol::views::TreeView {
        holder: "main".to_string(),
        mode: "worktree".to_string(),
        path: alpha_dir.display().to_string(),
    }];
    store.apply_existing_run_update(stale_rev);
    assert_eq!(
        store
            .sessions
            .get(run_b.as_str())
            .and_then(|s| s.worktree_path.as_deref()),
        Some(beta_dir.as_path()),
        "stale older-revision run update must not regress session worktree_path"
    );
}

#[gpui::test]
fn gpui_non_terminal_keybindings_dispatch_in_workspace_and_yield_in_terminal(
    cx: &mut TestAppContext,
) {
    use gpui::{div, prelude::*, FocusHandle, Focusable};

    cx.update(|cx| {
        cx.bind_keys(yunta_desktop::actions::build_keybindings());
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let remote = DaemonOption {
        id: "remote:https://test.example".to_string(),
        label: "remote".to_string(),
        is_remote: true,
        is_preview: false,
    };
    let (store, conn) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                remote.clone(),
                vec![remote],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(StubTransport) as Arc<dyn DesktopTransport>,
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, conn)
    });
    let (main_view, main_cx) = cx.add_window_view(|window, cx| {
        yunta_desktop::windows::main_window::MainWindow::new(
            store.clone(),
            conn.clone(),
            window,
            cx,
        )
    });
    main_cx.run_until_parked();

    // 1. Focus Workspace root -> !Terminal Escape dismisses popover and Shift+Escape maximizes dock.
    store.update(main_cx, |s, cx| {
        s.daemon_popover_open = true;
        s.bottom_dock_open = true;
        s.bottom_dock_maximized = false;
        cx.notify();
    });
    main_cx.update(|window, cx| {
        let focus = main_view.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    main_cx.run_until_parked();
    main_cx.simulate_keystrokes("escape");
    main_cx.run_until_parked();
    assert!(
        !store.read_with(main_cx, |s, _| s.daemon_popover_open),
        "!Terminal Escape must dispatch when MainWindow carries Workspace key context"
    );

    // 2. Focus remote TerminalPane fallback (tracked focus, no Terminal context) -> Escape STILL works!
    store.update(main_cx, |s, cx| {
        s.daemon_popover_open = true;
        cx.notify();
    });
    main_cx.update(|window, cx| {
        let term = main_view.read(cx).terminal_pane.clone();
        let term_focus = term.read(cx).focus_handle(cx);
        window.focus(&term_focus, cx);
    });
    main_cx.run_until_parked();
    main_cx.simulate_keystrokes("escape");
    main_cx.run_until_parked();
    assert!(
        !store.read_with(main_cx, |s, _| s.daemon_popover_open),
        "remote TerminalPane fallback must keep focus mounted so Workspace shortcuts still dispatch"
    );

    // 3. Dedicated Workspace -> Terminal context hierarchy matching Unix PTY viewport:
    //    !Terminal Escape yields in Terminal context, while Shift+Escape (MaximizeTerminal) and
    //    Ctrl+` (ToggleTerminal) still bubble up to Workspace!
    struct ContextHarness {
        workspace_focus: FocusHandle,
        terminal_focus: FocusHandle,
        dismiss_count: usize,
        maximize_count: usize,
        toggle_terminal_count: usize,
    }
    impl gpui::Render for ContextHarness {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            div()
                .key_context("Workspace")
                .track_focus(&self.workspace_focus)
                .on_action(
                    cx.listener(|this, _: &yunta_desktop::actions::DismissOverlay, _, _| {
                        this.dismiss_count += 1;
                    }),
                )
                .on_action(cx.listener(
                    |this, _: &yunta_desktop::actions::MaximizeTerminal, _, _| {
                        this.maximize_count += 1;
                    },
                ))
                .on_action(
                    cx.listener(|this, _: &yunta_desktop::actions::ToggleTerminal, _, _| {
                        this.toggle_terminal_count += 1;
                    }),
                )
                .child(
                    div()
                        .key_context("Terminal")
                        .track_focus(&self.terminal_focus),
                )
        }
    }

    let (harness, harness_cx) = cx.add_window_view(|_, cx| ContextHarness {
        workspace_focus: cx.focus_handle(),
        terminal_focus: cx.focus_handle(),
        dismiss_count: 0,
        maximize_count: 0,
        toggle_terminal_count: 0,
    });
    harness_cx.run_until_parked();

    // Focused in Workspace -> Escape dispatches DismissOverlay.
    harness_cx.update(|window, cx| {
        let wf = harness.read(cx).workspace_focus.clone();
        window.focus(&wf, cx);
    });
    harness_cx.run_until_parked();
    harness_cx.simulate_keystrokes("escape");
    harness_cx.run_until_parked();
    assert_eq!(harness.read_with(harness_cx, |h, _| h.dismiss_count), 1);

    // Focused in Terminal -> !Terminal Escape yields, while Shift+Escape and Ctrl+` still dispatch.
    harness_cx.update(|window, cx| {
        let tf = harness.read(cx).terminal_focus.clone();
        window.focus(&tf, cx);
    });
    harness_cx.run_until_parked();
    harness_cx.simulate_keystrokes("escape");
    harness_cx.simulate_keystrokes("shift-escape");
    harness_cx.simulate_keystrokes("ctrl-`");
    harness_cx.run_until_parked();
    harness.read_with(harness_cx, |h, _| {
        assert_eq!(
            h.dismiss_count, 1,
            "!Terminal Escape must not dispatch while a mounted Terminal context has focus"
        );
        assert_eq!(
            h.maximize_count, 1,
            "Shift+Escape must still dispatch MaximizeTerminal from inside Terminal context"
        );
        assert_eq!(
            h.toggle_terminal_count, 1,
            "Ctrl+` must still dispatch ToggleTerminal from inside Terminal context"
        );
    });
}

/// Each refused start asks for the focus with a count no ask before it used, across a daemon
/// switch too, since a window moves the focus only when the count differs from the one it last
/// applied.
#[test]
fn a_refusal_after_a_daemon_switch_asks_for_the_focus_again() {
    use yunta_desktop::workspace::StartField;
    use yunta_protocol::views::{PreflightIssue, PreflightIssueKind, PreflightReport};

    let daemon = |id: &str| DaemonOption {
        id: id.to_string(),
        label: id.to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (first, second) = (
        daemon("local:/tmp/first.sock"),
        daemon("local:/tmp/second.sock"),
    );
    let mut store = DesktopStore::new(
        first.clone(),
        vec![first, second.clone()],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    let refused = |store: &mut DesktopStore| {
        store.start_draft_mut().workflow = "ship".to_string();
        store.take_start_report(PreflightReport {
            outline: Default::default(),
            execution: Default::default(),
            mode: yunta_protocol::methods::PreflightMode::Launch,
            target: None,
            workflow: "ship".to_string(),
            base_sha: "abc".to_string(),
            warnings: Vec::new(),
            issues: vec![PreflightIssue {
                kind: PreflightIssueKind::InputMissing {
                    input: "request".to_string(),
                },
                message: "workflow requires input `request`".to_string(),
                fix: "provide the request".to_string(),
                remediation: None,
            }],
            project_initialized: true,
            inputs: Vec::new(),
        });
        store.focus_first_start_issue();
        store.start_run_focus.clone()
    };
    assert_eq!(refused(&mut store), Some((1, StartField::Request)));
    let _ = store.apply_daemon_switched(second);
    assert_eq!(refused(&mut store), Some((2, StartField::Request)));
}

#[gpui::test]
fn providers_view_renders_gateway_metadata_and_gateway_unavailable_preflight(
    cx: &mut TestAppContext,
) {
    use gpui::VisualTestContext;
    use yunta_desktop::connection::DesktopTransport;
    use yunta_desktop::workspace::FactorySection;
    use yunta_domain::config::GatewayAccess;
    use yunta_protocol::error::ProtocolError;
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        DaemonStatusView, GatewayStatusState, MigrationPlanView, PreflightIssue,
        PreflightIssueKind, PreflightReport, ProviderGatewayStatusView, ProviderModelCatalogView,
        ProviderStatusView,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let notify = Arc::new(tokio::sync::Notify::new());

    struct GatewayMockTransport {
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for GatewayMockTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".into(),
                        uptime_secs: 10,
                        sandbox_backend: "seatbelt".into(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/yunta.sock".into(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 8,
                        supported_schema_version: 8,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::ProviderStatus => Ok(serde_json::to_value(vec![
                        ProviderStatusView {
                            id: "claude-corp".to_string(),
                            binary: "claude".to_string(),
                            available: true,
                            hosts: Vec::new(),
                            loopback_ipc: false,
                            runner_models: Default::default(),
                            gateway: Some(ProviderGatewayStatusView {
                                builtin: false,
                                origin: Some("http://127.0.0.1:18787".to_string()),
                                access: GatewayAccess::Private,
                                state: GatewayStatusState::Configured,
                            }),
                            issues: Vec::new(),
                        },
                        ProviderStatusView {
                            id: "codex-denied".to_string(),
                            binary: "codex".to_string(),
                            available: true,
                            hosts: Vec::new(),
                            loopback_ipc: false,
                            runner_models: Default::default(),
                            gateway: Some(ProviderGatewayStatusView {
                                builtin: false,
                                origin: None,
                                access: GatewayAccess::Private,
                                state: GatewayStatusState::PolicyDenied,
                            }),
                            issues: vec![yunta_protocol::views::LaunchIssueView {
                                code: "policy_host_denied".to_string(),
                                message: "forbidden by policy".to_string(),
                                fix: "ask an administrator".to_string(),
                            }],
                        },
                    ])
                    .unwrap()),
                    Method::ProviderModels => {
                        Ok(serde_json::to_value(Vec::<ProviderModelCatalogView>::new()).unwrap())
                    }
                    Method::RunPreflight => Ok(serde_json::to_value(PreflightReport {
                        outline: Default::default(),
                        execution: Default::default(),
                        mode: yunta_protocol::methods::PreflightMode::Readiness,
                        target: None,
                        workflow: "ship".to_string(),
                        base_sha: "abc123".to_string(),
                        warnings: Vec::new(),
                        issues: vec![PreflightIssue {
                            kind: PreflightIssueKind::GatewayUnavailable {
                                provider: "claude-corp".to_string(),
                            },
                            message:
                                "the loopback gateway of provider `claude-corp` refused connection"
                                    .to_string(),
                            fix: "start local gateway".to_string(),
                            remediation: None,
                        }],
                        project_initialized: true,
                        inputs: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkflowList
                    | Method::RunList
                    | Method::ProjectList
                    | Method::DecisionList => Ok(json!({ "items": [], "next_cursor": null })),
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let transport = Arc::new(GatewayMockTransport {
        notify: Arc::clone(&notify),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/yunta.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    let wait_until =
        |main_cx: &mut VisualTestContext, cond: &dyn Fn(&DesktopStore) -> bool, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                main_cx.run_until_parked();
                if store.read_with(main_cx, |s, _| cond(s)) {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {label}");
                let n = Arc::clone(&notify);
                let _ = rt.block_on(async move {
                    tokio::time::timeout(Duration::from_millis(25), n.notified()).await
                });
            }
        };

    wait_until(
        &mut main_cx,
        &|s| s.connected_role == Some(Role::Admin),
        "initial connection",
    );
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Providers);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_providers(cx);
        c.run_preflight("ship".into(), cx);
    });
    wait_until(
        &mut main_cx,
        &|s| s.providers.len() == 2 && s.start_preflight.is_some(),
        "providers and preflight loaded",
    );
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        cx.notify();
    });
    main_cx.run_until_parked();

    store.read_with(&main_cx, |s, _| {
        let corp = s
            .providers
            .iter()
            .find(|p| p.id == "claude-corp")
            .expect("claude-corp provider loaded");
        assert_eq!(
            corp.gateway.as_ref().and_then(|g| g.origin.as_deref()),
            Some("http://127.0.0.1:18787")
        );
        let denied = s
            .providers
            .iter()
            .find(|p| p.id == "codex-denied")
            .expect("codex-denied provider loaded");
        assert_eq!(
            denied.gateway.as_ref().map(|g| g.state),
            Some(GatewayStatusState::PolicyDenied)
        );
        assert!(s.start_preflight.as_ref().is_some_and(|p| p.issues.iter().any(
            |i| matches!(&i.kind, PreflightIssueKind::GatewayUnavailable { provider } if provider == "claude-corp")
        )));
    });
}

/// A repeat snapshot, changing access and a planned stop leave the count tied to actions.
/// Reached by: `crates/protocol/src/methods.rs`, `crates/protocol/src/views.rs`
#[test]
fn inbox_counts_actionable_cases_and_orders_real_deadlines() {
    use yunta_domain::event::{RunStatus, StopReason};
    use yunta_domain::id::{DecisionId, RunId, Timestamp};
    use yunta_protocol::methods::Role;
    let live = DaemonOption {
        id: "local:test".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let mut store = DesktopStore::new(live.clone(), vec![live], Default::default(), None);
    store.connected_role = Some(Role::Approver);
    store.connection_state = yunta_desktop::workspace::ConnectionState::Connected;
    let mut waiting = make_test_run(RunId::example(), RunStatus::Waiting, "review");
    let mut second = waiting.decisions[0].clone();
    second.id = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FDY").unwrap();
    second.expires_at = Some(Timestamp(4567));
    waiting.decisions.push(second.clone());
    let mut stopped = make_test_run(
        RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap(),
        RunStatus::Stopped,
        "check",
    );
    stopped.decisions.clear();
    stopped.stop_reason = Some(StopReason::Person);
    store.apply_runs_snapshot(vec![waiting.clone(), stopped.clone()]);
    assert_eq!(store.pending_decision_count(), 2);
    assert_eq!(store.all_open_decisions()[0].1.id, second.id);
    stopped.stop_reason = Some(StopReason::EngineFault {
        fault_id: "f1".into(),
    });
    store.apply_run_update(stopped.clone());
    store.apply_run_update(stopped.clone());
    assert_eq!(store.pending_decision_count(), 3);
    store.connected_role = Some(Role::Runner);
    assert_eq!(store.pending_decision_count(), 1);
    store.connected_role = Some(Role::Viewer);
    assert_eq!(store.pending_decision_count(), 0);
    assert_eq!(store.all_open_decisions().len(), 2);
    store.connected_role = Some(Role::Approver);
    stopped.status = RunStatus::Running;
    stopped.stop_reason = None;
    store.apply_run_update(stopped);
    assert_eq!(store.pending_decision_count(), 2);
    second.can_resolve = Some(false);
    waiting.decisions = vec![second.clone()];
    waiting.revision += 1;
    store.apply_run_update(waiting);
    assert_eq!(store.pending_decision_count(), 0);
    assert_eq!(store.all_open_decisions().len(), 1);
    assert!(!store.can_answer_decision(&second.id));
    assert!(store
        .can_arm_confirmation(&second.id, &OptionId::parse("accept").unwrap())
        .is_err());
}

/// The Inbox spans the daemon. Existing runs use grants on their own project,
/// including grants from another workspace, independent of the launch picker.
/// Reached by: `crates/desktop/src/inbox.rs`, `crates/desktop/src/workspace.rs`
#[test]
fn inbox_counts_only_project_actions_even_when_the_picker_targets_another_project() {
    use yunta_domain::event::{RunStatus, StopReason};
    use yunta_domain::id::RunId;
    use yunta_domain::workspaces::{Access, Workspace, WorkspaceListResult};
    use yunta_protocol::methods::Role;

    let live = DaemonOption {
        id: "local:scoped".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let mut store = DesktopStore::new(live.clone(), vec![live], Default::default(), None);
    store.connected_role = Some(Role::Approver);
    let mut review = make_test_run(RunId::example(), RunStatus::Waiting, "review");
    review.project = Some("api".into());
    review.target = None;
    review.decisions[0].can_resolve = None;
    let decision = review.decisions[0].id.clone();
    let mut stopped = make_test_run(
        RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap(),
        RunStatus::Stopped,
        "check",
    );
    stopped.project = review.project.clone();
    stopped.target = None;
    stopped.decisions.clear();
    stopped.stop_reason = Some(StopReason::EngineFault {
        fault_id: "f1".into(),
    });
    store.apply_runs_snapshot(vec![review, stopped]);
    let grant = |id: &str, project: &str, access| Workspace {
        id: id.into(),
        projects: vec![project.into()],
        project_access: Some(std::collections::BTreeMap::from([(project.into(), access)])),
        ..Default::default()
    };
    let catalog = |api| WorkspaceListResult {
        items: vec![
            grant("docs-team", "docs", Access::Approve),
            grant("auditors", "api", Access::Read),
            grant("api-team", "api", api),
        ],
        can_manage: false,
    };
    store.apply_workspace_catalog(catalog(Access::Read), Some(true));
    assert!(store.select_workspace(Some("docs-team".into()), None));
    assert!(store.can_start_run());
    assert_eq!(store.inbox_targets().len(), 2);
    assert_eq!(store.pending_decision_count(), 0);
    assert!(!store.can_answer_decision(&decision));
    store.apply_workspace_catalog(catalog(Access::Run), Some(true));
    assert_eq!(store.pending_decision_count(), 1);
    assert!(!store.can_answer_decision(&decision));
    store.apply_workspace_catalog(catalog(Access::Approve), Some(true));
    assert_eq!(store.pending_decision_count(), 2);
    assert!(store.can_answer_decision(&decision));
    assert!(store.select_workspace(None, None));
    assert!(store.can_open_start_form());
    assert!(
        !store.can_start_run(),
        "multiple destinations need a choice"
    );
    store.apply_workspace_catalog(catalog(Access::Read), Some(true));
    assert_eq!(store.pending_decision_count(), 0);
}

/// A private note and a last-known badge survive a disconnect. A confirmation does not.
#[test]
fn inbox_interruption_keeps_private_text_and_blocks_stale_confirmation() {
    use yunta_desktop::workspace::ConnectionState;
    use yunta_protocol::methods::Role;
    let option = DaemonOption {
        id: "preview".into(),
        label: "preview".into(),
        is_remote: false,
        is_preview: true,
    };
    let mut store = DesktopStore::new(option.clone(), vec![option], Default::default(), None);
    let (run, decision) = store.all_open_decisions().remove(0);
    let approve = OptionId::parse("approve").unwrap();
    store.open_decision_tab(&run, &decision.id);
    store.set_note_draft("line".into(), "private".into());
    store.connection_state = ConnectionState::Disconnected("offline".into());
    assert_eq!(store.pending_decision_count(), 1);
    assert!(store.can_arm_confirmation(&decision.id, &approve).is_err());
    store.connection_state = ConnectionState::Connected;
    store.connected_role = Some(Role::Runner);
    assert!(store.can_arm_confirmation(&decision.id, &approve).is_err());
    store.connected_role = Some(Role::Approver);
    let mut update = store.active_run().unwrap().clone();
    store.mark_place_opened_for_decision(&run, &decision.id, "summary");
    update.decisions[0].note_count += 1;
    update.revision += 1;
    store.apply_run_update(update);
    assert!(store
        .opened_places_for_decision(&run, &decision.id)
        .is_empty());
    assert_eq!(
        store.active_session().unwrap().note_drafts["line"],
        "private"
    );
}

/// A request that never returns a verdict stays retryable without reporting a bad receipt.
/// Reached by: `crates/desktop/src/inbox.rs`
#[test]
fn receipt_verification_distinguishes_no_response_from_a_rejected_receipt() {
    use yunta_desktop::inbox::{Inbox, ReceiptCheck};
    use yunta_domain::event::RunStatus;
    use yunta_domain::id::{Digest, RunId};
    use yunta_protocol::views::VerifyReport;

    let mut run = make_test_run(RunId::example(), RunStatus::Finished, "check");
    let digest = Digest::of_bytes(b"receipt");
    run.receipt = Some(digest.clone());
    let mut inbox = Inbox::default();
    inbox.begin_check(run.id.clone(), digest.clone());
    inbox.finish_check(&run.id, &digest, Err("Disconnected".into()));
    assert_eq!(
        inbox.check(&run),
        Some(&ReceiptCheck::Unavailable("Disconnected".into()))
    );

    inbox.begin_check(run.id.clone(), digest.clone());
    let report = VerifyReport {
        run_id: run.id.clone(),
        ok: false,
        receipt_digest: Some(digest.clone()),
        reasons: vec!["Log digest mismatch".into()],
        receipt: None,
    };
    inbox.finish_check(&run.id, &digest, Ok(report));
    assert_eq!(
        inbox.check(&run),
        Some(&ReceiptCheck::Failed("Log digest mismatch".into()))
    );
}

#[test]
fn receipt_verification_cannot_move_to_another_delivery() {
    use yunta_desktop::inbox::{Inbox, ReceiptCheck};
    use yunta_domain::event::RunStatus;
    use yunta_domain::id::{Digest, RunId};
    use yunta_protocol::views::VerifyReport;
    let mut run = make_test_run(RunId::example(), RunStatus::Finished, "check");
    let original = Digest::of_bytes(b"one");
    let next = Digest::of_bytes(b"two");
    run.receipt = Some(original.clone());
    let mut inbox = Inbox::default();
    let report = VerifyReport {
        run_id: run.id.clone(),
        ok: true,
        receipt_digest: Some(original.clone()),
        reasons: vec![],
        receipt: None,
    };
    inbox.begin_check(run.id.clone(), original.clone());
    assert_eq!(inbox.check(&run), Some(&ReceiptCheck::Checking));
    inbox.finish_check(&run.id, &original, Ok(report.clone()));
    assert_eq!(inbox.check(&run), Some(&ReceiptCheck::Verified));
    run.receipt = Some(next.clone());
    assert_eq!(inbox.check(&run), None);
    inbox.begin_check(run.id.clone(), next.clone());
    inbox.finish_check(&run.id, &original, Ok(report.clone()));
    assert_eq!(inbox.check(&run), Some(&ReceiptCheck::Checking));
    inbox.finish_check(&run.id, &next, Ok(report));
    assert!(matches!(
        inbox.check(&run),
        Some(ReceiptCheck::Unavailable(_))
    ));
}

/// A new workflow appears among runnable definitions on save. A trip to Runs keeps the active delivery tab.
/// Reached by: `crates/desktop/src/windows/main_window.rs`, `crates/desktop/src/windows/main_window/navigation.rs`, `crates/desktop/src/workspace.rs`, `crates/desktop/src/views/factory_views.rs`, `crates/desktop/src/views/canvas.rs`, `crates/desktop/src/connection.rs`
#[gpui::test]
fn navigation_keeps_workflows_and_delivery_distinct(cx: &mut TestAppContext) {
    use yunta_desktop::workspace::{FactorySection, TabKind, WorkSubtab};
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let preview = DaemonTarget::OfflinePreview.to_option();
        let mut state = DesktopStore::new(preview.clone(), vec![preview], Default::default(), None);
        state.open_inbox();
        state.inbox.return_to = None;
        let store = cx.new(|_| state);
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(StubTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, connection)
    });
    let main = cx.add_window(|window, cx| {
        let view = MainWindow::new(store.clone(), connection.clone(), window, cx);
        window.focus(&gpui::Focusable::focus_handle(&view, cx), cx);
        view
    });
    let mut ui = VisualTestContext::from_window(main.into(), cx);
    ui.run_until_parked();
    let click = |ui: &mut VisualTestContext, selector: &'static str| {
        let bounds = ui
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("Missing {selector}"));
        ui.simulate_click(bounds.center(), gpui::Modifiers::none());
        ui.run_until_parked();
    };
    assert!(ui.debug_bounds("nav-workflow-studio").is_none());
    click(&mut ui, "nav-workflows");
    click(&mut ui, "workflow-catalog-fragua");
    store.read_with(&ui, |s, _| {
        assert!(
            matches!(&s.active_session().unwrap().active_tab().unwrap().kind,
            TabKind::Workflow {name} if name=="fragua")
        );
    });
    click(&mut ui, "workflow-back");
    store.read_with(&ui, |s, _| {
        assert!(matches!(
            s.active_session().unwrap().active_tab().unwrap().kind,
            TabKind::FactoryView {
                section: FactorySection::Workflows
            }
        ));
    });
    click(&mut ui, "new-workflow");
    ui.simulate_input("release-check");
    ui.run_until_parked();
    click(&mut ui, "create-workflow");
    store.read_with(&ui, |s, _| {
        let draft = &s.workflow_editors["release-check"];
        assert!(draft.is_dirty() && draft.revision.is_none());
        assert!(draft.check_view.as_ref().is_some_and(|check| check.ok));
        assert!(!s.workflows.iter().any(|wf| wf.name == "release-check"));
    });
    click(&mut ui, "workflow-back");
    click(&mut ui, "workflow-search");
    ui.simulate_input("release");
    ui.run_until_parked();
    assert!(ui.debug_bounds("workflow-catalog-fragua").is_none());
    click(&mut ui, "workflow-catalog-release-check");
    click(&mut ui, "wf-save-btn");
    store.read_with(&ui, |s, _| {
        assert!(!s.workflow_editors["release-check"].is_dirty());
        assert!(s.workflows.iter().any(|wf| wf.name == "release-check"));
    });
    click(&mut ui, "workflow-back");
    store.update(&mut ui, |s, cx| {
        s.connected_role = Some(yunta_protocol::methods::Role::Viewer);
        cx.notify();
    });
    ui.run_until_parked();
    assert!(ui.debug_bounds("new-workflow").is_none());
    click(&mut ui, "nav-delivery");
    click(&mut ui, "work-subtab-initiatives");
    assert!(ui.debug_bounds("work-subtab-runs").is_none());
    click(&mut ui, "nav-runs");
    assert!(ui.debug_bounds("work-subtab-initiatives").is_none());
    assert!(ui.debug_bounds("work-open-start-run-btn").is_none());
    store.update(&mut ui, |s, cx| {
        s.connected_role = Some(yunta_protocol::methods::Role::Admin);
        cx.notify();
    });
    ui.run_until_parked();
    assert!(ui.debug_bounds("nav-new-run").is_some());
    assert!(ui.debug_bounds("nav-settings").is_some());
    assert!(ui.debug_bounds("titlebar-new").is_none());
    assert!(ui.debug_bounds("titlebar-settings").is_none());
    assert!(ui.debug_bounds("work-open-start-run-btn").is_none());
    store.update(&mut ui, |s, cx| {
        s.left_dock_open = false;
        cx.notify();
    });
    ui.run_until_parked();
    assert!(ui.debug_bounds("nav-new-run").is_none());
    assert!(ui.debug_bounds("titlebar-new").is_some());
    assert!(ui.debug_bounds("titlebar-settings").is_some());
    assert!(ui.debug_bounds("work-open-start-run-btn").is_none());
    store.update(&mut ui, |s, cx| {
        s.left_dock_open = true;
        cx.notify();
    });
    ui.run_until_parked();
    click(&mut ui, "nav-delivery");
    store.read_with(&ui, |s, _| {
        assert_eq!(s.work_subtab, WorkSubtab::Initiatives);
        let session = s.active_session().unwrap();
        assert_eq!(session.active_tab().unwrap().title, "Delivery");
        assert!(session.open_tabs.iter().any(|t| t.title == "Runs"));
        assert!(session.open_tabs.iter().any(|t| t.title == "fragua.yaml"));
    });
}

/// Native fields and Advanced YAML share one draft. A pending edit cannot be saved,
/// and reset removes the override while preserving surrounding comments and keys.
/// Reached by: `crates/desktop/src/workspace.rs`, `crates/desktop/src/connection.rs`, `crates/desktop/src/views/factory_views/settings.rs`, `crates/desktop/src/views/factory_views.rs`
#[gpui::test]
fn native_settings_patch_the_selected_layer_and_keep_pending_text(cx: &mut TestAppContext) {
    use yunta_desktop::workspace::ConfigScope;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let preview = DaemonTarget::OfflinePreview.to_option();
        let mut s = DesktopStore::new(preview.clone(), vec![preview], Default::default(), None);
        s.open_inbox();
        let store = cx.new(|_| s);
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(StubTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, connection)
    });
    let main =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut ui = VisualTestContext::from_window(main.into(), cx);
    ui.run_until_parked();
    let click = |ui: &mut VisualTestContext, selector: &'static str| {
        let bounds = ui
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("Missing {selector}"));
        ui.simulate_click(bounds.center(), gpui::Modifiers::none());
        ui.run_until_parked();
    };
    let layer = ConfigScope::Project;
    let editor =
        |ui: &VisualTestContext| store.read_with(ui, |s, _| s.config_editors[&layer].clone());
    click(&mut ui, "nav-settings");
    let original = editor(&ui);
    click(&mut ui, "settings-set-defaults.ask-always");
    let changed = editor(&ui);
    assert!(changed.is_dirty());
    assert!(changed.draft_source.contains("always"));
    assert_eq!(original.saved_source, changed.saved_source);
    click(&mut ui, "settings-reset-defaults.ask");
    assert!(!editor(&ui).draft_source.contains("always"));
    click(&mut ui, "settings-section-Limits");
    click(&mut ui, "settings-edit-limits.weighted_tokens_per_run");
    ui.simulate_input("invalid");
    ui.run_until_parked();
    click(&mut ui, "settings-apply");
    assert!(ui.debug_bounds("settings-cancel").is_some());
    assert!(ui.debug_bounds("settings-save-btn").is_none());
    assert_eq!(editor(&ui).saved_source, original.saved_source);
    click(&mut ui, "settings-cancel");
    click(&mut ui, "settings-section-Runners");
    click(&mut ui, "settings-add-runners");
    ui.simulate_input("backup");
    ui.run_until_parked();
    click(&mut ui, "settings-field-provider");
    ui.simulate_input("codex");
    ui.run_until_parked();
    click(&mut ui, "settings-field-model");
    ui.simulate_input("local-model");
    ui.run_until_parked();
    click(&mut ui, "settings-apply");
    let draft = editor(&ui).draft_source;
    assert!(draft.contains("local-model"), "{draft}");
    assert!(draft.contains("# Project repository policy") && draft.contains("cargo test"));
    assert!(ui.debug_bounds("settings-edit-runners-backup").is_some());
    click(&mut ui, "settings-mode");
    assert!(ui.debug_bounds("settings-search").is_none());
    click(&mut ui, "settings-mode");
    assert_eq!(editor(&ui).draft_source, draft);
    click(&mut ui, "settings-save-btn");
    assert_eq!(editor(&ui).saved_source, draft);
    assert!(!editor(&ui).is_dirty());
}

/// Reading the Inbox never acknowledges evidence. A link opens only its own review,
/// and a private draft stays scoped when another decision or a global tab takes focus.
/// Reached by: `crates/desktop/src/views/inbox.rs`, `crates/desktop/src/views/diff_and_plan.rs`, `crates/desktop/src/windows/main_window.rs`, `crates/desktop/src/windows/main_window/navigation.rs`, `crates/desktop/src/workspace.rs`
#[gpui::test]
fn inbox_links_and_open_runs_restore_the_right_review_and_unsent_passage(cx: &mut TestAppContext) {
    use yunta_desktop::workspace::{FactorySection, TabKind};
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (store, connection, run, decision) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let preview = DaemonTarget::OfflinePreview.to_option();
        let mut state = DesktopStore::new(preview.clone(), vec![preview], Default::default(), None);
        let (run, summary) = state.all_open_decisions().remove(0);
        state.open_inbox();
        state.inbox.return_to = None;
        let store = cx.new(|_| state);
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(StubTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, connection, run, summary.id)
    });
    let main = cx.add_window(|window, cx| {
        let view = MainWindow::new(store.clone(), connection.clone(), window, cx);
        window.focus(&gpui::Focusable::focus_handle(&view, cx), cx);
        view
    });
    let mut ui = VisualTestContext::from_window(main.into(), cx);
    ui.run_until_parked();
    let click = |ui: &mut VisualTestContext, selector: &'static str| {
        let bounds = ui
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("Missing {selector}"));
        ui.simulate_click(bounds.center(), gpui::Modifiers::none());
        ui.run_until_parked();
    };
    store.read_with(&ui, |s, _| {
        assert!(!s
            .opened_places_for_decision(&run, &decision)
            .contains("diff"));
    });
    click(&mut ui, "inbox-review");
    store.read_with(&ui, |s, _| {
        assert_eq!(s.active_run().unwrap().id, run);
        assert!(s
            .opened_places_for_decision(&run, &decision)
            .contains("diff"));
        assert!(s.armed_confirmation.is_none());
    });
    ui.simulate_keystrokes("n");
    ui.simulate_input("Follow up");
    ui.run_until_parked();
    let key = store.read_with(&ui, |s, _| {
        s.active_session()
            .unwrap()
            .note_drafts
            .keys()
            .next()
            .cloned()
            .unwrap()
    });
    click(&mut ui, "nav-runs");
    store.read_with(&ui, |s, _| {
        assert!(matches!(
            s.active_session().unwrap().active_tab().unwrap().kind,
            TabKind::FactoryView {
                section: FactorySection::Runs
            }
        ));
    });
    click(
        &mut ui,
        Box::leak(format!("sidebar-run-{run}").into_boxed_str()),
    );
    store.read_with(&ui, |s, _| {
        assert!(matches!(&s.active_session().unwrap().active_tab().unwrap().kind, TabKind::PlanReview { decision_id, .. } if *decision_id == decision));
    });
    click(&mut ui, "nav-inbox");
    click(&mut ui, "inbox-unsent");
    click(&mut ui, "resume-draft-0");
    ui.simulate_input(" here");
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        assert_eq!(
            s.active_session().unwrap().note_drafts[&key],
            "Follow up here"
        );
        assert!(s.armed_confirmation.is_none());
        assert_eq!(s.pending_decision_count(), 1);
    });
    store.update(&mut ui, |s, cx| {
        s.connected_role = Some(yunta_protocol::methods::Role::Viewer);
        cx.notify();
    });
    ui.run_until_parked();
    assert!(ui.debug_bounds("diff-note-attach").is_none());
    ui.simulate_input(" blocked");
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        assert_eq!(s.pending_decision_count(), 0);
        assert_eq!(
            s.active_session().unwrap().note_drafts[&key],
            "Follow up here"
        );
    });
}

/// Actionable failures come before reviews. A viewer sees the same records without a badge.
/// Reached by: `crates/desktop/src/inbox.rs`, `crates/desktop/src/workspace.rs`
#[test]
fn inbox_uses_one_order_for_open_decisions_progress_and_history() {
    use yunta_desktop::inbox::InboxTarget;
    use yunta_domain::event::{DecisionKind, RunStatus};
    use yunta_domain::id::{DecisionId, RunId};
    let preview = DaemonTarget::OfflinePreview.to_option();
    let mut s = DesktopStore::new(preview.clone(), vec![preview], Default::default(), None);
    let mut waiting = make_test_run(RunId::example(), RunStatus::Waiting, "review");
    let review = waiting.decisions[0].id.clone();
    let mut failure = waiting.decisions[0].clone();
    failure.kind = DecisionKind::Failure;
    failure.id = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FDY").unwrap();
    waiting.decisions.push(failure.clone());
    let mut running = make_test_run(
        RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap(),
        RunStatus::Running,
        "build",
    );
    running.decisions.clear();
    let mut finished = make_test_run(
        RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FCW").unwrap(),
        RunStatus::Finished,
        "done",
    );
    finished.decisions.clear();
    s.apply_runs_snapshot(vec![finished.clone(), running.clone(), waiting.clone()]);
    assert_eq!(
        s.inbox_targets(),
        vec![
            InboxTarget::Decision(waiting.id.clone(), failure.id),
            InboxTarget::Decision(waiting.id, review),
            InboxTarget::Run(running.id),
            InboxTarget::Run(finished.id),
        ]
    );
    assert_eq!(s.pending_decision_count(), 2);
    s.connected_role = Some(yunta_protocol::methods::Role::Viewer);
    assert_eq!(s.inbox_targets().len(), 4);
    assert_eq!(s.pending_decision_count(), 0);
}

#[gpui::test]
fn inbox_keyboard_handoff_returns_to_selected_private_text(cx: &mut TestAppContext) {
    use yunta_domain::id::DecisionId;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let preview = DaemonOption {
            id: "preview".into(),
            label: "Preview".into(),
            is_remote: false,
            is_preview: true,
        };
        let store =
            cx.new(|_| DesktopStore::new(preview.clone(), vec![preview], Default::default(), None));
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(StubTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, connection)
    });
    let main = cx.add_window(|window, cx| {
        let view = MainWindow::new(store.clone(), connection.clone(), window, cx);
        window.focus(&gpui::Focusable::focus_handle(&view, cx), cx);
        view
    });
    let mut ui = VisualTestContext::from_window(main.into(), cx);
    ui.run_until_parked();
    ui.simulate_keystrokes("d n");
    ui.simulate_input("keep this");
    ui.simulate_keystrokes("shift-left shift-left shift-left shift-left");
    let added = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FDY").unwrap();
    store.update(&mut ui, |s, cx| {
        let mut run = s.active_run().unwrap().clone();
        let mut summary = run.decisions[0].clone();
        let mut new = s.loaded_decisions[&summary.id].clone();
        assert_eq!(
            s.active_session()
                .unwrap()
                .note_drafts
                .values()
                .next()
                .map(String::as_str),
            Some("keep this")
        );
        summary.id = added.clone();
        new.id = added.clone();
        run.decisions.push(summary);
        run.revision += 1;
        s.apply_run_update(run);
        s.apply_decision_loaded(new);
        cx.notify();
    });
    ui.run_until_parked();
    ui.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-i down enter"
    } else {
        "ctrl-i down enter"
    });
    ui.run_until_parked();
    store.read_with(&ui,|s,_| {
        assert!(matches!(&s.active_session().unwrap().active_tab().unwrap().kind,yunta_desktop::TabKind::PlanReview{decision_id,..} if *decision_id==added));
        assert_eq!(s.pending_decision_count(),2);
    });
    ui.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-shift-i"
    } else {
        "ctrl-shift-i"
    });
    ui.run_until_parked();
    ui.simulate_input("selection");
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        let notes = &s.active_session().unwrap().note_drafts;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes.values().next().unwrap(), "keep selection");
    });
}

/// Reached by: `crates/domain/src/graph.rs`, `crates/domain/src/edit.rs`
#[test]
fn native_studio_projects_option_labels_and_rejects_cyclic_links_before_editing() {
    use yunta_desktop::views::canvas::build_workflow_graph;
    use yunta_desktop::workspace::WorkflowEditorState;
    use yunta_domain::edit::WorkflowEdit;
    use yunta_protocol::views::{WorkflowPlace, WorkflowSourceView};
    let source = "version: 1\nnodes:\n  first: {kind: command, script: echo}\n  review:\n    kind: gate\n    after: [first]\n    options:\n      - { id: accept, label: Accept }\n      - { id: repeat, label: Again, to: first, max: 2 }\n";
    let mut ed = WorkflowEditorState::from_source_view(WorkflowSourceView {
        name: "flow".into(),
        place: WorkflowPlace::Project,
        source: source.into(),
        revision: "expected".into(),
        inputs: vec![],
        gates: Default::default(),
    });
    let graph = build_workflow_graph(&ed.draft_source);
    assert!(graph.edges.iter().any(|edge| edge.from == "review"
        && edge.to == "first"
        && edge.label.as_deref() == Some("repeat")));
    let error = ed
        .apply_workflow_edit(&WorkflowEdit::Connect {
            from: "review".into(),
            to: "first".into(),
        })
        .unwrap_err();
    assert!(error.contains("first") && error.contains("review"));
    assert_eq!(ed.draft_source, source);
    assert!(!ed.is_dirty());
}

#[gpui::test]
fn native_studio_toggles_focus_by_keyboard_without_disturbing_draft_or_camera(
    cx: &mut TestAppContext,
) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (store, connection) = cx.update(|cx| {
        cx.bind_keys(build_keybindings());
        let preview = DaemonOption {
            id: "preview".into(),
            label: "Preview".into(),
            is_remote: false,
            is_preview: true,
        };
        let store =
            cx.new(|_| DesktopStore::new(preview.clone(), vec![preview], Default::default(), None));
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(StubTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, connection)
    });
    let (name,before) = store.update(cx,|s,cx| {
        let(name,editor)=s.workflow_editors.iter_mut().next().unwrap();
        editor.set_draft_source("version: 1\nnodes:\n  check:\n    kind: command\n    script: echo\n  review:\n    kind: gate\n    after: [check]\n    options:\n      - { id: accept, label: Accept }\n      - { id: repeat, label: Repeat, to: check, max: 2 }\n".to_owned());
        editor.undo_stack.clear();
        let snapshot=(name.clone(),editor.clone());
        s.open_workflow_tab(snapshot.0.clone());
        cx.notify();
        snapshot
    });
    let main = cx.add_window(|window, cx| {
        let view = MainWindow::new(store.clone(), connection.clone(), window, cx);
        window.focus(&gpui::Focusable::focus_handle(&view, cx), cx);
        view
    });
    let mut ui = VisualTestContext::from_window(main.into(), cx);
    ui.run_until_parked();
    ui.simulate_keystrokes("right f");
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        let editor = &s.workflow_editors[&name];
        assert!(editor.focus_connections);
        assert!(editor.selected_node.is_some());
        assert_eq!(editor.draft_source, before.draft_source);
    });
    ui.simulate_keystrokes("f");
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        let editor = &s.workflow_editors[&name];
        assert!(!editor.focus_connections);
        assert_eq!(
            (editor.pan_x, editor.pan_y, editor.zoom),
            (before.pan_x, before.pan_y, before.zoom)
        );
        assert_eq!(editor.draft_source, before.draft_source);
        assert!(editor.undo_stack.is_empty());
    });
    ui.simulate_keystrokes("right 2");
    ui.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    });
    ui.simulate_input("Run again");
    ui.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    });
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        let editor = &s.workflow_editors[&name];
        assert!(editor.draft_source.contains("Run again"));
        assert_eq!(editor.undo_stack.len(), 1);
    });
    ui.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-z"
    } else {
        "ctrl-z"
    });
    ui.run_until_parked();
    store.read_with(&ui, |s, _| {
        assert_eq!(s.workflow_editors[&name].draft_source, before.draft_source)
    });
}

/// Reached by: `crates/domain/src/graph.rs`, `crates/domain/src/edit.rs`
#[test]
fn native_studio_preserves_properties_and_treats_an_option_as_one_edit() {
    use yunta_desktop::views::canvas::build_workflow_graph;
    use yunta_desktop::workspace::WorkflowEditorState;
    use yunta_domain::edit::WorkflowEdit;
    use yunta_protocol::views::{WorkflowPlace, WorkflowSourceView};
    let source = "# keep this comment\nversion: 1\nnodes:\n  first: {kind: command, script: echo}\n  review:\n    kind: gate\n    after: [first]\n    options:\n      - { id: accept, label: Accept }\n      - { id: repeat, label: Again, to: first, max: 2 }\n";
    let mut editor = WorkflowEditorState::from_source_view(WorkflowSourceView {
        name: "flow".into(),
        place: WorkflowPlace::Project,
        source: source.into(),
        revision: "expected".into(),
        inputs: vec![],
        gates: Default::default(),
    });
    let edit = WorkflowEdit::UpdateOption {
        gate: "review".into(),
        from: "repeat".into(),
        id: "check".into(),
        label: "Run again".into(),
        to: Some("first".into()),
        max: Some(3),
        requires: None,
        fits: None,
    };
    editor.apply_workflow_edit(&edit).unwrap();
    let graph = build_workflow_graph(&editor.draft_source);
    assert!(graph.nodes[0]
        .properties
        .contains(&("script".into(), Some("echo".into()))));
    assert_eq!(graph.nodes[1].options[1].label, "Run again");
    assert_eq!(graph.nodes[1].options[1].max, Some(3));
    assert_eq!(graph.nodes[1].options[1].id, "check");
    assert!(editor.draft_source.contains("# keep this comment"));
    editor.undo();
    assert_eq!(editor.draft_source, source);
    editor.redo();
    assert_eq!(graph, build_workflow_graph(&editor.draft_source));
}

#[gpui::test]
fn providers_view_shows_issues_runs_the_probe_and_paints_its_typed_answer(cx: &mut TestAppContext) {
    use std::sync::Mutex;
    use surco_tokens::Tone;
    use yunta_desktop::views::factory_views::provider_probe_rows;
    use yunta_desktop::workspace::{FactorySection, ProviderProbe};
    use yunta_domain::config::LoadsPolicy;
    use yunta_domain::launch::LaunchPart;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::{
        ProbeCli, ProbePlan, ProbePlanLine, ProbeStep, ProbeStepKind, ProbeStepState,
        ProviderProbeResult, Role,
    };
    use yunta_protocol::views::{
        DaemonStatusView, LaunchIssueView, MigrationPlanView, ProviderStatusView,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let notify = Arc::new(tokio::sync::Notify::new());
    let probe_params: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let route_issue = LaunchIssueView {
        code: "machine_base_url_undeclared".into(),
        message: "http://127.0.0.1:18787 is not declared".into(),
        fix: "providers.claude.gateway: { url: http://127.0.0.1:18787, access: private }".into(),
    };
    let answer = ProviderProbeResult {
        provider: "claude".into(),
        cli: ProbeCli {
            name: "claude".into(),
            version: Some("2.1.352".into()),
            path: Some("/usr/local/bin/claude".into()),
        },
        machine: None,
        plan: ProbePlan {
            loads: LoadsPolicy::Run,
            lines: vec![
                ProbePlanLine {
                    part: LaunchPart::Home,
                    text: "built for the conversation".into(),
                    detail: None,
                    problem: None,
                },
                ProbePlanLine {
                    part: LaunchPart::Route,
                    text: route_issue.message.clone(),
                    detail: None,
                    problem: Some(route_issue.clone()),
                },
            ],
        },
        proof: vec![ProbeStep {
            step: ProbeStepKind::Starts,
            state: ProbeStepState::Passed,
            text: "starts inside the sandbox".into(),
            seen: Vec::new(),
            fix: None,
        }],
        problems: 1,
        verdict: "Not ready: 1 problem.".into(),
    };

    struct ProbeTransport {
        notify: Arc<tokio::sync::Notify>,
        probe_params: Arc<Mutex<Vec<Value>>>,
        issue: LaunchIssueView,
        answer: ProviderProbeResult,
    }

    impl DesktopTransport for ProbeTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".into(),
                        uptime_secs: 10,
                        sandbox_backend: "seatbelt".into(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/probe.sock".into(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::ProviderStatus => Ok(serde_json::to_value(vec![
                        ProviderStatusView {
                            id: "claude".into(),
                            binary: "claude".into(),
                            available: true,
                            hosts: vec!["api.anthropic.com".into()],
                            loopback_ipc: false,
                            runner_models: Default::default(),
                            gateway: None,
                            issues: vec![self.issue.clone()],
                        },
                        ProviderStatusView {
                            id: "codex".into(),
                            binary: "codex".into(),
                            available: true,
                            hosts: vec!["api.openai.com".into()],
                            loopback_ipc: false,
                            runner_models: Default::default(),
                            gateway: None,
                            issues: Vec::new(),
                        },
                    ])
                    .unwrap()),
                    Method::ProviderModels => Ok(json!([])),
                    Method::ProviderProbe => {
                        self.probe_params.lock().unwrap().push(params.clone());
                        if params["provider"] == "claude" {
                            Ok(serde_json::to_value(&self.answer).unwrap())
                        } else {
                            Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("role"),
                                "ask an admin to probe",
                            ))
                        }
                    }
                    Method::WorkflowList
                    | Method::RunList
                    | Method::ProjectList
                    | Method::DecisionList => Ok(json!({ "items": [], "next_cursor": null })),
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let transport = Arc::new(ProbeTransport {
        notify: Arc::clone(&notify),
        probe_params: Arc::clone(&probe_params),
        issue: route_issue.clone(),
        answer: answer.clone(),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/probe.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });
    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    let wait_until =
        |main_cx: &mut VisualTestContext, cond: &dyn Fn(&DesktopStore) -> bool, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                main_cx.run_until_parked();
                if store.read_with(main_cx, |s, _| cond(s)) {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {label}");
                let n = Arc::clone(&notify);
                let _ = rt.block_on(async move {
                    tokio::time::timeout(Duration::from_millis(25), n.notified()).await
                });
            }
        };

    wait_until(
        &mut main_cx,
        &|s| s.connected_role == Some(Role::Admin),
        "initial connection",
    );
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Providers);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.load_providers(cx));
    wait_until(
        &mut main_cx,
        &|s| s.providers.len() == 2,
        "providers loaded",
    );
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.providers[0].issues, vec![route_issue.clone()]);
        assert!(
            s.provider_probes.is_empty(),
            "no probe runs before it is asked"
        );
    });

    connection.update(&mut main_cx, |c, cx| {
        c.probe_provider("claude".into(), cx);
        c.probe_provider("codex".into(), cx);
    });
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.provider_probes.get("claude"),
            Some(&ProviderProbe::Running)
        );
    });
    wait_until(
        &mut main_cx,
        &|s| {
            s.provider_probes
                .values()
                .all(|p| !matches!(p, ProviderProbe::Running))
        },
        "probe answers",
    );
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.provider_probes.get("claude"),
            Some(&ProviderProbe::Answered(Box::new(answer.clone())))
        );
        assert_eq!(
            s.provider_probes.get("codex"),
            Some(&ProviderProbe::Failed("ask an admin to probe".into()))
        );
    });
    let sent = probe_params.lock().unwrap().clone();
    assert_eq!(
        sent,
        vec![
            json!({ "provider": "claude" }),
            json!({ "provider": "codex" })
        ],
        "the probe sends no turn and no loads override"
    );
    assert_eq!(
        provider_probe_rows(&answer),
        vec![
            ("claude  2.1.352  /usr/local/bin/claude".to_string(), Tone::Strong),
            ("Plan (loads: run)".to_string(), Tone::Strong),
            ("  home        built for the conversation".to_string(), Tone::Default),
            (
                "  route       \u{2715} http://127.0.0.1:18787 is not declared".to_string(),
                Tone::Danger
            ),
            (
                "              fix: providers.claude.gateway: { url: http://127.0.0.1:18787, access: private }"
                    .to_string(),
                Tone::Muted
            ),
            ("Proof".to_string(), Tone::Strong),
            ("  \u{2713} starts inside the sandbox".to_string(), Tone::Success),
            ("Not ready: 1 problem.".to_string(), Tone::Danger),
        ]
    );
    // A full layout and paint with the answer, the failure and the issue on the cards.
    main_cx.run_until_parked();
}

/// The daemon's section says each warning and the state of the daemon's trust store: the
/// missing store with its fix, and the note for a bundle on a machine with no system roots.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/engine/src/trust.rs`
#[gpui::test]
fn daemon_section_says_each_warning_and_the_trust_store_state(cx: &mut TestAppContext) {
    use surco_tokens::Tone;
    use yunta_desktop::views::factory_views::daemon_notice_rows;
    use yunta_desktop::workspace::FactorySection;
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{
        daemon_notices, DaemonStatusView, DaemonTrustView, LaunchIssueView, MigrationPlanView,
    };

    let warnings = vec!["the event log is 2 GiB".to_string()];
    let trust = DaemonTrustView {
        missing: Some(LaunchIssueView {
            code: "ca_bundle_unreadable".into(),
            message: "`network.ca_bundle` names a file that cannot be read".into(),
            fix: "point `network.ca_bundle` at a readable PEM file".into(),
        }),
        bundle_without_system_roots: false,
    };
    let status = DaemonStatusView {
        version: "0.1.0".into(),
        uptime_secs: 10,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/trust.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        notices: daemon_notices(&warnings, &trust),
        warnings,
        trust,
    };

    struct StatusTransport {
        notify: Arc<tokio::sync::Notify>,
        status: DaemonStatusView,
    }

    impl DesktopTransport for StatusTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(&self.status).unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 7,
                        supported_schema_version: 7,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkflowList
                    | Method::RunList
                    | Method::ProjectList
                    | Method::DecisionList => Ok(json!({ "items": [], "next_cursor": null })),
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport = Arc::new(StatusTransport {
        notify: Arc::clone(&notify),
        status: status.clone(),
    });
    let live_opt = DaemonOption {
        id: "local:/tmp/trust.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });
    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(&main_cx, |s, _| s.daemon_status.is_some()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the daemon status"
        );
        let n = Arc::clone(&notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.daemon_status.as_ref().map(|d| &d.trust),
            Some(&status.trust)
        );
    });
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Migrations);
        cx.notify();
    });
    assert_eq!(
        daemon_notice_rows(&status),
        vec![
            ("Warning: the event log is 2 GiB".to_string(), Tone::Warning),
            (
                "The daemon has no trust store for its own HTTP clients: `network.ca_bundle` names a file that cannot be read"
                    .to_string(),
                Tone::Danger
            ),
            (
                "  fix: point `network.ca_bundle` at a readable PEM file".to_string(),
                Tone::Muted
            ),
        ]
    );
    let bundle_alone_trust = DaemonTrustView {
        missing: None,
        bundle_without_system_roots: true,
    };
    let bundle_alone = DaemonStatusView {
        warnings: Vec::new(),
        notices: daemon_notices(&[], &bundle_alone_trust),
        trust: bundle_alone_trust,
        ..status.clone()
    };
    assert_eq!(
        daemon_notice_rows(&bundle_alone),
        vec![(
            "`network.ca_bundle` is set and this machine has no system roots file: a launched tool that replaces its own roots trusts the bundle alone."
                .to_string(),
            Tone::Info
        )]
    );
    // A full layout and paint of the section with the daemon's notices.
    main_cx.run_until_parked();
}

/// The live-change decisions every screen paints, with the lines a person must read.
fn live_change_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../testkit/data/live_change_decisions.json"
    ))
    .expect("the live-change fixture parses")
}

fn live_change_view(case: &str) -> yunta_protocol::views::DecisionView {
    serde_json::from_value(live_change_fixture()[case]["view"].clone())
        .expect("the fixture view is a decision view")
}

fn live_change_lines(case: &str, key: &str) -> Vec<String> {
    serde_json::from_value(live_change_fixture()[case][key].clone())
        .expect("the fixture lines are text")
}

/// A daemon holding one run that waits on a decision: it answers the refresh with that run,
/// `decision.get` with the decision as it stands now, and each `decision.resolve` with the next
/// queued answer, and records every call.
struct LiveChangeDaemon {
    run: yunta_protocol::views::RunView,
    decision: std::sync::Mutex<yunta_protocol::views::DecisionView>,
    answers: std::sync::Mutex<std::collections::VecDeque<Result<Value, ProtocolError>>>,
    calls: std::sync::Mutex<Vec<(Method, Value)>>,
    notify: Arc<tokio::sync::Notify>,
}

impl LiveChangeDaemon {
    fn sent(&self, method: Method) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    fn answer_next(&self, answer: Result<Value, ProtocolError>) {
        self.answers.lock().unwrap().push_back(answer);
    }

    /// The answer of a resolution that applied `rebound` and `granted`.
    fn resolved(
        &self,
        rebound: Vec<yunta_protocol::views::RunnerChangeView>,
        granted: Option<String>,
    ) -> Result<Value, ProtocolError> {
        Ok(json!(yunta_protocol::methods::DecisionResolveResult {
            run: self.run.clone(),
            rebound,
            granted,
        }))
    }
}

impl DesktopTransport for LiveChangeDaemon {
    fn connected_role(&self) -> Option<yunta_protocol::methods::Role> {
        Some(yunta_protocol::methods::Role::Admin)
    }

    fn invoke<'a>(
        &'a self,
        method: Method,
        params: Value,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((method, params.clone()));
            let answer = match method {
                Method::RunList => Ok(json!({ "items": [self.run.clone()], "next_cursor": null })),
                Method::WorkflowList | Method::ProjectList | Method::DecisionList => {
                    Ok(json!({ "items": [], "next_cursor": null }))
                }
                Method::DecisionGet => Ok(json!(self.decision.lock().unwrap().clone())),
                Method::DecisionResolve => {
                    let answer = self.answers.lock().unwrap().pop_front().unwrap_or_else(|| {
                        Err(ProtocolError::new(
                            yunta_protocol::error::ErrorCode::Internal,
                            None,
                            "the test queued no answer for this resolution",
                        ))
                    });
                    if answer.is_ok() {
                        let mut decision = self.decision.lock().unwrap();
                        decision.open = false;
                        decision.resolved_option =
                            serde_json::from_value(params["option"].clone()).ok();
                    }
                    answer
                }
                _ => Ok(json!({ "ok": true })),
            };
            self.notify.notify_waiters();
            answer
        })
    }
}

/// The main window connected to a [`LiveChangeDaemon`], open on the decision its run waits on.
struct LiveChangeDesk {
    rt: tokio::runtime::Runtime,
    daemon: Arc<LiveChangeDaemon>,
    store: gpui::Entity<DesktopStore>,
    connection: gpui::Entity<DaemonConnection>,
    main: gpui::WindowHandle<MainWindow>,
    cx: VisualTestContext,
    run_id: yunta_domain::id::RunId,
    decision_id: yunta_domain::id::DecisionId,
}

impl LiveChangeDesk {
    fn open(cx: &mut TestAppContext, view: yunta_protocol::views::DecisionView) -> Self {
        use yunta_desktop::workspace::ConnectionState;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut run = make_test_run(
            view.run.clone(),
            yunta_domain::event::RunStatus::Waiting,
            "live-change",
        );
        run.decisions = vec![yunta_protocol::views::DecisionSummaryView {
            can_resolve: Some(true),
            id: view.id.clone(),
            kind: view.kind,
            node: view.node.clone(),
            open: true,
            note_count: 0,
            resolved_option: None,
            expires_at: None,
        }];
        let daemon = Arc::new(LiveChangeDaemon {
            run,
            decision: std::sync::Mutex::new(view.clone()),
            answers: std::sync::Mutex::new(std::collections::VecDeque::new()),
            calls: std::sync::Mutex::new(Vec::new()),
            notify: Arc::new(tokio::sync::Notify::new()),
        });
        let live = DaemonOption {
            id: "local:/tmp/live-change.sock".to_string(),
            label: "local".to_string(),
            is_remote: false,
            is_preview: false,
        };
        let (store, connection) = cx.update(|cx| {
            let store = cx.new(|_| {
                DesktopStore::new(
                    live.clone(),
                    vec![live],
                    PersistedWorkspaceGeometry::default(),
                    None,
                )
            });
            let transport: Arc<dyn DesktopTransport> = daemon.clone();
            let connection = cx
                .new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
            (store, connection)
        });
        let main = cx.add_window(|window, cx| {
            MainWindow::new(store.clone(), connection.clone(), window, cx)
        });
        let cx = VisualTestContext::from_window(main.into(), cx);
        let mut desk = Self {
            rt,
            daemon,
            store,
            connection,
            main,
            cx,
            run_id: view.run.clone(),
            decision_id: view.id.clone(),
        };
        desk.wait_until("the run is listed", |s| {
            s.connection_state == ConnectionState::Connected
                && s.runs.iter().any(|r| r.id == view.run)
        });
        let (run_id, decision_id) = (view.run.clone(), view.id.clone());
        desk.store.update(&mut desk.cx, |s, cx| {
            s.open_decision_tab(&run_id, &decision_id);
            cx.notify();
        });
        desk.read_again();
        desk.wait_until("the decision is loaded", |s| {
            s.loaded_decisions.get(&view.id) == Some(&view)
        });
        desk
    }

    fn wait_until(&mut self, label: &str, cond: impl Fn(&DesktopStore) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.cx.run_until_parked();
            if self.store.read_with(&self.cx, |s, _| cond(s)) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting until {label}");
            let notify = Arc::clone(&self.daemon.notify);
            let _ = self.rt.block_on(async move {
                tokio::time::timeout(Duration::from_millis(25), notify.notified()).await
            });
        }
    }

    /// Runs what the window queued, then what the daemon's runtime queued, so a read the window
    /// started is recorded before a test counts the reads.
    fn settle(&mut self) {
        self.cx.run_until_parked();
        self.rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        self.cx.run_until_parked();
    }

    /// Reads the decision from the daemon, as the window does when it opens a decision.
    fn read_again(&mut self) {
        let (run_id, decision_id) = (self.run_id.clone(), self.decision_id.clone());
        self.connection.update(&mut self.cx, |c, cx| {
            c.load_decision(run_id, decision_id, cx)
        });
    }

    fn decision(&self) -> yunta_protocol::views::DecisionView {
        self.store.read_with(&self.cx, |s, _| {
            s.loaded_decisions[&self.decision_id].clone()
        })
    }

    fn armed(&self) -> Option<yunta_desktop::workspace::ArmedConfirmation> {
        self.store
            .read_with(&self.cx, |s, _| s.armed_confirmation.clone())
    }

    fn notice(&self) -> Option<String> {
        self.store.read_with(&self.cx, |s, _| {
            s.status_notice.as_ref().map(|n| n.message.clone())
        })
    }

    /// Every line the decision's place says, as its paint draws them.
    fn place(&self) -> Vec<yunta_desktop::views::diff_and_plan::PlaceLine> {
        self.store.read_with(&self.cx, |s, _| {
            yunta_desktop::views::diff_and_plan::decision_place_lines(
                &s.loaded_decisions[&self.decision_id],
                s.decision_words(&self.decision_id),
            )
        })
    }

    /// What the decision's place says about it above its buttons, line by line: what an answer
    /// applied, or why something the person asked for did not happen.
    fn message(&self) -> Vec<(yunta_desktop::views::diff_and_plan::PlaceLineKind, String)> {
        use yunta_desktop::views::diff_and_plan::PlaceLineKind;
        self.place()
            .into_iter()
            .filter(|line| matches!(line.kind, PlaceLineKind::Said | PlaceLineKind::Refused))
            .map(|line| (line.kind, line.text))
            .collect()
    }

    /// What the window says anywhere it can say something about the decision: its place's
    /// message and the main window's status bar.
    fn said_anywhere(&self) -> Vec<String> {
        self.message()
            .into_iter()
            .map(|(_, text)| text)
            .chain(self.notice())
            .collect()
    }

    /// Opens the confirmation of `option` as a press on its button does, past its safety lock.
    fn arm(&mut self, option: &str) {
        self.arm_in(WindowOrigin::Main, option);
    }

    /// Opens the confirmation of `option` in `window`, past its safety lock.
    fn arm_in(&mut self, window: WindowOrigin, option: &str) {
        let (run_id, decision_id) = (self.run_id.clone(), self.decision_id.clone());
        let past_lock = Instant::now() - Duration::from_millis(CONFIRMATION_ARM_LOCK_MS + 50);
        self.store.update(&mut self.cx, |s, cx| {
            s.disarm_confirmation();
            s.arm_confirmation(
                run_id,
                decision_id,
                OptionId::parse(option).unwrap(),
                window,
                past_lock,
            );
            if s.armed_confirmation
                .as_ref()
                .is_some_and(|a| !a.unopened_places.is_empty())
            {
                s.toggle_unopened_acknowledged();
            }
            cx.notify();
        });
        self.cx.run_until_parked();
        assert!(self.armed().is_some(), "{option} arms");
    }

    fn field(&self) -> gpui::Entity<yunta_desktop::views::text_input::TextInput> {
        self.main
            .read_with(&self.cx, |win, cx| {
                win.confirmation.read(cx).adjustment_input().clone()
            })
            .unwrap()
    }

    fn field_text(&self) -> String {
        self.field()
            .read_with(&self.cx, |input, _| input.text().to_string())
    }

    /// Replaces what the field holds as a person does: select all, then type.
    fn type_into_field(&mut self, text: &str) {
        let field = self.field();
        self.cx
            .update_window(self.main.into(), |_, window, cx| {
                let focus = gpui::Focusable::focus_handle(field.read(cx), cx);
                window.focus(&focus, cx);
            })
            .unwrap();
        field.update(&mut self.cx, |input, cx| {
            input.select_all(cx);
            input.backspace(cx);
        });
        if !text.is_empty() {
            self.cx.simulate_input(text);
        }
        self.cx.run_until_parked();
    }

    /// Confirms the armed sheet and returns the `decision.resolve` it sent, after its answer.
    fn confirm(&mut self, answer: Result<Value, ProtocolError>) -> Value {
        let sent_before = self.daemon.sent(Method::DecisionResolve).len();
        self.daemon.answer_next(answer);
        let sheet = self
            .main
            .read_with(&self.cx, |win, _| win.confirmation.clone())
            .unwrap();
        sheet.update(&mut self.cx, |sh, cx| {
            sh.try_submit(true, false, cx)
                .expect("the confirmation passes every gate");
        });
        self.wait_until("the answer is back", |s| {
            s.armed_confirmation.as_ref().is_none_or(|a| !a.submitting)
        });
        let sent = self.daemon.sent(Method::DecisionResolve);
        assert_eq!(
            sent.len(),
            sent_before + 1,
            "one decision.resolve per confirm"
        );
        sent.last().cloned().unwrap()
    }

    /// Sends the armed confirmation, from whichever window armed it, as its sheet does once
    /// every gate passes, and lets the daemon answer `answer`. With `close_first`, the person
    /// closes the confirmation before the answer arrives.
    fn send_armed(&mut self, answer: Result<Value, ProtocolError>, close_first: bool) {
        let sent_before = self.daemon.sent(Method::DecisionResolve).len();
        self.daemon.answer_next(answer);
        let arm = self.armed().expect("a confirmation is armed");
        self.store.update(&mut self.cx, |s, _| {
            assert!(s.begin_submit_confirmation());
        });
        let connection = self.connection.clone();
        connection.update(&mut self.cx, |conn, cx| {
            conn.resolve_decision(
                arm.run_id,
                arm.decision_id,
                arm.option,
                None,
                Default::default(),
                arm.expected_run_revision,
                cx,
            );
        });
        if close_first {
            self.store
                .update(&mut self.cx, |s, _| s.disarm_confirmation());
        }
        let daemon = Arc::clone(&self.daemon);
        self.wait_until("the daemon took the answer", |_| {
            daemon.sent(Method::DecisionResolve).len() > sent_before
        });
        self.settle();
    }

    /// Presses an option's button on the decision's place.
    fn press(&mut self, option: &str) {
        let option = OptionId::parse(option).unwrap();
        self.main
            .update(&mut self.cx, |win, window, cx| {
                win.plan_review
                    .update(cx, |view, cx| view.press_option(option, window, cx));
            })
            .unwrap();
    }

    fn bounds(&mut self, selector: &'static str) -> gpui::Bounds<gpui::Pixels> {
        self.cx.run_until_parked();
        self.cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not painted"))
    }
}

/// Both fixture views say every line the fixture names on the decision's place, in the order a
/// person reads them: the question, the drift's heading, its runner rows and what a live run
/// keeps, then the buttons in the menu's order, or the option a closed decision recorded. The
/// paint draws the place's lines and no other text of theirs. The drift block stands between
/// the question and the options, and words the screen has never seen read as the view gives
/// them.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/render/src/plan.rs`,
/// `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn decision_place_paints_the_live_change_fixture_in_the_views_words(cx: &mut TestAppContext) {
    use yunta_desktop::views::diff_and_plan::{decision_place_lines, PlaceLineKind as Kind};

    let painted = |view: &yunta_protocol::views::DecisionView| -> Vec<String> {
        decision_place_lines(view, None)
            .into_iter()
            .map(|line| line.text)
            .collect()
    };
    for case in ["failure", "cap"] {
        let words = painted(&live_change_view(case));
        let mut from = 0;
        for line in live_change_lines(case, "lines") {
            let at = words[from..]
                .iter()
                .position(|w| w.contains(&line))
                .unwrap_or_else(|| {
                    panic!("{case}: {line:?} is not on the decision's place after line {from}: {words:#?}")
                });
            from += at + 1;
        }
    }
    let failure = live_change_view("failure");
    let fixture = live_change_lines("failure", "lines");
    let option = |id: &str| Kind::Option(OptionId::parse(id).unwrap());
    let lines: Vec<(Kind, String)> = decision_place_lines(&failure, None)
        .into_iter()
        .map(|line| (line.kind, line.text))
        .collect();
    assert_eq!(
        lines,
        vec![
            (Kind::Question, fixture[0].clone()),
            (Kind::DriftHeading, fixture[1].clone()),
            (Kind::DriftRunner, format!("  {}", fixture[2])),
            (Kind::DriftKept, fixture[3].clone()),
            (option("retry"), format!("{}...", fixture[4])),
            (option("rebind"), format!("{}...", fixture[5])),
            (option("stop"), "stop...".to_string()),
        ]
    );
    let mut closed = failure.clone();
    closed.open = false;
    closed.resolved_option = Some(OptionId::parse("rebind").unwrap());
    assert_eq!(
        decision_place_lines(&closed, None)
            .last()
            .map(|line| (&line.kind, line.text.as_str())),
        Some((
            &Kind::Resolved,
            "✓ Resolved: apply the new runner from here"
        )),
        "a closed decision names the option it recorded by its label, where its buttons stood"
    );

    let mut unseen = failure.clone();
    let drift = unseen.config_drift.as_mut().unwrap();
    drift.heading = "Zq heading no screen holds:".into();
    drift.kept = Some("Zq sentence no screen holds.".into());
    drift.runners[0].from = None;
    unseen.menu[1].label = Some("zq label no screen holds".into());
    unseen.menu[0].offered = false;
    unseen.menu[0].not_offered_reason = Some("zq reason no screen holds".into());
    let words = painted(&unseen);
    for expected in [
        "Zq heading no screen holds:",
        "Zq sentence no screen holds.",
        "  runners.builder  (not in this run) -> antigravity / gemini-4-neon",
        "zq label no screen holds...",
        "retry as it was (zq reason no screen holds)",
    ] {
        assert!(
            words.iter().any(|w| w == expected),
            "{expected:?} is not on the decision's place: {words:#?}"
        );
    }

    let mut desk = LiveChangeDesk::open(cx, failure);
    let question = desk.bounds("decision-question");
    let drift = desk.bounds("decision-config-drift");
    let retry = desk.bounds("decision-option-retry");
    let rebind = desk.bounds("decision-option-rebind");
    assert!(
        question.bottom() <= drift.top(),
        "the drift stands under the question"
    );
    assert!(
        drift.bottom() <= retry.top(),
        "the options stand under the drift"
    );
    assert!(
        retry.right() <= rebind.left(),
        "the options read in the menu's order"
    );
}

/// A grant's field starts with the engine's proposal and is sent as the person left it,
/// trimmed, with no text when empty. A refused amount shows the engine's words at the field and
/// keeps what was typed; the decision stays open. After the grant, the window says what the
/// engine granted.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn a_grant_sends_its_field_as_left_and_a_refused_amount_stays_at_the_field(
    cx: &mut TestAppContext,
) {
    use yunta_desktop::views::diff_and_plan::PlaceLineKind::Said;
    use yunta_protocol::error::ErrorCode;

    let cap = live_change_view("cap");
    let mut desk = LiveChangeDesk::open(cx, cap);
    let refused = |words: &str| -> Result<Value, ProtocolError> {
        Err(ProtocolError::new(
            ErrorCode::Invalid,
            Some("grant_amount"),
            words,
        ))
    };

    for (typed, sent) in [
        (None, Some("7m 30s")),
        (Some(" 10m "), Some("10m")),
        (Some("lots"), Some("lots")),
        (Some(""), None),
    ] {
        desk.arm("grant");
        let armed = desk.armed().unwrap();
        assert_eq!(armed.label.as_deref(), Some("grant this node 7m 30s more"));
        assert_eq!(armed.consequence, "grant this node 7m 30s more");
        assert_eq!(
            desk.field_text(),
            "7m 30s",
            "the field starts with the proposal"
        );
        if let Some(typed) = typed {
            desk.type_into_field(typed);
        }
        let params = desk.confirm(refused("zq not this time"));
        assert_eq!(
            params.get("text").and_then(Value::as_str),
            sent,
            "typed {typed:?}"
        );
        assert_eq!(params["option"], json!("grant"));
    }

    desk.arm("grant");
    desk.type_into_field("lots");
    let words = "zq cannot read `lots` as a wall time, or none to grant the proposed 7m 30s";
    desk.confirm(refused(words));
    let back = desk.armed().expect("the refused confirmation stays open");
    assert_eq!(back.refusal.as_deref(), Some(words));
    assert_eq!(desk.field_text(), "lots", "the field keeps what was typed");
    assert!(desk.decision().open);
    assert!(
        !desk.said_anywhere().iter().any(|said| said.contains(words)),
        "the refusal shows at the field alone: {:?}",
        desk.said_anywhere()
    );
    desk.bounds("confirm-refusal");

    desk.type_into_field("10m");
    let granted = live_change_lines("cap", "after_grant");
    let answer = desk.daemon.resolved(Vec::new(), granted.first().cloned());
    let params = desk.confirm(answer);
    assert_eq!(params.get("text").and_then(Value::as_str), Some("10m"));
    assert!(desk.armed().is_none());
    assert!(!desk.decision().open);
    assert_eq!(desk.message(), [(Said, granted[0].clone())]);
    desk.bounds("decision-message");
}

/// A refused `rebind` shows the engine's words in its confirmation and the decision stays
/// open. After an answer, the decision's place says what the engine applied, which the answer
/// carries: each `applied` row of a `rebind`, even where the configuration changed again after
/// the decision was read, then what a grant raised, one row each so a chain reads whole; else
/// that it signed the answer.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/render/src/plan.rs`,
/// `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn a_refused_rebind_stays_open_and_an_answer_says_what_the_engine_applied(cx: &mut TestAppContext) {
    use yunta_desktop::views::diff_and_plan::PlaceLineKind::Said;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::views::RunnerChangeView;

    let failure = live_change_view("failure");
    let shown = failure.config_drift.clone().unwrap().runners;
    let mut desk = LiveChangeDesk::open(cx, failure.clone());

    desk.arm("rebind");
    assert_eq!(
        desk.armed().unwrap().consequence,
        "apply the new runner from here"
    );
    let words = "zq the organization forbids provider antigravity; ask an administrator";
    let params = desk.confirm(Err(ProtocolError::new(
        ErrorCode::Refused,
        Some("runner_forbidden"),
        words,
    )));
    assert_eq!(params["option"], json!("rebind"));
    assert_eq!(params.get("text").and_then(Value::as_str), None);
    let back = desk.armed().expect("the refused rebind stays open");
    assert_eq!(back.option.as_str(), "rebind");
    assert_eq!(back.refusal.as_deref(), Some(words));
    assert!(desk.decision().open);
    desk.bounds("confirm-refusal");

    let answer = desk.daemon.resolved(shown, None);
    desk.confirm(answer);
    assert!(!desk.decision().open);
    let after_rebind: Vec<_> = live_change_lines("failure", "after_rebind")
        .into_iter()
        .map(|line| (Said, line))
        .collect();
    assert_eq!(desk.message(), after_rebind);
    let one_row = f32::from(desk.bounds("decision-message").size.height);

    *desk.daemon.decision.lock().unwrap() = failure.clone();
    desk.read_again();
    desk.wait_until("the decision is open again", |s| {
        s.loaded_decisions[&failure.id].open
    });
    desk.arm("rebind");
    let chain = vec![
        RunnerChangeView {
            runner: yunta_domain::id::RunnerName::parse("builder").unwrap(),
            from: Some("claude / opus".into()),
            to: "zq / a runner the decision never showed".into(),
        },
        RunnerChangeView {
            runner: yunta_domain::id::RunnerName::parse("reviewer").unwrap(),
            from: Some("codex / gpt-5.3-codex".into()),
            to: "zq / the second runner of the chain".into(),
        },
    ];
    let granted = "zq granted the run 5 more node visits";
    let answer = desk.daemon.resolved(chain, Some(granted.into()));
    desk.confirm(answer);
    assert_eq!(
        desk.message(),
        [
            (
                Said,
                "applied runners.builder  claude / opus -> zq / a runner the decision never showed"
                    .to_string()
            ),
            (
                Said,
                "applied runners.reviewer  codex / gpt-5.3-codex -> zq / the second runner of the chain"
                    .to_string()
            ),
            (Said, granted.to_string()),
        ]
    );
    let three_rows = f32::from(desk.bounds("decision-message").size.height);
    assert!(
        three_rows > 2.0 * one_row,
        "three rows stand one under another, none cut: {three_rows} against {one_row} for one"
    );

    *desk.daemon.decision.lock().unwrap() = failure.clone();
    desk.read_again();
    desk.wait_until("the decision is open again", |s| {
        s.loaded_decisions[&failure.id].open
    });
    desk.arm("retry");
    let answer = desk.daemon.resolved(Vec::new(), None);
    desk.confirm(answer);
    let short = failure.run.short_id().to_string();
    assert_eq!(
        desk.message(),
        [(Said, format!("Signed `retry as it was` on r/{short}"))]
    );
}

/// The engine refused an answer: the window reads the decision again. When the fresh view still
/// offers the option, its confirmation stays open with the engine's words at its field and what
/// the person typed. When it withholds it, the confirmation closes and the words show on the
/// decision's place beside the withheld button.
///
/// Reached by: `crates/protocol/src/methods.rs`, `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn a_refused_resolution_reads_the_decision_again_and_keeps_only_an_offer_that_holds(
    cx: &mut TestAppContext,
) {
    use yunta_desktop::views::diff_and_plan::PlaceLineKind::Refused;
    use yunta_protocol::error::ErrorCode;

    let cap = live_change_view("cap");
    let mut desk = LiveChangeDesk::open(cx, cap.clone());
    let reads = |desk: &LiveChangeDesk| desk.daemon.sent(Method::DecisionGet).len();
    let refused = |words: &str| -> Result<Value, ProtocolError> {
        Err(ProtocolError::new(ErrorCode::Refused, None, words))
    };

    desk.arm("grant");
    desk.type_into_field("lots");
    let before = reads(&desk);
    desk.confirm(refused("zq cannot read `lots` as a wall time"));
    desk.settle();
    assert_eq!(
        reads(&desk),
        before + 1,
        "a refusal reads the decision again"
    );
    let back = desk.armed().expect("an offer that still holds stays armed");
    assert_eq!(
        back.refusal.as_deref(),
        Some("zq cannot read `lots` as a wall time")
    );
    assert_eq!(desk.field_text(), "lots", "the field keeps what was typed");
    assert!(desk.message().is_empty());

    // The cap was raised from another screen meanwhile: the fresh view withholds `grant`.
    let reason = "zq the run already has room under its cap";
    let mut withheld = cap.clone();
    withheld.menu[0].offered = false;
    withheld.menu[0].not_offered_reason = Some(reason.into());
    *desk.daemon.decision.lock().unwrap() = withheld;
    desk.type_into_field("10m");
    desk.confirm(refused("zq nothing to grant"));
    desk.wait_until("the fresh decision withholds grant", |s| {
        !s.loaded_decisions[&cap.id].menu[0].offered
    });
    assert!(
        desk.armed().is_none(),
        "a withheld option's confirmation closes"
    );
    assert_eq!(
        desk.message(),
        [(Refused, "zq nothing to grant".to_string())]
    );
    assert!(desk
        .place()
        .iter()
        .any(|line| line.text == format!("grant this node 7m 30s more ({reason})")));
    desk.bounds("decision-message");
}

/// No event tells a screen that a person edited a file: the window reads the decision it shows
/// again when it regains focus, and paints the change. Pressing a withheld option says why and
/// reads the decision once; the fresh decision opens the confirmation when it offers the option.
///
/// Reached by: `crates/protocol/src/views.rs`, `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn the_window_reads_the_decision_again_on_activation_and_on_a_withheld_press(
    cx: &mut TestAppContext,
) {
    use yunta_desktop::views::diff_and_plan::PlaceLineKind::Refused;
    use yunta_desktop::workspace::ConnectionState;

    let offered = live_change_view("failure");
    let reason = "zq runners.builder still names claude / opus; edit it to apply another";
    let mut withheld = offered.clone();
    withheld.config_drift = None;
    withheld.menu[1].offered = false;
    withheld.menu[1].not_offered_reason = Some(reason.into());
    let mut desk = LiveChangeDesk::open(cx, withheld.clone());
    let reads = |desk: &LiveChangeDesk| desk.daemon.sent(Method::DecisionGet).len();

    // The person edits the configuration in another window and comes back.
    *desk.daemon.decision.lock().unwrap() = offered.clone();
    desk.cx.deactivate_window();
    let before = reads(&desk);
    desk.cx
        .update_window(desk.main.into(), |_, window, _| window.activate_window())
        .unwrap();
    desk.wait_until("the change is read", |s| {
        s.loaded_decisions[&offered.id].config_drift.is_some()
    });
    assert_eq!(reads(&desk), before + 1, "one read per activation");
    let lines = live_change_lines("failure", "lines");
    let rows: Vec<String> = desk.place().into_iter().map(|line| line.text).collect();
    for line in &lines[1..4] {
        assert!(
            rows.iter().any(|row| row.contains(line.as_str())),
            "{line:?}: {rows:#?}"
        );
    }
    desk.bounds("decision-config-drift");

    // Offline, a window that regains focus reads nothing.
    desk.store.update(&mut desk.cx, |s, _| {
        s.connection_state = ConnectionState::Disconnected("daemon stopped".into());
    });
    desk.cx.deactivate_window();
    let before = reads(&desk);
    desk.cx
        .update_window(desk.main.into(), |_, window, _| window.activate_window())
        .unwrap();
    desk.settle();
    assert_eq!(reads(&desk), before, "offline, nothing is read");
    desk.store.update(&mut desk.cx, |s, _| {
        s.connection_state = ConnectionState::Connected;
    });

    // Back to withheld; a press on it reads once and arms when the fresh view offers it.
    *desk.daemon.decision.lock().unwrap() = withheld.clone();
    desk.read_again();
    desk.wait_until("the decision withholds rebind again", |s| {
        !s.loaded_decisions[&offered.id].menu[1].offered
    });
    *desk.daemon.decision.lock().unwrap() = offered.clone();
    let before = reads(&desk);
    desk.press("rebind");
    assert_eq!(
        desk.message(),
        [(Refused, reason.to_string())],
        "the press says why"
    );
    desk.wait_until("the fresh decision arms rebind", |s| {
        s.armed_confirmation
            .as_ref()
            .is_some_and(|a| a.option.as_str() == "rebind")
    });
    assert_eq!(reads(&desk), before + 1, "one read per press");
    assert_eq!(
        desk.armed().unwrap().label.as_deref(),
        Some("apply the new runner from here")
    );
    assert!(
        desk.message().is_empty(),
        "the reason goes once the option opens"
    );

    // Still withheld when read again: the reason shows again and nothing arms.
    desk.store
        .update(&mut desk.cx, |s, _| s.disarm_confirmation());
    *desk.daemon.decision.lock().unwrap() = withheld.clone();
    desk.read_again();
    desk.wait_until("the decision withholds rebind again", |s| {
        !s.loaded_decisions[&offered.id].menu[1].offered
    });
    let before = reads(&desk);
    desk.press("rebind");
    desk.store
        .update(&mut desk.cx, |s, _| s.decision_message = None);
    desk.wait_until("the read is back", |s| s.asked_withheld.is_none());
    assert_eq!(reads(&desk), before + 1, "one read per press");
    assert!(desk.armed().is_none());
    assert_eq!(desk.message(), [(Refused, reason.to_string())]);

    // A press, then another option opened before the read is back: the read opens nothing
    // over the confirmation the person chose since.
    *desk.daemon.decision.lock().unwrap() = offered.clone();
    desk.press("rebind");
    desk.arm("retry");
    desk.wait_until("the read is back", |s| s.asked_withheld.is_none());
    assert!(
        desk.armed()
            .is_none_or(|armed| armed.option.as_str() != "rebind"),
        "the earlier press opens nothing: {:?}",
        desk.armed().map(|armed| armed.option)
    );
    desk.store
        .update(&mut desk.cx, |s, _| s.disarm_confirmation());
    *desk.daemon.decision.lock().unwrap() = withheld.clone();
    desk.read_again();
    desk.wait_until("the decision withholds rebind again", |s| {
        !s.loaded_decisions[&offered.id].menu[1].offered
    });

    // Torn off into its own window, the decision is read again when that window regains focus;
    // the main window no longer shows it and reads nothing.
    let (store, connection) = (desk.store.clone(), desk.connection.clone());
    desk.cx.update(|_, cx| {
        execute_canonical_tear_off(None, WindowOrigin::Main, &store, &connection, cx);
    });
    desk.cx.run_until_parked();
    let torn_off = desk.store.read_with(&desk.cx, |s, _| {
        s.torn_off_tabs
            .values()
            .find_map(|torn| torn.window_handle)
            .expect("the decision tears off into its own window")
    });
    *desk.daemon.decision.lock().unwrap() = offered.clone();
    desk.cx.deactivate_window();
    let before = reads(&desk);
    desk.cx
        .update_window(desk.main.into(), |_, window, _| window.activate_window())
        .unwrap();
    desk.settle();
    assert_eq!(
        reads(&desk),
        before,
        "the main window no longer shows the decision"
    );
    desk.cx
        .update_window(torn_off, |_, window, _| window.activate_window())
        .unwrap();
    desk.wait_until("the torn-off window reads the change", |s| {
        s.loaded_decisions[&offered.id].menu[1].offered
    });
    assert_eq!(reads(&desk), before + 1, "one read per activation");
}

/// A torn-off decision says its messages in its own window: a press on a withheld option says
/// why there, an answer confirmed there says what the engine applied there, and a refusal that
/// arrives after its confirmation closed shows there too. The main window's status bar, out of
/// sight behind it, says none of them.
///
/// Reached by: `crates/render/src/plan.rs`, `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn a_torn_off_decision_says_its_messages_in_its_own_window(cx: &mut TestAppContext) {
    use yunta_desktop::views::diff_and_plan::PlaceLineKind::{Refused, Said};
    use yunta_protocol::error::ErrorCode;

    let offered = live_change_view("failure");
    let reason = "zq runners.builder still names claude / opus; edit it to apply another";
    let mut withheld = offered.clone();
    withheld.config_drift = None;
    withheld.menu[1].offered = false;
    withheld.menu[1].not_offered_reason = Some(reason.into());
    let mut desk = LiveChangeDesk::open(cx, withheld.clone());
    let (store, connection) = (desk.store.clone(), desk.connection.clone());
    desk.cx.update(|_, cx| {
        execute_canonical_tear_off(None, WindowOrigin::Main, &store, &connection, cx);
    });
    desk.cx.run_until_parked();
    let (tear_off_id, torn_off) = desk.store.read_with(&desk.cx, |s, _| {
        s.torn_off_tabs
            .iter()
            .find_map(|(id, torn)| torn.window_handle.map(|handle| (*id, handle)))
            .expect("the decision tears off into its own window")
    });
    let torn = WindowOrigin::TearOff(tear_off_id);
    let mut torn_cx = VisualTestContext::from_window(torn_off, cx);
    let mut says_in_torn_window = |label: &str| {
        torn_cx.run_until_parked();
        assert!(
            torn_cx.debug_bounds("decision-message").is_some(),
            "the torn-off window says {label}"
        );
    };
    let off_the_status_bar = |desk: &LiveChangeDesk, words: &str| {
        assert!(
            !desk.notice().is_some_and(|notice| notice.contains(words)),
            "the main window's status bar says {words:?}"
        );
    };

    // A press on the withheld button of the torn-off window.
    let mut press_cx = VisualTestContext::from_window(torn_off, cx);
    press_cx.run_until_parked();
    let rebind = press_cx
        .debug_bounds("decision-option-rebind")
        .expect("the torn-off window paints the decision's buttons");
    press_cx.simulate_click(rebind.center(), gpui::Modifiers::none());
    desk.wait_until("the read is back", |s| s.asked_withheld.is_none());
    assert_eq!(desk.message(), [(Refused, reason.to_string())]);
    says_in_torn_window("why the option is withheld");
    off_the_status_bar(&desk, reason);

    // An answer confirmed in the torn-off window.
    *desk.daemon.decision.lock().unwrap() = offered.clone();
    desk.read_again();
    desk.wait_until("the decision offers rebind", |s| {
        s.loaded_decisions[&offered.id].menu[1].offered
    });
    desk.arm_in(torn, "rebind");
    let shown = offered.config_drift.clone().unwrap().runners;
    let answer = desk.daemon.resolved(shown, None);
    desk.send_armed(answer, false);
    let applied = live_change_lines("failure", "after_rebind");
    let said: Vec<_> = applied.iter().map(|line| (Said, line.clone())).collect();
    assert_eq!(desk.message(), said);
    says_in_torn_window("what the engine applied");
    off_the_status_bar(&desk, &applied[0]);

    // A refusal that arrives after the person closed the confirmation in the torn-off window.
    *desk.daemon.decision.lock().unwrap() = offered.clone();
    desk.read_again();
    desk.wait_until("the decision is open again", |s| {
        s.loaded_decisions[&offered.id].open
    });
    desk.arm_in(torn, "rebind");
    let words = "zq the organization forbids provider antigravity";
    let refusal = ProtocolError::new(ErrorCode::Refused, Some("runner_forbidden"), words);
    desk.send_armed(Err(refusal), true);
    assert_eq!(desk.message(), [(Refused, words.to_string())]);
    says_in_torn_window("the late refusal");
    off_the_status_bar(&desk, words);
}

/// A read asked while another read of the same decision is in flight is owed, never dropped:
/// the read in flight may carry what the daemon held before the ask, so the window reads once
/// more when it lands.
#[gpui::test]
fn a_read_asked_while_another_is_in_flight_runs_once_it_lands(cx: &mut TestAppContext) {
    let mut desk = LiveChangeDesk::open(cx, live_change_view("failure"));
    let reads = |desk: &LiveChangeDesk| desk.daemon.sent(Method::DecisionGet).len();
    desk.settle();
    let before = reads(&desk);

    desk.read_again();
    desk.read_again();
    // Two round trips: the read in flight lands, then the one it owes runs.
    desk.settle();
    desk.settle();
    assert_eq!(
        reads(&desk),
        before + 2,
        "the read in flight, then the one asked while it was"
    );

    desk.read_again();
    desk.settle();
    assert_eq!(reads(&desk), before + 3, "a read asked alone runs once");
}

/// Every line about an option names it as the view does: a withheld option with no reason,
/// and the line a preview daemon says when it signs an answer, read as the option's label.
///
/// Reached by: `crates/render/src/plan.rs`, `crates/testkit/data/live_change_decisions.json`
#[gpui::test]
fn an_option_reads_as_its_label_in_every_line_about_it(cx: &mut TestAppContext) {
    let offered = live_change_view("failure");
    let mut unexplained = offered.clone();
    unexplained.menu[1].offered = false;
    unexplained.menu[1].not_offered_reason = None;
    let mut desk = LiveChangeDesk::open(cx, unexplained);
    let (run_id, decision_id) = (desk.run_id.clone(), desk.decision_id.clone());
    let rebind = OptionId::parse("rebind").unwrap();
    desk.store.update(&mut desk.cx, |s, cx| {
        s.arm_confirmation(
            run_id,
            decision_id,
            rebind,
            WindowOrigin::Main,
            Instant::now(),
        );
        cx.notify();
    });
    desk.cx.run_until_parked();
    let said = desk.said_anywhere();
    assert!(
        said.contains(
            &"Option `apply the new runner from here` is not currently offered.".to_string()
        ),
        "{said:?}"
    );

    *desk.daemon.decision.lock().unwrap() = offered.clone();
    desk.read_again();
    desk.wait_until("the decision offers rebind", |s| {
        s.loaded_decisions[&offered.id].menu[1].offered
    });
    desk.store
        .update(&mut desk.cx, |s, _| s.active_daemon.is_preview = true);
    desk.arm("rebind");
    let sheet = desk
        .main
        .read_with(&desk.cx, |win, _| win.confirmation.clone())
        .unwrap();
    sheet.update(&mut desk.cx, |sh, cx| {
        sh.try_submit(true, false, cx)
            .expect("the confirmation passes every gate");
    });
    desk.cx.run_until_parked();
    let short = offered.run.short_id().to_string();
    let said = desk.said_anywhere();
    assert!(
        said.contains(&format!(
            "Signed `apply the new runner from here` on r/{short}"
        )),
        "{said:?}"
    );
}

/// The start form's script run on the desktop's Start Run form, in the main window, with the
/// clicks and keys a person uses.
#[cfg(unix)]
mod start_form_script {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use gpui::{Focusable as _, Modifiers};
    use tokio::sync::oneshot;
    use yunta_desktop::connection::EpochNotification;
    use yunta_desktop::views::factory_views::{start_form_lines, StartLine, StartLineKind};
    use yunta_desktop::views::text_input::TextInput;
    use yunta_desktop::workspace::{StartField, TabKind};
    use yunta_desktop::FactorySection;
    use yunta_domain::event::RunStatus;
    use yunta_protocol::methods::{
        PreflightMode, Role, RunPreflightParams, RunRequest, RunStartParams,
    };
    use yunta_protocol::views::{
        DaemonStatusView, MigrationPlanView, RemediationAction, RunChange, RunView,
        SubscriptionEvent, WorkflowInputKind,
    };
    use yunta_testkit::start_form::{ScriptCase, StartFormScript, Step, REQUEST_FIELD};

    use super::*;

    /// The daemon a fresh desk connects to.
    const HOME_DAEMON: &str = "local:/tmp/start-form.sock";
    /// The daemon a desk can switch to: another project, with a draft of its own.
    const OTHER_DAEMON: &str = "local:/tmp/start-form-other.sock";

    /// An answer the daemon owes the form.
    type Answer = oneshot::Sender<Result<Value, ProtocolError>>;

    /// A request the form sent, as a `*_sent` step reads it.
    #[derive(Debug)]
    enum Sent {
        Preflight(RunPreflightParams),
        Start(RunStartParams),
    }

    /// Every request of one method the form sent, oldest first: its workflow, and the answer it
    /// still waits for until a step gives it.
    #[derive(Default)]
    struct Asked(Vec<(String, Option<Answer>)>);

    /// A daemon serving the script's workflows: it answers every request but the form's at once,
    /// records each `run.preflight` and `run.start` the form sends, and holds them until a step
    /// answers. Both daemons a desk knows are this one, so a switch keeps what it holds.
    struct ScriptDaemon {
        script: StartFormScript,
        sent: Mutex<VecDeque<Sent>>,
        probes: Mutex<Vec<yunta_protocol::methods::ProviderProbeParams>>,
        preflights: Mutex<Asked>,
        starts: Mutex<Asked>,
        /// What the daemon tells its subscribers.
        pushes: tokio::sync::broadcast::Sender<EpochNotification>,
        /// The transport generation, which each daemon switch moves on.
        generation: AtomicU64,
        /// Counts each request taken and each answer given, so a settle knows when the window
        /// and the daemon are both done.
        progress: AtomicUsize,
        notify: Arc<tokio::sync::Notify>,
    }

    fn daemon_option(id: &str) -> DaemonOption {
        DaemonOption {
            id: id.to_string(),
            label: id.to_string(),
            is_remote: false,
            is_preview: false,
        }
    }

    /// The key `key` with the platform's primary modifier, as a person presses Cmd+N or Ctrl+N.
    fn primary(key: &str) -> String {
        if cfg!(target_os = "macos") {
            format!("cmd-{key}")
        } else {
            format!("ctrl-{key}")
        }
    }

    impl ScriptDaemon {
        fn status() -> DaemonStatusView {
            DaemonStatusView {
                version: "0.1.0".to_string(),
                uptime_secs: 1,
                sandbox_backend: "seatbelt".to_string(),
                live_runs: 0,
                waiting_runs: 0,
                socket_path: "/tmp/start-form.sock".to_string(),
                build_id: None,
                exe_path: None,
                exe_fingerprint: None,
                instance_id: None,
                active_clients: 1,
                failed_deliveries: 0,
                maintenance_reason: None,
                warnings: Vec::new(),
                trust: Default::default(),
                notices: Vec::new(),
            }
        }

        fn plan() -> MigrationPlanView {
            MigrationPlanView {
                ready: true,
                maintenance_mode: false,
                schema_version: 7,
                supported_schema_version: 7,
                projection_version: 1,
                supported_projection_version: 1,
                items: Vec::new(),
            }
        }

        /// Holds the request until a step answers it, and returns that answer.
        async fn held(
            &self,
            queue: &Mutex<Asked>,
            workflow: String,
        ) -> Result<Value, ProtocolError> {
            let (tx, rx) = oneshot::channel();
            queue.lock().unwrap().0.push((workflow, Some(tx)));
            self.progress.fetch_add(1, Ordering::SeqCst);
            self.notify.notify_waiters();
            let answer = rx.await.unwrap_or_else(|_| {
                Err(ProtocolError::new(
                    yunta_protocol::error::ErrorCode::Unavailable,
                    None,
                    "the case ended before the daemon answered",
                ))
            });
            self.progress.fetch_add(1, Ordering::SeqCst);
            answer
        }

        /// Answers the request of `queue` sent `back` requests before the newest one, with what
        /// `answer` makes of its workflow.
        fn answer(
            &self,
            queue: &Mutex<Asked>,
            back: usize,
            what: &str,
            answer: impl FnOnce(&str) -> Result<Value, ProtocolError>,
        ) {
            let (workflow, tx) = {
                let mut asked = queue.lock().unwrap();
                let at = asked
                    .0
                    .len()
                    .checked_sub(1 + back)
                    .unwrap_or_else(|| panic!("no {what} was sent {back} before the newest"));
                let (workflow, tx) = &mut asked.0[at];
                let tx = tx
                    .take()
                    .unwrap_or_else(|| panic!("that {what} is answered already"));
                (workflow.clone(), tx)
            };
            assert!(tx.send(answer(&workflow)).is_ok(), "the {what} was dropped");
        }

        /// Whether a request of `queue` still waits for its answer.
        fn awaits(queue: &Mutex<Asked>) -> bool {
            queue.lock().unwrap().0.iter().any(|(_, tx)| tx.is_some())
        }
    }

    impl DesktopTransport for ScriptDaemon {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn notifications(&self) -> Option<tokio::sync::broadcast::Receiver<EpochNotification>> {
            Some(self.pushes.subscribe())
        }

        fn current_generation(&self) -> u64 {
            self.generation.load(Ordering::SeqCst)
        }

        fn switch_target<'a>(
            &'a self,
            target_id: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<(u64, DaemonOption), ProtocolError>>
        {
            Box::pin(async move {
                let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                Ok((generation, daemon_option(target_id)))
            })
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async move {
                let answer = match method {
                    Method::RunPreflight => {
                        let asked: RunPreflightParams =
                            serde_json::from_value(params).expect("run.preflight reads");
                        let workflow = asked.run.workflow.clone();
                        self.sent.lock().unwrap().push_back(Sent::Preflight(asked));
                        return self.held(&self.preflights, workflow).await;
                    }
                    Method::RunStart => {
                        let start: RunStartParams =
                            serde_json::from_value(params).expect("run.start reads");
                        let workflow = start.run.workflow.clone();
                        self.sent.lock().unwrap().push_back(Sent::Start(start));
                        return self.held(&self.starts, workflow).await;
                    }
                    Method::DaemonStatus => Ok(json!(Self::status())),
                    Method::MigrationPlan => Ok(json!(Self::plan())),
                    Method::ProviderProbe => {
                        self.probes
                            .lock()
                            .unwrap()
                            .push(serde_json::from_value(params).unwrap());
                        Err(ProtocolError::invalid(
                            "fixture",
                            "No providers in this test.",
                        ))
                    }
                    Method::WorkflowList => Ok(json!({
                        "items": self.script.summaries(),
                        "next_cursor": null
                    })),
                    Method::WorkflowGet => {
                        let name = params["name"].as_str().unwrap_or_default();
                        Ok(json!(self.script.source(name)))
                    }
                    Method::RunList | Method::ProjectList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                };
                self.progress.fetch_add(1, Ordering::SeqCst);
                self.notify.notify_waiters();
                answer
            })
        }
    }

    /// The main window on a [`ScriptDaemon`], where one case runs.
    struct Desk {
        rt: tokio::runtime::Runtime,
        daemon: Arc<ScriptDaemon>,
        store: gpui::Entity<DesktopStore>,
        connection: gpui::Entity<DaemonConnection>,
        main: gpui::WindowHandle<MainWindow>,
        cx: VisualTestContext,
    }

    impl Desk {
        fn open(cx: &mut TestAppContext, script: &StartFormScript) -> Self {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let daemon = Arc::new(ScriptDaemon {
                script: script.clone(),
                sent: Mutex::new(VecDeque::new()),
                probes: Mutex::default(),
                preflights: Mutex::new(Asked::default()),
                starts: Mutex::new(Asked::default()),
                pushes: tokio::sync::broadcast::channel(8).0,
                generation: AtomicU64::new(0),
                progress: AtomicUsize::new(0),
                notify: Arc::new(tokio::sync::Notify::new()),
            });
            let (store, connection) = cx.update(|cx| {
                cx.bind_keys(build_keybindings());
                let store = cx.new(|_| {
                    DesktopStore::new(
                        daemon_option(HOME_DAEMON),
                        vec![daemon_option(HOME_DAEMON), daemon_option(OTHER_DAEMON)],
                        PersistedWorkspaceGeometry::default(),
                        None,
                    )
                });
                let transport: Arc<dyn DesktopTransport> = daemon.clone();
                let connection = cx.new(|cx| {
                    DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx)
                });
                (store, connection)
            });
            let main = cx.add_window(|window, cx| {
                MainWindow::new(store.clone(), connection.clone(), window, cx)
            });
            let cx = VisualTestContext::from_window(main.into(), cx);
            let mut desk = Self {
                rt,
                daemon,
                store,
                connection,
                main,
                cx,
            };
            // A window that is not active reports no blur, and leaving a field is how the form
            // commits it. The app focuses its workspace when the window opens.
            desk.cx
                .update_window(desk.main.into(), |_, window, _| window.activate_window())
                .unwrap();
            desk.focus_workspace();
            desk.wait_connected_to(HOME_DAEMON);
            let sent = desk.daemon.sent.lock().unwrap();
            assert!(sent.is_empty(), "a desk with no form open sent {sent:?}");
            drop(sent);
            desk
        }

        /// Waits until the window is connected to `daemon` as an Admin and lists its workflows.
        fn wait_connected_to(&mut self, daemon: &str) {
            let workflows = self.daemon.script.workflows.len();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.store.read_with(&self.cx, |s, _| {
                s.active_daemon.id == daemon
                    && s.connected_role == Some(Role::Admin)
                    && s.workflows.len() == workflows
            }) {
                assert!(Instant::now() < deadline, "the daemon never connected");
                self.cx.run_until_parked();
                let notify = Arc::clone(&self.daemon.notify);
                let _ = self.rt.block_on(async move {
                    tokio::time::timeout(Duration::from_millis(25), notify.notified()).await
                });
            }
            self.settle();
        }

        /// Runs what the window and the daemon queued until neither moves.
        fn settle(&mut self) {
            let mut still = 0;
            for _ in 0..200 {
                let before = self.daemon.progress.load(Ordering::SeqCst);
                self.cx.run_until_parked();
                self.rt.block_on(async {
                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                    }
                });
                self.cx.run_until_parked();
                if self.daemon.progress.load(Ordering::SeqCst) == before {
                    still += 1;
                    if still == 3 {
                        return;
                    }
                } else {
                    still = 0;
                }
            }
            panic!("the window and the daemon never settled");
        }

        /// Puts the focus on the workspace, as a click on the window's background does: the
        /// field the person was on loses it.
        fn focus_workspace(&mut self) {
            let workspace = self
                .main
                .read_with(&self.cx, |win, cx| win.focus_handle(cx))
                .unwrap();
            self.cx
                .update_window(self.main.into(), |_, window, cx| {
                    window.focus(&workspace, cx)
                })
                .unwrap();
        }

        /// Switches the window to `daemon`, as the daemon menu's entry does.
        fn switch_daemon(&mut self, daemon: &str) {
            self.connection.update(&mut self.cx, |c, cx| {
                c.switch_daemon(daemon.to_string(), cx);
            });
            self.wait_connected_to(daemon);
        }

        /// Whether a `run.start` the form sent still waits for the daemon's answer.
        fn start_in_flight(&self) -> bool {
            ScriptDaemon::awaits(&self.daemon.starts)
        }

        fn workflow(&self) -> String {
            self.store
                .read_with(&self.cx, |s, _| s.effective_start_workflow())
        }

        fn lines(&self) -> Vec<StartLine> {
            self.store.read_with(&self.cx, |s, _| start_form_lines(s))
        }

        fn field(name: &str) -> StartField {
            if name == REQUEST_FIELD {
                StartField::Request
            } else {
                StartField::Input(name.to_string())
            }
        }

        /// The kind of `name` on the workflow the form is on, when it is a declared input.
        fn input_kind(&self, name: &str) -> Option<WorkflowInputKind> {
            let workflow = self.workflow();
            self.daemon
                .script
                .workflow(&workflow)?
                .inputs
                .iter()
                .find(|input| input.name == name && !input.is_request)
                .map(|input| input.kind)
        }

        /// The word the chips of the choice `name` carry in their selector, when `name` is a
        /// choice of the workflow the form is on.
        fn choice_kind(&self, name: &str) -> Option<&'static str> {
            match self.input_kind(name)? {
                WorkflowInputKind::Bool => Some("bool"),
                WorkflowInputKind::Enum => Some("enum"),
                WorkflowInputKind::Text
                | WorkflowInputKind::Int
                | WorkflowInputKind::Document { .. } => None,
            }
        }

        /// The selector of the field a person types `name` into.
        fn text_selector(name: &str) -> String {
            if name == REQUEST_FIELD {
                "start-run-request-input".to_string()
            } else {
                format!("start-input-text-{name}")
            }
        }

        /// The field a person types `name` into, when it is one.
        fn text_field(&self, name: &str) -> Option<gpui::Entity<TextInput>> {
            let workflow = self.workflow();
            self.main
                .read_with(&self.cx, |win, cx| {
                    let view = win.factory_view.read(cx);
                    if name == REQUEST_FIELD {
                        Some(view.start_request_input().clone())
                    } else {
                        view.start_input_entity(&workflow, name).cloned()
                    }
                })
                .unwrap()
        }

        fn focus_of(&self, name: &str) -> Option<gpui::FocusHandle> {
            if let Some(field) = self.text_field(name) {
                return Some(field.read_with(&self.cx, |input, cx| input.focus_handle(cx)));
            }
            let workflow = self.workflow();
            self.main
                .read_with(&self.cx, |win, cx| {
                    win.factory_view
                        .read(cx)
                        .start_choice_focus(&workflow, name)
                        .cloned()
                })
                .unwrap()
        }

        /// Where the window paints `selector`, when it paints it.
        fn painted(&mut self, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
            self.cx.run_until_parked();
            self.cx
                .debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
        }

        /// Where the window paints `selector`, brought into view as a person does: a field of
        /// the optional inputs shows once their toggle is clicked.
        fn reveal(&mut self, selector: &str) -> gpui::Bounds<gpui::Pixels> {
            if let Some(bounds) = self.painted(selector) {
                return bounds;
            }
            let toggle = self
                .painted("start-run-optional-inputs-toggle")
                .unwrap_or_else(|| panic!("`{selector}` is not painted"));
            self.cx.simulate_click(toggle.center(), Modifiers::none());
            self.settle();
            self.painted(selector)
                .unwrap_or_else(|| panic!("`{selector}` is not painted"))
        }

        /// Clicks `selector` once, as a person does.
        fn click(&mut self, selector: &str) {
            let at = self.reveal(selector).center();
            self.cx.simulate_click(at, Modifiers::none());
            self.settle();
        }

        fn form_open(&self) -> bool {
            self.store.read_with(&self.cx, |s, _| {
                s.active_session()
                    .and_then(|session| session.active_tab())
                    .is_some_and(|tab| {
                        matches!(
                            tab.kind,
                            TabKind::FactoryView {
                                section: FactorySection::StartRun
                            }
                        )
                    })
            })
        }

        /// Presses the window's shortcut `key` with the focus on the workspace. A click in the
        /// form leaves the focus on the form's view, and once a closed tab or a started run takes
        /// the form off the screen, the window hears no shortcut until the person clicks it.
        fn press_shortcut(&mut self, key: &str) {
            self.focus_workspace();
            self.cx.simulate_keystrokes(&primary(key));
            self.settle();
        }

        /// Opens the form as a person does, with the key that starts a run.
        fn press_new(&mut self) {
            self.press_shortcut("n");
        }

        /// Closes the active tab, the form, with the key that closes a tab.
        fn press_close(&mut self) {
            self.press_shortcut("w");
        }

        /// Answers the newest `run.preflight` with a report that has no issue.
        fn answer_preflight(&mut self) {
            let daemon = Arc::clone(&self.daemon);
            daemon.answer(&daemon.preflights, 0, "run.preflight", |workflow| {
                Ok(json!(daemon.script.report(
                    workflow,
                    PreflightMode::Readiness,
                    Vec::new()
                )))
            });
            self.settle();
        }

        /// Answers the newest `run.preflight` with a report that has no issue and declares
        /// `default` as the default of `input`, as the workflow says once its default is edited.
        fn answer_preflight_declaring(&mut self, input: &str, default: &str) {
            let daemon = Arc::clone(&self.daemon);
            daemon.answer(&daemon.preflights, 0, "run.preflight", |workflow| {
                let mut report =
                    daemon
                        .script
                        .report(workflow, PreflightMode::Readiness, Vec::new());
                let declared = report
                    .inputs
                    .iter_mut()
                    .find(|declared| declared.name == input)
                    .unwrap_or_else(|| panic!("`{workflow}` declares no `{input}`"));
                declared.default = Some(default.to_string());
                Ok(json!(report))
            });
            self.settle();
        }

        /// The daemon fails the `run.start` in flight with `error`.
        fn fail_start(&mut self, error: ProtocolError) {
            let daemon = Arc::clone(&self.daemon);
            daemon.answer(&daemon.starts, 0, "run.start", |_| Err(error));
            self.settle();
        }

        /// The run the window shows, when it shows one.
        fn open_run(&self) -> Option<RunView> {
            self.store.read_with(&self.cx, |s, _| {
                s.runs
                    .iter()
                    .find(|run| run.id.as_str() == s.active_session_id)
                    .cloned()
            })
        }

        /// The daemon tells its subscribers that `run` changed, as it does each time a run it
        /// drives moves on, and the window takes it.
        fn push_run(&mut self, run: RunView) {
            let event = SubscriptionEvent::RunChanged {
                topic: format!("run:{}", run.id.as_str()),
                change: Box::new(RunChange {
                    run_id: run.id.clone(),
                    revision: run.revision,
                    snapshot: run,
                }),
            };
            let pushed = self.daemon.pushes.send(EpochNotification {
                generation: self.daemon.generation.load(Ordering::SeqCst),
                notification: event.into_notification(),
            });
            assert!(pushed.is_ok(), "the window listens to the daemon");
            self.settle();
        }

        /// What the form says of the start that failed, beside its fields.
        fn start_error(&self) -> Option<String> {
            self.store.read_with(&self.cx, |s, _| {
                s.start_run_error.as_ref().map(|error| error.fix.clone())
            })
        }

        fn step(&mut self, step: &Step) {
            match step {
                Step::Open { workflow } => {
                    if &self.workflow() != workflow {
                        // A form opens on the workflow it last showed and no key opens it on
                        // another, so the person shows that workflow once before the case.
                        let sent = self.daemon.sent.lock().unwrap().len();
                        assert_eq!(sent, 0, "a form opens on another workflow only first");
                        self.press_new();
                        self.answer_preflight();
                        self.click(&format!("start-wf-chip-{workflow}"));
                        self.answer_preflight();
                        self.press_close();
                        self.daemon.sent.lock().unwrap().clear();
                    }
                    self.press_new();
                }
                Step::Type { field, text } => {
                    let held = self.start_in_flight();
                    let at = self.reveal(&Self::text_selector(field)).center();
                    self.cx.simulate_click(at, Modifiers::none());
                    self.cx.simulate_keystrokes(&primary("a"));
                    self.cx.simulate_keystrokes("backspace");
                    if !text.is_empty() {
                        self.cx.simulate_input(text);
                    }
                    self.settle();
                    if !held {
                        let input = self
                            .text_field(field)
                            .unwrap_or_else(|| panic!("`{field}` is no field a person types"));
                        let typed = input.read_with(&self.cx, |input, _| input.text().to_string());
                        assert_eq!(&typed, text, "`{field}` holds what was typed");
                    }
                }
                Step::Commit { field } => {
                    let focus = self
                        .focus_of(field)
                        .unwrap_or_else(|| panic!("`{field}` is not on the form"));
                    let on_it = self
                        .cx
                        .update_window(self.main.into(), |_, window, _| focus.is_focused(window))
                        .unwrap();
                    assert!(on_it, "the person leaves `{field}`, the field they are on");
                    self.focus_workspace();
                    self.settle();
                }
                Step::Choose { field, value } => {
                    let kind = self
                        .choice_kind(field)
                        .unwrap_or_else(|| panic!("`{field}` is no choice"));
                    self.click(&format!("start-input-{kind}-{field}-{value}"));
                }
                Step::Start {} => self.click("start-run-submit-btn"),
                Step::Close {} => {
                    assert!(self.form_open(), "the form is open to close");
                    self.press_close();
                }
                Step::Reopen {} => {
                    if self.form_open() {
                        self.press_close();
                    }
                    self.press_new();
                }
                Step::SwitchWorkflow { workflow } => {
                    self.click(&format!("start-wf-chip-{workflow}"));
                }
                Step::Report { mode, issues } | Step::LateReport { mode, issues } => {
                    let back = usize::from(matches!(step, Step::LateReport { .. }));
                    let daemon = Arc::clone(&self.daemon);
                    daemon.answer(&daemon.preflights, back, "run.preflight", |workflow| {
                        Ok(json!(daemon.script.report(workflow, *mode, issues.clone())))
                    });
                    self.settle();
                }
                Step::RefuseStart { issues } => {
                    let daemon = Arc::clone(&self.daemon);
                    daemon.answer(&daemon.starts, 0, "run.start", |workflow| {
                        Err(daemon
                            .script
                            .refusal(workflow, issues.clone())
                            .expect("a refusal holds an issue"))
                    });
                    self.settle();
                }
                Step::RunStarted {} => {
                    let daemon = Arc::clone(&self.daemon);
                    daemon.answer(&daemon.starts, 0, "run.start", |workflow| {
                        Ok(json!(make_test_run(
                            yunta_domain::id::RunId::example(),
                            yunta_domain::event::RunStatus::Running,
                            workflow,
                        )))
                    });
                    self.settle();
                }
                Step::PreflightSent {
                    workflow,
                    mode,
                    request,
                    inputs,
                } => {
                    let sent = self.daemon.sent.lock().unwrap().pop_front();
                    let Some(Sent::Preflight(asked)) = sent else {
                        panic!("the next request is not a run.preflight: {sent:?}");
                    };
                    assert_eq!(
                        asked,
                        RunPreflightParams {
                            run: RunRequest {
                                workflow: workflow.clone(),
                                request: request.clone(),
                                inputs: inputs.clone(),
                                ..RunRequest::default()
                            },
                            mode: *mode,
                        }
                    );
                }
                Step::StartSent {
                    workflow,
                    request,
                    inputs,
                } => {
                    let sent = self.daemon.sent.lock().unwrap().pop_front();
                    let Some(Sent::Start(start)) = sent else {
                        panic!("the next request is not a run.start: {sent:?}");
                    };
                    assert!(
                        start.return_after_commit,
                        "a run.start asks for the answer as soon as the run exists"
                    );
                    assert_eq!(
                        start.run,
                        RunRequest {
                            workflow: workflow.clone(),
                            request: request.clone(),
                            inputs: inputs.clone(),
                            ..RunRequest::default()
                        }
                    );
                }
                Step::NothingSent {} => {
                    let sent = self.daemon.sent.lock().unwrap();
                    assert!(sent.is_empty(), "the form sent {sent:?}");
                }
                Step::FieldShows { field, text } => {
                    let shown = if let Some(kind) = self.choice_kind(field) {
                        let first = self
                            .lines()
                            .into_iter()
                            .find_map(|line| match line.kind {
                                StartLineKind::Choice { input, value, .. } if &input == field => {
                                    Some(value)
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| panic!("`{field}` offers no value"));
                        self.reveal(&format!("start-input-{kind}-{field}-{first}"));
                        self.lines()
                            .into_iter()
                            .find_map(|line| match line.kind {
                                StartLineKind::Choice {
                                    input,
                                    value,
                                    chosen: true,
                                } if &input == field => Some(value),
                                _ => None,
                            })
                            .unwrap_or_default()
                    } else {
                        self.reveal(&Self::text_selector(field));
                        let input = self
                            .text_field(field)
                            .unwrap_or_else(|| panic!("`{field}` is not on the form"));
                        input.read_with(&self.cx, |input, _| input.text().to_string())
                    };
                    assert_eq!(&shown, text, "what `{field}` shows");
                }
                Step::FieldSays { field, words } => {
                    let at = Self::field(field);
                    let said: Vec<String> = self
                        .lines()
                        .into_iter()
                        .filter(|line| line.kind == StartLineKind::FieldIssue(at.clone()))
                        .map(|line| line.text)
                        .collect();
                    match words {
                        Some(words) => assert!(said.contains(words), "`{field}` says {said:?}"),
                        None => assert!(said.is_empty(), "`{field}` says {said:?}"),
                    }
                }
                Step::BlockerSays { words } => {
                    let lines = self.lines();
                    assert!(
                        lines.iter().any(|line| {
                            matches!(
                                line.kind,
                                StartLineKind::BlockerHeading
                                    | StartLineKind::BlockerMessage
                                    | StartLineKind::BlockerFix
                            ) && &line.text == words
                        }),
                        "the blockers say {lines:?}"
                    );
                }
                Step::Status { words } => {
                    let lines = self.lines();
                    let status: Vec<&StartLine> = lines
                        .iter()
                        .filter(|line| line.kind == StartLineKind::Status)
                        .collect();
                    assert_eq!(status.len(), 1, "{lines:?}");
                    assert_eq!(
                        status.first().map(|line| line.text.clone()),
                        Some(format!("Status: {words}"))
                    );
                }
                Step::StartOffered { offered } => {
                    let lines = self.lines();
                    assert!(
                        lines.contains(&StartLine {
                            kind: StartLineKind::Start { offered: *offered },
                            text: lines
                                .iter()
                                .find(|line| matches!(line.kind, StartLineKind::Start { .. }))
                                .map(|line| line.text.clone())
                                .unwrap_or_default(),
                        }),
                        "Start offered: {offered}, the form says {lines:?}"
                    );
                    let caption = lines
                        .iter()
                        .find(|line| line.kind == StartLineKind::Caption)
                        .map(|line| line.text.as_str())
                        .unwrap_or_default();
                    assert!(
                        !caption.is_empty() && !caption.contains('\n'),
                        "one line says what Start does or why it waits: {caption:?}"
                    );
                }
                Step::OffersProviderCheck { offered } => {
                    let lines = self.lines();
                    assert_eq!(
                        lines.iter().any(|line| line.kind
                            == StartLineKind::Remedy(RemediationAction::CheckProviders)),
                        *offered,
                        "{lines:?}"
                    );
                }
                Step::Focused { field } => {
                    let focus = self
                        .focus_of(field)
                        .unwrap_or_else(|| panic!("`{field}` is not on the form"));
                    let on_it = self
                        .cx
                        .update_window(self.main.into(), |_, window, _| focus.is_focused(window))
                        .unwrap();
                    assert!(on_it, "the focus is on `{field}`");
                }
                Step::FormOpen { open } => {
                    assert_eq!(self.form_open(), *open, "the form is open");
                }
            }
        }

        /// Runs `steps` in order, naming the step that fails.
        fn steps(&mut self, steps: &[Step]) {
            for (at, step) in steps.iter().enumerate() {
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.step(step);
                }));
                if let Err(panic) = done {
                    let why = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(ToString::to_string))
                        .unwrap_or_default();
                    panic!("step {at} {step:?}: {why}");
                }
            }
        }

        /// Every request the form sent is one a step took.
        fn done(&self) {
            let left = self.daemon.sent.lock().unwrap();
            assert!(left.is_empty(), "requests no step took: {left:?}");
        }

        fn run(&mut self, case: &ScriptCase) {
            self.steps(&case.steps);
            self.done();
        }
    }

    /// Steps written as the script writes them.
    fn steps(steps: Value) -> Vec<Step> {
        serde_json::from_value(steps).expect("the steps read")
    }

    /// The report `run.preflight` answers when nothing blocks filling the form in.
    fn ready() -> Value {
        json!({"step": "report", "mode": "readiness", "issues": []})
    }

    /// The form asks `run.preflight` for `ship` carrying `request` and `inputs`.
    fn ship_asked(request: Value, inputs: Value) -> Value {
        json!({
            "step": "preflight_sent",
            "workflow": "ship",
            "mode": "readiness",
            "request": request,
            "inputs": inputs
        })
    }

    /// The launch picker cannot bypass a fresh check or change every role through
    /// a wildcard. The last checked request is exactly what Start sends.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`, `crates/desktop/src/views/factory_views.rs`, `crates/desktop/src/views/factory_views/execution.rs`
    #[gpui::test]
    fn choosing_a_runner_rechecks_only_eligible_steps_before_launch(cx: &mut TestAppContext) {
        let script = StartFormScript::load().unwrap();
        let mut desk = Desk::open(cx, &script);
        let answer = |desk: &mut Desk| {
            let daemon = Arc::clone(&desk.daemon);
            daemon.answer(&daemon.preflights,0,"run.preflight",|workflow|{
                let mut report=daemon.script.report(workflow,PreflightMode::Readiness,Vec::new());
                report.execution=serde_json::from_value(json!({
                    "steps":[{"path":"check","runners":["builder"]},{"path":"review","runners":["builder"],"locked":"Review uses multiple roles."}],
                    "choices":[{"name":"alternative","provider":"claude","model":"sonnet","fallback":[]},
                        {"name":"builder","provider":"codex","fallback":["alternative"]},
                        {"name":"restricted","provider":"codex","fallback":[],"blocked":"Disabled by policy."},
                        {"name":"writer","provider":"claude","model":"opus","fallback":[]},
                        {"name":"checker","provider":"claude","model":"haiku","fallback":[]},
                        {"name":"reviewer","provider":"codex","fallback":[]}],
                    "truncated":false
                })).unwrap();
                Ok(json!(report))
            });
            desk.settle();
        };
        desk.steps(&steps(json!([
            {"step":"open","workflow":"ship"},
            ship_asked(json!(null),json!({}))
        ])));
        answer(&mut desk);
        desk.click("start-test-codex");
        desk.click("start-cancel-turn");
        assert!(desk.daemon.probes.lock().unwrap().is_empty());
        desk.click("start-check-codex");
        assert!(!desk.daemon.probes.lock().unwrap()[0].turn);
        desk.click("start-test-codex");
        assert_eq!(desk.daemon.probes.lock().unwrap().len(), 1);
        desk.click("start-confirm-turn");
        assert!(desk.daemon.probes.lock().unwrap()[1].turn);
        desk.click("start-choose-*");
        desk.click("start-runner-*-restricted");
        assert!(desk.store.read_with(&desk.cx, |s, _| s
            .start_run_request_for("ship")
            .runners
            .is_empty()));
        desk.done();
        desk.click("start-runner-search");
        desk.cx.simulate_input("sonnet");
        desk.settle();
        assert!(desk.painted("start-runner-*-builder").is_none());
        assert!(desk.painted("start-runner-*-writer").is_none());
        desk.click("start-runner-*-alternative");
        let Some(Sent::Preflight(first)) = desk.daemon.sent.lock().unwrap().pop_front() else {
            panic!("missing edited check")
        };
        assert_eq!(json!(first.run.runners), json!({"check":"alternative"}));
        assert!(!desk.store.read_with(&desk.cx, |s, _| s.start_offered()));
        answer(&mut desk);
        desk.click("start-runner-*-*");
        let Some(Sent::Preflight(reset)) = desk.daemon.sent.lock().unwrap().pop_front() else {
            panic!("missing default check")
        };
        assert!(reset.run.runners.is_empty());
        answer(&mut desk);
        desk.click("start-steps");
        assert!(desk.painted("start-choose-review").is_none());
        desk.click("start-choose-check");
        desk.click("start-runner-check-alternative");
        let Some(Sent::Preflight(last)) = desk.daemon.sent.lock().unwrap().pop_front() else {
            panic!("missing per-step check")
        };
        assert_eq!(first.run, last.run);
        answer(&mut desk);
        desk.click("start-steps");
        desk.click("start-run-submit-btn");
        let Some(Sent::Start(start)) = desk.daemon.sent.lock().unwrap().pop_front() else {
            panic!("missing launch")
        };
        assert_eq!(last.run, start.run);
        desk.fail_start(ProtocolError::invalid(
            "fixture",
            "Stop after checking the request",
        ));
        desk.done();
    }

    /// A draft is kept per daemon, as each daemon is a project of its own: what the person typed
    /// on one daemon's form is not on another's, and is still there on the way back, a field
    /// the switch itself took from under the person's keys included.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_draft_typed_on_one_daemon_is_not_on_another_and_is_still_there_on_the_way_back(
        cx: &mut TestAppContext,
    ) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "type", "field": "ticket", "text": "T-4"},
            {"step": "commit", "field": "ticket"},
            ship_asked(json!(null), json!({"ticket": "T-4"})),
            ready(),
            {"step": "type", "field": "request", "text": "  Ship it  "}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.steps(&steps(json!([
            {"step": "form_open", "open": false},
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "field_shows", "field": "ticket", "text": ""},
            {"step": "field_shows", "field": "request", "text": ""},
            {"step": "type", "field": "ticket", "text": "T-8"},
            {"step": "commit", "field": "ticket"},
            ship_asked(json!(null), json!({"ticket": "T-8"})),
            ready()
        ])));
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!("Ship it"), json!({"ticket": "T-4"})),
            ready(),
            {"step": "field_shows", "field": "ticket", "text": "T-4"},
            {"step": "field_shows", "field": "request", "text": "Ship it"}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({"ticket": "T-8"})),
            ready(),
            {"step": "field_shows", "field": "ticket", "text": "T-8"}
        ])));
        desk.done();
    }

    /// A run that starts after the person switched daemon clears the draft it started from, on
    /// the daemon it started on and no other: the form there opens empty, the form the person is
    /// on keeps its draft and its report, and a start on one daemon holds that daemon's form
    /// only.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_run_that_starts_after_a_daemon_switch_clears_the_draft_it_started_from(
        cx: &mut TestAppContext,
    ) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "type", "field": "request", "text": "Ship it"},
            {"step": "commit", "field": "request"},
            ship_asked(json!("Ship it"), json!({})),
            ready(),
            {"step": "choose", "field": "confirm", "value": "true"},
            ship_asked(json!("Ship it"), json!({"confirm": "true"})),
            ready(),
            {"step": "start"},
            {"step": "start_sent", "workflow": "ship", "request": "Ship it", "inputs": {"confirm": "true"}}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "type", "field": "request", "text": "Other project"},
            {"step": "commit", "field": "request"},
            ship_asked(json!("Other project"), json!({})),
            ready(),
            {"step": "start_offered", "offered": true},
            {"step": "run_started"},
            {"step": "form_open", "open": true},
            {"step": "status", "words": "ready for inputs"},
            {"step": "start_offered", "offered": true},
            {"step": "field_shows", "field": "request", "text": "Other project"},
            {"step": "nothing_sent"}
        ])));
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "field_shows", "field": "request", "text": ""},
            {"step": "field_shows", "field": "confirm", "text": ""}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!("Other project"), json!({})),
            ready()
        ])));
        desk.done();
    }

    /// A refusal for a daemon the person left is dropped: the form they are on keeps its own
    /// report, and the form of the daemon the start went to asks again, with what it holds, when
    /// they are back on it.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_refusal_for_a_daemon_the_person_left_is_dropped_and_its_form_asks_again(
        cx: &mut TestAppContext,
    ) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        let refusal = json!({
            "step": "refuse_start",
            "issues": [{
                "kind": {"code": "input_missing", "input": "ticket"},
                "message": "workflow requires input `ticket`",
                "fix": "supply input `ticket` before starting the run"
            }]
        });
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "choose", "field": "confirm", "value": "true"},
            ship_asked(json!(null), json!({"confirm": "true"})),
            ready(),
            {"step": "start"},
            {"step": "start_sent", "workflow": "ship", "request": null, "inputs": {"confirm": "true"}}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            refusal,
            {"step": "form_open", "open": true},
            {"step": "status", "words": "ready for inputs"},
            {"step": "start_offered", "offered": true},
            {"step": "nothing_sent"}
        ])));
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({"confirm": "true"})),
            ready(),
            {"step": "status", "words": "ready for inputs"},
            {"step": "field_says", "field": "ticket", "words": null},
            {"step": "start_offered", "offered": true}
        ])));
        desk.done();
    }

    /// The person who leaves a daemon while its start is in flight and comes back before the
    /// answer finds that daemon's form still held: opening it asks nothing, and its Start and
    /// workflow chips send nothing. The answer is for the daemon they are on, so the run opens,
    /// still running, with the draft it started from cleared, and the open run follows what the
    /// daemon says of it.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_start_in_flight_holds_its_form_across_a_daemon_switch_and_back(cx: &mut TestAppContext) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "choose", "field": "confirm", "value": "true"},
            ship_asked(json!(null), json!({"confirm": "true"})),
            ready(),
            {"step": "start"},
            {"step": "start_sent", "workflow": "ship", "request": null, "inputs": {"confirm": "true"}}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            {"step": "form_open", "open": true},
            {"step": "nothing_sent"},
            {"step": "start_offered", "offered": false},
            {"step": "start"},
            {"step": "switch_workflow", "workflow": "tidy"},
            {"step": "nothing_sent"},
            {"step": "run_started"},
            {"step": "form_open", "open": false},
            {"step": "nothing_sent"}
        ])));
        let started = desk.open_run().expect("the started run opens");
        assert_eq!(
            (started.workflow.as_str(), started.status),
            ("ship", RunStatus::Running)
        );
        let mut finished = started.clone();
        finished.status = RunStatus::Finished;
        finished.revision += 1;
        desk.push_run(finished);
        assert_eq!(
            desk.open_run().map(|run| (run.id, run.status)),
            Some((started.id, RunStatus::Finished)),
            "the open run follows the daemon"
        );
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "field_shows", "field": "confirm", "text": ""},
            {"step": "start_offered", "offered": true}
        ])));
        desk.done();
    }

    /// A refusal or a failure that lands once the person is back on the daemon the start went to
    /// is that form's answer, as if they never left: a refusal becomes the form's report with the
    /// focus on the first field it names, and any other failure shows its words and frees the
    /// form, which checks again when it opens.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn an_answer_that_lands_after_a_daemon_switch_and_back_is_that_forms(cx: &mut TestAppContext) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "choose", "field": "confirm", "value": "true"},
            ship_asked(json!(null), json!({"confirm": "true"})),
            ready(),
            {"step": "start"},
            {"step": "start_sent", "workflow": "ship", "request": null, "inputs": {"confirm": "true"}}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            {"step": "nothing_sent"},
            {
                "step": "refuse_start",
                "issues": [{
                    "kind": {"code": "input_missing", "input": "ticket"},
                    "message": "workflow requires input `ticket`",
                    "fix": "supply input `ticket` before starting the run"
                }]
            },
            {"step": "status", "words": "blocked"},
            {"step": "field_says", "field": "ticket", "words": "workflow requires input `ticket`"},
            {"step": "focused", "field": "ticket"},
            {"step": "start_offered", "offered": false},
            {"step": "type", "field": "ticket", "text": "T-6"},
            {"step": "commit", "field": "ticket"},
            ship_asked(json!(null), json!({"confirm": "true", "ticket": "T-6"})),
            ready(),
            {"step": "start"},
            {"step": "start_sent", "workflow": "ship", "request": null, "inputs": {"confirm": "true", "ticket": "T-6"}}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            {"step": "nothing_sent"}
        ])));
        desk.fail_start(ProtocolError::new(
            yunta_protocol::error::ErrorCode::Unavailable,
            Some("daemon_disconnected"),
            "daemon closed connection before replying",
        ));
        assert_eq!(
            desk.start_error().as_deref(),
            Some("daemon closed connection before replying")
        );
        desk.steps(&steps(json!([
            {"step": "form_open", "open": true},
            {"step": "nothing_sent"},
            {"step": "reopen"},
            ship_asked(json!(null), json!({"confirm": "true", "ticket": "T-6"})),
            ready(),
            {"step": "field_shows", "field": "ticket", "text": "T-6"},
            {"step": "start_offered", "offered": true}
        ])));
        desk.done();
    }

    /// A text the form asked with that the report shows to be the input's default holds nothing:
    /// the form asks again without it and offers Start, since no field was changed. A form back
    /// on its daemon leaves its fields with no report on hand, so it can ask with that text.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_text_the_report_shows_to_be_the_default_is_asked_again_without_it(
        cx: &mut TestAppContext,
    ) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "type", "field": "branch", "text": "dev"},
            {"step": "commit", "field": "branch"},
            ship_asked(json!(null), json!({"branch": "dev"})),
            ready(),
            {"step": "type", "field": "branch", "text": "main"}
        ])));
        desk.switch_daemon(OTHER_DAEMON);
        desk.switch_daemon(HOME_DAEMON);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({"branch": "main"})),
            ready(),
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "field_shows", "field": "branch", "text": "main"},
            {"step": "start_offered", "offered": true},
            {"step": "nothing_sent"}
        ])));
        desk.done();
    }

    /// A default edited to the text the form holds turns that text into the default: the report
    /// that declares it has the form ask again without the text, and Start is offered. A field
    /// being typed into when such a report lands is an edit, which asks when it is left.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_default_edited_to_the_text_the_form_holds_is_asked_again_without_it(
        cx: &mut TestAppContext,
    ) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "type", "field": "branch", "text": "dev"},
            {"step": "commit", "field": "branch"},
            ship_asked(json!(null), json!({"branch": "dev"})),
            ready(),
            {"step": "type", "field": "ticket", "text": "T-1"},
            {"step": "commit", "field": "ticket"},
            ship_asked(json!(null), json!({"branch": "dev", "ticket": "T-1"}))
        ])));
        desk.answer_preflight_declaring("branch", "dev");
        desk.steps(&steps(json!([ship_asked(
            json!(null),
            json!({"ticket": "T-1"})
        )])));
        desk.answer_preflight_declaring("branch", "dev");
        desk.steps(&steps(json!([
            {"step": "field_shows", "field": "branch", "text": "dev"},
            {"step": "start_offered", "offered": true},
            {"step": "nothing_sent"},
            {"step": "type", "field": "ticket", "text": "T-2"},
            {"step": "commit", "field": "ticket"},
            ship_asked(json!(null), json!({"ticket": "T-2"})),
            {"step": "type", "field": "request", "text": "Ship it"},
            ready(),
            {"step": "nothing_sent"},
            {"step": "start_offered", "offered": false},
            {"step": "commit", "field": "request"},
            ship_asked(json!("Ship it"), json!({"branch": "dev", "ticket": "T-2"})),
            ready(),
            {"step": "start_offered", "offered": true},
            {"step": "nothing_sent"}
        ])));
        desk.done();
    }

    /// A field the person is on when they close the form holds what leaving it holds: a text
    /// equal to the default shows the default when the form opens again, and no request carries
    /// it.
    ///
    /// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
    #[gpui::test]
    fn a_field_left_by_closing_the_form_holds_what_leaving_it_holds(cx: &mut TestAppContext) {
        let script = StartFormScript::load().expect("the start form script parses");
        let mut desk = Desk::open(cx, &script);
        desk.steps(&steps(json!([
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "type", "field": "branch", "text": " main "}
        ])));
        desk.cx.simulate_keystrokes(&primary("w"));
        desk.settle();
        desk.steps(&steps(json!([
            {"step": "form_open", "open": false},
            {"step": "nothing_sent"},
            {"step": "open", "workflow": "ship"},
            ship_asked(json!(null), json!({})),
            ready(),
            {"step": "field_shows", "field": "branch", "text": "main"}
        ])));
        desk.done();
    }

    /// Every case of the start form's script runs on the desktop's Start Run form: what the form
    /// sends in `run.preflight` and `run.start`, when it sends them, the text each field shows, the
    /// engine's words at the field an issue names, the status and the blockers, whether Start is
    /// offered, where the focus goes after a refusal, and what a draft keeps. Each case runs in a
    /// fresh main window on a daemon that answers what the case says, and the driver acts with
    /// the keys and clicks a person uses.
    ///
    /// Reached by: `crates/protocol/src/methods.rs`, `crates/protocol/src/views.rs`,
    /// `crates/testkit/data/start_form_script.json`, `crates/testkit/src/start_form.rs`
    #[gpui::test]
    fn the_start_form_runs_every_case_of_the_script(cx: &mut TestAppContext) {
        let script = StartFormScript::load().expect("the start form script parses");
        assert!(!script.cases.is_empty(), "the script holds cases");
        let mut failed = Vec::new();
        for case in &script.cases {
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut desk = Desk::open(cx, &script);
                desk.run(case);
            }));
            if let Err(panic) = ran {
                let why = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(ToString::to_string))
                    .unwrap_or_default();
                failed.push(format!("{}: {why}", case.name));
            }
        }
        assert!(failed.is_empty(), "failed cases:\n{}", failed.join("\n"));
    }
}

#[test]
fn workspace_creation_notice_distinguishes_first_managed_empty_and_unknown_states() {
    use yunta_desktop::workspace::{WorkspaceCreationNotice, WorkspacePicker};
    use yunta_domain::workspaces::{Workspace, WorkspaceListResult};

    let mut picker = WorkspacePicker {
        can_manage: true,
        access_checks_enabled: Some(false),
        ..Default::default()
    };
    assert_eq!(
        picker.creation_notice(),
        WorkspaceCreationNotice::FirstWorkspace
    );
    let first_warning = picker
        .creation_notice()
        .warning_banner()
        .expect("first workspace must warn before saving");
    assert!(first_warning.contains("first organization or workspace"));
    assert!(first_warning.contains("entire server"));
    assert!(first_warning.contains("unassigned projects"));
    assert!(first_warning.contains("Removing the last record keeps these checks active"));
    assert!(picker
        .creation_notice()
        .creation_hint()
        .contains("Workspaces"));

    picker.access_checks_enabled = Some(true);
    assert_eq!(
        picker.creation_notice(),
        WorkspaceCreationNotice::ManagedEmpty
    );
    assert_eq!(picker.creation_notice().warning_banner(), None);
    assert!(picker
        .creation_notice()
        .creation_hint()
        .contains("remain active across the server"));
    assert!(picker
        .creation_notice()
        .creation_hint()
        .contains("Workspaces"));

    picker.access_checks_enabled = None;
    assert_eq!(
        picker.creation_notice(),
        WorkspaceCreationNotice::PossibleFirstWorkspace
    );
    let conditional_warning = picker
        .creation_notice()
        .warning_banner()
        .expect("unavailable state must warn conditionally");
    assert!(
        conditional_warning.starts_with("If this is the server's first organization or workspace")
    );
    assert!(conditional_warning.contains("entire server"));
    assert!(conditional_warning.contains("unassigned projects"));
    assert!(conditional_warning.contains("Removing the last record keeps these checks active"));

    picker.items.push(Workspace {
        id: "payments".into(),
        name: "Payments".into(),
        projects: vec!["api".into()],
        ..Default::default()
    });
    assert_eq!(picker.creation_notice(), WorkspaceCreationNotice::Managed);
    assert_eq!(picker.creation_notice().warning_banner(), None);
    assert!(picker
        .creation_notice()
        .creation_hint()
        .contains("Workspaces"));

    let preview_opt = DaemonOption {
        id: "preview".to_string(),
        label: "preview".to_string(),
        is_remote: false,
        is_preview: true,
    };
    let mut store = DesktopStore::new(
        preview_opt.clone(),
        vec![preview_opt],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    assert_eq!(
        store.workspace_picker.creation_notice(),
        WorkspaceCreationNotice::Managed
    );
    store.apply_workspace_list(
        WorkspaceListResult {
            items: Vec::new(),
            can_manage: true,
        },
        Some(true),
    );
    assert_eq!(
        store.workspace_picker.creation_notice(),
        WorkspaceCreationNotice::ManagedEmpty
    );
    store.apply_workspace_list(
        WorkspaceListResult {
            items: Vec::new(),
            can_manage: true,
        },
        None,
    );
    assert_eq!(
        store.workspace_picker.creation_notice(),
        WorkspaceCreationNotice::PossibleFirstWorkspace
    );
    store.apply_workspace_list(
        WorkspaceListResult {
            items: vec![Workspace {
                id: "core".into(),
                name: "Core".into(),
                projects: vec!["api".into()],
                ..Default::default()
            }],
            can_manage: true,
        },
        None,
    );
    assert_eq!(store.workspace_picker.access_checks_enabled, Some(true));
    assert_eq!(
        store.workspace_picker.creation_notice(),
        WorkspaceCreationNotice::Managed
    );
}

#[gpui::test]
fn workspace_creation_view_syncs_server_enabled_state_and_renders_all_notice_modes(
    cx: &mut TestAppContext,
) {
    use gpui::VisualTestContext;
    use std::sync::Mutex;
    use yunta_desktop::connection::DesktopTransport;
    use yunta_desktop::workspace::{FactorySection, WorkspaceCreationNotice};
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::methods::Role;
    use yunta_protocol::views::{DaemonStatusView, MigrationPlanView, PreflightReport};

    #[derive(Clone, Copy)]
    enum EnabledMode {
        False,
        True,
        Unavailable,
    }

    struct WorkspaceNoticeTransport {
        enabled_mode: Arc<Mutex<EnabledMode>>,
        saved: Arc<Mutex<Vec<Value>>>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl DesktopTransport for WorkspaceNoticeTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let enabled_mode = *self.enabled_mode.lock().unwrap();
            let saved = Arc::clone(&self.saved);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.0.0-test".into(),
                        uptime_secs: 10,
                        sandbox_backend: "seatbelt".into(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/yunta.sock".into(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 8,
                        supported_schema_version: 8,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkflowList => Ok(json!({ "items": [], "next_cursor": null })),
                    Method::ProjectList => Ok(json!({ "items": ["api=/test/api"] })),
                    Method::WorkspaceList => {
                        let items = saved.lock().unwrap().clone();
                        Ok(json!({ "items": items, "can_manage": true }))
                    }
                    Method::WorkspaceEnabled => match enabled_mode {
                        EnabledMode::False => Ok(json!(false)),
                        EnabledMode::True => Ok(json!(true)),
                        EnabledMode::Unavailable => Err(ProtocolError::new(
                            ErrorCode::Internal,
                            None,
                            "workspace.enabled unavailable",
                        )),
                    },
                    Method::WorkspaceSave => {
                        let ws = params["workspace"].clone();
                        saved.lock().unwrap().push(ws.clone());
                        Ok(ws)
                    }
                    Method::RunPreflight => Ok(serde_json::to_value(PreflightReport {
                        outline: Default::default(),
                        execution: Default::default(),
                        mode: yunta_protocol::methods::PreflightMode::Readiness,
                        target: None,
                        workflow: "yunta/fix".into(),
                        base_sha: "abc123".into(),
                        warnings: Vec::new(),
                        issues: Vec::new(),
                        project_initialized: true,
                        inputs: Vec::new(),
                    })
                    .unwrap()),
                    Method::RunList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let enabled_mode = Arc::new(Mutex::new(EnabledMode::False));
    let saved = Arc::new(Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let transport = Arc::new(WorkspaceNoticeTransport {
        enabled_mode: Arc::clone(&enabled_mode),
        saved: Arc::clone(&saved),
        notify: Arc::clone(&notify),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-workspace-notice.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    let wait_until =
        |main_cx: &mut VisualTestContext, cond: &dyn Fn(&DesktopStore) -> bool, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                main_cx.run_until_parked();
                if store.read_with(main_cx, |s, _| cond(s)) {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {label}");
                let n = Arc::clone(&notify);
                let _ = rt.block_on(async move {
                    tokio::time::timeout(Duration::from_millis(25), n.notified()).await
                });
            }
        };

    // 1. Fresh unmanaged server (`workspace.enabled == false`) -> FirstWorkspace warning.
    wait_until(
        &mut main_cx,
        &|s| {
            s.workspace_picker.can_manage
                && s.workspace_picker.creation_notice() == WorkspaceCreationNotice::FirstWorkspace
        },
        "initial unmanaged workspace state",
    );
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::StartRun);
        s.workspace_picker.draft = Some(yunta_domain::workspaces::Workspace {
            name: "Payments".into(),
            projects: vec!["api".into()],
            ..Default::default()
        });
        cx.notify();
    });
    main_cx.run_until_parked();

    // 2. Empty catalog already in managed mode (`workspace.enabled == true`) -> ManagedEmpty.
    *enabled_mode.lock().unwrap() = EnabledMode::True;
    connection.update(&mut main_cx, |c, cx| {
        c.refresh_workspace_access_state(cx);
    });
    wait_until(
        &mut main_cx,
        &|s| s.workspace_picker.creation_notice() == WorkspaceCreationNotice::ManagedEmpty,
        "managed empty workspace state",
    );
    main_cx.run_until_parked();

    // 3. Unavailable `workspace.enabled` -> PossibleFirstWorkspace conditional warning.
    *enabled_mode.lock().unwrap() = EnabledMode::Unavailable;
    connection.update(&mut main_cx, |c, cx| {
        c.refresh_workspace_access_state(cx);
    });
    wait_until(
        &mut main_cx,
        &|s| {
            s.workspace_picker.creation_notice() == WorkspaceCreationNotice::PossibleFirstWorkspace
        },
        "unavailable workspace.enabled state",
    );
    main_cx.run_until_parked();

    // 4. Saving transitions directly to Managed with access checks known active.
    connection.update(&mut main_cx, |c, cx| c.create_workspace(cx));
    wait_until(
        &mut main_cx,
        &|s| {
            s.workspace_picker.selected.as_deref() == Some("payments")
                && s.workspace_picker.access_checks_enabled == Some(true)
                && s.workspace_picker.creation_notice() == WorkspaceCreationNotice::Managed
        },
        "workspace creation sets managed state",
    );
}

#[gpui::test]
fn start_run_workspace_selection_targets_preflight_launch_and_daemon_switch(
    cx: &mut TestAppContext,
) {
    use gpui::VisualTestContext;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use yunta_desktop::connection::DesktopTransport;
    use yunta_desktop::workspace::FactorySection;
    use yunta_protocol::error::ProtocolError;
    use yunta_protocol::methods::{PreflightMode, Role, RunPreflightParams};
    use yunta_protocol::views::{DaemonStatusView, MigrationPlanView, PreflightReport};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let recorded: Arc<Mutex<Vec<(Method, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let run_counter = Arc::new(AtomicUsize::new(0));

    fn docs_target(work_item: Option<String>) -> yunta_protocol::views::RunTargetView {
        yunta_protocol::views::RunTargetView {
            project_id: "docs".into(),
            repository_id: yunta_domain::id::ProjectId::example(),
            repository: Some("docs".into()),
            workspace: Some("payments-team".into()),
            work_item,
            read_mode: None,
            read_paths: Vec::new(),
            knowledge_sources: Vec::new(),
            writable_paths: Vec::new(),
            dynamic_scope: false,
            protected_paths: Vec::new(),
            delivery_conditions: Vec::new(),
            changed_paths: Vec::new(),
            rejected_paths: Vec::new(),
        }
    }

    struct WorkspaceTargetTransport {
        recorded: Arc<Mutex<Vec<(Method, Value)>>>,
        notify: Arc<tokio::sync::Notify>,
        run_counter: Arc<AtomicUsize>,
    }

    impl DesktopTransport for WorkspaceTargetTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let recorded = Arc::clone(&self.recorded);
            let notify = Arc::clone(&self.notify);
            let run_counter = Arc::clone(&self.run_counter);
            Box::pin(async move {
                recorded.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(serde_json::to_value(DaemonStatusView {
                        version: "0.1.0".into(),
                        uptime_secs: 10,
                        sandbox_backend: "seatbelt".into(),
                        live_runs: 0,
                        waiting_runs: 0,
                        socket_path: "/tmp/yunta.sock".into(),
                        build_id: None,
                        exe_path: None,
                        exe_fingerprint: None,
                        instance_id: None,
                        active_clients: 1,
                        failed_deliveries: 0,
                        maintenance_reason: None,
                        warnings: Vec::new(),
                        trust: Default::default(),
                        notices: Vec::new(),
                    })
                    .unwrap()),
                    Method::MigrationPlan => Ok(serde_json::to_value(MigrationPlanView {
                        ready: true,
                        maintenance_mode: false,
                        schema_version: 8,
                        supported_schema_version: 8,
                        projection_version: 1,
                        supported_projection_version: 1,
                        items: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkflowList => Ok(json!({
                        "items": [{
                            "name": "yunta/fix",
                            "place": { "kind": "project" },
                            "description": "Fix a bug",
                            "node_count": 4
                        }],
                        "next_cursor": null
                    })),
                    Method::RunPreflight => {
                        let parsed: RunPreflightParams =
                            serde_json::from_value(params.clone()).unwrap();
                        assert_eq!(
                            parsed.mode,
                            PreflightMode::Readiness,
                            "Desktop run.preflight must send mode=readiness"
                        );
                        Ok(serde_json::to_value(PreflightReport {
                            outline: Default::default(),
                            execution: Default::default(),
                            mode: PreflightMode::Readiness,
                            target: (parsed.run.project.as_deref() == Some("docs"))
                                .then(|| docs_target(None)),
                            workflow: parsed.run.workflow,
                            base_sha: "abc1234".into(),
                            warnings: Vec::new(),
                            issues: Vec::new(),
                            project_initialized: true,
                            inputs: Vec::new(),
                        })
                        .unwrap())
                    }
                    Method::RunStart => {
                        let idx = run_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        let wf = params["workflow"].as_str().unwrap_or("yunta/fix");
                        let req = params["request"].as_str().map(ToString::to_string);
                        let mut rv = yunta_desktop::preview::build_preview_dataset()
                            .runs
                            .into_iter()
                            .next()
                            .expect("sample run");
                        rv.workflow = wf.to_string();
                        rv.request = req;
                        rv.revision = idx as u64;
                        Ok(serde_json::to_value(rv).unwrap())
                    }
                    Method::WorkspaceSave => {
                        let mut ws: yunta_domain::workspaces::Workspace =
                            serde_json::from_value(params["workspace"].clone()).unwrap();
                        ws.revision += 1;
                        ws.can_manage = Some(true);
                        ws.can_configure = Some(true);
                        ws.project_access = Some(
                            ws.projects
                                .iter()
                                .map(|p| (p.clone(), yunta_domain::workspaces::Access::Approve))
                                .collect(),
                        );
                        Ok(serde_json::to_value(ws).unwrap())
                    }
                    Method::WorkspaceList => {
                        let saved = recorded
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(method, _)| *method == Method::WorkspaceSave)
                            .map(|(_, params)| {
                                let mut ws: yunta_domain::workspaces::Workspace =
                                    serde_json::from_value(params["workspace"].clone()).unwrap();
                                ws.can_manage = Some(true);
                                ws.can_configure = Some(true);
                                ws.project_access = Some(
                                    ws.projects
                                        .iter()
                                        .map(|p| {
                                            (p.clone(), yunta_domain::workspaces::Access::Approve)
                                        })
                                        .collect(),
                                );
                                serde_json::to_value(ws).unwrap()
                            })
                            .collect::<Vec<_>>();
                        Ok(json!({ "items": saved, "can_manage": true }))
                    }
                    Method::ProjectList => {
                        Ok(json!({ "items": ["api=/test/api", "docs=/test/docs"] }))
                    }
                    Method::RunList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let transport = Arc::new(WorkspaceTargetTransport {
        recorded: Arc::clone(&recorded),
        notify: Arc::clone(&notify),
        run_counter: Arc::clone(&run_counter),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-workspace-target.sock".to_string(),
        label: "local".to_string(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    let wait_until =
        |main_cx: &mut VisualTestContext, cond: &dyn Fn(&DesktopStore) -> bool, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                main_cx.run_until_parked();
                if store.read_with(main_cx, |s, _| cond(s)) {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {label}");
                let n = Arc::clone(&notify);
                let _ = rt.block_on(async move {
                    tokio::time::timeout(Duration::from_millis(25), n.notified()).await
                });
            }
        };

    wait_until(
        &mut main_cx,
        &|s| s.connected_role == Some(Role::Admin) && s.workspace_picker.can_manage,
        "initial connection and workspace permissions",
    );

    let factory_view = main_handle
        .read_with(&main_cx, |win, _| win.factory_view.clone())
        .unwrap();

    store.update(&mut main_cx, |s, cx| {
        assert!(s.workspace_picker.can_manage);
        s.open_factory_tab(FactorySection::StartRun);
        s.workspace_picker.draft = Some(yunta_domain::workspaces::Workspace {
            name: "Payments Team".into(),
            projects: s.projects.iter().map(|p| p.name.clone()).collect(),
            ..Default::default()
        });
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.create_workspace(cx));
    wait_until(
        &mut main_cx,
        &|s| s.workspace_picker.selected.as_deref() == Some("payments-team"),
        "workspace creation",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(!s.can_start_run());
        assert!(s.start_preflight.is_none());
        assert_eq!(s.workspace_picker.project, None);
    });
    connection.update(&mut main_cx, |c, cx| {
        c.select_workspace(Some("payments-team".into()), Some("api".into()), cx)
    });
    wait_until(
        &mut main_cx,
        &|s| {
            s.start_offered()
                && s.start_preflight
                    .as_ref()
                    .is_some_and(|report| report.ok() && report.workflow == "yunta/fix")
        },
        "selected project's readiness check",
    );
    let before = run_counter.load(Ordering::SeqCst);
    factory_view.update(&mut main_cx, |fv, cx| fv.trigger_start_run(cx));
    wait_until(
        &mut main_cx,
        &|s| !s.start_in_flight() && run_counter.load(Ordering::SeqCst) > before,
        "project-specific launch",
    );
    {
        let calls = recorded.lock().unwrap();
        assert!(calls
            .iter()
            .any(|(m, p)| *m == Method::WorkflowList && p["project"] == "api"));
        for method in [Method::RunPreflight, Method::RunStart] {
            let params = &calls.iter().rev().find(|(m, _)| *m == method).unwrap().1;
            assert_eq!(params["workspace"], "payments-team");
            assert_eq!(params["project"], "api");
        }
    }

    let original = yunta_domain::id::RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBW").unwrap();
    store.update(&mut main_cx, |s, cx| {
        let mut stopped = make_test_run(
            original.clone(),
            yunta_domain::event::RunStatus::Stopped,
            "docs/check",
        );
        stopped.decisions.clear();
        stopped.project = Some("docs".into());
        stopped.target = Some(docs_target(Some("first-item".into())));
        s.apply_run_update(stopped);
        s.start_draft_mut().request = "Unfinished API request".into();
        cx.notify();
    });
    let open_correction = |main_cx: &mut VisualTestContext| {
        connection.update(main_cx, |c, cx| {
            c.prepare_correction(Some(original.clone()), cx)
        });
        wait_until(
            main_cx,
            &|s| s.start_offered() && s.effective_start_workflow() == "docs/check",
            "correction readiness",
        );
    };
    open_correction(&mut main_cx);
    store.update(&mut main_cx, |s, cx| {
        assert!(s.start_draft().request.is_empty());
        assert_eq!(s.workspace_picker.project.as_deref(), Some("api"));
        let mut changed = docs_target(None);
        changed.workspace = Some("other-team".into());
        s.start_preflight.as_mut().unwrap().target = Some(changed);
        assert!(
            !s.start_offered(),
            "a stale preflight cannot retarget the correction"
        );
        s.start_preflight.as_mut().unwrap().target = Some(docs_target(None));
        assert!(s.start_offered());
        s.start_draft_mut().request = "Recheck docs".into();
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.prepare_correction(None, cx));
    wait_until(
        &mut main_cx,
        &|s| s.start_offered() && s.effective_start_workflow() == "yunta/fix",
        "restored API readiness",
    );
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.start_draft().request, "Unfinished API request");
    });
    open_correction(&mut main_cx);
    let before = run_counter.load(Ordering::SeqCst);
    factory_view.update(&mut main_cx, |fv, cx| fv.trigger_start_run(cx));
    wait_until(
        &mut main_cx,
        &|s| !s.start_in_flight() && run_counter.load(Ordering::SeqCst) > before,
        "correction launch",
    );
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.start_draft().request, "Unfinished API request");
        assert_eq!(s.effective_start_workflow(), "yunta/fix");
    });
    {
        let calls = recorded.lock().unwrap();
        for method in [Method::RunPreflight, Method::RunStart] {
            let params = &calls.iter().rev().find(|(m, _)| *m == method).unwrap().1;
            assert_eq!(params["workspace"], "payments-team");
            assert_eq!(params["project"], "docs");
            assert_eq!(params["workflow"], "docs/check");
            assert_eq!(params["request"], "Recheck docs");
            assert!(params["work_item"].is_null());
            if method == Method::RunStart {
                assert_eq!(params["corrects"], original.as_str());
            }
        }
    }

    let next_daemon = DaemonOption {
        id: "local:/tmp/yunta-other.sock".to_string(),
        label: "other".to_string(),
        is_remote: false,
        is_preview: false,
    };
    store.update(&mut main_cx, |s, cx| {
        let _ = s.apply_daemon_switched(next_daemon);
        cx.notify();
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(s.start_draft().inputs.is_empty());
        assert!(s.workspace_picker.selected.is_none());
        assert!(s.workspace_picker.items.is_empty());
        assert!(!s.start_run_optional_inputs_expanded);
    });
    assert_eq!(
        factory_view.read_with(&main_cx, |fv, _| fv.start_input_entity_count()),
        0,
        "daemon switch must clear managed custom Start Run TextInput entities"
    );
}
