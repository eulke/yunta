//! Host-independent Surco interactive application for Yunta (`wasm32`-ready).
//!
//! Its map:
//! - `controls`: Reusable interactive Surco pieces with stable [`surco_core::PartId`] addressing.
//! - `intent`: Protocol-backed [`intent::Effect`] requests and incoming [`intent::News`] updates.
//! - `plan_review`: Interactive Plan Review Desk state machine, note passage selection, and 2-step confirmation.
//! - `editor`: Visual and keyboard workflow editor ([`editor::WorkflowEditorState`]) over span-preserving YAML edits.
//! - `workspace_views`: 3-layer calm workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, 3-scope `Settings`) and evidence drawer state.
//! - `desktop_state`: `Posture::Desktop` single-foreground session continuity, drawer focus restoration, non-destructive notification routing, and file handoff.
//! - `fuzzy`: Fuzzy search ranking over `nucleo-matcher` for `Cmd+K` and `Work` filtering.
//! - `router`: Unified `matchit` + `url` + `percent-encoding` URL route parser and matcher.
//! - `text_edit`: Grapheme-safe text input helpers over `unicode-segmentation`.
//! - `app`: [`app::YuntaApp`] implementing [`surco_core::App`] across Terminal, Web, and Desktop postures.
//! - `stories`: Seeded [`stories::ScreenStory`] catalog for guards, golden matrix checks, and frame benchmarks.

