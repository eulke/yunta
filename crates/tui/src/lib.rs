//! Native Ratatui TUI cockpit for Yunta (`ratatui` with `default-features = false`
//! over [`surco_tty::RawTerminal`], zero `crossterm` dependency).
//!
//! Modules:
//! - [`backend`]: [`backend::SurcoTtyBackend`] implementing Ratatui's `Backend` over `surco-tty`
//!   with single `BSU`/`ESU` synchronized updates.
//! - [`geometry`]: exact `unicode-width` cell measurement, terminal sanitization,
//!   unbroken-token hard wrap, and horizontal diff panning.
//! - [`theme`]: [`TuiTheme`] adapting `surco-tokens` + `surco-term` palettes, `NO_COLOR`,
//!   and ASCII/Unicode glyph fallback into Ratatui `Style` values.
//! - [`intent`]: protocol-only [`Effect`] enum, daemon [`News`], live `SubscriptionEvent`
//!   decoding via `ClientCore`, grapheme-safe text buffer, and `nucleo-matcher` fuzzy ranking.
//! - [`plan_review_state`]: pure Plan Review Desk state machine with passage-keyed unsent
//!   note drafts, per-criterion proof targets, and reflow-safe 2-step `CONFIRM` gating.
//! - [`state`]: deterministic [`TuiApp`] state machine testable headlessly against
//!   `ratatui::backend::TestBackend`.
//! - [`views`]: Ratatui screen renderers (`Today`, `Work`, `RunMap`, `LiveSession`,
//!   `PlanReview`, `StartForm`, `Settings`).
//! - [`runtime`]: live terminal host (`run_tui`, `run_tui_with_initial_view`) and
//!   [`DaemonPerformer`] subscription pump.

pub mod backend;
pub mod geometry;
pub mod intent;
pub mod plan_review_state;
pub mod runtime;
pub mod state;
pub mod theme;
pub mod views;

pub use intent::{
    decode_push_notification, Effect, News, NoteAnchorKey, PushOutcome, SettingsScope,
};
pub use plan_review_state::{ConfirmState, PlanPlace, PlanPlaceKind, PlanReviewState};
pub use runtime::{
    execute_effect, run_tui, run_tui_with_initial_view, DaemonPerformer, TransportEvent, TuiError,
    TuiTransport,
};
pub use state::{seeded_app, InitialView, RunDetailTab, ScreenId, TuiApp, TuiExit, WorkTab};
pub use theme::TuiTheme;

#[cfg(test)]
mod tests {
    use super::*;
    use surco_tty::{KeyCode, KeyEvent};
    use yunta_domain::document::{Part, Passage, QuestionItem, QuestionType, QuestionsDocument};
    use yunta_domain::id::TaskId;
    use yunta_protocol::error::{ErrorCode, ProtocolError};
    use yunta_protocol::views::NoteView;

    use crate::geometry::display_width;
    use crate::views::{buffer_to_plain_lines, render_app_to_buffer, render_app_to_text};

    fn assert_exact_grid_geometry(
        app: &mut TuiApp,
        cols: u16,
        rows: u16,
        theme: &TuiTheme,
    ) -> String {
        let buf = render_app_to_buffer(app, cols, rows, theme);
        let lines = buffer_to_plain_lines(&buf);
        assert_eq!(
            lines.len(),
            usize::from(rows),
            "row count mismatch at {cols}x{rows}"
        );
        for (y, line) in lines.iter().enumerate() {
            assert_eq!(
                display_width(line),
                usize::from(cols),
                "row {y} display width mismatch at {cols}x{rows}: {line:?}"
            );
        }
        lines.join("\n")
    }

