//! WebAssembly browser host mounting [`yunta_ui::app::YuntaApp`] over `surco-web`.
//!
//! Forbids `unsafe_code` and holds zero direct `wasm-bindgen`, `web-sys`, or
//! `wasm-bindgen-futures` dependencies; `surco-web` owns the browser mount,
//! VDOM patching, CSP HTML wrapper, and `wasm-bindgen` entrypoint, while
//! `yunta-client` (`browser` feature) executes same-origin `POST /rpc` calls and
//! live `/ws` push subscriptions for [`WebPerformer`].

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
#[cfg(target_arch = "wasm32")]
use std::rc::{Rc, Weak};

use surco_core::diagram::Diagram;
use surco_core::{App, Boxes, Doc, Glyphs, Mailbox, Motion, Performs, Posture, View};
use surco_web::{render_element, render_screen, Page};
use yunta_client::browser::BrowserClient;
#[cfg(target_arch = "wasm32")]
use yunta_client::core::ClientCore;
#[cfg(target_arch = "wasm32")]
use yunta_protocol::views::{RunView, RunViewSurface};
use yunta_ui::app::YuntaApp;
use yunta_ui::editor::WorkflowEditorState;
#[cfg(target_arch = "wasm32")]
use yunta_ui::intent::{decode_push_notification, PushOutcome};
use yunta_ui::intent::{Effect, News};

/// Browser [`Performs`] implementation wiring every [`Effect`] from [`YuntaApp`]
/// to same-origin `POST /rpc` and live `/ws` push notifications (`runs`, `decisions`,
/// `run:<id>`, `run:<id>/voice`) with revision-gap and reconnect catch-up.
pub struct WebPerformer {
    #[cfg(target_arch = "wasm32")]
    client: Rc<RefCell<BrowserClient>>,
    #[cfg(target_arch = "wasm32")]
    core: Rc<RefCell<ClientCore>>,
    #[cfg(target_arch = "wasm32")]
    ws: Rc<RefCell<Option<yunta_client::browser::BrowserWsHandle>>>,
}

impl Default for WebPerformer {
    fn default() -> Self {
        Self::new()
    }
}

