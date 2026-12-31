//! What a run uses, what that costs, and where it stops. Each test drives a real run whose agents
//! only count: a turn says what it used, and that is all it does. The prices are round and never
//! change, so a million tokens sent to [`HAIKU`] are a dollar and to [`OPUS`] five.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::{mpsc, Barrier};
use yunta_domain::event::{Actor, CapKind, EventBody, Failure, RunStatus, StopReason, Surface};
use yunta_domain::id::{NodePath, OptionId, RunId, Timestamp};
use yunta_domain::plan::card::PlanStepState;
use yunta_domain::prices::PriceList;
use yunta_domain::project_limit::{LimitPeriod, ProjectLimit};
use yunta_domain::spend::{
    CostSource, Measure, Prices, SpendLimit, TokenTotals, Usd, Used, WrittenLimit,
};
use yunta_engine::engine::Engine;
use yunta_engine::prices::PriceFeed;
use yunta_engine::thread::RunReader;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::methods::{
    DecisionResolveParams, GrantAmount, Refresh, RunGrantParams, RunGrantPreviewParams, RunRequest,
    RunResumeParams,
};
use yunta_protocol::thread::{RunThread, ThreadEntryBody};
use yunta_protocol::usage::{
    amount_alone, LimitOrigin, LimitReachedView, LimitRoom, ProviderPricesView, UsageView,
};
use yunta_protocol::views::{ExpectedRevision, RunView, WorkflowPlace};
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{
    BoxFuture, ModelUsage, ProviderError, ProviderRuntime, RequestUsage, Session,
    SessionFailureCause, SessionSpec, StopReason as TurnStop, TurnUsage,
};
use yunta_testkit::agent_double::{ProtocolTestMode, ProtocolTestProvider, TestProviderTrace};
use yunta_testkit::counting::{self, Asked, Does};
use yunta_testkit::plans;
use yunta_testkit::usage::request_of;
use yunta_workspace::git::HermeticGit;

/// Reached only by a broken test.
const PATIENCE: Duration = Duration::from_secs(60);

const HAIKU: &str = "claude-haiku-4-5";
const OPUS: &str = "claude-opus-5-6";
/// A model of the house, which nobody publishes a price for.
const HOUSE: &str = "house-model-2";

const MILLION: u64 = 1_000_000;

/// Three steps, one after the other, that a turn each ends.
const THREE_STEPS: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  one:
    kind: agent
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
  two:
    kind: agent
    after: [one]
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
  three:
    kind: agent
    after: [two]
    permissions: read
    prompt: Read
    criteria: [{ expect: 'open("major") == 0', proves: nothing is wrong }]
"#;

/// A step that plans three tasks apart, and one that builds them.
const PLANNED: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: Plan, outputs: { tasks: tasks } }
  build: { kind: tasks, after: [plan], plan: nodes.plan.tasks, concurrency: 3, prompt: Do it }
"#;

fn sent(tokens: u64) -> TokenTotals {
    TokenTotals {
        uncached_input: tokens,
        ..TokenTotals::default()
    }
}

fn by(model: &str, tokens: u64, reported: Option<Usd>) -> ModelUsage {
    ModelUsage {
        model: Some(model.to_owned()),
        tokens: sent(tokens),
        reported,
    }
}

fn request(model: &str, tokens: u64) -> RequestUsage {
    RequestUsage {
        model: Some(model.to_owned()),
        ..request_of(tokens)
    }
}

fn turn(models: Vec<ModelUsage>) -> TurnUsage {
    TurnUsage {
        models,
        ..TurnUsage::default()
    }
}

fn usd(text: &str) -> Usd {
    Usd::parse(text).unwrap()
}

/// The prices, with `haiku` dollars for a million tokens sent to [`HAIKU`].
fn prices(haiku: f64) -> PriceFeed {
    PriceFeed::fixed(counting::priced(&[(HAIKU, haiku), (OPUS, 5.0)]).unwrap())
}

struct Project {
    root: TempDir,
    engine: Arc<Engine>,
}

impl Project {
    /// A project whose configuration says `limits`, one line of YAML, and whose agents run `model`.
    fn new(limits: &str, model: &str) -> Self {
        let root = TempDir::new().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".yunta")).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(repo.join(format!("{name}.rs")), "pub fn x() {}\n").unwrap();
        }
        std::fs::write(repo.join(".yunta/config.yaml"), config(limits, model)).unwrap();
        let git =
            HermeticGit::new(root.path().to_path_buf(), &yunta_testkit::host::path_var()).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["add", "."],
            &["commit", "-m", "initial"],
        ] {
            git.run(&repo, args).unwrap();
        }
        let engine = Arc::new(open(&root));
        Self { root, engine }
    }

    /// The same one with the daemon that starts once the first went away.
    fn restarted(self) -> Self {
        Self {
            engine: Arc::new(open(&self.root)),
            root: self.root,
        }
    }

    fn save(&self, workflow: &str) {
        self.engine
            .workflows()
            .save(
                "work",
                &WorkflowPlace::Project,
                workflow,
                &ExpectedRevision::Absent,
            )
            .unwrap();
    }

    async fn start(&self, limit: WrittenLimit) -> RunView {
        let request = asks(limit);
        within(self.engine.start_run(&request, alice()))
            .await
            .unwrap()
    }

    /// The cap the run stopped at, with what it used, in the unit of the cap.
    fn stopped_at(&self, run: &RunId) -> Option<(CapKind, u64)> {
        let events = self.engine.events_for_run(run).unwrap();
        events.iter().rev().find_map(|event| match &event.body {
            EventBody::NodeFailed {
                failure: Failure::Cap(stop),
                ..
            } => Some((stop.cap, stop.used)),
            _ => None,
        })
    }
}

fn config(limits: &str, model: &str) -> String {
    format!(
        "version: 1\nlimits: {limits}\nagent_profiles:\n  builder: {{ provider: claude, model: {model} }}\n"
    )
}

/// The engine of a daemon that starts over the data of `root`.
fn open(root: &TempDir) -> Engine {
    let engine = Engine::open(
        root.path().join("repo"),
        root.path().join("person"),
        root.path().join("data"),
        Arc::new(InMemoryForge::new()),
        Arc::new(Timestamp::example),
        true,
        yunta_testkit::host::host_paths(root.path().join("home")),
    )
    .unwrap();
    engine.set_price_feed(prices(1.0));
    engine
}