    #[test]
    fn exact_unicode_width_geometry_holds_at_60x24_80x24_and_120x35_across_core_screens() {
        let sizes = [(60_u16, 24_u16), (80_u16, 24_u16), (120_u16, 35_u16)];
        let theme = TuiTheme::plain_unicode();

        for (cols, rows) in sizes {
            let mut app = seeded_app();
            // Inject CJK wide glyphs into the request to verify width math under wide chars.
            if let Some(first) = app.runs.first_mut() {
                first.request = Some("修復 HTTP 504 リトライ上限と確認".to_string());
            }

            // Work -> Runs
            let runs_txt = assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            assert!(runs_txt.contains("fragua"));

            // Work -> Queue
            app.handle_key(KeyEvent::plain(KeyCode::Char('2')), false);
            assert_exact_grid_geometry(&mut app, cols, rows, &theme);

            // Work -> Initiatives
            app.handle_key(KeyEvent::plain(KeyCode::Char('3')), false);
            assert_exact_grid_geometry(&mut app, cols, rows, &theme);

            // Today
            app.handle_key(KeyEvent::plain(KeyCode::Char('t')), false);
            let today_txt = assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            assert!(today_txt.contains("Needs you"));

            // Settings (Project & Organization scopes)
            app.handle_key(KeyEvent::plain(KeyCode::Char('S')), false);
            assert_eq!(app.screen, ScreenId::Settings);
            assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            app.handle_key(KeyEvent::plain(KeyCode::Esc), false);

            // Start Form
            app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
            let start_txt = assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            assert!(start_txt.contains("Start a run"));
            assert!(start_txt.contains("gate depth"));

            // Back to Runs -> RunMap
            app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
            app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
            app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert_eq!(app.screen, ScreenId::RunMap);
            assert_exact_grid_geometry(&mut app, cols, rows, &theme);

            // LiveSession
            app.handle_key(KeyEvent::plain(KeyCode::Char('v')), false);
            assert_eq!(app.screen, ScreenId::LiveSession);
            assert_exact_grid_geometry(&mut app, cols, rows, &theme);

            // PlanReview (both wide rail and narrow horizontal strip)
            app.screen = ScreenId::PlanReview;
            let pr_txt = assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            assert!(pr_txt.contains("Plan review"));
            assert!(pr_txt.contains("the change"));
        }
    }

    #[test]
    fn ascii_and_monochrome_fallback_render_cleanly_without_any_non_ascii_glyphs() {
        let mut app = seeded_app();
        let ascii_theme = TuiTheme::plain_ascii();

        for screen in [
            ScreenId::Runs,
            ScreenId::Today,
            ScreenId::StartForm,
            ScreenId::RunMap,
            ScreenId::LiveSession,
            ScreenId::PlanReview,
            ScreenId::Settings,
        ] {
            app.screen = screen;
            let txt = assert_exact_grid_geometry(&mut app, 80, 24, &ascii_theme);
            assert!(
                txt.is_ascii(),
                "ASCII fallback on {screen:?} must emit only ASCII characters; found non-ASCII in:\n{txt}"
            );
        }
    }

    #[test]
    fn unbroken_token_note_wrap_preserves_every_character_and_pan_slides_long_code() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let long_token = "https://tracker.internal.example/issues/RETRY-504-VERY-LONG-UNBROKEN-IDENTIFIER-0123456789";
        if let Some(pr) = &mut app.plan_review {
            pr.jump_to_place(PlanPlaceKind::Task(0));
            if let Some(task) = pr.decision.plan.as_ref().and_then(|p| p.tasks.first()) {
                if let Some(ch) = task.changes.first() {
                    pr.decision.notes.push(NoteView {
                        index: pr.decision.notes.len() + 1,
                        part: Part::Change {
                            task: task.id.clone(),
                            path: ch.at.clone(),
                        },
                        passage: Passage::new(1, 1).ok(),
                        quoted_lines: Vec::new(),
                        text: format!("See {long_token}"),
                        author: "person".to_string(),
                        state: yunta_protocol::views::NoteState::Pending,
                        answers: Vec::new(),
                        passage_status: None,
                    });
                }
            }
        }

        let theme = TuiTheme::plain_unicode();
        let rendered = render_app_to_text(&mut app, 60, 24, &theme);
        let compact: String = rendered
            .lines()
            .map(|l| l.trim_matches(|c: char| c == '│' || c == ' '))
            .collect();
        assert!(
            compact.contains("RETRY-504-VERY-LONG-UNBROKEN-IDENTIFIER-0123456789"),
            "long unbroken token must be wrapped across lines rather than truncated:\n{rendered}"
        );

