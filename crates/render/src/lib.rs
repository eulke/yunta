//! Presentation layer for Yunta: single prose glossary, canonical workflow
//! graph topology conversion, and pure
//! [`surco_core::Document`] builders shared by CLI, MCP, receipts, and bridges.
//!
//! `yunta-render` never touches I/O, never knows which medium draws it, and
//! compiles cleanly for `wasm32-unknown-unknown`.
//!
//! Its map:
//! - `blocks`: Ergonomic `surco-core` [`surco_core::Document`] and [`surco_core::Block`] helper builders.
//! - `columns`: Styled text set in a number of columns, and a document that a terminal prints whole.
//! - `delivery_settings`: Review a provider or one repository account before changing it.
//! - `mark`: The tone of each state, for the screens that take their words from here.
//! - `model_picker`: What every model picker shows and does: lists by provider, effort, search, and when the lists are asked for.
//! - `new_run`: State machine of the New run screen: what it holds, sends and says, for the terminal and the desktop to paint.
//! - `next_model`: The model a stopped run goes on with: what it starts on, and the pick a resume or a retry sends.
//! - `plan`: A decision and a plan as a page, the card of a plan as text with its drawings in characters, the line of each option, and what an answer brings before a person gives it.
//! - `project_agent_profiles`: The agent profiles a project has, for who writes a workflow: the rule of each and what it runs here.
//! - `provider_probe`: Where the probe of one provider stands, for the screens that ask for one and wait.
//! - `relay`: What a screen draws of a run where its model changes: who wrote each answer of a conversation, the relay before it, and who runs each step.
//! - `role_assignments`: Workflow roles and profile choices in native Settings.
//! - `run_window`: State machine of a run's window: its box, decisions, confirmations, live words and side chat, for every screen to paint.
//! - `settings_calls`: Identity, revision and reply checks for owner and project settings.
//! - `settings_navigation`: Section names and their order in the native Settings pickers.
//! - `settings_switch`: The effective value and available actions of a boolean setting.
//! - `agent_profile_settings`: The agent profiles in Settings: the rule and the fallbacks of each, and the edits a person's changes make.
//! - `usage`: What every screen says of what was used: the meter and its parts, who pays, each model, each step, and the plans behind them.
//! - `voice`: Shared live activity labels, grouped outcomes and tool disclosures for native clients.
//! - `views`: Human prose glossary, canonical `WorkflowGraphView` to `GraphSpec` topology converter, and `Document` builders for core protocol views and errors.
//! - `method_views`: Protocol-wide `Document` dispatch covering every non-internal RPC method.
//! - `words`: Lists, sentences and how long ago something was, written one way.
//! - `stories`: Named `Stories` catalog exercising rendered pages in terminal cells and Markdown.

pub mod agent_profile_settings;
pub(crate) mod blocks;
pub mod columns;
pub mod delivery_settings;
pub mod mark;
pub mod method_views;
pub mod model_picker;
pub mod new_run;
pub mod next_model;
pub mod plan;
pub mod project_agent_profiles;
pub mod provider_probe;
pub mod relay;
pub mod role_assignments;
pub mod run_window;
pub mod settings_calls;
pub mod settings_navigation;
pub mod settings_switch;
pub mod stories;
pub mod usage;
pub mod views;
pub mod voice;
pub mod words;

#[cfg(test)]
mod tests {
    use surco_cli::{ColorDepth, GlyphSet, Terminal};
    use surco_tokens::Theme;
    use yunta_domain::document::{Passage, TaskCriterion};
    use yunta_domain::id::Timestamp;
    use yunta_domain::outline::BaseStatus;
    use yunta_protocol::views::{BaseCriterionView, DecisionView};

    use crate::plan::card::Reading;
    use crate::plan::render_decision;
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
        use yunta_domain::event::{CapKind, LimitStop};
        use yunta_domain::grant::{cap_stop, granted, GrantProposal};
        use yunta_domain::id::NodePath;
        use yunta_domain::spend::Prices;
        use yunta_protocol::methods::Method;
        use yunta_protocol::views::GrantProposalView;

