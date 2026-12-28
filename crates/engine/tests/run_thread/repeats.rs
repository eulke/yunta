//! What a person reads of a step the run came back to: one row for what repeated by itself, with
//! what it repeated inside, and a row for each visit once somebody had a part in between.

use serde_json::json;
use yunta_domain::id::RunId;
use yunta_domain::visits::VisitTarget;
use yunta_protocol::thread::{RunThread, VisitLine};

use crate::cast::{says, stays_in, submits, writes, Act, Scene};
use crate::project::{ids, lines, Project};
use crate::stories::small;

const HEADER: &str = "version: 1
defaults: { runner: builder, on_failure: { \"*\": ask } }
nodes:
";

/// For workflows with no agent.
fn project() -> Project {
    Project::with(&[], small)
}

impl Project {
    /// A command that exits 1 the first `times` it runs, whatever visit of whatever step runs it.
    fn fails(&self, name: &str, times: u32) -> String {
        let count = self.root().join(name).display().to_string();
        format!(
            "n=$(cat '{count}' 2>/dev/null || echo 0); echo $((n + 1)) > '{count}'; test $n -ge {times}"
        )
    }

    /// Runs a workflow of these nodes to where it stops by itself.
    async fn runs_nodes(&mut self, nodes: &str) -> RunId {
        self.has_workflow("repeats", &(HEADER.to_owned() + nodes));
        self.runs("repeats", None).await
    }
}

/// The row that starts with `label` and what it holds.
fn row(thread: &RunThread, label: &str) -> Vec<String> {
    let lines = lines(thread);
    let first = lines.iter().position(|line| line.starts_with(label));
    let first = first.unwrap_or_else(|| panic!("no row `{label}`: {lines:#?}"));
    let is_held = |line: &&String| line.starts_with("  ");
    let held = lines[first + 1..].iter().take_while(is_held);
    std::iter::once(&lines[first])
        .chain(held)
        .cloned()
        .collect()
}

/// The visit that failed, what repaired it and nothing twice: a list inside another one would make a
/// person open as many as the run had loops.
///
/// Reached by: `crates/engine/src/thread/repeats.rs`, `crates/domain/src/visits.rs`
#[tokio::test]
async fn a_loop_is_one_row_with_one_list_and_a_line_for_each_visit() {
    let mut at = project();
    let check = at.fails("check", 3);
    let nodes = format!(
        "  write: {{ kind: command, script: \"echo written\" }}
  check: {{ kind: command, after: [write], script: \"{check}\", on_failure: {{ command: {{ to: fix, max: 5 }}, \"*\": ask }} }}
  fix: {{ kind: command, standby: true, script: \"echo fixed\" }}
"
    );
    let run = at.runs_nodes(&nodes).await;
    let thread = at.thread(&run);
    assert_eq!(
        lines(&thread),
        [
            "you asked: Run repeats",
            "write done: exit 0",
            "check [Visited 4 times: failed 3 times, then done] done: exit 0",
            "  check failed: exit 1",
            "  fix done: exit 0",
            "  check failed: exit 1",
            "  fix done: exit 0",
            "  check failed: exit 1",
            "  fix done: exit 0",
            "Finished without changes, 0 answers of the reader",
        ]
    );
    assert_eq!(ids(&thread).len(), 10, "every row has an id of its own");

    let visits = |name: &str| -> Vec<String> {
        let is_it = |target: &VisitTarget| matches!(target, VisitTarget::Step { node } if node.as_str() == name);
        let mut listed = thread.visits.iter();
        let listed = listed.find(|visited| is_it(&visited.target)).unwrap();
        listed.visits.iter().map(VisitLine::line).collect()
    };
    assert_eq!(visits("write"), ["1st · done"]);
    assert_eq!(
        visits("check"),
        [
            "1st · failed · exit 1",
            "2nd · failed · exit 1 · after fix",
            "3rd · failed · exit 1 · after fix",
            "4th · done · after fix",
        ]
    );
    assert_eq!(
        visits("fix"),
        [
            "1st · done · after check failed",
            "2nd · done · after check failed",
            "3rd · done · after check failed",
        ]
    );
}

/// Nobody has to know which step sent the run back to read the thread: each one is at the place
/// where it ended, and only the one that failed says that the run had to come back to it.
#[tokio::test]
async fn a_loop_of_steps_leaves_each_one_in_a_row_with_its_own_visits() {
    let mut at = project();
    let test = at.fails("test", 1);
    let nodes = format!(
        "  build: {{ kind: command, script: \"echo built\" }}
  test: {{ kind: command, after: [build], script: \"{test}\", on_failure: {{ command: {{ to: build, max: 5 }}, \"*\": ask }} }}
"
    );
    let run = at.runs_nodes(&nodes).await;
    assert_eq!(
        lines(&at.thread(&run))[1..3],
        ["build done: exit 0", "  build done: exit 0"]
    );
    assert_eq!(
        lines(&at.thread(&run))[3..5],
        [
            "test [Visited 2 times: failed once, then done] done: exit 0",
            "  test failed: exit 1",
        ]
    );
}

#[tokio::test]
async fn two_loops_at_once_keep_what_each_repeated() {
    let mut at = project();
    let (left, right) = (at.fails("left", 2), at.fails("right", 2));
    let nodes = format!(
        "  left: {{ kind: command, script: \"{left}\", on_failure: {{ command: {{ to: mend-left, max: 5 }}, \"*\": ask }} }}
  right: {{ kind: command, script: \"{right}\", on_failure: {{ command: {{ to: mend-right, max: 5 }}, \"*\": ask }} }}
  mend-left: {{ kind: command, standby: true, script: \"echo mended\" }}
  mend-right: {{ kind: command, standby: true, script: \"echo mended\" }}
"
    );
    let run = at.runs_nodes(&nodes).await;
    let thread = at.thread(&run);
    for side in ["left", "right"] {
        assert_eq!(
            row(&thread, side),
            [
                format!("{side} [Visited 3 times: failed twice, then done] done: exit 0"),
                format!("  {side} failed: exit 1"),
                format!("  mend-{side} done: exit 0"),
                format!("  {side} failed: exit 1"),
                format!("  mend-{side} done: exit 0"),
            ]
        );
    }
    assert_eq!(lines(&thread).len(), 12, "nothing else has a row");
}

#[tokio::test]
async fn each_reviewer_holds_its_own_reviews() {
    let mut at = Project::with(&[], |_| vec![says("I read the guide.")]);
    let nodes = "  review:
    kind: agent
    permissions: read
    runners: [reviewer, reviewer-alt]
    prompt: Review the guide.
    criteria:
      - { cmd: \"test -f fixed.txt\", proves: Somebody fixed it }
      - { expect: 'open(\"major\") == 0', proves: Nothing major is open }
    on_failure: { criteria: { to: fix, max: 5 }, \"*\": ask }
  fix: { kind: command, standby: true, permissions: edit, scope: tree, script: \"echo fixed > fixed.txt\" }
";
    let run = at.runs_nodes(nodes).await;
    let thread = at.thread(&run);
    let sign = "[Visited 2 times: failed once, then done]";
    let why = "1 check failed: Somebody fixed it";
    let reviewer = "review · reviewer (reviewer · Opus 5.6 · High)";
    assert_eq!(
        row(&thread, "review · reviewer ("),
        [
            format!("{reviewer} {sign} done: No findings"),
            format!("  {reviewer} failed: {why}"),
            "  fix done: exit 0".to_owned(),
        ],
        "what they ran because of is in one of them"
    );
    let reviewer = "review · reviewer-alt (reviewer-alt · Sonnet 5.6 · High)";
    assert_eq!(
        row(&thread, "review · reviewer-alt ("),
        [
            format!("{reviewer} {sign} done: No findings"),
            format!("  {reviewer} failed: {why}"),
        ]
    );
}

/// What a person did has its place in the thread, and nothing that they answered or wrote to moves
/// away from it.
#[tokio::test]
async fn a_person_in_between_keeps_every_row_in_its_place() {
    let mut at = Project::with(&[], |_| {
        vec![
            stays_in("write", "cat docs/webhooks.md"),
            submits("summary", json!("It is written.")),
            says("I wrote it."),
        ]
    });
    let test = at.fails("test", 1);
    let nodes = format!(
        "  write: {{ kind: agent, permissions: read, prompt: Write it., outputs: {{ summary: text }} }}
  test: {{ kind: command, after: [write], script: \"{test}\", on_failure: {{ command: {{ to: write, max: 5 }}, \"*\": ask }} }}
"
    );
    at.has_workflow("repeats", &(HEADER.to_owned() + &nodes));
    at.cast.hold("write");
    let run = at.starts("repeats", None).await;
    at.is_there("write").await;
    at.writes(&run, "Keep it short.", false).await;
    at.cast.let_go("write");
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run)),
        [
            "you asked: Run repeats",
            "write (builder · Opus 5.6 · High) (over) done: I wrote it.",
            "you wrote to write · builder: Keep it short.",
            "test [Visited 2 times: failed once, then done] done: exit 0",
            "  test failed: exit 1",
            "  write (builder · Opus 5.6 · High) done: I wrote it.",
            "Finished without changes, 0 answers of the reader",
        ],
        "the way back that nobody was part of is still one row"
    );
}

/// The guide names the limit from the second visit of its step on.
fn names_the_limit_in_the_end(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Plan one task") {
        let plan = json!({
            "summary": "The guide names the limit.", "description": "", "design": "",
            "choices": [], "shapes": [], "risks": [], "out_of_scope": [],
            "tasks": [{
                "id": "guide", "title": "Name the limit", "scope": ["docs/webhooks.md"],
                "criteria": [{ "cmd": "grep -q 30 docs/webhooks.md", "proves": "The guide names it", "proof": [] }],
                "changes": [{ "at": "docs/webhooks.md", "what": "Name the limit" }],
            }],
        });
        return vec![submits("tasks", plan), says("One task.")];
    }
    if scene.is_told("Visit `work` (visit #2)") {
        return vec![
            writes("docs/webhooks.md", "Up to 30 seconds.\n"),
            says("It names it."),
        ];
    }
    vec![says("I read the guide.")]
}

#[tokio::test]
async fn a_task_that_passes_later_leaves_the_row_of_its_failure_over() {
    let mut at = Project::with(&[], names_the_limit_in_the_end);
    let nodes = "  plan: { kind: agent, permissions: read, prompt: Plan one task., outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Build it., on_failure: { criteria: { retry: 2 }, \"*\": ask } }
";
    let run = at.runs_nodes(nodes).await;
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            "plan (builder · Opus 5.6 · High) done: 1 task, with a proof",
            "guide (builder · Opus 5.6 · High) (over) failed: 1 check failed: The guide names it",
            "plan 1 built: 1 of 1 task done; guide (builder · Opus 5.6 · High) done, proof passes",
            "Checks done: 1 passed, 0 failed",
            "changed docs/webhooks.md",
            "Delivered, 0 answers of the reader",
        ]
    );
}

/// A run that goes on after a restart starts its step again, which is no failure and no return: the
/// row says nothing of it, and what was cut is inside.
#[tokio::test]
async fn a_step_that_a_restart_cut_is_inside_the_one_that_went_on() {
    let mut at = Project::with(&[], |_| {
        let reads = stays_in("read", "cat docs/webhooks.md");
        vec![reads, says("I read it.")]
    });
    let read = "  read:
    kind: agent
    permissions: read
    prompt: Read it.
    criteria: [{ expect: 'open(\"major\") == 0', proves: Nothing major is open }]
";
    at.has_workflow("repeats", &(HEADER.to_owned() + read));
    at.cast.hold("read");
    let run = at.starts("repeats", None).await;
    at.is_there("read").await;
    at.restarts();
    at.cast.let_go("read");
    let daemon = yunta_domain::event::Actor::engine();
    let goes_on = at.engine.resume_interrupted_run(&run, daemon);
    goes_on.await.unwrap();
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            "read (builder · Opus 5.6 · High) done: I read it.",
            "  read (builder · Opus 5.6 · High) stopped: ",
            "  done: The run went on",
            "Finished without changes, 0 answers of the reader",
        ]
    );
}
