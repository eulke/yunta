//! Desktop host contract suite:
//! - Verifies every `YuntaApp` screen story renders cleanly under real `Posture::Desktop`
//! - Verifies `Window`, command-chord `Menu`, non-destructive `Tray` (routes to evidence
//!   review, never 1-click approve), and `WindowGeometry` persistence + bounds validation
//! - Verifies `DesktopContinuityState` session continuity (`Payments -> API -> Payments`)
//! - Verifies cross-platform `DesktopPerformer` (`SyncTray`, `OpenLocalFile`, RPC dispatch)
//! - Verifies `DesktopPerformer` + `TargetDesktopTransport` end-to-end over real Unix
//!   domain sockets: multiplexed RPC, live server push notifications (`decisions`),
//!   live `LiveTrayState` badge synchronization, concurrent RPC safety during runtime
//!   `SwitchDaemon` (zero stale-connection hijack or cross-daemon `News` leak).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};
use surco_core::{App, Glyphs, Key, Mark, Motion, Posture, Stroke, View};
use surco_desktop::{TrayAction, WindowGeometry};
use surco_test::check_screen_boxes;
use tempfile::TempDir;
use yunta_desktop::{
    build_desktop_window, execute_desktop_effect, load_window_geometry, save_window_geometry,
    DaemonTarget, DesktopPerformer, DesktopTransport, TargetDesktopTransport, PRIMARY_MENU_MOD,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_ui::desktop_state::{build_desktop_file_handoff, DesktopContinuityState, FileHandoff};
use yunta_ui::intent::{Effect, News};
use yunta_ui::stories::{all_screen_stories, seeded_app};

struct MockDesktopTransport;

impl DesktopTransport for MockDesktopTransport {
    fn invoke<'a>(
        &'a self,
        method: Method,
        _params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, ProtocolError>> + Send + 'a>> {
        Box::pin(async move {
            match method {
                Method::RunList => Ok(json!({ "items": [], "next_cursor": null })),
                Method::WorkflowList => Ok(json!({ "items": [], "next_cursor": null })),
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

#[test]
fn desktop_posture_renders_every_screen_story_under_real_desktop_posture() {
    let view = View {
        posture: Posture::Desktop,
        glyphs: Glyphs::Unicode,
        motion: Motion::Still,
        beside: true,
    };

    let app = seeded_app();
    let root_screen = app.view(&view);
    assert!(check_screen_boxes(&root_screen, Posture::Desktop).is_ok());

    for story in all_screen_stories() {
        let screen = story.app.view(&view);
        assert!(
            screen.chrome.is_some(),
            "desktop posture screen `{}` must render desktop title-bar chrome",
            story.name
        );
        assert!(
            check_screen_boxes(&screen, Posture::Desktop).is_ok(),
            "desktop posture screen `{}` failed box guards",
            story.name
        );
    }
}

#[test]
fn window_tray_command_chord_menus_and_geometry_persistence_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let geom_path = tmp.path().join("window-geometry.json");
    let custom = WindowGeometry {
        x: Some(120.0),
        y: Some(80.0),
        width: 1440.0,
        height: 900.0,
    };
    save_window_geometry(&geom_path, custom).unwrap();
    let loaded = load_window_geometry(&geom_path);
    assert_eq!(loaded, custom);

    // Invalid (zero/negative) persisted geometry must fall back to default bounds.
    let bad_path = tmp.path().join("bad-geometry.json");
    std::fs::write(&bad_path, r#"{"width": 0.0, "height": -100.0}"#).unwrap();
    assert_eq!(load_window_geometry(&bad_path), WindowGeometry::default());

    let mut continuity = DesktopContinuityState::new("team.internal:8443", "Payments");
    continuity.record_live_news(3);
    let win = build_desktop_window(&continuity, loaded, Some(geom_path));
    assert!(win.title.contains("(3 pending)"));
    assert_eq!(win.menus.len(), 2);
    // Every menu item MUST use a command chord (`PRIMARY_MENU_MOD`) rather than bare digits/letters
    // so native shortcuts never collide with `PlanReview` option digits or draft editing.
    for menu in &win.menus {
        for item in &menu.items {
            assert!(
                matches!(item.stroke, Stroke::Chord(m, _) if m == PRIMARY_MENU_MOD),
                "menu item `{}` must bind a command chord, got {:?}",
                item.label,
                item.stroke
            );
        }
    }
    assert!(win.menus[0]
        .items
        .iter()
        .any(|i| i.stroke == Stroke::Chord(PRIMARY_MENU_MOD, Key::Char('k'))));
    let tray = win.tray.expect("system tray must be configured");
    assert!(tray.tooltip.contains("3 pending"));
    // Every tray action navigates to a view/evidence review (never blind 1-click approve).
    for item in &tray.items {
        assert!(matches!(item.action, TrayAction::Navigate(_)));
    }
}

#[test]
fn session_continuity_and_file_handoff_hold_under_desktop_posture() {
    let mut continuity = DesktopContinuityState::new("local-daemon", "Payments");
    {
        let cur = continuity.current_mut();
        cur.open_file = Some("crates/engine/src/engine.rs".into());
        cur.scroll_offset = 240;
        cur.focused_part_id = Some("part:plan:task-1".into());
        cur.unsent_draft = "Verify replay invariants".into();
    }
    continuity.switch_session("API");
    continuity.record_live_news(1);
    let restored = continuity.switch_session("Payments").clone();
    assert_eq!(restored.scroll_offset, 240);
    assert_eq!(restored.unsent_draft, "Verify replay invariants");

    let act = continuity.activate_notification("DEC-42");
    assert!(act.requires_layer2_confirmation);
    assert_eq!(act.route.path, "/decisions/DEC-42");

    assert_eq!(
        build_desktop_file_handoff("src/main.rs", Some(10), false),
        FileHandoff::LocalEditor {
            path: "src/main.rs".into(),
            line: Some(10),
        }
    );
    assert_eq!(
        build_desktop_file_handoff("src/main.rs", Some(10), true),
        FileHandoff::RemoteReadOnlyDrawer {
            path: "src/main.rs".into(),
            line: Some(10),
        }
    );
}

#[tokio::test]
async fn desktop_performer_executes_effects_and_syncs_tray_cross_platform() {
    let mock = MockDesktopTransport;
    let news = execute_desktop_effect(&mock, Effect::ListRuns { all: true }).await;
    assert!(matches!(news, News::RunsLoaded(v) if v.is_empty()));

    let preview = Arc::new(TargetDesktopTransport::new(DaemonTarget::OfflinePreview));
    let wf_news = execute_desktop_effect(preview.as_ref(), Effect::ListWorkflows).await;
    assert!(matches!(wf_news, News::WorkflowsLoaded(v) if v.is_empty()));

    // Verify SyncTray works cross-platform (macOS, Linux, Windows).
    let performer = DesktopPerformer::new(preview, tokio::runtime::Handle::current());
    let mailbox = surco_core::Mailbox::new(None);
    performer.dispatch_effect(
        Effect::SyncTray {
            pending_decisions: 2,
            title: "Yunta - Today (2 pending) [preview]".into(),
        },
        mailbox,
    );
    let snap = performer.tray_snapshot();
    assert_eq!(snap.pending_decisions, 2);
    assert_eq!(snap.mark, Mark::NeedsYou);
    assert!(snap.tooltip.contains("2 pending"));
}

#[cfg(unix)]
#[tokio::test]
async fn desktop_performer_streams_live_unix_push_updates_tray_and_fences_daemon_switches() {
    use surco_core::Input;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::Notify;
    use yunta_domain::id::{DecisionId, RunId};
    use yunta_protocol::rpc::{parse_frame, RpcFrame, RpcNotification, RpcResponse};

    async fn spawn_mock_daemon(
        socket_path: std::path::PathBuf,
        workflow_name: String,
        push_decision: Option<(RunId, DecisionId)>,
        workflow_list_gate: Option<Arc<Notify>>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&socket_path).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let wf = workflow_name.clone();
                let push = push_decision.clone();
                let gate = workflow_list_gate.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut lines = BufReader::new(read_half).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(RpcFrame::Request(req)) = parse_frame(line.as_bytes()) else {
                            continue;
                        };
                        if req.method == "workflow.list" {
                            if let Some(ref g) = gate {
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
                            "subscribe" => {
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
                            "unsubscribe" => {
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
                                "items": [yunta_protocol::views::WorkflowSummaryView {
                                    name: wf.clone(),
                                    place: yunta_protocol::views::WorkflowPlace::Project,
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
                                let notif = RpcNotification::new(
                                    "subscription.event",
                                    json!({
                                        "topic": "decisions",
                                        "run_id": run_id,
                                        "decisions": [yunta_protocol::views::DecisionSummaryView {
                                            id: dec_id.clone(),
                                            node: yunta_domain::id::NodePath::parse("approve-plan").unwrap(),
                                            kind: yunta_domain::event::DecisionKind::Gate,
                                            open: true,
                                            resolved_option: None,
                                            note_count: 0,
                                            expires_at: None,
                                        }]
                                    }),
                                );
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
        vec![target_a.clone(), target_b.clone()],
        None,
    ));
    let performer =
        DesktopPerformer::new(Arc::clone(&transport), tokio::runtime::Handle::current());

    let wake = Arc::new(Notify::new());
    let wake_cb = Arc::clone(&wake);
    let mailbox = surco_core::Mailbox::new(Some(Arc::new(move || wake_cb.notify_one())));

    let mut app = yunta_ui::app::YuntaApp::new_desktop(
        target_a.label(),
        false,
        vec![target_a.to_option(), target_b.to_option()],
    );

    // 1. Trigger workflow list on daemon A (release gate so initial fetch + pushed decision arrive).
    performer.dispatch_effect(Effect::ListWorkflows, mailbox.clone());
    gate_a.notify_one();

    let mut saw_alpha = false;
    let mut saw_decision_push = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !(saw_alpha && saw_decision_push) && tokio::time::Instant::now() < deadline {
        let drained = mailbox.drain();
        if drained.is_empty() {
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(100), wake.notified()).await;
            continue;
        }
        for news in drained {
            match &news {
                News::WorkflowsLoaded(wfs) if wfs.iter().any(|w| w.name == "wf-alpha") => {
                    saw_alpha = true;
                }
                News::DecisionRequested {
                    run_id: rid,
                    decision_id: did,
                } if rid == &run_id && did == &dec_id => {
                    saw_decision_push = true;
                }
                _ => {}
            }
            let step = app.update(Input::News(news));
            for eff in step.effects {
                if matches!(eff, Effect::SyncTray { .. }) {
                    performer.dispatch_effect(eff, mailbox.clone());
                }
            }
        }
    }
    assert!(
        saw_alpha,
        "desktop performer must fetch workflows from daemon A"
    );
    assert!(
        saw_decision_push,
        "desktop performer must stream live `decisions` push notifications over Unix socket"
    );
    assert_eq!(performer.tray_snapshot().pending_decisions, 1);
    assert_eq!(performer.tray_snapshot().mark, Mark::NeedsYou);

    // 2. Concurrent RPC race test: fire a slow `ListWorkflows` against daemon A, immediately
    //    switch to daemon B BEFORE releasing daemon A's gate, then release daemon A's gate.
    //    Daemon A's stale response MUST be fenced/discarded AND must NEVER hijack daemon B!
    performer.dispatch_effect(Effect::ListWorkflows, mailbox.clone());
    performer.dispatch_effect(
        Effect::SwitchDaemon {
            target_id: target_b_id.clone(),
        },
        mailbox.clone(),
    );
    gate_a.notify_waiters();

    let mut switched_msg = None;
    let switch_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while switched_msg.is_none() && tokio::time::Instant::now() < switch_deadline {
        for news in mailbox.drain() {
            assert!(
                !matches!(&news, News::WorkflowsLoaded(wfs) if wfs.iter().any(|w| w.name == "wf-alpha")),
                "stale in-flight workflow.list from daemon A must never leak after SwitchDaemon"
            );
            if matches!(news, News::DaemonSwitched { .. }) {
                switched_msg = Some(news);
                break;
            }
        }
        if switched_msg.is_none() {
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(50), wake.notified()).await;
        }
    }
    let switched = switched_msg.expect("switch must deliver DaemonSwitched");
    assert!(matches!(
        switched,
        News::DaemonSwitched { ref target_id, ref label, is_remote: false }
        if target_id == &target_b_id && label == "daemon-b"
    ));
    let switch_step = app.update(Input::News(switched));
    for eff in switch_step.effects {
        if matches!(eff, Effect::SyncTray { .. } | Effect::ListWorkflows) {
            performer.dispatch_effect(eff, mailbox.clone());
        }
    }
    let mut saw_beta = false;
    let beta_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !saw_beta && tokio::time::Instant::now() < beta_deadline {
        for news in mailbox.drain() {
            assert!(
                !matches!(&news, News::WorkflowsLoaded(wfs) if wfs.iter().any(|w| w.name == "wf-alpha")),
                "daemon B must never be hijacked by daemon A's stale Unix connection"
            );
            if matches!(news, News::WorkflowsLoaded(ref wfs) if wfs.iter().any(|w| w.name == "wf-beta"))
            {
                saw_beta = true;
                break;
            }
        }
        if !saw_beta {
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(50), wake.notified()).await;
        }
    }
    assert!(
        saw_beta,
        "after switching to daemon B, RPCs must hit daemon B"
    );
    assert_eq!(performer.tray_snapshot().pending_decisions, 0);
    assert_eq!(performer.tray_snapshot().mark, Mark::Done);

    // 3. `Effect::OpenLocalFile` for a missing path dispatches off the async thread cleanly and returns NotFound.
    performer.dispatch_effect(
        Effect::OpenLocalFile {
            path: "/nonexistent/yunta-desktop-contract/file.rs".into(),
            line: Some(1),
        },
        mailbox.clone(),
    );
    let mut saw_not_found = false;
    let nf_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !saw_not_found && tokio::time::Instant::now() < nf_deadline {
        for news in mailbox.drain() {
            if matches!(
                news,
                News::Error(ref e) if e.code == yunta_protocol::error::ErrorCode::NotFound
            ) {
                saw_not_found = true;
                break;
            }
        }
        if !saw_not_found {
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(50), wake.notified()).await;
        }
    }
    assert!(
        saw_not_found,
        "OpenLocalFile on missing path must deliver NotFound error"
    );

    server_a.abort();
    server_b.abort();
}