/// Gives `engine` agents whose turns do what `plays` says.
fn agents(engine: &Engine, plays: impl Fn(&Asked<'_>) -> Does + Send + Sync + 'static) {
    engine.set_provider_factory(counting::agents(plays));
}

/// [`agents`] for [`PLANNED`], whose step `plan` has one of its own that hands in three tasks.
fn agents_of_a_plan(engine: &Engine, plays: impl Fn(&Asked<'_>) -> Does + Send + Sync + 'static) {
    struct ByStep {
        plans: ProtocolTestProvider,
        builds: Box<dyn ProviderRuntime>,
    }
    impl ProviderRuntime for ByStep {
        fn kind(&self) -> ProviderKind {
            self.builds.kind()
        }

        fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<Session, ProviderError>> {
            let step = spec.step_id.as_deref().unwrap_or_default();
            if step.starts_with("plan") {
                self.plans.open(spec)
            } else {
                self.builds.open(spec)
            }
        }
    }

    let step = |name: &str| {
        serde_json::json!({
            "id": name, "title": "Keep it", "scope": [format!("{name}.rs")],
            "unproven": "the double changes nothing",
            "criteria": [{ "cmd": "true", "proves": "it stays", "proof": [], "guard": true }],
        })
    };
    let plan = plans::filled(serde_json::json!({
        "claim": "Three apart", "steps": [step("a"), step("b"), step("c")]
    }));
    let plans = ProtocolTestMode::AutoFulfillWithPlan {
        plan: Box::new(serde_json::from_value(plan).unwrap()),
    };
    let (trace, builds) = (TestProviderTrace::new(), counting::agents(plays));
    engine.set_provider_factory(Arc::new(move |kind| {
        Box::new(ByStep {
            plans: ProtocolTestProvider::new(kind, plans.clone(), Arc::clone(&trace)),
            builds: builds(kind),
        })
    }));
}

/// Drives a run on `engine` until its agent is at work, and ends that daemon there. Answers the
/// run with what its turns used until then: the ones that ended, and the one under way.
async fn until_at_work(engine: &Engine, drive: impl Future) -> (RunId, Used, Used) {
    let (says, mut said) = mpsc::unbounded_channel();
    // The test may be gone while the turn still ends.
    engine.set_voice_sink(Arc::new(move |frame| drop(says.send(frame.run_id))));
    let stops = async {
        let run = said.recv().await.unwrap();
        let (spent, in_progress) = so_far(engine, &run);
        engine.let_go_of_the_runs().await;
        (run, spent, in_progress)
    };
    within(async { tokio::join!(drive, stops).1 }).await
}

/// What the turns of `run` used: the ones that ended, and the ones under way.
fn so_far(engine: &Engine, run: &RunId) -> (Used, Used) {
    let meter = engine.get_run(run).unwrap().usage.meter.unwrap();
    (meter.spent, meter.in_progress)
}

fn alice() -> Actor {
    Actor::person("alice", Surface::Cli)
}

fn asks(limit: WrittenLimit) -> RunRequest {
    RunRequest {
        workflow: "work".into(),
        limit,
        ..RunRequest::default()
    }
}

fn written(cost: Option<&str>, tokens: Option<&str>) -> WrittenLimit {
    WrittenLimit {
        cost: cost.map(str::to_owned),
        tokens: tokens.map(str::to_owned),
    }
}

/// Fails a test that waits for what never comes, instead of hanging it.
async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, work).await.unwrap()
}

fn spent(run: &RunView) -> Used {
    run.usage.meter.as_ref().unwrap().spent
}

/// Each model that worked, with what it used.
fn by_model(usage: &UsageView) -> Vec<(&str, Used)> {
    let models = usage.models.iter();
    models
        .map(|it| (it.model.as_deref().unwrap(), it.used))
        .collect()
}

fn used(cost: &str, tokens: u64) -> Used {
    Used {
        cost: usd(cost),
        tokens,
        unpriced_tokens: 0,
    }
}

/// The run as somebody reads it who may see `prices` or not.
fn thread(engine: &Arc<Engine>, run: &RunId, prices: Prices) -> RunThread {
    let reader = RunReader {
        may_answer: true,
        prices,
        ..RunReader::default()
    };
    engine.run_thread(run, &reader).unwrap()
}

/// What each step cost, as `thread` says it: `one $5.00`.
fn step_costs(thread: &RunThread) -> Vec<String> {
    let steps = thread.entries.iter().filter_map(|entry| match &entry.body {
        ThreadEntryBody::Step { node, cost, .. } => {
            Some(format!("{node} {}", cost.as_deref().unwrap_or("nothing")))
        }
        _ => None,
    });
    steps.collect()
}

/// What the run cost, as the last row of `thread` says it.
fn outcome_cost(thread: &RunThread) -> Option<&str> {
    thread.entries.iter().find_map(|entry| match &entry.body {
        ThreadEntryBody::Outcome { cost, .. } => cost.as_deref(),
        _ => None,
    })
}

/// Fails unless the receipt of `run`, which ended, says that it used what its own meter says:
/// `expected`, also when a turn never said all of it.
fn its_receipt_says(project: &Project, run: &RunView, expected: &str) {
    let receipt = project.engine.get_receipt(&run.id).unwrap();
    let signed = amount_alone(receipt.known_use().used(), receipt.used_at_least()).unwrap();
    let shown = run.usage.meter.as_ref().unwrap();
    assert_eq!((&*signed.amount, &*shown.amount), (expected, expected));
}

/// The limit that `run` asks how to go on past.
fn asks_about(run: &RunView) -> &LimitReachedView {
    let asked = run.decisions.iter().find(|it| it.open).unwrap();
    asked.limit_reached.as_ref().unwrap()
}

/// Fails unless `run` waits for somebody to raise a limit, and both its question and a list say
/// `says` of it.
fn asks_to_raise(project: &Project, run: &RunView, says: &str) {
    let decision = run.decisions.iter().find(|it| it.open).unwrap();
    let asked = project.engine.get_decision(&run.id, &decision.id).unwrap();
    assert_eq!(asked.question, says);
    let reached = asks_about(run);
    assert_eq!(reached.in_a_line(), says);
    let is_over = matches!(reached.room, LimitRoom::Grant { given: false, .. });
    assert!(is_over, "{reached:?}");
}

