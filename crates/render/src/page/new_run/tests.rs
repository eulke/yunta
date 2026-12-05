//! A new run's words: the hint under its request, which says how the workflow asks as the
//! chosen mode has its nodes ask, and nothing of it where none asks; where the chosen mode
//! stops for a person; an input's label over its box; and the legend by the row in focus. The
//! panel beside them is `takes`'.

use std::path::Path;

use surco::glyphs::Glyphs;
use surco::line::{Line, Tone};
use surco::words::Standing;
use yunta_core::{InputName, ModeName, Workflow};

use super::NewRun;
use crate::screen::{new_run_legend, NewRunRow};

/// A workflow with a request, a node that asks, two gates and a second input, and four
/// modes: one whose rounds stop only on a required question, one that runs everything, one
/// that leaves the node that asks out, and one with no gate.
const DECLARED: &str = r#"
name: fragua
description: the full cycle
inputs:
  idea:
    type: string
    request: true
    required: true
    description: "this becomes the brief"
  tasks:
    type: document
    kind: tasks
    required: true
    description: "Tasks document YAML, relative to the repository root."
modes:
  quick: { include: [grill, build, ship], ask: required }
  standard: { include: [grill, approve-plan, build, ship] }
  quiet: { include: [approve-plan, build, ship] }
  gateless: { include: [grill, build] }
nodes:
  - id: grill
    kind: prompt
    runner: planner
    prompt: "Ask what only a person can decide."
    artifacts:
      produces: [questions]
  - { id: approve-plan, kind: gate, assignee: lead, depends_on: [grill] }
  - { id: build, kind: bash, run: "true", depends_on: [approve-plan] }
  - { id: ship, kind: gate, assignee: lead, depends_on: [build] }
"#;

fn workflow() -> Workflow {
    yunta_core::workflow::read::read(DECLARED, Path::new("fragua.yaml")).expect("a workflow")
}

fn mode(name: &str) -> ModeName {
    name.parse().expect("a mode's name")
}

#[test]
fn it_names_each_gate_the_chosen_mode_stops_at() {
    let workflow = workflow();
    let standard = mode("standard");
    let new_run = NewRun {
        workflow: &workflow,
        mode: &standard,
    };
    let stops = new_run.stops(Glyphs::Unicode).map(|line| line.text());
    assert_eq!(
        stops.as_deref(),
        Some("◆ it stops for you at approve-plan and ship")
    );
    let ascii = new_run.stops(Glyphs::Ascii).map(|line| line.text());
    assert_eq!(
        ascii.as_deref(),
        Some("? it stops for you at approve-plan and ship")
    );
    let gateless = mode("gateless");
    let never = NewRun {
        workflow: &workflow,
        mode: &gateless,
    };
    assert_eq!(never.stops(Glyphs::Unicode).map(|line| line.text()), None);
    assert_eq!(
        drawn(&new_run),
        [
            "what runs",
            "grill approve build ship",
            "? it stops for you at approve-plan and ship"
        ]
    );
    assert_eq!(drawn(&never), ["what runs", "grill build"]);
}

/// What runs under `new_run`'s rows, in ASCII, as plain text: its heading, then what it says
/// under its strokes.
fn drawn(new_run: &NewRun) -> Vec<String> {
    let foot = new_run.what_runs(Glyphs::Ascii);
    std::iter::once(&foot.heading)
        .chain(&foot.said)
        .map(Line::text)
        .collect()
}

/// Fragua as its pack declares it.
fn fragua() -> Workflow {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packs/fragua/.yunta/workflows/fragua.yaml");
    let declared = std::fs::read_to_string(&path).expect("fragua's workflow");
    yunta_core::workflow::read::read(&declared, &path).expect("fragua reads")
}

/// For each of fragua's modes, what runs strikes a stroke for each of its fifteen nodes, left
/// out where the mode's `include` leaves the node out, and names the nodes it runs and only
/// those, as the ribbon over a run of fragua names them, then where it stops: `quick` leaves
/// out the spec, the plan's approval, both reviews and the findings' fixes and stops at `ship`;
/// `standard` and `full` run every node and stop at the plan's approval and at `ship`.
#[test]
fn fraguas_modes_each_run_the_nodes_their_include_lists_and_say_where_they_stop() {
    let workflow = fragua();
    let every = "grill brief plan spec approve implement review alt conform fix lint fix-lint \
                 tests ship pr";
    let stops_twice = "? it stops for you at approve-plan and ship";
    let cases = [
        (
            "quick",
            "...oo.oo.o.....",
            "grill brief plan implement conform lint fix-lint tests ship pr",
            "? it stops for you at ship",
        ),
        ("standard", "...............", every, stops_twice),
        ("full", "...............", every, stops_twice),
    ];
    for (name, strokes, named, stops) in cases {
        let chosen = mode(name);
        let new_run = NewRun {
            workflow: &workflow,
            mode: &chosen,
        };
        let foot = new_run.what_runs(Glyphs::Ascii);
        let drawn: String = foot
            .strokes
            .iter()
            .map(|step| match step.standing {
                Standing::Skipped => 'o',
                _ => '.',
            })
            .collect();
        assert_eq!(drawn, strokes, "{name}'s strokes");
        assert_eq!(drawn_said(&foot.said), [named, stops], "{name}");
    }
}

/// `said` as plain text, a line each.
fn drawn_said(said: &[Line]) -> Vec<String> {
    said.iter().map(Line::text).collect()
}

