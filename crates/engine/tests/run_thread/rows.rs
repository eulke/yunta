//! What a person reads in each kind of row, over runs that got there by themselves. A test
//! compares the whole thread, so a row that says too much fails it as one that says too little.

use std::io::Read as _;
use std::path::PathBuf;

use serde_json::{json, Value};
use yunta_domain::event::{Actor, DecisionKind, RunStatus, Surface};
use yunta_domain::id::{GateId, OptionId, RunId};
use yunta_domain::outline::StepStanding;
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::visits::{VisitTarget, VisitsSign};
use yunta_engine::engine::AskedBy;
use yunta_forge::port::PullRequestState;
use yunta_protocol::methods::{
    RunResumeParams, RunStartParams, SessionMessageParams, WorkerClaimParams,
};
use yunta_protocol::thread::{AddresseeKind, RunThread, ThreadEntryBody, VisitLine};
use yunta_providers::port::SessionFailureCause;
use yunta_testkit::plans;

use crate::cast::{answers_notes, says, stays_in, submits, writes, Act, Scene, Script};
use crate::project::{ana, asks, ids, lines, takes, within, Project};
use crate::stories::{small, webhooks, ASKED_BEFORE, REQUEST, SMALL, SMALL_REQUEST, WEBHOOKS};

const HEADER: &str = "version: 1
defaults: { role: builder, on_failure: { \"*\": ask } }
inputs: { request: { type: text } }
nodes:
";

/// A command that a test holds at work once, to read the run meanwhile.
///
/// Whoever reads a pipe here opens it to write too. On macOS one that opens it only to read can
/// miss a writer that comes and goes meanwhile, and then waits for ever.
struct HeldCommand {
    runs: PathBuf,
    ends: PathBuf,
    was_held: PathBuf,
}

impl HeldCommand {
    fn of(at: &Project) -> Self {
        let pipe = |name: &str| {
            let pipe = at.root().join(name);
            nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
            pipe
        };
        Self {
            runs: pipe("runs"),
            ends: pipe("ends"),
            was_held: at.root().join("was-held"),
        }
    }

    fn script(&self) -> String {
        let (runs, ends) = (self.runs.display(), self.ends.display());
        let was_held = self.was_held.display();
        format!("test -e '{was_held}' || {{ echo > '{runs}'; read -r _ <> '{ends}'; }}")
    }

    async fn is_at_work(&self) {
        let mut runs = std::fs::File::options();
        let runs = runs.read(true).write(true).open(&self.runs).unwrap();
        let says = tokio::task::spawn_blocking(move || (&runs).read_exact(&mut [0]));
        within(says).await.unwrap().unwrap();
    }

    async fn goes_on(&self) {
        std::fs::write(&self.was_held, "").unwrap();
        let ends = self.ends.clone();
        let is_told = tokio::task::spawn_blocking(move || std::fs::write(ends, "\n"));
        within(is_told).await.unwrap().unwrap();
    }
}

/// Each workflow here is `HEADER` and these nodes.
const NODES: &[(&str, &str)] = &[
    (
        "say",
        "  answer: { kind: agent, permissions: read, prompt: Say when the wait stops growing., outputs: { summary: text } }
",
    ),
    (
        "build",
        "  plan: { kind: agent, permissions: read, prompt: Plan two tasks., outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, concurrency: 2, prompt: Build one of two tasks. }
",
    ),
    (
        "collide",
        "  plan: { kind: agent, permissions: read, prompt: Plan two tasks of one file., outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, concurrency: 2, prompt: Build one of two tasks of one file. }
",
    ),
    (
        "advised",
        "  sort: { kind: agent, permissions: read, prompt: Recommend how deep to go., outputs: { recommendation: recommendation } }
  depth:
    kind: gate
    recommended_by: sort
    message: How deep does it go?
    options:
      - { id: quick, label: Quick, fits: \"!present(nodes.plan.tasks?) || count(nodes.plan.tasks) <= 1\" }
      - { id: thorough, label: Thorough }
  plan: { kind: agent, permissions: read, after: [depth], prompt: Plan two tasks., outputs: { tasks: tasks } }
  look: { kind: command, after: [plan], script: \"echo looked\" }
",
    ),
    (
        "asked-anyway",
        "  sort: { kind: agent, permissions: read, prompt: Recommend how deep to go., outputs: { recommendation: recommendation } }
  depth:
    kind: gate
    recommended_by: sort
    ask: always
    message: How deep does it go?
    options: [{ id: quick, label: Quick }, { id: thorough, label: Thorough }]
",
    ),
    (
        "weigh",
        "  plan: { kind: agent, permissions: read, prompt: Plan what nothing proves., outputs: { tasks: tasks } }
  look: { kind: agent, permissions: read, after: [plan], prompt: Look for what could go wrong. }
  go:
    kind: gate
    after: [look]
    ask: always
    message: Build it like this?
    shows: [nodes.plan.tasks, findings]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan, max: 1 }]
",
    ),
    (
        "expires",
        "  copy:
    kind: gate
    ask: always
    message: Which text goes in the guide?
    expires: 1h
    on_expiry: short
    options: [{ id: short, label: use the short text }, { id: full, label: Full }]
",
    ),
    (
        "ship",
        "  change: { kind: command, permissions: edit, scope: tree, script: \"echo 'Up to 30 seconds.' >> docs/webhooks.md\" }
  pr: { kind: pull_request, after: [change], title: Name the longest wait }
  merged:
    kind: gate
    after: [pr]
    external: pull_request
    message: Did it merge?
    options: [{ id: merged, label: Merged }, { id: closed, label: Closed }]
",
    ),
    (
        "send",
        "  change: { kind: command, permissions: edit, scope: tree, script: \"echo 'Up to 30 seconds.' >> docs/webhooks.md\" }
  pr: { kind: pull_request, after: [change], title: Name the longest wait }
",
    ),
    (
        "send-and-tell",
        "  change: { kind: command, permissions: edit, scope: tree, script: \"echo 'Up to 30 seconds.' >> docs/webhooks.md\" }
  pr: { kind: pull_request, after: [change], title: Name the longest wait }
  tell:
    kind: gate
    after: [pr]
    message: Tell the customers?
    options: [{ id: tell, label: Tell them }, { id: keep, label: Keep it quiet }]
",
    ),
    (
        "mend",
        "  change: { kind: agent, permissions: edit, scope: [\"src/**\"], prompt: Change every place that names a wait. }
  pr: { kind: pull_request, after: [change], title: Name the longest wait }
",
    ),
    (
        "edit",
        "  change: { kind: command, permissions: edit, scope: tree, script: \"echo 'Up to 30 seconds.' >> docs/webhooks.md\" }
",
    ),
    (
        "outer",
        "  build: { kind: call, workflow: inner }
  again:
    kind: gate
    after: [build]
    ask: always
    message: Is it right?
    options: [{ id: right, label: It is }, { id: again, label: Do it again, to: build }]
",
    ),
    (
        "plans-apart",
        "  plan: { kind: call, workflow: a-plan }
  go:
    kind: gate
    after: [plan]
    ask: always
    message: Build it like this?
    shows: [nodes.plan.tasks]
    options: [{ id: go, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
",
    ),
    (
        "a-plan",
        "  write: { kind: agent, permissions: read, prompt: Plan two tasks., outputs: { tasks: tasks } }
  read: { kind: agent, permissions: read, after: [write], prompt: Say when the wait stops growing., outputs: { summary: text } }
",
    ),
    (
        "hands-over",
        "  plan: { kind: agent, permissions: read, prompt: Plan two tasks., outputs: { tasks: tasks } }
  build: { kind: call, after: [plan], workflow: takes-over, inputs: { plan: \"${nodes.plan.tasks}\" } }
",
    ),
    (
        "takes-over",
        "  work: { kind: tasks, plan: inputs.plan, prompt: Build one of two tasks. }
",
    ),
    (
        "inner",
        "  plan: { kind: agent, permissions: read, prompt: Plan two tasks., outputs: { tasks: tasks } }
  read: { kind: command, after: [plan], script: \"echo read\" }
",
    ),
];

fn project() -> Project {
    project_where(plays)
}

fn project_where(agents: Script) -> Project {
    let nodes = NODES.iter().map(|(name, nodes)| {
        let takes = |inputs: &str| HEADER.replace("inputs: { request: { type: text } }\n", inputs);
        let header = match *name {
            "inner" => takes(""),
            "a-plan" => takes("outputs: { tasks: nodes.write.tasks }\n"),
            "takes-over" => takes("inputs: { plan: { type: tasks } }\n"),
            _ => HEADER.to_owned(),
        };
        (*name, header + nodes)
    });
    let nodes: Vec<(&str, String)> = nodes.collect();
    let mut workflows: Vec<(&str, &str)> = nodes
        .iter()
        .map(|(name, text)| (*name, text.as_str()))
        .collect();
    workflows.extend(SMALL);
    Project::with(&workflows, agents)
}

fn two_tasks(files: [&str; 2]) -> Value {
    let task = |id: &str, title: &str, file: &str, word: &str| {
        json!({
            "id": id, "title": title, "scope": [file],
            "criteria": [{ "cmd": format!("grep -q '{word}' {file}"), "proves": format!("{file} says {word}"), "proof": [] }],
            "changes": [{ "at": file, "what": format!("Say {word}") }],
        })
    };
    plans::filled(json!({
        "claim": "The limit is in the code and in the guide.",
        "outcomes": [
            { "what": "The code", "after": "says thirty", "checked": { "step": "code" } },
            { "what": "The guide", "after": "says seconds", "checked": { "step": "text" } },
        ],
        "steps": [
            task("code", "Say it in the code", files[0], "thirty"),
            task("text", "Say it in the text", files[1], "seconds"),
        ],
    }))
}

fn plays(scene: &Scene<'_>) -> Vec<Act> {
    let task = |id: &str| scene.is_told(&format!("### Current Task (`{id}`)"));
    if scene.is_told("Say when the wait stops growing") {
        return vec![
            says("I am reading the code."),
            stays_in("answer", "cat src/retry.rs"),
            submits("summary", json!("At attempt 5.")),
            says("It stops growing at attempt 5. Every wait after that is 30 seconds."),
        ];
    }
    if scene.is_told("Recommend how deep to go") {
        let why = "one file changes, and a test covers it";
        let quick =
            json!({ "gates": { "depth": { "option": "quick", "why": why, "evidence": [] } } });
        return vec![submits("recommendation", quick), says("One file changes.")];
    }
    if scene.is_told("Build one of two tasks of one file") {
        if scene.is_told("Integration failed") {
            return vec![
                says("Somebody else changed the same line. I am keeping both."),
                writes("src/limit.txt", "thirty\nseconds\n"),
                stays_in("repair", "cat src/limit.txt"),
                says("Both are there."),
            ];
        }
        let word = if task("code") {
            "thirty\n"
        } else {
            "seconds\n"
        };
        return vec![writes("src/limit.txt", word), says("Done.")];
    }
    if scene.is_told("Build one of two tasks") {
        let mut acts = answers_notes(scene, "Done as you asked.");
        acts.extend(if task("code") {
            vec![
                says("I looked at the code and left it as it is."),
                stays_in("code", "cat src/retry.rs"),
            ]
        } else {
            vec![
                writes("docs/webhooks.md", "Up to 30 seconds.\n"),
                stays_in("text", "cat docs/webhooks.md"),
                says("The guide says it."),
            ]
        });
        return acts;
    }
    if scene.is_told("Plan two tasks of one file") {
        return vec![
            submits("tasks", two_tasks(["src/limit.txt", "src/limit.txt"])),
            says("Two tasks."),
        ];
    }
    if scene.is_told("Plan two tasks") {
        return vec![
            submits("tasks", two_tasks(["src/retry.rs", "docs/webhooks.md"])),
            says("Two tasks."),
        ];
    }
    if scene.is_told("Plan what nothing proves") {
        let mut plan = two_tasks(["src/retry.rs", "docs/webhooks.md"]);
        // A check that passes before the work and after it proves nothing of the work.
        plan["steps"][1]["criteria"][0] = json!({
            "cmd": "grep -q 'Retries' docs/webhooks.md", "guard": true,
            "proves": "The guide keeps its section", "proof": [],
        });
        plan["steps"][1]["unproven"] = json!("Nobody tests a guide.");
        let answers = answers_notes(scene, "Its first check counts the seconds.");
        if !answers.is_empty() {
            plan["steps"][0]["title"] = json!("Say how many seconds in the code");
        }
        let mut acts = vec![submits("tasks", plan)];
        acts.extend(answers);
        acts.push(says("Two tasks."));
        return acts;
    }
    if scene.is_told("Look for what could go wrong") {
        return vec![
            Act::Calls(
                "post_finding",
                json!({
                    "title": "Two queues share the constant",
                    "severity": "major",
                    "detail": "The billing queue waits for less.",
                    "location": { "kind": "tree", "path": "src/retry.rs", "line": 3 },
                }),
            ),
            says("One thing is wrong."),
        ];
    }
    small(scene)
}

#[tokio::test]
async fn a_request_with_one_step_reads_as_the_request_its_agent_and_the_end() {
    let mut at = project();
    at.cast.hold("answer");
    let run = at.starts("say", Some(SMALL_REQUEST)).await;
    at.is_there("answer").await;
    let working = at.thread(&run);
    assert_eq!(
        lines(&working),
        [
            "you asked: Say in the guide when the wait stops growing",
            "answer (builder · Opus 5.6 · High) running: ",
        ]
    );
    assert_eq!(working.moment, "At answer");
    assert_eq!(takes(&working), ["To answer · builder: Message builder…"]);

    at.cast.let_go("answer");
    at.settles().await;
    let ended = at.thread(&run);
    assert_eq!(
        lines(&ended),
        [
            "you asked: Say in the guide when the wait stops growing",
            "answer (builder · Opus 5.6 · High) done: It stops growing at attempt 5.",
            "Finished without changes, 0 answers of the reader",
        ]
    );
    assert_eq!(ids(&ended), ["request", "step:answer:1", "outcome"]);
    assert_eq!(
        takes(&ended),
        ["Start a follow-up: What should change next? (From a fresh base)"]
    );
}

#[tokio::test]
async fn a_plan_waits_for_its_gate_moves_to_its_step_and_every_round_keeps_its_place() {
    let mut at = Project::with(&[("webhooks", WEBHOOKS)], webhooks);
    let run = at.runs("webhooks", Some(REQUEST)).await;
    let asked =
        "you asked: Cap webhook retry backoff at 30 seconds and cover the attempt 64 overflow";
    let gate = "Approve the plan and its proofs before anyone writes code?";
    let steps = "; cap not started; overflow not started; docs not started";
    let first = at.thread(&run);
    assert_eq!(
        lines(&first),
        [
            asked.to_owned(),
            "plan (builder · Opus 5.6 · High) done: 3 steps, each with a proof".to_owned(),
            "spec (builder · Opus 5.6 · High) done: Proofs for 3 steps".to_owned(),
            format!("Plan{steps}"),
            format!("{gate} | 3 steps, and 2 choices it made for you. | open"),
        ]
    );
    assert_eq!(first.moment, "The plan is ready for you");
    assert_eq!(
        takes(&first),
        ["Answer approve-plan: What should change in the plan?"]
    );
    let first_ids: Vec<String> = ids(&first).into_iter().map(str::to_owned).collect();

    for _ in 0..2 {
        at.answers_with(&run, "adjust", |answer| {
            answer.text = Some("Add a proof that the short waits stay.".to_owned());
        })
        .await;
        at.settles().await;
    }
    let third = at.thread(&run);
    let adjusted = "Ask for changes, you chose it \"Add a proof that the short waits stay.\"";
    let spec_before = "spec (builder · Opus 5.6 · High) (over) done: Proofs for 3 steps".to_owned();
    let replaced = |round: u32| {
        let by = round + 1;
        format!("Plan, round {round}, replaced by round {by}{steps}")
    };
    let expected = [
        asked.to_owned(),
        "plan (builder · Opus 5.6 · High) (over) sent back: 3 steps, each with a proof".to_owned(),
        spec_before.clone(),
        replaced(1),
        format!("{gate} | 3 steps, and 2 choices it made for you. | {adjusted}"),
        "plan (builder · Opus 5.6 · High) (over) sent back: Answered your note"
            .to_owned(),
        spec_before,
        replaced(2),
        format!("{gate} | Round 2. One step changed with your note. | {adjusted}"),
        "plan (builder · Opus 5.6 · High) [Visited 3 times: sent back twice, then done] done: Answered your note"
            .to_owned(),
        "spec (builder · Opus 5.6 · High) done: Proofs for 3 steps".to_owned(),
        format!("Plan, round 3{steps}"),
        format!("{gate} | Round 3. No step changed. | open"),
    ];
    assert_eq!(lines(&third), expected);
    let third_ids = ids(&third);
    assert_eq!(
        third_ids[..first_ids.len()],
        first_ids,
        "what was there keeps its id"
    );

    at.cast.hold("overflow");
    at.cast.hold("docs");
    at.answers(&run, "approve").await;
    at.is_there("overflow").await;
    at.is_there("docs").await;
    let building = at.thread(&run);
    let told = lines(&building);
    assert_eq!(told[..expected.len() - 2], expected[..expected.len() - 2]);
    assert_eq!(
        told[expected.len() - 2..],
        [
            &format!("{gate} | Round 3. No step changed. | Approve plan, you signed"),
            "Plan in progress, 1 of 3 steps done; cap done; overflow running; docs running",
            "overflow (builder · Opus 5.6 · High) running: ",
            "docs (builder · Opus 5.6 · High) running: ",
        ],
        "the plan goes after its gate, at the step that builds it"
    );
    at.cast.let_go("docs");
    at.cast.let_go("overflow");
    at.settles().await;
}

#[tokio::test]
async fn the_agents_of_a_plan_have_a_row_while_they_work_and_when_they_fail() {
    let mut at = project();
    at.cast.hold("code");
    at.cast.hold("text");
    let run = at.starts("build", Some(SMALL_REQUEST)).await;
    at.is_there("code").await;
    at.is_there("text").await;
    let both = at.thread(&run);
    assert_eq!(
        lines(&both)[1..],
        [
            "plan (builder · Opus 5.6 · High) done: 2 steps, each with a proof",
            "Plan in progress, 0 of 2 steps done; code running; text running; The code: Step 1 checks it; The guide: Step 2 checks it",
            "code (builder · Opus 5.6 · High) running: ",
            "text (builder · Opus 5.6 · High) running: ",
        ],
        "a plan no gate shows appears where its building starts"
    );
    assert_eq!(both.moment, "Plan in progress");
    assert_eq!(
        takes(&both),
        [
            "To code · builder: Message builder…",
            "To text · builder: Message builder…",
        ]
    );
    let plan = |thread: &yunta_protocol::thread::RunThread| {
        let is_plan = |id: &&str| id.starts_with("plan:");
        ids(thread).into_iter().find(is_plan).unwrap().to_owned()
    };
    let id = plan(&both);

    at.cast.let_go("code");
    at.cast.let_go("text");
    at.settles().await;
    let failed = at.thread(&run);
    assert_eq!(
        lines(&failed)[2..],
        [
            "Plan in progress, 1 of 2 steps done, 1 failed; code failed and asks; text done; The code: Its proof fails; The guide: Its proof passes",
            "code (builder · Opus 5.6 · High) failed and asks: 1 check failed: src/retry.rs says thirty",
            "work failed. How should the run go on? | 1 check failed: src/retry.rs says thirty. Retry runs the same step again on the same commit. | open",
        ],
        "one step failed, and the other one that was at work lands"
    );
    assert_eq!(plan(&failed), id);
    assert_eq!(failed.moment, "work failed");
}

/// The first task starts on a model this plan does not have.
fn code_goes_to_another_model(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("### Current Task (`code`)") && scene.model == "claude-opus-5-6" {
        return vec![
            stays_in("refused", "cat src/attempt.rs"),
            Act::Fails(SessionFailureCause::RefusedModel {
                message: "model not found".into(),
            }),
        ];
    }
    plays(scene)
}

/// Whom a person writes to is in the order of the rows, not of who opened first: the first one is
/// where their words go unless they choose, and the agent that takes over opens last.
///
/// Reached by: `crates/engine/src/thread.rs`
#[tokio::test]
async fn an_agent_that_takes_over_is_listed_where_the_one_before_it_was() {
    let mut at = project_where(code_goes_to_another_model);
    at.builder_falls_back();
    for name in ["refused", "code", "text"] {
        at.cast.hold(name);
    }
    let run = at.starts("build", Some(SMALL_REQUEST)).await;
    at.is_there("refused").await;
    at.is_there("text").await;
    let listed = [
        "To code · builder: Message builder…",
        "To text · builder: Message builder…",
    ];
    assert_eq!(takes(&at.thread(&run)), listed);

    at.cast.let_go("refused");
    at.is_there("code").await;
    assert_eq!(takes(&at.thread(&run)), listed);
    at.cast.let_go("code");
    at.cast.let_go("text");
    at.settles().await;
}

#[tokio::test]
async fn an_agent_that_repairs_its_work_stays_in_its_row() {
    let mut at = project();
    at.cast.hold("repair");
    let run = at.starts("collide", Some(SMALL_REQUEST)).await;
    at.is_there("repair").await;
    let repairing = at.thread(&run);
    let told = lines(&repairing);
    assert_eq!(told.len(), 4, "{told:#?}");
    assert!(
        told[3].ends_with("(builder · Opus 5.6 · High) running: "),
        "{told:#?}"
    );
    at.cast.let_go("repair");
    at.settles().await;
    let delivered = at.thread(&run);
    assert_eq!(
        lines(&delivered)[2],
        "Plan done; code done; text done; The code: Its proof passes; The guide: Its proof passes"
    );
}

#[tokio::test]
async fn reviewers_of_the_same_change_have_a_row_each_and_a_finding_is_in_its_own() {
    let mut at = Project::with(&[("webhooks", WEBHOOKS)], webhooks);
    at.starts_the_database();
    let run = at.runs("webhooks", Some(REQUEST)).await;
    at.answers(&run, "approve").await;
    at.settles().await;
    let ship = at.thread(&run);
    let told = lines(&ship);
    assert_eq!(
        told[4..],
        [
            "Plan done; cap done; overflow done; docs done",
            "review · reviewer (reviewer · Opus 5.6 · High) done: No major findings, 1 minor [The guide could say when the wait stops growing]",
            "review · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) done: No findings",
            "tests done: 7 passed, 0 failed",
            "changed docs/webhooks.md, src/attempt.rs, src/retry.rs, tests/attempt_64_stays_bounded.sh, tests/caps_at_thirty_seconds.sh, tests/guide_names_the_cap.sh",
            "Ship the change as a pull request? | 1 minor finding is still open. | open",
        ],
        "{told:#?}"
    );
    assert_eq!(ship.moment, "The change is ready for you");
    let ThreadEntryBody::Step { findings, .. } = &ship.entries[5].body else {
        panic!("{:?}", ship.entries[5]);
    };
    let detail = "A reader learns the limit but not that it is reached at attempt 5.";
    assert_eq!(findings[0].detail.as_deref(), Some(detail));
}

#[tokio::test]
async fn a_failed_check_opens_a_question_and_says_what_failed() {
    let mut at = Project::with(&[("webhooks", WEBHOOKS)], webhooks);
    let run = at.runs("webhooks", Some(REQUEST)).await;
    at.answers(&run, "approve").await;
    at.settles().await;
    let failed = at.thread(&run);
    let told = lines(&failed);
    assert_eq!(
        told[told.len() - 2..],
        [
            "tests failed and asks: 6 passed, 1 failed; tests",
            "tests failed. How should the run go on? | Retry runs the checks again on the same commit. | open",
        ]
    );
    assert_eq!(failed.moment, "tests failed");
    let Some(ThreadEntryBody::Decision {
        decision, question, ..
    }) = failed.entries.last().map(|entry| &entry.body)
    else {
        panic!("{:?}", failed.entries.last());
    };
    let read_alone = at.engine.get_decision(&run, decision).unwrap();
    assert_eq!(read_alone.question, *question);
    assert!(read_alone.about_the_checks);
    let output = failed
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.body {
            ThreadEntryBody::Checks { failures, .. } => Some(failures[0].output.clone()),
            _ => None,
        });
    assert!(output.unwrap().contains("connection refused (os error 61)"));

    at.starts_the_database();
    at.answers(&run, "retry").await;
    at.settles().await;
    let passed = lines(&at.thread(&run));
    let from = told.len() - 1;
    assert_eq!(
        passed[from..from + 2],
        [
            "tests failed. How should the run go on? |  | Retry the checks, you chose it",
            "tests [Visited 2 times: failed once, then passed] done: 7 passed, 0 failed",
        ]
    );
}

#[tokio::test]
async fn checks_show_while_they_run() {
    let mut at = project();
    let held = HeldCommand::of(&at);
    let nodes = format!(
        "  change: {{ kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }}
  tests: {{ kind: command, invariant: true, script: \"{}\" }}
",
        held.script()
    );
    at.has_workflow("checked", &(HEADER.to_owned() + &nodes));
    let run = at.starts("checked", Some(SMALL_REQUEST)).await;
    held.is_at_work().await;
    let working = at.thread(&run);
    assert_eq!(
        lines(&working)[1..],
        ["change done: exit 0", "Checks running: 0 passed, 0 failed"]
    );
    let id = ids(&working)[2].to_owned();
    held.goes_on().await;
    at.settles().await;
    let ended = at.thread(&run);
    assert_eq!(lines(&ended)[2], "tests done: 1 passed, 0 failed");
    assert_eq!(ids(&ended)[2], id);
}

/// The log tells a judgment once it ends. Until then the count, its reason and the place of the
/// row are the ones it ends with, so nothing moves or changes its number under who reads.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/domain/src/visits.rs`
#[tokio::test]
async fn checks_that_run_again_count_that_visit_from_its_start() {
    let mut at = project();
    let (held, again) = (HeldCommand::of(&at), at.root().join("again"));
    let nodes = format!(
        "  change: {{ kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }}
  tests: {{ kind: command, invariant: true, script: \"test -e '{}' || exit 1; {}\" }}
",
        again.display(),
        held.script()
    );
    at.has_workflow("checked", &(HEADER.to_owned() + &nodes));
    let run = at.runs("checked", Some(SMALL_REQUEST)).await;
    std::fs::write(&again, "").unwrap();
    at.answers(&run, "retry").await;
    held.is_at_work().await;
    let working = at.thread(&run);
    let (failed, asked) = (
        "tests (over) failed: 0 passed, 1 failed; tests",
        "tests failed. How should the run go on? |  | Retry the checks, you chose it",
    );
    assert_eq!(
        lines(&working)[2..],
        [
            failed,
            asked,
            "tests [Visit 2: failed once before] running: 0 passed, 0 failed"
        ]
    );
    let visits = |thread: &RunThread| -> Vec<String> {
        let mut listed = thread.visits.iter();
        let tests = listed.find(|visited| matches!(visited.target, VisitTarget::Check { .. }));
        tests.unwrap().visits.iter().map(VisitLine::line).collect()
    };
    assert_eq!(
        visits(&working),
        [
            "1st · failed · exit 1",
            "2nd · running · tried again by a person"
        ]
    );
    let (count, rail) = (at.view(&run).route, at.view(&run).route.stops);
    assert_eq!(count.nodes[1].visits, 2);
    assert_eq!(
        rail[1].sign.as_ref().map(VisitsSign::sentence).as_deref(),
        Some("Visit 2: failed once before")
    );

    held.goes_on().await;
    at.settles().await;
    let ended = at.thread(&run);
    assert_eq!(
        lines(&ended)[2..5],
        [
            failed,
            asked,
            "tests [Visited 2 times: failed once, then passed] done: 1 passed, 0 failed"
        ]
    );
    assert_eq!(ids(&ended)[..5], ids(&working)[..5]);
    assert_eq!(
        visits(&ended),
        [
            "1st · failed · exit 1",
            "2nd · passed · tried again by a person"
        ]
    );
}

/// A step of a called workflow can take the work out of the run, and the checks of the run are
/// judged for it. They stand on the rail as at any other step.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/domain/src/fold.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_check_of_the_run_that_is_judged_inside_a_called_workflow_stands_on_the_rail() {
    let mut at = project();
    let (held, again) = (HeldCommand::of(&at), at.root().join("again"));
    let called = "  change: { kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }
  open: { kind: pull_request, after: [change], title: Cap the wait }
";
    let its_header = HEADER.replace("inputs: { request: { type: text } }\n", "");
    at.has_workflow("opens", &(its_header + called));
    let nodes = format!(
        "  build: {{ kind: call, workflow: opens }}
  tests: {{ kind: command, invariant: true, script: \"test -e '{}' || exit 3; {}\" }}
",
        again.display(),
        held.script()
    );
    at.has_workflow("calls", &(HEADER.to_owned() + &nodes));
    let run = at.runs("calls", Some(SMALL_REQUEST)).await;
    let rail = |at: &Project| -> Vec<(String, StepStanding)> {
        let stops = at.view(&run).route.stops.into_iter();
        stops.map(|stop| (stop.label, stop.standing)).collect()
    };
    let stand = |build, tests| [("build".to_owned(), build), ("tests".to_owned(), tests)];
    let on = DecisionKind::Failure;
    let (runs, waits) = (StepStanding::Running, StepStanding::Waiting { on });
    assert_eq!(rail(&at), stand(runs, waits));

    std::fs::write(&again, "").unwrap();
    at.answers(&run, "retry").await;
    held.is_at_work().await;
    assert_eq!(rail(&at), stand(runs, runs));
    assert_eq!(
        lines(&at.thread(&run)).last().unwrap(),
        "tests [Visit 2: failed once before] running: 0 passed, 0 failed"
    );
    held.goes_on().await;
    at.settles().await;
    let done = StepStanding::Done;
    assert_eq!(rail(&at), stand(done, done));
}

/// A guard of the project is no step, so the row of the checks is where a person sees that it runs
/// again.
///
/// Reached by: `crates/domain/src/outline.rs`
#[tokio::test]
async fn a_guard_that_runs_again_has_its_row_from_its_start() {
    let mut at = project();
    let (held, again) = (HeldCommand::of(&at), at.root().join("again"));
    let script = held.script();
    at.guards_its_work(&format!(
        "test -e '{}' || exit 3; {script}",
        again.display()
    ));
    let nodes = "  change: { kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }\n";
    at.has_workflow("guarded", &(HEADER.to_owned() + nodes));
    let run = at.runs("guarded", Some(SMALL_REQUEST)).await;
    std::fs::write(&again, "").unwrap();
    at.answers(&run, "retry").await;
    held.is_at_work().await;
    let working = at.thread(&run);
    assert_eq!(
        lines(&working).last().unwrap(),
        "Checks [Visit 2: failed once before] running: 0 passed, 0 failed"
    );
    held.goes_on().await;
    at.settles().await;
}

/// A called workflow that changed nothing is not judged when it ends. What comes after it answers to
/// its checks, and a person sees that they run.
///
/// Reached by: `crates/domain/src/outline.rs`
#[tokio::test]
async fn the_checks_of_a_workflow_that_ended_have_their_row_from_their_start() {
    let mut at = project();
    let held = HeldCommand::of(&at);
    let called = HEADER.replace("inputs: { request: { type: text } }\n", "");
    let looks = format!(
        "  read: {{ kind: command, script: \"cat docs/webhooks.md\" }}
  tests: {{ kind: command, invariant: true, script: \"{}\" }}
",
        held.script()
    );
    at.has_workflow("looks", &(called + &looks));
    let nodes = "  look: { kind: call, workflow: looks }
  change: { kind: command, after: [look], permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }
";
    at.has_workflow("calls", &(HEADER.to_owned() + nodes));
    let run = at.starts("calls", Some(SMALL_REQUEST)).await;
    held.is_at_work().await;
    assert_eq!(
        lines(&at.thread(&run)).last().unwrap(),
        "Checks running: 0 passed, 0 failed"
    );
    held.goes_on().await;
    at.settles().await;
}

/// The end of a run is no step, so the question there is about the checks that failed and by their
/// name, and nothing comes after it to point at.
///
/// Reached by: `crates/engine/src/projection.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn checks_that_fail_at_the_end_of_a_run_are_what_its_question_is_about() {
    let mut at = project();
    let nodes = "  change: { kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }
  tests: { kind: command, invariant: true, script: \"exit 3\" }
";
    at.has_workflow("checked", &(HEADER.to_owned() + nodes));
    let run = at.runs("checked", Some(SMALL_REQUEST)).await;
    let failed = at.thread(&run);
    assert_eq!(
        lines(&failed)[2..],
        [
            "tests failed and asks: 0 passed, 1 failed; tests",
            "tests failed. How should the run go on? | Retry runs the checks again on the same commit. | open",
        ]
    );
    assert_eq!(failed.moment, "tests failed");
    let asked = at.open(&run);
    let read_alone = at.engine.get_decision(&run, &asked.decision).unwrap();
    assert_eq!(
        read_alone.question,
        "tests failed. How should the run go on?"
    );
    assert!(read_alone.about_the_checks);
    let after = read_alone.menu.iter().map(|option| &option.next_nodes);
    assert!(after.flatten().next().is_none(), "{:?}", read_alone.menu);
    let view = at.view(&run);
    assert!(view.decisions.iter().all(|asked| asked.about_the_checks));
    let stops = view.route.stops.iter();
    let stops: Vec<_> = stops
        .map(|stop| (stop.label.as_str(), stop.standing))
        .collect();
    let waits = StepStanding::Waiting {
        on: DecisionKind::Failure,
    };
    assert_eq!(stops, [("change", StepStanding::Done), ("tests", waits)]);
}

/// The end of a called workflow is no step either, and there its call asks. Its checks say that they
/// wait for that answer, and then who had them run again.
///
/// Reached by: `crates/domain/src/visits.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn checks_that_fail_at_the_end_of_a_called_workflow_wait_for_what_its_call_asks() {
    let mut at = project();
    let nodes = "  change: { kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }
  tests: { kind: command, invariant: true, script: \"exit 3\" }
";
    let called = HEADER.replace("inputs: { request: { type: text } }\n", "");
    at.has_workflow("checked", &(called + nodes));
    let calls = "  build: { kind: call, workflow: checked }\n";
    at.has_workflow("calls", &(HEADER.to_owned() + calls));
    let run = at.runs("calls", Some(SMALL_REQUEST)).await;
    let row_and_question = |thread: &RunThread| {
        let told = lines(thread);
        told[told.len() - 2..].to_vec()
    };
    let asked =
        "build failed. How should the run go on? | Retry runs the same step again on the same commit. | open";
    assert_eq!(
        row_and_question(&at.thread(&run)),
        [
            "build/tests failed and asks: 0 passed, 1 failed; build/tests",
            asked
        ]
    );

    at.answers(&run, "retry").await;
    at.settles().await;
    let again = at.thread(&run);
    assert_eq!(
        row_and_question(&again),
        [
            "build/tests [Visited 2 times: failed both times] failed and asks: 0 passed, 1 failed; build/tests",
            asked
        ]
    );
    let mut listed = again.visits.iter();
    let tests = listed.find(|visited| matches!(visited.target, VisitTarget::Check { .. }));
    let visits = tests.unwrap().visits.iter().map(VisitLine::line);
    assert_eq!(
        visits.collect::<Vec<_>>(),
        [
            "1st · failed · exit 3",
            "2nd · failed · exit 3 · tried again by a person"
        ]
    );
}

#[tokio::test]
async fn a_step_that_fails_again_and_again_counts_its_visits_until_the_run_reaches_its_limit() {
    let mut at = project();
    at.limits_visits(3);
    let run = at.runs("report", None).await;
    at.answers(&run, "retry").await;
    at.settles().await;
    at.answers(&run, "retry").await;
    at.settles().await;
    at.answers(&run, "retry").await;
    at.settles().await;
    let at_its_limit = at.thread(&run);
    let expected = [
        "you asked: Run report",
        "report (over) failed: exit 3",
        "report failed. How should the run go on? | Exit 3. | Retry step, you chose it",
        "report (over) failed: exit 3",
        "report failed. How should the run go on? | Exit 3. It has failed twice. | Retry step, you chose it",
        "report [Visited 3 times: failed every time] failed: exit 3",
        "report failed. How should the run go on? | Exit 3. It has failed 3 times. | Retry step, you chose it",
        "The run reached its limit of visits. How should it go on? | 3 visits, at the run's limit of 3: 3 to report. | open",
    ];
    assert_eq!(lines(&at_its_limit), expected);

    at.answers(&run, "grant").await;
    at.settles().await;
    let granted = lines(&at.thread(&run));
    assert!(
        granted[expected.len() - 1].ends_with("| Granted the run 1 more visit, you chose it"),
        "{granted:#?}"
    );
    assert!(
        !granted.iter().any(|line| line.contains("granted")),
        "one act, one row: {granted:#?}"
    );
}

/// Every step spends the same visits, so what a person grants once serves the ones that are left.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/domain/src/scheduler.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn one_grant_of_visits_serves_every_step_that_is_left() {
    let mut at = project();
    at.limits_visits(4);
    let count = at.root().join("two").display().to_string();
    let two = format!(
        "n=$(cat '{count}' 2>/dev/null || echo 0); echo $((n + 1)) > '{count}'; test $n -ge 3"
    );
    let nodes = format!(
        "  one: {{ kind: command, script: \"true\" }}
  two: {{ kind: command, after: [one], script: \"{two}\" }}
  three: {{ kind: command, after: [two], script: \"true\" }}
  four: {{ kind: command, after: [three], script: \"true\" }}
"
    );
    at.has_workflow("ladder", &(HEADER.to_owned() + &nodes));
    let run = at.runs("ladder", Some(SMALL_REQUEST)).await;
    for _ in 0..3 {
        at.answers(&run, "retry").await;
        at.settles().await;
    }
    let stopped = at.thread(&run);
    assert_eq!(
        lines(&stopped).last().unwrap(),
        "The run reached its limit of visits. How should it go on? | 4 visits, at the run's limit of 4: 1 to one and 3 to two. | open"
    );
    assert_eq!(stopped.moment, "The run reached its limit of visits");

    at.answers_with(&run, "grant", |answer| answer.text = Some("3".to_owned()))
        .await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    let from = told.len() - 5;
    assert_eq!(
        told[from..],
        [
            "The run reached its limit of visits. How should it go on? | 4 visits, at the run's limit of 4: 1 to one and 3 to two. | Granted the run 3 more visits, you chose it",
            "two [Visited 4 times: failed 3 times, then done] done: exit 0",
            "three done: exit 0",
            "four done: exit 0",
            "Finished without changes, 4 answers of the reader",
        ]
    );
}

/// No limit holds a gate, because a person answers it, so what they send back may take a run past its
/// limit. The question then offers enough for the step that asks to start, and nobody is asked twice.
///
/// Reached by: `crates/domain/src/grant.rs`, `crates/domain/src/scheduler.rs`
#[tokio::test]
async fn the_visits_a_question_offers_let_the_step_start_after_gates_too() {
    let mut at = project();
    at.limits_visits(3);
    let nodes = "  write: { kind: command, script: \"true\" }
  review:
    kind: gate
    after: [write]
    ask: always
    message: Ship it?
    options: [{ id: ship, label: Ship it }, { id: again, label: Write it again, to: write }]
  publish: { kind: command, after: [review], script: \"true\" }
";
    at.has_workflow("reviewed", &(HEADER.to_owned() + nodes));
    let run = at.runs("reviewed", Some(SMALL_REQUEST)).await;
    for option in ["again", "ship", "grant"] {
        at.answers(&run, option).await;
        at.settles().await;
    }
    let told = lines(&at.thread(&run));
    let from = told.len() - 3;
    assert_eq!(
        told[from..],
        [
            "The run reached its limit of visits. How should it go on? | 4 visits, over the run's limit of 3: 2 to write and 2 to review. | Granted the run 2 more visits, you chose it",
            "publish done: exit 0",
            "Finished without changes, 3 answers of the reader",
        ]
    );
}

#[tokio::test]
async fn an_agent_asks_and_the_answers_read_as_a_person_gave_them() {
    let mut at = project();
    let run = at.runs("brief", Some(SMALL_REQUEST)).await;
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            "brief (builder · Opus 5.6 · High) needs you: ",
            "brief asks 3 questions | brief waits for the answer. | open",
        ]
    );
    at.answers_with(&run, "answer", |answer| {
        answer.answers = [("reader", json!("Customers")), ("table", json!(true))]
            .map(|(question, answer)| (question.to_owned(), answer))
            .into();
    })
    .await;
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            "brief (builder · Opus 5.6 · High) (over) asked: Asked 3 questions",
            "brief asks 3 questions | brief waits for the answer. | 2 answers, you answered \"Who reads this guide? Customers\nShould it list every wait in a table? Yes\"",
            "brief (builder · Opus 5.6 · High) done: The brief is written with your answers.",
            "Finished without changes, 1 answers of the reader",
        ]
    );
}

#[tokio::test]
async fn an_agent_asks_for_a_file_out_of_its_reach_and_says_why() {
    let mut at = project();
    let run = at.runs("guide", Some(SMALL_REQUEST)).await;
    let question = "Let the change step change docs/webhooks.md? | The request changes a sentence of the guide, and it is in docs/webhooks.md.";
    assert_eq!(lines(&at.thread(&run))[2], format!("{question} | open"));
    at.answers(&run, "allow").await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[1..5],
        [
            "change (builder · Opus 5.6 · High) (over) asked: Asked to change 1 more file"
                .to_owned(),
            format!("{question} | Allowed docs/webhooks.md, you chose it"),
            "change (builder · Opus 5.6 · High) done: The guide names the limit now.".to_owned(),
            "changed docs/webhooks.md".to_owned(),
        ]
    );
}

#[tokio::test]
async fn an_answer_nobody_gave_says_where_it_came_from() {
    let mut at = project();
    let start = |workflow: &str, option: Option<&str>| RunStartParams {
        follows: None,
        return_after_commit: false,
        run: yunta_protocol::methods::RunRequest {
            gates: option
                .map(|option| {
                    (
                        GateId::parse("depth").unwrap(),
                        OptionId::parse(option).unwrap(),
                    )
                })
                .into_iter()
                .collect(),
            ..asks(workflow, Some(SMALL_REQUEST))
        },
    };
    let sorted =
        "sort (builder · Opus 5.6 · High) done: Recommends quick: one file changes, and a test covers it";

    let (advised, given) = (start("advised", None), start("advised", Some("thorough")));
    let run = at.starts_with(advised).await;
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            sorted,
            "How deep does it go? | Builder recommends Quick: one file changes, and a test covers it. | Quick, builder recommended it",
            "plan (builder · Opus 5.6 · High) (over) done: 2 steps, each with a proof",
            "How deep does it go? | The answer it had is asked again. | Thorough, its condition holds",
            "plan (builder · Opus 5.6 · High) done: 2 steps, each with a proof",
            "look done: exit 0",
            "Finished without changes, 0 answers of the reader",
        ]
    );
    let run = at.starts_with(given).await;
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run))[1],
        "How deep does it go? |  | Thorough, given at the start",
        "nobody recommends an answer that is already there"
    );

    let run = at.runs("asked-anyway", Some(SMALL_REQUEST)).await;
    assert_eq!(
        lines(&at.thread(&run))[2],
        "How deep does it go? | Builder recommends Quick: one file changes, and a test covers it. | open"
    );

    let run = at.runs("expires", Some(SMALL_REQUEST)).await;
    let waits = at.thread(&run);
    assert_eq!(
        lines(&waits)[1],
        "Which text goes in the guide? |  | open, then Use the short text"
    );
    assert_eq!(waits.outlook.text, "Answers itself with Use the short text");
    at.hands.pass(2 * 60 * 60);
    at.engine.tick_expired_decisions().await.unwrap();
    assert_eq!(
        lines(&at.thread(&run))[1],
        "Which text goes in the guide? |  | Use the short text, nobody answered in time"
    );

    let run = at.runs("ship", Some(SMALL_REQUEST)).await;
    let number = at.view(&run).pull_request.unwrap().number;
    let waits = at.thread(&run);
    assert_eq!(
        lines(&waits)[2..],
        [
            format!("pr done: Opened pull request #{number}"),
            "Did it merge? |  | open".to_owned()
        ]
    );
    // Its words go on the pull request: here it takes an answer and no note.
    assert_eq!(
        takes(&waits),
        ["Answer merged: Comment on the pull request, not here"]
    );
    assert!(waits.addressees[0].external);
    at.forge
        .set_state(number, PullRequestState::Merged)
        .unwrap();
    at.engine.sync_run(&run, ana()).await.unwrap();
    let merged = at.thread(&run);
    let told = lines(&merged);
    assert_eq!(told[3], "Did it merge? |  | Merged, the forge answered");
    assert_eq!(
        told.last().unwrap(),
        &format!("Delivered, 0 answers of the reader, pull request #{number} merged")
    );
    assert_eq!(
        takes(&merged),
        ["Start a follow-up: What should change next? (From main, which already has this change)"]
    );
}

#[tokio::test]
async fn two_agents_ask_at_once_and_each_question_takes_words() {
    let mut at = project();
    let run = at.two_agents_ask().await;
    let asked = at.thread(&run);
    assert_eq!(
        lines(&asked)[1..],
        [
            "check · reviewer (reviewer · Opus 5.6 · High) needs you: ",
            "check · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) needs you: ",
            "Who reads this table? | check · reviewer waits for the answer. | open",
            "How many attempts does the queue make? | check · reviewer-alt waits for the answer. | open",
        ]
    );
    assert_eq!(
        takes(&asked),
        [
            "Answer check · reviewer: Add a note to your answer…",
            "Answer check · reviewer-alt: Add a note to your answer…",
        ]
    );
}

/// Reached by: `crates/engine/src/exec_loop/budget.rs`
#[tokio::test]
async fn an_agent_that_is_slow_to_start_begins_while_another_waits_for_an_answer() {
    let mut at = project();
    at.cast.hold("claude-sonnet-5-6");
    let run = at.starts("table", Some(SMALL_REQUEST)).await;
    at.somebody_asks(&run).await;
    at.cast.let_go("claude-sonnet-5-6");
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            "check · reviewer (reviewer · Opus 5.6 · High) needs you: ",
            "check · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) needs you: ",
            "Who reads this table? | check · reviewer waits for the answer. | open",
            "How many attempts does the queue make? | check · reviewer-alt waits for the answer. | open",
        ]
    );
}

#[tokio::test]
async fn an_agent_with_its_answer_waits_for_the_rest_of_its_step() {
    let mut at = project();
    at.cast.hold("limit");
    let run = at.starts("table", Some(SMALL_REQUEST)).await;
    at.is_there("limit").await;
    at.somebody_asks(&run).await;
    at.signs(&run, "answer", |answer| {
        answer.answers = [("reader".to_owned(), json!("Customers"))].into();
    });
    let steps = |thread: &yunta_protocol::thread::RunThread| -> Vec<String> {
        let mut lines = lines(thread);
        lines.retain(|line| line.starts_with("check"));
        lines
    };
    let has_its_answer = "check · reviewer (reviewer · Opus 5.6 · High) asked: It has its answer and goes on with the rest of its step";
    assert_eq!(
        steps(&at.thread(&run)),
        [
            has_its_answer,
            "check · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) running: "
        ]
    );
    at.cast.let_go("limit");
    at.settles().await;
    assert_eq!(
        steps(&at.thread(&run)),
        [
            has_its_answer,
            "check · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) needs you: "
        ]
    );
    at.answers_with(&run, "answer", |answer| {
        answer.answers = [("limit".to_owned(), json!("Seven"))].into();
    })
    .await;
    at.settles().await;
    assert_eq!(
        steps(&at.thread(&run)),
        [
            "check · reviewer (reviewer · Opus 5.6 · High) (over) asked: Asked 1 question",
            "check · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) (over) asked: Asked 1 question",
            "check · reviewer (reviewer · Opus 5.6 · High) done: No findings",
            "check · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) done: No findings",
        ]
    );
}

#[tokio::test]
async fn words_to_an_agent_have_a_row_and_so_has_stopping_it() {
    let mut at = project();
    at.cast.hold("answer");
    let run = at.starts("say", Some(SMALL_REQUEST)).await;
    at.is_there("answer").await;
    at.writes(&run, "Say it in one line.", false).await;
    at.cast.let_go("answer");
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[2], "you wrote to answer · builder: Say it in one line.",
        "{told:#?}"
    );
    let ben = lines(&at.read(&run, "ben", false));
    assert_eq!(ben[2], "ana wrote to answer · builder: Say it in one line.");
}

/// The recorded interrupt stops tools even if the provider keeps talking. The message
/// still reaches the next turn of the same session, where tools work again.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/tools/gate.rs`
#[tokio::test]
async fn an_unconfirmed_interrupt_ends_tool_access_for_just_one_turn() {
    let mut at = project_where(|scene| {
        if scene.is_told("Count the retries.") {
            return vec![submits("summary", json!("Seven retries."))];
        }
        vec![
            stays_in("answer", "cat src/retry.rs"),
            Act::IsRefused(
                "submit",
                json!({ "output": "summary", "value": "Too late." }),
                "This turn",
            ),
        ]
    });
    at.cast.refuse_interrupts();
    at.cast.hold("answer");
    let run = at.starts("say", Some(SMALL_REQUEST)).await;
    at.is_there("answer").await;
    let said = SessionMessageParams {
        run_id: run.clone(),
        session_id: None,
        message: Some("Count the retries.".into()),
        idempotency_key: None,
    };
    let error = at
        .engine
        .steer_session(&said, true, ana())
        .await
        .unwrap_err();
    assert_eq!(error.rule.as_deref(), Some("interrupt_unconfirmed"));
    assert!(error.problem.contains("this turn"));
    let fix = "Check the session before retrying.";
    assert_eq!(error.fix.as_deref(), Some(fix));
    assert!(!error.problem.contains(fix));
    at.cast.let_go("answer");
    at.settles().await;
    assert_eq!(at.cast.told("Count the retries.").len(), 1);
    assert_eq!(at.view(&run).status, RunStatus::Finished);
}

/// A window that lost the answer to a message sends it again. Its name for the message is between
/// the two of them.
///
/// Reached by: `crates/render/src/run_window/writing.rs`, `web/src/features/runs/runWindow.ts`
#[tokio::test]
async fn a_message_sent_again_is_written_once() {
    let mut at = project();
    at.cast.hold("answer");
    let run = at.starts("say", Some(SMALL_REQUEST)).await;
    at.is_there("answer").await;
    let mut said = SessionMessageParams {
        run_id: run.clone(),
        session_id: None,
        message: Some("Say it in one line.".to_owned()),
        idempotency_key: Some("window-1".to_owned()),
    };
    let ben = Actor::person("ben", Surface::Web);
    for sender in [ana(), ana(), ben] {
        at.engine.steer_session(&said, false, sender).await.unwrap();
    }
    let written = |thread: &RunThread| -> Vec<(String, Option<String>)> {
        let messages = thread.entries.iter().filter_map(|entry| match &entry.body {
            ThreadEntryBody::Message {
                by,
                idempotency_key,
                ..
            } => Some((by.clone(), idempotency_key.clone())),
            _ => None,
        });
        messages.collect()
    };
    let key = Some("window-1".to_owned());
    assert_eq!(
        written(&at.thread(&run)),
        [("you".to_owned(), key.clone()), ("ben".to_owned(), None)]
    );
    assert_eq!(
        written(&at.read(&run, "ben", false)),
        [("ana".to_owned(), None), ("you".to_owned(), key)]
    );

    at.cast.let_go("answer");
    at.settles().await;
    at.engine.steer_session(&said, false, ana()).await.unwrap();
    said.idempotency_key = Some("window-2".to_owned());
    let late = at.engine.steer_session(&said, false, ana()).await;
    assert!(late.is_err(), "its agent ended before this one: {late:?}");
    assert_eq!(written(&at.thread(&run)).len(), 2);
}

/// A bridge can bring one message in two deliveries of its tool. The second writes nothing, and is
/// used up all the same: it brought the message, so it cannot bring something else.
#[tokio::test]
async fn a_message_sent_again_uses_its_own_delivery_up() {
    let mut at = project();
    at.cast.hold("answer");
    let run = at.starts("say", Some(SMALL_REQUEST)).await;
    at.is_there("answer").await;
    let said = SessionMessageParams {
        run_id: run.clone(),
        session_id: None,
        message: Some("Say it in one line.".to_owned()),
        idempotency_key: Some("message-1".to_owned()),
    };
    for delivery in ["first", "second"] {
        let asked = AskedBy {
            actor: ana(),
            delivery_key: Some(delivery.to_owned()),
        };
        at.engine.steer_session(&said, false, asked).await.unwrap();
        let seen = at.engine.check_delivery(delivery).unwrap_err();
        assert_eq!(seen.rule.as_deref(), Some("delivery_seen"), "{delivery}");
    }
    let told = lines(&at.thread(&run));
    let told = told.iter().filter(|line| line.contains("in one line"));
    assert_eq!(told.count(), 1);
    at.cast.let_go("answer");
    at.settles().await;
}

/// Who only reads has no box to read the questions in.
#[tokio::test]
async fn who_cannot_answer_reads_what_an_agent_asks() {
    let mut at = project();
    let run = at.runs("brief", Some(SMALL_REQUEST)).await;
    assert_eq!(
        lines(&at.read(&run, "ben", false))[2],
        "brief asks 3 questions | brief waits for the answer.\nWho reads this guide?\nShould it list every wait in a table?\nAny words to avoid? | open"
    );
    let run = at.two_agents_ask().await;
    assert_eq!(
        lines(&at.read(&run, "ben", false))[3],
        "Who reads this table? | check · reviewer waits for the answer. | open",
        "one question alone is the heading already"
    );
}

#[tokio::test]
async fn a_stopped_run_takes_the_answer_it_waited_for() {
    let mut at = project();
    let run = at.runs("wording", None).await;
    at.engine.stop_run(&run, ana()).await.unwrap();
    assert_eq!(
        takes(&at.thread(&run)),
        [
            "Start over: What should change? (From a fresh base)",
            "Answer copy: Add a note to your answer…",
        ]
    );
    at.signs(&run, "short", |_| {});
    let answered = at.thread(&run);
    assert_eq!(at.view(&run).status, RunStatus::Stopped);
    assert_eq!(
        takes(&answered),
        ["Start over: What should change? (From a fresh base)"]
    );
    let resume = RunResumeParams {
        run_id: run.clone(),
        grant: None,
        agent_profile_override: None,
        model: None,
    };
    at.engine.resume_run(&resume, ana()).await.unwrap();
    assert_eq!(at.view(&run).status, RunStatus::Finished);
}

#[tokio::test]
async fn a_run_that_stops_and_goes_on_says_who_did_it() {
    let mut at = project();
    at.cast.hold("change");
    let run = at.starts("retry", Some(SMALL_REQUEST)).await;
    at.is_there("change").await;
    at.engine.stop_run(&run, ana()).await.unwrap();
    at.settles().await;
    let stopped = at.thread(&run);
    assert_eq!(
        lines(&stopped)[1..],
        [
            "change (builder · Opus 5.6 · High) stopped: ",
            "stopped: You stopped the run"
        ]
    );
    assert_eq!(at.view(&run).route.nodes[0].standing, StepStanding::Stopped);
    assert_eq!(
        takes(&stopped),
        ["Start over: What should change? (From a fresh base)"]
    );
    at.cast.let_go("change");
    let resume = RunResumeParams {
        run_id: run.clone(),
        grant: None,
        agent_profile_override: None,
        model: None,
    };
    at.engine.resume_run(&resume, ana()).await.unwrap();
    let told = lines(&at.thread(&run));
    assert_eq!(told[3], "done: You resumed the run", "{told:#?}");
    assert_eq!(
        lines(&at.read(&run, "ben", false))[3],
        "done: ana resumed the run"
    );
}

#[tokio::test]
async fn what_a_retry_does_depends_on_whether_the_run_stopped() {
    let mut at = project();
    let run = at.runs("report", None).await;
    let asked =
        |retry: &str| format!("report failed. How should the run go on? | Exit 3. {retry} | open");
    assert_eq!(
        lines(&at.thread(&run))[2],
        asked("Retry runs the same step again on the same commit.")
    );
    at.engine.stop_run(&run, ana()).await.unwrap();
    assert_eq!(
        lines(&at.thread(&run))[2],
        asked("Retry records your choice. The run stays stopped until you resume on this commit.")
    );
}

#[tokio::test]
async fn a_plan_follows_a_note_its_agent_answers_after_handing_it_in() {
    let mut at = project();
    let run = at.runs("weigh", Some(SMALL_REQUEST)).await;
    at.answers_with(&run, "adjust", |answer| {
        answer.text = Some("Say how many seconds.".to_owned());
    })
    .await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    let gate = told.last().unwrap();
    assert!(
        gate.contains("Round 2. One step changed with your note."),
        "{told:#?}"
    );
}

#[tokio::test]
async fn the_box_asks_for_changes_only_while_an_answer_takes_them() {
    let mut at = project();
    let run = at.runs("weigh", Some(SMALL_REQUEST)).await;
    assert_eq!(
        takes(&at.thread(&run)),
        ["Answer go: What should change in the plan?"]
    );
    at.answers(&run, "adjust").await;
    at.settles().await;
    assert_eq!(
        takes(&at.thread(&run)),
        ["Answer go: Add a note to your answer…"],
        "the plan went back as often as it may"
    );
}

#[tokio::test]
async fn an_open_question_says_what_deserves_a_look_and_an_answered_one_what_there_was() {
    let mut at = project();
    let run = at.runs("weigh", Some(SMALL_REQUEST)).await;
    let last = |thread: &yunta_protocol::thread::RunThread| lines(thread).pop().unwrap();
    assert_eq!(
        last(&at.thread(&run)),
        "Build it like this? | 2 steps. Look first: 1 major finding is still open. 1 step has no proof. | open"
    );
    at.answers(&run, "go").await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[told.len() - 2],
        "Build it like this? | 2 steps. 1 major finding is still open. | Build it, you signed"
    );
}

/// The identity of the `nth` worker of a project.
fn worker(nth: u8) -> String {
    format!("01JABCDEFGHJKMNPQRSTVWXY0{nth}")
}

/// Has the first of two workers take `run`. Returns the epoch of its lease.
fn a_worker_takes(at: &Project, run: &RunId) -> u64 {
    for nth in [1, 2] {
        let known = yunta_protocol::methods::WorkerRegisterParams {
            worker_id: worker(nth),
            capabilities: yunta_domain::cluster::WorkerCapabilities {
                pool: "default".to_owned(),
                os: "linux".to_owned(),
                arch: "arm64".to_owned(),
                max_slots: 1,
                has_env_runtime: false,
            },
        };
        at.engine.worker_register(&known).unwrap();
    }
    let work = yunta_domain::cluster::WorkerWorkSpec {
        command: "true".to_owned(),
        repeatable: true,
        has_network_or_secrets: false,
        warm_paths: Vec::new(),
        timeout_secs: None,
        max_checkpoint_bytes: None,
    };
    let priority = yunta_domain::cluster::QueuePriority::High;
    at.engine
        .worker_enqueue_run(run, "payments-api", "default", priority, false, Some(work))
        .unwrap();
    let claim = WorkerClaimParams {
        run_id: Some(run.clone()),
        worker_id: worker(1),
        pool: None,
    };
    let lease = at.engine.worker_claim(&claim).unwrap();
    lease.lease.lease_epoch
}

#[tokio::test]
async fn a_run_whose_worker_is_lost_says_so_and_says_when_another_takes_it() {
    let mut at = project();
    let run = at.runs("wording", None).await;
    let epoch = a_worker_takes(&at, &run);
    at.engine
        .worker_mark_lost_and_redispatch(&run, &worker(1), epoch, "heartbeat_timeout", &worker(2))
        .unwrap();
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[2..],
        [
            "failed: The worker of this run was lost",
            "done: Another worker went on with the run",
        ]
    );
}

/// A run whose worker was lost waits for another one, or for somebody who resumes it. Once
/// somebody did, no screen offers to resume it again. Its work stays queued, and another worker
/// goes on with it, as whoever resumed it was told.
#[tokio::test]
async fn a_run_resumed_after_its_worker_was_lost_goes_to_another_worker() {
    let mut at = project();
    let run = at.runs("wording", None).await;
    a_worker_takes(&at, &run);
    let lost = at.engine.worker_reap_stale_leases(i64::MAX, 0).unwrap();
    assert_eq!(lost.len(), 1);
    let waits = at.view(&run).worker_recovery.unwrap();
    assert_eq!(waits.resumed_worker, "pending");

    let resume = RunResumeParams {
        run_id: run.clone(),
        grant: None,
        agent_profile_override: None,
        model: None,
    };
    at.engine.resume_run(&resume, ana()).await.unwrap();
    assert_eq!(at.view(&run).worker_recovery, None);
    let told = lines(&at.thread(&run));
    assert_eq!(told[3], "done: You resumed the run", "{told:#?}");
    let any = WorkerClaimParams {
        run_id: None,
        worker_id: worker(2),
        pool: None,
    };
    let taken = at.engine.worker_claim(&any).unwrap();
    assert_eq!(taken.lease.run_id, run.as_str());
    let told = lines(&at.thread(&run));
    let goes_on = "done: Another worker went on with the run";
    assert_eq!(told[4], goes_on, "{told:#?}");
}

#[tokio::test]
async fn a_closed_run_leaves_its_question_without_an_answer() {
    let mut at = project();
    let run = at.runs("wording", None).await;
    at.engine.close_run(&run, ana()).await.unwrap();
    let closed = at.thread(&run);
    assert_eq!(
        lines(&closed),
        [
            "you asked: Run wording",
            "Which text goes in the guide? |  | nobody answered",
            "Closed, 0 answers of the reader",
        ]
    );
    assert!(closed.addressees.is_empty(), "nobody follows a closed run");
}

#[tokio::test]
async fn the_steps_of_a_called_workflow_go_by_their_path_in_each_round() {
    let mut at = project();
    let run = at.runs("outer", Some(SMALL_REQUEST)).await;
    let first = at.thread(&run);
    assert_eq!(
        lines(&first)[1..],
        [
            "build / plan (builder · Opus 5.6 · High) done: 2 steps, each with a proof",
            "build / read done: exit 0",
            "Is it right? |  | open",
        ]
    );

    at.answers(&run, "again").await;
    at.settles().await;
    let second = at.thread(&run);
    assert_eq!(
        lines(&second)[1..],
        [
            "build / plan (builder · Opus 5.6 · High) (over) sent back: 2 steps, each with a proof",
            "build / read (over) done: exit 0",
            "Is it right? |  | Do it again, you chose it",
            "build / plan (builder · Opus 5.6 · High) [Visited 2 times: sent back once, then done] done: 2 steps, each with a proof",
            "build / read done: exit 0",
            "Is it right? |  | open",
        ]
    );
    assert_eq!(
        ids(&second)[1..3],
        ["step:build/plan:1", "step:build/read:1"]
    );
    assert_eq!(
        ids(&second)[4..6],
        ["step:build/plan:2", "step:build/read:2"]
    );
}

/// A called workflow that goes on after its plan has not handed it out, so nobody waits for a
/// second one yet.
#[tokio::test]
async fn a_plan_of_a_called_workflow_counts_its_rounds_for_the_gate_that_shows_it() {
    let mut at = project();
    at.cast.hold("answer");
    let run = at.starts("plans-apart", Some(SMALL_REQUEST)).await;
    for (until, ready) in [
        ("the plan is ready", "The plan is ready for you"),
        ("the new plan is ready", "Round 2 is ready for you"),
    ] {
        at.is_there("answer").await;
        assert_eq!(
            at.thread(&run).outlook.text,
            format!("Nothing for you until {until}")
        );
        at.cast.let_go("answer");
        at.settles().await;
        assert_eq!(at.thread(&run).moment, ready);
        at.cast.hold("answer");
        at.answers(&run, "adjust").await;
    }
    at.is_there("answer").await;
    at.cast.let_go("answer");
    at.settles().await;
}

#[tokio::test]
async fn a_step_that_plans_for_itself_shows_its_agent_and_then_the_plan_it_builds() {
    let mut at = project();
    at.cast.hold("fix");
    let run = at.starts("fix", Some(SMALL_REQUEST)).await;
    at.is_there("fix").await;
    let building = at.thread(&run);
    let told = lines(&building);
    assert_eq!(
        told[1..3],
        [
            "fix (builder · Opus 5.6 · High) running: ",
            "Plan in progress, 0 of 1 step done; docs running",
        ],
        "{told:#?}"
    );
    at.cast.let_go("fix");
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(told[2], "Plan done; docs done", "{told:#?}");
}

/// The agent of `fix` hands in its plan, asks for one more file, and builds once it has its answer.
fn asks_before_it_builds(scene: &Scene<'_>) -> Vec<Act> {
    let mut plans = small(scene);
    let builds = plans.split_off(2);
    if scene.is_told(ASKED_BEFORE) {
        return builds;
    }
    let asked = json!({ "files": ["src/retry.rs"], "why": "The cap is in the code too." });
    plans.push(Act::Calls("go_outside_plan", asked));
    plans
}

/// Reached by: `crates/engine/src/tasks_at_work.rs`, `crates/engine/src/exec_loop/cut.rs`
#[tokio::test]
async fn a_plan_whose_agent_asked_goes_on_with_the_answer() {
    let mut at = project_where(asks_before_it_builds);
    at.cast.hold("fix");
    let task = |at: &Project, run: &RunId| {
        let mut lines = lines(&at.thread(run)).into_iter();
        let plan = lines.find(|line| line.starts_with("Plan")).unwrap();
        (plan, at.view(run).tasks[0].state)
    };
    let says = |words: &str, state: PlanStepState| (words.to_owned(), state);
    let run = at.runs("fix", Some(SMALL_REQUEST)).await;
    let on = DecisionKind::OutsidePlan;
    let asks = "Plan in progress, 0 of 1 step done, 1 needs you; docs needs you";
    let waits = says(asks, PlanStepState::Waiting { on });
    assert_eq!(task(&at, &run), waits);
    at.answers(&run, "allow").await;
    at.is_there("fix").await;
    let works = "Plan in progress, 0 of 1 step done; docs running";
    let works = says(works, PlanStepState::Running);
    assert_eq!(task(&at, &run), works);
    at.cast.let_go("fix");
    at.settles().await;
    let ends = says("Plan done; docs done", PlanStepState::Done);
    assert_eq!(task(&at, &run), ends);
}

#[tokio::test]
async fn a_run_says_what_it_follows_and_which_runs_follow_it() {
    let mut at = project();
    let first = at.runs("edit", Some(SMALL_REQUEST)).await;
    let delivered = at.thread(&first);
    assert_eq!(
        takes(&delivered),
        ["Start a follow-up: What should change next? (From this run's branch)"]
    );
    assert!(matches!(
        delivered.addressees[0].to,
        AddresseeKind::NextRun { .. }
    ));

    let second = at
        .starts_with(RunStartParams {
            follows: Some(first.clone()),
            return_after_commit: false,
            run: asks("edit", Some("Say it in the first line")),
        })
        .await;
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&second))[0],
        "you asked: Say it in the first line, after another run"
    );
    assert_eq!(follower(&at.thread(&first)), Some(second.clone()));

    // A run a person stopped and started over is followed as well.
    at.cast.hold("change");
    let stopped = at.starts("retry", Some(SMALL_REQUEST)).await;
    at.is_there("change").await;
    at.engine.stop_run(&stopped, ana()).await.unwrap();
    at.settles().await;
    at.cast.let_go("change");
    assert_eq!(follower(&at.thread(&stopped)), None);
    let over = at
        .starts_with(RunStartParams {
            follows: Some(stopped.clone()),
            return_after_commit: false,
            run: asks("retry", Some("Say it in the first line")),
        })
        .await;
    at.settles().await;
    assert_eq!(follower(&at.thread(&stopped)), Some(over));
}

fn follower(thread: &RunThread) -> Option<RunId> {
    match &thread.entries.last()?.body {
        ThreadEntryBody::FollowedBy { run } => Some(run.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn the_pull_request_of_a_run_that_ended_goes_on_in_its_thread() {
    let mut at = project();
    let run = at.runs("send", Some(SMALL_REQUEST)).await;
    let number = at.view(&run).pull_request.unwrap().number;
    at.forge
        .fail_next_get_pr_with_transport(number, "timed out");
    for became in ["was open when the forge last answered", "is open"] {
        let asks = at.engine.follow_pull_request(&at.view(&run));
        within(asks.expect("a minute later the forge is asked again"))
            .await
            .unwrap();
        assert_eq!(
            at.thread(&run).outlook.text,
            format!("Pull request #{number} {became}")
        );
        at.hands.pass(60);
    }

    let sent = at.thread(&run);
    let ends =
        |state: &str| format!("Delivered, 0 answers of the reader, pull request #{number} {state}");
    assert_eq!(lines(&sent).last(), Some(&ends("open")));
    assert_eq!(sent.outlook.text, format!("Pull request #{number} is open"));
    assert_eq!(
        takes(&sent),
        ["Start a follow-up: What should change next? (From this run's branch)"]
    );

    // Whoever reads the run asks the forge, and hears of it without a revision.
    for (state, next, became) in [
        (PullRequestState::Closed, "From this run's branch", "closed"),
        (
            PullRequestState::Merged,
            "From main, which already has this change",
            "merged",
        ),
    ] {
        at.forge.set_state(number, state).unwrap();
        at.hands.pass(60);
        at.thread(&run);
        within(async {
            while at.view(&run).pull_request.unwrap().state != became {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let read = at.thread(&run);
        assert_eq!(read.revision, sent.revision);
        assert_eq!(ids(&read), ids(&sent));
        assert_eq!(lines(&read).last(), Some(&ends(became)));
        assert_eq!(
            read.outlook.text,
            format!("Pull request #{number} was {became}")
        );
        assert_eq!(
            takes(&read),
            [format!(
                "Start a follow-up: What should change next? ({next})"
            )]
        );
    }
}

#[tokio::test]
async fn a_run_closed_with_its_pull_request_open_says_so() {
    let mut at = project();
    let run = at.runs("send-and-tell", Some(SMALL_REQUEST)).await;
    let number = at.view(&run).pull_request.unwrap().number;
    at.engine.close_run(&run, ana()).await.unwrap();
    let closed = at.thread(&run);
    assert_eq!(
        lines(&closed).last().unwrap(),
        &format!("Closed, 0 answers of the reader, pull request #{number} open")
    );
    assert_eq!(
        closed.outlook.text,
        format!("Pull request #{number} is open")
    );
}

#[tokio::test]
async fn a_follow_up_without_a_change_of_its_own_passes_on_the_one_it_started_from() {
    let mut at = project();
    let first = at.runs("mend", Some(SMALL_REQUEST)).await;
    let number = at.view(&first).pull_request.unwrap().number;
    at.cast.hold("change");
    let second = at
        .starts_with(RunStartParams {
            follows: Some(first.clone()),
            return_after_commit: false,
            run: asks("mend", Some("Say it in the first line")),
        })
        .await;
    at.is_there("change").await;
    at.engine.stop_run(&second, ana()).await.unwrap();
    at.settles().await;
    assert_eq!(
        takes(&at.thread(&second)),
        [format!(
            "Start over: What should change? (From the change of {})",
            first.short_id()
        )]
    );

    at.forge
        .set_state(number, PullRequestState::Merged)
        .unwrap();
    at.engine.sync_run(&first, ana()).await.unwrap();
    assert_eq!(
        takes(&at.thread(&second)),
        ["Start over: What should change? (From main, which already has this change)"]
    );
}

#[tokio::test]
async fn a_plan_handed_to_a_called_workflow_is_the_one_its_caller_wrote() {
    let mut at = project();
    at.cast.hold("code");
    let run = at.starts("hands-over", Some(SMALL_REQUEST)).await;
    at.is_there("code").await;
    let building = at.thread(&run);
    assert_eq!(
        lines(&building)[1..],
        [
            "plan (builder · Opus 5.6 · High) done: 2 steps, each with a proof",
            "Plan in progress, 0 of 2 steps done; code running; text not started; The code: Step 1 checks it; The guide: Step 2 checks it",
            "code (builder · Opus 5.6 · High) running: ",
        ]
    );
    at.cast.let_go("code");
    at.settles().await;
}

#[tokio::test]
async fn what_nobody_may_read_is_in_no_row() {
    const SECRET: &str = "tok-live-4242-abcdef";
    let mut at = project();
    at.keeps_a_secret(SECRET);
    let nodes = format!(
        "  tests: {{ kind: command, invariant: true, script: \"echo '{SECRET} is not valid'; exit 1\" }}
  change: {{ kind: command, permissions: edit, scope: tree, script: \"echo capped >> docs/webhooks.md\" }}
"
    );
    at.has_workflow("leaks", &(HEADER.to_owned() + &nodes));
    let run = at
        .runs("leaks", Some(&format!("Find out why {SECRET} expired")))
        .await;
    at.answers_with(&run, "retry", |answer| {
        answer.text = Some(format!("{SECRET} is valid again"));
    })
    .await;
    at.settles().await;
    let read = serde_json::to_string(&at.thread(&run)).unwrap();
    for around in ["Find out why", "is not valid", "is valid again"] {
        assert!(read.contains(around), "{around}: {read}");
    }
    assert!(!read.contains(SECRET), "{read}");
}

#[tokio::test]
async fn somebody_else_reads_names_and_is_offered_nothing_they_cannot_do() {
    let mut at = project();
    let run = at.runs("wording", None).await;
    let ben = at.read(&run, "ben", false);
    assert_eq!(lines(&ben)[0], "ana asked: Run wording");
    assert_eq!(ben.moment, "copy asks an approver");
    assert!(ben.addressees.is_empty());
    at.answers(&run, "short").await;
    at.settles().await;
    assert_eq!(
        lines(&at.read(&run, "ben", false))[1..],
        [
            "Which text goes in the guide? |  | Short, ana signed",
            "Finished without changes, 0 answers of the reader",
        ]
    );
    assert_eq!(
        lines(&at.thread(&run))[1..],
        [
            "Which text goes in the guide? |  | Short, you signed",
            "Finished without changes, 1 answers of the reader",
        ]
    );
}