/// Answers the decision `run` waits for with `option`, and `text` beside it.
async fn answers(project: &Project, run: &RunView, option: &str, text: Option<&str>) -> RunView {
    let decision = run.decisions.iter().find(|it| it.open).unwrap();
    let reply = DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: decision.id.clone(),
        option: OptionId::parse(option).unwrap(),
        text: text.map(str::to_owned),
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        outside_plan: None,
        expected_revision: None,
    };
    within(project.engine.resolve_decision(&reply, alice()))
        .await
        .unwrap()
}

/// Three steps that use a dollar and a million tokens each stop at what the run is limited in: the
/// measure that is reached first, and nothing when there is no limit. The run says which it was.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/turn_spend.rs`, `crates/engine/src/limit_stops.rs`
#[tokio::test]
async fn a_run_stops_at_the_limit_it_reaches_first() {
    let cost = |used: &str| Some((CapKind::Cost, usd(used).micros()));
    let tokens = |millions: u64| Some((CapKind::Tokens, millions * MILLION));
    for (limits, stops_at) in [
        ("{ cost_per_run: $1.50 }", cost("$2")),
        ("{ tokens_per_run: 1.5M }", tokens(2)),
        ("{ cost_per_run: $1.50, tokens_per_run: 10M }", cost("$2")),
        ("{ cost_per_run: $10, tokens_per_run: 1.5M }", tokens(2)),
        ("{}", None),
    ] {
        let project = Project::new(limits, HAIKU);
        project.save(THREE_STEPS);
        agents(&project.engine, |_| {
            Does::Ends(turn(vec![by(HAIKU, MILLION, None)]))
        });
        let run = project.start(WrittenLimit::default()).await;
        assert_eq!(project.stopped_at(&run.id), stops_at, "{limits}");
        let (status, spends) = match stops_at {
            Some(_) => (RunStatus::Waiting, used("$2", 2 * MILLION)),
            None => (RunStatus::Finished, used("$3", 3 * MILLION)),
        };
        assert_eq!((run.status, spent(&run)), (status, spends), "{limits}");
        if let Some((cap, _)) = stops_at {
            let reached = asks_about(&run);
            let says = match cap {
                CapKind::Cost => "The run reached its limit: $2.00, over the run's limit of $1.50",
                _ => "The run reached its limit: 2.00M tokens, over the run's limit of 1.5M",
            };
            assert_eq!(reached.in_a_line(), says, "{limits}");
            assert_eq!(reached.meter, run.usage.meter, "{limits}");
            let room = LimitRoom::Grant {
                cap,
                node: None,
                given: false,
            };
            assert_eq!(reached.room, room, "{limits}");
            let read = |prices| serde_json::to_string(&thread(&project.engine, &run.id, prices));
            let (_, says) = says.split_once(": ").unwrap();
            assert!(read(Prices::Shown).unwrap().contains(says), "{limits}");
            let hidden = read(Prices::Hidden).unwrap();
            assert!(!hidden.contains('$'), "{limits}: {hidden}");
        }
    }
}

/// A limit stops what comes next. An agent that ended its turn keeps what it did, however far past
/// the limit that turn went, so nobody pays for it twice: its step is done, and the one after it
/// asks for room. One that left its work undone asks too, because it needs another turn.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/budget.rs`
#[tokio::test]
async fn an_agent_that_ended_its_turn_past_a_limit_keeps_its_work() {
    let judged = "criteria: [{ expect: 'open(\"major\") == 0', proves: nothing is wrong }]";
    let undone = THREE_STEPS.replacen(judged, "outputs: { summary: text }", 1);
    let short = THREE_STEPS.replace("after: [one]", "after: [one]\n    max_cost: $0.60");
    let says_it_as_it_ends: fn() -> Does = || Does::Ends(turn(vec![by(HAIKU, MILLION, None)]));
    let ends_before_the_cut: fn() -> Does = || Does::EndsWith(request(HAIKU, MILLION));
    for (limits, workflow, asks) in [
        ("{ cost_per_run: $2.50 }", THREE_STEPS, None),
        ("{}", &*short, None),
        (
            "{ cost_per_run: $0.50 }",
            THREE_STEPS,
            Some(("two", CapKind::Cost)),
        ),
        (
            "{ cost_per_run: $0.50 }",
            &*undone,
            Some(("one", CapKind::Cost)),
        ),
        (
            "{ cost_per_session: $0.50 }",
            &*undone,
            Some(("one", CapKind::SessionCost)),
        ),
    ] {
        for plays in [says_it_as_it_ends, ends_before_the_cut] {
            let project = Project::new(limits, HAIKU);
            project.save(workflow);
            agents(&project.engine, move |_| plays());
            let run = project.start(WrittenLimit::default()).await;
            let open = run.decisions.iter().find(|decision| decision.open);
            let asked = open.map(|it| match &it.limit_reached.as_ref().unwrap().room {
                LimitRoom::Grant { cap, .. } => (it.node.as_str(), *cap),
                room => panic!("{limits}: {room:?}"),
            });
            assert_eq!(asked, asks, "{limits}\n{workflow}");
            let turns = if asks.is_some() { 1 } else { 3 };
            let all = used(&format!("${turns}"), turns * MILLION);
            assert_eq!(spent(&run), all, "{limits}\n{workflow}");
        }
    }
}