pub mod app;
pub mod controls;
pub mod desktop_state;
pub mod editor;
pub mod fuzzy;
pub mod intent;
pub mod plan_review;
pub mod router;
pub mod stories;
pub mod text_edit;
pub mod workspace_views;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use surco_core::{
        App, Cells, Glyphs, Input, Keys, Letters, Motion, Posture, Stroke, Tick, Timestamp, View,
        Width,
    };
    use surco_test::{check_ascii, check_plain, check_region, check_screen_boxes};
    use yunta_domain::id::{DecisionId, RunId, SessionId};
    use yunta_protocol::methods::{
        DecisionGetParams, DecisionNoteParams, DecisionResolveParams, RunGrantParams, RunRequest,
        RunResumeParams, SessionMessageParams,
    };
    use yunta_protocol::views::VoiceMessage;

    use crate::app::{ScreenId, YuntaApp};
    use crate::intent::{Effect, News};
    use crate::stories::{all_screen_stories, render_story_screen, seeded_app};

    #[test]
    fn every_ui_effect_maps_to_a_non_internal_protocol_method() {
        let sample_effects = vec![
            Effect::ListRuns { all: true },
            Effect::ListWorkflows,
            Effect::GetWorkflow {
                name: "fragua".into(),
            },
            Effect::GetRun {
                run_id: RunId::example(),
            },
            Effect::StartRun(RunRequest::default()),
            Effect::GetDecision(DecisionGetParams {
                run_id: RunId::example(),
                decision_id: DecisionId::example(),
            }),
            Effect::LeaveNote(DecisionNoteParams {
                run_id: RunId::example(),
                decision_id: DecisionId::example(),
                part: yunta_domain::document::Part::Plan,
                passage: None,
                text: "check".into(),
                delegated_actor: None,
            }),
            Effect::ResolveDecision(DecisionResolveParams {
                run_id: RunId::example(),
                decision_id: DecisionId::example(),
                option: yunta_domain::id::OptionId::example(),
                text: None,
                answers: Default::default(),
                delegated_actor: None,
            }),
            Effect::SteerSession(SessionMessageParams {
                run_id: RunId::example(),
                session_id: None,
                message: Some("hi".into()),
                delegated_actor: None,
            }),
            Effect::InterruptSession(SessionMessageParams {
                run_id: RunId::example(),
                session_id: None,
                message: Some("stop".into()),
                delegated_actor: None,
            }),
            Effect::StopRun {
                run_id: RunId::example(),
            },
            Effect::ResumeRun(RunResumeParams {
                run_id: RunId::example(),
                grant_tokens: None,
                runner_override: None,
                delegated_actor: None,
            }),
            Effect::CloseRun {
                run_id: RunId::example(),
            },
            Effect::GrantRun(RunGrantParams {
                run_id: RunId::example(),
                cap: "tokens".into(),
                amount: 100_000,
                delegated_actor: None,
            }),
            Effect::SyncRun {
                run_id: RunId::example(),
            },
            Effect::GetDaemonStatus,
            Effect::GetProviderStatus,
            Effect::GetConfig {
                scope: Some("project".into()),
            },
            Effect::ListKnowledgeSources,
            Effect::GetMetricsSummary,
            Effect::GetMetricsFlaky,
            Effect::SearchKnowledge(yunta_protocol::methods::KnowledgeSearchParams {
                query: "auth".into(),
                ..Default::default()
            }),
            Effect::GetKnowledge(yunta_protocol::methods::KnowledgeGetParams {
                source_id: "org".into(),
                path: "README.md".into(),
                start_line: None,
                max_lines: None,
                project_id: None,
                actor_groups: Vec::new(),
            }),
            Effect::SyncKnowledge(Default::default()),
            Effect::ListLearningProposals,
            Effect::DismissLearningProposal(yunta_protocol::methods::LearningDismissParams {
                proposal_id: "prop-1".into(),
                cooldown_ms: None,
            }),
            Effect::GetMergeQueueStatus(Default::default()),
            Effect::ListInitiatives,
            Effect::ListProjects,
        ];
        for eff in sample_effects {
            let method = eff
                .method()
                .expect("protocol UI effect must map to a protocol method");
            assert!(
                !method.is_internal(),
                "UI effect {eff:?} must not target internal transport method `{}`",
                method.name()
            );
        }
        // Host-local desktop effects do not map to RPC protocol methods.
        for local_eff in [
            Effect::OpenLocalFile {
                path: "/tmp/file.rs".into(),
                line: Some(12),
            },
            Effect::SwitchDaemon {
                target_id: "local:/tmp/daemon.sock".into(),
            },
            Effect::SyncTray {
                pending_decisions: 1,
                title: "Yunta".into(),
            },
        ] {
            assert!(
                local_eff.method().is_none(),
                "host-local desktop effect {local_eff:?} must not claim a protocol RPC method"
            );
        }
    }

    #[test]
    fn surco_guards_pass_across_every_screen_story_and_viewport_matrix() {
        for story in all_screen_stories() {
            // Check legend guard: every single key shown in the screen legend must be handled by `YuntaApp`!
            let view_wide = View {
                glyphs: Glyphs::Unicode,
                motion: Motion::Still,
                posture: Posture::Terminal,
                beside: true,
            };
            let screen_wide = story.app.view(&view_wide);
            for binding in screen_wide
                .legend
                .0
                .iter()
                .chain(screen_wide.anywhere.0.iter())
            {
                let strokes: Vec<Stroke> = match &binding.keys {
                    Keys::One(s) => vec![*s],
                    Keys::Pair(a, b) => vec![*a, *b],
                    Keys::Typing => vec![Stroke::Char('a')],
                };
                for stroke in strokes {
                    let mut clone = story.app.clone();
                    assert!(
                        clone.update(Input::Key(stroke)).handled,
                        "legend guard failed on {}: key {stroke:?} (`{}`) was ignored",
                        story.name,
                        binding.does
                    );
                }
            }

            // Check Region, ASCII, Plain, and Boxes guards on main region doc.
            check_region(&screen_wide.main.doc, &[12, 24, 36])
                .unwrap_or_else(|e| panic!("region guard failed on {}: {e}", story.name));
            check_ascii(&screen_wide.main.doc)
                .unwrap_or_else(|e| panic!("ascii guard failed on {}: {e}", story.name));
            check_plain(&screen_wide.main.doc)
                .unwrap_or_else(|e| panic!("plain guard failed on {}: {e}", story.name));
            check_screen_boxes(&screen_wide, Posture::Terminal)
                .unwrap_or_else(|e| panic!("boxes guard failed on {} (Terminal): {e}", story.name));
            let view_web = View {
                glyphs: Glyphs::Unicode,
                motion: Motion::Still,
                posture: Posture::Web,
                beside: true,
            };
            let screen_web = story.app.view(&view_web);
            check_screen_boxes(&screen_web, Posture::Web)
                .unwrap_or_else(|e| panic!("boxes guard failed on {} (Web): {e}", story.name));

            // Matrix render across 120 (wide rail), 80 (narrow strip), 60 (compact strip), and ASCII 120.
            for (cols, rows, beside, glyphs) in [
                (120usize, 30usize, true, Glyphs::Unicode),
                (80, 24, false, Glyphs::Unicode),
                (60, 20, false, Glyphs::Unicode),
                (120, 30, true, Glyphs::Ascii),
            ] {
                let scr = render_story_screen(&story, beside, glyphs);
                let cells = Cells {
                    width: Width::exact(cols),
                    glyphs,
                    motion: Motion::Still,
                    letters: match glyphs {
                        Glyphs::Ascii => Letters::Ascii,
                        Glyphs::Unicode => Letters::AsWritten,
                    },
                };
                let drawn = scr.cells(&cells, rows);
                assert_eq!(
                    drawn.lines.len(),
                    rows,
                    "{} at {cols}x{rows} rendered wrong row count",
                    story.name
                );
            }
        }
    }

    #[test]
    fn plan_review_note_mark_and_tab_stretch_match_cli_passage_contract() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let mut fresh_dec = yunta_render::stories::sample_plan_review_decision();
        fresh_dec.notes.clear();
        app.plan_review = Some(crate::plan_review::PlanReviewState::open(fresh_dec));

        // Move to Task 1 (`1. Support global pack flag`) via Tab.
        let step_tab = app.update(Input::Key(Stroke::Tab));
        assert!(step_tab.handled);

        // Open note mode (`n`), move down past task heading and change heading to line 4 of code,
        // stretch twice with `tab` (lines 4..=6), type text, and hit Enter!
        assert!(app.update(Input::Key(Stroke::Char('n'))).handled);
        // target 0 = task:global-flag, target 1 = task:global-flag:crates/cli/src/pack.rs,
        // target 2 = line 1, target 3 = line 2, target 4 = line 3, target 5 = line 4!
        for _ in 0..5 {
            assert!(app.update(Input::Key(Stroke::Down)).handled);
        }
        assert!(app.update(Input::Key(Stroke::Tab)).handled);
        assert!(app.update(Input::Key(Stroke::Tab)).handled);
        for ch in "Extract helper".chars() {
            assert!(app.update(Input::Key(Stroke::Char(ch))).handled);
        }
        let saved = app.update(Input::Key(Stroke::Enter));
        assert!(saved.handled);
        assert_eq!(saved.effects.len(), 1);
        match &saved.effects[0] {
            Effect::LeaveNote(params) => {
                assert_eq!(
                    params.part.to_string(),
                    "task:global-flag:crates/cli/src/pack.rs"
                );
                let p = params.passage.expect("stretched passage must be recorded");
                assert_eq!(p.start, 4);
                assert_eq!(p.end, 6);
                assert_eq!(params.text, "Extract helper");
            }
            other => panic!("expected Effect::LeaveNote, got {other:?}"),
        }
    }

    #[test]
    fn plan_review_prefills_existing_note_and_warns_on_replace() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        // Move to Task 1, which holds an existing note on line 25 of `crates/cli/src/pack.rs`.
        assert!(app.update(Input::Key(Stroke::Tab)).handled);
        assert!(app.update(Input::Key(Stroke::Char('n'))).handled);

        let pr = app.plan_review.as_ref().unwrap();
        let draft = pr.note_draft.as_ref().unwrap();
        assert_eq!(draft.text, "Use a named constant here.");

        let view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Terminal,
            beside: true,
        };
        let rendered = app.view(&view).cells(&Cells::unicode(120), 30);
        let text: String = rendered
            .lines
            .iter()
            .map(surco_core::Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("(replaces existing note)"),
            "note foot must warn when replacing an existing note: {text}"
        );
        // Stretching passage from line 25 to 25-26 no longer matches the single-line note on 25.
        assert!(app.update(Input::Key(Stroke::Tab)).handled);
        let stretched_text: String = app
            .view(&view)
            .cells(&Cells::unicode(120), 30)
            .lines
            .iter()
            .map(surco_core::Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !stretched_text.contains("(replaces existing note)"),
            "stretched passage must not falsely warn about replacing single-line note: {stretched_text}"
        );
        // `your notes (N)` rail entry must never duplicate its count (`your notes (1) (1)`).
        assert!(
            !text.contains("your notes (1) (1)"),
            "rail must not duplicate note count on `your notes`: {text}"
        );
    }

    #[test]
    fn plan_review_switches_places_renders_rail_toggles_proof_preserves_tone_and_answers_questions()
    {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;

        let wide = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Terminal,
            beside: true,
        };

        // Place 0 (`the change`) renders rail beside card and does NOT dump task code snippets.
        let change_screen = app.view(&wide);
        let change_cells = change_screen.cells(&Cells::unicode(120), 30);
        let change_text: String = change_cells
            .lines
            .iter()
            .map(surco_core::Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(change_text.contains("the change"));
        assert!(
            change_text.contains("│"),
            "wide PlanDesk must render side rail divider: {change_text}"
        );
        assert!(
            !change_text.contains("let step_1 = 1;"),
            "the change card must not dump task change code snippets"
        );
        // Card body preserves Tone spans (not flattened to all-Plain strings).
        let has_non_plain_tone = change_cells.lines.iter().any(|l| {
            l.spans()
                .iter()
                .any(|s| matches!(s.tone, surco_core::Tone::Strong | surco_core::Tone::Caution))
        });
        assert!(has_non_plain_tone, "PlanDesk must preserve Tone styling");

        // Tab to Task 1 -> shows change code and hides proof file until `p`.
        assert!(app.update(Input::Key(Stroke::Tab)).handled);
        let task_text: String = app
            .view(&wide)
            .cells(&Cells::unicode(120), 30)
            .lines
            .iter()
            .map(surco_core::Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(task_text.contains("let step_1 = 1;"));
        assert!(!task_text.contains("fn verifies_total()"));

        // Press `p` -> switches card to proof criteria + folded proof file.
        assert!(app.update(Input::Key(Stroke::Char('p'))).handled);
        let proof_text: String = app
            .view(&wide)
            .cells(&Cells::unicode(120), 30)
            .lines
            .iter()
            .map(surco_core::Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            proof_text.contains("fn verifies_total()"),
            "proof toggle must render proof file: {proof_text}"
        );
        assert!(!proof_text.contains("let step_1 = 1;"));

        // Structured Questions decision: answer Bool + Choice + Text and confirm!
        let mut q_dec = yunta_render::stories::sample_plan_review_decision();
        q_dec.kind = yunta_domain::event::DecisionKind::Questions;
        q_dec.plan = None;
        q_dec.questions = Some(yunta_domain::document::QuestionsDocument {
            questions: vec![
                yunta_domain::document::QuestionItem {
                    id: yunta_domain::id::TaskId::parse("confirm-api").unwrap(),
                    text: "Expose public helper?".into(),
                    kind: yunta_domain::document::QuestionType::Bool,
                    values: Vec::new(),
                    required: true,
                    assumes: None,
                },
                yunta_domain::document::QuestionItem {
                    id: yunta_domain::id::TaskId::parse("format").unwrap(),
                    text: "Output format?".into(),
                    kind: yunta_domain::document::QuestionType::Choice,
                    values: vec!["json".into(), "yaml".into()],
                    required: true,
                    assumes: None,
                },
            ],
        });
        app.plan_review = Some(crate::plan_review::PlanReviewState::open(q_dec));
        // Answer q1 (Bool -> true), move down to q2, cycle Choice -> "json", pick option 1, confirm.
        assert!(app.update(Input::Key(Stroke::Char('a'))).handled);
        assert!(app.update(Input::Key(Stroke::Down)).handled);
        assert!(app.update(Input::Key(Stroke::Char('a'))).handled);
        assert!(app.update(Input::Key(Stroke::Char('1'))).handled);
        let resolved = app.update(Input::Key(Stroke::Enter));
        assert!(resolved.handled);
        match resolved.effects.first() {
            Some(Effect::ResolveDecision(params)) => {
                assert_eq!(
                    params.answers.get("confirm-api"),
                    Some(&serde_json::Value::Bool(true))
                );
                assert_eq!(
                    params.answers.get("format"),
                    Some(&serde_json::Value::String("json".into()))
                );
            }
            other => panic!("expected Effect::ResolveDecision with answers, got {other:?}"),
        }
    }

    #[test]
    fn plan_review_blocks_questions_confirm_until_required_answers_provided() {
        let mut q_dec = yunta_render::stories::sample_plan_review_decision();
        q_dec.kind = yunta_domain::event::DecisionKind::Questions;
        q_dec.plan = None;
        q_dec.questions = Some(yunta_domain::document::QuestionsDocument {
            questions: vec![
                yunta_domain::document::QuestionItem {
                    id: yunta_domain::id::TaskId::parse("confirm-api").unwrap(),
                    text: "Expose public helper?".into(),
                    kind: yunta_domain::document::QuestionType::Bool,
                    values: Vec::new(),
                    required: true,
                    assumes: None,
                },
                yunta_domain::document::QuestionItem {
                    id: yunta_domain::id::TaskId::parse("speed").unwrap(),
                    text: "Speed profile?".into(),
                    kind: yunta_domain::document::QuestionType::Choice,
                    values: vec!["fast".into(), "thorough".into()],
                    required: true,
                    assumes: Some("fast".into()),
                },
            ],
        });
        let mut pr = crate::plan_review::PlanReviewState::open(q_dec);
        assert_eq!(pr.missing_required_questions(), vec!["confirm-api"]);

        // Attempt to confirm option 1 without answering the required question without `assumes`.
        assert!(matches!(
            pr.handle_key(Stroke::Char('1')),
            crate::plan_review::PlanAction::Handled
        ));
        assert!(matches!(
            pr.handle_key(Stroke::Enter),
            crate::plan_review::PlanAction::Handled
        ));
        assert!(
            pr.validation_error
                .as_deref()
                .is_some_and(|e| e.contains("confirm-api")),
            "expected inline validation error naming `confirm-api`, got {:?}",
            pr.validation_error
        );
        let rendered = pr
            .render_doc(true)
            .cells(&Cells::unicode(160))
            .iter()
            .map(|l| l.text().trim().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            rendered.contains("Answer required question before confirming: confirm-api"),
            "rendered PlanDesk footer must surface inline validation error:\n{rendered}"
        );

        // Exit confirm, answer `confirm-api`, then confirm -> resolves cleanly (even with `speed` using `assumes`).
        assert!(matches!(
            pr.handle_key(Stroke::Decline),
            crate::plan_review::PlanAction::Handled
        ));
        assert!(pr.validation_error.is_none());
        assert!(matches!(
            pr.handle_key(Stroke::Char('a')),
            crate::plan_review::PlanAction::Handled
        ));
        assert!(pr.missing_required_questions().is_empty());
        assert!(matches!(
            pr.handle_key(Stroke::Char('1')),
            crate::plan_review::PlanAction::Handled
        ));
        match pr.handle_key(Stroke::Enter) {
            crate::plan_review::PlanAction::Resolve(params) => {
                assert_eq!(
                    params.answers.get("confirm-api"),
                    Some(&serde_json::Value::Bool(true))
                );
            }
            other => panic!(
                "expected PlanAction::Resolve after answering required question, got {other:?}"
            ),
        }
    }

    #[test]
    fn plan_review_bool_assumes_yes_and_case_insensitive_not_inverted() {
        let mut q_dec = yunta_render::stories::sample_plan_review_decision();
        q_dec.kind = yunta_domain::event::DecisionKind::Questions;
        q_dec.plan = None;
        q_dec.questions = Some(yunta_domain::document::QuestionsDocument {
            questions: vec![
                yunta_domain::document::QuestionItem {
                    id: yunta_domain::id::TaskId::parse("migrate").unwrap(),
                    text: "Run migration?".into(),
                    kind: yunta_domain::document::QuestionType::Bool,
                    values: Vec::new(),
                    required: true,
                    assumes: Some("yes".into()),
                },
                yunta_domain::document::QuestionItem {
                    id: yunta_domain::id::TaskId::parse("dry-run").unwrap(),
                    text: "Dry run?".into(),
                    kind: yunta_domain::document::QuestionType::Bool,
                    values: Vec::new(),
                    required: true,
                    assumes: Some("TRUE".into()),
                },
            ],
        });
        let mut pr = crate::plan_review::PlanReviewState::open(q_dec);
        assert!(pr.missing_required_questions().is_empty());

        // Confirm directly without toggling: both `yes` and `TRUE` must resolve as `true`!
        assert!(matches!(
            pr.handle_key(Stroke::Char('1')),
            crate::plan_review::PlanAction::Handled
        ));
        match pr.handle_key(Stroke::Enter) {
            crate::plan_review::PlanAction::Resolve(params) => {
                assert_eq!(
                    params.answers.get("migrate"),
                    Some(&serde_json::Value::Bool(true))
                );
                assert_eq!(
                    params.answers.get("dry-run"),
                    Some(&serde_json::Value::Bool(true))
                );
            }
            other => panic!("expected Resolve with true booleans, got {other:?}"),
        }

        // Toggle `migrate` once with `a` -> must flip from `true` to `false` (not stay `true`)!
        assert!(matches!(
            pr.handle_key(Stroke::Char('a')),
            crate::plan_review::PlanAction::Handled
        ));
        assert!(matches!(
            pr.handle_key(Stroke::Char('1')),
            crate::plan_review::PlanAction::Handled
        ));
        match pr.handle_key(Stroke::Enter) {
            crate::plan_review::PlanAction::Resolve(params) => {
                assert_eq!(
                    params.answers.get("migrate"),
                    Some(&serde_json::Value::Bool(false))
                );
                assert_eq!(
                    params.answers.get("dry-run"),
                    Some(&serde_json::Value::Bool(true))
                );
            }
            other => panic!("expected Resolve with toggled migrate=false, got {other:?}"),
        }
    }

    #[test]
    fn initial_posture_emits_bootstrap_effects_and_runs_selection_moves_highlight() {
        let mut fresh = YuntaApp::new();
        let boot = fresh.update(Input::Posture(Posture::Terminal));
        assert!(boot.handled);
        assert_eq!(boot.effects.len(), YuntaApp::initial_effects().len());
        // Subsequent posture resize does not re-trigger bootstrap load.
        let second = fresh.update(Input::Posture(Posture::Terminal));
        assert!(second.effects.is_empty());

        // Runs cursor moves visual Fill::Selection across grouped runs in visual order.
        let mut app = seeded_app();
        let mut run2 = app.runs[0].clone();
        run2.id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAW").unwrap();
        run2.status = yunta_domain::event::RunStatus::Finished;
        run2.request = Some("Second finished run".into());
        app.runs.push(run2.clone());
        app.screen = ScreenId::Runs;

        let view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Terminal,
            beside: true,
        };
        let selected_text = |a: &YuntaApp| -> String {
            a.view(&view)
                .cells(&Cells::unicode(120), 20)
                .lines
                .into_iter()
                .filter(|l| l.fill() == Some(surco_tokens::Fill::Selection))
                .map(|l| l.text())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(selected_text(&app).contains("01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert!(app.update(Input::Key(Stroke::Down)).handled);
        assert!(selected_text(&app).contains("01ARZ3NDEKTSV4RRFFQ69G5FAW"));
        let opened = app.update(Input::Key(Stroke::Enter));
        assert_eq!(opened.effects, vec![Effect::GetRun { run_id: run2.id }]);
    }

    #[test]
    fn start_form_picks_gates_and_inputs_and_run_map_emits_lifecycle_actions() {
        let mut app = seeded_app();
        app.workflow_details
            .get_mut("fragua")
            .unwrap()
            .inputs
            .push("ticket".into());
        app.screen = ScreenId::StartForm;

        // Cycle first gate (`depth`) via `g` -> selects first option (`quick`),
        // then Tab to custom input `ticket`, press `i`, type `PROJ-42`, press Enter, then Enter to start.
        assert!(app.update(Input::Key(Stroke::Char('g'))).handled);
        assert!(app.update(Input::Key(Stroke::Tab)).handled); // Request
        assert!(app.update(Input::Key(Stroke::Tab)).handled); // Gate 0 (depth)
        assert!(app.update(Input::Key(Stroke::Tab)).handled); // Gate 1 (kind)
        assert!(app.update(Input::Key(Stroke::Right)).handled); // kind = bug
        assert!(app.update(Input::Key(Stroke::Tab)).handled); // Input 0 (ticket)
        assert!(app.update(Input::Key(Stroke::Char('i'))).handled);
        for ch in "PROJ-42".chars() {
            assert!(app.update(Input::Key(Stroke::Char(ch))).handled);
        }
        assert!(app.update(Input::Key(Stroke::Enter)).handled); // finish input typing
        let started = app.update(Input::Key(Stroke::Enter)); // submit form
        match started.effects.first() {
            Some(Effect::StartRun(req)) => {
                assert_eq!(req.workflow, "fragua");
                assert_eq!(
                    req.gates
                        .get(&yunta_domain::id::GateId::parse("depth").unwrap())
                        .map(|o| o.as_str()),
                    Some("quick")
                );
                assert_eq!(
                    req.gates
                        .get(&yunta_domain::id::GateId::parse("kind").unwrap())
                        .map(|o| o.as_str()),
                    Some("bug")
                );
                assert_eq!(
                    req.inputs.get("ticket").map(String::as_str),
                    Some("PROJ-42")
                );
            }
            other => panic!("expected StartRun with gates and inputs, got {other:?}"),
        }

        // RunMap node cursor + Resume (with runner override) + Grant + Sync + Close + Stop.
        app.screen = ScreenId::RunMap;
        assert_eq!(app.selected_node, 0);
        assert!(app.update(Input::Key(Stroke::Down)).handled);
        assert_eq!(app.selected_node, 1);
        assert!(app.update(Input::Key(Stroke::Char('o'))).handled);
        let resumed = app.update(Input::Key(Stroke::Char('u')));
        match resumed.effects.first() {
            Some(Effect::ResumeRun(p)) => {
                assert_eq!(
                    p.runner_override.as_ref().map(|r| r.as_str()),
                    Some("codex")
                );
            }
            other => panic!("expected ResumeRun with runner_override, got {other:?}"),
        }
        match app.update(Input::Key(Stroke::Char('g'))).effects.first() {
            Some(Effect::GrantRun(p)) => assert_eq!(p.cap, "tokens"),
            other => panic!("expected GrantRun with cap `tokens`, got {other:?}"),
        }
        assert!(matches!(
            app.update(Input::Key(Stroke::Char('y'))).effects.first(),
            Some(Effect::SyncRun { .. })
        ));
        assert!(matches!(
            app.update(Input::Key(Stroke::Char('c'))).effects.first(),
            Some(Effect::CloseRun { .. })
        ));
        assert!(matches!(
            app.update(Input::Key(Stroke::Char('x'))).effects.first(),
            Some(Effect::StopRun { .. })
        ));
    }

    #[test]
    fn background_notifications_never_hijack_plan_review_or_regress_revisions() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let active_run_id = app.active_run.as_ref().unwrap().id.clone();
        let active_dec_id = app.plan_review.as_ref().unwrap().decision.id.clone();

        // Start drafting a note on the active PlanReview.
        assert!(app.update(Input::Key(Stroke::Char('n'))).handled);
        for ch in "Keep this draft".chars() {
            assert!(app.update(Input::Key(Stroke::Char(ch))).handled);
        }

        // 1. Background DecisionRequested for a DIFFERENT run must emit NO Effect::GetDecision.
        let other_run = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAW").unwrap();
        let other_dec = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB1").unwrap();
        let bg = app.update(Input::News(News::DecisionRequested {
            run_id: other_run.clone(),
            decision_id: other_dec.clone(),
        }));
        assert!(bg.effects.is_empty());

        // 2. Background DecisionLoaded for a DIFFERENT run must be ignored without wiping active PlanReview.
        let mut other_view = yunta_render::stories::sample_plan_review_decision();
        other_view.run = other_run.clone();
        other_view.id = other_dec;
        app.update(Input::News(News::DecisionLoaded(other_view)));
        assert_eq!(app.plan_review.as_ref().unwrap().decision.id, active_dec_id);
        assert!(app
            .plan_review
            .as_ref()
            .unwrap()
            .note_draft
            .as_ref()
            .is_some_and(|d| d.text.contains("Keep this draft")));

        // 3. Same-decision DecisionLoaded refresh preserves active note_draft; NoteSaved clears it.
        let same_view = app.plan_review.as_ref().unwrap().decision.clone();
        app.update(Input::News(News::DecisionLoaded(same_view.clone())));
        assert!(app.plan_review.as_ref().unwrap().note_draft.is_some());
        app.update(Input::News(News::NoteSaved(same_view)));
        assert!(app.plan_review.as_ref().unwrap().note_draft.is_none());

        // 4. Stale RunUpdated revision cannot overwrite newer revision; foreign voice frames are ignored.
        let mut newer = app.active_run.clone().unwrap();
        newer.revision = 10;
        newer.request = Some("Newer revision".into());
        app.update(Input::News(News::RunUpdated(newer)));
        let mut stale = app.active_run.clone().unwrap();
        stale.revision = 4;
        stale.request = Some("Stale revision".into());
        app.update(Input::News(News::RunUpdated(stale)));
        assert_eq!(app.active_run.as_ref().unwrap().revision, 10);
        assert_eq!(
            app.active_run.as_ref().unwrap().request.as_deref(),
            Some("Newer revision")
        );

        app.voice.clear();
        app.update(Input::News(News::VoiceReceived(
            yunta_protocol::views::VoiceMessage {
                run_id: other_run,
                session_id: yunta_domain::id::SessionId::example(),
                seq: 1,
                kind: "voice".into(),
                text: "Foreign voice must be dropped".into(),
            },
        )));
        assert!(app.voice.is_empty());
        app.update(Input::News(News::VoiceReceived(
            yunta_protocol::views::VoiceMessage {
                run_id: active_run_id,
                session_id: yunta_domain::id::SessionId::example(),
                seq: 2,
                kind: "voice".into(),
                text: "Active voice kept".into(),
            },
        )));
        assert_eq!(app.voice.len(), 1);
    }

    #[test]
    fn settings_loads_real_config_and_enforces_cas_revision() {
        let mut app = YuntaApp::new();
        app.bootstrapped = true;
        app.screen = ScreenId::Settings;
        app.settings_scope = crate::workspace_views::SettingsScope::Project;

        // Before config.get completes, pressing `w` or `i` MUST fetch config instead of overwriting/editing!
        let unloaded_edit = app.update(Input::Key(Stroke::Char('i')));
        assert!(!app.settings_editing);
        assert_eq!(
            unloaded_edit.effects,
            vec![Effect::GetConfig {
                scope: Some("project".into())
            }]
        );
        let unloaded = app.update(Input::Key(Stroke::Char('w')));
        assert_eq!(
            unloaded.effects,
            vec![Effect::GetConfig {
                scope: Some("project".into())
            }]
        );

        // After News::ConfigLoaded delivers real source + revision, Settings renders the YAML and sends Revision CAS!
        let _ = app.update(Input::News(News::ConfigLoaded(
            yunta_protocol::views::ConfigSourceView {
                scope: "project".into(),
                source: "version: 1\nproject:\n  base: main\n".into(),
                revision: Some("abc123deadbeef".into()),
            },
        )));
        let rendered_settings: String = app
            .view(&View {
                glyphs: Glyphs::Unicode,
                motion: Motion::Still,
                posture: Posture::Terminal,
                beside: true,
            })
            .cells(&Cells::unicode(100), 25)
            .lines
            .iter()
            .map(surco_core::Line::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered_settings.contains("base: main"),
            "Settings must render loaded YAML source: {rendered_settings}"
        );
        let saved = app.update(Input::Key(Stroke::Char('w')));
        match saved.effects.first() {
            Some(Effect::SaveConfig(p)) => {
                assert_eq!(p.scope, "project");
                assert_eq!(p.source, "version: 1\nproject:\n  base: main\n");
                assert_eq!(
                    p.expected,
                    yunta_protocol::views::ExpectedRevision::Revision {
                        sha256: "abc123deadbeef".into()
                    }
                );
            }
            other => panic!("expected SaveConfig with Revision CAS, got {other:?}"),
        }

        // Switching scope while SaveConfig is in flight still reloads the saved scope on ConfigSaved.
        app.settings_scope = crate::workspace_views::SettingsScope::Person;
        let reload = app.update(Input::News(News::ConfigSaved {
            scope: "project".into(),
        }));
        assert_eq!(
            reload.effects,
            vec![Effect::GetConfig {
                scope: Some("project".into())
            }]
        );
    }

    #[test]
    fn frame_build_stays_under_5ms_and_two_simulated_hours_bound_memory() {
        let mut app = seeded_app();
        app.screen = ScreenId::PlanReview;
        let view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Terminal,
            beside: true,
        };
        let cells = Cells::unicode(120);

        // Warm once, then measure 200 full frames.
        let _ = app.view(&view).cells(&cells, 36);
        let started = Instant::now();
        let iterations = 200u32;
        for _ in 0..iterations {
            let frame = app.view(&view).cells(&cells, 36);
            assert_eq!(frame.lines.len(), 36);
        }
        let mean_ms = started.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);
        assert!(
            mean_ms < 5.0,
            "UI frame build exceeded 5 ms budget: {mean_ms:.3} ms"
        );

        // Two simulated hours (7200 1-second pulses + 1000 voice messages): voice ring stays bounded.
        for sec in 0..7200i64 {
            let _ = app.update(Input::Pulse(Tick {
                elapsed: Duration::from_secs(u64::try_from(sec).unwrap_or(0)),
                now: Timestamp::from_millis(sec * 1000),
            }));
            if sec < 1000 {
                let _ = app.update(Input::News(News::VoiceReceived(VoiceMessage {
                    run_id: RunId::example(),
                    session_id: SessionId::example(),
                    seq: u64::try_from(sec + 1).unwrap_or(1),
                    kind: "voice".into(),
                    text: format!("tick {sec}"),
                })));
            }
        }
        assert!(app.voice.len() <= 200, "voice buffer must stay bounded");
        let _ = YuntaApp::initial_effects();
    }

    #[test]
    fn workflow_editor_edit_to_redraw_on_fragua_stays_under_100ms_and_drawer_restores_focus() {
        let fragua = include_str!("../../../packs/fragua/workflows/fragua.yaml");
        let mut app = YuntaApp::new_web();
        app.workflow_editor = Some(crate::editor::WorkflowEditorState::from_source(
            "fragua", fragua,
        ));
        app.screen = ScreenId::WorkflowEditor;

        let view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Web,
            beside: true,
        };
        let t0 = Instant::now();
        assert!(app.update(Input::Key(Stroke::Char('a'))).handled);
        assert!(app.update(Input::Key(Stroke::Char('c'))).handled);
        let screen = app.view(&view);
        let _boxes = screen.boxes(&surco_core::Boxes::default());
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            elapsed_ms < 100.0,
            "workflow editor edit-to-redraw on fragua took {elapsed_ms:.2} ms (budget < 100 ms)"
        );

        // Verify drawer opens and restores focus to exact triggering PartId on Escape.
        app.open_drawer("Diff evidence", "part:change:task-1", "diff --git");
        assert!(app.drawer.is_some());
        assert!(app.update(Input::Key(Stroke::Decline)).handled);
        assert!(app.drawer.is_none());
        assert_eq!(app.focused_part_id.as_deref(), Some("part:change:task-1"));

        // Verify History route navigation without loops.
        app.navigate_to_route("/health");
        assert_eq!(app.screen, ScreenId::Health);
        app.navigate_to_route("/health");
        assert_eq!(app.screen, ScreenId::Health);
    }

    fn collect_pick_parts(el: &surco_core::boxes::Element, out: &mut Vec<surco_core::PartId>) {
        use surco_core::boxes::Element;
        match el {
            Element::Pick { part, content, .. } => {
                out.push(part.clone());
                collect_pick_parts(content, out);
            }
            Element::Stack { children, .. }
            | Element::Grid { children, .. }
            | Element::List {
                items: children, ..
            }
            | Element::Stream { rows: children, .. } => {
                for c in children {
                    collect_pick_parts(c, out);
                }
            }
            Element::Scroll { child, .. }
            | Element::Panel { child, .. }
            | Element::Group { child, .. }
            | Element::Fold { body: child, .. } => {
                collect_pick_parts(child, out);
            }
            Element::Memo { child, .. } => {
                collect_pick_parts(child, out);
            }
            Element::Split {
                primary, secondary, ..
            } => {
                collect_pick_parts(primary, out);
                collect_pick_parts(secondary, out);
            }
            Element::SummaryStrip {
                segments, table, ..
            } => {
                for s in segments {
                    if let Some(p) = &s.part {
                        out.push(p.clone());
                    }
                }
                collect_pick_parts(table, out);
            }
            Element::Chart { table, .. } => {
                collect_pick_parts(table, out);
            }
            _ => {}
        }
    }

    fn collect_button_parts(el: &surco_core::boxes::Element, out: &mut Vec<surco_core::PartId>) {
        use surco_core::boxes::Element;
        match el {
            Element::Button { part, .. } => out.push(part.clone()),
            Element::Pick { content: child, .. }
            | Element::Scroll { child, .. }
            | Element::Panel { child, .. }
            | Element::Group { child, .. }
            | Element::Fold { body: child, .. } => {
                collect_button_parts(child, out);
            }
            Element::Memo { child, .. } => {
                collect_button_parts(child, out);
            }
            Element::Stack { children, .. }
            | Element::Grid { children, .. }
            | Element::List {
                items: children, ..
            }
            | Element::Stream { rows: children, .. } => {
                for c in children {
                    collect_button_parts(c, out);
                }
            }
            Element::Split {
                primary, secondary, ..
            } => {
                collect_button_parts(primary, out);
                collect_button_parts(secondary, out);
            }
            _ => {}
        }
    }

    fn find_pick_part(screen: &surco_core::Screen, leaf: &str) -> surco_core::PartId {
        let sb = screen.boxes(&surco_core::Boxes::default());
        let mut picks = Vec::new();
        if let Some(c) = &sb.chrome {
            collect_pick_parts(c, &mut picks);
        }
        collect_pick_parts(&sb.main, &mut picks);
        if let Some(s) = &sb.side {
            collect_pick_parts(s, &mut picks);
        }
        if let Some(o) = &sb.overlay {
            collect_pick_parts(&o.body, &mut picks);
        }
        picks
            .into_iter()
            .find(|p| p.as_str().rsplit('/').next() == Some(leaf))
            .unwrap_or_else(|| {
                panic!("expected real Element::Pick with leaf `{leaf}` in Screen::boxes")
            })
    }

    #[test]
    fn workflow_editor_exercises_all_twelve_ops_edges_standby_cas_and_picker() {
        use surco_core::diagram::{EdgeKind, EdgeRole, Lane};
        use yunta_protocol::views::{ExpectedRevision, WorkflowPlace, WorkflowSourceView};

        let yaml = "version: 1\ndescription: Editor coverage\ndefaults:\n  on_failure: { \"*\": ask }\nnodes:\n  plan:\n    kind: agent\n    prompt: plan work\n    outputs: { tasks: tasks }\n  build:\n    kind: tasks\n    plan: self\n    after: [plan]\n    context: [nodes.plan.tasks]\n    prompt: build tasks\n    on_failure:\n      criteria: { to: repair, max: 2 }\n  review:\n    kind: gate\n    after: [build]\n    shows: [nodes.plan.tasks]\n    options:\n      - id: approve\n        label: Approve\n      - id: rework\n        label: Rework\n        to: plan\n  repair:\n    kind: agent\n    standby: true\n    prompt: repair failures\n";
        let web_view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Web,
            beside: true,
        };
        let mut app = YuntaApp::new_web();
        app.workflow_editor = Some(crate::editor::WorkflowEditorState::open(
            WorkflowSourceView {
                name: "demo".into(),
                place: WorkflowPlace::Project,
                source: yaml.into(),
                revision: "rev-orig-1".into(),
                inputs: Vec::new(),
                gates: Default::default(),
            },
        ));
        app.screen = ScreenId::WorkflowEditor;

        // Verify all 4 (EdgeKind, EdgeRole) mappings, Tasks/Gate reads, and standby Lane::Secondary.
        let chart = app.workflow_editor.as_ref().unwrap().build_flowchart();
        assert!(
            chart
                .edges
                .iter()
                .any(|e| e.kind == EdgeKind::Arrow && e.role == EdgeRole::Forward),
            "ContextRead must emit (Arrow, Forward): {:?}",
            chart.edges
        );
        assert!(
            chart
                .edges
                .iter()
                .any(|e| e.kind == EdgeKind::Open && e.role == EdgeRole::Forward),
            "After must emit (Open, Forward): {:?}",
            chart.edges
        );
        assert!(
            chart
                .edges
                .iter()
                .any(|e| e.kind == EdgeKind::Thick && e.role == EdgeRole::LoopBack),
            "Backward GateRoute must emit (Thick, LoopBack): {:?}",
            chart.edges
        );
        assert!(
            chart
                .edges
                .iter()
                .any(|e| e.kind == EdgeKind::Dotted && e.role == EdgeRole::SideLane),
            "FailureRoute must emit (Dotted, SideLane): {:?}",
            chart.edges
        );
        assert!(
            chart.groups.iter().any(|g| g.lane == Lane::Secondary),
            "standby node must be placed in Lane::Secondary group"
        );
        assert!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .rich_edges
                .iter()
                .any(|e| e.from == "plan"
                    && e.to == "build"
                    && e.kind == crate::editor::EditorEdgeKind::ContextRead),
            "Tasks context read must be collected"
        );
        assert!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .rich_edges
                .iter()
                .any(|e| e.from == "plan"
                    && e.to == "review"
                    && e.kind == crate::editor::EditorEdgeKind::ContextRead),
            "Gate shows read must be collected"
        );

        // Verify Canvas selection survives edits (set_chart in place).
        assert!(
            app.update(Input::Canvas(
                "main/0/canvas".into(),
                surco_core::canvas::CanvasInput::Pick(Some(surco_core::diagram::Chosen::Node(
                    "plan".into()
                ))),
            ))
            .handled
        );
        assert_eq!(
            app.workflow_editor.as_ref().unwrap().canvas.chosen(),
            Some(&surco_core::diagram::Chosen::Node("plan".into()))
        );
        let add_part = find_pick_part(&app.view(&web_view), "editor-add-node");
        assert!(app.update(Input::Pick(add_part)).handled);
        assert_eq!(
            app.workflow_editor.as_ref().unwrap().canvas.chosen(),
            Some(&surco_core::diagram::Chosen::Node("plan".into())),
            "Canvas selection must survive reparse_and_check edits"
        );

        // Verify cross-place CAS expects Absent, and conflict overwrite sends server `found` revision.
        assert_eq!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .save_params(false)
                .expected,
            ExpectedRevision::Revision {
                sha256: "rev-orig-1".into()
            }
        );
        let _ = app.update(Input::News(News::ProjectsLoaded(vec![
            "default=/tmp/default".into(),
            "payments=/tmp/payments".into(),
        ])));
        assert!(
            app.update(Input::Select {
                field: surco_core::PartId::from("main/0/editor-place"),
                value: "other:payments".into(),
            })
            .handled
        );
        assert_eq!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .save_params(false)
                .expected,
            ExpectedRevision::Absent,
            "cross-place save must expect Absent"
        );
        let conflict_err = yunta_protocol::error::ProtocolError::conflict(
            "already_exists",
            serde_json::json!({ "found": "sha-on-disk-99" }),
            "exists on disk",
        );
        let _ = app.update(Input::News(News::Error(conflict_err)));
        assert_eq!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .save_params(true)
                .expected,
            ExpectedRevision::Revision {
                sha256: "sha-on-disk-99".into()
            },
            "Save over conflict must pass server-reported `found` sha256"
        );

        // Verify workflow picker switches workflows via Effect::GetWorkflow.
        let switch_step = app.update(Input::Select {
            field: surco_core::PartId::from("main/0/editor-workflow"),
            value: "fragua".into(),
        });
        assert!(switch_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetWorkflow { name } if name == "fragua")));

        // Verify MoveOption, SetRoute, RemoveRoute honor option_id_draft & failure_key_draft via real Element::Pick.
        let added_id = app
            .workflow_editor
            .as_ref()
            .unwrap()
            .node_ids
            .last()
            .unwrap()
            .clone();
        assert!(
            app.update(Input::Canvas(
                "main/0/canvas".into(),
                surco_core::canvas::CanvasInput::Connect {
                    from: "review".into(),
                    to: added_id.clone(),
                },
            ))
            .handled
        );
        let edge_id = app
            .workflow_editor
            .as_ref()
            .unwrap()
            .rich_edges
            .iter()
            .find(|e| e.from == "review" && e.to == added_id)
            .unwrap()
            .id
            .clone();
        assert!(
            app.update(Input::Canvas(
                "main/0/canvas".into(),
                surco_core::canvas::CanvasInput::Pick(Some(surco_core::diagram::Chosen::Edge(
                    edge_id
                ))),
            ))
            .handled
        );
        assert!(
            app.update(Input::Canvas(
                "main/0/canvas".into(),
                surco_core::canvas::CanvasInput::Key(Stroke::Delete),
            ))
            .handled
        );
        assert!(!app
            .workflow_editor
            .as_ref()
            .unwrap()
            .rich_edges
            .iter()
            .any(|e| e.from == "review" && e.to == added_id));

        // Select newly added node -> RenameNode -> SetKey -> RemoveKey -> non-gate failure route -> RemoveNode.
        assert!(
            app.update(Input::Canvas(
                "main/0/canvas".into(),
                surco_core::canvas::CanvasInput::Pick(Some(surco_core::diagram::Chosen::Node(
                    added_id
                ))),
            ))
            .handled
        );
        let _ = app.update(Input::Edit {
            field: "main/0/editor-rename-input".into(),
            value: "verify-step".into(),
            selection: surco_core::Selection::collapsed(11),
        });
        let rename_part = find_pick_part(&app.view(&web_view), "editor-rename-apply");
        assert!(app.update(Input::Pick(rename_part)).handled);
        assert!(app
            .workflow_editor
            .as_ref()
            .unwrap()
            .node_ids
            .iter()
            .any(|n| n == "verify-step"));

        let _ = app.update(Input::Edit {
            field: "main/0/editor-key-name".into(),
            value: "description".into(),
            selection: surco_core::Selection::collapsed(11),
        });
        let _ = app.update(Input::Edit {
            field: "main/0/editor-key-value".into(),
            value: "Verify build".into(),
            selection: surco_core::Selection::collapsed(12),
        });
        let set_key_part = find_pick_part(&app.view(&web_view), "editor-set-key");
        assert!(app.update(Input::Pick(set_key_part)).handled);
        assert!(app
            .workflow_editor
            .as_ref()
            .unwrap()
            .source
            .contains("Verify build"));
        let rm_key_part = find_pick_part(&app.view(&web_view), "editor-remove-key");
        assert!(app.update(Input::Pick(rm_key_part)).handled);
        assert!(!app
            .workflow_editor
            .as_ref()
            .unwrap()
            .source
            .contains("Verify build"));

        let _ = app.update(Input::Edit {
            field: "main/0/editor-failure-key".into(),
            value: "flaky".into(),
            selection: surco_core::Selection::collapsed(5),
        });
        let _ = app.update(Input::Edit {
            field: "main/0/editor-route-target".into(),
            value: "repair".into(),
            selection: surco_core::Selection::collapsed(6),
        });
        let set_fail_route = find_pick_part(&app.view(&web_view), "editor-set-route");
        assert!(app.update(Input::Pick(set_fail_route)).handled);
        assert!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .rich_edges
                .iter()
                .any(|e| e.from == "verify-step"
                    && e.to == "repair"
                    && e.kind
                        == crate::editor::EditorEdgeKind::FailureRoute {
                            failure_key: "flaky".into()
                        }),
            "non-gate failure route must honor editor-failure-key draft"
        );
        let rm_fail_route = find_pick_part(&app.view(&web_view), "editor-remove-route");
        assert!(app.update(Input::Pick(rm_fail_route)).handled);
        let rm_node_part = find_pick_part(&app.view(&web_view), "editor-remove-node");
        assert!(app.update(Input::Pick(rm_node_part)).handled);
        assert!(!app
            .workflow_editor
            .as_ref()
            .unwrap()
            .node_ids
            .iter()
            .any(|n| n == "verify-step"));

        // Select gate `review` -> AddOption, MoveOption (by option_id_draft), SetRoute (on 2nd option), RemoveRoute, RemoveOption.
        assert!(
            app.update(Input::Canvas(
                "main/0/canvas".into(),
                surco_core::canvas::CanvasInput::Pick(Some(surco_core::diagram::Chosen::Node(
                    "review".into()
                ))),
            ))
            .handled
        );
        let _ = app.update(Input::Edit {
            field: "main/0/editor-opt-id".into(),
            value: "defer".into(),
            selection: surco_core::Selection::collapsed(5),
        });
        let _ = app.update(Input::Edit {
            field: "main/0/editor-opt-label".into(),
            value: "Defer".into(),
            selection: surco_core::Selection::collapsed(5),
        });
        let add_opt = find_pick_part(&app.view(&web_view), "editor-add-option");
        assert!(app.update(Input::Pick(add_opt)).handled);
        // Move `rework` (middle option, via option_id_draft) to index 0.
        let _ = app.update(Input::Edit {
            field: "main/0/editor-opt-id".into(),
            value: "rework".into(),
            selection: surco_core::Selection::collapsed(6),
        });
        let mv_opt = find_pick_part(&app.view(&web_view), "editor-move-option");
        assert!(app.update(Input::Pick(mv_opt)).handled);
        assert_eq!(
            app.workflow_editor
                .as_ref()
                .unwrap()
                .selected_gate_option_ids()
                .first()
                .map(String::as_str),
            Some("rework")
        );
        // Set route on `defer` (not first option!) using option_id_draft.
        let _ = app.update(Input::Edit {
            field: "main/0/editor-opt-id".into(),
            value: "defer".into(),
            selection: surco_core::Selection::collapsed(5),
        });
        let _ = app.update(Input::Edit {
            field: "main/0/editor-route-target".into(),
            value: "plan".into(),
            selection: surco_core::Selection::collapsed(4),
        });
        let set_route = find_pick_part(&app.view(&web_view), "editor-set-route");
        assert!(app.update(Input::Pick(set_route)).handled);
        assert!(app
            .workflow_editor
            .as_ref()
            .unwrap()
            .rich_edges
            .iter()
            .any(|e| e.kind
                == crate::editor::EditorEdgeKind::GateRoute {
                    option_id: "defer".into()
                }));
        let rm_route = find_pick_part(&app.view(&web_view), "editor-remove-route");
        assert!(app.update(Input::Pick(rm_route)).handled);
        let rm_opt = find_pick_part(&app.view(&web_view), "editor-remove-option");
        assert!(app.update(Input::Pick(rm_opt)).handled);
        assert!(!app
            .workflow_editor
            .as_ref()
            .unwrap()
            .selected_gate_option_ids()
            .iter()
            .any(|o| o == "defer"));
    }

    #[test]
    fn web_workspace_real_pick_elements_focus_policy_settings_and_plan_review_flows() {
        let mut app = seeded_app();
        app.posture = Posture::Web;
        app.screen = ScreenId::Today;
        app.current_route = "/today".into();
        let dec_id = DecisionId::example();
        app.runs[0]
            .decisions
            .push(yunta_protocol::views::DecisionSummaryView {
                id: dec_id.clone(),
                node: yunta_domain::id::NodePath::parse("approve-plan").unwrap(),
                kind: yunta_domain::event::DecisionKind::Gate,
                open: true,
                resolved_option: None,
                note_count: 0,
                expires_at: None,
            });
        app.runs[0].worker_recovery = Some(yunta_protocol::views::WorkerRecoveryView {
            lost_worker: "worker-a".into(),
            resumed_worker: "worker-b".into(),
            checkpoint_digest: "sha256:chk123".into(),
            interrupted_non_repeatable: false,
        });

        let web_view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Web,
            beside: true,
        };

        // 1. Verify chrome & main ActionBar emit REAL Element::Pick (zero Element::Button!) so surco-web dispatches Input::Pick.
        let initial_screen = app.view(&web_view);
        let initial_boxes = initial_screen.boxes(&surco_core::Boxes::default());
        let mut chrome_buttons = Vec::new();
        collect_button_parts(initial_boxes.chrome.as_ref().unwrap(), &mut chrome_buttons);
        assert!(
            chrome_buttons.is_empty(),
            "chrome must emit Element::Pick, never Element::Button: {chrome_buttons:?}"
        );
        let trigger = find_pick_part(&initial_screen, "today-inspect-evidence");

        // 2. Picking real "Inspect evidence" PartId opens OverlayKind::Drawer; closing restores exact PartId once (not sticky).
        assert!(app.update(Input::Pick(trigger.clone())).handled);
        let screen_open = app.view(&web_view);
        assert_eq!(
            screen_open.overlay.as_ref().map(|o| &o.kind),
            Some(&surco_core::components::OverlayKind::Drawer)
        );
        let close_part = find_pick_part(&screen_open, "drawer-close");
        assert!(app.update(Input::Pick(close_part)).handled);
        let screen_closed = app.view(&web_view);
        assert!(screen_closed.overlay.is_none());
        assert_eq!(screen_closed.focus, Some(trigger));
        // Input::Focus clears one-shot restoration so focus is never sticky.
        let nav_work_part = find_pick_part(&screen_closed, "nav-work");
        assert!(app.update(Input::Focus(nav_work_part.clone())).handled);
        assert_eq!(app.view(&web_view).focus, None);

        // 3. PlanReview in Web posture: clicking chrome `nav-today` navigates cleanly without picking decision option 1;
        //    clicking `place-1` switches place; clicking `plan-option-0` stages 2-step confirm without resolving immediately.
        let dec_part = find_pick_part(&app.view(&web_view), "today-decision-0");
        let dec_step = app.update(Input::Pick(dec_part));
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(dec_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetDecision(p) if p.decision_id == dec_id)));
        let pr_screen = app.view(&web_view);
        let nav_today_on_pr = find_pick_part(&pr_screen, "nav-today");
        let place_1_part = find_pick_part(&pr_screen, "place-1");
        assert!(app.update(Input::Pick(place_1_part)).handled);
        assert_eq!(app.plan_review.as_ref().unwrap().selected_place, 1);

        let opt_0_part = find_pick_part(&app.view(&web_view), "plan-option-0");
        let stage_step = app.update(Input::Pick(opt_0_part));
        assert!(
            stage_step.effects.is_empty(),
            "first click on PlanReview option must stage 2-step confirm, never resolve immediately"
        );
        assert!(app.plan_review.as_ref().unwrap().confirm.is_some());
        let confirm_yes = find_pick_part(&app.view(&web_view), "plan-confirm-yes");
        let resolve_step = app.update(Input::Pick(confirm_yes));
        assert!(resolve_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::ResolveDecision(_))));

        // Clicking chrome `nav-today` from PlanReview navigates to Today (never enters PlanReview digit keys).
        let _ = app.update(Input::Pick(nav_today_on_pr));
        assert_eq!(app.screen, ScreenId::Today);

        // Browser Back/Forward (`Input::Navigate`) to `/decisions/<id>` sets active_run and opens PlanReview
        // without emitting a `GetRun` that would kick the screen back to RunMap.
        let nav_dec_step = app.update(Input::Navigate(surco_core::Route::replace(format!(
            "/decisions/{dec_id}"
        ))));
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(
            !nav_dec_step
                .effects
                .iter()
                .any(|e| matches!(e, Effect::GetRun { .. })),
            "navigating to /decisions/<id> must not emit GetRun that overwrites PlanReview"
        );
        assert!(nav_dec_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetDecision(p) if p.decision_id == dec_id)));
        let loaded_dec = app.plan_review.as_ref().unwrap().decision.clone();
        let _ = app.update(Input::News(News::DecisionLoaded(loaded_dec)));
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(app.plan_review.is_some());

        // 4. Policy-gated metrics bootstrap: fresh web app does NOT emit metrics before policy loads,
        //    and emits zero metrics when metrics_allowed == false (zero Mark::Failed banner).
        let mut fresh_web = YuntaApp::new_web();
        let boot_step = fresh_web.update(Input::Posture(Posture::Web));
        assert!(!boot_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetMetricsSummary | Effect::GetMetricsFlaky)));
        let denied_policy = yunta_protocol::methods::PolicyStatusView {
            active: true,
            policy: yunta_domain::policy::OrgPolicy {
                metrics_allowed: false,
                ..Default::default()
            },
            key_id: None,
            public_key_hex: None,
            expires_at_ms: None,
            bundle: None,
            gateway_enabled: false,
        };
        let policy_step = fresh_web.update(Input::News(News::PolicyStatusLoaded(Box::new(
            denied_policy.clone(),
        ))));
        assert!(policy_step.effects.is_empty());
        assert!(fresh_web.last_error.is_none());

        // Health cohort pick routes to Work filtered by cohort status, and checkpoint recovery banner renders.
        app.screen = ScreenId::Health;
        app.current_route = "/health".into();
        let cohort_pick = find_pick_part(&app.view(&web_view), "health-cohort-waiting");
        let _ = app.update(Input::Pick(cohort_pick));
        assert_eq!(app.screen, ScreenId::Work);
        assert_eq!(app.work_filter, "waiting");
        let work_dbg = format!("{:?}", app.view(&web_view).main);
        assert!(work_dbg.contains("Worker Recovery"));
        assert!(work_dbg.contains("sha256:chk123"));

        // Work filter matches request text too.
        let _ = app.update(Input::Edit {
            field: "main/1/work-filter".into(),
            value: "packs".into(),
            selection: surco_core::Selection::collapsed(5),
        });
        let work_run_part = find_pick_part(&app.view(&web_view), "work-run-0");
        let run_step = app.update(Input::Pick(work_run_part));
        assert_eq!(app.screen, ScreenId::RunMap);
        assert!(run_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetRun { .. })));
        assert!(format!("{:?}", app.view(&web_view).main).contains("Worker Recovery"));

        // Runs screen `run-0-0` pick opens RunMap directly.
        app.screen = ScreenId::Runs;
        let runs_pick = find_pick_part(&app.view(&web_view), "run-0-0");
        let runs_step = app.update(Input::Pick(runs_pick));
        assert_eq!(app.screen, ScreenId::RunMap);
        assert!(runs_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetRun { .. })));

        // Health respects policy.metrics_allowed: false (hides Health chrome item & shows disabled notice).
        app.screen = ScreenId::Health;
        app.current_route = "/health".into();
        let _ = app.update(Input::News(News::PolicyStatusLoaded(Box::new(
            denied_policy,
        ))));
        let health_disabled_screen = app.view(&web_view);
        assert!(!format!("{:?}", health_disabled_screen.chrome).contains("nav-health"));
        assert!(format!("{:?}", health_disabled_screen.main).contains("disabled by policy"));

        // 5. Settings scope tabs switch directly (Person -> Organization) and textarea edit before ConfigLoaded
        //    never marks loaded prematurely or gets clobbered by late ConfigLoaded.
        app.screen = ScreenId::Settings;
        app.current_route = "/settings".into();
        app.person_config_loaded = false;
        app.person_config_dirty = false;
        app.person_config_source.clear();
        app.person_config_revision = None;
        app.settings_scope = crate::workspace_views::SettingsScope::Person;
        let _ = app.update(Input::Edit {
            field: "main/3/settings-yaml".into(),
            value: "version: 1\n# unsaved edit\n".into(),
            selection: surco_core::Selection::collapsed(26),
        });
        assert!(
            !app.person_config_loaded,
            "editing settings textarea must not mark config loaded before ConfigLoaded arrives"
        );
        let premature_save = app.update(Input::Pick(find_pick_part(
            &app.view(&web_view),
            "settings-save",
        )));
        assert!(!premature_save
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SaveConfig(_))));
        let _ = app.update(Input::News(News::ConfigLoaded(
            yunta_protocol::views::ConfigSourceView {
                scope: "person".into(),
                source: "version: 1\n# stale server text\n".into(),
                revision: Some("rev-person-42".into()),
            },
        )));
        assert!(app.person_config_loaded);
        assert_eq!(app.person_config_revision.as_deref(), Some("rev-person-42"));
        assert!(
            app.person_config_source.contains("# unsaved edit"),
            "late ConfigLoaded must not clobber dirty user edits"
        );
        let org_tab = find_pick_part(&app.view(&web_view), "settings-scope-org");
        let _ = app.update(Input::Pick(org_tab));
        assert_eq!(
            app.settings_scope,
            crate::workspace_views::SettingsScope::Organization
        );

        // 6. Knowledge: Search button still runs a second search when hits are non-empty, and
        //    learning-dismiss-1 dismisses proposal #1 (not #0).
        app.screen = ScreenId::Knowledge;
        app.current_route = "/knowledge".into();
        let _ = app.update(Input::News(News::KnowledgeSearchLoaded(vec![
            yunta_protocol::methods::KnowledgeSearchHit {
                source_id: "org-standards".into(),
                path: "security/oauth.md".into(),
                precedence: 900,
                pinned_sha: None,
                snippet: "Use PKCE".into(),
                score: 10,
            },
        ])));
        let _ = app.update(Input::Edit {
            field: "main/1/knowledge-search".into(),
            value: "tls".into(),
            selection: surco_core::Selection::collapsed(3),
        });
        let search_part = find_pick_part(&app.view(&web_view), "knowledge-search-go");
        let search_step = app.update(Input::Pick(search_part));
        assert!(search_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SearchKnowledge(p) if p.query == "tls")));

        let _ = app.update(Input::News(News::LearningProposalsLoaded(vec![
            yunta_domain::learning::LearningProposal {
                proposal_id: "prop-0".into(),
                cluster_key: "test:a".into(),
                target_source_id: "org".into(),
                target_path: "a.md".into(),
                title: "First".into(),
                summary: "First".into(),
                status: yunta_domain::learning::LearningProposalStatus::DraftPrOpen,
                pr_number: Some(1),
                pr_url: None,
                cooldown_until_ms: None,
                requires_human_judge_review: false,
                created_at_ms: 1000,
            },
            yunta_domain::learning::LearningProposal {
                proposal_id: "prop-1".into(),
                cluster_key: "test:b".into(),
                target_source_id: "org".into(),
                target_path: "b.md".into(),
                title: "Second".into(),
                summary: "Second".into(),
                status: yunta_domain::learning::LearningProposalStatus::DraftPrOpen,
                pr_number: Some(2),
                pr_url: None,
                cooldown_until_ms: None,
                requires_human_judge_review: false,
                created_at_ms: 1001,
            },
        ])));
        let dismiss_1 = find_pick_part(&app.view(&web_view), "learning-dismiss-1");
        let dismiss_step = app.update(Input::Pick(dismiss_1));
        assert!(dismiss_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::DismissLearningProposal(p) if p.proposal_id == "prop-1")));
    }

    #[test]
    fn desktop_posture_continuity_menus_notifications_daemon_popover_and_file_handoff() {
        use surco_core::{Ask, Key, Mods, NotifyAction};

        let daemons = vec![
            crate::desktop_state::DesktopDaemonOption {
                id: "local:/tmp/a.sock".into(),
                label: "local-daemon".into(),
                is_remote: false,
            },
            crate::desktop_state::DesktopDaemonOption {
                id: "remote:https://team.example:8443".into(),
                label: "team.example:8443".into(),
                is_remote: true,
            },
        ];
        let mut app = YuntaApp::new_desktop("local-daemon", false, daemons);
        let desktop_view = View {
            glyphs: Glyphs::Unicode,
            motion: Motion::Still,
            posture: Posture::Desktop,
            beside: true,
        };

        // 1. Desktop chrome renders calmly with Element::Pick and passes Surco desktop box checks.
        let boot_step = app.update(Input::Posture(Posture::Desktop));
        assert!(boot_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::ListRuns { all: true })));
        let boot_screen = app.view(&desktop_view);
        assert!(check_screen_boxes(&boot_screen, Posture::Desktop).is_ok());

        // 2. Establish `Payments` foreground state, switch via Cmd+K to `API`, receive live
        //    background `News::DecisionRequested` + `News::RunUpdated`, verify non-destructive
        //    `Ask::Notify` + `SyncTray` without stealing focus/draft, then switch back to `Payments`.
        app.switch_desktop_session("Payments");
        app.desktop.current_mut().open_file = Some("crates/payments/src/charge.rs".into());
        app.focused_part_id = Some("main/0/plan-task-1".into());
        app.live_session.draft = "Check idempotency header".into();
        let mut seeded_pr = crate::plan_review::PlanReviewState::open(
            yunta_render::stories::sample_plan_review_decision(),
        );
        seeded_pr.scroll = 148;
        app.plan_review = Some(seeded_pr);
        app.screen = ScreenId::PlanReview;

        // Open Cmd+K switcher overlay and switch to `API`.
        let open_k = app.update(Input::Key(Stroke::Chord(Mods::CMD, Key::Char('k'))));
        assert!(open_k.handled);
        assert!(app.session_switcher_open);
        assert!(check_screen_boxes(&app.view(&desktop_view), Posture::Desktop).is_ok());
        let switch_api = app.switch_desktop_session("API");
        assert!(switch_api
            .effects
            .iter()
            .any(|e| matches!(e, Effect::SyncTray { .. })));
        assert_eq!(app.desktop.active_session, "API");
        assert!(app.live_session.draft.is_empty());

        // Live DecisionRequested arrives while viewing `API`: must emit non-destructive `Ask::Notify`
        // + `SyncTray` (`pending_decisions == 1`) without stealing active session or screen!
        let live_run_id = RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAW").unwrap();
        let live_dec_id = DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB1").unwrap();
        let notify_step = app.update(Input::News(News::DecisionRequested {
            run_id: live_run_id.clone(),
            decision_id: live_dec_id.clone(),
        }));
        assert_eq!(app.desktop.active_session, "API");
        assert!(notify_step.asks.iter().any(|ask| matches!(
            ask,
            Ask::Notify {
                id,
                action: Some(NotifyAction::Navigate(route)),
                ..
            } if id == live_dec_id.as_str() && route.path == format!("/decisions/{live_dec_id}")
        )));
        assert!(notify_step.effects.iter().any(|e| matches!(
            e,
            Effect::SyncTray {
                pending_decisions: 1,
                title
            } if title.contains("(1 pending)")
        )));
        // Duplicate push for the same decision must NOT re-emit a duplicate OS notification.
        let dup_step = app.update(Input::News(News::DecisionRequested {
            run_id: live_run_id.clone(),
            decision_id: live_dec_id.clone(),
        }));
        assert!(dup_step.asks.is_empty());

        // Activating the OS notification route `/decisions/<id>` while viewing a DIFFERENT
        // active run and while a modal drawer is open MUST close the drawer, clear stale
        // `active_run`, emit `GetDecision` + `ListRuns`, and accept `DecisionLoaded(Dec B)`!
        let run_a = seeded_app().runs[0].clone();
        app.active_run = Some(run_a.clone());
        app.runs.push(run_a.clone());
        app.open_drawer("Stale drawer", "main/0/btn", "old evidence");
        let click_notif = app.update(Input::Navigate(surco_core::Route::push(format!(
            "/decisions/{live_dec_id}"
        ))));
        assert!(app.drawer.is_none(), "navigation must close open drawer");
        assert!(
            app.active_run.is_none(),
            "navigating to a decision on an unloaded run must clear stale active_run"
        );
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(click_notif.effects.iter().any(|e| matches!(
            e,
            Effect::GetDecision(p) if p.run_id == live_run_id && p.decision_id == live_dec_id
        )));
        let mut dec_b = yunta_render::stories::sample_plan_review_decision();
        dec_b.run = live_run_id.clone();
        dec_b.id = live_dec_id.clone();
        let _ = app.update(Input::News(News::DecisionLoaded(dec_b)));
        assert_eq!(
            app.plan_review.as_ref().map(|p| &p.decision.id),
            Some(&live_dec_id),
            "DecisionLoaded for notified decision must NOT be dropped"
        );

        // Switch back `API -> Payments` via Cmd+K (testing Backspace + Char typing + Enter)
        // and confirm EVERY continuity field AND `Screen.focus` survived!
        let _ = app.update(Input::Key(Stroke::Chord(Mods::CMD, Key::Char('k'))));
        for ch in "PaymentsX".chars() {
            assert!(app.update(Input::Key(Stroke::Char(ch))).handled);
        }
        assert!(app.update(Input::Key(Stroke::Backspace)).handled);
        assert_eq!(app.session_switcher_query, "Payments");
        let restored_step = app.update(Input::Key(Stroke::Enter));
        assert!(restored_step.handled);
        assert_eq!(app.desktop.active_session, "Payments");
        assert_eq!(
            app.desktop.current().and_then(|c| c.open_file.as_deref()),
            Some("crates/payments/src/charge.rs")
        );
        assert_eq!(app.focused_part_id.as_deref(), Some("main/0/plan-task-1"));
        assert_eq!(app.live_session.draft, "Check idempotency header");
        assert_eq!(app.plan_review.as_ref().unwrap().scroll, 148);
        assert_eq!(
            app.view(&desktop_view).focus.as_ref().map(|p| p.as_str()),
            Some("main/0/plan-task-1"),
            "session switch must restore Screen.focus to the saved PartId"
        );

        // Typing a destination (`Health`) in Cmd+K and pressing Enter jumps directly to Health!
        let _ = app.update(Input::Key(Stroke::Chord(Mods::CMD, Key::Char('k'))));
        for ch in "Health".chars() {
            assert!(app.update(Input::Key(Stroke::Char(ch))).handled);
        }
        let jump_health = app.update(Input::Key(Stroke::Enter));
        assert!(jump_health.handled);
        assert_eq!(app.screen, ScreenId::Health);

        // Real run switch `Run A (PlanReview with note_draft + Input::Laid scroll) -> Run B -> Run A`
        // preserves PlanReview note draft and scroll across live `RunLoaded`!
        let mut run_b = run_a.clone();
        run_b.id = live_run_id.clone();
        app.runs = vec![run_a.clone(), run_b.clone()];
        let _ = app.switch_desktop_session(run_a.id.as_str());
        app.plan_review = Some(crate::plan_review::PlanReviewState::open(
            yunta_render::stories::sample_plan_review_decision(),
        ));
        app.screen = ScreenId::PlanReview;
        assert!(app.update(Input::Key(Stroke::Char('n'))).handled);
        for ch in "Keep note across run switch".chars() {
            assert!(app.update(Input::Key(Stroke::Char(ch))).handled);
        }
        let _ = app.update(Input::Laid(surco_core::ScreenLaid {
            main: surco_core::Laid::new(42, 20, 100),
            side: None,
            overlay: None,
        }));
        app.plan_review.as_mut().unwrap().scroll = 42;
        let _ = app.switch_desktop_session(run_b.id.as_str());
        assert_eq!(app.desktop.active_session, run_b.id.as_str());
        let _ = app.switch_desktop_session(run_a.id.as_str());
        // Simulate `GetRun` response arriving after switching back to Run A.
        let _ = app.update(Input::News(News::RunLoaded(run_a.clone())));
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(app
            .plan_review
            .as_ref()
            .and_then(|pr| pr.note_draft.as_ref())
            .is_some_and(|d| d.text.contains("Keep note across run switch")));

        // `Cmd+R` refresh while on PlanReview with an active note draft MUST preserve PlanReview & draft!
        let refresh_step = app.update(Input::Key(Stroke::Chord(Mods::CMD, Key::Char('r'))));
        assert!(refresh_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::GetRun { .. })));
        let _ = app.update(Input::News(News::RunLoaded(run_a.clone())));
        assert_eq!(app.screen, ScreenId::PlanReview);
        assert!(app
            .plan_review
            .as_ref()
            .and_then(|pr| pr.note_draft.as_ref())
            .is_some_and(|d| d.text.contains("Keep note across run switch")));
        // Cancel draft so subsequent PlanReview checks start clean.
        assert!(app.update(Input::Key(Stroke::Decline)).handled);

        // 3. Command-chord menu shortcuts (Cmd+1..4, Cmd+,, Cmd+E, Cmd+R) work cleanly on PlanReview
        //    without triggering PlanReview decision option digits `1`..`4`!
        app.screen = ScreenId::PlanReview;
        assert!(app.plan_review.as_ref().unwrap().confirm.is_none());
        let cmd_1 = app.update(Input::Key(Stroke::Chord(Mods::CMD, Key::Char('1'))));
        assert!(cmd_1.handled);
        assert_eq!(app.screen, ScreenId::Today);
        assert!(app.plan_review.as_ref().unwrap().confirm.is_none());
        let cmd_comma = app.update(Input::Key(Stroke::Chord(Mods::CMD, Key::Char(','))));
        assert!(cmd_comma.handled);
        assert_eq!(app.screen, ScreenId::Settings);

        // 4. Multi-daemon popover anchored to exact `desktop-daemon-anchor` PartId passes
        //    `check_screen_boxes` and picking remote daemon emits `Effect::SwitchDaemon`.
        let anchor_part = find_pick_part(&app.view(&desktop_view), "desktop-daemon-anchor");
        assert!(app.update(Input::Pick(anchor_part)).handled);
        let popover_screen = app.view(&desktop_view);
        assert!(
            check_screen_boxes(&popover_screen, Posture::Desktop).is_ok(),
            "desktop daemon popover overlay must anchor cleanly to rendered PartId"
        );
        let pick_remote = find_pick_part(&popover_screen, "desktop-daemon-pick-1");
        let switch_step = app.update(Input::Pick(pick_remote));
        assert!(switch_step.effects.iter().any(|e| matches!(
            e,
            Effect::SwitchDaemon { target_id } if target_id == "remote:https://team.example:8443"
        )));

        // 5. Local file handoff emits `Effect::OpenLocalFile`; after switching to remote server,
        //    clicking the same proof file opens read-only `OverlayKind::Drawer` with `Code`,
        //    modal Drawer traps non-Decline keys (`q`, `1`), and closing restores exact `PartId`!
        app.screen = ScreenId::PlanReview;
        let local_proof = find_pick_part(&app.view(&desktop_view), "desktop-proof-file-0");
        let local_step = app.update(Input::Pick(local_proof));
        assert!(local_step
            .effects
            .iter()
            .any(|e| matches!(e, Effect::OpenLocalFile { .. })));

        let switched_news = app.update(Input::News(News::DaemonSwitched {
            target_id: "remote:https://team.example:8443".into(),
            label: "team.example:8443".into(),
            is_remote: true,
        }));
        assert!(app.desktop_is_remote);
        assert_eq!(app.desktop.active_daemon_label, "team.example:8443");
        assert_eq!(
            app.desktop.active_daemon_id,
            "remote:https://team.example:8443"
        );
        assert!(app.pushed_open_decisions.is_empty());
        assert!(switched_news
            .effects
            .iter()
            .any(|e| matches!(e, Effect::ListRuns { all: true })));

        app.plan_review = Some(crate::plan_review::PlanReviewState::open(
            yunta_render::stories::sample_plan_review_decision(),
        ));
        app.screen = ScreenId::PlanReview;
        let remote_proof = find_pick_part(&app.view(&desktop_view), "desktop-proof-file-0");
        let remote_origin = remote_proof.as_str().to_string();
        let remote_step = app.update(Input::Pick(remote_proof));
        assert!(remote_step.effects.is_empty());
        assert!(app.drawer.is_some());
        let drawer_screen = app.view(&desktop_view);
        assert!(check_screen_boxes(&drawer_screen, Posture::Desktop).is_ok());
        // Modal Drawer MUST block `q` (no Ask::Leave) and `1` (no PlanReview confirm)!
        let blocked_q = app.update(Input::Key(Stroke::Char('q')));
        assert!(!blocked_q.handled);
        assert!(blocked_q.asks.is_empty());
        let blocked_1 = app.update(Input::Key(Stroke::Char('1')));
        assert!(!blocked_1.handled);
        assert!(app.plan_review.as_ref().unwrap().confirm.is_none());
        // `Decline` closes the drawer and restores focus to exact origin `PartId`.
        assert!(app.update(Input::Key(Stroke::Decline)).handled);
        assert!(app.drawer.is_none());
        assert_eq!(
            app.restore_focus_part.as_deref(),
            Some(remote_origin.as_str())
        );
    }

    #[test]
    fn route_navigation_clears_pending_open_run_backfills_decision_run_and_handles_grapheme_paste()
    {
        let mut app = YuntaApp::new_web();
        let sample_dec = yunta_render::stories::sample_plan_review_decision();
        let mut sample_run = seeded_app().runs.into_iter().next().unwrap();
        sample_run.id = sample_dec.run.clone();
        app.update(Input::News(News::RunsLoaded(vec![sample_run.clone()])));

        // Navigating to /runs/<id> sets pending_open_run; navigating to /work?filter= clears it.
        app.update(Input::Navigate(surco_core::Route::push(format!(
            "/runs/{}",
            sample_run.id
        ))));
        assert_eq!(app.screen, ScreenId::RunMap);
        app.update(Input::Navigate(surco_core::Route::push(
            "/work/?filter=pay+api",
        )));
        assert_eq!(app.screen, ScreenId::Work);
        assert_eq!(app.work_filter, "pay api");
        // Late RunLoaded for the previously requested run must NOT jump back to RunMap.
        app.update(Input::News(News::RunLoaded(sample_run.clone())));
        assert_eq!(app.screen, ScreenId::Work);

        // Navigating to /settings?scope=project selects the Project tab cleanly.
        app.update(Input::Navigate(surco_core::Route::push(
            "/settings?scope=project",
        )));
        assert_eq!(app.screen, ScreenId::Settings);
        assert_eq!(
            app.settings_scope,
            crate::workspace_views::SettingsScope::Project
        );

        // News::DecisionLoaded backfills active_run from runs when active_run is None.
        app.active_run = None;
        app.update(Input::News(News::DecisionLoaded(sample_dec.clone())));
        assert_eq!(
            app.active_run.as_ref().map(|r| &r.id),
            Some(&sample_dec.run)
        );

        // Paste + grapheme-safe Backspace in LiveSession draft removes full ZWJ emoji atomically.
        app.screen = ScreenId::LiveSession;
        app.live_session.typing = true;
        assert!(
            app.update(Input::Paste(
                "hi \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}".into()
            ))
            .handled
        );
        assert!(app.update(Input::Key(Stroke::Backspace)).handled);
        assert_eq!(app.live_session.draft, "hi ");
    }
}
