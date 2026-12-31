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
//! - `questions` keeps what the daemon told since each question it has not answered, so a late
//!   answer takes back nothing.
//! - [`run_calls`]: what the window of a run asks the daemon for.
//! - [`settings`]: CLI and TUI choices and readable field values.
//! - `settings_calls` keeps shared defaults and project exceptions on their respective methods.
//! - [`state`]: deterministic [`TuiApp`] state machine testable headlessly against
//!   `ratatui::backend::TestBackend`.
//! - [`editor`]: foreground `$VISUAL`/`$EDITOR` controller with span-accurate YAML diagnostics.
//! - [`secondary_state`]: state models for Health, Knowledge, Migrations, command palette, and editor recovery.
//! - [`views`]: Ratatui screen renderers, one for each [`ScreenId`], plus the `:` palette and `?`
//!   keymap overlays.
//! - [`runtime`]: live terminal host (`run_tui`, `run_tui_with_initial_view`) and
//!   [`DaemonPerformer`] subscription pump.

pub mod backend;
pub mod editor;
pub mod geometry;
mod inbox;
pub mod intent;
mod questions;
pub mod run_calls;
pub mod runtime;
pub mod secondary_state;
pub mod settings;
pub use yunta_render::settings_calls;
pub mod state;
pub mod theme;
// The pictures use the rest of it, and they are of Unix alone.
#[cfg_attr(not(unix), allow(dead_code))]
#[cfg(test)]
mod usage_cases;
pub mod views;

pub use editor::{EditorOutcome, EditorRequest, EditorSpanDiagnostic, EditorTarget};
pub use intent::{decode_push_notification, Effect, News, PushOutcome, SettingsScope};
pub use run_calls::RunCall;
pub use runtime::{
    execute_effect, run_tui, run_tui_with_initial_view, run_tui_with_options, DaemonPerformer,
    TransportEvent, TuiError, TuiTransport,
};
pub use secondary_state::{
    EditorRecoveryState, HealthMetricRow, HealthState, KnowledgeState, KnowledgeTab,
    MigrationConfirmState, MigrationsState, PaletteAction, PaletteItem, PaletteState,
};
pub use state::{seeded_app, InitialView, ScreenId, TuiApp, TuiExit, WorkTab};
pub use theme::TuiTheme;

#[cfg(test)]
mod tests {
    use super::*;
    use surco_tty::{KeyCode, KeyEvent};
    use yunta_protocol::error::{ErrorCode, ProtocolError};

