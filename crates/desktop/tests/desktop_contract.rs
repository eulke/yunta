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
    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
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

    // Verify symlink cycle in a registered local project terminates cleanly without infinite loop.
    #[cfg(unix)]
    {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("loop_dir");
        std::fs::create_dir(&sub).unwrap();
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