/// The engine cuts a turn by what its CLI said so far, and the CLI counts all of it as it ends.
/// That count is the one the run stops at and asks about, so the grant offered for it is enough to
/// go on. When it is under the limit nobody is asked, and the same session goes on.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/grants.rs`
#[tokio::test]
async fn a_turn_cut_at_a_limit_stops_at_all_that_its_cli_counted() {
    let of_the_step = THREE_STEPS.replacen("kind: agent", "kind: agent\n    max_cost: $1", 1);
    let says_an_error = || {
        TurnStop::Failed(SessionFailureCause::ProtocolError {
            message: String::new(),
        })
    };
    let interrupted = || TurnStop::Interrupted;
    for (limits, workflow, cap, over) in [
        (
            "{ cost_per_run: $1 }",
            THREE_STEPS,
            CapKind::Cost,
            "The run reached its limit: $3.00, over the run's limit of $1",
        ),
        (
            "{}",
            &*of_the_step,
            CapKind::SessionCost,
            "one reached its limit: $3.00, over its limit of $1 for one session",
        ),
    ] {
        for stop in [says_an_error as fn() -> TurnStop, interrupted] {
            for (counts, asks) in [("$3", true), ("$0.90", false)] {
                let project = Project::new(limits, HAIKU);
                project.save(workflow);
                let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
                let heard = Arc::clone(&prompts);
                agents(&project.engine, move |asked| {
                    let mut heard = heard.lock().unwrap();
                    heard.push(asked.prompt.to_owned());
                    if heard.len() > 1 {
                        return Does::Ends(turn(vec![by(HAIKU, 10, Some(usd("$0.01")))]));
                    }
                    Does::IsCountedOnceCut {
                        heard: request(HAIKU, 1_200_000),
                        stop: stop(),
                        whole: turn(vec![by(HAIKU, 1_200_000, Some(usd(counts)))]),
                    }
                });
                let run = project.start(WrittenLimit::default()).await;
                if !asks {
                    assert_eq!(run.status, RunStatus::Finished, "{limits}: {run:#?}");
                    assert_eq!(spent(&run).cost, usd("$0.93"), "{limits}");
                    let prompts = prompts.lock().unwrap();
                    assert!(prompts[1].contains("Go on from where it stopped"));
                    assert_eq!((prompts.len(), run.sessions.len()), (4, 3), "{limits}");
                    continue;
                }
                assert_eq!(
                    project.stopped_at(&run.id),
                    Some((cap, usd(counts).micros()))
                );
                asks_to_raise(&project, &run, over);
                let run = answers(&project, &run, "grant", None).await;
                assert_eq!(run.status, RunStatus::Finished, "{limits}: {run:#?}");
            }
        }
    }
}

/// Sessions that work side by side stop together once the first one passes the run's limit, and each
/// CLI counts its whole turn as it ends. The run asks about what all of them used and not about
/// what the first one knew, so the grant offered for it is enough to go on.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/budget.rs`
#[tokio::test]
async fn sessions_cut_together_stop_at_what_all_of_them_used() {
    let reviewed = THREE_STEPS.replacen("read", "read\n    roles: [builder, second, third]", 1);
    for (workflow, step) in [(&*reviewed, "one"), (PLANNED, "build")] {
        let project = Project::new("{ cost_per_run: $1 }", HAIKU);
        let file = project.root.path().join("repo/.yunta/config.yaml");
        let mut agent_profiles = std::fs::read_to_string(&file).unwrap();
        for name in ["second", "third"] {
            agent_profiles += &format!("  {name}: {{ provider: claude, model: {OPUS} }}\n");
        }
        std::fs::write(&file, agent_profiles).unwrap();
        project.save(workflow);
        let (started, all) = (AtomicUsize::new(0), Arc::new(Barrier::new(3)));
        agents_of_a_plan(&project.engine, move |_| {
            let (heard, whole) = match started.fetch_add(1, Ordering::SeqCst) {
                0 => (1_200_000, "$1.50"),
                1 | 2 => (10, "$1"),
                _ => return Does::Ends(turn(vec![by(HAIKU, 10, Some(usd("$0.01")))])),
            };
            let cut = Does::IsCountedOnceCut {
                heard: request(HAIKU, heard),
                stop: TurnStop::Interrupted,
                whole: turn(vec![by(HAIKU, heard, Some(usd(whole)))]),
            };
            Does::Together(Arc::clone(&all), Box::new(cut))
        });
        let run = project.start(WrittenLimit::default()).await;
        // The turn that wrote the plan cost less than a cent.
        let (cap, used) = project.stopped_at(&run.id).unwrap();
        let used = Usd::from_micros(used).reading();
        assert_eq!((cap, &*used), (CapKind::Cost, "$3.50"), "{step}: {run:#?}");
        let says = "The run reached its limit: $3.50, over the run's limit of $1";
        asks_to_raise(&project, &run, says);
        let run = answers(&project, &run, "grant", None).await;
        assert_eq!(run.status, RunStatus::Finished, "{step}: {run:#?}");
    }
}

/// A daemon that goes away leaves a turn that never says what it used, so the run is charged with
/// all that turn set aside. What a list says of the limit counts it as the question does, and
/// nobody reads that there was room.
///
/// Reached by: `crates/engine/src/limit_stops.rs`, `crates/engine/src/exec_loop/budget.rs`, `crates/domain/src/fold.rs`, `crates/domain/src/document.rs`
#[tokio::test]
async fn a_run_is_charged_with_what_a_lost_turn_set_aside() {
    let project = Project::new("{ cost_per_run: $2, cost_per_session: $1.50 }", HAIKU);
    project.save(THREE_STEPS);
    agents(&project.engine, |_| {
        Does::IsAtWork(request(HAIKU, MILLION / 2))
    });
    let request = asks(WrittenLimit::default());
    let start = project.engine.start_run(&request, alice());
    let (run, _, in_progress) = until_at_work(&project.engine, start).await;
    assert_eq!(in_progress.cost, usd("$0.50"));

    let project = project.restarted();
    agents(&project.engine, |_| {
        Does::Ends(turn(vec![by(HAIKU, 600_000, None)]))
    });
    let goes_on = project.engine.resume_interrupted_run(&run, Actor::engine());
    within(goes_on).await.unwrap();
    let run = project.engine.get_run(&run).unwrap();
    let stopped = project.stopped_at(&run.id);
    assert_eq!(stopped, Some((CapKind::Cost, usd("$2.10").micros())));
    let says = "The run reached its limit: $2.10, over the run's limit of $2";
    asks_to_raise(&project, &run, says);
    let run = answers(&project, &run, "grant", None).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    its_receipt_says(&project, &run, "at least $2.30");
}

