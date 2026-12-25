//! Presentation layer for Yunta: single prose glossary, canonical workflow
//! graph topology conversion, proof-file helper folding, and pure
//! [`surco_core::Document`] builders shared by CLI, MCP, receipts, and bridges.
//!
//! `yunta-render` never touches I/O, never knows which medium draws it, and
//! compiles cleanly for `wasm32-unknown-unknown`.
//!
//! Its map:
//! - `blocks`: Ergonomic `surco-core` [`surco_core::Document`] and [`surco_core::Block`] helper builders.
//! - `model_picker`: What every model picker shows and does: lists by provider, effort, search, and when the lists are asked for.
//! - `new_run`: State machine of the New run screen: what it holds, sends and says, for the terminal and the desktop to paint.
//! - `next_model`: The model a stopped run goes on with: what it starts on, and the pick a resume or a retry sends.
//! - `plan`: Plan review `Document` builder, proof-file helper folding, exact task finding matching, and confirmation prose formatters.
//! - `project_runners`: The runners a project has, for who writes a workflow: the rule of each and what it runs here.
//! - `run_window`: State machine of a run's window: its box, decisions, confirmations, live words and side chat, for every screen to paint.
//! - `runner_settings`: The runners in Settings: the rule and the fallbacks of each, and the edits a person's changes make.
//! - `voice`: Shared live activity labels, grouped outcomes and tool disclosures for native clients.
//! - `views`: Human prose glossary, canonical `WorkflowGraphView` to `GraphSpec` topology converter, and `Document` builders for core protocol views and errors.
//! - `method_views`: Protocol-wide `Document` dispatch covering every non-internal RPC method.
//! - `words`: Counts, lists, sentences and how long ago something was, written one way.
//! - `stories`: Named `Stories` catalog exercising rendered pages in terminal cells and Markdown.

