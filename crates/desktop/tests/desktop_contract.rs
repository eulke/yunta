//! Desktop host contract suite:
//! - Verifies every `YuntaApp` screen renders cleanly under `Posture::Desktop`
//! - Verifies `Window`, `Menu`, non-destructive `Tray` (routes to Layer 2, never 1-click approve)
//! - Verifies `WindowGeometry` persistence round-trip
//! - Verifies `DesktopContinuityState` session continuity (`Payments -> API -> Payments`)
//! - Verifies `DesktopPerformer` effect execution over `DesktopTransport`.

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
use surco_core::{App, Glyphs, Motion, PartId, Posture, View};
use surco_desktop::{TrayAction, WindowGeometry};
use surco_test::check_screen_boxes;
use tempfile::TempDir;
use yunta_desktop::{
    build_desktop_window, execute_desktop_effect, load_window_geometry, save_window_geometry,
    DaemonTarget, DesktopTransport, TargetDesktopTransport,
};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::Method;
use yunta_ui::desktop_state::{build_desktop_file_handoff, DesktopContinuityState, FileHandoff};
use yunta_ui::intent::{Effect, News};
use yunta_ui::stories::{all_screen_stories, render_story_screen, seeded_app};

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
fn desktop_posture_renders_every_screen_and_checks_boxes() {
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
        let screen = render_story_screen(&story, true, Glyphs::Unicode);
        assert!(
            check_screen_boxes(&screen, Posture::Desktop).is_ok(),
            "desktop posture screen `{}` failed box guards",
            story.name
        );
    }
}

#[test]
fn window_tray_menus_and_geometry_persistence_roundtrip() {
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

    let mut continuity = DesktopContinuityState::new("team.internal:8443", "Payments");
    continuity.record_live_news(3);
    let win = build_desktop_window(&continuity, loaded, Some(geom_path));
    assert!(win.title.contains("(3 pending)"));
    assert_eq!(win.menus.len(), 2);
    let tray = win.tray.expect("system tray must be configured");
    assert!(tray.tooltip.contains("3 pending"));
    // Every tray action navigates to a view/Layer 2 confirmation (never blind 1-click approve).
    for item in &tray.items {
        assert!(matches!(item.action, TrayAction::Navigate(_)));
    }
}

#[test]
fn session_continuity_drawer_focus_and_file_handoff_hold_under_desktop_posture() {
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

    let origin = PartId::new("part:plan:task-1");
    continuity.open_drawer("Diff Evidence", origin.clone());
    assert_eq!(continuity.close_drawer(), Some(origin));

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
async fn desktop_performer_executes_effects_over_transport() {
    let mock = MockDesktopTransport;
    let news = execute_desktop_effect(&mock, Effect::ListRuns { all: true }).await;
    assert!(matches!(news, News::RunsLoaded(v) if v.is_empty()));

    let preview = Arc::new(TargetDesktopTransport::new(DaemonTarget::OfflinePreview));
    let wf_news = execute_desktop_effect(preview.as_ref(), Effect::ListWorkflows).await;
    assert!(matches!(wf_news, News::WorkflowsLoaded(v) if v.is_empty()));
}
