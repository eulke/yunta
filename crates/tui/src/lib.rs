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
//! - [`editor`]: foreground `$VISUAL`/`$EDITOR` controller with span-accurate YAML diagnostics.
//! - [`secondary_state`]: state models for Health, Knowledge, command palette, and editor recovery.
//! - [`views`]: Ratatui screen renderers (`Today`, `Work`, `RunMap`, `LiveSession`,
//!   `PlanReview`, `StartForm`, `Health`, `Knowledge`, `Packs`, `Providers`, `Daemon`,
//!   `Settings`, `EditorDiagnostics`, plus `:` palette and `?` keymap overlays).
//! - [`runtime`]: live terminal host (`run_tui`, `run_tui_with_initial_view`) and
//!   [`DaemonPerformer`] subscription pump.

pub mod backend;
pub mod editor;
pub mod geometry;
pub mod intent;
pub mod plan_review_state;
pub mod runtime;
pub mod secondary_state;
pub mod state;
pub mod theme;
pub mod views;

pub use editor::{EditorOutcome, EditorRequest, EditorSpanDiagnostic, EditorTarget};
pub use intent::{
    decode_push_notification, Effect, News, NoteAnchorKey, PushOutcome, SettingsScope,
};
pub use plan_review_state::{ConfirmState, PlanPlace, PlanPlaceKind, PlanReviewState};
pub use runtime::{
    execute_effect, run_tui, run_tui_with_initial_view, run_tui_with_options, DaemonPerformer,
    TransportEvent, TuiError, TuiTransport,
};
pub use secondary_state::{
    EditorRecoveryState, HealthMetricRow, HealthState, KnowledgeState, KnowledgeTab, PaletteAction,
    PaletteItem, PaletteState,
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

            // Packs (3), Health (4), Knowledge (5), Initiatives (6), Providers (7), Daemon (8)
            for key in ['3', '4', '5', '6', '7', '8'] {
                app.handle_key(KeyEvent::plain(KeyCode::Char(key)), false);
                assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            }
            app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);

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
            ScreenId::Health,
            ScreenId::Knowledge,
            ScreenId::Packs,
            ScreenId::Providers,
            ScreenId::Daemon,
            ScreenId::Settings,
            ScreenId::EditorDiagnostics,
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
        let _ = app.apply_news(News::DecisionLoaded {
            decision: dec,
            revision: Some(4),
        });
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
        let _ = dec_app.apply_news(News::DecisionLoaded {
            decision: dec,
            revision: Some(4),
        });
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

    #[test]
    fn health_view_renders_braille_ascii_inspector_and_policy_disabled_cleanly() {
        use yunta_domain::metrics::{
            EconomicsMetrics, FlowMetrics, HarnessHealthMetrics, MetricsSummaryView,
            QualityReworkMetrics,
        };

        let mut app = seeded_app();
        app.handle_key(KeyEvent::plain(KeyCode::Char('4')), false);
        assert_eq!(app.screen, ScreenId::Health);
        let _ = app.apply_news(News::MetricsSummaryLoaded(Box::new(MetricsSummaryView {
            flow: Some(FlowMetrics {
                total_runs: 12,
                running_runs: 2,
                waiting_runs: 1,
                finished_runs: 9,
                delivered_runs: 8,
                median_duration_ms: 14_200,
            }),
            quality_rework: Some(QualityReworkMetrics {
                total_reroutes: 1,
                open_findings: 2,
                quarantined_flaky_tests: 1,
                clean_delivery_rate_bps: 9450,
            }),
            harness_health: Some(HarnessHealthMetrics {
                confined_runs: 12,
                untrusted_gated_runs: 1,
                policy_refusals: 0,
                engine_faults: 0,
            }),
            economics: Some(EconomicsMetrics {
                total_weighted_tokens: 180_000,
                total_cache_read_tokens: 112_000,
                avg_weighted_tokens_per_run: 15_000,
                estimated_cost_cents: 42,
            }),
        })));

        let uni = TuiTheme::plain_unicode();
        let grid_uni = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        assert!(
            grid_uni
                .chars()
                .any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)),
            "expected Braille sparkline characters in Unicode Health view:\n{grid_uni}"
        );

        // `j` moves selection and `Enter` opens raw bucket inspector showing sample/gap counts.
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let inspected = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        assert!(inspected.contains("waiting gates"));
        assert!(inspected.contains("gaps"));

        // ASCII theme keeps Health 100% ASCII with zero Braille leak.
        let asc = TuiTheme::plain_ascii();
        let grid_asc = assert_exact_grid_geometry(&mut app, 60, 24, &asc);
        assert!(
            grid_asc.is_ascii(),
            "Health ASCII view leaked non-ASCII:\n{grid_asc}"
        );

        // Policy-disabled state displays calm explanation without fabricated numbers.
        let _ = app.apply_news(News::MetricsPolicyDisabled(
            "Organization policy disables telemetry collection.".into(),
        ));
        let disabled = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        assert!(disabled.contains("disabled by policy"));
        assert!(!disabled.contains("94.5%"));
    }

    #[test]
    fn command_palette_and_keymap_overlay_rank_fuzzy_and_suppress_while_typing() {
        let mut app = seeded_app();
        // Open filter (typing mode): `:` and `?` must type into filter instead of opening overlays!
        app.handle_key(KeyEvent::plain(KeyCode::Char('/')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('?')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char(':')), false);
        assert!(!app.show_help);
        assert!(!app.palette.open);
        assert_eq!(app.run_filter.as_str(), "?:");
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);

        // Normal mode: `?` opens contextual keymap overlay cleanly at 60x24 and 80x24.
        app.handle_key(KeyEvent::plain(KeyCode::Char('?')), false);
        assert!(app.show_help);
        let theme = TuiTheme::plain_unicode();
        let help_txt = assert_exact_grid_geometry(&mut app, 80, 24, &theme);
        assert!(help_txt.contains("Keymap"));
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(!app.show_help);

        // Normal mode: `:` opens `nucleo-matcher` palette, ranks "health", jumps on Enter.
        app.handle_key(KeyEvent::plain(KeyCode::Char(':')), false);
        assert!(app.palette.open);
        for ch in "health".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        let pal_txt = assert_exact_grid_geometry(&mut app, 80, 24, &theme);
        assert!(pal_txt.contains("Command Palette"));
        assert!(pal_txt.contains("Health"));
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(!app.palette.open);
        assert_eq!(app.screen, ScreenId::Health);
    }

    #[test]
    fn editor_outcome_shows_span_diagnostics_and_preserves_buffer_on_cas_conflict() {
        let mut app = seeded_app();
        let bad_yaml = "\
version: 1
description: broken kind
nodes:
  plan-gate:
    kind: gta
    options:
      approve:
        label: Approve
";
        let local_diags = crate::editor::extract_workflow_span_diagnostics(bad_yaml);
        assert_eq!(local_diags.len(), 1);
        let effects = app.apply_editor_outcome(EditorOutcome::Edited {
            target: EditorTarget::Workflow {
                name: "demo".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
            },
            label: "demo.yaml".into(),
            source: bad_yaml.into(),
            expected_revision: Some("rev-1".into()),
            local_diagnostics: local_diags,
        });
        assert!(effects.is_empty());
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);

        let theme = TuiTheme::plain_unicode();
        let diag_txt = assert_exact_grid_geometry(&mut app, 80, 24, &theme);
        assert!(diag_txt.contains("unknown-node-kind"));
        assert!(diag_txt.contains("line 5"));

        // Pressing `e` queues reopen at exact line 5 preserving user's edited source.
        app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        let req = app.take_pending_editor_request().expect("reopen request");
        assert_eq!(req.jump_line, Some(5));
        assert_eq!(req.initial_source, bad_yaml);

        // Valid edit -> CheckWorkflow -> WorkflowChecked(ok) -> SaveWorkflow -> 409 Conflict preserves buffer.
        let good_yaml = "# keep comment\nversion: 1\ndescription: ok\nnodes:\n  step:\n    kind: command\n    script: echo ok\n";
        let check_effects = app.apply_editor_outcome(EditorOutcome::Edited {
            target: EditorTarget::Workflow {
                name: "demo".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
            },
            label: "demo.yaml".into(),
            source: good_yaml.into(),
            expected_revision: Some("rev-1".into()),
            local_diagnostics: Vec::new(),
        });
        assert!(matches!(
            check_effects.as_slice(),
            [Effect::CheckWorkflow { name, .. }] if name == "demo"
        ));
        let save_effects = app.apply_news(News::WorkflowChecked {
            name: "demo".into(),
            place: yunta_protocol::views::WorkflowPlace::Project,
            source: good_yaml.into(),
            expected_revision: Some("rev-1".into()),
            report: yunta_protocol::views::WorkflowCheckView {
                ok: true,
                diagnostics: Vec::new(),
            },
        });
        assert!(matches!(
            save_effects.as_slice(),
            [Effect::SaveWorkflow { name, .. }] if name == "demo"
        ));
        let _ = app.apply_news(News::WorkflowSaveConflict {
            name: "demo".into(),
            message: "expected rev-1, found rev-2".into(),
        });
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        assert_eq!(
            app.editor_recovery.as_ref().map(|r| r.source.as_str()),
            Some(good_yaml)
        );
    }

    #[test]
    fn ascii_geometry_matrix_preserves_double_spaces_and_handles_emoji_and_combining_marks() {
        let ascii_theme = TuiTheme::plain_ascii();
        let unicode_theme = TuiTheme::plain_unicode();

        for (cols, rows) in [(60_u16, 24_u16), (80_u16, 24_u16), (120_u16, 35_u16)] {
            let mut app = seeded_app();
            for screen in [
                ScreenId::Runs,
                ScreenId::Today,
                ScreenId::StartForm,
                ScreenId::RunMap,
                ScreenId::PlanReview,
                ScreenId::Health,
                ScreenId::Knowledge,
                ScreenId::Packs,
                ScreenId::Providers,
                ScreenId::Daemon,
                ScreenId::Settings,
            ] {
                app.screen = screen;
                let txt = assert_exact_grid_geometry(&mut app, cols, rows, &ascii_theme);
                assert!(
                    txt.is_ascii(),
                    "ASCII mode on {screen:?} at {cols}x{rows} leaked non-ASCII:\n{txt}"
                );
                assert!(
                    txt.contains('+') || txt.contains('-'),
                    "ASCII mode on {screen:?} at {cols}x{rows} must draw ASCII borders"
                );
            }

            // Wide emoji + CJK + combining accent stay exact at every width.
            if let Some(first) = app.runs.first_mut() {
                first.request = Some("確認 🚀 cafe\u{0301}  left  right".to_string());
            }
            app.screen = ScreenId::Runs;
            let _ = assert_exact_grid_geometry(&mut app, cols, rows, &unicode_theme);
        }

        // Unbroken hard wrap preserves intentional consecutive spaces.
        let wrapped = crate::geometry::hard_wrap_tokens("left  right", 20);
        assert_eq!(wrapped, vec!["left  right".to_string()]);
    }

    #[test]
    fn confirm_widening_resets_scroll_and_focus_guard_blocks_startup_and_explicit_focus_loss() {
        // 1. Fresh app starts with unconfirmed focus: immediate Enter cannot confirm.
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        app.on_resize(60, 24);
        if let Some(pr) = &mut app.plan_review {
            assert!(pr.arm_option(1));
            if let Some(c) = &mut pr.confirm {
                c.consequences.push(
                    "Extra line one to force multi-page overflow inside a 60x24 viewport."
                        .to_string(),
                );
                c.consequences.push(
                    "Extra line two to guarantee scrolling is required before commit.".to_string(),
                );
                c.consequences.push(
                    "Extra line three to keep overflow active even after moderate widening."
                        .to_string(),
                );
                c.reflow(60, 24);
            }
        }
        assert!(
            !app.terminal_focused,
            "fresh TuiApp must start with unconfirmed focus"
        );

        // Scroll to bottom so read_all becomes true, then explicitly mark FocusLost.
        while app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .is_some_and(|c| !c.read_all)
        {
            app.handle_key(KeyEvent::plain(KeyCode::Down), false);
        }
        app.on_focus(false);
        // Pressing another non-Enter key after FocusLost MUST NOT restore focus!
        app.handle_key(KeyEvent::plain(KeyCode::Up), false);
        app.handle_key(KeyEvent::plain(KeyCode::Down), false);
        assert!(
            !app.terminal_focused && app.focus_explicitly_lost,
            "keys after explicit FocusLost must not restore focus"
        );
        let blocked = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(blocked.effects.is_empty());

        // 2. Widening from 60x24 -> 80x24 resets footer_scroll to 0 and resets read_all when still overflowing.
        app.on_focus(true);
        app.on_resize(80, 24);
        let confirm = app
            .plan_review
            .as_ref()
            .and_then(|p| p.confirm.as_ref())
            .expect("confirm armed");
        assert_eq!(confirm.footer_scroll, 0, "resize must reset footer_scroll");
        if confirm.remaining_lines() > 0 {
            assert!(
                !confirm.read_all,
                "resize with remaining overflow must require reading from top again"
            );
        }

        // 3. Resyncing connection state disarms confirmation and blocks commit.
        let _ = app.apply_news(News::ConnectionChanged {
            connected: true,
            resyncing: true,
            detail: Some("catching up".into()),
        });
        assert!(
            app.plan_review
                .as_ref()
                .and_then(|p| p.confirm.as_ref())
                .is_none(),
            "resyncing must disarm armed CONFIRM"
        );
    }

    #[test]
    fn passage_note_draft_stays_immutable_on_shrink_and_matches_exact_submitted_anchor() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let pr = app.plan_review.as_mut().expect("seeded plan review");
        if let Some(plan) = &mut pr.decision.plan {
            if let Some(task) = plan.tasks.first_mut() {
                if let Some(ch) = task.changes.first_mut() {
                    ch.code = Some("line 1\nline 2\nline 3\nline 4".to_string());
                }
            }
        }
        pr.jump_to_place(PlanPlaceKind::Task(0));
        // Move cursor onto the first Part::Change target that has line-level passages.
        for _ in 0..8 {
            pr.begin_note();
            if pr.note_draft.as_ref().is_some_and(|d| d.max_line.is_some()) {
                break;
            }
            pr.cancel_note_keep_draft();
            pr.move_target_cursor(1);
        }
        pr.stretch_note_span(2);
        let original_passage = pr.note_draft.as_ref().map(|d| (d.line, d.span_len));
        assert!(
            original_passage.is_some_and(|(line, span)| line.is_some() && span > 1),
            "expected multi-line passage draft, got {original_passage:?}"
        );
        if let Some(d) = &mut pr.note_draft {
            d.buffer.insert_paste("Keep exact line range");
        }

        // Refresh shrinks the underlying target to 1 line: draft anchor MUST stay immutable and mark invalidated.
        let mut shrunk = pr.decision.clone();
        if let Some(plan) = &mut shrunk.plan {
            if let Some(task) = plan.tasks.first_mut() {
                if let Some(ch) = task.changes.first_mut() {
                    ch.code = Some("single line only".to_string());
                }
            }
        }
        pr.refresh_preserving_draft(shrunk, pr.review_rev + 1);
        let draft = pr.note_draft.as_ref().expect("draft preserved");
        assert_eq!(
            Some((draft.line, draft.span_len)),
            original_passage,
            "draft passage must never silently shrink onto wrong lines"
        );
        assert!(
            draft.anchor_invalidated,
            "shrunk passage must mark draft invalidated"
        );
        let mut sub_seq = 0u64;
        assert!(
            pr.submit_note(&mut sub_seq).is_none(),
            "submit_note must refuse submitting an invalidated anchor"
        );

        // Saving a note for anchor A must NOT delete an active draft opened on anchor B.
        pr.cancel_note_keep_draft();
        pr.jump_to_place(PlanPlaceKind::TheChange);
        pr.begin_note();
        if let Some(d) = &mut pr.note_draft {
            d.buffer.insert_paste("Note A");
        }
        let eff_a = pr.submit_note(&mut sub_seq);
        assert!(eff_a.is_some());
        // Before NoteSaved arrives, operator starts drafting on a different target (anchor B on Task(0)).
        pr.cancel_note_keep_draft();
        pr.jump_to_place(PlanPlaceKind::Task(0));
        pr.begin_note();
        assert_ne!(
            pr.note_draft.as_ref().map(|d| &d.part),
            Some(&Part::Plan),
            "anchor B must be on a distinct part from anchor A"
        );
        if let Some(d) = &mut pr.note_draft {
            d.buffer.insert_paste("Draft B still in progress");
        }
        let dec_clone = pr.decision.clone();
        pr.apply_note_saved(dec_clone, pr.review_rev + 1, 1);
        assert_eq!(
            pr.note_draft.as_ref().map(|d| d.buffer.as_str()),
            Some("Draft B still in progress"),
            "late NoteSaved for anchor A must not clear active draft for anchor B"
        );
        // Submit B (submission_id = 2), then append a single trailing space while save #2 is in flight ->
        // exact non-trimmed matching must preserve even whitespace-only post-submission edits!
        let eff_b = pr.submit_note(&mut sub_seq).expect("submit B");
        let sub_b = match eff_b {
            Effect::AddNote { submission_id, .. } => submission_id,
            other => panic!("expected AddNote, got {other:?}"),
        };
        if let Some(d) = &mut pr.note_draft {
            d.buffer.insert_paste(" ");
        }
        let dec_clone2 = pr.decision.clone();
        pr.apply_note_saved(dec_clone2, pr.review_rev + 1, sub_b);
        assert_eq!(
            pr.note_draft.as_ref().map(|d| d.buffer.as_str()),
            Some("Draft B still in progress "),
            "late NoteSaved must never clobber whitespace-only edits made while save was in flight"
        );
    }

    #[test]
    fn health_metrics_derive_real_per_run_buckets_and_true_bucket_mean() {
        let mut app = seeded_app();
        let template = app.runs[0].clone();
        app.runs.clear();
        // 32 runs -> 2 runs per bucket across 16 buckets; bucket 0 holds 80% + 40% cache hit -> exact 60.0% mean.
        for idx in 0u64..32 {
            let mut run = template.clone();
            run.id = yunta_domain::id::RunId::from_parts(
                1_700_000_000_000 + idx * 1000,
                u128::from(idx + 1),
            );
            run.usage.weighted_tokens = 1_000;
            run.usage.cache_hit_rate = match idx {
                0 => 0.80,
                1 => 0.40,
                _ => 0.50,
            };
            run.delivery = vec![yunta_protocol::views::DeliveryView {
                commit: format!("c{idx:06}"),
                passed: idx < 2,
                passed_checks: usize::from(idx < 2),
                failed_checks: usize::from(idx >= 2),
                clone_ms: 10,
                command_ms: 50,
            }];
            app.runs.push(run);
        }

        let rows = app.health_metric_rows();
        let cache_row = rows
            .iter()
            .find(|r| r.name == "cache hit rate")
            .expect("cache hit rate row");
        assert_eq!(cache_row.buckets[0], Some(60.0));
        assert_eq!(cache_row.buckets[1], Some(50.0));
        let clean_row = rows
            .iter()
            .find(|r| r.name == "clean delivery")
            .expect("clean delivery row");
        assert_eq!(clean_row.buckets[0], Some(100.0));
        assert_eq!(clean_row.buckets[15], Some(0.0));
        // `avg tokens/run` bucket must be the per-bucket mean (1_000.0), NOT sum (2_000.0)!
        let tok_row = rows
            .iter()
            .find(|r| r.name == "avg tokens/run")
            .expect("avg tokens/run row");
        assert_eq!(tok_row.buckets[0], Some(1_000.0));
        assert_eq!(tok_row.buckets[15], Some(1_000.0));

        // Non-fault StopReason::QuotaExhausted must NOT inflate `refusals & faults` buckets,
        // and non-zero policy_refusals audit counts must suppress misleading all-zero buckets.
        app.runs[0].stop_reason = Some(yunta_domain::event::StopReason::QuotaExhausted);
        let rows_quota = app.health_metric_rows();
        let fault_row_q = rows_quota
            .iter()
            .find(|r| r.name == "refusals & faults")
            .expect("refusals & faults row");
        assert_eq!(fault_row_q.buckets[0], Some(0.0));
        app.health.summary = Some(yunta_domain::metrics::MetricsSummaryView {
            flow: None,
            quality_rework: None,
            harness_health: Some(yunta_domain::metrics::HarnessHealthMetrics {
                confined_runs: 1,
                policy_refusals: 3,
                untrusted_gated_runs: 0,
                engine_faults: 0,
            }),
            economics: None,
        });
        let rows_refused = app.health_metric_rows();
        let fault_row_r = rows_refused
            .iter()
            .find(|r| r.name == "refusals & faults")
            .expect("refusals & faults row");
        assert!(
            fault_row_r.buckets.iter().all(Option::is_none),
            "when audit policy_refusals > 0, per-run buckets must stay None rather than plot zero refusals"
        );
    }

    #[test]
    fn editor_handles_agent_workflow_vscode_wait_workflow_switch_settings_and_palette_paste() {
        // 1. Agent workflow YAML with runner name not in Config::default() passes local syntax check.
        let agent_yaml = "\
version: 1
description: custom runner agent workflow
nodes:
  plan:
    kind: agent
    runner: custom-claude
    prompt: Draft the implementation plan
";
        assert!(
            crate::editor::extract_workflow_syntax_diagnostics(agent_yaml).is_empty(),
            "local syntax check must never fail on custom runners outside Config::default()"
        );

        // 2. VS Code / Cursor always pass --wait even when jump_line is None, never duplicating it.
        let mut argv_plain = vec!["code".to_string()];
        crate::editor::append_editor_target_args(
            &mut argv_plain,
            std::path::Path::new("/tmp/a.yaml"),
            None,
        );
        assert_eq!(argv_plain, vec!["code", "--wait", "/tmp/a.yaml"]);

        let mut argv_dedup = vec!["code".to_string(), "--wait".to_string()];
        crate::editor::append_editor_target_args(
            &mut argv_dedup,
            std::path::Path::new("/tmp/a.yaml"),
            Some(4),
        );
        assert_eq!(
            argv_dedup.iter().filter(|a| a.as_str() == "--wait").count(),
            1
        );
        assert!(argv_dedup.iter().any(|a| a == "--goto"));

        // 3. Switching selected workflow in StartForm and pressing `e` opens the NEW workflow, not stale detail.
        let mut app = seeded_app();
        app.workflows
            .push(yunta_protocol::views::WorkflowSummaryView {
                name: "second-wf".into(),
                description: "Second".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                node_count: 1,
            });
        app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        assert_eq!(app.start_form.selected_workflow, 1);
        assert!(app.start_form.workflow_detail.is_none());
        let edit_out = app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        assert!(
            app.take_pending_editor_request().is_none(),
            "must fetch second-wf before opening editor"
        );
        assert!(edit_out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetWorkflow { name } if name == "second-wf")));
        assert_eq!(app.pending_workflow_edit.as_deref(), Some("second-wf"));

        // 4. First-time Settings `e` on unloaded config queues pending_config_edit and launches on ConfigLoaded,
        //    and discarding a failed config edit does NOT leave Settings dirty!
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert_eq!(app.screen, ScreenId::Runs);
        app.handle_key(KeyEvent::plain(KeyCode::Char('S')), false);
        assert!(!app.project_config.loaded);
        let cfg_eff = app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        assert_eq!(app.pending_config_edit, Some(SettingsScope::Project));
        assert!(cfg_eff
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetConfig { .. })));
        let _ = app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\n".into(),
            revision: Some("cfg-rev-1".into()),
        });
        let req = app
            .take_pending_editor_request()
            .expect("editor request queued on ConfigLoaded");
        assert_eq!(req.expected_revision.as_deref(), Some("cfg-rev-1"));

        // Daemon CheckConfig rejects edited config -> discard must leave project_config clean.
        let check_eff = app.apply_editor_outcome(EditorOutcome::Edited {
            target: EditorTarget::Config {
                scope: SettingsScope::Project,
            },
            label: "project.config.yaml".into(),
            source: "version: 99\n".into(),
            expected_revision: Some("cfg-rev-1".into()),
            local_diagnostics: Vec::new(),
        });
        assert!(matches!(
            check_eff.as_slice(),
            [Effect::CheckConfig { expected_revision: Some(r), .. }] if r == "cfg-rev-1"
        ));
        assert!(
            !app.project_config.dirty,
            "Settings buffer must not be dirtied before daemon check succeeds"
        );

        // 5. Palette paste while on PlanReview pastes into palette query, not PlanReview!
        app.screen = ScreenId::PlanReview;
        app.handle_key(KeyEvent::plain(KeyCode::Char(':')), false);
        assert!(app.palette.open);
        let pasted = app.handle_paste("health");
        assert!(pasted.handled);
        assert_eq!(app.palette.query.as_str(), "health");
    }

    #[test]
    fn conflict_reload_editor_save_failure_and_stale_snapshot_guards_hold() {
        // 1. Conflict -> `r` reload -> non-blank Ready-to-Save view -> `w` saves directly and `e` sets `save_unchanged`.
        let mut app = seeded_app();
        app.editor_recovery = Some(crate::secondary_state::EditorRecoveryState {
            target: EditorTarget::Workflow {
                name: "ship".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
            },
            label: "ship.yaml".into(),
            source: "version: 1\ndescription: edited\nnodes:\n  step:\n    kind: command\n    script: echo ok\n    on_failure:\n      \"*\": ask\n".into(),
            expected_revision: Some("rev-old".into()),
            diagnostics: Vec::new(),
            editor_error: None,
            conflict_notice: Some("Save conflict (409)".into()),
            ready_to_save: false,
            confirm_discard: false,
            scroll: 0,
        });
        app.screen = ScreenId::EditorDiagnostics;
        let _ = app.apply_news(News::WorkflowLoaded(
            yunta_protocol::views::WorkflowSourceView {
                name: "ship".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                source: "version: 1\n".into(),
                revision: "rev-fresh".into(),
                gates: std::collections::BTreeMap::new(),
                inputs: Vec::new(),
            },
        ));
        let rec = app.editor_recovery.as_ref().expect("recovery preserved");
        assert!(rec.ready_to_save);
        assert_eq!(rec.expected_revision.as_deref(), Some("rev-fresh"));
        assert!(rec.source.contains("description: edited"));
        let rendered =
            crate::views::render_app_to_text(&mut app, 100, 30, &TuiTheme::plain_unicode());
        assert!(
            rendered.contains("Ready to save") && rendered.contains("Press w to save"),
            "refreshed recovery screen must not render blank:\n{rendered}"
        );
        // Pressing `e` queues EditorRequest with save_unchanged=true.
        app.handle_key(KeyEvent::plain(KeyCode::Char('e')), false);
        let req = app.take_pending_editor_request().expect("editor request");
        assert!(req.save_unchanged);
        // Pressing `w` directly retries CheckWorkflow against refreshed revision.
        let retry_out = app.handle_key(KeyEvent::plain(KeyCode::Char('w')), false);
        assert!(retry_out.effects.iter().any(|e| matches!(
            e,
            Effect::CheckWorkflow { expected_revision: Some(r), .. } if r == "rev-fresh"
        )));

        // 2. Runtime EditorSaveFailed surfaces EditorDiagnostics instead of stranding the buffer.
        app.screen = ScreenId::Runs;
        let _ = app.apply_news(News::EditorSaveFailed {
            label: "ship.yaml".into(),
            error: yunta_protocol::error::ProtocolError::new(
                yunta_protocol::error::ErrorCode::Unavailable,
                Some("daemon_offline"),
                "connection lost",
            ),
        });
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        assert!(app
            .editor_recovery
            .as_ref()
            .and_then(|r| r.editor_error.as_deref())
            .is_some_and(|e| e.contains("connection lost")));

        // 3. Stale DecisionLoaded (rev 4) arriving after rev-5 RunUpdated never inflates review_rev to 5.
        let mut app2 = seeded_app();
        app2.screen = ScreenId::PlanReview;
        let mut live_run = app2.runs[0].clone();
        live_run.revision = 5;
        let _ = app2.apply_news(News::RunUpdated(live_run));
        let stale_dec = app2.plan_review.as_ref().unwrap().decision.clone();
        let follow = app2.apply_news(News::DecisionLoaded {
            decision: stale_dec,
            revision: Some(4),
        });
        assert_eq!(app2.plan_review.as_ref().unwrap().review_rev, 4);
        assert!(follow
            .iter()
            .any(|e| matches!(e, Effect::GetDecision { .. })));

        // 4. Late NoteSaved for a different decision never replaces active PlanReview!
        let mut other_dec = app2.plan_review.as_ref().unwrap().decision.clone();
        let active_id = other_dec.id.clone();
        other_dec.id = yunta_domain::id::DecisionId::from_parts(1_700_000_009_999, 99);
        let _ = app2.apply_news(News::NoteSaved {
            decision: other_dec,
            revision: Some(4),
            submission_id: 99,
        });
        assert_eq!(app2.plan_review.as_ref().unwrap().decision.id, active_id);

        // 5. Fast-moving RunUpdated bursts cap in-flight graph fetches to one per run,
        //    keep the cached graph visible (never blanking out), and stale WorkflowGraphLoaded
        //    updates the displayed graph without inflating its revision and triggers one follow-up.
        let run_id = app2.runs[0].id.clone();
        app2.active_run = Some(app2.runs[0].clone());
        let mut r6 = app2.runs[0].clone();
        r6.revision = 6;
        let _ = app2.apply_news(News::RunUpdated(r6));
        assert!(app2.run_graphs.contains_key(&run_id));
        assert!(app2.in_flight_run_graphs.contains(&run_id));
        // A second rapid RunUpdated while a fetch is already in flight must NOT pile up requests!
        let mut r7 = app2.runs[0].clone();
        r7.revision = 7;
        let burst_follow = app2.apply_news(News::RunUpdated(r7));
        assert!(
            !burst_follow
                .iter()
                .any(|e| matches!(e, Effect::GetWorkflowGraph { .. })),
            "fast RunUpdated must not spawn duplicate in-flight GetWorkflowGraph requests"
        );
        assert!(app2.run_graphs.contains_key(&run_id));
        let graph_follow = app2.apply_news(News::WorkflowGraphLoaded {
            run_id: Some(run_id.clone()),
            graph: yunta_protocol::views::WorkflowGraphView {
                workflow: "fragua".into(),
                nodes: Vec::new(),
                edges: Vec::new(),
            },
            revision: Some(5),
        });
        assert_eq!(app2.run_graph_revisions.get(&run_id), Some(&5));
        assert!(app2.run_graphs.contains_key(&run_id));
        assert_eq!(
            graph_follow
                .iter()
                .filter(|e| matches!(e, Effect::GetWorkflowGraph { run_id: Some(r), .. } if r == &run_id))
                .count(),
            1
        );
        // Settled reply at live revision 7 clears in-flight state and emits zero follow-ups.
        let settled_follow = app2.apply_news(News::WorkflowGraphLoaded {
            run_id: Some(run_id.clone()),
            graph: yunta_protocol::views::WorkflowGraphView {
                workflow: "fragua".into(),
                nodes: Vec::new(),
                edges: Vec::new(),
            },
            revision: Some(7),
        });
        assert_eq!(app2.run_graph_revisions.get(&run_id), Some(&7));
        assert!(!app2.in_flight_run_graphs.contains(&run_id));
        assert!(settled_follow.is_empty());

        // 6. RunsLoaded does NOT clear resyncing; ConnectionChanged { resyncing: false } clears it.
        app2.connection.resyncing = true;
        let runs_clone = app2.runs.clone();
        let _ = app2.apply_news(News::RunsLoaded(runs_clone));
        assert!(app2.connection.resyncing);
        let _ = app2.apply_news(News::ConnectionChanged {
            connected: true,
            resyncing: false,
            detail: None,
        });
        assert!(!app2.connection.resyncing);

        // 7. Unverified DecisionLoaded / NoteSaved (`revision: None`) fails closed without
        //    substituting live_run_rev, and older NoteSaved never rolls review_rev backward.
        let dec_current = app2.plan_review.as_ref().unwrap().decision.clone();
        let _ = app2.apply_news(News::DecisionLoaded {
            decision: dec_current.clone(),
            revision: Some(7),
        });
        assert_eq!(app2.plan_review.as_ref().unwrap().review_rev, 7);
        assert!(app2.plan_review.as_ref().unwrap().review_rev_verified);

        let mut old_dec = dec_current.clone();
        old_dec.notes.clear();
        let older_note_effs = app2.apply_news(News::NoteSaved {
            decision: old_dec,
            revision: Some(5),
            submission_id: 42,
        });
        assert_eq!(
            app2.plan_review.as_ref().unwrap().review_rev,
            7,
            "late NoteSaved with older revision must never roll review_rev backward"
        );
        assert!(older_note_effs
            .iter()
            .any(|e| matches!(e, Effect::GetDecision { .. })));

        let unverified_dec_effs = app2.apply_news(News::DecisionLoaded {
            decision: dec_current.clone(),
            revision: None,
        });
        assert!(!app2.plan_review.as_ref().unwrap().review_rev_verified);
        assert!(
            !app2.plan_review.as_mut().unwrap().arm_option(1),
            "unverified revision must block arming confirmation"
        );
        assert!(unverified_dec_effs
            .iter()
            .any(|e| matches!(e, Effect::GetDecision { .. })));

        // Unverified WorkflowGraphLoaded (`revision: None`) never stamps live_rev or overwrites verified graph.
        let unverified_graph = yunta_protocol::views::WorkflowGraphView {
            workflow: "stale-unverified".into(),
            nodes: Vec::new(),
            edges: Vec::new(),
        };
        let _ = app2.apply_news(News::WorkflowGraphLoaded {
            run_id: Some(run_id.clone()),
            graph: unverified_graph,
            revision: None,
        });
        assert_eq!(app2.run_graph_revisions.get(&run_id), Some(&7));
        assert_eq!(
            app2.run_graphs.get(&run_id).map(|g| g.workflow.as_str()),
            Some("fragua")
        );

        // 8. TuiApp-wide submission_id stays strictly monotonic across PlanReviewState recreations.
        app2.next_note_submission_id = 0;
        let _ = app2.apply_news(News::DecisionLoaded {
            decision: dec_current.clone(),
            revision: Some(7),
        });
        if let Some(pr) = app2.plan_review.as_mut() {
            pr.begin_note();
            if let Some(d) = pr.note_draft.as_mut() {
                d.buffer.insert_paste("First visit");
            }
            let e1 = pr.submit_note(&mut app2.next_note_submission_id).unwrap();
            assert!(matches!(
                e1,
                Effect::AddNote {
                    submission_id: 1,
                    ..
                }
            ));
        }
        // Recreate PlanReviewState (e.g. switched decisions and returned).
        app2.plan_review = Some(PlanReviewState::new(dec_current, 7, app2.viewport));
        if let Some(pr) = app2.plan_review.as_mut() {
            pr.begin_note();
            if let Some(d) = pr.note_draft.as_mut() {
                d.buffer.insert_paste("Second visit");
            }
            let e2 = pr.submit_note(&mut app2.next_note_submission_id).unwrap();
            assert!(
                matches!(
                    e2,
                    Effect::AddNote {
                        submission_id: 2,
                        ..
                    }
                ),
                "app-wide monotonic counter must not reset to 1 across PlanReviewState recreation"
            );
        }

        // 9. Late older `DecisionLoaded` or `NoteSaved` MUST NOT roll back `review_rev` even
        //    after an intervening `revision: None` unverified reply cleared `review_rev_verified`.
        let mut dec_newest = yunta_render::stories::sample_plan_review_decision();
        dec_newest.run = run_id.clone();
        dec_newest.question = "Newest question rev 10".into();
        let mut dec_older = dec_newest.clone();
        dec_older.question = "Stale question rev 8".into();

        let _ = app2.apply_news(News::DecisionLoaded {
            decision: dec_newest.clone(),
            revision: Some(10),
        });
        assert_eq!(app2.plan_review.as_ref().unwrap().review_rev, 10);
        assert!(app2.plan_review.as_ref().unwrap().review_rev_verified);

        let _ = app2.apply_news(News::DecisionLoaded {
            decision: dec_newest.clone(),
            revision: None,
        });
        assert!(!app2.plan_review.as_ref().unwrap().review_rev_verified);
        assert_eq!(app2.plan_review.as_ref().unwrap().review_rev, 10);

        let rollback_dec = app2.apply_news(News::DecisionLoaded {
            decision: dec_older.clone(),
            revision: Some(8),
        });
        assert!(
            rollback_dec
                .iter()
                .any(|e| matches!(e, Effect::GetDecision { .. })),
            "late older DecisionLoaded after None must trigger fresh GetDecision"
        );
        assert_eq!(
            app2.plan_review.as_ref().unwrap().review_rev,
            10,
            "late older DecisionLoaded must never roll review_rev backward while unverified"
        );
        assert!(!app2.plan_review.as_ref().unwrap().review_rev_verified);
        assert_eq!(
            app2.plan_review.as_ref().unwrap().decision.question,
            "Newest question rev 10"
        );

        let rollback_note = app2.apply_news(News::NoteSaved {
            decision: dec_older,
            revision: Some(8),
            submission_id: 99,
        });
        assert!(
            rollback_note
                .iter()
                .any(|e| matches!(e, Effect::GetDecision { .. })),
            "late older NoteSaved after None must trigger fresh GetDecision"
        );
        assert_eq!(
            app2.plan_review.as_ref().unwrap().review_rev,
            10,
            "late older NoteSaved must never roll review_rev backward while unverified"
        );
        assert!(!app2.plan_review.as_ref().unwrap().review_rev_verified);
    }

    #[test]
    fn settings_refresh_retries_resync_and_verified_refresh_clears_press_refresh_hint() {
        let mut app = seeded_app();
        app.screen = ScreenId::Settings;
        app.connection.resyncing = true;
        let out = app.handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
        assert!(out.handled);
        assert!(
            out.effects
                .iter()
                .any(|e| matches!(e, Effect::ListRuns { all: true })),
            "pressing `r` on Settings while resyncing must trigger ListRuns resync: {:?}",
            out.effects
        );

        let mut pr_app = seeded_app();
        let run_id = pr_app.runs[0].id.clone();
        let mut dec = yunta_render::stories::sample_plan_review_decision();
        dec.run = run_id;
        let _ = pr_app.apply_news(News::DecisionLoaded {
            decision: dec.clone(),
            revision: Some(5),
        });
        // Exhaust automatic unverified retries -> surfaces `ReviewUnverifiedPressRefresh`.
        for _ in 0..3 {
            let _ = pr_app.apply_news(News::DecisionLoaded {
                decision: dec.clone(),
                revision: None,
            });
        }
        assert!(
            pr_app
                .plan_review
                .as_ref()
                .unwrap()
                .validation_error
                .is_some(),
            "exhausted retries should display press-r refresh guidance"
        );
        // Verified refresh clears the stale press-r message immediately.
        let _ = pr_app.apply_news(News::DecisionLoaded {
            decision: dec,
            revision: Some(6),
        });
        assert_eq!(
            pr_app.plan_review.as_ref().unwrap().validation_error,
            None,
            "verified DecisionLoaded must clear stale ReviewUnverifiedPressRefresh hint"
        );
    }
}