pub(crate) mod blocks;
pub mod method_views;
pub mod model_picker;
pub mod new_run;
pub mod next_model;
pub mod plan;
pub mod project_runners;
pub mod run_window;
pub mod runner_settings;
pub mod stories;
pub mod views;
pub mod voice;
pub mod words;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_domain::document::{Part, Passage};
    use yunta_domain::id::TaskId;
    use yunta_protocol::views::{DecisionView, NoteState, NoteView};

    use crate::plan::{
        build_change_code, fold_proof_file, render_decision, CodeRow, DEFAULT_CHANGE_CUT,
    };
    use crate::stories::{all_stories, sample_plan_review_decision};

    fn plain_terminal(width: u16, glyphs: GlyphSet) -> Terminal {
        Terminal::new(width, Theme::dark(), ColorDepth::Plain, glyphs, false)
    }

    #[test]
    fn every_story_renders_in_cells_and_markdown() {
        let term = plain_terminal(100, GlyphSet::Unicode);
        let term_ascii = plain_terminal(80, GlyphSet::Ascii);

        for story in all_stories() {
            let cells_out = term.draw(&story.doc);
            let ascii_out = term_ascii.draw(&story.doc);
            let md_out = surco_markdown::page(&story.doc);
            assert!(
                !cells_out.trim().is_empty(),
                "story {} produced empty unicode cells",
                story.name
            );
            assert!(
                !ascii_out.trim().is_empty(),
                "story {} produced empty ascii cells",
                story.name
            );
            assert!(
                !md_out.trim().is_empty(),
                "story {} produced empty markdown",
                story.name
            );
        }
    }

    /// The fixture every screen paints holds a decision exactly as the protocol sends it, worded
    /// by the engine's owners of those words, and the decision page the CLI and MCP print reads
    /// every line it lists, each option with the id a person types. The page they print for an
    /// answer reads what the answer applied, in the lines the fixture lists after it.
    ///
    /// Reached by: `crates/domain/src/drift.rs`, `crates/domain/src/grant.rs`, `crates/testkit/data/live_change_decisions.json`, `crates/render/src/method_views/core.rs`
    #[test]
    fn the_live_change_fixture_reads_in_the_engines_words_on_the_decision_page() {
        use yunta_domain::config::ConfigScope;
        use yunta_domain::event::CapKind;
        use yunta_domain::grant::{cap_stop, granted, GrantProposal};
        use yunta_domain::id::NodePath;
        use yunta_protocol::methods::Method;
        use yunta_protocol::views::GrantProposalView;

        use crate::method_views::render_method_result;
        use crate::plan::{applied_lines, runner_change_line};

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../testkit/data/live_change_decisions.json"
        ))
        .unwrap();
        let case = |name: &str| -> (DecisionView, Vec<String>) {
            let raw = &fixture[name]["view"];
            let view: DecisionView = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(
                &serde_json::to_value(&view).unwrap(),
                raw,
                "the {name} view is written as the protocol sends it"
            );
            let lines = serde_json::from_value(fixture[name]["lines"].clone()).unwrap();
            (view, lines)
        };

        let (failure, failure_lines) = case("failure");
        let drift = failure.config_drift.as_ref().unwrap();
        assert_eq!(
            drift.heading,
            yunta_domain::drift::heading(Some(ConfigScope::Project))
        );
        assert_eq!(
            drift.kept,
            yunta_domain::drift::kept(&["commands".into(), "guards".into()], true)
        );
        let labels: Vec<Option<&str>> = failure.menu.iter().map(|e| e.label.as_deref()).collect();
        assert_eq!(
            labels,
            [
                Some(yunta_domain::drift::RETRY_AS_IT_WAS_LABEL),
                Some(yunta_domain::drift::REBIND_LABEL),
                Some("Stop run")
            ]
        );
        let row = runner_change_line(&drift.runners[0]);
        assert!(failure_lines.contains(&row));
        let after: Vec<String> =
            serde_json::from_value(fixture["failure"]["after_rebind"].clone()).unwrap();

        let (cap, cap_lines) = case("cap");
        let sort = NodePath::parse("sort").unwrap();
        let (used, allowed) = (1_800_400, 1_800_000);
        assert_eq!(
            cap.question,
            cap_stop(&sort, CapKind::WallTime, used, allowed)
        );
        let proposal = GrantProposal::for_cap(CapKind::WallTime, used, allowed, &sort);
        assert_eq!(cap.menu[0].label, Some(proposal.label()));
        assert_eq!(cap.menu[0].grant, Some(GrantProposalView::from(&proposal)));
        let after_grant: Vec<String> =
            serde_json::from_value(fixture["cap"]["after_grant"].clone()).unwrap();
        assert_eq!(
            after_grant,
            [granted(
                proposal.cap,
                proposal.amount,
                proposal.node.as_ref()
            )]
        );

        let run = serde_json::json!({
            "id": failure.run, "revision": 5, "workflow": "build", "status": "running",
            "base_sha": "abc1234", "head_commit": "abc1234", "route": { "nodes": [] },
            "tasks": [], "decisions": [], "findings": [], "sessions": [], "trees": [],
            "delivery": [], "usage": yunta_protocol::views::UsageView::default(),
        });
        for (result, after) in [
            (
                serde_json::json!({ "run": run, "rebound": drift.runners }),
                &after,
            ),
            (
                serde_json::json!({ "run": run, "granted": after_grant[0] }),
                &after_grant,
            ),
            (
                serde_json::json!({ "run": run, "picked": {
                    "provider": "codex", "cli": "codex", "id": "gpt-6.3-astra",
                    "name": "GPT 6.3 Astra", "effort": "low",
                } }),
                &vec!["goes on with GPT 6.3 Astra · Low".to_owned()],
            ),
        ] {
            let resolved = serde_json::from_value(result.clone()).unwrap();
            assert_eq!(&applied_lines(&resolved), after);
            let page = render_method_result(Method::DecisionResolve, &result).unwrap();
            let cells = plain_terminal(140, GlyphSet::Unicode).draw(&page);
            let markdown = surco_markdown::page(&page);
            for line in after {
                assert!(cells.contains(line), "missing {line:?} in:\n{cells}");
                assert!(markdown.contains(line), "missing {line:?} in:\n{markdown}");
            }
        }

        for (view, lines, typed) in [
            (
                &failure,
                failure_lines,
                vec![
                    "1. Retry as it was (retry)",
                    "2. Apply the new runner from here (rebind)",
                    "3. Stop run (stop)",
                ],
            ),
            (
                &cap,
                cap_lines,
                vec![
                    "1. Grant this node 7m 30s more (grant)",
                    "2. Stop run (stop)",
                ],
            ),
        ] {
            let output = plain_terminal(140, GlyphSet::Unicode).draw(&render_decision(view));
            for needle in lines.iter().map(String::as_str).chain(typed) {
                assert!(output.contains(needle), "missing {needle:?} in:\n{output}");
            }
        }
    }

    /// A person reads where a run starts before they start it and after, in the same words.
    #[test]
    fn a_run_and_its_preflight_say_which_run_they_follow_and_where_that_starts_them() {
        use yunta_protocol::methods::Method;

        use crate::method_views::render_method_result;

        let earlier = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        for (includes, told) in [
            (Some(earlier), Some("its change")),
            (
                Some("01ARZ3NDEKTSV4RRFFQ69G7QK2"),
                Some("the change of 9G7QK2"),
            ),
            (None, None),
        ] {
            let follows = serde_json::json!({ "run": earlier, "includes": includes });
            let run = serde_json::json!({
                "id": "01J00000000000000000000009", "revision": 5, "workflow": "ship",
                "status": "running", "base_sha": "abc1234", "head_commit": "abc1234",
                "route": { "nodes": [] }, "tasks": [], "decisions": [], "findings": [],
                "sessions": [], "trees": [], "delivery": [], "follows": follows,
                "usage": yunta_protocol::views::UsageView::default(),
            });
            let report = serde_json::json!({
                "mode": "launch", "ok": true, "workflow": "ship", "base_sha": "abc1234",
                "warnings": [], "issues": [], "project_initialized": true, "follows": follows,
            });
            for (method, answer) in [(Method::RunGet, run), (Method::RunPreflight, report)] {
                let page = render_method_result(method, &answer).unwrap();
                let shown = plain_terminal(140, GlyphSet::Unicode).draw(&page);
                assert!(shown.contains(earlier), "{shown}");
                match told {
                    Some(change) => assert!(shown.contains(change), "{shown}"),
                    None => assert!(!shown.contains("includes"), "{shown}"),
                }
            }
        }
    }

    #[test]
    fn approval_shows_pending_proof_commands_even_without_a_plan_or_files() {
        let mut view = sample_plan_review_decision();
        view.plan = None;
        view.proof_files.clear();
        let criterion = &mut view.base_criteria[0];
        criterion.base_status = "pending".into();
        criterion.criterion_id = "spec:global-flag:t1".into();
        criterion.command = "test -f required".into();
        criterion.proof_files.clear();
        let doc = render_decision(&view);
        let output = plain_terminal(120, GlyphSet::Unicode).draw(&doc);
        assert!(output.contains("test -f required"));
        assert!(output.contains("spec:global-flag:t1"));
    }

    #[test]
    fn a_check_that_has_not_run_on_the_base_is_not_counted_as_passing_there() {
        let page = |view: &DecisionView| {
            plain_terminal(120, GlyphSet::Unicode).draw(&render_decision(view))
        };
        let mut view = sample_plan_review_decision();
        let judged = page(&view);
        assert!(judged.contains("red on base"), "{judged}");
        assert!(!judged.contains("not run on the base"), "{judged}");

        for check in &mut view.base_criteria {
            check.base_status = "pending".into();
        }
        let ahead = page(&view);
        let count = view.base_criteria.len();
        assert!(
            ahead.contains(&format!("{count} not run on the base")),
            "{ahead}"
        );
        assert!(!ahead.contains("0 red on base"), "{ahead}");
    }

    #[test]
    fn decision_page_keeps_identical_line_and_item_numbers_in_cells_and_markdown() {
        let decision = sample_plan_review_decision();
        let doc = render_decision(&decision);

        let cells_out = plain_terminal(120, GlyphSet::Unicode).draw(&doc);
        let md_out = surco_markdown::page(&doc);

        for needle in [
            "25",
            "let step_25 = 25;",
            "[your note] Use a named constant here.",
            "10",
            "assert_eq!(make_fixture(), 3);",
            "[your note] Also assert zero side effects.",
            "1. Remote registry mirrors",
            "2. Signed third-party bundles",
            "1. Stale lockfile entries when switching branches",
            "2. Permission denied on read-only home directory",
        ] {
            assert!(
                cells_out.contains(needle),
                "cells output missing `{needle}`:\n{cells_out}"
            );
            assert!(
                md_out.contains(needle),
                "markdown output missing `{needle}`:\n{md_out}"
            );
        }
    }

    #[test]
    fn proof_file_fold_keeps_original_file_line_numbers_and_opens_on_note() {
        let source = "\
fn helper() -> i32 {
    let x = 1;
    let y = 2;
    x + y
}

