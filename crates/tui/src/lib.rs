//! Native Ratatui TUI cockpit for Yunta (`ratatui` with `default-features = false`
//! over [`surco_tty::RawTerminal`], zero `crossterm` dependency).
//!
//! Modules:
//! - [`backend`]: [`backend::SurcoTtyBackend`] implementing Ratatui's `Backend` over `surco-tty`
//!   with single `BSU`/`ESU` synchronized updates.
//! - [`geometry`]: exact `unicode-width` cell measurement, terminal sanitization,
//!   unbroken-token hard wrap, and horizontal diff panning.
//! - `inbox` groups decisions, runs and pending receipts by the caller's permissions
//!   and keeps focus on the same case when deadlines or filters change.
//! - [`theme`]: [`TuiTheme`] adapting `surco-tokens` + `surco-term` palettes, `NO_COLOR`,
//!   and ASCII/Unicode glyph fallback into Ratatui `Style` values.
//! - [`intent`]: protocol-only [`Effect`] enum, daemon [`News`], live `SubscriptionEvent`
//!   decoding via `ClientCore`, grapheme-safe text buffer, and `nucleo-matcher` fuzzy ranking.
//! - [`plan_review_state`]: pure Plan Review Desk state machine with passage-keyed unsent
//!   note drafts, per-criterion proof targets, and reflow-safe 2-step `CONFIRM` gating.
//! - [`settings`]: CLI and TUI choices and readable field values.
//! - [`state`]: deterministic [`TuiApp`] state machine testable headlessly against
//!   `ratatui::backend::TestBackend`.
//! - [`editor`]: foreground `$VISUAL`/`$EDITOR` controller with span-accurate YAML diagnostics.
//! - [`secondary_state`]: state models for Health, Knowledge, Migrations, command palette, and editor recovery.
//! - [`views`]: Ratatui screen renderers (`Inbox`, `Work`, `RunMap`, `LiveSession`,
//!   `PlanReview`, `StartForm`, `Health`, `Knowledge`, `Packs`, `Providers`, `Daemon`,
//!   `Migrations`, `Settings`, `EditorDiagnostics`, plus `:` palette and `?` keymap overlays).
//! - [`runtime`]: live terminal host (`run_tui`, `run_tui_with_initial_view`) and
//!   [`DaemonPerformer`] subscription pump.

