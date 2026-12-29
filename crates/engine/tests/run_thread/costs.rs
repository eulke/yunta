//! What people are told that a run costs, wherever the engine tells it: before a plan is approved,
//! in the pull request, beside the other runs of its workflow, and added up for a project.
//!
//! Every turn uses the same, and here it costs $1.23: 3,200 new tokens at $100 a million are $0.32,
//! 21,000 from the cache at $10 are $0.21, and 700 written at $1,000 are $0.70. It has 24,900
//! tokens, and 24,200 of them were sent.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use yunta_domain::event::DecisionKind;
use yunta_domain::id::{RunId, Timestamp};
use yunta_domain::metrics::EconomicsMetrics;
use yunta_domain::policy::OrgPolicy;
use yunta_domain::prices::PriceList;
use yunta_domain::spend::{Prices, Usd, WrittenLimit};
use yunta_engine::notes::AnswerDraft;
use yunta_engine::prices::PriceFeed;
use yunta_engine::thread::RunReader;
use yunta_forge::port::ForgePort as _;
use yunta_protocol::methods::{RunRequest, RunStartParams};
use yunta_protocol::thread::{ThreadEntry, ThreadEntryBody};
use yunta_protocol::usage::WorkflowUsageView;
use yunta_protocol::views::DecisionView;
use yunta_store::traits::EventStore as _;
use yunta_testkit::plans;

use crate::building::{answers, asked, lets_go, plays, question_about, step};
use crate::cast::{answers_notes, says, submits, Act, Scene, Script};
use crate::project::{asks, Project};
use crate::stories::{webhooks, REQUEST, WEBHOOKS};

const TURN_TOKENS: u64 = 24_900;

fn usd(text: &str) -> Usd {
    Usd::parse(text).unwrap()
}

fn prices() -> PriceFeed {
    let price = json!({
        "litellm_provider": "anthropic", "mode": "chat",
        "input_cost_per_token": 1e-4, "cache_read_input_token_cost": 1e-5,
        "output_cost_per_token": 1e-3,
    });
    let list = json!({ "claude-opus-5-6": price, "claude-sonnet-5-6": price });
    PriceFeed::fixed(PriceList::read(list.to_string().as_bytes()).unwrap())
}

/// A project whose agents do what `script` says of each `workflow`, at the prices above.
fn project(workflows: &[(&str, &str)], script: Script) -> Project {
    let at = Project::with(workflows, script);
    at.engine.set_price_feed(prices());
    at
}

impl Project {
    async fn runs_under(&mut self, workflow: &str, cost: &str) -> RunId {
        let limit = WrittenLimit {
            cost: Some(cost.to_owned()),
            tokens: None,
        };
        let run = RunRequest {
            limit,
            ..asks(workflow, None)
        };
        let started = RunStartParams {
            follows: None,
            run,
            return_after_commit: false,
        };
        let run = self.starts_with(started).await;
        self.settles().await;
        run
    }

    async fn is_answered(&mut self, run: &RunId, option: &str, text: Option<&str>) {
        let text = text.map(str::to_owned);
        self.answers_with(run, option, |answer| answer.text = text)
            .await;
        self.settles().await;
    }

    fn asked(&self, run: &RunId) -> DecisionView {
        let open = self.open(run).decision;
        self.engine.get_decision(run, &open).unwrap()
    }

    /// The same as the daemon hands it to somebody who may not see prices.
    fn asked_without_prices(&self, run: &RunId) -> DecisionView {
        let (open, nothing) = (self.open(run).decision, AnswerDraft::default());
        let reader = RunReader {
            prices: Prices::Hidden,
            ..RunReader::default()
        };
        let read = (self.engine).get_decision_for_reader(run, &open, &nothing, &reader);
        read.unwrap().without_prices()
    }
}

/// Plans, asks, builds one step at a time, and asks whether to plan more. A step that needs a file
/// its plan does not name waits for a person.
const GROWS: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: Write the plan of it., outputs: { tasks: tasks } }
  approve:
    kind: gate
    after: [plan]
    ask: always
    message: Build this plan?
    shows: [nodes.plan.tasks]
    options: [{ id: build, label: Build it }, { id: adjust, label: Ask for changes, to: plan }]
  build: { kind: tasks, after: [approve], plan: nodes.plan.tasks, concurrency: 1, outside_plan: ask, prompt: Build the step you are given. }
  enough:
    kind: gate
    after: [build]
    ask: always
    message: Is it enough?
    options: [{ id: enough, label: It is }, { id: more, label: Ask for more, to: plan }]