        use crate::method_views::render_method_result;
        use crate::plan::{agent_profile_change_line, applied_lines};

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
        let labels: Vec<&str> = failure.menu.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                yunta_domain::drift::RETRY_AS_IT_WAS_LABEL,
                yunta_domain::drift::REBIND_LABEL,
                "Stop run"
            ]
        );
        let row = agent_profile_change_line(&drift.agent_profiles[0]);
        assert!(failure_lines.contains(&row));
        let after: Vec<String> =
            serde_json::from_value(fixture["failure"]["after_rebind"].clone()).unwrap();

        let (cap, cap_lines) = case("cap");
        let sort = NodePath::parse("sort").unwrap();
        let stop = LimitStop::at(CapKind::WallTime, 1_800_400, 1_800_000);
        assert_eq!(cap.question, cap_stop(&sort, &stop, Prices::Shown, None));
        let proposal = GrantProposal::for_cap(&stop, &sort);
        assert_eq!(cap.menu[0].label, proposal.label(Prices::Shown));
        assert_eq!(
            cap.menu[0].grant,
            Some(GrantProposalView::of(&proposal, None, None))
        );
        let after_grant: Vec<String> =
            serde_json::from_value(fixture["cap"]["after_grant"].clone()).unwrap();
        assert_eq!(
            after_grant,
            [granted(
                proposal.cap,
                proposal.amount,
                proposal.node.as_ref(),
                Prices::Shown
            )]
        );

        let run = serde_json::json!({
            "id": failure.run, "revision": 5, "workflow": "build", "status": "running",
            "base_sha": "abc1234", "head_commit": "abc1234", "route": { "nodes": [] },
            "tasks": [], "decisions": [], "findings": [], "sessions": [], "trees": [],
            "delivery": [], "usage": yunta_protocol::usage::UsageView::default(),
            "repeat_visits": yunta_protocol::views::RepeatVisits::default(),
        });
        for (result, after) in [
            (
                serde_json::json!({ "run": run, "rebound": drift.agent_profiles }),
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
                &vec!["Goes on with GPT 6.3 Astra · Low".to_owned()],
            ),
        ] {
            let resolved = serde_json::from_value(result.clone()).unwrap();
            assert_eq!(&applied_lines(&resolved), after);
            let page = render_method_result(
                Method::DecisionResolve,
                &result,
                Reading::at(Timestamp::example()),
            )
            .unwrap();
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
                    "2. Apply the new agent profile from here (rebind)",
                    "3. Stop run (stop)",
                ],
            ),
            (
                &cap,
                cap_lines,
                vec!["1. Grant 7m 30s more (grant)", "2. Stop run (stop)"],
            ),
        ] {
            let output = plain_terminal(140, GlyphSet::Unicode)
                .draw(&render_decision(view, Reading::at(Timestamp::example())));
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
                "usage": yunta_protocol::usage::UsageView::default(),
                "repeat_visits": yunta_protocol::views::RepeatVisits::default(),
            });
            let report = serde_json::json!({
                "mode": "launch", "ok": true, "workflow": "ship", "base_sha": "abc1234",
                "warnings": [], "issues": [], "project_initialized": true, "follows": follows,
            });
            for (method, answer) in [(Method::RunGet, run), (Method::RunPreflight, report)] {
                let page = render_method_result(method, &answer, Reading::at(Timestamp::example()))
                    .unwrap();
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
        criterion.base_status = BaseStatus::Pending;
        criterion.criterion_id = "spec:global-flag:t1".into();
        criterion.command = "test -f required".into();
        criterion.proof_files.clear();
        let doc = render_decision(&view, Reading::at(Timestamp::example()));
        let output = plain_terminal(120, GlyphSet::Unicode).draw(&doc);
        assert!(output.contains("test -f required"));
        assert!(output.contains("spec:global-flag:t1"));
    }

    /// Whoever approves reads what the plan is before the commands that prove it, and each of these
    /// once: the plan says its own under the step it is about.
    #[test]
    fn a_decision_shows_its_plan_before_the_checks_the_plan_does_not_say() {
        let mut view = sample_plan_review_decision();
        let step = &mut view.plan.as_mut().unwrap().steps[0];
        step.criteria = vec![TaskCriterion::Cmd {
            cmd: "sh tests/flag.sh".into(),
            proves: "The flag is read".into(),
            proof: Vec::new(),
            guard: false,
            environment: None,
        }];
        let ahead = |command: &str| BaseCriterionView {
            criterion_id: format!("spec:{command}"),
            command: command.into(),
            base_status: BaseStatus::Pending,
            ..view.base_criteria[0].clone()
        };
        view.base_criteria = vec![ahead("sh tests/flag.sh"), ahead("sh tests/two_homes.sh")];
        let doc = render_decision(&view, Reading::at(Timestamp::example()));
        let page = plain_terminal(120, GlyphSet::Unicode).draw(&doc);
        assert_eq!(page.matches("sh tests/flag.sh").count(), 1, "{page}");
        let plan = page.find("Support global pack flag").unwrap();
        let loose = page.find("Proposed check spec:sh tests/two_homes.sh");
        assert!(plan < loose.unwrap(), "{page}");
    }

    #[test]
    fn a_check_that_has_not_run_on_the_base_is_not_counted_as_passing_there() {
        let page = |view: &DecisionView| {
            plain_terminal(120, GlyphSet::Unicode)
                .draw(&render_decision(view, Reading::at(Timestamp::example())))
        };
        let mut view = sample_plan_review_decision();
        let judged = page(&view);
        assert!(judged.contains("red on base"), "{judged}");
        assert!(!judged.contains("not run on the base"), "{judged}");

        for (nth, check) in view.base_criteria.iter_mut().enumerate() {
            check.base_status = match nth {
                0 => BaseStatus::Skipped,
                _ => BaseStatus::Pending,
            };
        }
        let ahead = page(&view);
        let count = view.base_criteria.len();
        assert!(
            ahead.contains(&format!("{count} not run on the base")),
            "{ahead}"
        );
        assert!(!ahead.contains("0 red on base"), "{ahead}");

        // A test written for a step repeats a command of its plan.
        let checks = view.base_criteria.clone().into_iter();
        view.base_criteria.extend(checks.map(|mut check| {
            check.criterion_id = format!("spec:{}", check.criterion_id);
            check
        }));
        let repeated = page(&view);
        assert!(
            repeated.contains(&format!("{count} not run on the base")),
            "{repeated}"
        );
    }

    #[test]
    fn decision_page_keeps_identical_line_and_item_numbers_in_cells_and_markdown() {
        let decision = sample_plan_review_decision();
        let doc = render_decision(&decision, Reading::at(Timestamp::example()));

        // Wide enough for each sentence in one line.
        let columns = 200;
        let fitted = crate::columns::fitted(&doc, usize::from(columns));
        let cells_out = plain_terminal(columns, GlyphSet::Unicode).draw(&fitted);
        let md_out = surco_markdown::page(&doc);

        for needle in [
            "25",
            "let step_25 = 25;",
            "[your note] Use a named constant here.",
            "10",
            "assert_eq!(make_fixture(), 3);",
            "[your note] Also assert zero side effects.",
            "Remote registry mirrors",
            "1@left_out",
            "Signed third-party bundles",
            "2@left_out",
            "Stale lockfile entries when switching branches",
            "1@risks",
            "Permission denied on read-only home directory",
            "2@risks",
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

    /// The page of the sample plan with `source` as the proof of its task and `code` as its
    /// change, and one note on `line` of each.
    fn page_with(source: &str, code: &str, line: u32) -> String {
        let mut view = sample_plan_review_decision();
        for proof in view.proof_files.values_mut() {
            *proof = source.to_string();
        }
        let tasks = view.plan.as_mut().map(|plan| &mut plan.steps);
        for change in tasks
            .into_iter()
            .flatten()
            .flat_map(|task| &mut task.changes)
        {
            change.code = Some(code.to_string());
        }
        for note in &mut view.notes {
            note.passage = Passage::new(line, line).ok();
        }
        plain_terminal(120, GlyphSet::Unicode)
            .draw(&render_decision(&view, Reading::at(Timestamp::example())))
    }

    #[test]
    fn a_proof_rests_its_helpers_folded_and_a_note_opens_the_one_it_is_on() {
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
        let on_the_test = page_with(source, "", 9);
        assert!(
            on_the_test.contains("fn helper() -> i32 · 5 lines"),
            "{on_the_test}"
        );
        assert!(!on_the_test.contains("let x = 1;"), "{on_the_test}");
        let asserts = on_the_test
            .lines()
            .find(|line| line.contains("assert_eq!(helper(), 3);"));
        assert!(
            asserts.is_some_and(|line| line.contains(" 9 ")),
            "the line under a fold keeps its number: {on_the_test}"
        );

        let on_the_helper = page_with(source, "", 3);
        assert!(!on_the_helper.contains("· 5 lines"), "{on_the_helper}");
        assert!(on_the_helper.contains("let y = 2;"), "{on_the_helper}");
    }

    #[test]
    fn a_long_change_is_cut_after_the_last_line_with_a_note() {
        let code: Vec<String> = (1..=35).map(|line| format!("line_{line}();")).collect();
        let code = code.join("\n");
        let near = page_with("", &code, 3);
        assert!(
            near.contains("showing lines 1..20 of 35 (15 more lines)"),
            "{near}"
        );
        assert!(!near.contains("line_21();"), "{near}");
        let far = page_with("", &code, 27);
        assert!(
            far.contains("showing lines 1..27 of 35 (8 more lines)"),
            "{far}"
        );
        assert!(far.contains("line_27();"), "{far}");
        assert!(
            far.contains("[your note] Use a named constant here."),
            "{far}"
        );
    }
}