#[test]
fn the_hint_says_what_the_workflow_asks_as_the_chosen_mode_asks_it() {
    let workflow = workflow();
    let standard = mode("standard");
    let asking = NewRun {
        workflow: &workflow,
        mode: &standard,
    };
    assert_eq!(
        asking.hint().as_deref(),
        Some("this becomes the brief; fragua asks before it decides for you")
    );
    let quiet = mode("quiet");
    let never_asks = NewRun {
        workflow: &workflow,
        mode: &quiet,
    };
    assert_eq!(never_asks.hint().as_deref(), Some("this becomes the brief"));
    let quick = mode("quick");
    let asks_what_it_must = NewRun {
        workflow: &workflow,
        mode: &quick,
    };
    assert_eq!(
        asks_what_it_must.hint().as_deref(),
        Some("this becomes the brief; fragua asks only what it cannot decide for you")
    );
    let request = asking.request("add support", "");
    assert_eq!(request.asked.text(), "What do you want to build?");
    assert_eq!(
        request.placeholder.as_deref(),
        Some("add support for installing a pack globally")
    );
    assert_eq!(request.hint, asking.hint());
}

#[test]
fn an_input_is_labelled_by_its_name_and_kind_and_hinted_by_its_description() {
    let workflow = workflow();
    let tasks: InputName = "tasks".parse().expect("an input's name");
    let spec = workflow.inputs.get(&tasks).expect("the tasks input");
    assert_eq!(
        NewRun::input_label(&tasks, spec, true).text(),
        "tasks (document, required)"
    );
    let asked = NewRun::input(&tasks, spec, ("", ""), false);
    assert_eq!(asked.asked.text(), "tasks (document, required)");
    assert_eq!(
        asked.hint.as_deref(),
        Some("Tasks document YAML, relative to the repository root.")
    );
}

/// A workflow whose one required string input does not say whether it is the request reads
/// that input as its request: the hint under the request says what the workflow declares of
/// it, never that the workflow takes no request.
#[test]
fn a_workflows_one_required_string_is_hinted_under_the_request() {
    let declared = "name: shape\ninputs:\n  idea: { type: string, description: \"it becomes the \
                    brief\" }\nnodes:\n  - { id: only, kind: bash, run: \"true\" }\n";
    let workflow =
        yunta_core::workflow::read::read(declared, Path::new("shape.yaml")).expect("a workflow");
    let mode = workflow.first_mode();
    let new_run = NewRun {
        workflow: &workflow,
        mode: &mode,
    };
    assert_eq!(new_run.hint().as_deref(), Some("it becomes the brief"));
}

/// A workflow that reads no request says so under the request, so words typed there are never
/// taken for one; a row's heading is strong where the keys act on it and muted elsewhere.
#[test]
fn a_workflow_that_reads_no_request_says_so_under_it() {
    let declared = "name: lint-fix\nnodes:\n  - { id: lint, kind: bash, run: \"true\" }\n";
    let workflow =
        yunta_core::workflow::read::read(declared, Path::new("lint-fix.yaml")).expect("a workflow");
    let mode = workflow.first_mode();
    let new_run = NewRun {
        workflow: &workflow,
        mode: &mode,
    };
    assert_eq!(new_run.hint().as_deref(), Some("lint-fix takes no request"));
    let tone = |line: Line| line.spans().first().map(|span| span.tone);
    assert_eq!(
        tone(NewRun::heading(NewRun::MODE, true)),
        Some(Tone::Strong)
    );
    assert_eq!(
        tone(NewRun::heading(NewRun::MODE, false)),
        Some(Tone::Muted)
    );
}

#[test]
fn the_legend_says_what_the_keys_do_on_the_row_in_focus() {
    let workflow = workflow();
    let tasks: InputName = "tasks".parse().expect("an input's name");
    let spec = workflow.inputs.get(&tasks).expect("the tasks input");
    let spelled = |row: NewRunRow, glyphs: Glyphs| {
        crate::tests::screen::spelled_in(&new_run_legend(row), glyphs)
    };
    assert_eq!(
        spelled(NewRunRow::Request, Glyphs::Unicode),
        "type the request · tab next row · enter start · esc back"
    );
    assert_eq!(
        spelled(NewRunRow::Workflow, Glyphs::Unicode),
        "↑↓ workflow · tab next row · enter start · esc back"
    );
    assert_eq!(
        spelled(NewRunRow::Mode, Glyphs::Unicode),
        "←→ mode · tab next row · enter start · esc back"
    );
    assert_eq!(
        spelled(NewRunRow::Mode, Glyphs::Ascii),
        "left/right mode ; tab next row ; enter start ; esc back"
    );
    assert_eq!(
        spelled(NewRunRow::Input { name: &tasks, spec }, Glyphs::Unicode),
        "type the tasks document · tab next row · enter start · esc back"
    );
}

/// A workflow whose mode asks only what it cannot decide, with a node that always asks before
/// it decides: the hint names where it always asks, and says it asks only what it cannot decide
/// everywhere else.
#[test]
fn a_mixed_hint_names_where_the_workflow_always_asks() {
    let declared = r#"
name: mixed
modes:
  quick: { include: [grill, review], ask: required }
nodes:
  - id: grill
    kind: prompt
    runner: planner
    prompt: "Ask what only a person can decide."
    artifacts:
      produces: [questions]
  - id: review
    kind: prompt
    runner: planner
    prompt: "Ask what the work leaves open."
    ask: always
    depends_on: [grill]
    artifacts:
      produces: [questions]
"#;
    let workflow =
        yunta_core::workflow::read::read(declared, Path::new("mixed.yaml")).expect("a workflow");
    let quick = mode("quick");
    let new_run = NewRun {
        workflow: &workflow,
        mode: &quick,
    };
    assert_eq!(
        new_run.hint().as_deref(),
        Some(
            "mixed takes no request; mixed asks before it decides for you at review, and \
             elsewhere only what it cannot decide"
        )
    );
}