        app.handle_key(KeyEvent::plain(KeyCode::Char('l')), false);
        let panned = render_app_to_text(&mut app, 80, 24, &theme);
        assert!(panned.contains("pan +8"));
        app.handle_key(KeyEvent::plain(KeyCode::Char('0')), false);
        let reset = render_app_to_text(&mut app, 80, 24, &theme);
        assert!(!reset.contains("pan +8"));
    }

    #[test]
    fn confirm_reflow_resets_read_all_and_enforces_viewport_focus_and_non_repeat_guards() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        app.on_resize(120, 35);
        // Arm option 1 (`approve`), adding explicit multi-line consequences so 60x24 reflow is non-vacuous.
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        assert!(app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some());
        if let Some(confirm) = app.plan_review.as_mut().and_then(|p| p.confirm.as_mut()) {
            confirm.consequences.push(
                "Consequence line 1: approves all tasks and executes every declared step across the worktree.".to_string(),
            );
            confirm.consequences.push(
                "Consequence line 2: opens a tracked pull request and records all pending review notes.".to_string(),
            );
            confirm.reflow(120, 35);
        }

        // Shrink viewport to 60x24: unconditionally overflows and resets read_all=false.
        app.on_resize(60, 24);
        let theme = TuiTheme::plain_unicode();
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            !app.plan_review
                .as_ref()
                .and_then(|p| p.confirm.as_ref())
                .unwrap()
                .read_all,
            "narrow reflow must unconditionally reset read_all to false"
        );
        assert!(text.contains("Read remaining consequences"));
        let blocked = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(
            blocked.effects.is_empty(),
            "Enter must block until read_all"
        );

        while app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some_and(|c| !c.read_all)
        {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }

        // Undersized viewport (< 60x24) blocks Enter even when read_all is true.
        app.on_resize(59, 24);
        let tiny = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(tiny.effects.is_empty(), "Enter must block when < 60x24");
        app.on_resize(60, 24);
        while app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some_and(|c| !c.read_all)
        {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }

        // Repeat Enter is blocked.
        let rep = app.handle_key(KeyEvent::plain(KeyCode::Enter), true);
        assert!(rep.effects.is_empty());

        // Unfocused terminal Enter is blocked.
        app.on_focus(false);
        let unfocus = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(unfocus.effects.is_empty());

        // Focused non-repeat Enter emits ResolveDecision once.
        app.on_focus(true);
        let ok = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(
            ok.effects
                .iter()
                .any(|e| matches!(e, Effect::ResolveDecision { .. })),
            "expected ResolveDecision effect on valid confirm"
        );
    }

    #[test]
    fn live_run_updated_disarms_armed_confirm_and_background_decision_does_not_hijack_screen() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        app.on_resize(120, 35);

        // Arm option 1.
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        assert!(app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some());

        // Live push advances the open run revision -> MUST disarm armed CONFIRM immediately!
        let mut updated = app.runs[0].clone();
        updated.revision += 1;
        let follow = app.apply_news(News::RunUpdated(updated));
        assert!(
            app.plan_review
                .as_ref()
                .and_then(|p| p.confirm.as_ref())
                .is_none(),
            "RunUpdated with higher revision must immediately disarm armed CONFIRM"
        );
        assert!(follow
            .iter()
            .any(|e| matches!(e, Effect::GetDecision { .. })));

        // Operator leaves PlanReview for Runs -> background DecisionLoaded MUST NOT yank screen back!
        app.handle_key(KeyEvent::plain(KeyCode::Char('q')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('q')), false);
        assert_eq!(app.screen, ScreenId::Runs);
        let dec = app.plan_review.as_ref().unwrap().decision.clone();
        let _ = app.apply_news(News::DecisionLoaded(dec));
        assert_eq!(
            app.screen,
            ScreenId::Runs,
            "background DecisionLoaded must never yank operator away from active screen"
        );
    }

    #[test]
    fn optional_questions_do_not_block_arming_while_required_questions_do() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        if let Some(pr) = &mut app.plan_review {
            pr.decision.questions = Some(QuestionsDocument {
                questions: vec![
                    QuestionItem {
                        id: TaskId::parse("opt-note").unwrap(),
                        text: "Any optional comment?".into(),
                        kind: QuestionType::Text,
                        values: Vec::new(),
                        assumes: None,
                        required: false,
                    },
                    QuestionItem {
                        id: TaskId::parse("req-flag").unwrap(),
                        text: "Enable strict mode?".into(),
                        kind: QuestionType::Bool,
                        values: Vec::new(),
                        assumes: None,
                        required: true,
                    },
                ],
            });
            // Missing required question blocks arm_option(1).
            assert!(!pr.arm_option(1));
            assert!(pr
                .validation_error
                .as_deref()
                .is_some_and(|e| e.contains("req-flag")));

            // Answering ONLY the required question unblocks arm_option(1) even with optional blank!
            pr.question_answers
                .insert("req-flag".to_string(), "true".to_string());
            assert!(
                pr.arm_option(1),
                "unanswered optional question must not block arm_option"
            );
        }
    }

    #[test]
    fn runs_loaded_preserves_newer_revisions_and_user_action_clears_last_error() {
        let mut app = seeded_app();
        // Seeded run[0] has revision 4.
        let mut older = app.runs[0].clone();
        older.revision = 2;
        older.workflow = "regressed".to_string();
        let _ = app.apply_news(News::RunsLoaded(vec![older]));
        assert_eq!(
            app.runs[0].revision, 4,
            "RunsLoaded must never regress a run to an older revision"
        );
        assert_eq!(app.runs[0].workflow, "fragua");

        // Setting last_error displays error; subsequent handled key clears it cleanly.
        let _ = app.apply_news(News::Error(ProtocolError::new(
            ErrorCode::Conflict,
            Some("stale"),
            "conflict",
        )));
        assert!(app.last_error.is_some());
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        assert!(
            app.last_error.is_none(),
            "handled operator action must clear stale last_error banner"
        );
    }

    #[test]
    fn undersized_viewport_and_disconnect_block_lifecycle_confirm() {
        let mut app = seeded_app();
        app.handle_key(KeyEvent::plain(KeyCode::Char('c')), false);
        assert!(app.lifecycle_confirm.is_some());

        app.on_resize(59, 24);
        let tiny = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(tiny.effects.is_empty());
        assert!(app.lifecycle_confirm.is_some());

        // Disconnect disarms lifecycle_confirm cleanly.
        let _ = app.apply_news(News::ConnectionChanged {
            connected: false,
            resyncing: false,
            detail: Some("disconnected".into()),
        });
        assert!(app.lifecycle_confirm.is_none());
    }

    #[test]
    fn initial_view_opens_run_map_or_plan_review_directly() {
        let seeded = seeded_app();
        let run = seeded.runs[0].clone();
        let mut dec = seeded
            .plan_review
            .clone()
            .expect("seeded plan review")
            .decision;
        let run_id = run.id.clone();
        dec.run = run_id.clone();

        // InitialView::Run
        let mut run_app = TuiApp::with_initial_view(InitialView::Run(run_id.clone()));
        assert_eq!(run_app.screen, ScreenId::RunMap);
        let boot = run_app.bootstrap();
        assert!(boot
            .iter()
            .any(|e| matches!(e, Effect::GetRun { run_id: id } if id == &run_id)));
        let _ = run_app.apply_news(News::RunLoaded(run.clone()));
        assert_eq!(run_app.screen, ScreenId::RunMap);
        assert_eq!(run_app.active_run.as_ref().map(|r| &r.id), Some(&run_id));

        // InitialView::Decide
        let mut dec_app = TuiApp::with_initial_view(InitialView::Decide(run_id.clone()));
        let boot_dec = dec_app.bootstrap();
        assert!(boot_dec
            .iter()
            .any(|e| matches!(e, Effect::GetRun { run_id: id } if id == &run_id)));
        let after_run = dec_app.apply_news(News::RunLoaded(run));
        assert!(after_run
            .iter()
            .any(|e| matches!(e, Effect::GetDecision { .. })));
        let _ = dec_app.apply_news(News::DecisionLoaded(dec));
        assert_eq!(dec_app.screen, ScreenId::PlanReview);
    }

    #[test]
    fn stale_revision_snapshot_is_ignored_and_surfaces_feedback() {
        let mut app = seeded_app();
        let mut stale = app.runs[0].clone();
        stale.revision = 1; // seeded run has revision 4
        stale.workflow = "stale-workflow".to_string();
        let _ = app.apply_news(News::RunUpdated(stale));
        assert_eq!(app.runs[0].workflow, "fragua");
        assert!(
            app.connection
                .stale_notice
                .as_deref()
                .is_some_and(|m| m.contains("stale")),
            "expected stale revision notice in connection state"
        );
    }

    #[test]
    fn questions_viewport_tracks_focus_and_resets_choice_page_on_jump() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let many_values: Vec<String> = (1..=12).map(|n| format!("opt-{n:02}")).collect();
        let mut questions = Vec::new();
        questions.push(QuestionItem {
            id: TaskId::parse("q-01").unwrap(),
            text: "First large choice question".into(),
            kind: QuestionType::Choice,
            values: many_values,
            assumes: Some("opt-01".into()),
            required: false,
        });
        for n in 2..=11 {
            questions.push(QuestionItem {
                id: TaskId::parse(format!("q-{n:02}")).unwrap(),
                text: format!("Intermediate question number {n}"),
                kind: QuestionType::Bool,
                values: Vec::new(),
                assumes: Some("true".into()),
                required: false,
            });
        }
        questions.push(QuestionItem {
            id: TaskId::parse("q-12").unwrap(),
            text: "Final twelfth required choice question".into(),
            kind: QuestionType::Choice,
            values: vec!["alpha".into(), "beta".into()],
            assumes: None,
            required: true,
        });
        if let Some(pr) = &mut app.plan_review {
            pr.decision.questions = Some(QuestionsDocument { questions });
            pr.jump_to_place(PlanPlaceKind::Questions);
            // Advance choice_page on question #1 (> 9 values) to page 2.
            assert!(pr.step_choice_page(1));
            assert_eq!(pr.choice_page, 1);
        }

        let theme = TuiTheme::plain_unicode();
        // Arming option 1 jumps to the unanswered required question #12 and resets choice_page.
        if let Some(pr) = &mut app.plan_review {
            assert!(!pr.arm_option(1));
            assert_eq!(pr.selected_question, 11);
            assert_eq!(pr.choice_page, 0);
        }
        let jumped = assert_exact_grid_geometry(&mut app, 80, 24, &theme);
        assert!(
            jumped.contains("Final twelfth required choice question"),
            "focused question #12 must be visible in 80x24 viewport after arm_option jump:\n{jumped}"
        );
        assert!(
            jumped.contains("[1] alpha") && jumped.contains("[2] beta"),
            "choice options for question #12 must render from page 1:\n{jumped}"
        );

        // Moving back up with `k` all the way to question #1 keeps question #1 visible.
        for _ in 0..11 {
            app.handle_key(KeyEvent::plain(KeyCode::Char('k')), false);
        }
        let top = assert_exact_grid_geometry(&mut app, 80, 24, &theme);
        assert!(
            top.contains("First large choice question"),
            "scrolling back up with k must bring question #1 back into viewport:\n{top}"
        );
    }

    #[test]
    fn runs_list_cursor_following_scroll_shows_last_run_at_60x24() {
        let mut app = seeded_app();
        app.screen = ScreenId::Runs;
        app.show_all_runs = true;
        let template = app.runs[0].clone();
        app.runs.clear();
        for idx in 1u64..=25 {
            let mut run = template.clone();
            run.id = yunta_domain::id::RunId::from_parts(1_700_000_000_000 + idx, u128::from(idx));
            run.workflow = format!("wf-row-{idx:02}");
            app.runs.push(run);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Char('G')), false);
        let theme = TuiTheme::plain_unicode();
        let rendered = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            rendered.contains("wf-row-25"),
            "jumping to bottom with G must scroll Runs list so the focused final row is visible:\n{rendered}"
        );
    }
}