"#;

const MORE: &str = "Two more of them";

/// A plan whose steps go one after the other, so a question about one holds the ones after it.
fn plan_of(names: &[&str]) -> Vec<Act> {
    let step = |(at, name): (usize, &&str)| {
        json!({
            "id": name, "title": "Write it down", "scope": [format!("docs/{name}.md")],
            "depends_on": Vec::from_iter(names[..at].last()),
            "criteria": [{ "cmd": format!("test -f docs/{name}.md"), "proves": "It is there", "proof": [] }],
        })
    };
    let steps: Vec<Value> = names.iter().enumerate().map(step).collect();
    let plan = plans::filled(json!({ "claim": "They are written down", "steps": steps }));
    vec![submits("tasks", plan)]
}

fn writes_a_file(scene: &Scene<'_>) -> Vec<Act> {
    let files = [("a", "docs/a.md"), ("b", "docs/b.md"), ("c", "docs/c.md")];
    let its = files
        .iter()
        .filter(|(name, _)| scene.is_told(&format!("### Current Task (`{name}`)")));
    its.map(|(_, file)| crate::cast::writes(file, "Written down.\n"))
        .collect()
}

/// The first plan has one step, and the one after that two more.
fn grows(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("Write the plan of it.") {
        return writes_a_file(scene);
    }
    if scene.is_told(MORE) {
        let mut acts = plan_of(&["a", "b", "c"]);
        acts.extend(answers_notes(scene, "There are two more."));
        acts
    } else {
        plan_of(&["a"])
    }
}

/// The plan has three steps, and the first one asks for a file it may not edit.
fn asks_for_a_file(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Write the plan of it.") {
        return plan_of(&["a", "b", "c"]);
    }
    vec![Act::NeedsFile("README.md", "It names the guide.")]
}

/// The plan has three steps, and the first one says that nobody can do what its check asks.
fn contests(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("Write the plan of it.") {
        return plan_of(&["a", "b", "c"]);
    }
    let contested = json!({ "criterion": "task:a:c1", "reason": "The guide lives elsewhere." });
    vec![Act::Calls("contest", contested)]
}

/// Whoever approves a plan reads that what is left may not be enough for it, by what the steps
/// that started used: one turn of $1.23 each. With nothing started nobody can tell, and an answer
/// that starts no step needs no warning.
///
/// Reached by: `crates/protocol/src/usage.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_plan_that_may_not_fit_says_so_before_it_is_approved() {
    let mut at = project(&[("grows", GROWS)], grows);
    let run = at.runs_under("grows", "$5").await;
    assert_eq!(at.asked(&run).kind, DecisionKind::Gate);
    assert_eq!(at.asked(&run).may_not_fit, None, "no step started");
    at.is_answered(&run, "build", None).await;
    assert_eq!(at.asked(&run).may_not_fit, None, "no answer starts a step");
    at.is_answered(&run, "more", Some(MORE)).await;

    // Two plans and one step are three turns, $3.69.
    let short = at.asked(&run).may_not_fit.unwrap();
    assert_eq!(
        short.line,
        "$1.31 left. At the average so far, the 2 steps that did not start may use about $2.46."
    );
    assert_eq!(short.meter.amount, "$3.69 of $5");
    assert_eq!((short.expected, short.steps), (usd("$2.46").micros(), 2));
    let hidden = serde_json::to_string(&at.asked_without_prices(&run)).unwrap();
    assert!(!hidden.contains('$'), "{hidden}");
    let hidden = short.without_prices().line;
    assert_eq!(
        hidden,
        "At the average so far, the 2 steps that did not start may use more than what is left."
    );

    let roomy = at.runs_under("grows", "$10").await;
    at.is_answered(&roomy, "build", None).await;
    at.is_answered(&roomy, "more", Some(MORE)).await;
    assert_eq!(at.asked(&roomy).may_not_fit, None);
}

/// The answer to a step that asks lets the rest of its plan go on, so its decision says the same.
///
/// Reached by: `crates/protocol/src/usage.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_task_that_waits_for_an_answer_says_that_the_rest_may_not_fit() {
    for (script, kind) in [
        (asks_for_a_file as Script, DecisionKind::OutsidePlan),
        (contests, DecisionKind::Contest),
    ] {
        let mut at = project(&[("grows", GROWS)], script);
        let run = at.runs_under("grows", "$4").await;
        at.is_answered(&run, "build", None).await;
        let asked = at.asked(&run);
        assert_eq!(asked.kind, kind);
        // The plan and the step that asks are two turns, $2.46.
        assert_eq!(
            asked.may_not_fit.unwrap().line,
            "$1.54 left. At the average so far, the 2 steps that did not start may use about $2.46."
        );
    }
}