    use crate::geometry::display_width;
    use crate::usage_cases::from_the_cache;
    use crate::views::{buffer_to_plain_lines, render_app_to_buffer, render_app_to_text};
    use yunta_domain::spend::Usd;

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
    fn settings_create_a_command_and_extend_command_shorthand() {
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
        press_code(&mut app, KeyCode::Char('c'));
        typed(&mut app, "lint");
        press_code(&mut app, KeyCode::Enter);
        typed(&mut app, "cargo clippy");
        let effects = press_code(&mut app, KeyCode::Enter);
        assert!(
            matches!(effects.as_slice(), [Effect::PreviewSettings { .. }]),
            "{:?}",
            app.project_config.fields.error
        );
        press_code(&mut app, KeyCode::Home);
        let path = ["commands", "test", "repeatable"];
        for _ in 0..30 {
            if app.project_config.fields.selected().unwrap().path == path {
                break;
            }
            press_code(&mut app, KeyCode::Down);
        }
        assert_eq!(app.project_config.fields.selected().unwrap().path, path);
        press_code(&mut app, KeyCode::Enter);
        let values = &app.project_config.fields.form.as_ref().unwrap().values;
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
            initial.contains("Inbox") && initial.contains("2 cases need your attention"),
            "{initial}"
        );
        assert!(initial.contains("Stopped by a person"));
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        runs[0].decisions[1].expires_at = Some(Timestamp::from_millis(100));
        runs[0].revision += 1;
        app.apply_news(News::RunsLoaded(runs));
        let inbox = app.inbox();
        let selected = inbox.rows[inbox.selected].decision;
        assert_eq!(selected.map(|decision| &decision.id), Some(&second.id));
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
            view.contains("Waiting for an operator") && view.contains("Nothing needs your action"),
            "{view}"
        );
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
    fn inbox_undo_restores_the_case_and_ignores_a_late_answer() {
        let mut app = seeded_app();
        app.screen = ScreenId::Inbox;
        let asked = press_code(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, ScreenId::Run);
        press_code(&mut app, KeyCode::Esc);
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        let selected = app.inbox_selection.clone();
        let run = app.runs[0].clone();
        for effect in asked {
            if effect.method() == yunta_protocol::methods::Method::RunGet {
                app.apply_news(effect.decode_response(serde_json::json!(run)));
            }
        }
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
    fn a_run_is_found_by_its_target_and_shows_it_at_a_small_size() {
        let mut app = seeded_app();
        let target = billing_target();
        let run = app.runs.first_mut().unwrap();
        run.target = Some(target);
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

            // New run
            app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
            let new_run = assert_exact_grid_geometry(&mut app, cols, rows, &theme);
            assert!(new_run.contains("New run") && new_run.contains("fragua"));

            app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
            app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
            app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
            assert_eq!(app.screen, ScreenId::Run);
            assert_exact_grid_geometry(&mut app, cols, rows, &theme);
        }
    }

    #[test]
    fn ascii_and_monochrome_fallback_render_cleanly_without_any_non_ascii_glyphs() {
        let mut app = seeded_app();
        let ascii_theme = TuiTheme::plain_ascii();
        press_code(&mut app, KeyCode::Enter);

        for screen in [
            ScreenId::Run,
            ScreenId::Runs,
            ScreenId::Inbox,
            ScreenId::NewRun,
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

        for screen in [ScreenId::Run, ScreenId::Runs, ScreenId::Settings] {
            app.screen = screen;
            app.notice = Some("Draft updated · w saves this layer.".into());
            let txt = assert_exact_grid_geometry(&mut app, 80, 24, &ascii_theme);
            assert!(txt.is_ascii(), "{screen:?} with a notice:\n{txt}");
        }
    }

    #[test]
    fn a_decision_somebody_else_answers_leaves_the_lists_of_what_needs_you() {
        let mut app = seeded_app();
        let mut snapshot = app.runs.clone();
        snapshot[0].decisions[0].can_resolve = Some(false);
        app.apply_news(News::RunsLoaded(snapshot));
        app.screen = ScreenId::Inbox;
        let inbox = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(inbox.contains("Nothing needs your action"), "{inbox}");
        app.screen = ScreenId::Runs;
        let work = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_unicode());
        assert!(
            work.contains("Waiting for an approver 1") && !work.contains("Needs you"),
            "{work}"
        );
    }

    #[test]
    fn a_failure_needs_you_only_while_its_decision_is_open() {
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
            sign: None,
            at: Timestamp::from_millis(0),
            kind: FailureKind::Command,
            exit_code: Some(7),
        });
        app.apply_news(News::RunsLoaded(vec![run.clone()]));
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("In progress") && text.contains("Nothing needs your action"),
            "{text}"
        );
        run.status = RunStatus::Waiting;
        run.revision += 1;
        run.decisions.push(decision);
        app.apply_news(News::RunsLoaded(vec![run.clone(), run.clone()]));
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("1 case needs your attention · ✕ 1 failed")
                && text.contains("approve-plan · Command failed  "),
            "{text}"
        );
        let text = assert_exact_grid_geometry(&mut app, 120, 35, &theme);
        assert!(
            text.contains("approve-plan · Command fai… █")
                && text.contains("Command failed · Exit 7"),
            "{text}"
        );
        run.revision += 1;
        run.status = RunStatus::Stopped;
        run.stop_reason = Some(StopReason::Person);
        run.decisions[0].open = false;
        app.screen = ScreenId::Inbox;
        app.apply_news(News::RunsLoaded(vec![run.clone()]));
        let text = assert_exact_grid_geometry(&mut app, 120, 35, &theme);
        assert!(
            text.contains("Nothing needs your action    1 run stopped by a person"),
            "{text}"
        );
        let narrow = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(narrow.contains("Stopped by a person"), "{narrow}");
        run.revision += 1;
        run.stop_reason = Some(StopReason::EngineFault {
            fault_id: "f1".into(),
        });
        app.apply_news(News::RunUpdated(run));
        assert_eq!(app.inbox().cases.total(), 1);
        assert_eq!(app.inbox().stopped_by_a_person, 0, "it is counted once");
        let text = assert_exact_grid_geometry(&mut app, 60, 24, &theme);
        assert!(
            text.contains("1 case needs your attention") && !text.contains("by a person"),
            "{text}"
        );
    }

    /// The run preview identifies the active agent profile even when the review role has a different name.
    /// Reached by: `crates/render/src/relay.rs`, `crates/tui/src/views/runs.rs`
    #[cfg(unix)]
    #[test]
    fn agent_profile_icons_keep_the_active_reviewer_and_its_model_in_the_run_preview() {
        let mut run = yunta_testkit::run_thread::RecordedRun::in_state("beside_reviewing")
            .unwrap()
            .run;
        let agent = run.sessions.iter_mut().find(|s| s.active).unwrap();
        agent.agent_profile = "rescue".into();
        agent.icon = Some(yunta_domain::config::AgentProfileIcon::Fox);
        let mut app = seeded_app();
        app.runs.clear();
        app.apply_news(News::RunsLoaded(vec![run]));
        app.screen = ScreenId::Runs;
        app.show_all_runs = true;
        let grid = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_ascii());
        assert!(grid.contains("review / [Fox] rescue - reviewer"), "{grid}");
        assert!(grid.contains("Opus 5.6"), "{grid}");
    }

    /// Reached by: `crates/render/src/views.rs`, `crates/domain/src/mark.rs`, `crates/domain/src/breakdown.rs`
    #[test]
    fn runs_stand_in_groups_that_count_what_failed() {
        use yunta_domain::event::{DecisionKind, RunStatus, StopReason};
        use yunta_domain::id::RunId;
        let mut app = seeded_app();
        let waiting = app.runs[0].clone();
        let at = |nth: u64, change: &dyn Fn(&mut yunta_protocol::views::RunView)| {
            let mut run = waiting.clone();
            run.id = RunId::from_parts(1_700_000_000_000 + nth, u128::from(nth));
            run.request = None;
            change(&mut run);
            run
        };
        let runs = vec![
            at(1, &|run| {
                run.status = RunStatus::Stopped;
                run.stop_reason = Some(StopReason::Person);
                run.decisions.clear();
            }),
            at(2, &|_| {}),
            at(3, &|run| run.decisions[0].kind = DecisionKind::Failure),
            at(4, &|run| run.decisions[0].can_resolve = Some(false)),
        ];
        app.runs.clear();
        app.apply_news(News::RunsLoaded(runs));
        app.screen = ScreenId::Runs;
        let text = assert_exact_grid_geometry(&mut app, 120, 35, &TuiTheme::plain_unicode());
        let mut rest = text.as_str();
        for title in [
            "Needs you 2  ✕ 1 failed",
            "Waiting for an approver 1",
            "Stopped 1",
        ] {
            let at = rest.find(title);
            let at = at.unwrap_or_else(|| panic!("{title} is not next in\n{text}"));
            rest = &rest[at + title.len()..];
        }
        app.screen = ScreenId::Inbox;
        let text = assert_exact_grid_geometry(&mut app, 120, 35, &TuiTheme::plain_unicode());
        assert!(text.contains("1 run stopped by a person"), "{text}");
        let said = text.matches("stopped").count();
        assert_eq!(said, 1, "a row repeats the word of its heading\n{text}");
    }

    #[test]
    fn runs_loaded_preserves_newer_revisions() {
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
    }

    fn smallest_screen(app: &mut TuiApp) -> String {
        assert_exact_grid_geometry(app, 60, 24, &TuiTheme::plain_unicode())
    }

    /// Navigation leaves the message in place. Only the details show recovery steps and metadata.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/mod.rs`, `crates/tui/src/views/runs.rs`
    #[test]
    fn error_details_show_the_fix_and_public_metadata() {
        let mut app = seeded_app();
        let problem = "Could not schedule the workflow run because every worker slot in the finance pool is currently occupied.";
        app.apply_news(News::Error(
            ProtocolError::new(ErrorCode::Conflict, Some("worker_pool_full"), problem)
                .with_fix("Wait for a running job to finish or expand pool capacity.")
                .with_fault_id("flt_tui_123")
                .with_data(serde_json::json!({ "hidden_repo": "secret-finance-repo" })),
        ));
        press_code(&mut app, KeyCode::Char('j'));
        let collapsed = smallest_screen(&mut app);
        assert!(collapsed.contains("every worker"), "{collapsed}");
        assert!(
            collapsed.contains("finance pool is currently occupied."),
            "{collapsed}"
        );
        assert!(
            !collapsed.contains("worker_pool_full") && !collapsed.contains("secret-finance-repo")
        );

        typed(&mut app, "E");
        let expanded = assert_exact_grid_geometry(&mut app, 80, 24, &TuiTheme::plain_unicode());
        assert!(expanded.contains("Error Details"), "{expanded}");
        assert!(expanded.contains("expand pool capacity"), "{expanded}");
        assert!(expanded.contains("code: conflict"), "{expanded}");
        assert!(expanded.contains("rule: worker_pool_full"), "{expanded}");
        assert!(expanded.contains("fault_id: flt_tui_123"), "{expanded}");
        assert!(!expanded.contains("secret-finance-repo"), "{expanded}");

        typed(&mut app, "E");
        assert_eq!(smallest_screen(&mut app), collapsed);
        typed(&mut app, "X");
        assert!(!smallest_screen(&mut app).contains("every worker"));
    }

    /// Reached by: `crates/tui/src/state.rs`
    #[test]
    fn a_run_refresh_clears_the_offline_notice() {
        let mut app = seeded_app();
        app.apply_news(News::Error(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("daemon_offline"),
            "The daemon is temporarily unreachable.",
        )));
        assert!(smallest_screen(&mut app).contains("temporarily unreachable"));
        app.apply_news(News::RunsLoaded(app.runs.clone()));
        assert!(!smallest_screen(&mut app).contains("temporarily unreachable"));
    }

    /// A long error still leaves a way to read the fix and report the fault.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/mod.rs`, `crates/tui/src/views/runs.rs`
    #[test]
    fn error_details_scroll_to_the_fix_and_fault_on_the_smallest_terminal() {
        let mut app = seeded_app();
        app.apply_news(News::Error(
            ProtocolError::internal(format!("Cannot start.\n{}", "Missing input.\n".repeat(32)))
                .with_fix("Review the inputs.")
                .with_fault_id("flt_missing_input")
                .with_data(serde_json::json!({"private": "hidden-repo"})),
        ));
        let summary = smallest_screen(&mut app);
        typed(&mut app, "E");
        let top = smallest_screen(&mut app);
        assert!(top.contains("Cannot start."), "{top}");
        assert!(!top.contains("flt_missing_input"), "{top}");
        press_code(&mut app, KeyCode::End);
        let end = smallest_screen(&mut app);
        assert!(end.contains("Review the inputs."), "{end}");
        assert!(end.contains("fault_id: flt_missing_input"), "{end}");
        assert!(!end.contains("hidden-repo"), "{end}");
        for page in [&top, &end] {
            assert!(
                page.contains("scroll") && page.contains("Esc/X dismiss"),
                "{page}"
            );
        }
        press_code(&mut app, KeyCode::PageUp);
        assert!(!smallest_screen(&mut app).contains("flt_missing_input"));
        press_code(&mut app, KeyCode::Home);
        assert_eq!(smallest_screen(&mut app), top);
        typed(&mut app, "GE");
        assert_eq!(smallest_screen(&mut app), summary);
        assert!(summary.contains("E details"), "{summary}");
        typed(&mut app, "E");
        assert_eq!(smallest_screen(&mut app), top);
    }

    /// The filter owns letters while editing and Escape while applied.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/runs.rs`
    #[test]
    fn error_keys_follow_the_filter() {
        let mut app = seeded_app();
        app.apply_news(News::Error(ProtocolError::internal("Check failed.")));
        typed(&mut app, "/fragua");
        let typing = smallest_screen(&mut app);
        assert!(
            !typing.contains("E details") && !typing.contains("X dismiss"),
            "{typing}"
        );
        press_code(&mut app, KeyCode::Enter);
        let filtered = smallest_screen(&mut app);
        assert!(
            filtered.contains("X dismiss") && !filtered.contains("Esc/X"),
            "{filtered}"
        );
        press_code(&mut app, KeyCode::Esc);
        let cleared = smallest_screen(&mut app);
        assert!(cleared.contains("Esc/X dismiss"), "{cleared}");
        press_code(&mut app, KeyCode::Esc);
        assert!(!smallest_screen(&mut app).contains("Check failed."));
    }

    /// An error stays visible on every work tab.
    /// Reached by: `crates/tui/src/views/mod.rs`, `crates/tui/src/views/runs.rs`
    #[test]
    fn error_notices_reach_queue_and_initiatives() {
        for tab in [WorkTab::Queue, WorkTab::Initiatives] {
            let mut app = seeded_app();
            app.work_tab = tab;
            app.apply_news(News::Error(ProtocolError::internal("Check failed.")));
            let text = assert_exact_grid_geometry(&mut app, 60, 24, &TuiTheme::plain_ascii());
            assert!(
                text.contains("Check failed.") && text.contains("E details"),
                "{text}"
            );
        }
    }

    /// Confirming or cancelling a command preserves an unrelated failure.
    /// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/mod.rs`, `crates/tui/src/views/migrations.rs`
    #[test]
    fn error_notices_survive_unrelated_confirmations() {
        for key in [KeyCode::Esc, KeyCode::Enter] {
            let mut app = seeded_app();
            app.apply_news(News::Error(ProtocolError::internal("Check failed.")));
            typed(&mut app, "c");
            assert!(app.lifecycle_confirm.is_some());
            press_code(&mut app, key);
            assert!(app.lifecycle_confirm.is_none());
            let text = smallest_screen(&mut app);
            assert!(text.contains("Check failed."), "{key:?}\n{text}");
        }

        let mut app = seeded_app();
        app.screen = ScreenId::Migrations;
        app.on_focus(true);
        app.apply_news(News::Error(ProtocolError::internal("Check failed.")));
        app.migrations.confirm = Some(MigrationConfirmState::new(
            vec!["schema".into()],
            false,
            Default::default(),
            vec!["Rebuild the index.".into()],
            app.viewport,
        ));
        let confirm = smallest_screen(&mut app);
        assert!(
            confirm.contains("Rebuild the index.") && confirm.contains("Enter to apply"),
            "{confirm}"
        );
        assert!(matches!(
            press_code(&mut app, KeyCode::Enter).as_slice(),
            [Effect::ApplyMigrations { .. }]
        ));
        let text = smallest_screen(&mut app);
        assert!(text.contains("Check failed."), "{text}");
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
                repeat_visits: yunta_domain::visits::RepeatVisits {
                    after_failure: 2,
                    sent_back: 1,
                },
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
                cost: Usd::from_micros(50_400_000),
                tokens: 180_000_000,
                unpriced_tokens: 1_500_000,
                input_tokens: 160_000_000,
                cache_read_tokens: 112_000_000,
                avg_cost_per_run: Usd::from_micros(4_200_000),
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
        assert!(inspected.contains("Inspect Flow waiting for an answer"));
        assert!(inspected.contains("gaps"));

        // ASCII theme keeps Health 100% ASCII with zero Braille leak.
        let asc = TuiTheme::plain_ascii();
        let grid_asc = assert_exact_grid_geometry(&mut app, 60, 24, &asc);
        assert!(
            grid_asc.is_ascii(),
            "Health ASCII view leaked non-ASCII:\n{grid_asc}"
        );
        for whole in [
            "waiting for an answer        1",
            "repeats & findings         3/2",
        ] {
            assert!(grid_asc.contains(whole), "{whole}:\n{grid_asc}");
        }
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('j')), false);
        let opened = assert_exact_grid_geometry(&mut app, 60, 24, &asc);
        let why = "repeat visits  3: 2 after a failure, 1 sent back";
        assert!(opened.contains(why), "{why}:\n{opened}");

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
                ScreenId::NewRun,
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
    fn health_metrics_derive_real_per_run_buckets_and_true_bucket_mean() {
        let mut app = seeded_app();
        let template = app.runs[0].clone();
        app.runs.clear();
        // 32 runs -> 2 runs per bucket across 16 buckets; bucket 0 read 80% and 40% of its input from the cache -> exact 60.0% mean.
        for idx in 0u64..32 {
            let mut run = template.clone();
            run.id = yunta_domain::id::RunId::from_parts(
                1_700_000_000_000 + idx * 1000,
                u128::from(idx + 1),
            );
            let from_cache = match idx {
                0 => 800,
                1 => 400,
                _ => 500,
            };
            run.usage = from_the_cache("2", 1_000, from_cache);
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
            .find(|r| r.name == "cache reads")
            .expect("cache reads row");
        assert_eq!(cache_row.buckets[0], Some(60.0));
        assert_eq!(cache_row.buckets[1], Some(50.0));
        let clean_row = rows
            .iter()
            .find(|r| r.name == "clean delivery")
            .expect("clean delivery row");
        assert_eq!(clean_row.buckets[0], Some(100.0));
        assert_eq!(clean_row.buckets[15], Some(0.0));
        // `cost per run` bucket must be the per-bucket mean ($2), NOT sum ($4)!
        let cost_row = rows
            .iter()
            .find(|r| r.name == "cost per run")
            .expect("cost per run row");
        assert_eq!(cost_row.buckets[0], Some(2.0));
        assert_eq!(cost_row.buckets[15], Some(2.0));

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
        // 1. Agent workflow YAML with role name not in Config::default() passes local syntax check.
        let agent_yaml = "\
version: 1
description: custom role agent workflow
nodes:
  plan:
    kind: agent
    role: custom-claude
    prompt: Draft the implementation plan
";
        assert!(
            crate::editor::extract_workflow_syntax_diagnostics(agent_yaml).is_empty(),
            "local syntax check must never fail on custom roles outside Config::default()"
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

        // 3. Ctrl+O on a workflow of the New run list opens that one, and never the picked one.
        let mut app = seeded_app();
        let mut workflows = app.workflows.clone();
        workflows.push(yunta_protocol::views::WorkflowSummaryView {
            inputs: Vec::new(),
            name: "second-wf".into(),
            description: "Second".into(),
            place: yunta_protocol::views::WorkflowPlace::Project,
            node_count: 1,
            has_agents: true,
        });
        app.apply_news(News::WorkflowsLoaded {
            project: None,
            workflows,
        });
        app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('/')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Down), false);
        let edit = KeyEvent {
            modifiers: surco_tty::KeyModifiers::CONTROL,
            ..KeyEvent::plain(KeyCode::Char('o'))
        };
        let edit_out = app.handle_key(edit, false);
        assert!(
            app.take_pending_editor_request().is_none(),
            "must fetch second-wf before opening editor"
        );
        assert!(edit_out
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetWorkflow { name } if name == "second-wf")));
        assert_eq!(app.pending_workflow_edit.as_deref(), Some("second-wf"));
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);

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

        // 5. A paste while the palette is open over a run goes to the palette, not to the run.
        app.project_config.saving = false;
        app.screen = ScreenId::Runs;
        app.handle_key(KeyEvent::plain(KeyCode::Enter), false);
        assert_eq!(app.screen, ScreenId::Run);
        app.handle_key(KeyEvent::plain(KeyCode::Char(':')), false);
        assert!(app.palette.open);
        let pasted = app.handle_paste("health");
        assert!(pasted.handled);
        assert_eq!(app.palette.query.as_str(), "health");
    }

    #[test]
    fn a_conflict_a_failed_save_and_a_resync_keep_what_was_edited() {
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
            conflict_notice: Some("Save conflict".into()),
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

        // 3. A list of runs does not end a resync; the connection that caught up does.
        let mut app2 = seeded_app();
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
    }

    #[test]
    fn settings_refresh_retries_a_resync() {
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
    }

    #[test]
    fn settings_and_migrations_take_changes_from_an_admin_alone() {
        use yunta_protocol::methods::Role;
        use yunta_protocol::views::{
            MigrationDomain, MigrationPlanView, MigrationRisk, MigrationSeverity,
            PendingMigrationView,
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

            // 1. Project Settings open to read.
            app.handle_key(KeyEvent::plain(KeyCode::Char('S')), false);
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
            .any(|e| matches!(e, Effect::PreviewProjectInit { .. })));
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
                preview: "--- .yunta/config.yaml\n+++ .yunta/config.yaml\n@@ -2,3 +2,2 @@\n agent_profiles:\n-  model: claude-sonnet-4-6\n".into(),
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
            .any(|e| matches!(e, Effect::ListWorkflows { .. })));
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|n| n.contains("Applied 1 migration; Maintenance Mode cleared.")),
            "clear transition must preserve applied-count notice"
        );

        // 4. Entering Maintenance Mode while a person writes on New run leaves them there, and what
        // they type never arms or applies a migration.
        app.handle_key(KeyEvent::plain(KeyCode::Char('1')), false);
        app.handle_key(KeyEvent::plain(KeyCode::Char('s')), false);
        let _ = app.apply_news(News::DaemonStatus(maint_status.clone()));
        assert_eq!(
            app.screen,
            ScreenId::NewRun,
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

    /// Reached by: `crates/render/src/views.rs`, `crates/testkit/data/model_picker_script.json`
    #[cfg(unix)]
    #[test]
    fn providers_says_each_list_by_family_and_why_there_is_none() {
        use yunta_domain::model::{ModelFamily, ModelRule};
        use yunta_protocol::methods::Refresh;
        use yunta_protocol::views::AgentProfileModelView;
        use yunta_testkit::model_picker::{CaseLists, ListChange, ModelPickerScript};

        let script = ModelPickerScript::load().expect("the model picker script parses");
        let not_installed = yunta_protocol::views::LaunchIssueView {
            code: "provider_binary_not_found".into(),
            message: "`codex` is not on `PATH`".into(),
            fix: "install the CLI".into(),
        };
        let mut statuses = script.statuses(&[("codex".to_string(), not_installed)].into());
        let latest = AgentProfileModelView {
            icon: None,
            rule: ModelRule::Latest {
                family: ModelFamily {
                    id: "opus".into(),
                    name: "Opus".into(),
                },
            },
            label: "Latest Opus".into(),
            today: None,
            newer: None,
            from_starter: false,
        };
        let reviewer = AgentProfileModelView {
            icon: Some(yunta_domain::config::AgentProfileIcon::Owl),
            ..latest.clone()
        };
        statuses[0].agent_profile_models = [
            ("builder".to_string(), latest),
            ("reviewer".to_string(), reviewer),
        ]
        .into();
        let changes = CaseLists {
            changes: [
                (
                    "claude".to_string(),
                    ListChange {
                        refused: Some(vec!["claude-sonnet-5-6".into()]),
                        ran_out_ms_ago: Some(20 * 60 * 1000),
                        ..ListChange::default()
                    },
                ),
                (
                    "codex".to_string(),
                    ListChange {
                        missing: true,
                        note: Some("Codex did not answer in time.".into()),
                        ..ListChange::default()
                    },
                ),
            ]
            .into(),
            ..CaseLists::default()
        };

        let mut app = seeded_app();
        app.now = script.now;
        let asked = app.handle_key(KeyEvent::plain(KeyCode::Char('7')), false);
        let never = Effect::GetProviderModels {
            refresh: Refresh::Never,
        };
        assert!(asked.effects.contains(&never), "{:?}", asked.effects);
        let _ = app.apply_news(News::ProvidersLoaded(statuses));
        let lists = script.listed(&changes, &Default::default());
        let listed = |app: &mut TuiApp, refresh| {
            app.apply_news(News::ProviderModelsLoaded {
                refresh,
                lists: lists.clone(),
            })
        };
        let next = listed(&mut app, Refresh::Never);
        let when_old = Effect::GetProviderModels {
            refresh: Refresh::WhenOld,
        };
        assert_eq!(next, [when_old]);
        assert_eq!(listed(&mut app, Refresh::WhenOld), []);

        let expected: [&[&str]; 3] = [
            &[
                "Runs Opus 5.6 by default",
                "Checked 2 min ago",
                "Ran out of quota 20 min ago",
                "Opus    5.6, 5.5",
                "Sonnet  5.6 (not allowed)",
                "builder: Latest Opus",
                "[Owl] reviewer: Latest Opus",
            ],
            &["Doesn't say its default", "Codex did not answer in time."],
            &["Doesn't say its default", "Checked 2 hours ago"],
        ];
        for (cols, rows) in [(60_u16, 24_u16), (99_u16, 60_u16), (120_u16, 35_u16)] {
            app.selected_provider = 0;
            for (at, needles) in expected.iter().enumerate() {
                if at > 0 {
                    press_code(&mut app, KeyCode::Char('j'));
                }
                // On a short terminal the rest of the list is a page away.
                let mut painted = String::new();
                for _ in 0..4 {
                    let uni = TuiTheme::plain_unicode();
                    painted += &assert_exact_grid_geometry(&mut app, cols, rows, &uni);
                    press_code(&mut app, KeyCode::PageDown);
                }
                for needle in *needles {
                    assert!(
                        painted.contains(needle),
                        "{needle:?} is not on the screen at {cols}x{rows}:\n{painted}"
                    );
                }
                let ascii =
                    assert_exact_grid_geometry(&mut app, cols, rows, &TuiTheme::plain_ascii());
                assert!(ascii.is_ascii(), "{ascii}");
            }
        }

        let looks = press_code(&mut app, KeyCode::Char('r'));
        let now = Effect::GetProviderModels {
            refresh: Refresh::Now,
        };
        assert!(looks.contains(&now), "{looks:?}");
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
            agent_profile_models: Default::default(),
            gateway: None,
            issues: vec![route_issue.clone()],
        }]));
        let listed = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(
            listed.contains("▸ claude      Not ready") && listed.contains("claude [Not ready]"),
            "{listed}"
        );
        assert!(
            listed.contains("is not declared") && listed.contains("p probes how this provider"),
            "the provider's issue and the probe key show before any probe:\n{listed}"
        );

        let outcome = app.handle_key(KeyEvent::plain(KeyCode::Char('p')), false);
        assert!(
            matches!(outcome.effects.as_slice(), [Effect::ProbeProvider { provider, turn: false }] if provider == "claude"),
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

        let press = |app: &mut TuiApp, code: KeyCode| app.handle_key(KeyEvent::plain(code), false);
        assert!(press(&mut app, KeyCode::Char('T')).effects.is_empty());
        let asked = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(
            asked.contains("Sends one test turn to claude. It uses tokens"),
            "{asked}"
        );
        assert!(press(&mut app, KeyCode::Esc).effects.is_empty());
        let _ = press(&mut app, KeyCode::Char('T'));
        let sent = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(sent.effects.as_slice(), [Effect::ProbeProvider { provider, turn: true }] if provider == "claude"),
            "one turn after a yes: {:?}",
            sent.effects
        );
        let testing = assert_exact_grid_geometry(&mut app, 120, 40, &uni);
        assert!(testing.contains("Probing"), "{testing}");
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
    fn a_failed_answer_ends_what_waited_for_it_and_says_why() {
        let mut app = seeded_app();
        app.connected_role = Some(yunta_protocol::methods::Role::Admin);

        // A preview that failed says why, and the next visit asks for it again.
        app.init_previews
            .insert(None, crate::state::InitPreview::Loading);
        let _ = app.apply_news(News::ProjectInitFailed {
            project: None,
            dry_run: true,
            error: ProtocolError::new(
                ErrorCode::Internal,
                Some("init_preview"),
                "could not detect build tool",
            ),
        });
        assert!(app.init_previews.is_empty());
        assert!(app.last_error.is_none());
        assert!(app
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("could not detect build tool")));

        app.migrations.applying = true;
        app.migrations.loading = true;
        let _ = app.apply_news(News::Error(ProtocolError::new(
            ErrorCode::Internal,
            Some("decode_response"),
            "malformed response",
        )));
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
    fn providers_shows_the_gateway_of_a_provider_and_why_it_does_not_launch() {
        let uni = TuiTheme::plain_unicode();
        let mut app = seeded_app();
        let _ = app.apply_news(News::ProvidersLoaded(vec![
            yunta_protocol::views::ProviderStatusView {
                id: "claude-corp".into(),
                binary: "claude".into(),
                available: true,
                hosts: Vec::new(),
                loopback_ipc: false,
                agent_profile_models: Default::default(),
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
        app.handle_key(KeyEvent::plain(KeyCode::Char('7')), false);
        let prov_txt = assert_exact_grid_geometry(&mut app, 100, 28, &uni);
        assert!(
            prov_txt.contains("Gateway: declared (http://127.0.0.1:18787, private)")
                && prov_txt.contains("[policy denied]"),
            "TUI Providers screen must render gateway summary:\n{prov_txt}"
        );
        assert!(
            prov_txt.contains("forbidden by policy (policy_host_denied)")
                && prov_txt.contains("fix: ask an administrator"),
            "TUI Providers screen must render the provider's launch issue:\n{prov_txt}"
        );
    }

    #[test]
    fn connection_detail_and_offline_daemon_status_render_clearly() {
        let uni = TuiTheme::plain_unicode();
        let mut app = TuiApp::new();
        app.screen = ScreenId::Daemon;
        let _ = app.apply_news(News::ConnectionChanged {
            connected: false,
            resyncing: false,
            detail: Some("Daemon socket missing; start with yunta daemon start.".into()),
        });

        let daemon_offline = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(
            !daemon_offline.contains("Loading daemon status..."),
            "offline daemon view must not spin on loading:\n{daemon_offline}"
        );
        assert!(
            daemon_offline.contains("Daemon offline."),
            "{daemon_offline}"
        );
        assert!(
            daemon_offline.contains("Daemon socket missing"),
            "offline view must render app.connection.detail:\n{daemon_offline}"
        );
        assert!(
            daemon_offline.contains("Press r to retry connecting."),
            "{daemon_offline}"
        );

        // Header on other cockpit screens also shows connection detail when disconnected/resyncing.
        app.screen = ScreenId::Health;
        let header_offline = assert_exact_grid_geometry(&mut app, 100, 24, &uni);
        assert!(
            header_offline.contains("Daemon socket missing"),
            "cockpit header must surface app.connection.detail:\n{header_offline}"
        );

        // Reconnecting state on Daemon view when daemon_status is still absent.
        app.screen = ScreenId::Daemon;
        let _ = app.apply_news(News::ConnectionChanged {
            connected: true,
            resyncing: true,
            detail: Some("Catching up on missed events.".into()),
        });
        let reconnecting = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(
            reconnecting.contains("Reconnecting to daemon...")
                && reconnecting.contains("Catching up on missed events."),
            "{reconnecting}"
        );
    }

    #[test]
    fn cockpit_error_bar_wraps_without_28_char_truncation_and_local_conflicts_omit_409() {
        let uni = TuiTheme::plain_unicode();
        let mut app = seeded_app();
        app.connected_role = Some(yunta_protocol::methods::Role::Admin);

        // 1. Long error on a cockpit-header screen renders via the full-width docked message area.
        app.screen = ScreenId::Health;
        let msg =
            "Could not load workspace telemetry because the analytics storage file is locked.";
        let _ = app.apply_news(News::Error(
            ProtocolError::new(ErrorCode::Unavailable, Some("store_locked"), msg)
                .with_fix("Wait a moment and press r to refresh."),
        ));
        let narrow = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(
            narrow.contains("analytics") && narrow.contains("storage file is locked."),
            "full problem must wrap cleanly at 60 cols:\n{narrow}"
        );
        assert!(!narrow.contains("[store_locked]"));
        app.handle_key(KeyEvent::plain(KeyCode::Char('k')), false);
        assert!(
            app.last_error.is_some(),
            "navigation on Health must not drop persistent error"
        );
        app.handle_key(KeyEvent::plain(KeyCode::Char('E')), false);
        let expanded = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(expanded.contains("Error Details"), "{expanded}");
        assert!(expanded.contains("press r to refresh."), "{expanded}");
        assert!(expanded.contains("rule: store_locked"), "{expanded}");
        app.handle_key(KeyEvent::plain(KeyCode::Esc), false);
        assert!(app.last_error.is_none());

        // 2. Local save conflicts never expose raw HTTP (409).
        app.project_config.loaded = true;
        app.project_config.source = "version: 1\n".into();
        app.project_config.revision = Some("rev-1".into());
        let _ = app.apply_news(News::ConfigSaveConflict {
            scope: SettingsScope::Project,
            message: "expected rev-1, found rev-2".into(),
        });
        assert_eq!(app.screen, ScreenId::EditorDiagnostics);
        let conflict_txt = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(!conflict_txt.contains("409"), "{conflict_txt}");
        assert!(conflict_txt.contains("Save conflict"), "{conflict_txt}");
        // Verify recovery instructions are wrapped (never cut off with ellipsis).
        assert!(
            conflict_txt.contains("Press e to reopen, r to")
                && conflict_txt.contains("reload latest revision, or q to discard."),
            "recovery instructions must hard-wrap at 60 cols:\n{conflict_txt}"
        );

        // 3. Conflicting workflow save while another recovery buffer is active also omits (409).
        let _ = app.apply_news(News::WorkflowSaveConflict {
            name: "ship".into(),
            message: "revision changed".into(),
        });
        let conflict_bar = assert_exact_grid_geometry(&mut app, 60, 24, &uni);
        assert!(!conflict_bar.contains("409"), "{conflict_bar}");
    }

    #[test]
    fn decode_and_io_failures_never_leak_raw_serde_or_os_error_strings() {
        let malformed = crate::intent::Effect::GetDaemonStatus
            .decode_response(serde_json::json!({ "unexpected": 1 }));
        let News::Error(err) = malformed else {
            panic!("expected News::Error, got {malformed:?}");
        };
        assert_eq!(err.rule.as_deref(), Some("decode_response"));
        assert!(!err.problem.contains("missing field"));
        assert!(!err.problem.contains("serde"));

        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            crate::editor::describe_io_error(&missing),
            "file or command was not found"
        );
        let outcome = crate::editor::run_external_editor_with_argv(
            &EditorRequest {
                target: EditorTarget::Workflow {
                    name: "demo".into(),
                    place: yunta_protocol::views::WorkflowPlace::Project,
                },
                label: "demo.yaml".into(),
                initial_source: "version: 1\n".into(),
                expected_revision: None,
                jump_line: None,
                save_unchanged: false,
            },
            &["yunta-definitely-missing-editor-bin".to_string()],
        );
        let EditorOutcome::Failed { message, .. } = outcome else {
            panic!("expected Failed outcome, got {outcome:?}");
        };
        assert!(
            message.contains("file or command was not found"),
            "{message}"
        );
        assert!(!message.contains("os error"), "{message}");
    }

    #[test]
    fn unrelated_success_events_never_clear_active_error_from_another_operation() {
        let mut app = seeded_app();
        let runs_copy = app.runs.clone();

        // 1. MigrationFailed persists across RunsLoaded, ConfigSaved, WorkflowSaved, and ProjectInitialized,
        //    and clears only when migration operations succeed.
        let _ = app.apply_news(News::MigrationFailed(ProtocolError::new(
            ErrorCode::Unavailable,
            Some("store_locked"),
            "Migration failed because the store is locked.",
        )));
        assert!(app.last_error.is_some());
        let _ = app.apply_news(News::RunsLoaded(runs_copy.clone()));
        assert!(
            app.last_error.is_some(),
            "RunsLoaded must not clear MigrationFailed"
        );
        let _ = app.apply_news(News::ConfigSaved {
            scope: SettingsScope::Project,
            saved_source: "version: 1\n".into(),
        });
        assert!(
            app.last_error.is_some(),
            "ConfigSaved must not clear MigrationFailed"
        );
        let _ = app.apply_news(News::WorkflowSaved(
            yunta_protocol::methods::WorkflowSaveResult {
                name: "ship".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                revision: "wf-rev-2".into(),
            },
        ));
        assert!(
            app.last_error.is_some(),
            "WorkflowSaved must not clear MigrationFailed"
        );
        let _ = app.apply_news(News::ProjectInitialized {
            project: None,
            view: yunta_protocol::views::ProjectInitView {
                ok: true,
                dry_run: false,
                wrote_config: true,
                project_root: "/tmp/proj".into(),
                primary_provider: "claude".into(),
                secondary_provider: None,
                detected_providers: vec!["claude".into()],
                test_command: "cargo test".into(),
                read_allow: Vec::new(),
                config_yaml: "version: 1\n".into(),
                starter_pack: None,
                detail: None,
            },
        });
        assert!(
            app.last_error.is_some(),
            "ProjectInitialized must not clear MigrationFailed"
        );
        let _ = app.apply_news(News::MigrationPlanLoaded(
            yunta_protocol::views::MigrationPlanView {
                ready: true,
                maintenance_mode: false,
                schema_version: 1,
                supported_schema_version: 1,
                projection_version: 1,
                supported_projection_version: 1,
                items: Vec::new(),
            },
        ));
        assert!(
            app.last_error.is_none(),
            "MigrationPlanLoaded must clear MigrationFailed"
        );

        // 2. ProviderModelsFailed persists across RunsLoaded and clears only when models load.
        let _ = app.apply_news(News::ProviderModelsFailed {
            refresh: yunta_protocol::methods::Refresh::Now,
            error: ProtocolError::new(
                ErrorCode::Unavailable,
                Some("daemon_unreachable"),
                "Could not refresh provider models.",
            ),
        });
        assert!(app.last_error.is_some());
        let _ = app.apply_news(News::RunsLoaded(runs_copy.clone()));
        assert!(
            app.last_error.is_some(),
            "RunsLoaded must not clear ProviderModelsFailed"
        );
        let _ = app.apply_news(News::ProviderModelsLoaded {
            refresh: yunta_protocol::methods::Refresh::Now,
            lists: Vec::new(),
        });
        assert!(
            app.last_error.is_none(),
            "ProviderModelsLoaded must clear ProviderModelsFailed"
        );

        // 3. Different-scope ConfigSaved / different-workflow WorkflowSaved must not clear another conflict error.
        let _ = app.apply_news(News::WorkflowSaveConflict {
            name: "ship".into(),
            message: "expected rev-1, found rev-2".into(),
        });
        assert!(app.last_error.is_some());
        let _ = app.apply_news(News::WorkflowSaved(
            yunta_protocol::methods::WorkflowSaveResult {
                name: "other".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                revision: "wf-rev-3".into(),
            },
        ));
        assert!(
            app.last_error.is_some(),
            "saving `other.yaml` must not clear `ship.yaml` conflict error"
        );
        let _ = app.apply_news(News::WorkflowSaved(
            yunta_protocol::methods::WorkflowSaveResult {
                name: "ship".into(),
                place: yunta_protocol::views::WorkflowPlace::Project,
                revision: "wf-rev-4".into(),
            },
        ));
        assert!(
            app.last_error.is_none(),
            "saving `ship.yaml` must clear `ship.yaml` conflict error"
        );

        // 4. Connection error via News::Error still auto-clears on RunsLoaded.
        let _ = app.apply_news(News::Error(ProtocolError::new(
            ErrorCode::Unavailable,
            Some(yunta_protocol::error::rule::DAEMON_UNREACHABLE),
            "Could not reach daemon.",
        )));
        assert!(app.last_error.is_some());
        let _ = app.apply_news(News::RunsLoaded(runs_copy));
        assert!(
            app.last_error.is_none(),
            "RunsLoaded must clear connection errors"
        );
    }
}