/// What each turn used counts for its project as the turn ends, once. A project that reaches its
/// day or its month stops its runs before their next turn, and the run says that it was the
/// project, so nobody raises a limit of the run that would change nothing.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/limit_stops.rs`
#[tokio::test]
async fn a_run_stops_when_its_project_reaches_a_limit() {
    let tomorrow = Timestamp::from_millis(Timestamp::example().as_millis() + 1);
    for (period, limit, says) in [
        (
            LimitPeriod::Day,
            SpendLimit::only(Measure::Cost, usd("$1.80").micros()),
            "The project reached its daily limit: $2.00, over the project's limit of $1.80 a day",
        ),
        (
            LimitPeriod::Month,
            SpendLimit::only(Measure::Tokens, 2 * MILLION),
            "The project reached its monthly limit: 2.00M tokens, at the project's limit of 2M a month",
        ),
    ] {
        let project = Project::new("{}", HAIKU);
        project.save(THREE_STEPS);
        agents(&project.engine, |_| {
            Does::Ends(turn(vec![by(HAIKU, MILLION, None)]))
        });
        let of_project = Arc::new(std::sync::Mutex::new(Used::default()));
        let recorded = Arc::clone(&of_project);
        project.engine.set_spend_hook(Arc::new(move |_, turn| {
            let mut sum = recorded.lock().unwrap();
            *sum = sum.plus(turn);
            Ok(())
        }));
        let sum = Arc::clone(&of_project);
        project.engine.set_spend_limit_hook(Arc::new(move |_| {
            let used = *sum.lock().unwrap();
            Ok(ProjectLimit::reached(period, used, limit, tomorrow))
        }));

        let run = project.start(WrittenLimit::default()).await;
        assert_eq!(run.status, RunStatus::Stopped, "{period:?}");
        assert_eq!(*of_project.lock().unwrap(), used("$2", 2 * MILLION));
        assert_eq!(spent(&run), used("$2", 2 * MILLION));
        assert_eq!(
            run.stop_reason,
            ProjectLimit::reached(period, spent(&run), limit, tomorrow).map(StopReason::ProjectLimit)
        );
        let reached = run.limit_reached.unwrap();
        assert_eq!(reached.in_a_line(), says);
        let starts_at = tomorrow;
        assert_eq!(reached.room, LimitRoom::NextPeriod { starts_at });
    }
}

/// The limit of a run is the tighter of the configuration and the workflow, but for what the
/// person says of this run. A start says it before, and what is configured later leaves it be.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/protocol/src/usage.rs`
#[tokio::test]
async fn a_run_keeps_the_limit_it_starts_with() {
    let project = Project::new("{ cost_per_run: $1.50 }", HAIKU);
    project.save(&THREE_STEPS.replace("version: 1\n", "version: 1\nmax_cost: $2.50\n"));
    agents(&project.engine, |_| {
        Does::Ends(turn(vec![by(HAIKU, MILLION, None)]))
    });
    let of = |cost: Option<&str>, tokens: Option<u64>| SpendLimit {
        cost: cost.map(usd),
        tokens,
    };
    use LimitOrigin::{Configuration, Person};
    for (person, limit, from, uses) in [
        (
            written(None, None),
            of(Some("$1.50"), None),
            vec![(Measure::Cost, Configuration)],
            "$2",
        ),
        (
            written(Some("$2.50"), Some("9M")),
            of(Some("$2.50"), Some(9 * MILLION)),
            vec![(Measure::Cost, Person), (Measure::Tokens, Person)],
            "$3",
        ),
        (
            written(Some("none"), None),
            SpendLimit::NONE,
            vec![(Measure::Cost, Person)],
            "$3",
        ),
    ] {
        let plan = project.engine.preflight(&asks(person.clone())).unwrap();
        assert_eq!(plan.issues, [], "{person:?}");
        assert_eq!(
            (plan.execution.limit, plan.execution.limit_from),
            (limit, from.into_iter().collect()),
            "{person:?}"
        );
        let run = project.start(person.clone()).await;
        assert_eq!(spent(&run).cost, usd(uses), "{person:?}");
        assert_eq!(run.usage.meter.unwrap().limit, limit, "{person:?}");

        let file = project.root.path().join("repo/.yunta/config.yaml");
        let before = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, config("{ cost_per_run: $90 }", HAIKU)).unwrap();
        let later = project.engine.get_run(&run.id).unwrap();
        assert_eq!(later.usage.meter.unwrap().limit, limit, "{person:?}");
        std::fs::write(&file, before).unwrap();
    }
}

/// A run with a limit and sessions with none does not take its tasks one by one: the three wait
/// for each other to start, so a run that started one at a time would never end.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn tasks_run_together_under_a_limit_of_the_run_alone() {
    let project = Project::new("{ cost_per_run: $100, tokens_per_run: 100M }", HAIKU);
    project.save(PLANNED);
    let all = Arc::new(Barrier::new(3));
    agents_of_a_plan(&project.engine, move |_| {
        let ends = Does::Ends(turn(vec![by(HAIKU, 10, None)]));
        Does::Together(Arc::clone(&all), Box::new(ends))
    });
    let run = project.start(WrittenLimit::default()).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let passed = run
        .tasks
        .iter()
        .filter(|task| task.state == PlanStepState::Done);
    assert_eq!(passed.count(), 3, "{:?}", run.tasks);
}

/// A run keeps a part of its limit for the steps after its tasks, so a task stops before the whole
/// limit is used. Whoever raises it reads both, and each amount they are offered is enough for the
/// task to start and for the step after it to have its part.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/grants.rs`, `crates/engine/src/limit_stops.rs`, `crates/domain/src/grant.rs`, `crates/domain/src/event.rs`
#[tokio::test]
async fn a_task_goes_on_with_a_grant_that_leaves_what_the_run_keeps() {
    let limits = "{ cost_per_run: $12, cost_per_session: $5, downstream_cost: $4 }";
    let project = Project::new(limits, HAIKU);
    let judged = "criteria: [{ expect: 'open(\"major\") == 0', proves: nothing is wrong }]";
    project.save(&format!(
        "{PLANNED}  review: {{ kind: agent, after: [build], permissions: read, prompt: Read, {judged} }}\n"
    ));
    agents_of_a_plan(&project.engine, |_| {
        Does::Ends(turn(vec![by(HAIKU, MILLION, Some(usd("$4.10")))]))
    });
    let run = project.start(WrittenLimit::default()).await;
    let says = "The run reached its limit: $8.20 used of the run's $12, which keeps $4 for after \
                the plan, and the next session sets aside $5";
    asks_to_raise(&project, &run, says);
    let decision = run.decisions.iter().find(|it| it.open).unwrap();
    let asked = project.engine.get_decision(&run.id, &decision.id).unwrap();
    let grant = asked.menu.iter().find_map(|entry| entry.grant.as_ref());
    let choices = grant.unwrap().choices.iter();
    let lines: Vec<_> = choices.map(|choice| choice.line.as_str()).collect();
    assert_eq!(
        lines,
        [
            "New limit $18, $5.80 left for the plan",
            "New limit $22, $9.80 left for the plan",
            "New limit $37, $24.80 left for the plan",
        ]
    );
    let run = answers(&project, &run, "grant", None).await;
    let cost = run.usage.meter.as_ref().unwrap().amount.as_str();
    assert_eq!((run.status, cost), (RunStatus::Finished, "$16.40"));
}