/// The first step waits for a yes, and the second for the first. The third asks for a file it may
/// not edit, and the last waits for that one.
fn two_wait_for_a_yes(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        asked("a", &[], lets_go()),
        step("b", &["a"]),
        step("c", &[]),
        step("d", &["c"]),
    ];
    plays(scene, steps, |id| {
        (id == "c").then(|| asks_for_a_file(scene))
    })
}

/// Nobody does a step that a person left out, nor one that waited for it, so they use nothing of
/// what the run has left.
///
/// Reached by: `crates/protocol/src/usage.rs`, `crates/engine/src/left_out.rs`
#[tokio::test]
async fn a_step_left_out_is_not_among_the_ones_that_may_not_fit() {
    let mut at = project(&[("grows", GROWS)], two_wait_for_a_yes);
    let run = at.runs_under("grows", "$4").await;
    at.is_answered(&run, "build", None).await;
    let asks = question_about(&at, &run, "c");
    let may_not_fit = |at: &Project| {
        let read = at.engine.get_decision(&run, &asks).unwrap();
        read.may_not_fit.map(|short| short.line)
    };
    assert_eq!(
        may_not_fit(&at).as_deref(),
        Some("$1.54 left. At the average so far, the 3 steps that did not start may use about $3.69.")
    );
    answers(&at, &run, "a", "leave_out");
    assert_eq!(may_not_fit(&at), None, "one step is left, and it fits");
}

/// The body of the pull request says what its run cost, and none of it where the organization
/// hides prices. A plan, its proofs, three tasks and two reviews are seven turns.
///
/// Reached by: `crates/render/src/views.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_pull_request_says_what_its_run_cost() {
    let mut told = Vec::new();
    for prices in [Prices::Shown, Prices::Hidden] {
        let mut at = project(&[("webhooks", WEBHOOKS)], webhooks);
        if prices == Prices::Hidden {
            at.engine.set_active_policy(Some(OrgPolicy {
                metrics_groups_deny: vec!["economics".to_owned()],
                ..OrgPolicy::default()
            }));
        }
        at.starts_the_database();
        let run = at.runs("webhooks", Some(REQUEST)).await;
        at.is_answered(&run, "approve", None).await;
        at.is_answered(&run, "ship", None).await;
        let number = at.view(&run).pull_request.unwrap().number;
        let body = at.forge.get_pull_request(number).unwrap().body;
        let (_, section) = body.split_at(body.rfind("### ").unwrap());
        told.push(section.to_owned());
    }
    assert_eq!(
        told,
        [
            "### Cost\n\n$8.61\n\n- `claude-opus-5-6`: $7.38\n- `claude-sonnet-5-6`: $1.23\n",
            "### Usage\n\n174K tokens\n\n- `claude-opus-5-6`: 149K tokens\n\
             - `claude-sonnet-5-6`: 24.9K tokens\n",
        ]
    );
}

/// A review that fails until somebody fixes the guide, which takes no agent.
const TRIES: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  review:
    kind: agent
    permissions: read
    attempts: 2
    prompt: Review the guide.
    criteria:
      - { cmd: "test -f fixed.txt", proves: Somebody fixed it }
      - { expect: 'open("major") == 0', proves: nothing is wrong }
    on_failure: { criteria: { to: fix, max: 5 }, "*": ask }
  fix: { kind: command, standby: true, permissions: edit, scope: tree, script: "echo fixed > fixed.txt" }
"#;

/// The row of a step the run came back to says what its last visit cost, and each visit inside it
/// what that one did. None of them says it to who may not see prices.
///
/// Reached by: `crates/engine/src/thread/repeats.rs`, `crates/protocol/src/thread.rs`
#[tokio::test]
async fn each_visit_says_what_it_cost() {
    let mut at = project(&[("tries", TRIES)], reads);
    let run = at.runs("tries", None).await;
    let costs = |prices: Prices| -> Vec<(String, Option<String>)> {
        let reader = RunReader {
            prices,
            ..RunReader::default()
        };
        let thread = at.engine.run_thread(&run, &reader).unwrap();
        let cost_of = |row: &ThreadEntry| match &row.body {
            ThreadEntryBody::Step { node, cost, .. } => Some((node.to_string(), cost.clone())),
            _ => None,
        };
        thread.every_row().filter_map(cost_of).collect()
    };
    let says = |step: &str, cost: Option<&str>| (step.to_owned(), cost.map(str::to_owned));
    assert_eq!(
        costs(Prices::Shown),
        [
            says("review", Some("$2.46")),
            says("fix", None),
            says("review", Some("$1.23")),
        ],
        "the first one took both of its turns to fail"
    );
    assert_eq!(
        costs(Prices::Hidden),
        [
            says("review", None),
            says("fix", None),
            says("review", None)
        ]
    );
}

