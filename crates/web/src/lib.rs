//! WebAssembly browser host mounting [`yunta_ui::app::YuntaApp`] over `surco-web`.
//!
//! Forbids `unsafe_code` and holds zero direct `wasm-bindgen`, `web-sys`, or
//! `wasm-bindgen-futures` dependencies; `surco-web` owns the browser mount,
//! VDOM patching, CSP HTML wrapper, and `wasm-bindgen` entrypoint.

use surco_core::diagram::Diagram;
use surco_core::{App, Boxes, Doc, Glyphs, Motion, Posture, View};
use surco_web::{render_element, render_screen, Page};
use yunta_ui::app::YuntaApp;
use yunta_ui::editor::WorkflowEditorState;

#[cfg(target_arch = "wasm32")]
use surco_core::NoopPerformer;

surco_web::export_web_app!(YuntaApp::new_web(), NoopPerformer);

/// Renders the active screen of `app` as a standalone CSP-protected HTML5 page
/// via [`surco_web::Page`].
#[must_use]
pub fn render_app_page(app: &YuntaApp, title: &str, wide: bool) -> String {
    let view = View {
        glyphs: Glyphs::Unicode,
        motion: Motion::Still,
        posture: Posture::Web,
        beside: wide,
    };
    let screen = app.view(&view);
    let _rendered = render_screen(&screen.boxes(&Boxes::default()));
    Page::new(title).draw(&screen.main.doc)
}

/// Renders the `fragua` workflow editor flowchart into HTML/SVG via `surco-web`
/// for deterministic native-vs-WASM drawing parity verification.
#[must_use]
pub fn render_fragua_drawing_html() -> String {
    let fragua = include_str!("../../../packs/fragua/workflows/fragua.yaml");
    let editor = WorkflowEditorState::from_source("fragua", fragua);
    let doc = Doc::new().with(Diagram::from(editor.build_flowchart()));
    let el = doc.boxes(&Boxes::default());
    render_element(&el).html
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_ui::stories::{all_screen_stories, seeded_app};

    #[test]
    fn static_pages_render_for_every_web_story_with_strict_csp() {
        for story in all_screen_stories() {
            let html = render_app_page(&story.app, story.name, true);
            assert!(
                html.contains("script-src 'sha256-"),
                "missing hashed CSP on {}",
                story.name
            );
            assert!(
                !html.contains("script-src 'unsafe-inline'"),
                "script-src unsafe-inline forbidden on {}",
                story.name
            );
            assert!(
                html.contains(":focus-visible"),
                "missing focus ring on {}",
                story.name
            );
        }
    }

    #[test]
    fn fragua_drawing_renders_deterministic_svg_with_all_nodes() {
        let html_a = render_fragua_drawing_html();
        let html_b = render_fragua_drawing_html();
        assert_eq!(html_a, html_b, "fragua SVG drawing must be deterministic");
        assert!(
            html_a.contains("<svg"),
            "expected SVG diagram in fragua web output"
        );
        assert!(html_a.contains("approve-plan"));
        assert!(html_a.contains("implement"));
        let _ = render_app_page(&seeded_app(), "Yunta", false);
    }
}