/// A session that costs more than its step lets it stops there, with the run far from its own
/// limit. What a person is asked and what they would see before granting are one proposal, and once
/// they grant it the step starts again with a new session, which has all of the new limit.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/grants.rs`, `crates/domain/src/grant.rs`, `crates/engine/src/limit_stops.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_step_over_the_cost_of_its_session_goes_on_once_somebody_grants_it() {
    let project = Project::new("{ cost_per_run: $50 }", HAIKU);
    project.save(&THREE_STEPS.replace("after: [one]", "after: [one]\n    max_cost: $0.60"));
    let tries = AtomicUsize::new(0);
    agents(&project.engine, move |asked| {
        let step = asked.spec.step_id.as_deref().unwrap_or_default();
        if step.starts_with("two") && tries.fetch_add(1, Ordering::SeqCst) == 0 {
            return Does::IsAtWork(request(HAIKU, MILLION));
        }
        Does::Ends(turn(vec![by(HAIKU, MILLION, None)]))
    });
    let run = project.start(WrittenLimit::default()).await;
    assert_eq!(
        project.stopped_at(&run.id),
        Some((CapKind::SessionCost, usd("$1").micros()))
    );
    let decision = run.decisions.iter().find(|it| it.open).unwrap();
    let asked = project.engine.get_decision(&run.id, &decision.id).unwrap();
    let says = "two reached its limit: $1.00, over its limit of $0.60 for one session";
    assert_eq!(asked.question, says);
    let reached = asks_about(&run);
    assert_eq!(
        reached.in_a_line(),
        says,
        "a list says it as the decision does"
    );
    // A turn that was cut never said all it used.
    let metered = "at least $1.00 of $0.60";
    assert_eq!(reached.meter.as_ref().unwrap().amount, metered);
    let grant = asked.menu.iter().find(|it| it.option.as_str() == "grant");
    let proposed = grant.unwrap().grant.clone().unwrap();
    let two = NodePath::parse("two").unwrap();
    assert_eq!(proposed.node, Some(two.clone()));
    assert_eq!(proposed.now.as_ref().unwrap().amount, metered);
    let mut choices = proposed.choices.iter();
    let taps = choices.find(|choice| choice.amount == proposed.amount);
    let leaves = taps.map(|choice| (choice.line.as_str(), choice.then.as_ref()));
    assert_eq!(leaves, Some(("New limit $1.10", None)));
    let room = LimitRoom::Grant {
        cap: proposed.cap,
        node: proposed.node.clone(),
        given: false,
    };
    assert_eq!(reached.room, room);
    let previewed = project
        .engine
        .preview_grant(
            &RunGrantPreviewParams {
                run_id: run.id.clone(),
                cap: CapKind::SessionCost,
                node: proposed.node.clone(),
                text: None,
            },
            Prices::Shown,
        )
        .unwrap();
    assert_eq!(previewed, proposed);

    let run = answers(&project, &run, "grant", Some(&proposed.amount)).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        spent(&run),
        used("$4", 4 * MILLION),
        "the first try counts too"
    );
    let tried = run.sessions.iter().filter(|session| session.node == two);
    let each = tried.map(|session| {
        let accounting = session.accounting.as_ref().unwrap();
        accounting.meter.as_ref().unwrap().amount.clone()
    });
    assert_eq!(each.collect::<Vec<_>>(), ["at least $1.00", "$1.00"]);
    its_receipt_says(&project, &run, "at least $4.00");
}

/// A run that stopped at its limit says so until it goes on, and where it stands once somebody
/// grants it more. Who resumes it raises it in the same step, in the measure it is limited in. A
/// refused one records nothing.
///
/// Reached by: `crates/engine/src/grants.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/limit_stops.rs`
#[tokio::test]
async fn a_resume_raises_the_limit_its_run_has() {
    let project = Project::new("{ cost_per_run: $1.50 }", HAIKU);
    project.save(THREE_STEPS);
    agents(&project.engine, |_| {
        Does::Ends(turn(vec![by(HAIKU, MILLION, None)]))
    });
    let run = project.start(WrittenLimit::default()).await;
    let stopped = answers(&project, &run, "stop", None).await;
    assert_eq!(stopped.status, RunStatus::Stopped);

    let resume = |cap: Measure, amount: &str| RunResumeParams {
        run_id: run.id.clone(),
        grant: Some(GrantAmount {
            cap,
            amount: amount.to_owned(),
        }),
        agent_profile_override: None,
        model: None,
    };
    for (refused, rule) in [
        (resume(Measure::Tokens, "9M"), "grant_no_limit"),
        (resume(Measure::Cost, "lots"), "grant_amount"),
    ] {
        let said = project.engine.resume_run(&refused, alice()).await;
        assert_eq!(said.unwrap_err().rule.as_deref(), Some(rule));
    }
    let now = project.engine.get_run(&run.id).unwrap();
    assert_eq!(now.revision, stopped.revision);
    let reached = now.limit_reached.unwrap();
    let room = |given| LimitRoom::Grant {
        cap: CapKind::Cost,
        node: None,
        given,
    };
    assert_eq!(
        (reached.in_a_line().as_str(), reached.room),
        (
            "The run reached its limit: $2.00, over the run's limit of $1.50",
            room(false)
        )
    );
    let granted = project.engine.grant_run(
        &RunGrantParams {
            run_id: run.id.clone(),
            cap: CapKind::Cost,
            amount: "$1".to_owned(),
            node: None,
        },
        alice(),
        Prices::Shown,
    );
    let reached = granted.unwrap().run.limit_reached.unwrap();
    assert_eq!(
        (reached.says.as_str(), reached.room),
        ("$2.00 used of the run's $2.50", room(true)),
        "it stops nobody again"
    );

    let more = resume(Measure::Cost, "$8");
    let run = within(project.engine.resume_run(&more, alice()))
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let of_cost = |cost: &str| SpendLimit::only(Measure::Cost, usd(cost).micros());
    assert_eq!(run.usage.meter.unwrap().limit, of_cost("$10.50"));
    assert_eq!(run.usage.granted, of_cost("$9"));
}

