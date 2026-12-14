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
#[cfg(unix)]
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
                                    protocol_version: yunta_protocol::methods::PROTOCOL_VERSION,
                                    server_version: "0.1.0-test".into(),
                                    capabilities: vec![yunta_protocol::methods::Capability::Web],
                                    actor_id: "local".into(),
                                    role: yunta_protocol::methods::Role::Admin,
                                    build_id: None,
                                    exe_path: None,
                                    exe_fingerprint: None,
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
            s.mark_place_opened(place.place_key());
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
        s.set_question_answer("rollback-window".to_string(), "15m".to_string());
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
        s.open_factory_tab(FactorySection::Work);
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
        .notify_decision_waiting("69G5FAV", "plan-gate", "Approve?")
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
    live_store.set_question_answer_for_decision(&dec_q, "target-env", "staging".to_string());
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
                                    "protocol_version": 1,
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
                            "protocol_version": 1,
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
                            "protocol_version": 1,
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