#[test]
fn checks_helper() {
    assert_eq!(helper(), 3);
}
";
        let closed_rows = fold_proof_file("tests/proof.rs", source, &BTreeSet::new());
        assert!(
            closed_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { summary } if summary.contains("lines"))),
            "helper function must fold when no note points into it: {closed_rows:?}"
        );
        assert!(
            closed_rows.iter().any(
                |r| matches!(r, CodeRow::Source { number: 9, text, .. } if text.contains("assert_eq!"))
            ),
            "line after folded helper must keep original 1-based line number 9: {closed_rows:?}"
        );

        let mut open = BTreeSet::new();
        open.insert(3);
        let open_rows = fold_proof_file("tests/proof.rs", source, &open);
        assert!(
            !open_rows
                .iter()
                .any(|r| matches!(r, CodeRow::Folded { .. })),
            "helper must unfold when a note points inside its body"
        );
        assert!(open_rows.iter().any(|r| matches!(
            r,
            CodeRow::Source {
                number: 3,
                marked: true,
                ..
            }
        )));
    }

    #[test]
    fn long_change_cut_extends_past_note_line() {
        let mut lines = Vec::new();
        for i in 1..=35 {
            lines.push(format!("line_{i}();"));
        }
        let source = lines.join("\n");
        let part = Part::Change {
            task: TaskId::parse("t1").unwrap(),
            path: "src/lib.rs".into(),
        };
        let target_line = DEFAULT_CHANGE_CUT + 7;
        let line_u32 = u32::try_from(target_line).unwrap();
        let note = NoteView {
            index: 1,
            author: "person".into(),
            mine: true,
            part: part.clone(),
            passage: Some(Passage::new(line_u32, line_u32).unwrap()),
            quoted_lines: vec![(target_line, format!("line_{target_line}();"))],
            text: "Check edge case".into(),
            state: NoteState::Pending,
            answers: Vec::new(),
            passage_status: None,
        };

        let code = build_change_code("src/lib.rs", None, &source, &part, &[note]);
        assert_eq!(code.rows.len(), target_line);
        assert!(code
            .inline_notes
            .iter()
            .any(|n| n.after_line == target_line && n.text == "Check edge case"));
    }
}