/// What a run cost stays what it was when a price changes, for the daemon that ran it and for the
/// next one. A run that starts after pays the new price.
///
/// Reached by: `crates/engine/src/prices.rs`, `crates/engine/src/turn_spend.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_price_that_changes_leaves_an_old_run_as_it_was() {
    let project = Project::new("{}", HAIKU);
    project.save(THREE_STEPS);
    agents(&project.engine, |_| {
        Does::Ends(turn(vec![by(HAIKU, MILLION, None)]))
    });
    let old = project.start(WrittenLimit::default()).await;
    assert_eq!(spent(&old), used("$3", 3 * MILLION));

    project.engine.set_price_feed(prices(2.0));
    let new = project.start(WrittenLimit::default()).await;
    assert_eq!(spent(&new), used("$6", 3 * MILLION));
    let next_daemon = open(&project.root);
    next_daemon.set_price_feed(prices(3.0));
    for engine in [&project.engine, &next_daemon] {
        assert_eq!(engine.get_run(&old.id).unwrap().usage, old.usage);
    }
}

/// A CLI that goes on with a conversation counts all of it again, and the run pays each part once:
/// the turn that ended, the one the end of the daemon cut, and what came once the next one went on.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/budget.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn a_conversation_that_goes_on_pays_only_for_its_second_part() {
    let project = Project::new("{}", HAIKU);
    project.save(
        r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  note: { kind: agent, prompt: Write it, outputs: { note: text } }
"#,
    );
    // The conversation costs $1.50 with its first turn, and $4 and four million tokens in all. Its
    // step has no note after a turn, so the engine asks again.
    let plays = |asked: &Asked<'_>| {
        let first = by(HAIKU, MILLION, Some(usd("$1.50")));
        match (asked.spec.resume_handle.is_some(), asked.turn) {
            (false, 1) => Does::Ends(turn(vec![first])),
            // What a driver does with a CLI that counts the whole conversation.
            (true, 1) => {
                let counted = asked.spec.already_counted.iter();
                let (tokens, cost) = counted.fold((0, Usd::ZERO), |(tokens, cost), known| {
                    assert_eq!(known.model.as_deref(), Some(HAIKU));
                    let cost = cost.saturating_add(known.reported.unwrap());
                    (tokens + known.tokens.total(), cost)
                });
                let rest = usd("$4").saturating_sub(cost);
                Does::Ends(turn(vec![by(HAIKU, 4 * MILLION - tokens, Some(rest))]))
            }
            (resumed, _) => {
                let tokens = if resumed { 0 } else { MILLION / 2 };
                Does::IsAtWork(request(HAIKU, tokens))
            }
        }
    };
    agents(&project.engine, plays);
    let request = asks(WrittenLimit::default());
    let start = project.engine.start_run(&request, alice());
    let (run, spent, in_progress) = until_at_work(&project.engine, start).await;
    assert_eq!(
        (spent, in_progress),
        (used("$1.50", MILLION), used("$0.50", MILLION / 2))
    );
    let thread = thread(&project.engine, &run, Prices::Shown);
    assert_eq!(step_costs(&thread), ["note $2.00"]);

    let next_daemon = open(&project.root);
    assert_eq!(so_far(&next_daemon, &run), (spent, in_progress));
    agents(&next_daemon, plays);
    let goes_on = next_daemon.resume_interrupted_run(&run, Actor::engine());
    let (_, spent, in_progress) = until_at_work(&next_daemon, goes_on).await;
    assert_eq!(
        (spent, in_progress),
        (used("$4", 4 * MILLION), Used::default())
    );
}

/// What a subagent used shows under its own model and at its own price, in the step whose agent
/// sent it.
///
/// Reached by: `crates/engine/src/turn_spend.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_subagent_is_charged_under_its_own_model() {
    let project = Project::new("{}", OPUS);
    project.save(THREE_STEPS);
    agents(&project.engine, |_| {
        let agent = by(OPUS, MILLION, None);
        Does::Ends(turn(vec![agent, by(HAIKU, 2 * MILLION, None)]))
    });
    let run = project.start(WrittenLimit::default()).await;
    assert_eq!(
        by_model(&run.usage),
        [
            (OPUS, used("$15", 3 * MILLION)),
            (HAIKU, used("$6", 6 * MILLION))
        ]
    );
    let steps = run.usage.steps.iter();
    let steps: Vec<_> = steps.map(|it| (it.node.as_str(), it.used)).collect();
    let each = used("$7", 3 * MILLION);
    assert_eq!(steps, [("one", each), ("three", each), ("two", each)]);
}

/// A model nobody has a price for costs no dollars, so a limit in dollars does not stop it. The
/// start says so before, and a limit in tokens holds as for any other.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/exec_loop/budget.rs`
#[tokio::test]
async fn a_model_with_no_price_is_limited_by_its_tokens_alone() {
    let unpriced = |tokens: u64| Used {
        unpriced_tokens: tokens,
        ..used("$0", tokens)
    };
    for (limits, warns, stops_at) in [
        ("{ cost_per_run: $0.10 }", true, None),
        (
            "{ cost_per_run: $0.10, tokens_per_run: 1.5M }",
            true,
            Some((CapKind::Tokens, 2 * MILLION)),
        ),
        ("{ tokens_per_run: 9M }", false, None),
    ] {
        let project = Project::new(limits, HOUSE);
        project.save(THREE_STEPS);
        agents(&project.engine, |_| {
            Does::Ends(turn(vec![by(HOUSE, MILLION, None)]))
        });
        let plan = project.engine.preflight(&asks(WrittenLimit::default()));
        let warnings = plan.unwrap().warnings;
        let said = warnings.iter().any(|it| it.contains("has no price"));
        assert_eq!(said, warns, "{limits}: {warnings:?}");

        let run = project.start(WrittenLimit::default()).await;
        assert_eq!(project.stopped_at(&run.id), stops_at, "{limits}");
        let tokens = stops_at.map_or(3 * MILLION, |(_, used)| used);
        assert_eq!(spent(&run), unpriced(tokens), "{limits}");
    }
}

