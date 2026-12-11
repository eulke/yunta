//! Host-independent Surco interactive application for Yunta (`wasm32`-ready).
//!
//! Its map:
//! - `intent`: Protocol-backed [`intent::Effect`] requests and incoming [`intent::News`] updates.
//! - `plan_review`: Interactive Plan Review Desk state machine, note passage selection, and 2-step confirmation.
//! - `editor`: Visual and keyboard workflow editor ([`editor::WorkflowEditorState`]) over span-preserving YAML edits.
//! - `workspace_views`: 3-layer calm workspace destinations (`Today`, `Work`, `Health`, `Knowledge`, 3-scope `Settings`) and evidence drawer state.
//! - `desktop_state`: `Posture::Desktop` single-foreground session continuity, drawer focus restoration, non-destructive notification routing, and file handoff.
//! - `app`: [`app::YuntaApp`] implementing [`surco_core::App`] across Terminal, Web, and Desktop postures.
//! - `stories`: Seeded [`stories::ScreenStory`] catalog for guards, golden matrix checks, and frame benchmarks.

pub mod app;
pub mod desktop_state;
pub mod editor;
pub mod intent;
pub mod plan_review;
pub mod stories;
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
            }),
            Effect::InterruptSession(SessionMessageParams {
                run_id: RunId::example(),
                session_id: None,
                message: Some("stop".into()),
            }),
            Effect::StopRun {
                run_id: RunId::example(),
            },
            Effect::ResumeRun(RunResumeParams {
                run_id: RunId::example(),
                grant_tokens: None,
                runner_override: None,
            }),
            Effect::CloseRun {
                run_id: RunId::example(),
            },
            Effect::GrantRun(RunGrantParams {
                run_id: RunId::example(),
                cap: "tokens".into(),
                amount: 100_000,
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
        ];
        for eff in sample_effects {
            let method = eff.method();
            assert!(
                !method.is_internal(),
                "UI effect {eff:?} must not target internal transport method `{}`",
                method.name()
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
}