/// One step that always works and one that works when it is asked for.
const DIGS: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
inputs: { deep: { type: bool, default: false } }
nodes:
  read: { kind: agent, permissions: read, prompt: Read it., criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }] }
  dig: { kind: agent, permissions: read, after: [read], when: inputs.deep, prompt: Dig deeper., criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }] }
"#;

/// The same as `read` of [`DIGS`] in another workflow.
const READS: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  read: { kind: agent, permissions: read, prompt: Read it., criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }] }
"#;

fn reads(_: &Scene<'_>) -> Vec<Act> {
    vec![says("I read it.")]
}

impl Project {
    async fn digs(&mut self, deep: bool) -> RunId {
        self.hands.pass(60);
        let mut run = asks("digs", None);
        run.inputs.insert("deep".to_owned(), deep.to_string());
        let started = RunStartParams {
            follows: None,
            run,
            return_after_commit: false,
        };
        let run = self.starts_with(started).await;
        self.settles().await;
        run
    }

    /// The log of `of` again as the run that began `minutes` later.
    fn copies(&self, of: &RunId, minutes: u32) -> RunId {
        let mut events = self.engine.events_for_run(of).unwrap().into_iter();
        let mut first = events.next().unwrap();
        let at = Timestamp::from_millis(first.at.as_millis() + i64::from(minutes) * 60_000);
        let copy = RunId::from_parts(u64::try_from(at.as_millis()).unwrap(), minutes.into());
        (first.run, first.at) = (copy.clone(), at);
        let store = self.engine.store_arc();
        store.append(&first).unwrap();
        let rest = events.map(|event| (event.actor, event.body)).collect();
        store.append_next_batch(&copy, at, rest).unwrap();
        copy
    }

    /// When the log of `run` begins and ends.
    fn span(&self, run: &RunId) -> (Timestamp, Timestamp) {
        let events = self.engine.events_for_run(run).unwrap();
        (events.first().unwrap().at, events.last().unwrap().at)
    }
}

/// Health and `run.stats` add up the same runs in dollars and in the tokens each provider counts,
/// and only the ones that whoever asks may see. A period has the runs that began in it. The part
/// of the input that came from the cache is a part of the input, so it is never more than all.
///
/// Reached by: `crates/store/src/spend.rs`, `crates/protocol/src/usage.rs`
#[tokio::test]
async fn the_runs_of_a_project_add_up() {
    let mut at = project(&[("digs", DIGS)], reads);
    let (first, second) = (at.digs(false).await, at.digs(true).await);

    let all = at.engine.stats(|_| true).unwrap();
    let hidden = serde_json::to_string(&all.clone().without_prices()).unwrap();
    assert!(
        hidden.contains("74.7K") && !hidden.contains('$'),
        "{hidden}"
    );
    let meter = all.meter.unwrap();
    assert_eq!((all.runs, all.sessions), (2, 3));
    assert_eq!(meter.amount, "$3.69");
    assert_eq!(meter.spent.tokens, 3 * TURN_TOKENS);
    let took = |run: &RunId| {
        let (began, ended) = at.span(run);
        u64::try_from(ended.as_millis() - began.as_millis()).unwrap()
    };
    assert!(took(&first) > 0);
    assert_eq!(all.wall_ms, took(&first) + took(&second));
    let one = at.engine.stats(|run| run.run == second).unwrap();
    assert_eq!((one.runs, one.wall_ms), (1, took(&second)));
    assert_eq!(one.meter.unwrap().amount, "$2.46");

    let (second_began, _) = at.span(&second);
    let edge = Some(second_began.as_millis());
    for (since, until, cost, average, turns) in [
        (None, None, "$3.69", "$1.845", 3),
        (None, edge, "$1.23", "$1.23", 1),
        (edge, None, "$2.46", "$2.46", 2),
    ] {
        let summary = at
            .engine
            .metrics_summary_for_project_window(None, None, since, until)
            .unwrap();
        let figures = EconomicsMetrics {
            cost: usd(cost),
            tokens: turns * TURN_TOKENS,
            unpriced_tokens: 0,
            input_tokens: turns * 24_200,
            cache_read_tokens: turns * 21_000,
            avg_cost_per_run: usd(average),
        };
        assert_eq!(summary.economics, Some(figures), "{since:?} to {until:?}");
    }
}

