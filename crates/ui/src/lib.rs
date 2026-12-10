//! Host-independent Surco interactive application for Yunta (`wasm32`-ready).
//!
//! Its map:
//! - `intent`: Protocol-backed [`intent::Effect`] requests and incoming [`intent::News`] updates.
//! - `plan_review`: Interactive Plan Review Desk state machine, note passage selection, and 2-step confirmation.
//! - `app`: [`app::YuntaApp`] implementing [`surco_core::App`] across all six interactive screens.
//! - `stories`: Seeded [`stories::ScreenStory`] catalog for guards, golden matrix checks, and frame benchmarks.

pub mod app;
pub mod intent;
pub mod plan_review;
pub mod stories;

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
                cap: "weighted_tokens".into(),
                amount: 100_000,
            }),
            Effect::SyncRun {
                run_id: RunId::example(),
            },
            Effect::GetDaemonStatus,
            Effect::GetProviderStatus,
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
                .unwrap_or_else(|e| panic!("boxes guard failed on {}: {e}", story.name));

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
}