/// The thread says what each step cost and what the run did: in tokens where a model has no price,
/// and nothing for a step that used nothing. Who may not see prices reads the same thread with no
/// cost in it, whoever read it first.
///
/// Reached by: `crates/engine/src/thread.rs`, `crates/protocol/src/usage.rs`
#[tokio::test]
async fn a_thread_says_what_each_step_and_the_run_cost() {
    let project = Project::new("{}", OPUS);
    project.save(THREE_STEPS);
    agents(&project.engine, |asked| {
        Does::Ends(turn(match asked.spec.step_id.as_deref() {
            Some(step) if step.starts_with("one") => vec![by(OPUS, MILLION, None)],
            Some(step) if step.starts_with("two") => vec![by(HOUSE, 4_100_000, None)],
            _ => Vec::new(),
        }))
    });
    let run = project.start(WrittenLimit::default()).await;
    let shown = thread(&project.engine, &run.id, Prices::Shown);
    assert_eq!(
        step_costs(&shown),
        ["one $5.00", "two 4.10M tokens, no price", "three nothing"]
    );
    assert_eq!(
        outcome_cost(&shown),
        Some("$5.00 and 4.10M tokens with no price")
    );

    let hidden = thread(&project.engine, &run.id, Prices::Hidden);
    assert_eq!(
        step_costs(&hidden),
        ["one nothing", "two nothing", "three nothing"]
    );
    assert_eq!(outcome_cost(&hidden), None);
    let without_costs = |thread: &RunThread| {
        let mut read = serde_json::to_value(thread).unwrap();
        for entry in read["entries"].as_array_mut().unwrap() {
            entry["body"].as_object_mut().unwrap().remove("cost");
        }
        read
    };
    assert_eq!(without_costs(&hidden), without_costs(&shown));
}

/// Each row of `prices`: the provider, the model with the context it holds over, what a million
/// tokens sent cost, and who says so.
fn rows(prices: &ProviderPricesView) -> Vec<(&str, String, Option<String>, CostSource)> {
    let rows = prices.models.iter().map(|row| {
        let over = row.over_context.map(|tokens| format!(" over {tokens}"));
        let name = format!("{}{}", row.model_name, over.unwrap_or_default());
        let rate = row.rate.map(|rate| rate.input.write());
        (row.provider_name.as_str(), name, rate, row.source)
    });
    rows.collect()
}

/// The models a project runs are listed with what each costs and who says so: the CLI that says
/// what its turns cost, the published list, or the person who set a rate. A model nobody prices is
/// there too, so whoever reads knows to set one. Another project's runs add nothing.
///
/// Reached by: `crates/engine/src/model_prices.rs`, `crates/engine/src/prices.rs`, `crates/domain/src/prices.rs`
#[tokio::test]
async fn the_prices_of_a_project_are_of_the_models_it_runs() {
    use CostSource::{Published, Reported, Unpriced, Yours};
    /// Which the list prices higher over 200K.
    const SOL: &str = "gpt-6.2-sol";

    let project = Project::new("{}", OPUS);
    let config = project.root.path().join("repo/.yunta/config.yaml");
    let agent_profiles = format!(
        "version: 1\nagent_profiles:\n  builder: {{ provider: claude, model: {OPUS} }}\n  reviewer: {{ provider: codex, model: {SOL} }}\n"
    );
    std::fs::write(config, agent_profiles).unwrap();
    let list = serde_json::json!({
        OPUS: { "litellm_provider": "anthropic", "mode": "chat",
            "input_cost_per_token": 5e-6, "output_cost_per_token": 25e-6 },
        SOL: { "litellm_provider": "openai", "mode": "chat",
            "input_cost_per_token": 2e-6, "output_cost_per_token": 10e-6,
            "input_cost_per_token_above_200k_tokens": 4e-6,
            "output_cost_per_token_above_200k_tokens": 15e-6 },
    });
    let list = PriceList::read(list.to_string().as_bytes()).unwrap();
    project.engine.set_price_feed(PriceFeed::fixed(list));
    async fn prices(engine: &Engine, refresh: Refresh, counts: bool) -> ProviderPricesView {
        let read = engine.provider_prices(refresh, false, |_| counts);
        within(read).await.unwrap()
    }
    let dollars = |amount: &str| Some(amount.to_owned());
    let opus = (
        "Claude Code",
        "Opus 5.6".to_owned(),
        dollars("$5"),
        Reported,
    );
    let sol = |over: &str, rate| {
        (
            "Codex",
            format!("GPT 6.2 Sol{over}"),
            dollars(rate),
            Published,
        )
    };
    let sol = [sol("", "$2"), sol(" over 200000", "$4")];
    let of_agent_profiles = [vec![opus.clone()], sol.to_vec()].concat();
    let before = prices(&project.engine, Refresh::Never, true).await;
    assert_eq!(rows(&before), of_agent_profiles);

    project.save(THREE_STEPS);
    agents(&project.engine, |_| {
        Does::Ends(turn(vec![
            by(OPUS, MILLION, None),
            by(HOUSE, MILLION, None),
        ]))
    });
    project.start(WrittenLimit::default()).await;
    let house = ("Claude Code", "House Model 2".to_owned(), None, Unpriced);
    let with_house = [vec![house.clone(), opus], sol.to_vec()].concat();
    let used = prices(&project.engine, Refresh::Never, true).await;
    assert_eq!(rows(&used), with_house);
    assert_eq!(prices(&project.engine, Refresh::Never, false).await, before);

    let hidden = used.without_prices();
    assert!(hidden.models.iter().all(|row| row.rate.is_none()));

    let person = project.root.path().join("person");
    std::fs::create_dir_all(&person).unwrap();
    let own = "version: 1\nprices: { source: off, models: { opus: { input: 3, output: 9 } } }\n";
    std::fs::write(person.join("config.yaml"), own).unwrap();
    let engine = open(&project.root);
    let own = prices(&engine, Refresh::Now, false).await;
    let opus = ("Claude Code", "Opus 5.6".to_owned(), dollars("$3"), Yours);
    assert_eq!(rows(&own).first(), Some(&opus));
    assert!(!own.updates, "the person wants no connection");
    assert_eq!((own.updated_at, own.problem), (None, None));
}