impl WebPerformer {
    /// Creates a new same-origin cookie-authenticated browser performer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_arch = "wasm32")]
            client: Rc::new(RefCell::new(BrowserClient::new("", ""))),
            #[cfg(target_arch = "wasm32")]
            core: Rc::new(RefCell::new(ClientCore::new(
                "yunta-web",
                env!("CARGO_PKG_VERSION"),
                RunViewSurface::Web,
            ))),
            #[cfg(target_arch = "wasm32")]
            ws: Rc::new(RefCell::new(None)),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn fetch_run_catchup(
        client: &Rc<RefCell<BrowserClient>>,
        core: &Rc<RefCell<ClientCore>>,
        ws_slot: &Weak<RefCell<Option<yunta_client::browser::BrowserWsHandle>>>,
        mail: &Mailbox<News>,
        run_id: &str,
        fallback: Option<RunView>,
    ) {
        let params = serde_json::json!({ "run_id": run_id });
        let prepared = client
            .borrow_mut()
            .prepare_call(yunta_protocol::methods::Method::RunGet.name(), &params);
        match prepared {
            Ok(req) => {
                let core_c = Rc::clone(core);
                let ws_c = Weak::clone(ws_slot);
                let mail_c = mail.clone();
                yunta_client::browser::fetch_rpc_async(req, move |res| {
                    let fresh = res
                        .ok()
                        .and_then(|v| serde_json::from_value::<RunView>(v).ok());
                    if let Some(run) = fresh {
                        // best-effort: refresh revision baseline after gap/reconnect catch-up.
                        let _ = core_c
                            .borrow_mut()
                            .record_revision(run.id.as_str(), run.revision);
                        if let Some(slot) = ws_c.upgrade() {
                            if let Some(ws) = slot.borrow().as_ref() {
                                ws.record_run_revision(run.id.as_str(), run.revision);
                            }
                        }
                        // best-effort: deliver catch-up run snapshot into UI mailbox.
                        let _ = mail_c.send(News::RunUpdated(run));
                    } else if let Some(fb) = fallback {
                        // best-effort: deliver fallback run snapshot if catch-up fetch failed.
                        let _ = mail_c.send(News::RunUpdated(fb));
                    }
                });
            }
            Err(_) => {
                if let Some(fb) = fallback {
                    // best-effort: deliver fallback run snapshot when catch-up call cannot be framed.
                    let _ = mail.send(News::RunUpdated(fb));
                }
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn ensure_ws(&mut self, news: &Mailbox<News>) {
        if self.ws.borrow().is_some() {
            return;
        }
        let mail_notif = news.clone();
        let client_notif = Rc::clone(&self.client);
        let core_notif = Rc::clone(&self.core);
        let ws_notif = Rc::downgrade(&self.ws);

        let mail_reconn = news.clone();
        let client_reconn = Rc::clone(&self.client);
        let core_reconn = Rc::clone(&self.core);
        let ws_reconn = Rc::downgrade(&self.ws);

        let handle = yunta_client::browser::BrowserWsHandle::connect(
            vec!["runs".to_string(), "decisions".to_string()],
            move |notif| {
                let outcome = decode_push_notification(&mut core_notif.borrow_mut(), notif);
                match outcome {
                    Some(PushOutcome::Deliver(msg)) => {
                        if let News::RunUpdated(ref run) = *msg {
                            if let Some(slot) = ws_notif.upgrade() {
                                if let Some(ws) = slot.borrow().as_ref() {
                                    ws.record_run_revision(run.id.as_str(), run.revision);
                                }
                            }
                        }
                        // best-effort: deliver live WebSocket push into UI mailbox.
                        let _ = mail_notif.send(*msg);
                    }
                    Some(PushOutcome::RefreshRun { run_id, fallback }) => {
                        Self::fetch_run_catchup(
                            &client_notif,
                            &core_notif,
                            &ws_notif,
                            &mail_notif,
                            run_id.as_str(),
                            Some(*fallback),
                        );
                    }
                    None => {}
                }
            },
            move |watched_run| {
                let list_effect = Effect::ListRuns { all: true };
                let params = list_effect.to_rpc_params();
                if let Some(method) = list_effect.method() {
                    if let Ok(req) = client_reconn
                        .borrow_mut()
                        .prepare_call(method.name(), &params)
                    {
                        let mail_c = mail_reconn.clone();
                        yunta_client::browser::fetch_rpc_async(req, move |res| {
                            if let Ok(val) = res {
                                // best-effort: deliver post-reconnect run list refresh into UI mailbox.
                                let _ = mail_c.send(list_effect.decode_response(val));
                            }
                        });
                    }
                }
                if let Some(run_id) = watched_run {
                    Self::fetch_run_catchup(
                        &client_reconn,
                        &core_reconn,
                        &ws_reconn,
                        &mail_reconn,
                        &run_id,
                        None,
                    );
                }
            },
        );
        *self.ws.borrow_mut() = Some(handle);
    }

    #[cfg(target_arch = "wasm32")]
    fn watch_run_if_targeted(&self, effect: &Effect) {
        if let (Some(ws), Some(run_id)) = (self.ws.borrow().as_ref(), effect.target_run_id()) {
            ws.watch_run(run_id.as_str());
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl Drop for WebPerformer {
    fn drop(&mut self) {
        drop(self.ws.borrow_mut().take());
    }
}

impl Performs<YuntaApp> for WebPerformer {
    #[cfg(target_arch = "wasm32")]
    fn perform(&mut self, effect: Effect, news: &Mailbox<News>) {
        let Some(method) = effect.method() else {
            return;
        };
        self.ensure_ws(news);
        self.watch_run_if_targeted(&effect);

        let params = effect.to_rpc_params();
        let prepared = self
            .client
            .borrow_mut()
            .prepare_call(method.name(), &params);
        match prepared {
            Ok(req) => {
                let mail = news.clone();
                let core_c = Rc::clone(&self.core);
                let ws_c = Rc::downgrade(&self.ws);
                yunta_client::browser::fetch_rpc_async(req, move |res| {
                    let msg = match res {
                        Ok(val) => {
                            let decoded = effect.decode_response(val);
                            match &decoded {
                                News::RunStarted(run) => {
                                    // best-effort: seed revision tracker on newly started run.
                                    let _ = core_c
                                        .borrow_mut()
                                        .record_revision(run.id.as_str(), run.revision);
                                    if let Some(slot) = ws_c.upgrade() {
                                        if let Some(ws) = slot.borrow().as_ref() {
                                            ws.record_run_revision(run.id.as_str(), run.revision);
                                            ws.watch_run(run.id.as_str());
                                        }
                                    }
                                }
                                News::RunLoaded(run) | News::DecisionResolved(run) => {
                                    // best-effort: track revision of loaded run snapshot.
                                    let _ = core_c
                                        .borrow_mut()
                                        .record_revision(run.id.as_str(), run.revision);
                                    if let Some(slot) = ws_c.upgrade() {
                                        if let Some(ws) = slot.borrow().as_ref() {
                                            ws.record_run_revision(run.id.as_str(), run.revision);
                                        }
                                    }
                                }
                                _ => {}
                            }
                            decoded
                        }
                        Err(err) => News::Error(err),
                    };
                    // best-effort: deliver RPC response into UI mailbox.
                    let _ = mail.send(msg);
                });
            }
            Err(err) => {
                // best-effort: report serialization error into UI mailbox.
                let _ = news.send(News::Error(err));
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn perform(&mut self, effect: Effect, _news: &Mailbox<News>) {
        let Some(method) = effect.method() else {
            return;
        };
        let mut client = BrowserClient::new("", "");
        let params = effect.to_rpc_params();
        // best-effort: validate framing on native hosts where no browser event loop runs.
        let _ = client.prepare_call(method.name(), &params);
    }
}

surco_web::export_web_app!(YuntaApp::new_web(), WebPerformer::new());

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
    use yunta_domain::id::{DecisionId, NodePath, RunId, SessionId};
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

    #[test]
    fn decode_push_notification_maps_run_gap_decisions_and_voice_frames() {
        use yunta_client::core::ClientCore;
        use yunta_protocol::views::{
            DecisionSummaryView, RunChange, RunViewSurface, SubscriptionEvent, VoiceMessage,
        };
        use yunta_ui::intent::{decode_push_notification, PushOutcome};

        let mut core = ClientCore::new("yunta-web", "0.1.0", RunViewSurface::Web);
        let app = seeded_app();
        let run = app.runs[0].clone();
        let run_notif = SubscriptionEvent::RunChanged {
            topic: format!("run:{}", run.id),
            change: Box::new(RunChange {
                run_id: run.id.clone(),
                revision: run.revision,
                snapshot: run.clone(),
            }),
        }
        .into_notification();
        assert!(matches!(
            decode_push_notification(&mut core, run_notif),
            Some(PushOutcome::Deliver(ref m)) if matches!(**m, News::RunUpdated(_))
        ));

        // Skipping ahead by > 1 revision triggers RefreshRun gap recovery.
        let mut gapped = run.clone();
        gapped.revision = run.revision + 3;
        let gap_notif = SubscriptionEvent::RunChanged {
            topic: format!("run:{}", gapped.id),
            change: Box::new(RunChange {
                run_id: gapped.id.clone(),
                revision: gapped.revision,
                snapshot: gapped,
            }),
        }
        .into_notification();
        assert!(matches!(
            decode_push_notification(&mut core, gap_notif),
            Some(PushOutcome::RefreshRun { .. })
        ));

        let dec_id = DecisionId::example();
        let summary = DecisionSummaryView {
            id: dec_id,
            node: NodePath::parse("approve-plan").unwrap(),
            kind: yunta_domain::event::DecisionKind::Gate,
            open: true,
            resolved_option: None,
            note_count: 0,
            expires_at: None,
        };
        let dec_notif = SubscriptionEvent::DecisionsChanged {
            topic: "decisions".to_string(),
            run_id: RunId::example(),
            revision: 2,
            decisions: vec![summary],
        }
        .into_notification();
        assert!(matches!(
            decode_push_notification(&mut core, dec_notif),
            Some(PushOutcome::Deliver(ref m)) if matches!(**m, News::DecisionRequested { .. })
        ));

        let cleared_notif = SubscriptionEvent::DecisionsChanged {
            topic: "decisions".to_string(),
            run_id: RunId::example(),
            revision: 3,
            decisions: Vec::new(),
        }
        .into_notification();
        assert!(matches!(
            decode_push_notification(&mut core, cleared_notif),
            Some(PushOutcome::Deliver(ref m)) if matches!(**m, News::DecisionsCleared { .. })
        ));

        let voice_notif = SubscriptionEvent::RunVoice {
            topic: format!("run:{}/voice", RunId::example()),
            run_id: RunId::example(),
            message: VoiceMessage {
                run_id: RunId::example(),
                session_id: SessionId::example(),
                seq: 1,
                kind: "voice".to_string(),
                text: "checking tests".to_string(),
            },
        }
        .into_notification();
        assert!(matches!(
            decode_push_notification(&mut core, voice_notif),
            Some(PushOutcome::Deliver(ref m)) if matches!(**m, News::VoiceReceived(_))
        ));
    }
}