/// Each run of `usage` and what it used, then each step with its sessions.
fn told(usage: &WorkflowUsageView) -> (Vec<&RunId>, Vec<(&str, Vec<&RunId>)>) {
    let runs = usage.runs.iter().map(|past| &past.run).collect();
    let steps = usage.steps.iter().map(|step| {
        let sessions = step.sessions.iter().map(|session| &session.run).collect();
        (step.node.as_str(), sessions)
    });
    (runs, steps.collect())
}

/// Before somebody limits a run they see what the last ones used: six runs of that workflow and six
/// sessions of each step, the newest first, among the ones they may see. A step that rarely works
/// has the sessions of older runs.
///
/// Reached by: `crates/engine/src/past_usage.rs`, `crates/protocol/src/usage.rs`
#[tokio::test]
async fn a_workflow_says_what_its_last_runs_used() {
    let mut at = project(&[("digs", DIGS), ("reads", READS)], reads);
    let mut runs = Vec::new();
    for deep in [true, true, false, false, false, false, false, false] {
        runs.push(at.digs(deep).await);
    }
    at.runs("reads", None).await;
    let newest: Vec<&RunId> = runs.iter().rev().collect();

    let usage = at.engine.workflow_usage("digs", |_| true).unwrap();
    let expected = (
        newest[..6].to_vec(),
        vec![
            ("read", newest[..6].to_vec()),
            ("dig", newest[6..].to_vec()),
        ],
    );
    assert_eq!(told(&usage), expected);
    let meters = usage.runs.iter().map(|past| past.meter.as_ref());
    let sessions = usage.steps.iter().flat_map(|step| &step.sessions);
    for meter in meters.chain(sessions.map(|session| session.meter.as_ref())) {
        let meter = meter.unwrap();
        assert_eq!((meter.amount.as_str(), &meter.bar), ("$1.23", &None));
    }
    for past in &usage.runs {
        assert_eq!(past.started_at, at.span(&past.run).0);
    }
    for session in usage.steps.iter().flat_map(|step| &step.sessions) {
        let (began, ended) = at.span(&session.run);
        assert!((began..=ended).contains(&session.started_at));
    }

    let hidden = serde_json::to_string(&usage.without_prices()).unwrap();
    assert!(
        hidden.contains("24.9K") && !hidden.contains('$'),
        "{hidden}"
    );

    let last = newest[0];
    let without = at.engine.workflow_usage("digs", |run| run.run != *last);
    let (runs, steps) = (newest[1..7].to_vec(), newest[1..7].to_vec());
    let steps = vec![("read", steps), ("dig", newest[6..].to_vec())];
    assert_eq!(told(&without.unwrap()), (runs, steps));
    let none = at.engine.workflow_usage("nobody-wrote-it", |_| true);
    assert_eq!(none.unwrap(), WorkflowUsageView::default());
}

/// Opening New run or Studio takes as long on a store of thousands of runs as on a new one: a step
/// that no recent run opened is looked for in the last 24 runs, and the ones past them are not
/// read. `--no-capture` says how long it took.
///
/// Reached by: `crates/engine/src/past_usage.rs`, `crates/store/src/sqlite.rs`
#[tokio::test]
async fn what_a_workflow_used_is_read_from_its_last_runs_alone() {
    let mut at = project(&[("digs", DIGS)], reads);
    let shallow = at.digs(false).await;
    let deep = at.digs(true).await;
    let copies: Vec<RunId> = (1..=2_000)
        .map(|minutes| {
            let of = if minutes % 50 == 0 { &deep } else { &shallow };
            at.copies(of, minutes)
        })
        .collect();

    let read = AtomicUsize::new(0);
    let began = std::time::Instant::now();
    let usage = at.engine.workflow_usage("digs", |_| {
        read.fetch_add(1, Ordering::Relaxed);
        true
    });
    println!("2,002 runs: {:?}", began.elapsed());
    let (runs, steps) = (copies.iter().rev().take(6).collect(), copies.last());
    let steps = vec![
        ("read", copies.iter().rev().take(6).collect()),
        ("dig", steps.into_iter().collect()),
    ];
    assert_eq!(told(&usage.unwrap()), (runs, steps));
    assert_eq!(read.into_inner(), 24);
}