pub mod backend;
pub mod editor;
pub mod geometry;
mod inbox;
pub mod intent;
pub mod plan_review_state;
pub mod runtime;
pub mod secondary_state;
pub mod settings;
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
    EditorRecoveryState, HealthMetricRow, HealthState, KnowledgeState, KnowledgeTab,
    MigrationConfirmState, MigrationsState, PaletteAction, PaletteItem, PaletteState,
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
    use yunta_protocol::methods::DecisionResolveResult;
    use yunta_protocol::views::{NoteView, RunView, RunnerChangeView};

    use crate::geometry::display_width;
    use crate::views::{buffer_to_plain_lines, render_app_to_buffer, render_app_to_text};

    fn press_code(app: &mut TuiApp, code: KeyCode) -> Vec<Effect> {
        app.handle_key(KeyEvent::plain(code), false).effects
    }

    fn typed(app: &mut TuiApp, value: &str) {
        for c in value.chars() {
            assert!(press_code(app, KeyCode::Char(c)).is_empty());
        }
    }

    /// The keyboard edits only one layer while the effective preview may
    /// arrive out of order. The write follows the same checked save as YAML.
    /// Reached by: `crates/domain/src/settings.rs`, `crates/tui/src/state.rs`
    #[test]
    fn settings_field_drafts_survive_scope_changes_and_stale_effective_previews() {
        use yunta_domain::config::{Config, ConfigScope};
        use yunta_domain::settings::form;
        use yunta_protocol::methods::Role;
        let mut app = seeded_app();
        app.connected_role = Some(Role::Admin);
        app.screen = ScreenId::Settings;
        app.settings_scope = SettingsScope::Project;
        let src = "# private\nversion: 1\nmetrics:\n  enabled: true\n";
        let effects = app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: src.into(),
            revision: Some("rev".into()),
            req_id: 0,
        });
        let effect = effects
            .iter()
            .find(|e| matches!(e, Effect::PreviewSettings { .. }))
            .unwrap();
        let initial = form(src, ConfigScope::Project, &[], Some(&Config::default())).unwrap();
        let preview = effect.decode_response(serde_json::json!(initial));
        for width in [60, 80, 120] {
            let screen =
                assert_exact_grid_geometry(&mut app, width, 24, &TuiTheme::plain_unicode());
            for word in ["Base branch", "Inherited", "Collect metrics", "Enter edit"] {
                assert!(screen.contains(word), "{word}\n{screen}");
            }
            assert!(!screen.contains("# private"));
        }
        press_code(&mut app, KeyCode::Enter);
        typed(&mut app, "trunk");
        let effects = press_code(&mut app, KeyCode::Enter);
        assert!(matches!(
            effects.as_slice(),
            [Effect::PreviewSettings {
                scope: SettingsScope::Project,
                ..
            }]
        ));
        app.apply_news(preview);
        let local = |a: &TuiApp| a.project_config.fields.form.clone().unwrap().values;
        assert_eq!(local(&app)["project"]["base"], "trunk");
        assert!(app
            .project_config
            .fields
            .selected()
            .unwrap()
            .effective
            .is_none());
        press_code(&mut app, KeyCode::Down);
        press_code(&mut app, KeyCode::Enter);
        press_code(&mut app, KeyCode::Right);
        press_code(&mut app, KeyCode::Enter);
        assert_eq!(local(&app)["defaults"]["ask"], "always");
        press_code(&mut app, KeyCode::Char('x'));
        assert!(local(&app).get("defaults").is_none());
        typed(&mut app, "/metrics.enabled");
        press_code(&mut app, KeyCode::Enter);
        press_code(&mut app, KeyCode::Char(' '));
        assert_eq!(local(&app)["metrics"]["enabled"], false);
        typed(&mut app, "/limits.visits");
        press_code(&mut app, KeyCode::Enter);
        press_code(&mut app, KeyCode::Enter);
        typed(&mut app, "bad");
        assert!(press_code(&mut app, KeyCode::Enter).is_empty());
        assert!(app.editing_settings);
        assert!(app.project_config.fields.error.is_some());
        assert!(local(&app).get("limits").is_none());
        press_code(&mut app, KeyCode::Esc);
        press_code(&mut app, KeyCode::Char('y'));
        assert!(
            assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_unicode())
                .contains("# private")
        );
        press_code(&mut app, KeyCode::Char('y'));
        press_code(&mut app, KeyCode::Tab);
        assert_eq!(app.settings_scope, SettingsScope::Organization);
        assert!(press_code(&mut app, KeyCode::Enter).is_empty());
        assert!(!app.editing_settings);
        press_code(&mut app, KeyCode::Tab);
        assert_eq!(app.settings_scope, SettingsScope::Person);
        assert!(!app.person_config.dirty);
        press_code(&mut app, KeyCode::Tab);
        let effects = press_code(&mut app, KeyCode::Char('w'));
        let [Effect::CheckConfig {
            scope,
            source,
            expected_revision,
        }] = &effects[..]
        else {
            panic!("{effects:?}")
        };
        assert_eq!(*scope, SettingsScope::Project);
        assert_eq!(expected_revision.as_deref(), Some("rev"));
        assert!(source.contains("# private") && source.contains("trunk"));
    }

    #[test]
    fn settings_create_runner_command_and_extend_command_shorthand() {
        let mut app = seeded_app();
        app.connected_role = Some(yunta_protocol::methods::Role::Admin);
        app.screen = ScreenId::Settings;
        app.settings_scope = SettingsScope::Project;
        app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: "version: 1\ncommands:\n  test: cargo test\n".into(),
            revision: Some("rev".into()),
            req_id: 0,
        });
        for (shortcut, name, value) in [('+', "writer", "codex"), ('c', "lint", "cargo clippy")] {
            press_code(&mut app, KeyCode::Char(shortcut));
            typed(&mut app, name);
            press_code(&mut app, KeyCode::Enter);
            typed(&mut app, value);
            let effects = press_code(&mut app, KeyCode::Enter);
            assert!(
                matches!(effects.as_slice(), [Effect::PreviewSettings { .. }]),
                "{:?}",
                app.project_config.fields.error
            );
        }
        press_code(&mut app, KeyCode::Home);
        let named = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(
            named
                .lines()
                .any(|line| line.contains("Model") && line.contains("Automatic")),
            "{named}"
        );
        let path = ["commands", "test", "repeatable"];
        for _ in 0..30 {
            if app.project_config.fields.selected().unwrap().path == path {
                break;
            }
            press_code(&mut app, KeyCode::Down);
        }
        assert_eq!(app.project_config.fields.selected().unwrap().path, path);
        press_code(&mut app, KeyCode::Enter);
        press_code(&mut app, KeyCode::Right);
        press_code(&mut app, KeyCode::Enter);
        let values = &app.project_config.fields.form.as_ref().unwrap().values;
        assert_eq!(values["runners"]["writer"]["provider"], "codex");
        assert_eq!(values["commands"]["lint"]["cmd"], "cargo clippy");
        assert_eq!(values["commands"]["test"]["cmd"], "cargo test");
        assert_eq!(values["commands"]["test"]["repeatable"], true);
        let draft = app.project_config.source.clone();
        app.connected_role = Some(yunta_protocol::methods::Role::Viewer);
        for c in ['+', 'a', 'c', 'x', 'w'] {
            assert!(press_code(&mut app, KeyCode::Char(c)).is_empty());
        }
        assert_eq!(app.project_config.source, draft);
        assert!(!app.editing_settings);
    }

    /// Bulk and per-step choices bind exact editable paths. The launch cannot
    /// race the new check and preserves the other request fields.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/intent.rs`
    #[test]
    fn one_run_picker_maps_eligible_paths_only_and_rechecks_before_launch() {
        use yunta_protocol::methods::{PreflightMode, Role};
        use yunta_protocol::views::{
            ExecutionPlan, ExecutionRunner, ExecutionStep, LaunchIssueView, PreflightReport,
            WorkflowPlace, WorkflowSummaryView,
        };
        let mut app = seeded_app();
        app.connected_role = Some(Role::Admin);
        app.workflows = ["ticket", "other"]
            .into_iter()
            .map(|name| WorkflowSummaryView {
                has_agents: true,
                inputs: Vec::new(),
                name: name.into(),
                description: String::new(),
                place: WorkflowPlace::Project,
                node_count: 3,
            })
            .collect();
        app.start_form.request = "fix this".into();
        press_code(&mut app, KeyCode::Char('s'));
        let mut report = PreflightReport {
            outline: Default::default(),
            workflow: "ticket".into(),
            mode: PreflightMode::Readiness,
            base_sha: "abcd".into(),
            target: None,
            warnings: vec![],
            issues: vec![],
            inputs: vec![],
            project_initialized: true,
            execution: ExecutionPlan {
                steps: ["fix/work", "fix/test", "review"]
                    .into_iter()
                    .map(|p| ExecutionStep {
                        replaces: Vec::new(),
                        path: p.into(),
                        runners: vec!["writer".into()],
                        locked: (p == "review").then(|| "Fixed reviewers".into()),
                    })
                    .collect(),
                choices: ["spare", "denied", "writer"]
                    .into_iter()
                    .map(|name| ExecutionRunner {
                        provider_name: "Codex".into(),
                        name: name.into(),
                        provider: "codex".into(),
                        model: Some("fast".into()),
                        effort: None,
                        fallback: vec!["other".into()],
                        blocked: (name == "denied").then(|| LaunchIssueView {
                            code: "policy".into(),
                            message: "Policy restriction".into(),
                            fix: String::new(),
                        }),
                        warning: None,
                    })
                    .collect(),
                truncated: true,
            },
        };
        let load = |a: &mut TuiApp, r: PreflightReport| {
            a.apply_news(News::PreflightLoaded {
                request_id: a.start_form.preflight_seq,
                report: r,
            });
        };
        load(&mut app, report.clone());
        let screen = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(screen.contains("[p] Runners"), "{screen}");
        press_code(&mut app, KeyCode::Char('p'));
        press_code(&mut app, KeyCode::Right);
        for width in [60, 80, 120] {
            let screen =
                assert_exact_grid_geometry(&mut app, width, 24, &TuiTheme::plain_unicode());
            for needle in [
                "Partial plan",
                "Credits unknown",
                "spare",
                "fast",
                "fallback",
                "fixed",
            ] {
                assert!(screen.contains(needle), "{needle}\n{screen}");
            }
        }
        assert!(press_code(&mut app, KeyCode::Enter).is_empty());
        press_code(&mut app, KeyCode::Down);
        press_code(&mut app, KeyCode::Right);
        assert!(press_code(&mut app, KeyCode::Enter).is_empty());
        press_code(&mut app, KeyCode::End);
        press_code(&mut app, KeyCode::Left);
        assert!(press_code(&mut app, KeyCode::Enter).is_empty());
        assert!(app.start_form.runners.is_empty());
        press_code(&mut app, KeyCode::Esc);
        report.execution.truncated = false;
        load(&mut app, report.clone());
        press_code(&mut app, KeyCode::Char('p'));
        press_code(&mut app, KeyCode::Right);
        let effects = press_code(&mut app, KeyCode::Enter);
        let [Effect::RunPreflight { run, .. }] = &effects[..] else {
            panic!("{effects:?}")
        };
        assert_eq!(
            serde_json::json!(run.runners),
            serde_json::json!({"fix/work":"spare","fix/test":"spare"})
        );
        assert!(!app.start_offered());
        assert!(press_code(&mut app, KeyCode::Enter)
            .iter()
            .all(|e| !matches!(e, Effect::StartRun { .. })));
        load(&mut app, report.clone());
        press_code(&mut app, KeyCode::Char('p'));
        press_code(&mut app, KeyCode::Down);
        let effects = press_code(&mut app, KeyCode::Enter);
        let [Effect::RunPreflight { run, .. }] = &effects[..] else {
            panic!("{effects:?}")
        };
        assert_eq!(
            serde_json::json!(run.runners),
            serde_json::json!({"fix/test":"spare"})
        );
        assert_eq!(run.request.as_deref(), Some("fix this"));
        load(&mut app, report.clone());
        for key in ['C', 'P'] {
            press_code(&mut app, KeyCode::Char(key));
            let returned = press_code(&mut app, KeyCode::Esc);
            assert_eq!(app.screen, ScreenId::StartForm);
            assert!(returned
                .iter()
                .any(|e| matches!(e,Effect::RunPreflight{run:checked,..} if checked==run)));
            assert!(!app.start_offered());
            load(&mut app, report.clone());
        }
        let mut other = app.clone();
        press_code(&mut other, KeyCode::Down);
        assert!(other.start_form.runners.is_empty());
        let start = press_code(&mut app, KeyCode::Enter);
        assert!(
            matches!(&start[..],[Effect::StartRun{run:submitted,..}] if submitted==run),
            "{start:?}"
        );
    }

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

    /// An urgent arrival cannot change the target under the keyboard cursor.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/runs.rs`
    #[test]
    fn inbox_tracks_a_decision_across_reorder_filter_and_role_changes() {
        use yunta_domain::id::{DecisionId, NodePath, Timestamp};
        use yunta_protocol::methods::Role;
        let theme = TuiTheme::plain_unicode();
        let mut app = TuiApp::new();
        app.apply_news(News::ConnectedRole(Some(Role::Admin)));
        let mut runs = seeded_app().runs;
        let mut second = runs[0].decisions[0].clone();
        second.id = DecisionId::from_parts(1_800_000_000_000, 42);
        second.node = NodePath::parse("publish").unwrap();
        runs[0].decisions.push(second.clone());
        runs[0].request = Some("修復 🎉".repeat(50));
        app.apply_news(News::RunsLoaded(runs.clone()));
        let initial = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            initial.contains("Inbox") && initial.contains("Needs you: 2"),
            "{initial}"
        );
        assert!(initial.contains("Paused or stopped"));
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        runs[0].decisions[1].expires_at = Some(Timestamp::from_millis(100));
        runs[0].revision += 1;
        app.apply_news(News::RunsLoaded(runs));
        let selected = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(
            matches!(selected.effects.as_slice(), [Effect::GetDecision { decision_id, .. }] if decision_id == &second.id)
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('/')), false);
        app.handle_paste("publish");
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let filtered = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            filtered.contains("publish") && !filtered.contains("approve-plan"),
            "{filtered}"
        );
        app.apply_news(News::ConnectedRole(Some(Role::Viewer)));
        let view = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            view.contains("Read only") && view.contains("Nothing needs your action"),
            "{view}"
        );
    }

    /// Selecting a file follows its actual line, including when an earlier file fills the pane.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/plan_review.rs`, `crates/tui/src/plan_review_state.rs`
    #[test]
    fn review_files_proof_and_confirmation_keep_the_queue_context() {
        let mut app = seeded_app();
        app.screen = ScreenId::Inbox;
        let mut review = app.plan_review.take().unwrap();
        let task = &mut review.decision.plan.as_mut().unwrap().tasks[0];
        let mut second = task.changes[0].clone();
        task.changes[0].code = Some("line of code\n".repeat(70));
        second.at = "src/other.rs".into();
        second.code = Some("fn selected_file() {}".into());
        task.changes = vec![task.changes[0].clone(), second];
        let key = |c| KeyEvent::plain(KeyCode::Char(c));
        let esc = KeyEvent::plain(KeyCode::Esc);
        let enter = KeyEvent::plain(KeyCode::Enter);
        app.handle_key(key('/'), false);
        app.handle_paste("fragua");
        app.handle_key(enter, false);
        app.handle_key(enter, false);
        app.apply_news(News::DecisionLoaded {
            decision: review.decision,
            revision: Some(4),
        });
        assert_eq!(app.screen, ScreenId::PlanReview);
        for c in ['w', 'w'] {
            app.handle_key(key(c), false);
        }
        for (width, height) in [(60, 24), (120, 35)] {
            let text =
                assert_exact_grid_geometry(&mut app, width, height, &TuiTheme::plain_unicode());
            assert!(
                text.contains("fn selected_file") && text.contains("Line 1  src/other.rs"),
                "{text}"
            );
        }
        let old_cursor = app.plan_review.as_ref().unwrap().target_cursor;
        app.handle_key(key('p'), false);
        app.handle_key(key('w'), false);
        let pr = app.plan_review.as_ref().unwrap();
        assert!(
            pr.show_proof
                && matches!(
                    pr.note_targets()[pr.target_cursor].part,
                    Part::ProofFile { .. }
                )
        );
        app.handle_key(key('p'), false);
        assert_eq!(app.plan_review.as_ref().unwrap().target_cursor, old_cursor);
        let action = app.handle_key(key('a'), false);
        assert!(action.effects.is_empty());
        assert!(app.plan_review.as_ref().unwrap().confirm.is_some());
        app.handle_key(esc, false);
        app.handle_key(esc, false);
        assert_eq!(app.screen, ScreenId::Inbox);
        assert_eq!(app.run_filter.as_str(), "fragua");
        assert_eq!(app.inbox().rows.len(), 1);
    }

    /// A practice preview has no effects until a focused local operator confirms.
    /// Reached by: `crates/tui/src/runtime.rs`, `crates/tui/src/state.rs`, `crates/cli/src/lib.rs`
    #[test]
    fn local_first_run_rechecks_focus_role_connection_and_repeat() {
        use yunta_protocol::methods::Role;
        let mut app = seeded_app();
        app.screen = ScreenId::Inbox;
        app.practice = Some("/tmp/preview".into());
        let g = KeyEvent::plain(KeyCode::Char('g'));
        let enter = KeyEvent::plain(KeyCode::Enter);
        assert!(app.handle_key(g, false).foreground.is_none());
        assert!(app.practice_prompt);
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(text.contains("/tmp/preview") && text.contains("Create and run"));
        assert!(app.handle_key(enter, true).foreground.is_none());
        app.terminal_focused = false;
        assert!(app.handle_key(enter, false).foreground.is_none());
        app.terminal_focused = true;
        app.connected_role = Some(Role::Viewer);
        assert!(app.handle_key(enter, false).foreground.is_none());
        app.connected_role = Some(Role::Admin);
        app.connection.resyncing = true;
        assert!(app.handle_key(enter, false).foreground.is_none());
        app.connection.resyncing = false;
        assert!(matches!(
            app.handle_key(enter, false).foreground,
            Some(state::Foreground::StartPractice)
        ));
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        app.target_label = "remote".into();
        app.handle_key(g, false);
        assert!(!app.practice_prompt);
    }

    /// Editing a search and cancelling it restores focus. Delayed reads stay in the background.
    /// Reached by: `crates/tui/src/inbox.rs`, `crates/tui/src/state.rs`
    #[test]
    fn inbox_undo_restores_the_case_and_ignores_a_late_review() {
        let mut app = seeded_app();
        app.screen = ScreenId::Inbox;
        let decision = app.plan_review.take().unwrap().decision;
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        let selected = app.inbox_selection.clone();
        app.apply_news(News::DecisionLoaded {
            decision,
            revision: Some(4),
        });
        assert_eq!(app.screen, ScreenId::Inbox);
        app.handle_key(KeyEvent::plain(KeyCode::Char('/')), false);
        app.handle_paste("no-such-workflow");
        assert!(app.inbox().rows.is_empty());
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert_eq!(app.inbox_selection, selected);
    }

    /// A filter can combine fields, but one term cannot span unrelated values.
    /// Reached by: `crates/tui/src/intent.rs`, `crates/tui/src/inbox.rs`, `crates/tui/src/state.rs`
    #[test]
    fn inbox_and_work_filter_each_word_within_a_field() {
        let mut app = seeded_app();
        app.runs[0].workflow = "gated".into();
        app.runs[0].target = Some(billing_target());
        app.runs[1].workflow = "deploy".into();
        app.runs[1].request = Some("Investigate".into());
        app.runs[1].project = Some("default".into());
        for query in ["gated", "gated billing", "!deploy billing"] {
            app.run_filter.set(query);
            let inbox = app.inbox();
            assert_eq!(inbox.rows.len(), 1, "{query}");
            assert_eq!(inbox.rows[0].run.workflow, "gated");
            let work = app.visible_runs();
            assert_eq!(work.len(), 1, "{query}");
            assert_eq!(work[0].workflow, "gated");
        }
    }

    fn billing_target() -> yunta_protocol::views::RunTargetView {
        yunta_protocol::views::RunTargetView {
            project_id: "api".into(),
            repository_id: yunta_domain::id::ProjectId::example(),
            repository: Some("acme/api".into()),
            workspace: Some("billing".into()),
            work_item: Some("PAY-42".into()),
            read_mode: Some(yunta_domain::config::ReadMode::PrivateHome),
            read_paths: vec!["docs/**".into()],
            knowledge_sources: vec!["handbook".into()],
            writable_paths: vec!["src/**".into()],
            dynamic_scope: false,
            protected_paths: vec![".yunta".into(), "secrets/**".into()],
            delivery_conditions: vec!["guard:check".into(), "gate:review (always)".into()],
            changed_paths: vec!["src/invoice.rs".into()],
            rejected_paths: vec!["secrets/key.pem".into()],
        }
    }

    #[test]
    fn run_target_is_searchable_and_shows_scope_and_audited_paths_at_small_sizes() {
        let mut app = seeded_app();
        let target = billing_target();
        let run = app.runs.first_mut().unwrap();
        run.target = Some(target);
        app.active_run = Some(run.clone());
        app.screen = ScreenId::Inbox;
        for query in ["billing", "acme/api", "PAY-42"] {
            app.run_filter.set(query);
            assert_eq!(app.visible_runs().len(), 1);
            assert_eq!(app.inbox().rows.len(), 1);
            let text = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_ascii());
            assert!(
                text.contains("billing/api") && text.contains("approve-plan"),
                "{text}"
            );
        }
        app.screen = ScreenId::PlanReview;
        let review = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(
            review.contains("billing/api") && review.contains("PAY-42"),
            "{review}"
        );
        app.screen = ScreenId::RunMap;
        app.run_detail_tab = RunDetailTab::Receipt;
        for theme in [TuiTheme::plain_ascii(), TuiTheme::plain_unicode()] {
            let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
            assert!(text.contains("billing / api (acme/api) [PAY-42]"), "{text}");
            assert!(text.contains("Read context: docs/**"), "{text}");
            assert!(text.contains("Write scope: src/**"), "{text}");
            assert!(text.contains("Protected: .yunta, secrets/**"), "{text}");
            assert!(text.contains("Delivery: guard:check"), "{text}");
            assert!(text.contains("not delivered"), "{text}");
            assert!(text.contains("src/invoice.rs"), "{text}");
            assert!(text.contains("secrets/key.pem"), "{text}");
        }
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

            // Inbox
            app.handle_key(KeyEvent::plain(KeyCode::Char('t')), false);
            let inbox_txt = assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            assert!(inbox_txt.contains("Needs you"));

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
            ScreenId::Inbox,
            ScreenId::StartForm,
            ScreenId::RunMap,
            ScreenId::LiveSession,
            ScreenId::PlanReview,
            ScreenId::Health,
            ScreenId::Knowledge,
            ScreenId::Packs,
            ScreenId::Providers,
            ScreenId::Daemon,
            ScreenId::Migrations,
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
    fn inbox_permission_loss_disarms_a_review_even_at_the_same_revision() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        assert!(app.plan_review.as_ref().unwrap().confirm.is_some());
        let mut snapshot = app.runs.clone();
        snapshot[0].decisions[0].can_resolve = Some(false);
        app.apply_news(News::RunsLoaded(snapshot));
        assert!(app.plan_review.as_ref().unwrap().confirm.is_none());
        let view = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(view.contains("Read only"), "{view}");
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        assert!(app
            .handle_key(KeyEvent::plain(KeyCode::Enter), false)
            .effects
            .is_empty());
        app.screen = ScreenId::Inbox;
        let inbox = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(inbox.contains("Nothing needs your action"), "{inbox}");
        app.screen = ScreenId::Runs;
        let work = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(
            work.contains("Read only") && !work.contains("Needs you"),
            "{work}"
        );
    }

    #[test]
    fn failure_inbox_distinguishes_an_automatic_retry_a_decision_and_a_deliberate_stop() {
        use yunta_domain::event::{DecisionKind, FailureKind, RunStatus, StopReason};
        use yunta_domain::id::Timestamp;
        use yunta_protocol::views::NodeFailureView;
        let theme = TuiTheme::plain_unicode();
        let mut app = seeded_app();
        app.screen = ScreenId::Inbox;
        let mut run = app.runs[0].clone();
        let mut decision = run.decisions.remove(0);
        decision.kind = DecisionKind::Failure;
        run.status = RunStatus::Running;
        run.failures.push(NodeFailureView {
            node: decision.node.clone(),
            visit: 1,
            at: Timestamp::from_millis(0),
            retry_at: Some(Timestamp::from_millis(1234)),
            kind: FailureKind::Command,
            exit_code: Some(7),
        });
        app.apply_news(News::RunsLoaded(vec![run.clone()]));
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("In progress") && text.contains("Nothing needs your action"),
            "{text}"
        );
        assert!(text.contains("Retry scheduled after 1234 ms"), "{text}");
        run.status = RunStatus::Waiting;
        run.revision += 1;
        let mut last = run.failures[0].clone();
        last.visit = 2;
        last.retry_at = None;
        run.failures.push(last);
        run.decisions.push(decision);
        app.apply_news(News::RunsLoaded(vec![run.clone(), run.clone()]));
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("Needs you: 1") && text.contains("Attempt 2 failed  Exit 7"),
            "{text}"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        let mut review = app.plan_review.as_ref().unwrap().decision.clone();
        review.kind = DecisionKind::Failure;
        app.apply_news(News::DecisionLoaded {
            decision: review,
            revision: Some(run.revision),
        });
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("Failure review")
                && text.contains("Attempt 1 failed")
                && text.contains("Attempt 2 failed"),
            "{text}"
        );
        let detail = assert_exact_grid_geometry(&mut app, 110, 44, &theme);
        assert!(
            detail.contains(&format!(".yunta/workflows/{}.yaml", run.workflow)),
            "{detail}"
        );
        run.revision += 1;
        run.status = RunStatus::Stopped;
        run.stop_reason = Some(StopReason::Person);
        run.decisions[0].open = false;
        app.screen = ScreenId::Inbox;
        app.apply_news(News::RunsLoaded(vec![run.clone()]));
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("Nothing needs your action") && text.contains("1 stopped"),
            "{text}"
        );
        run.revision += 1;
        run.stop_reason = Some(StopReason::EngineFault {
            fault_id: "f1".into(),
        });
        app.apply_news(News::RunUpdated(run));
        assert_eq!(app.inbox().needs_you, 1);
    }

    #[test]
    fn correction_previews_the_stopped_workflow_and_does_not_reuse_an_unrelated_start_draft() {
        use yunta_domain::event::{RunStatus, StopReason};
        use yunta_protocol::views::PreflightReport;
        let mut app = seeded_app();
        app.on_focus(true);
        app.screen = ScreenId::RunMap;
        app.start_form.request = "Another task".into();
        let stop = app.handle_key(KeyEvent::plain(KeyCode::Char('x')), false);
        assert!(stop.effects.is_empty());
        assert!(app.lifecycle_confirm.is_some());
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(app.lifecycle_confirm.is_none());
        let mut stopped = app.active_run.as_ref().unwrap().clone();
        stopped.status = RunStatus::Stopped;
        stopped.stop_reason = Some(StopReason::Person);
        stopped.project = Some("api".into());
        stopped.target = Some(billing_target());
        stopped.decisions.clear();
        stopped.revision += 1;
        app.apply_news(News::RunUpdated(stopped.clone()));
        for cancel in [true, false] {
            let preview = app.handle_key(KeyEvent::plain(KeyCode::Char('C')), false);
            assert_eq!(app.screen, ScreenId::StartForm);
            assert_ne!(app.start_form.request.as_str(), "Another task");
            let request_id = preview
                .effects
                .iter()
                .find_map(|e| match e {
                    Effect::RunPreflight {
                        request_id, run, ..
                    } if run.workflow == stopped.workflow => {
                        assert_eq!(run.project.as_deref(), Some("api"));
                        assert_eq!(run.workspace.as_deref(), Some("billing"));
                        assert!(run.work_item.is_none());
                        Some(*request_id)
                    }
                    _ => None,
                })
                .unwrap();
            let mut target = billing_target();
            target.work_item = None;
            app.apply_news(News::PreflightLoaded {
                request_id,
                report: PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    mode: yunta_protocol::methods::PreflightMode::Readiness,
                    target: Some(target),
                    workflow: stopped.workflow.clone(),
                    base_sha: "abc123".into(),
                    warnings: vec![],
                    issues: vec![],
                    project_initialized: true,
                    inputs: vec![],
                },
            });
            let text = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
            assert!(
                text.contains("Correct") && text.contains(stopped.id.as_str()),
                "{text}"
            );
            if cancel {
                app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
                assert_eq!(app.screen, ScreenId::RunMap);
                assert_eq!(app.start_form.request.as_str(), "Another task");
            } else {
                let start = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
                assert_eq!(start.effects.len(), 1);
                let params = start.effects[0].to_rpc_params();
                assert_eq!(params["corrects"], stopped.id.as_str());
                assert_eq!(params["project"], "api");
                assert_eq!(params["workspace"], "billing");
                assert!(params.get("work_item").is_none());
            }
        }
    }

    #[test]
    fn moving_between_open_decisions_keeps_private_notes_at_the_original_passage() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let first = app.plan_review.as_ref().unwrap().decision.clone();
        let mut second = first.clone();
        second.id = yunta_domain::id::DecisionId::from_parts(1_800_000_000_000, 42);
        let mut other = app.runs[0].decisions[0].clone();
        other.id = second.id.clone();
        app.runs[0].decisions.push(other);
        app.handle_key(KeyEvent::plain(KeyCode::Char('n')), false);
        app.handle_paste("Private first draft");
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        for (decision, expected) in [(second, ""), (first, "Private first draft")] {
            app.pending_open_decision = Some(decision.id.clone());
            app.apply_news(News::DecisionLoaded {
                decision,
                revision: Some(4),
            });
            app.handle_key(KeyEvent::plain(KeyCode::Char('n')), false);
            let note = app
                .plan_review
                .as_ref()
                .unwrap()
                .note_draft
                .as_ref()
                .unwrap();
            assert_eq!(note.buffer.as_str(), expected);
            app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        }
    }

    /// Loading an open review records its first place only for someone who can answer.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/inbox.rs`
    #[test]
    fn opening_a_review_marks_the_first_place_only_for_an_eligible_reviewer() {
        use yunta_protocol::methods::Role;

        for (role, open, expected) in [
            (Role::Approver, true, 1),
            (Role::Viewer, true, 0),
            (Role::Approver, false, 0),
        ] {
            let mut app = seeded_app();
            app.apply_news(News::ConnectedRole(Some(role)));
            let mut review = app.plan_review.take().unwrap();
            review.decision.open = open;
            app.screen = ScreenId::PlanReview;
            let effects = app.apply_news(News::DecisionLoaded {
                decision: review.decision,
                revision: Some(review.review_rev),
            });
            let marks = effects
                .iter()
                .filter(|effect| matches!(effect, Effect::MarkDecisionOpened { .. }))
                .count();
            assert_eq!(marks, expected, "{role:?}, open={open}");
        }
    }

    #[test]
    fn review_retains_feedback_per_option_and_disarms_on_permission_loss() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        app.handle_key(KeyEvent::plain(KeyCode::Char('2')), false);
        app.handle_paste("Please test the limit");
        app.apply_news(News::ConnectedRole(Some(
            yunta_protocol::methods::Role::Viewer,
        )));
        assert!(app.plan_review.as_ref().unwrap().confirm.is_none());
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        assert!(app
            .handle_key(KeyEvent::plain(KeyCode::Enter), false)
            .effects
            .is_empty());
        let text = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(text.contains("Read only"), "{text}");
        app.apply_news(News::ConnectedRole(Some(
            yunta_protocol::methods::Role::Approver,
        )));
        let review = app.plan_review.as_ref().unwrap();
        app.apply_news(News::DecisionLoaded {
            decision: review.decision.clone(),
            revision: Some(review.review_rev + 1),
        });
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        assert!(
            !render_app_to_text(&mut app, 80, 24, &TuiTheme::plain_unicode())
                .contains("Please test")
        );
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('2')), false);
        let text = render_app_to_text(&mut app, 80, 24, &TuiTheme::plain_unicode());
        assert!(text.contains("Please test the limit"), "{text}");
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
            window: None,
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
                cost_basis: None,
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
                ScreenId::Inbox,
                ScreenId::StartForm,
                ScreenId::RunMap,
                ScreenId::PlanReview,
                ScreenId::Health,
                ScreenId::Knowledge,
                ScreenId::Packs,
                ScreenId::Providers,
                ScreenId::Daemon,
                ScreenId::Migrations,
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

        // A stop that is no fault must NOT inflate `refusals & faults` buckets,
        // and non-zero policy_refusals audit counts must suppress misleading all-zero buckets.
        app.runs[0].stop_reason = Some(yunta_domain::event::StopReason::Person);
        let rows_quota = app.health_metric_rows();
        let fault_row_q = rows_quota
            .iter()
            .find(|r| r.name == "refusals & faults")
            .expect("refusals & faults row");
        assert_eq!(fault_row_q.buckets[0], Some(0.0));
        app.health.summary = Some(yunta_domain::metrics::MetricsSummaryView {
            window: None,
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
                has_agents: true,
                inputs: Vec::new(),
                name: "second-wf".into(),
                description: "Second".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                node_count: 1,
            });
        app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        assert_eq!(app.start_workflow(), Some("second-wf"));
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
            req_id: app.project_config.latest_req_id,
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
            scope: None,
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
                .any(|e| matches!(e, Effect::GetDecision { .. }))
                || app2.plan_review.as_ref().unwrap().read_owed,
            "late older NoteSaved after None must read the decision again, now or once the read in flight lands"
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

    #[test]
    fn start_form_preflight_blocks_submit_preserves_i_edit_and_completes_admin_init_at_all_sizes() {
        use yunta_protocol::methods::Role;
        use yunta_protocol::views::{
            PreflightIssue, PreflightIssueKind, PreflightReport, ProjectInitView, RemediationAction,
        };

        let uni = TuiTheme::plain_unicode();
        let asc = TuiTheme::plain_ascii();

        for (cols, rows) in [(60_u16, 24_u16), (80_u16, 24_u16), (120_u16, 35_u16)] {
            let mut app = seeded_app();
            app.connected_role = Some(Role::Admin);
            app.on_focus(true);
            app.on_resize(cols, rows);

            // Opening StartForm automatically dispatches `RunPreflight`.
            let open_out = app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
            assert_eq!(app.screen, ScreenId::StartForm);
            let open_req_id = open_out
                .effects
                .iter()
                .find_map(|e| match e {
                    Effect::RunPreflight { request_id, run } if run.workflow == "fragua" => {
                        Some(*request_id)
                    }
                    _ => None,
                })
                .expect("opening StartForm must dispatch RunPreflight");

            // Deliver `ProjectNotInitialized` preflight failure -> Admin auto-fetches `PreviewProjectInit`.
            let pre_follow = app.apply_news(News::PreflightLoaded {
                request_id: open_req_id,
                report: PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    target: None,
                    workflow: "fragua".into(),
                    base_sha: "abc1234".into(),
                    mode: yunta_protocol::methods::PreflightMode::Readiness,
                    warnings: Vec::new(),
                    issues: vec![PreflightIssue {
                        kind: PreflightIssueKind::ProjectNotInitialized,
                        message: "repository is not initialized (missing .yunta/config.yaml)"
                            .into(),
                        fix: "run yunta init".into(),
                        remediation: Some(RemediationAction::InitProject),
                    }],
                    project_initialized: false,
                    inputs: Vec::new(),
                },
            });
            assert!(pre_follow
                .iter()
                .any(|e| matches!(e, Effect::PreviewProjectInit)));

            let init_view = ProjectInitView {
                ok: true,
                dry_run: true,
                wrote_config: false,
                project_root: "/tmp/demo".into(),
                primary_provider: "claude".into(),
                secondary_provider: Some("codex".into()),
                detected_providers: vec!["claude".into(), "codex".into()],
                test_command: "cargo test".into(),
                read_allow: vec![".".into()],
                config_yaml: "version: 1\nrunners:\n  builder:\n    provider: claude\ncommands:\n  test: cargo test\n".into(),
                starter_pack: None,
                detail: None,
            };
            let _ = app.apply_news(News::ProjectInitPreviewed(init_view.clone()));

            // Render at exact grid geometry (Unicode + ASCII), verify init preview visible.
            let blocked_txt = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
            assert!(
                blocked_txt.contains("claude") && blocked_txt.contains("cargo test"),
                "inline project init preview must show detected providers and test command at {cols}x{rows}:\n{blocked_txt}"
            );
            let asc_txt = assert_exact_grid_geometry(&mut app, cols, rows, &asc);
            assert!(
                asc_txt.is_ascii(),
                "StartForm ASCII mode leaked non-ASCII at {cols}x{rows}"
            );

            // Toggle collapsible YAML preview with `v` and scroll cleanly without clipping.
            app.handle_key(KeyEvent::plain(KeyCode::Char('v')), false);
            assert!(app.start_form.show_init_yaml);
            let yaml_txt = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
            assert!(
                yaml_txt.contains("version: 1") || yaml_txt.contains("runners:"),
                "toggling v must reveal config_yaml preview at {cols}x{rows}:\n{yaml_txt}"
            );
            app.handle_key(KeyEvent::plain(KeyCode::Char('J')), false);
            assert_exact_grid_geometry(&mut app, cols, rows, &uni);

            // Pressing `Enter` while preflight.ok == false (even with empty request!) MUST block `StartRun`.
            assert!(app.start_form.request.is_empty());
            let blocked_enter = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert!(
                !blocked_enter
                    .effects
                    .iter()
                    .any(|e| matches!(e, Effect::StartRun { .. })),
                "Enter must never dispatch StartRun when preflight.ok is false"
            );
            assert!(app.notice.as_deref().is_some_and(|n| n.contains("Press I")));

            // Lowercase `i` MUST still edit request, and typing uppercase `I`/`C`/`M` types text instead of chords!
            app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
            assert!(app.start_form.typing());
            for ch in "ICMP".chars() {
                let typed = app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
                assert!(typed.effects.is_empty());
                assert_eq!(app.screen, ScreenId::StartForm);
                assert!(app.lifecycle_confirm.is_none());
            }
            let committed = app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
            assert!(!app.start_form.typing());
            assert_eq!(app.start_form.request, "ICMP");
            let asked_again = committed
                .effects
                .iter()
                .find_map(|e| match e {
                    Effect::RunPreflight { request_id, run }
                        if run.request.as_deref() == Some("ICMP") =>
                    {
                        Some(*request_id)
                    }
                    _ => None,
                })
                .expect("leaving the request field asks with its text");
            let _ = app.apply_news(News::PreflightLoaded {
                request_id: asked_again,
                report: PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    target: None,
                    workflow: "fragua".into(),
                    base_sha: "abc1234".into(),
                    mode: yunta_protocol::methods::PreflightMode::Readiness,
                    warnings: Vec::new(),
                    issues: vec![PreflightIssue {
                        kind: PreflightIssueKind::ProjectNotInitialized,
                        message: "repository is not initialized (missing .yunta/config.yaml)"
                            .into(),
                        fix: "run yunta init".into(),
                        remediation: Some(RemediationAction::InitProject),
                    }],
                    project_initialized: false,
                    inputs: Vec::new(),
                },
            });

            // Uppercase `I` arms 2-step init confirmation; Enter confirms `Effect::InitProject`.
            app.handle_key(KeyEvent::plain(KeyCode::Char('I')), false);
            assert!(app.lifecycle_confirm.is_some());
            let confirm_txt = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
            assert!(confirm_txt.contains("Initialize project config"));
            let init_out = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert!(init_out
                .effects
                .iter()
                .any(|e| matches!(e, Effect::InitProject { force: false })));

            // `ProjectInitialized` stays inside StartForm and immediately reloads config, workflows, migration plan, and preflight.
            let mut applied_view = init_view;
            applied_view.dry_run = false;
            applied_view.wrote_config = true;
            let after_init = app.apply_news(News::ProjectInitialized(applied_view));
            assert_eq!(app.screen, ScreenId::StartForm);
            assert!(after_init
                .iter()
                .any(|e| matches!(e, Effect::GetConfig { scope: Some(s), .. } if s == "project")));
            assert!(after_init
                .iter()
                .any(|e| matches!(e, Effect::ListWorkflows)));
            let post_init_req_id = after_init
                .iter()
                .find_map(|e| match e {
                    Effect::RunPreflight { request_id, run } if run.workflow == "fragua" => {
                        Some(*request_id)
                    }
                    _ => None,
                })
                .expect("ProjectInitialized must dispatch fresh RunPreflight");
            assert!(post_init_req_id > open_req_id);

            // Stale pre-init reply for the SAME workflow must be fenced out!
            let _ = app.apply_news(News::PreflightLoaded {
                request_id: open_req_id,
                report: PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    target: None,
                    workflow: "fragua".into(),
                    base_sha: "abc1234".into(),
                    mode: yunta_protocol::methods::PreflightMode::Readiness,
                    warnings: Vec::new(),
                    issues: Vec::new(),
                    project_initialized: false,
                    inputs: Vec::new(),
                },
            });
            assert!(
                app.start_form.preflight_loading && app.start_form.preflight.is_none(),
                "stale same-workflow preflight reply must be ignored"
            );

            // Post-init green preflight allows `Enter` to start the run immediately.
            let _ = app.apply_news(News::PreflightLoaded {
                request_id: post_init_req_id,
                report: PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    target: None,
                    workflow: "fragua".into(),
                    base_sha: "abc1234".into(),
                    mode: yunta_protocol::methods::PreflightMode::Readiness,
                    warnings: Vec::new(),
                    issues: Vec::new(),
                    project_initialized: true,
                    inputs: Vec::new(),
                },
            });
            let ready_txt = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
            assert!(
                ready_txt.contains("Status: ready for inputs"),
                "post-init green preflight must show ready status at {cols}x{rows}:\n{ready_txt}"
            );
            let keys = ready_txt.lines().last().unwrap();
            assert!(
                keys.contains("Enter start") && keys.contains("Esc back"),
                "{keys}"
            );
            let start_out = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert!(start_out
                .effects
                .iter()
                .any(|e| matches!(e, Effect::StartRun { run, .. } if run.workflow == "fragua")));
        }
    }

    #[test]
    fn start_form_and_settings_enforce_admin_rbac_and_typed_remediations() {
        use yunta_protocol::methods::Role;
        use yunta_protocol::views::{
            MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity,
            PendingMigrationView, PreflightIssue, PreflightIssueKind, PreflightReport,
            RemediationAction,
        };

        let uni = TuiTheme::plain_unicode();

        // Test unknown (`None`) and every non-Admin role (including `Worker` where derived Ord > Admin!) stay strictly fail-closed.
        for role_opt in [
            None,
            Some(Role::Viewer),
            Some(Role::Runner),
            Some(Role::Approver),
            Some(Role::Worker),
        ] {
            let mut app = seeded_app();
            app.connected_role = role_opt;
            assert!(
                !app.is_admin(),
                "{role_opt:?} must not have Admin privilege"
            );

            // 1. StartForm with ProjectNotInitialized: NO PreviewProjectInit, NO InitProject on `I`, `C` jumps to Settings.
            app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
            let req_id = app.start_form.preflight_seq;
            let follow = app.apply_news(News::PreflightLoaded {
                request_id: req_id,
                report: PreflightReport {
                    outline: Default::default(),
                    execution: Default::default(),
                    target: None,
                    workflow: "fragua".into(),
                    base_sha: "abc".into(),
                    mode: yunta_protocol::methods::PreflightMode::Readiness,
                    warnings: Vec::new(),
                    issues: vec![PreflightIssue {
                        kind: PreflightIssueKind::ProjectNotInitialized,
                        message: "repository is not initialized".into(),
                        fix: "run yunta init".into(),
                        remediation: Some(RemediationAction::InitProject),
                    }],
                    project_initialized: false,
                    inputs: Vec::new(),
                },
            });
            assert!(
                !follow
                    .iter()
                    .any(|e| matches!(e, Effect::PreviewProjectInit)),
                "{role_opt:?} must never invoke project.init preview"
            );
            let txt = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
            assert!(txt.contains("Ask a project Admin"));
            let init_attempt = app.handle_key(KeyEvent::plain(KeyCode::Char('I')), false);
            assert!(init_attempt.effects.is_empty());
            assert!(app.lifecycle_confirm.is_none());

            // Pressing `C` opens read-only Project Settings.
            app.handle_key(KeyEvent::plain(KeyCode::Char('C')), false);
            assert_eq!(app.screen, ScreenId::Settings);
            assert_eq!(app.settings_scope, SettingsScope::Project);
            let _ = app.apply_news(News::ConfigLoaded {
                scope: Some(SettingsScope::Project),
                source: String::new(),
                revision: None,
                req_id: app.project_config.latest_req_id,
            });
            // Non-Admin `e`, `i`, `w`, `I` all stay strictly read-only.
            for key in ['e', 'i', 'w', 'I'] {
                let out = app.handle_key(KeyEvent::plain(KeyCode::Char(key)), false);
                assert!(
                    !out.effects.iter().any(|e| matches!(
                        e,
                        Effect::SaveConfig { .. } | Effect::InitProject { .. }
                    )),
                    "{role_opt:?} pressing {key} on Settings must never emit write effect"
                );
                assert!(!app.editing_settings);
                assert!(app.take_pending_editor_request().is_none());
                assert!(app.lifecycle_confirm.is_none());
            }
            let set_txt = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
            assert!(set_txt.contains("Read-only"));

            // Non-Admin / None role cannot arm Migrations apply either.
            app.handle_key(KeyEvent::plain(KeyCode::Char('M')), false);
            let _ = app.apply_news(News::MigrationPlanLoaded(MigrationPlanView {
                ready: false,
                maintenance_mode: false,
                schema_version: 8,
                supported_schema_version: 8,
                projection_version: 1,
                supported_projection_version: 1,
                items: vec![PendingMigrationView {
                    id: "store.sqlite.schema".into(),
                    domain: MigrationDomain::StoreSchema,
                    severity: MigrationSeverity::Blocking,
                    risk: MigrationRisk::SchemaRepair,
                    target: "yunta.db".into(),
                    summary: "repair".into(),
                    preview: "ALTER TABLE".into(),
                    backup_path: None,
                    reversible: true,
                    expected_revision: None,
                }],
            }));
            app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
            assert!(
                app.migrations.confirm.is_none(),
                "{role_opt:?} must not arm migration apply"
            );
        }

        // 2. Admin Settings with empty Project config + advisory ConfigYaml migration diff + scrolling.
        let mut admin_app = seeded_app();
        admin_app.connected_role = Some(Role::Admin);
        admin_app.on_focus(true);
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('S')), false);
        let cfg_follow = admin_app.apply_news(News::ConfigLoaded {
            scope: Some(SettingsScope::Project),
            source: (1..=30)
                .map(|i| format!("key_{i}: value_{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            revision: None,
            req_id: admin_app.project_config.latest_req_id,
        });
        assert!(cfg_follow
            .iter()
            .any(|e| matches!(e, Effect::PreviewProjectInit)));
        let _ = admin_app.apply_news(News::MigrationPlanLoaded(MigrationPlanView {
            ready: true,
            maintenance_mode: false,
            schema_version: 7,
            supported_schema_version: 7,
            projection_version: 1,
            supported_projection_version: 1,
            items: vec![PendingMigrationView {
                id: "config.project.auto_models".into(),
                domain: MigrationDomain::ConfigYaml,
                severity: MigrationSeverity::Advisory,
                risk: MigrationRisk::UserFileEdit,
                target: ".yunta/config.yaml".into(),
                summary: "Migrate pinned starter models to provider auto default".into(),
                preview: "--- .yunta/config.yaml\n+++ .yunta/config.yaml\n@@ -2,3 +2,2 @@\n runners:\n-  model: claude-sonnet-4-6\n".into(),
                backup_path: None,
                reversible: true,
                expected_revision: Some("sha256-cfg-1".into()),
            }],
        }));
        let settings_top = assert_exact_grid_geometry(&mut admin_app, 60, 24, &uni);
        assert!(settings_top.contains("Advisory migration"));
        // Scrolling down with `G` reaches the bottom of the 30-line config cleanly without clipping!
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('G')), false);
        let settings_bot = assert_exact_grid_geometry(&mut admin_app, 60, 24, &uni);
        assert!(
            settings_bot.contains("key_30: value_30"),
            "Settings clamped scroll must reveal bottom lines at 60x24:\n{settings_bot}"
        );
        // Pressing `M` jumps directly to Migrations focused on the advisory item.
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('M')), false);
        assert_eq!(admin_app.screen, ScreenId::Migrations);
        assert_eq!(
            admin_app.migrations.selected_item().map(|i| i.id.as_str()),
            Some("config.project.auto_models")
        );

        // 3. Raced StartRunFailed surfaces typed CTAs (`config_invalid`, `project_not_initialized`, `migration_required`).
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        let _ = admin_app.apply_news(News::StartRunFailed(ProtocolError::new(
            ErrorCode::Invalid,
            Some("config_invalid"),
            "broken yaml",
        )));
        let raced_txt = assert_exact_grid_geometry(&mut admin_app, 80, 24, &uni);
        assert!(raced_txt.contains("[C] Open Project Settings"));
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('C')), false);
        assert_eq!(admin_app.screen, ScreenId::Settings);

        // Redacted server/machine `ConfigInvalid` with `remediation: None` MUST NOT fabricate bogus Settings CTA;
        // empty `InspectWorkflow` MUST NOT render `[e] Edit .yaml in $EDITOR`.
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        assert_eq!(admin_app.screen, ScreenId::StartForm);
        let seq_redacted = admin_app.start_form.preflight_seq;
        let _ = admin_app.apply_news(News::PreflightLoaded {
            request_id: seq_redacted,
            report: PreflightReport {
                outline: Default::default(),
                execution: Default::default(),
                target: None,
                workflow: "fragua".into(),
                base_sha: "abc".into(),
                mode: yunta_protocol::methods::PreflightMode::Readiness,
                warnings: Vec::new(),
                issues: vec![
                    PreflightIssue {
                        kind: PreflightIssueKind::ConfigInvalid {
                            scope: "server".into(),
                            path: "<redacted>".into(),
                            line: None,
                            column: None,
                        },
                        message: "server configuration is invalid".into(),
                        fix: "contact the server operator".into(),
                        remediation: None,
                    },
                    PreflightIssue {
                        kind: PreflightIssueKind::WorkflowNotFound {
                            workflow: String::new(),
                        },
                        message: "no workflow selected".into(),
                        fix: "add a workflow".into(),
                        remediation: Some(RemediationAction::InspectWorkflow {
                            workflow: String::new(),
                        }),
                    },
                ],
                project_initialized: true,
                inputs: Vec::new(),
            },
        });
        let redacted_txt = assert_exact_grid_geometry(&mut admin_app, 80, 24, &uni);
        assert!(
            !redacted_txt.contains("[C] Open server Settings"),
            "redacted server ConfigInvalid must not fabricate Settings CTA:\n{redacted_txt}"
        );
        assert!(
            !redacted_txt.contains("Edit .yaml"),
            "empty InspectWorkflow must not render Edit .yaml:\n{redacted_txt}"
        );
        // `C` still works consistently as a Settings shortcut (defaulting to Project) as documented in `?` / docs.
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('C')), false);
        assert_eq!(admin_app.screen, ScreenId::Settings);
        assert_eq!(admin_app.settings_scope, SettingsScope::Project);

        // `ConfigInvalid { scope: "person" }` with explicit `EditConfig { scope: "person" }` jumps to Person Settings.
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        assert_eq!(admin_app.screen, ScreenId::StartForm);
        let seq_person = admin_app.start_form.preflight_seq;
        let _ = admin_app.apply_news(News::PreflightLoaded {
            request_id: seq_person,
            report: PreflightReport {
                outline: Default::default(),
                execution: Default::default(),
                target: None,
                workflow: "fragua".into(),
                base_sha: "abc".into(),
                mode: yunta_protocol::methods::PreflightMode::Readiness,
                warnings: Vec::new(),
                issues: vec![PreflightIssue {
                    kind: PreflightIssueKind::ConfigInvalid {
                        scope: "person".into(),
                        path: "~/.yunta/config.yaml".into(),
                        line: Some(3),
                        column: Some(5),
                    },
                    message: "bad person config".into(),
                    fix: "fix line 3".into(),
                    remediation: Some(RemediationAction::EditConfig {
                        scope: "person".into(),
                    }),
                }],
                project_initialized: true,
                inputs: Vec::new(),
            },
        });
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('C')), false);
        assert_eq!(admin_app.screen, ScreenId::Settings);
        assert_eq!(admin_app.settings_scope, SettingsScope::Person);

        // Raced `project_not_initialized` and `migration_required` StartRunFailed trigger preview / migration refresh.
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        admin_app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        assert_eq!(admin_app.screen, ScreenId::StartForm);
        admin_app.init_preview = None;
        admin_app.init_preview_loading = false;
        let raced_init = admin_app.apply_news(News::StartRunFailed(ProtocolError::new(
            ErrorCode::Invalid,
            Some("project_not_initialized"),
            "missing config",
        )));
        assert!(raced_init
            .iter()
            .any(|e| matches!(e, Effect::PreviewProjectInit)));
        let raced_mig = admin_app.apply_news(News::StartRunFailed(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("migration_required"),
            "maintenance required",
        )));
        assert!(raced_mig
            .iter()
            .any(|e| matches!(e, Effect::GetDaemonStatus)));
        assert!(raced_mig
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));

        // Switching workflows (`j`) dispatches a fresh RunPreflight with incremented request_id.
        let prev_seq = admin_app.start_form.preflight_seq;
        let step_out = admin_app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        assert!(step_out.effects.iter().any(
            |e| matches!(e, Effect::RunPreflight { request_id, .. } if *request_id > prev_seq)
        ));
    }

    #[test]
    fn migrations_screen_maintenance_mode_reflow_confirm_and_live_status_clear_at_all_sizes() {
        use yunta_protocol::methods::Role;
        use yunta_protocol::views::{
            AppliedMigrationView, DaemonStatusView, MigrationApplyResult, MigrationDomain,
            MigrationPlanView, MigrationRisk, MigrationSeverity, PendingMigrationView,
        };

        let uni = TuiTheme::plain_unicode();
        let asc = TuiTheme::plain_ascii();

        let maint_status = DaemonStatusView {
            version: "0.0.8".into(),
            uptime_secs: 12,
            sandbox_backend: "seatbelt".into(),
            live_runs: 0,
            waiting_runs: 0,
            socket_path: "/tmp/yunta.sock".into(),
            build_id: Some("b1".into()),
            exe_path: None,
            exe_fingerprint: None,
            instance_id: Some("inst-1".into()),
            active_clients: 1,
            failed_deliveries: 0,
            maintenance_reason: Some(
                "schema drift detected: missing runs.open_findings column".into(),
            ),
            warnings: Vec::new(),
            trust: Default::default(),
            notices: Vec::new(),
        };
        let plan = MigrationPlanView {
            ready: false,
            maintenance_mode: true,
            schema_version: 7,
            supported_schema_version: 7,
            projection_version: 0,
            supported_projection_version: 1,
            items: vec![PendingMigrationView {
                id: "store.schema.repair_runs_open_findings".into(),
                domain: MigrationDomain::StoreSchema,
                severity: MigrationSeverity::Blocking,
                risk: MigrationRisk::SchemaRepair,
                target: "yunta.db".into(),
                summary: "Add missing additive column runs.open_findings and verify schema contract".into(),
                preview: "ALTER TABLE runs ADD COLUMN open_findings INTEGER NOT NULL DEFAULT 0;\n-- Very long diagnostic SQL statement verifying horizontal pan at narrow viewport widths 0123456789ABCDEF".into(),
                backup_path: Some("/tmp/home/.yunta/data/yunta.db.bak.20261214".into()),
                reversible: true,
                expected_revision: Some("schema-rev-7".into()),
            }],
        };

        // 1. Bootstrap + Unavailable(migration_required) stays connected & promotes ScreenId::Migrations.
        let mut app = TuiApp::new();
        app.connected_role = Some(Role::Admin);
        app.on_focus(true);
        let boot = app.bootstrap();
        assert!(boot.iter().any(|e| matches!(e, Effect::GetDaemonStatus)));
        assert!(boot.iter().any(|e| matches!(e, Effect::LoadMigrationPlan)));

        let err_follow = app.apply_news(News::Error(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("migration_required"),
            "pending storage migration required",
        )));
        assert!(
            err_follow.is_empty(),
            "bootstrap migration_required must not loop"
        );
        assert!(app.connection.connected, "maintenance must stay connected");
        assert!(app.last_error.is_none());

        let _ = app.apply_news(News::DaemonStatus(maint_status.clone()));
        assert_eq!(app.screen, ScreenId::Migrations);
        assert!(app.is_in_maintenance());
        let _ = app.apply_news(News::MigrationPlanLoaded(plan.clone()));

        // Verify exact grid geometry at 60x24, 80x24, 110x35 (header `[M] Mig` non-clipping), and 120x35.
        for (cols, rows) in [
            (60_u16, 24_u16),
            (80_u16, 24_u16),
            (110_u16, 35_u16),
            (120_u16, 35_u16),
        ] {
            app.on_resize(cols, rows);
            let rendered = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
            assert!(
                rendered.contains("MAINTENANCE")
                    && rendered.contains("yunta.db.bak")
                    && rendered.contains("[M] Mig"),
                "Migrations view must show Maintenance banner, [M] Mig, and backup_path at {cols}x{rows}:\n{rendered}"
            );
            let asc_rendered = assert_exact_grid_geometry(&mut app, cols, rows, &asc);
            assert!(
                asc_rendered.is_ascii(),
                "Migrations ASCII mode leaked non-ASCII at {cols}x{rows}"
            );
        }

        // Horizontal pan with `l` and reset with `0`.
        app.handle_key(KeyEvent::plain(KeyCode::Char('l')), false);
        assert_eq!(app.migrations.horizontal_pan, 8);
        let panned = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        assert!(panned.contains("pan +8"));
        app.handle_key(KeyEvent::plain(KeyCode::Char('0')), false);
        assert_eq!(app.migrations.horizontal_pan, 0);

        // 2. Reflow-safe 2-step CONFIRM (`a` -> reflow at 60x24 -> scroll -> Enter -> ApplyMigrations).
        app.on_resize(120, 35);
        app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
        assert!(app.migrations.confirm.is_some());
        if let Some(c) = &mut app.migrations.confirm {
            c.consequences.push(
                "Extra consequence disclosure line 1 verifying overflow scroll requirement at 60x24."
                    .into(),
            );
            c.consequences.push(
                "Extra consequence disclosure line 2 verifying reflow resets read_all cleanly."
                    .into(),
            );
            c.reflow(120, 35);
        }
        app.on_resize(60, 24);
        assert!(
            !app.migrations.confirm.as_ref().unwrap().read_all,
            "narrow reflow must reset read_all to false when consequences overflow"
        );
        let blocked = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(
            blocked.effects.is_empty(),
            "Enter must block until read_all"
        );
        let _ = assert_exact_grid_geometry(&mut app, 60, 24, &uni);

        while app.migrations.confirm.as_ref().is_some_and(|c| !c.read_all) {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }
        // Widening resize that STILL overflows consequences MUST reset footer_scroll and read_all!
        if let Some(c) = &mut app.migrations.confirm {
            c.consequences.push(
                "Extra consequence disclosure line 3 ensuring 80x24 still overflows after widening."
                    .into(),
            );
            c.consequences.push(
                "Extra consequence disclosure line 4 ensuring 80x24 still overflows after widening."
                    .into(),
            );
        }
        app.on_resize(80, 24);
        assert!(
            !app.migrations.confirm.as_ref().unwrap().read_all,
            "widening resize with remaining overflow must reset read_all to false"
        );
        assert_eq!(app.migrations.confirm.as_ref().unwrap().footer_scroll, 0);
        while app.migrations.confirm.as_ref().is_some_and(|c| !c.read_all) {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }
        // Unfocused terminal blocks Enter.
        app.on_focus(false);
        let unfocused = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(unfocused.effects.is_empty());
        app.on_focus(true);
        // Undersized viewport (< 60x24) blocks Enter.
        app.on_resize(59, 24);
        while app.migrations.confirm.as_ref().is_some_and(|c| !c.read_all) {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }
        let small = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(small.effects.is_empty());
        app.on_resize(80, 24);
        while app.migrations.confirm.as_ref().is_some_and(|c| !c.read_all) {
            app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        }
        // Repeat Enter is blocked.
        let rep = app.handle_key(KeyEvent::plain(KeyCode::Enter), true);
        assert!(rep.effects.is_empty());
        // Focused non-repeat Enter dispatches ApplyMigrations with expected_revisions.
        let applied_out = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(applied_out.effects.iter().any(|e| matches!(
            e,
            Effect::ApplyMigrations { ids, expected_revisions, .. }
                if ids == &vec!["store.schema.repair_runs_open_findings".to_string()]
                && expected_revisions.get("store.schema.repair_runs_open_findings").map(String::as_str) == Some("schema-rev-7")
        )));

        // Applying migrations while still in Maintenance Mode refreshes DaemonStatus + LoadMigrationPlan
        // (avoiding duplicate 6-RPC workspace refresh until DaemonStatus flips maintenance_reason to None).
        let apply_follow = app.apply_news(News::MigrationsApplied(MigrationApplyResult {
            ok: true,
            applied: vec![AppliedMigrationView {
                id: "store.schema.repair_runs_open_findings".into(),
                domain: MigrationDomain::StoreSchema,
                backup_path: Some("/tmp/home/.yunta/data/yunta.db.bak.20261214".into()),
                detail: "repaired".into(),
            }],
            remaining: Vec::new(),
            maintenance_cleared: true,
        }));
        assert!(apply_follow
            .iter()
            .any(|e| matches!(e, Effect::GetDaemonStatus)));
        assert!(apply_follow
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));
        assert!(
            !apply_follow
                .iter()
                .any(|e| matches!(e, Effect::ListRuns { all: true })),
            "workspace refresh should happen once on DaemonStatus clear, not twice"
        );

        // 3. Live `DaemonStatus` refresh with `maintenance_reason: None` clears maintenance automatically!
        let mut ready_status = maint_status.clone();
        ready_status.maintenance_reason = None;
        let clear_follow = app.apply_news(News::DaemonStatus(ready_status));
        assert!(
            !app.is_in_maintenance(),
            "live DaemonStatus without maintenance_reason must clear Maintenance Mode"
        );
        assert!(clear_follow
            .iter()
            .any(|e| matches!(e, Effect::ListRuns { all: true })));
        assert!(clear_follow
            .iter()
            .any(|e| matches!(e, Effect::ListWorkflows)));
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|n| n.contains("Applied 1 migration; Maintenance Mode cleared.")),
            "clear transition must preserve applied-count notice"
        );

        // 4. Typing-mode safety: entering Maintenance Mode while typing in StartForm MUST NOT switch screens
        // or let typed 'a' + Enter arm/apply migrations!
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('i')), false);
        assert!(app.start_form.typing());
        let _ = app.apply_news(News::DaemonStatus(maint_status.clone()));
        assert_eq!(
            app.screen,
            ScreenId::StartForm,
            "entering Maintenance Mode while typing must not hijack active input screen"
        );
        let typed_a = app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
        let typed_enter = app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert!(typed_a.effects.is_empty());
        assert!(
            !typed_enter
                .effects
                .iter()
                .any(|e| matches!(e, Effect::ApplyMigrations { .. })),
            "typing 'a' + Enter during Maintenance transition must NEVER apply migrations"
        );
        assert!(app.migrations.confirm.is_none());

        // Role downgrade disarms any armed migration confirmation; disconnect/resync disarms it too.
        app.screen = ScreenId::Migrations;
        let _ = app.apply_news(News::MigrationPlanLoaded(plan.clone()));
        app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
        assert!(app.migrations.confirm.is_some());
        let _ = app.apply_news(News::ConnectedRole(Some(Role::Runner)));
        assert!(
            app.migrations.confirm.is_none(),
            "role downgrade to non-Admin must disarm migration confirm"
        );
        let _ = app.apply_news(News::ConnectedRole(Some(Role::Admin)));
        app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
        assert!(app.migrations.confirm.is_some());
        let _ = app.apply_news(News::ConnectionChanged {
            connected: false,
            resyncing: false,
            detail: Some("offline".into()),
        });
        assert!(
            app.migrations.confirm.is_none(),
            "disconnect must disarm migration confirm"
        );
        let _ = app.apply_news(News::ConnectionChanged {
            connected: true,
            resyncing: false,
            detail: None,
        });

        // 5. Command palette `:` opens Migrations cleanly.
        app.screen = ScreenId::Runs;
        app.handle_key(KeyEvent::plain(KeyCode::Char(':')), false);
        for ch in "migrations".chars() {
            app.handle_key(KeyEvent::plain(KeyCode::Char(ch)), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert_eq!(app.screen, ScreenId::Migrations);

        // 6. Non-Admin sees intact `yunta migrate --apply` at 60x24 and 80x24 (Unicode + ASCII) and cannot arm apply.
        app.connected_role = Some(Role::Runner);
        let _ = app.apply_news(News::MigrationPlanLoaded(plan));
        for (cols, rows) in [(60_u16, 24_u16), (80_u16, 24_u16)] {
            app.on_resize(cols, rows);
            let non_admin_uni = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
            assert!(
                non_admin_uni.contains("yunta migrate --apply"),
                "non-Admin Migrations Unicode view must show intact command at {cols}x{rows}:\n{non_admin_uni}"
            );
            let non_admin_asc = assert_exact_grid_geometry(&mut app, cols, rows, &asc);
            assert!(
                non_admin_asc.contains("yunta migrate --apply") && non_admin_asc.is_ascii(),
                "non-Admin Migrations ASCII view must show intact command at {cols}x{rows}:\n{non_admin_asc}"
            );
        }
        app.handle_key(KeyEvent::plain(KeyCode::Char('a')), false);
        assert!(app.migrations.confirm.is_none());
    }

    #[test]
    fn providers_view_renders_live_observed_rolling_aliases_and_unavailable_catalogs_at_all_sizes()
    {
        use yunta_protocol::views::{
            ModelDiscoverySource, ProviderModelCatalogView, ProviderStatusView,
        };

        let uni = TuiTheme::plain_unicode();
        let asc = TuiTheme::plain_ascii();

        let mut app = seeded_app();
        app.handle_key(KeyEvent::plain(KeyCode::Char('7')), false);
        assert_eq!(app.screen, ScreenId::Providers);

        let _ = app.apply_news(News::ProvidersLoaded(vec![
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
            ProviderStatusView {
                id: "acp".into(),
                binary: "agy".into(),
                available: true,
                hosts: Vec::new(),
                loopback_ipc: true,
                runner_models: Default::default(),
                gateway: None,
                issues: Vec::new(),
            },
            ProviderStatusView {
                id: "claude".into(),
                binary: "claude".into(),
                available: true,
                hosts: vec!["api.anthropic.com".into()],
                loopback_ipc: false,
                runner_models: Default::default(),
                gateway: None,
                issues: Vec::new(),
            },
            ProviderStatusView {
                id: "custom".into(),
                binary: "custom-cli".into(),
                available: false,
                hosts: Vec::new(),
                loopback_ipc: false,
                runner_models: Default::default(),
                gateway: None,
                issues: Vec::new(),
            },
        ]));
        let _ = app.apply_news(News::ProviderModelsLoaded(vec![
            ProviderModelCatalogView {
                provider: "codex".into(),
                source: ModelDiscoverySource::Live,
                supports_auto: true,
                default_model: Some("codex-default".into()),
                models: vec!["codex-default".into(), "codex-mini".into()],
                note: Some("Discovered inside confined read-only probe.".into()),
            },
            ProviderModelCatalogView {
                provider: "acp".into(),
                source: ModelDiscoverySource::Observed,
                supports_auto: true,
                default_model: Some("acp-observed-model".into()),
                models: vec!["acp-observed-model".into()],
                note: Some("Passively observed from completed sessions.".into()),
            },
            ProviderModelCatalogView {
                provider: "claude".into(),
                source: ModelDiscoverySource::RollingAliases,
                supports_auto: true,
                default_model: Some("sonnet".into()),
                models: vec!["sonnet".into(), "opus".into(), "haiku".into()],
                note: Some("Rolling CLI aliases resolve to current models.".into()),
            },
            ProviderModelCatalogView {
                provider: "custom".into(),
                source: ModelDiscoverySource::Unavailable,
                supports_auto: false,
                default_model: None,
                models: Vec::new(),
                note: Some("Binary not found in PATH.".into()),
            },
        ]));

        let expected = [
            ("live", "Auto (provider default)", "codex-default"),
            ("observed", "Auto (provider default)", "acp-observed-model"),
            ("rolling_aliases", "Auto (provider default)", "sonnet"),
            ("unavailable", "Explicit model required", "Binary not found"),
        ];

        for (cols, rows) in [(60_u16, 24_u16), (80_u16, 24_u16), (120_u16, 35_u16)] {
            app.selected_provider = 0;
            for (idx, (src, mode, needle)) in expected.iter().enumerate() {
                if idx > 0 {
                    app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
                }
                let rendered = assert_exact_grid_geometry(&mut app, cols, rows, &uni);
                assert!(
                    rendered.contains(src) && rendered.contains(mode) && rendered.contains(needle),
                    "Providers catalog #{idx} missing ({src}, {mode}, {needle}) at {cols}x{rows}:\n{rendered}"
                );
                let asc_rendered = assert_exact_grid_geometry(&mut app, cols, rows, &asc);
                assert!(
                    asc_rendered.is_ascii(),
                    "Providers ASCII mode leaked non-ASCII at {cols}x{rows}"
                );
            }
        }
    }

    #[test]
    fn providers_view_shows_issues_runs_the_probe_and_paints_its_typed_answer() {
        use yunta_domain::config::LoadsPolicy;
        use yunta_domain::launch::LaunchPart;
        use yunta_protocol::methods::{
            ProbeCli, ProbeMachine, ProbePlan, ProbePlanLine, ProbeSetting, ProbeStep,
            ProbeStepKind, ProbeStepState, ProviderProbeResult,
        };
        use yunta_protocol::views::{LaunchIssueView, ProviderStatusView};

        let uni = TuiTheme::plain_unicode();
        let asc = TuiTheme::plain_ascii();
        let mut app = seeded_app();
        app.handle_key(KeyEvent::plain(KeyCode::Char('7')), false);
        assert_eq!(app.screen, ScreenId::Providers);
        let route_issue = LaunchIssueView {
            code: "machine_base_url_undeclared".into(),
            message: "http://127.0.0.1:18787 is not declared".into(),
            fix: "providers.claude.gateway: { url: http://127.0.0.1:18787, access: private }"
                .into(),
        };
        let _ = app.apply_news(News::ProvidersLoaded(vec![ProviderStatusView {
            id: "claude".into(),
            binary: "claude".into(),
            available: true,
            hosts: vec!["api.anthropic.com".into()],
            loopback_ipc: false,
            runner_models: Default::default(),
            gateway: None,
            issues: vec![route_issue.clone()],
        }]));
        let listed = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(
            listed.contains("is not declared") && listed.contains("p probes how this provider"),
            "the provider's issue and the probe key show before any probe:\n{listed}"
        );

        let outcome = app.handle_key(KeyEvent::plain(KeyCode::Char('p')), false);
        assert!(
            matches!(outcome.effects.as_slice(), [Effect::ProbeProvider { provider }] if provider == "claude"),
            "p probes the selected provider: {:?}",
            outcome.effects
        );
        let running = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(running.contains("Probing"), "{running}");
        let again = app.handle_key(KeyEvent::plain(KeyCode::Char('p')), false);
        assert!(
            again.effects.is_empty(),
            "a running probe is not asked twice"
        );

        let _ = app.apply_news(News::ProviderProbed {
            provider: "claude".into(),
            result: Box::new(ProviderProbeResult {
                provider: "claude".into(),
                cli: ProbeCli {
                    name: "claude".into(),
                    version: Some("2.1.352".into()),
                    path: Some("/usr/local/bin/claude".into()),
                },
                machine: Some(ProbeMachine {
                    files: vec!["/Library/Application Support/ClaudeCode/managed-settings.json".into()],
                    settings: vec![
                        ProbeSetting {
                            key: "env.ANTHROPIC_BASE_URL".into(),
                            value: Some("http://127.0.0.1:18787".into()),
                        },
                        ProbeSetting {
                            key: "apiKeyHelper".into(),
                            value: None,
                        },
                    ],
                    unreadable: Vec::new(),
                    note: "Claude Code applies these above anything Yunta passes.".into(),
                }),
                plan: ProbePlan {
                    loads: LoadsPolicy::Run,
                    lines: vec![
                        ProbePlanLine {
                            part: LaunchPart::Home,
                            text: "your ~/.claude, personal content off".into(),
                            detail: Some("--setting-sources \"\"".into()),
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
                proof: vec![
                    ProbeStep {
                        step: ProbeStepKind::Starts,
                        state: ProbeStepState::Passed,
                        text: "starts inside the sandbox".into(),
                        seen: Vec::new(),
                        fix: None,
                    },
                    ProbeStep {
                        step: ProbeStepKind::Helper,
                        state: ProbeStepState::Failed,
                        text: "the organization's helper fails inside the sandbox and works outside it".into(),
                        seen: vec!["inside   exit 2".into(), "outside  exit 0".into()],
                        fix: Some("permissions.read.allow: [\"~/corp\"]".into()),
                    },
                    ProbeStep {
                        step: ProbeStepKind::Turn,
                        state: ProbeStepState::NotRun,
                        text: "no turn sent: a step above failed".into(),
                        seen: Vec::new(),
                        fix: None,
                    },
                ],
                problems: 2,
                verdict: "Not ready: 2 problems.".into(),
            }),
        });
        let painted = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        for needle in [
            "claude  2.1.352  /usr/local/bin/claude",
            "This machine",
            "managed settings",
            "env.ANTHROPIC_BASE_URL  http://127.0.0.1:18787",
            "apiKeyHelper  set, not shown",
            "Plan (loads: run)",
            "home        your ~/.claude, personal content off",
            "route       \u{2715} http://127.0.0.1:18787 is not declared",
            "Proof",
            "\u{2713} starts inside the sandbox",
            "\u{2715} the organization's helper fails",
            "inside   exit 2",
            "fix: permissions.read.allow",
            "\u{b7} no turn sent",
            "Not ready: 2 problems.",
        ] {
            assert!(
                painted.contains(needle),
                "probe answer misses {needle:?}:\n{painted}"
            );
        }
        let painted_ascii = assert_exact_grid_geometry(&mut app, 120, 40, &asc);
        assert!(painted_ascii.is_ascii(), "{painted_ascii}");

        let _ = app.apply_news(News::ProviderProbeFailed {
            provider: "claude".into(),
            error: ProtocolError::new(ErrorCode::Forbidden, None, "ask an admin to probe"),
        });
        let failed = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(
            failed.contains("Probe failed: ask an admin to probe"),
            "{failed}"
        );
    }

    /// The daemon screen says each warning and the state of the daemon's trust store: the
    /// missing store with its fix, and the note for a bundle on a machine with no system roots.
    ///
    /// Reached by: `crates/protocol/src/views.rs`, `crates/engine/src/trust.rs`
    #[test]
    fn daemon_view_says_each_warning_and_the_trust_store_state() {
        use yunta_protocol::views::{
            daemon_notices, DaemonStatusView, DaemonTrustView, LaunchIssueView,
        };

        let uni = TuiTheme::plain_unicode();
        let asc = TuiTheme::plain_ascii();
        let warnings = vec!["the event log is 2 GiB".to_string()];
        let status = |trust: DaemonTrustView| DaemonStatusView {
            version: "0.0.8".into(),
            uptime_secs: 12,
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
            notices: daemon_notices(&warnings, &trust),
            warnings: warnings.clone(),
            trust,
        };
        let mut app = seeded_app();
        app.screen = ScreenId::Daemon;
        let _ = app.apply_news(News::DaemonStatus(status(DaemonTrustView {
            missing: Some(LaunchIssueView {
                code: "ca_bundle_unreadable".into(),
                message: "`network.ca_bundle` names a file that cannot be read".into(),
                fix: "point `network.ca_bundle` at a readable PEM file".into(),
            }),
            bundle_without_system_roots: false,
        })));
        let missing = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        for needle in [
            "Warning: the event log is 2 GiB",
            "The daemon has no trust store for its own HTTP clients: `network.ca_bundle` names a",
            "fix: point `network.ca_bundle` at a readable PEM file",
        ] {
            assert!(
                missing.contains(needle),
                "daemon screen misses {needle:?}:\n{missing}"
            );
        }
        assert!(!missing.contains("no system roots file"), "{missing}");

        let _ = app.apply_news(News::DaemonStatus(status(DaemonTrustView {
            missing: None,
            bundle_without_system_roots: true,
        })));
        let bundle_alone = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(
            bundle_alone.contains(
                "`network.ca_bundle` is set and this machine has no system roots file: a launched tool"
            ),
            "{bundle_alone}"
        );
        assert!(!bundle_alone.contains("no trust store"), "{bundle_alone}");
        let ascii = assert_exact_grid_geometry(&mut app, 80, 24, &asc);
        assert!(ascii.is_ascii(), "{ascii}");
    }

    #[test]
    fn start_form_preflight_failure_clears_stale_hints_dedups_settings_and_surfaces_preview_error()
    {
        use yunta_protocol::methods::Role;
        use yunta_protocol::views::{
            PreflightIssue, PreflightIssueKind, PreflightReport, RemediationAction,
        };

        let uni = TuiTheme::plain_unicode();
        let mut app = seeded_app();
        app.connected_role = Some(Role::Admin);
        app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        let seq = app.start_form.preflight_seq;

        // Multiple invalid config scopes deduplicate `"C settings"` in the status bar.
        let _ = app.apply_news(News::PreflightLoaded {
            request_id: seq,
            report: PreflightReport {
                outline: Default::default(),
                execution: Default::default(),
                target: None,
                workflow: "fragua".into(),
                base_sha: String::new(),
                project_initialized: true,
                inputs: Vec::new(),
                mode: yunta_protocol::methods::PreflightMode::Readiness,
                warnings: Vec::new(),
                issues: vec![
                    PreflightIssue {
                        kind: PreflightIssueKind::ConfigInvalid {
                            scope: "person".into(),
                            path: "~/.yunta/config.yaml".into(),
                            line: Some(2),
                            column: Some(1),
                        },
                        message: "bad person config".into(),
                        fix: "fix person config".into(),
                        remediation: Some(RemediationAction::EditConfig {
                            scope: "person".into(),
                        }),
                    },
                    PreflightIssue {
                        kind: PreflightIssueKind::ConfigInvalid {
                            scope: "project".into(),
                            path: ".yunta/config.yaml".into(),
                            line: Some(4),
                            column: Some(1),
                        },
                        message: "bad project config".into(),
                        fix: "fix project config".into(),
                        remediation: Some(RemediationAction::EditConfig {
                            scope: "project".into(),
                        }),
                    },
                ],
            },
        });
        let rendered = assert_exact_grid_geometry(&mut app, 120, 35, &uni);
        assert_eq!(
            rendered.matches("C settings").count(),
            1,
            "multiple invalid scopes must not duplicate C settings hint:\n{rendered}"
        );

        // Failed manual `r` recheck clears `start_form.preflight` so stale hints vanish.
        app.handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
        let recheck_seq = app.start_form.preflight_seq;
        let _ = app.apply_news(News::PreflightFailed {
            request_id: recheck_seq,
            error: ProtocolError::new(ErrorCode::Internal, Some("probe"), "daemon busy"),
        });
        assert!(app.start_form.preflight.is_none());
        assert!(!app.start_form.preflight_loading);
        assert!(app.start_form_remediations().is_empty());

        // Dry-run init preview failure surfaces error text in `notice` without clobbering `last_error`.
        app.init_preview_loading = true;
        app.last_error = None;
        let _ = app.apply_news(News::ProjectInitFailed {
            dry_run: true,
            error: ProtocolError::new(
                ErrorCode::Internal,
                Some("init_preview"),
                "could not detect build tool",
            ),
        });
        assert!(!app.init_preview_loading);
        assert!(app.last_error.is_none());
        assert!(app
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("could not detect build tool")));

        // Decode errors clear loading/applying flags cleanly.
        app.start_form.preflight_loading = true;
        app.migrations.applying = true;
        app.migrations.loading = true;
        let _ = app.apply_news(News::Error(ProtocolError::new(
            ErrorCode::Internal,
            Some("decode_response"),
            "malformed response",
        )));
        assert!(!app.start_form.preflight_loading);
        assert!(!app.migrations.applying);
        assert!(!app.migrations.loading);
    }

    #[test]
    fn maintenance_mode_edges_guard_overlays_clear_chords_refresh_ready_plan_and_settings_r() {
        use yunta_protocol::views::{
            AppliedMigrationView, DaemonStatusView, MigrationApplyResult, MigrationDomain,
            MigrationPlanView,
        };

        let maint_status = DaemonStatusView {
            version: "0.0.8".into(),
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
            maintenance_reason: Some("schema drift".into()),
            warnings: Vec::new(),
            trust: Default::default(),
            notices: Vec::new(),
        };
        let ready_plan = MigrationPlanView {
            ready: true,
            maintenance_mode: false,
            schema_version: 7,
            supported_schema_version: 7,
            projection_version: 1,
            supported_projection_version: 1,
            items: Vec::new(),
        };

        // 1. Entering Maintenance Mode while palette or help overlay is open does NOT switch screens,
        // and still refreshes `LoadMigrationPlan` when a prior Ready plan is cached.
        let mut app = seeded_app();
        app.migrations.plan = Some(ready_plan.clone());
        app.palette.open = true;
        let follow = app.apply_news(News::DaemonStatus(maint_status.clone()));
        assert_eq!(app.screen, ScreenId::Runs);
        assert!(follow
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));

        let mut help_app = seeded_app();
        help_app.migrations.plan = Some(ready_plan.clone());
        help_app.show_help = true;
        let help_follow = help_app.apply_news(News::DaemonStatus(maint_status.clone()));
        assert_eq!(help_app.screen, ScreenId::Runs);
        assert!(help_follow
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));

        // 2. Entering Maintenance Mode when idle clears pending chords and promotes Migrations.
        let mut chord_app = seeded_app();
        chord_app.migrations.plan = Some(ready_plan);
        chord_app.space_chord = true;
        chord_app.pending_g_prefix = true;
        let chord_follow = chord_app.apply_news(News::DaemonStatus(maint_status.clone()));
        assert_eq!(chord_app.screen, ScreenId::Migrations);
        assert!(!chord_app.space_chord);
        assert!(!chord_app.pending_g_prefix);
        assert!(chord_follow
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));

        // 3. Pressing `r` on Settings during Maintenance Mode emits GetDaemonStatus + LoadMigrationPlan.
        chord_app.screen = ScreenId::Settings;
        let settings_r = chord_app.handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
        assert!(settings_r
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetDaemonStatus)));
        assert!(settings_r
            .effects
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));
        assert!(!settings_r
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetConfig { .. })));

        // 4. `MigrationsApplied { maintenance_cleared: true }` leaves workspace refresh strictly to
        // `DaemonStatus` clear even if `daemon_status` already transitioned to Ready.
        let mut ready_status = maint_status;
        ready_status.maintenance_reason = None;
        let _ = chord_app.apply_news(News::DaemonStatus(ready_status));
        assert!(!chord_app.is_in_maintenance());
        let apply_follow = chord_app.apply_news(News::MigrationsApplied(MigrationApplyResult {
            ok: true,
            applied: vec![AppliedMigrationView {
                id: "store.sqlite.schema".into(),
                domain: MigrationDomain::StoreSchema,
                backup_path: None,
                detail: "repaired".into(),
            }],
            remaining: Vec::new(),
            maintenance_cleared: true,
        }));
        assert!(apply_follow
            .iter()
            .any(|e| matches!(e, Effect::GetDaemonStatus)));
        assert!(apply_follow
            .iter()
            .any(|e| matches!(e, Effect::LoadMigrationPlan)));
        assert!(!apply_follow
            .iter()
            .any(|e| matches!(e, Effect::ListRuns { all: true })));
    }

    #[test]
    fn start_form_marks_required_fields_keeps_descriptions_in_view_and_paints_choices() {
        use std::collections::BTreeMap;

        use yunta_protocol::methods::{PreflightMode, Role, RunPreflightParams};
        use yunta_protocol::views::{
            PreflightIssue, PreflightIssueKind, PreflightReport, RemediationAction,
            WorkflowInputKind, WorkflowInputView, WorkflowPlace, WorkflowSummaryView,
        };

        use crate::state::StartField;

        let uni = TuiTheme::plain_unicode();
        let text = |name: &str, required: bool, description: Option<&str>| WorkflowInputView {
            name: name.into(),
            kind: WorkflowInputKind::Text,
            required,
            default: None,
            description: description.map(Into::into),
            values: Vec::new(),
            is_request: name == "request",
        };
        let ready = |workflow: &str, inputs: Vec<WorkflowInputView>| PreflightReport {
            outline: Default::default(),
            execution: Default::default(),
            target: None,
            workflow: workflow.into(),
            base_sha: "abc1234".into(),
            mode: PreflightMode::Readiness,
            warnings: Vec::new(),
            issues: Vec::new(),
            project_initialized: true,
            inputs,
        };

        let mut app = seeded_app();
        app.connected_role = Some(Role::Admin);
        app.workflows = ["yunta/fix", "yunta/merge-repair", "yunta/fragua-guided"]
            .into_iter()
            .map(|name| WorkflowSummaryView {
                has_agents: true,
                inputs: Vec::new(),
                name: name.into(),
                place: WorkflowPlace::Project,
                description: format!("{name} workflow"),
                node_count: 3,
            })
            .collect();

        // A required request reads `Request *` with its description, and `r` asks readiness again.
        let _ = app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        let _ = app.apply_news(News::PreflightLoaded {
            request_id: app.start_form.preflight_seq,
            report: ready(
                "yunta/fix",
                vec![text("request", true, Some("What needs to be fixed"))],
            ),
        });
        let fix_txt = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        assert!(
            fix_txt.contains("Request *")
                && fix_txt.contains("What needs to be fixed (required; press i to type)"),
            "required request must render `Request *` and required placeholder:\n{fix_txt}"
        );
        let r_out = app.handle_key(KeyEvent::plain(KeyCode::Char('r')), false);
        let r_eff = r_out
            .effects
            .iter()
            .find(|e| matches!(e, Effect::RunPreflight { .. }))
            .expect("r must emit RunPreflight");
        let r_parsed: RunPreflightParams = serde_json::from_value(r_eff.to_rpc_params()).unwrap();
        assert_eq!(r_parsed.mode, PreflightMode::Readiness);

        // An optional request reads as optional, and a focused input keeps its wrapped
        // description in view at 60x24.
        app.start_form.focus = Some(StartField::Workflow);
        let _ = app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        let _ = app.apply_news(News::PreflightLoaded {
            request_id: app.start_form.preflight_seq,
            report: ready(
                "yunta/merge-repair",
                vec![
                    text(
                        "guard-baseline-sha",
                        true,
                        Some("Baseline commit SHA for the integration guard check across multiple wrapped lines"),
                    ),
                    text("branch-name", true, None),
                ],
            ),
        });
        let merge_txt = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(
            merge_txt.contains("(optional; press i to type)"),
            "optional request must display optional placeholder:\n{merge_txt}"
        );
        app.start_form.focus = Some(StartField::Input("guard-baseline-sha".into()));
        app.start_form.follow_focus = true;
        let focused_merge_txt = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(
            focused_merge_txt.contains("guard-baseline-sha *")
                && focused_merge_txt.contains("Baseline commit SHA"),
            "focused multi-line input description must stay within focus_range:\n{focused_merge_txt}"
        );

        // A boolean paints both values with its default chosen; Space picks the other one and
        // asks, and `j` moves on to the next input instead of staying on the boolean.
        app.start_form.focus = Some(StartField::Workflow);
        let _ = app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        let flag = |name: &str| WorkflowInputView {
            name: name.into(),
            kind: WorkflowInputKind::Bool,
            required: false,
            default: Some("true".into()),
            description: None,
            values: Vec::new(),
            is_request: false,
        };
        let _ = app.apply_news(News::PreflightLoaded {
            request_id: app.start_form.preflight_seq,
            report: ready("yunta/fragua-guided", vec![flag("consult"), flag("proof")]),
        });
        let guided_txt = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        assert!(
            guided_txt.contains("consult: [x] true  [ ] false"),
            "a boolean paints true and false side by side, its default chosen:\n{guided_txt}"
        );
        app.start_form.focus = Some(StartField::Input("consult".into()));
        let toggled = app.handle_key(KeyEvent::plain(KeyCode::Char(' ')), false);
        let asked = toggled
            .effects
            .iter()
            .find_map(|e| match e {
                Effect::RunPreflight { run, .. } => Some(run.inputs.clone()),
                _ => None,
            })
            .expect("picking a choice asks");
        assert_eq!(
            asked,
            BTreeMap::from([("consult".to_string(), "false".to_string())])
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        assert_eq!(
            app.start_form.focus,
            Some(StartField::Input("proof".into()))
        );

        // An input issue paints at its field, never with the workflow's `Edit .yaml` offer.
        let _ = app.apply_news(News::PreflightLoaded {
            request_id: app.start_form.preflight_seq,
            report: PreflightReport {
                outline: Default::default(),
                execution: Default::default(),
                issues: vec![PreflightIssue {
                    kind: PreflightIssueKind::InputInvalid {
                        input: "proof".into(),
                        expected: "true or false".into(),
                    },
                    message: "input `proof` expects true or false".into(),
                    fix: "provide a valid value for input `proof`".into(),
                    remediation: Some(RemediationAction::InspectWorkflow {
                        workflow: "yunta/fragua-guided".into(),
                    }),
                }],
                ..ready("yunta/fragua-guided", vec![flag("consult"), flag("proof")])
            },
        });
        let invalid_txt = assert_exact_grid_geometry(&mut app, 80, 24, &uni);
        let rows: Vec<&str> = invalid_txt.lines().collect();
        let proof_row = rows
            .iter()
            .position(|row| row.contains("proof: "))
            .expect("the proof row");
        assert!(
            rows.get(proof_row + 1)
                .is_some_and(|row| row.contains("input `proof` expects true or false")),
            "an input issue paints under its field:\n{invalid_txt}"
        );
        assert!(
            !invalid_txt.contains("Edit .yaml"),
            "InputInvalid must never render an InspectWorkflow Edit .yaml CTA:\n{invalid_txt}"
        );

        // GatewayUnavailable preflight issue offers `[P] Check Providers` CTA, and Providers
        // screen displays gateway origin, access class, state, and the provider's launch issue.
        let mut gw_app = seeded_app();
        let _ = gw_app.apply_news(News::ProvidersLoaded(vec![
            yunta_protocol::views::ProviderStatusView {
                id: "claude-corp".into(),
                binary: "claude".into(),
                available: true,
                hosts: Vec::new(),
                loopback_ipc: false,
                runner_models: Default::default(),
                gateway: Some(yunta_protocol::views::ProviderGatewayStatusView {
                    builtin: false,
                    origin: Some("http://127.0.0.1:18787".into()),
                    access: yunta_domain::config::GatewayAccess::Private,
                    state: yunta_protocol::views::GatewayStatusState::PolicyDenied,
                }),
                issues: vec![yunta_protocol::views::LaunchIssueView {
                    code: "policy_host_denied".into(),
                    message: "forbidden by policy".into(),
                    fix: "ask an administrator".into(),
                }],
            },
        ]));
        gw_app.handle_key(KeyEvent::plain(KeyCode::Char('7')), false);
        let prov_txt = assert_exact_grid_geometry(&mut gw_app, 100, 28, &uni);
        assert!(
            prov_txt.contains("Gateway: declared (http://127.0.0.1:18787, private)")
                && prov_txt.contains("[policy_denied]"),
            "TUI Providers screen must render gateway summary:\n{prov_txt}"
        );
        assert!(
            prov_txt.contains("forbidden by policy (policy_host_denied)")
                && prov_txt.contains("fix: ask an administrator"),
            "TUI Providers screen must render the provider's launch issue:\n{prov_txt}"
        );

        gw_app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        gw_app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        let _ = gw_app.apply_news(News::PreflightLoaded {
            request_id: gw_app.start_form.preflight_seq,
            report: PreflightReport {
                outline: Default::default(),
                execution: Default::default(),
                target: None,
                workflow: "ship".into(),
                base_sha: "abc1234".into(),
                mode: yunta_protocol::methods::PreflightMode::Readiness,
                warnings: Vec::new(),
                issues: vec![PreflightIssue {
                    kind: PreflightIssueKind::GatewayUnavailable {
                        provider: "claude-corp".into(),
                    },
                    message: "the loopback gateway of provider `claude-corp` refused connection"
                        .into(),
                    fix: "start local gateway".into(),
                    remediation: None,
                }],
                project_initialized: true,
                inputs: Vec::new(),
            },
        });
        assert!(gw_app
            .start_form_remediations()
            .contains(&RemediationAction::CheckProviders));
        let gw_start_txt = assert_exact_grid_geometry(&mut gw_app, 100, 28, &uni);
        assert!(
            gw_start_txt.contains("[P] Check Providers"),
            "TUI StartForm must render [P] Check Providers for GatewayUnavailable:\n{gw_start_txt}"
        );
    }

    #[test]
    fn tui_plan_review_renders_quoted_operation_inputs_gates_long_confirm_and_omits_when_absent() {
        use std::collections::BTreeMap;
        use yunta_domain::event::DecisionKind;
        use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId};
        use yunta_protocol::views::{DecisionMenuEntry, DecisionView};

        let long_tail = "TUI_TAIL_MARKER_77";
        let long_val = format!("TUI_HEAD_{}_{long_tail}", "q".repeat(260));
        let mut inputs = BTreeMap::new();
        inputs.insert("order-id".to_string(), "42".to_string());
        inputs.insert(
            "note".to_string(),
            "line1\n\x1b[31mspoof\x1b[0m\u{202e}x".to_string(),
        );
        inputs.insert("memo".to_string(), long_val);

        let dec = DecisionView {
            id: DecisionId::example(),
            run: RunId::example(),
            kind: DecisionKind::Gate,
            node: NodePath::parse("untrusted-entry").unwrap(),
            open: true,
            question: "Approve untrusted external input before opening any agent session?".into(),
            menu: vec![
                DecisionMenuEntry {
                    option: OptionId::parse("approve").unwrap(),
                    offered: true,
                    not_offered_reason: None,
                    to_node: None,
                    next_round: None,
                    max_rounds: None,
                    next_nodes: Vec::new(),
                    next_task_count: None,
                    settles_findings: BTreeMap::new(),
                    note_routing: Vec::new(),
                    recommended: false,
                    label: None,
                    grant: None,
                },
                DecisionMenuEntry {
                    option: OptionId::parse("deny").unwrap(),
                    offered: true,
                    not_offered_reason: None,
                    to_node: None,
                    next_round: None,
                    max_rounds: None,
                    next_nodes: Vec::new(),
                    next_task_count: None,
                    settles_findings: BTreeMap::new(),
                    note_routing: Vec::new(),
                    recommended: false,
                    label: None,
                    grant: None,
                },
            ],
            recommendation: None,
            plan: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
            diff_files: BTreeMap::new(),
            findings: Vec::new(),
            notes: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: inputs,
            launch_issues: Vec::new(),
            config_drift: None,
        };

        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        app.plan_review = Some(PlanReviewState::new(dec.clone(), 1, (100, 32)));
        let uni = TuiTheme::plain_unicode();
        let rendered = assert_exact_grid_geometry(&mut app, 100, 32, &uni);
        let joined: String = rendered.lines().map(str::trim).collect();
        assert!(
            rendered.contains("Operation inputs (untrusted)"),
            "TUI must show Operation inputs heading:\n{rendered}"
        );
        assert!(
            rendered.contains("operation inputs"),
            "TUI place title should reflect operation inputs:\n{rendered}"
        );
        assert!(
            !rendered.contains('\x1b') && !rendered.contains('\u{202e}'),
            "raw control/bidi bytes must not appear:\n{rendered}"
        );
        assert!(
            joined.contains("order-id = \"42\""),
            "exact quoted order-id must render:\n{rendered}"
        );
        assert!(
            joined.contains("\\u{1b}[31mspoof\\u{1b}[0m") && joined.contains("\\u{202e}x"),
            "escaped control/bidi characters must be visible rather than silently stripped:\n{rendered}"
        );
        assert!(
            joined.contains(long_tail),
            "long operation input value must wrap without clipping:\n{rendered}"
        );

        let pr = app.plan_review.as_mut().unwrap();
        assert!(pr.arm_option(1));
        assert!(
            !pr.confirm.as_ref().unwrap().read_all,
            "long operation input disclosures must require scrolling before confirmation"
        );
        assert!(pr.commit_confirm(false, true, true).is_none());

        let mut mutated = dec.clone();
        mutated
            .operation_inputs
            .insert("order-id".to_string(), "999".to_string());
        pr.refresh_preserving_draft(mutated, 1);
        assert!(
            pr.confirm.is_none(),
            "changing operation_inputs on refresh must disarm armed confirmation"
        );

        let mut empty_dec = dec;
        empty_dec.operation_inputs.clear();
        app.plan_review = Some(PlanReviewState::new(empty_dec, 1, (100, 32)));
        let empty_rendered = assert_exact_grid_geometry(&mut app, 100, 32, &uni);
        assert!(
            !empty_rendered.contains("Operation inputs"),
            "empty operation_inputs must not render section in TUI:\n{empty_rendered}"
        );
    }

    /// The live-change decisions every screen paints, with the lines a person must read.
    fn live_change_fixture() -> serde_json::Value {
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

    /// Plan Review open on `view`, verified at revision 4, in a 160x40 terminal.
    fn reviewing(view: yunta_protocol::views::DecisionView) -> TuiApp {
        let mut app = seeded_app();
        app.on_resize(160, 40);
        app.plan_review = Some(PlanReviewState::new(view, 4, app.viewport));
        app.screen = ScreenId::PlanReview;
        app
    }

    /// Plan Review open on `view` as a decision of the seeded waiting run, the run on display.
    fn reviewing_its_run(mut view: yunta_protocol::views::DecisionView) -> TuiApp {
        let run = seeded_app().runs[0].id.clone();
        view.run = run;
        reviewing(view)
    }

    fn paint(app: &mut TuiApp) -> String {
        render_app_to_text(app, 160, 40, &TuiTheme::plain_unicode())
    }

    fn armed(app: &TuiApp) -> Option<&ConfirmState> {
        app.plan_review.as_ref().and_then(|p| p.confirm.as_ref())
    }

    fn press(app: &mut TuiApp, key: char) -> Vec<Effect> {
        app.handle_key(KeyEvent::plain(KeyCode::Char(key)), false)
            .effects
    }

    fn type_into_field(app: &mut TuiApp, text: &str) {
        app.handle_key(
            KeyEvent::new(KeyCode::Char('u'), surco_tty::KeyModifiers::CONTROL),
            false,
        );
        for c in text.chars() {
            press(app, c);
        }
    }

    /// Scrolls the armed footer until every consequence was read, then presses Enter.
    fn confirm_after_reading(app: &mut TuiApp) -> Vec<Effect> {
        for _ in 0..64 {
            if armed(app).is_none_or(|c| c.read_all) {
                break;
            }
            app.handle_key(KeyEvent::plain(KeyCode::Down), false);
        }
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false)
            .effects
    }

    fn resolved_option(effects: &[Effect]) -> (&str, Option<&str>) {
        match effects {
            [Effect::ResolveDecision { option, text, .. }] => (option.as_str(), text.as_deref()),
            other => panic!("expected one decision.resolve, got {other:?}"),
        }
    }

    /// Both fixture views paint every line the fixture names, the drift block stands between the
    /// question and the options, the menu reads the labels without ids (a digit chooses here),
    /// and the grant's confirmation says its label and starts its field with the proposal.
    #[test]
    fn plan_review_paints_the_live_change_fixture_in_the_views_words() {
        for case in ["failure", "cap"] {
            let mut app = reviewing(live_change_view(case));
            let text = paint(&mut app);
            for line in live_change_lines(case, "lines") {
                assert!(
                    text.contains(&line),
                    "{case}: {line:?} is not on the screen:\n{text}"
                );
            }
        }

        let failure = live_change_view("failure");
        let drift = failure
            .config_drift
            .clone()
            .expect("the failure view carries a drift");
        let mut app = reviewing(failure.clone());
        let text = paint(&mut app);
        let row_of = |needle: &str| {
            text.lines()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} is not on the screen:\n{text}"))
        };
        assert!(row_of(&failure.question) < row_of(&drift.heading));
        assert!(row_of(&drift.heading) < row_of("1. retry as it was"));
        assert!(text.contains("2. apply the new runner from here"));
        assert!(
            !text.contains("(retry)") && !text.contains("(rebind)"),
            "a digit chooses on this screen, so the menu reads the label alone:\n{text}"
        );

        let mut app = reviewing(live_change_view("cap"));
        press(&mut app, '1');
        let text = paint(&mut app);
        assert!(
            text.contains("Confirm [1] grant this node 7m 30s more"),
            "{text}"
        );
        assert!(
            text.contains("grant this node 7m 30s more: 7m 30s"),
            "{text}"
        );
    }

    /// The screen holds none of the engine's sentences: a heading, a sentence, a label, a
    /// proposal and a missing `from` it has never seen read as the view gives them.
    #[test]
    fn plan_review_paints_words_it_has_never_seen_as_the_view_gives_them() {
        let mut failure = live_change_view("failure");
        let drift = failure.config_drift.as_mut().expect("drift");
        drift.heading = "Zq heading no screen holds:".into();
        drift.kept = Some("Zq sentence no screen holds.".into());
        drift.runners[0].from = None;
        failure.menu[1].label = Some("zq label no screen holds".into());
        let mut app = reviewing(failure);
        let text = paint(&mut app);
        for words in [
            "Zq heading no screen holds:",
            "Zq sentence no screen holds.",
            "2. zq label no screen holds",
            "runners.builder  (not in this run) -> antigravity / gemini-4-neon",
        ] {
            assert!(
                text.contains(words),
                "{words:?} is not on the screen:\n{text}"
            );
        }

        let mut cap = live_change_view("cap");
        cap.menu[0].label = Some("zq raise it".into());
        cap.menu[0].grant.as_mut().expect("grant").amount = "zq 3 fortnights".into();
        let mut app = reviewing(cap);
        assert!(paint(&mut app).contains("1. zq raise it"));
        press(&mut app, '1');
        let text = paint(&mut app);
        assert!(text.contains("Confirm [1] zq raise it"), "{text}");
        assert!(text.contains("zq raise it: zq 3 fortnights"), "{text}");
    }

    /// The field is sent as the person left it, trimmed; an empty field sends no text, which
    /// applies the proposal. The screen judges no number and no unit.
    #[test]
    fn a_grant_sends_its_field_as_left_trimmed_and_no_text_when_empty() {
        let cap = live_change_view("cap");
        for (typed, sent) in [
            (None, Some("7m 30s")),
            (Some(" 10m "), Some("10m")),
            (Some("lots"), Some("lots")),
            (Some(""), None),
        ] {
            let mut app = reviewing(cap.clone());
            press(&mut app, '1');
            assert_eq!(armed(&app).map(|c| c.answer_text.as_str()), Some("7m 30s"));
            if let Some(typed) = typed {
                type_into_field(&mut app, typed);
            }
            let effects = confirm_after_reading(&mut app);
            assert_eq!(
                resolved_option(&effects),
                ("grant", sent),
                "typed {typed:?}"
            );
        }
    }

    /// A refused amount comes back at its field with the engine's words and the person's text;
    /// a refused `rebind` shows its words at the decision. Both decisions stay open.
    #[test]
    fn a_refusal_shows_the_engines_words_at_the_decision_and_keeps_what_was_typed() {
        let cap = live_change_view("cap");
        let mut app = reviewing(cap.clone());
        press(&mut app, '1');
        type_into_field(&mut app, "lots");
        assert_eq!(
            resolved_option(&confirm_after_reading(&mut app)),
            ("grant", Some("lots"))
        );
        let words = "zq cannot read `lots` as a wall time, or none to grant the proposed 7m 30s";
        let _ = app.apply_news(News::DecisionResolveFailed {
            run_id: cap.run.clone(),
            decision_id: cap.id.clone(),
            error: ProtocolError::new(ErrorCode::Invalid, Some("grant_amount"), words),
        });
        let back = armed(&app).expect("the refused confirmation comes back");
        assert_eq!(back.answer_text.as_str(), "lots");
        let text = paint(&mut app);
        assert!(text.contains(words), "{text}");
        assert!(text.contains("grant this node 7m 30s more: lots"), "{text}");
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(app.last_error.is_none());
        type_into_field(&mut app, "10m");
        assert_eq!(
            resolved_option(&confirm_after_reading(&mut app)),
            ("grant", Some("10m"))
        );

        let failure = live_change_view("failure");
        let mut app = reviewing(failure.clone());
        press(&mut app, '2');
        assert_eq!(
            resolved_option(&confirm_after_reading(&mut app)),
            ("rebind", None)
        );
        let words = "zq the organization forbids provider antigravity; ask an administrator";
        let _ = app.apply_news(News::DecisionResolveFailed {
            run_id: failure.run.clone(),
            decision_id: failure.id.clone(),
            error: ProtocolError::new(ErrorCode::Refused, Some("runner_forbidden"), words),
        });
        assert_eq!(armed(&app).map(|c| c.entry.option.as_str()), Some("rebind"));
        let text = paint(&mut app);
        assert!(text.contains(words), "{text}");
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(app.plan_review.as_ref().is_some_and(|p| p.decision.open));
    }

    /// Asking for a withheld option reads the decision once; the fresh view arms it when it
    /// offers it, and says again why when it still withholds it, without reading again.
    #[test]
    fn a_withheld_rebind_asked_for_reads_the_decision_once_and_arms_when_offered() {
        let offered = live_change_view("failure");
        let reason = "zq runners.builder still names claude / opus; edit it to apply another";
        let mut withheld = offered.clone();
        withheld.config_drift = None;
        withheld.menu[1].offered = false;
        withheld.menu[1].not_offered_reason = Some(reason.into());
        let read = Effect::GetDecision {
            run_id: withheld.run.clone(),
            decision_id: withheld.id.clone(),
        };

        let mut app = reviewing(withheld.clone());
        assert_eq!(press(&mut app, '2'), vec![read.clone()]);
        assert!(armed(&app).is_none());
        assert!(paint(&mut app).contains(reason));
        let follow = app.apply_news(News::DecisionLoaded {
            decision: offered.clone(),
            revision: Some(5),
        });
        assert!(!follow.contains(&read), "one read per ask: {follow:?}");
        assert_eq!(armed(&app).map(|c| c.entry.option.as_str()), Some("rebind"));
        let text = paint(&mut app);
        assert!(
            text.contains("Confirm [2] apply the new runner from here"),
            "{text}"
        );

        let mut app = reviewing(withheld.clone());
        assert_eq!(press(&mut app, '2'), vec![read.clone()]);
        let follow = app.apply_news(News::DecisionLoaded {
            decision: withheld,
            revision: Some(5),
        });
        assert!(!follow.contains(&read), "one read per ask: {follow:?}");
        assert!(armed(&app).is_none());
        assert!(paint(&mut app).contains(reason));
    }

    /// No event tells a screen that a person edited a file: regaining focus reads the decision
    /// again, and the change it brings paints. Off Plan Review, offline or unfocused, nothing.
    #[test]
    fn regaining_focus_reads_the_decision_again_and_paints_the_change() {
        let fresh = live_change_view("failure");
        let mut stale = fresh.clone();
        stale.config_drift = None;
        stale.menu[1].offered = false;
        let read = Effect::GetDecision {
            run_id: stale.run.clone(),
            decision_id: stale.id.clone(),
        };
        let mut app = reviewing(stale);
        assert!(app.on_focus(false).is_empty());
        assert_eq!(app.on_focus(true), vec![read]);
        let _ = app.apply_news(News::DecisionLoaded {
            decision: fresh.clone(),
            revision: Some(4),
        });
        let text = paint(&mut app);
        for line in live_change_lines("failure", "lines") {
            assert!(
                text.contains(&line),
                "{line:?} is not on the screen:\n{text}"
            );
        }

        app.connection.connected = false;
        assert!(app.on_focus(true).is_empty());
        app.connection.connected = true;
        app.screen = ScreenId::RunMap;
        assert!(app.on_focus(true).is_empty());
    }

    /// After an answer the run screen says what the engine applied, which the answer's result
    /// carries: each `applied` row of a `rebind`, even where the configuration changed again
    /// after the decision was read, else the sentence of a `grant`, else the plain
    /// acknowledgement.
    #[test]
    fn after_an_answer_the_screen_says_what_the_engine_applied() {
        use yunta_protocol::methods::DecisionResolveResult;
        use yunta_protocol::views::{DecisionView, RunnerChangeView};

        let answer = |view: &DecisionView,
                      key: char,
                      sent: &str,
                      rebound: Vec<RunnerChangeView>,
                      granted: Option<String>| {
            let mut app = reviewing(view.clone());
            app.active_run = None;
            press(&mut app, key);
            assert_eq!(resolved_option(&confirm_after_reading(&mut app)).0, sent);
            let mut run = app.runs[0].clone();
            run.id = view.run.clone();
            run.decisions.clear();
            run.revision = 5;
            let _ = app.apply_news(News::DecisionResolved {
                decision_id: view.id.clone(),
                resolved: DecisionResolveResult {
                    run,
                    rebound,
                    granted,
                },
            });
            assert_eq!(app.screen, ScreenId::RunMap);
            app
        };

        let failure = live_change_view("failure");
        let shown = failure.config_drift.clone().expect("drift").runners;
        let mut app = answer(&failure, '2', "rebind", shown, None);
        let applied = live_change_lines("failure", "after_rebind");
        let text = paint(&mut app);
        for line in &applied {
            assert!(
                text.contains(line.as_str()),
                "{line:?} is not on the screen:\n{text}"
            );
        }

        let edited_again = RunnerChangeView {
            runner: yunta_domain::id::RunnerName::parse("builder").unwrap(),
            from: Some("claude / opus".into()),
            to: "zq / a runner the decision never showed".into(),
        };
        let mut app = answer(&failure, '2', "rebind", vec![edited_again], None);
        let text = paint(&mut app);
        assert!(
            text.contains(
                "applied runners.builder  claude / opus -> zq / a runner the decision never showed"
            ),
            "{text}"
        );
        assert!(!text.contains("antigravity / gemini-4-neon"), "{text}");

        let cap = live_change_view("cap");
        let granted = live_change_lines("cap", "after_grant");
        let mut app = answer(&cap, '1', "grant", Vec::new(), granted.first().cloned());
        let text = paint(&mut app);
        for line in &granted {
            assert!(
                text.contains(line.as_str()),
                "{line:?} is not on the screen:\n{text}"
            );
        }

        let mut app = answer(&failure, '1', "retry", Vec::new(), None);
        assert!(paint(&mut app).contains("Decision recorded."));
    }

    /// The quick grant raises the run's token budget by a fixed amount the engine reads; its
    /// key hints and its result line say it in the engine's sentence.
    #[test]
    fn the_quick_grant_says_what_it_raises_in_the_engines_sentence() {
        use yunta_domain::event::CapKind;

        let hint = yunta_domain::grant::offer(CapKind::Tokens, 500_000, None);
        let mut app = seeded_app();
        assert_eq!(app.screen, ScreenId::Runs);
        press(&mut app, ' ');
        let text = paint(&mut app);
        assert!(text.contains(&format!("g  {hint}")), "{text}");
        match press(&mut app, 'g').as_slice() {
            [Effect::GrantRun {
                cap: CapKind::Tokens,
                amount,
                ..
            }] => assert_eq!(CapKind::Tokens.notation().parse(amount), Ok(500_000)),
            other => panic!("expected one run.grant, got {other:?}"),
        }

        let mut app = seeded_app();
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert_eq!(app.screen, ScreenId::RunMap);
        press(&mut app, '?');
        assert!(paint(&mut app).contains(&hint));

        let granted = "zq granted the run a sentence the engine wrote";
        let run = app.runs[0].clone();
        let _ = app.apply_news(News::RunGranted(yunta_protocol::methods::RunGrantResult {
            run,
            granted: granted.into(),
        }));
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(!app.show_help);
        assert!(
            paint(&mut app).contains(granted),
            "the run screen says what `g` did"
        );
    }

    fn runner_change(runner: &str, from: Option<&str>, to: &str) -> RunnerChangeView {
        RunnerChangeView {
            runner: yunta_domain::id::RunnerName::parse(runner).unwrap(),
            from: from.map(String::from),
            to: to.into(),
        }
    }

    /// The run as the engine answers a resolution of its decision: it no longer waits on it.
    fn answered_run(app: &TuiApp) -> RunView {
        let mut run = app.runs[0].clone();
        run.decisions.clear();
        run.revision = 5;
        run
    }

    /// Every line a resolution applied reads on the run screen in the engine's order: each
    /// runner `rebind` applied and the sentence of what `grant` raised, all of them.
    ///
    /// Reached by: `crates/render/src/plan.rs`
    #[test]
    fn after_an_answer_the_run_screen_says_every_line_it_applied() {
        let failure = live_change_view("failure");
        let mut app = reviewing_its_run(failure.clone());
        press(&mut app, '2');
        assert_eq!(
            resolved_option(&confirm_after_reading(&mut app)).0,
            "rebind"
        );
        let run = answered_run(&app);
        let _ = app.apply_news(News::DecisionResolved {
            decision_id: failure.id.clone(),
            resolved: DecisionResolveResult {
                run,
                rebound: vec![
                    runner_change("builder", Some("claude / opus"), "codex / gpt-5.3-codex"),
                    runner_change("reviewer", None, "zq / zq-1"),
                ],
                granted: Some("zq granted node sort 7m 30s more of wall time".into()),
            },
        });
        assert_eq!(app.screen, ScreenId::RunMap);
        let text = paint(&mut app);
        for line in [
            "applied runners.builder  claude / opus -> codex / gpt-5.3-codex",
            "applied runners.reviewer  (not in this run) -> zq / zq-1",
            "zq granted node sort 7m 30s more of wall time",
        ] {
            assert!(
                text.contains(line),
                "{line:?} is not on the screen:\n{text}"
            );
        }
    }

    /// The message under a run header takes the rows its lines need on the smallest screen the
    /// terminal UI paints, up to its share of that screen, and a message that still does not
    /// fit says how many rows it leaves out instead of dropping them unsaid.
    #[test]
    fn a_long_message_about_a_run_reads_in_full_or_says_what_it_leaves_out() {
        let screen_after_applying = |runners: usize| {
            let failure = live_change_view("failure");
            let mut app = reviewing_its_run(failure.clone());
            press(&mut app, '2');
            assert_eq!(
                resolved_option(&confirm_after_reading(&mut app)).0,
                "rebind"
            );
            let run = answered_run(&app);
            let _ = app.apply_news(News::DecisionResolved {
                decision_id: failure.id.clone(),
                resolved: DecisionResolveResult {
                    run,
                    rebound: (1..=runners)
                        .map(|n| {
                            runner_change(&format!("seat{n}"), Some("claude / opus"), "zq / zq-1")
                        })
                        .collect(),
                    granted: None,
                },
            });
            render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode())
        };

        let fits = screen_after_applying(7);
        for n in 1..=7 {
            let row = format!("applied runners.seat{n}  claude / opus -> zq / zq-1");
            assert!(fits.contains(&row), "{row:?} is not on the screen:\n{fits}");
        }

        let cut = screen_after_applying(10);
        assert!(
            cut.contains("runners.seat7 ") && !cut.contains("runners.seat8 "),
            "the screen does not stop at its share:\n{cut}"
        );
        assert!(
            cut.contains("3 more rows"),
            "the screen does not say what it leaves out:\n{cut}"
        );
    }

    /// A refused resolution reads the decision again. The refusal's words stay at the field with
    /// what was typed while the fresh view still offers the option; when it no longer does, the
    /// confirmation closes and the words stay on the message line.
    #[test]
    fn a_refused_resolution_reads_the_decision_again_and_keeps_only_an_offer_that_holds() {
        let failure = live_change_view("failure");
        let read = Effect::GetDecision {
            run_id: failure.run.clone(),
            decision_id: failure.id.clone(),
        };
        let mut app = reviewing(failure.clone());
        press(&mut app, '2');
        assert_eq!(
            resolved_option(&confirm_after_reading(&mut app)).0,
            "rebind"
        );
        let words = "zq runners.builder names claude / opus again, so there is nothing to rebind";
        let follow = app.apply_news(News::DecisionResolveFailed {
            run_id: failure.run.clone(),
            decision_id: failure.id.clone(),
            error: ProtocolError::new(ErrorCode::Refused, Some("rebind_unchanged"), words),
        });
        assert_eq!(follow, vec![read], "a refusal reads the decision again");
        let mut withheld = failure.clone();
        withheld.config_drift = None;
        withheld.menu[1].offered = false;
        withheld.menu[1].not_offered_reason = Some("zq nothing to apply".into());
        let _ = app.apply_news(News::DecisionLoaded {
            decision: withheld,
            revision: Some(4),
        });
        assert!(armed(&app).is_none(), "the fresh view withholds rebind");
        let text = paint(&mut app);
        assert!(text.contains(words), "{text}");
        assert!(!text.contains("claude / opus -> antigravity"), "{text}");
        assert!(app
            .handle_key(KeyEvent::plain(KeyCode::Enter), false)
            .effects
            .is_empty());

        let cap = live_change_view("cap");
        let read = Effect::GetDecision {
            run_id: cap.run.clone(),
            decision_id: cap.id.clone(),
        };
        let mut app = reviewing(cap.clone());
        press(&mut app, '1');
        type_into_field(&mut app, "lots");
        assert_eq!(
            resolved_option(&confirm_after_reading(&mut app)),
            ("grant", Some("lots"))
        );
        let words = "zq cannot read `lots` as a wall time";
        let follow = app.apply_news(News::DecisionResolveFailed {
            run_id: cap.run.clone(),
            decision_id: cap.id.clone(),
            error: ProtocolError::new(ErrorCode::Invalid, Some("grant_amount"), words),
        });
        assert_eq!(follow, vec![read]);
        let _ = app.apply_news(News::DecisionLoaded {
            decision: cap,
            revision: Some(4),
        });
        assert_eq!(armed(&app).map(|c| c.answer_text.as_str()), Some("lots"));
        let text = paint(&mut app);
        assert!(text.contains(words), "{text}");
        assert!(text.contains("grant this node 7m 30s more: lots"), "{text}");
    }

    /// A refusal that arrives after the person left Plan Review shows where the person is: under
    /// the run's header on its screens, on the cockpit's message line on the runs list.
    #[test]
    fn a_refusal_after_leaving_plan_review_shows_on_the_screen_on_display() {
        let failure = live_change_view("failure");
        let words = "zq the organization forbids provider antigravity";
        for (leave, on) in [
            (&[KeyCode::Char('q')][..], ScreenId::RunMap),
            (&[KeyCode::Char('q'), KeyCode::Esc][..], ScreenId::Runs),
        ] {
            let mut app = reviewing_its_run(failure.clone());
            press(&mut app, '2');
            assert_eq!(
                resolved_option(&confirm_after_reading(&mut app)).0,
                "rebind"
            );
            for key in leave {
                app.handle_key(KeyEvent::plain(*key), false);
            }
            assert_eq!(app.screen, on);
            let decision = app.plan_review.as_ref().expect("review").decision.clone();
            let _ = app.apply_news(News::DecisionResolveFailed {
                run_id: decision.run,
                decision_id: decision.id,
                error: ProtocolError::new(ErrorCode::Refused, Some("runner_forbidden"), words),
            });
            let text = paint(&mut app);
            assert!(text.contains(words), "{on:?}:\n{text}");
        }
    }

    /// A message about a run shows under that run's header only, and goes when the person leaves
    /// its screens. A message about no run keeps its place in the cockpit header.
    #[test]
    fn a_message_about_a_run_shows_only_under_that_run_until_the_person_leaves() {
        let mut app = seeded_app();
        app.on_resize(160, 40);
        let (a, b) = (app.runs[0].clone(), app.runs[1].clone());
        let open = |app: &mut TuiApp, run: &RunView| {
            app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
            app.selected_run_id = Some(run.id.clone());
            app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert_eq!(app.screen, ScreenId::RunMap);
            assert_eq!(app.active_run.as_ref().map(|r| &r.id), Some(&run.id));
        };
        let granted = |app: &mut TuiApp, run: &RunView, words: &str| {
            let _ = app.apply_news(News::RunGranted(yunta_protocol::methods::RunGrantResult {
                run: run.clone(),
                granted: words.into(),
            }));
        };

        open(&mut app, &a);
        granted(&mut app, &a, "zq granted run a more");
        assert!(paint(&mut app).contains("zq granted run a more"));
        open(&mut app, &b);
        assert!(!paint(&mut app).contains("zq granted run a more"));
        open(&mut app, &a);
        assert!(
            !paint(&mut app).contains("zq granted run a more"),
            "a message does not outlive leaving its run's screens"
        );

        open(&mut app, &b);
        granted(&mut app, &a, "zq granted run a while b shows");
        assert!(!paint(&mut app).contains("zq granted run a while b shows"));

        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        app.notice = Some("zq a notice about no run".into());
        assert!(paint(&mut app).contains("zq a notice about no run"));
        open(&mut app, &a);
        assert!(!paint(&mut app).contains("zq a notice about no run"));
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(paint(&mut app).contains("zq a notice about no run"));
    }

    /// A press on a withheld option whose read fails is forgotten, and a fresh read never arms the
    /// asked option over a confirmation the person armed meanwhile.
    #[test]
    fn a_withheld_ask_is_forgotten_when_its_read_fails_or_the_person_armed_another() {
        let offered = live_change_view("failure");
        let mut withheld = offered.clone();
        withheld.config_drift = None;
        withheld.menu[1].offered = false;
        withheld.menu[1].not_offered_reason = Some("zq nothing to apply".into());

        let mut app = reviewing(withheld.clone());
        assert_eq!(press(&mut app, '2').len(), 1);
        let _ = app.apply_news(News::DecisionReadFailed {
            decision_id: withheld.id.clone(),
            error: ProtocolError::new(ErrorCode::Unavailable, None, "zq the daemon hiccuped"),
        });
        let _ = app.on_focus(true);
        let _ = app.apply_news(News::DecisionLoaded {
            decision: offered.clone(),
            revision: Some(4),
        });
        assert!(armed(&app).is_none(), "nobody asked again");

        let mut app = reviewing(withheld);
        assert_eq!(press(&mut app, '2').len(), 1);
        press(&mut app, '1');
        assert_eq!(armed(&app).map(|c| c.entry.option.as_str()), Some("retry"));
        let _ = app.apply_news(News::DecisionLoaded {
            decision: offered,
            revision: Some(4),
        });
        assert_ne!(armed(&app).map(|c| c.entry.option.as_str()), Some("rebind"));
    }

    /// The footer that asks to read the remaining consequences names keys that scroll in the
    /// state the person is in: `j` and `k` type into a field that holds text.
    ///
    /// Reached by: `crates/render/src/plan.rs`
    #[test]
    fn the_confirmation_footer_names_keys_that_scroll_in_the_state_the_person_is_in() {
        let paint_small =
            |app: &mut TuiApp| render_app_to_text(app, 60, 24, &TuiTheme::plain_unicode());
        let asks = |text: &str| {
            text.lines()
                .find(|row| row.contains("Read remaining consequences"))
                .map(str::to_string)
        };
        let mut cap = live_change_view("cap");
        for n in 0..2 {
            cap.findings.push(yunta_protocol::views::FindingView {
                id: format!("f{n}"),
                severity: yunta_domain::document::FindingSeverity::Major,
                summary: "zq an open finding long enough to wrap in a narrow footer".into(),
                location: None,
                settled: false,
                proposed_criterion: None,
                answer: None,
            });
        }
        let mut app = reviewing(cap);
        app.on_resize(60, 24);
        press(&mut app, '1');
        let text = paint_small(&mut app);
        let footer = asks(&text).expect("the consequences overflow a 24-row footer");
        assert!(
            !footer.contains("j/k"),
            "the field holds the proposal:\n{text}"
        );
        assert!(footer.contains("Up/Down"), "{text}");
        let before = armed(&app).map(ConfirmState::remaining_lines);
        app.handle_key(KeyEvent::plain(KeyCode::Down), false);
        assert!(armed(&app).map(ConfirmState::remaining_lines) < before);
        assert_eq!(armed(&app).map(|c| c.answer_text.as_str()), Some("7m 30s"));

        type_into_field(&mut app, "");
        app.handle_key(KeyEvent::plain(KeyCode::Up), false);
        let text = paint_small(&mut app);
        let footer = asks(&text).expect("unread consequences remain");
        assert!(footer.contains("j/k"), "{text}");
        let before = armed(&app).map(ConfirmState::remaining_lines);
        press(&mut app, 'j');
        assert!(armed(&app).map(ConfirmState::remaining_lines) < before);
        assert_eq!(armed(&app).map(|c| c.answer_text.as_str()), Some(""));
    }

    /// Whatever order the replies land in, the screen ends on a read asked after the person came
    /// back: a focus while another read is in flight, or while the stream resyncs, reads again
    /// once that read landed or the stream caught up.
    #[test]
    fn a_read_owed_while_another_is_in_flight_or_the_stream_resyncs_runs_when_it_catches_up() {
        let fresh = live_change_view("failure");
        let mut stale = fresh.clone();
        stale.config_drift = None;
        stale.menu[1].offered = false;
        stale.menu[1].not_offered_reason = Some("zq nothing to apply".into());
        let drift_row = "runners.builder  claude / opus -> antigravity / gemini-4-neon";
        // Each read returns what the decision says when the daemon serves it: before the edit, or
        // after. Two reads in flight land newest first.
        let reads_in = |effects: Vec<Effect>, view: &yunta_protocol::views::DecisionView| {
            effects
                .into_iter()
                .filter(|e| matches!(e, Effect::GetDecision { .. }))
                .map(|_| view.clone())
                .collect::<Vec<_>>()
        };

        let mut app = reviewing(stale.clone());
        let mut in_flight = reads_in(press(&mut app, '2'), &stale);
        in_flight.extend(reads_in(app.on_focus(true), &fresh));
        while let Some(view) = in_flight.pop() {
            let follow = app.apply_news(News::DecisionLoaded {
                decision: view,
                revision: Some(4),
            });
            in_flight.extend(reads_in(follow, &fresh));
        }
        let text = paint(&mut app);
        assert!(
            text.contains(drift_row),
            "the edit is on the screen:\n{text}"
        );

        let mut app = reviewing(stale);
        app.connection.resyncing = true;
        let mut in_flight = reads_in(app.on_focus(true), &fresh);
        in_flight.extend(reads_in(
            app.apply_news(News::ConnectionChanged {
                connected: true,
                resyncing: false,
                detail: None,
            }),
            &fresh,
        ));
        while let Some(view) = in_flight.pop() {
            let follow = app.apply_news(News::DecisionLoaded {
                decision: view,
                revision: Some(4),
            });
            in_flight.extend(reads_in(follow, &fresh));
        }
        let text = paint(&mut app);
        assert!(
            text.contains(drift_row),
            "the edit is on the screen:\n{text}"
        );
    }
}
