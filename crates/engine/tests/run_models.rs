//! The models of a run, as the person who starts it and watches it sees them: the version it
//! keeps, what a pick covers, who takes over when a model cannot go on, and another model for a
//! run that stopped. The tables a pick is read by are proven beside `model_picks`.
//!
//! Every engine here is given its providers' lists, so no test asks a CLI for one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use tempfile::TempDir;
use tokio::sync::Notify;
use yunta_domain::config::AgentProfileIcon::{Fox, Owl};
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{
    Actor, DecisionKind, Event, EventBody, Failure, RunStatus, SessionFailureCause as LoggedCause,
    Surface,
};
use yunta_domain::id::{AgentName, OptionId, ProviderId, RunId, SessionId, Timestamp, WorkerId};
use yunta_domain::model::{models, ExactModel, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_domain::relay::conversations;
use yunta_domain::session_model::{ModelSaid, RelayCause, StandInView};
use yunta_domain::spend::{Cost, ModelSpend, TokenTotals, Used};
use yunta_engine::engine::{Clock, Engine};
use yunta_engine::projection::project_run_view;
use yunta_engine::tools::SessionGate;
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionResolveParams, PreflightMode, Refresh, RunRequest, RunResumeParams,
    SessionMessageParams, WorkerAppendEventsParams, WorkerClaimParams,
};
use yunta_protocol::views::{
    DecisionView, Distinct, ExecutionFallback, PreflightIssueKind, PreflightReport, RunView,
    SeatView, SessionView, StoppedSessionView,
};
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{
    ModelReport, PermissionDecision, SessionEnd, SessionEvent, SessionFailureCause, StopReason,
    ToolDetails, ToolPhase, TurnUsage,
};
use yunta_store::traits::EventStore;
use yunta_testkit::agent_double::{
    says_model, ProtocolTestMode, ProtocolTestProvider, SaidInTurn, TestProviderTrace, TurnWork,
};
use yunta_testkit::plans;
use yunta_testkit::usage::{request_of, turn_of};

#[path = "run_models/roles.rs"]
mod roles;

const AGENT_PROFILES: &str = "version: 1
agent_profiles:
  builder: { provider: claude, model: opus, effort: high }
  plain: { provider: claude }
  backed: { provider: claude, model: opus, fallback: [spare] }
  reviewer: { provider: claude, model: opus }
  reviewer-alt: { provider: codex, model: gpt-astra }
  spare: { provider: codex, model: gpt-astra }
  listed: { provider: claude, model: opus, fallback: [codex/gpt-6.2-sol:high] }
  gpt-backed: { provider: codex, model: gpt-astra, fallback: [plain] }
";

/// One step, on the agent profile `builder`.
const BUILD: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  build: { kind: agent, prompt: Build it, outputs: { summary: text } }
"#;

/// A step on `builder`, then two reviewers that must not share a model.
const REVIEWED: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  build: { kind: agent, prompt: Build it, outputs: { summary: text } }
  review:
    kind: agent
    after: [build]
    permissions: read
    roles: [reviewer, reviewer-alt]
    independence: model
    prompt: Review it
    outputs: { summary: text }
"#;

/// A gate, then a step on `builder`.
const GATED: &str = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  approve: { kind: gate, options: [{ id: go }] }
  build: { kind: agent, after: [approve], prompt: Build it, outputs: { summary: text } }
"#;

const LEVELS: [&str; 3] = ["low", "medium", "high"];

/// A repository with [`AGENT_PROFILES`] and the workflows a test names.
struct Project(TempDir);

impl Project {
    fn new(workflows: &[(&str, &str)]) -> Self {
        let project = Self(TempDir::new().unwrap());
        let yunta = project.dir("repo/.yunta");
        std::fs::create_dir_all(yunta.join("workflows")).unwrap();
        std::fs::write(yunta.join("config.yaml"), AGENT_PROFILES).unwrap();
        for (name, yaml) in workflows {
            std::fs::write(yunta.join(format!("workflows/{name}.yaml")), yaml).unwrap();
        }
        let git = yunta_workspace::git::HermeticGit::new(
            project.dir("git-scratch"),
            &yunta_testkit::host::path_var(),
        )
        .unwrap();
        let repo = project.dir("repo");
        for args in [
            &["init", "-b", "main"][..],
            &["add", "."],
            &["commit", "-m", "initial"],
        ] {
            git.run(&repo, args).unwrap();
        }
        project
    }

    fn dir(&self, path: &str) -> PathBuf {
        self.0.path().join(path)
    }

    /// An engine whose sessions the protocol double runs in `mode`, and whose Claude Code and
    /// Codex listed what [`offer`] says of them.
    fn engine(&self, mode: ProtocolTestMode) -> Engine {
        let engine = self.engine_before_codex_lists(mode);
        offer(&engine, "codex", &[ASTRA, SOL]);
        engine
    }

    /// [`Self::engine`] while nobody has asked Codex for its models.
    fn engine_before_codex_lists(&self, mode: ProtocolTestMode) -> Engine {
        self.engine_that_tells_time(mode, || ())
    }

    /// [`Self::engine_before_codex_lists`], with `meanwhile` done each time somebody asks it the
    /// time. A write asks it once it looked at its run, so this comes between the two.
    fn engine_that_tells_time(
        &self,
        mode: ProtocolTestMode,
        meanwhile: impl Fn() + Send + Sync + 'static,
    ) -> Engine {
        let clock: Clock = Arc::new(move || {
            meanwhile();
            Timestamp::from_millis(1_780_000_000_000)
        });
        let engine = Engine::open(
            self.dir("repo"),
            self.dir("person"),
            self.dir("data"),
            Arc::new(InMemoryForge::new()),
            clock,
            true,
            yunta_testkit::host::host_paths(self.dir("home")),
        )
        .unwrap();
        let factory = ProtocolTestProvider::factory(mode, TestProviderTrace::new());
        engine.set_provider_factory(factory);
        offer(
            &engine,
            "claude",
            &["claude-opus-5-6", "claude-opus-5-5", "claude-haiku-5-5"],
        );
        engine
    }

    /// The same repository with `agent_profiles` in place of [`AGENT_PROFILES`].
    fn configure(&self, agent_profiles: &str) {
        std::fs::write(self.dir("repo/.yunta/config.yaml"), agent_profiles).unwrap();
    }
}

/// `provider` lists `ids`, each with the levels Low, Medium and High.
fn offer(engine: &Engine, provider: &str, ids: &[&str]) {
    let listed = ids.iter().map(|id| ListedModel {
        id: (*id).to_owned(),
        efforts: Some(LEVELS.map(str::to_owned).to_vec()),
        default_effort: Some("medium".to_owned()),
        ..ListedModel::default()
    });
    let cli = KnownCli::from_id(provider);
    let offered = ProviderModels {
        cli,
        default_model: Some(ids[0].to_owned()),
        models: models(cli, listed.collect()),
    };
    let provider = ProviderId::parse(provider).unwrap();
    engine.record_models(&HostConfig::default(), &provider, offered);
}

fn alice() -> Actor {
    Actor::person("alice", Surface::Cli)
}

fn request(workflow: &str, picks: &[&str]) -> RunRequest {
    RunRequest {
        workflow: workflow.to_owned(),
        models: picks.iter().map(|text| text.parse().unwrap()).collect(),
        ..RunRequest::default()
    }
}

async fn start(engine: &Engine, workflow: &str, picks: &[&str]) -> RunView {
    let request = request(workflow, picks);
    engine.start_run(&request, alice()).await.unwrap()
}

fn preflight(engine: &Engine, request: &RunRequest) -> PreflightReport {
    engine
        .preflight_for_caller_with_mode(request, PreflightMode::Launch, true, false)
        .unwrap()
}

/// Each session of `run` in order: its step, its agent profile, and the model a person reads.
fn ran(run: &RunView) -> Vec<String> {
    let line = |session: &SessionView| {
        let effort = session.effort.as_deref().unwrap_or("no effort");
        let (step, agent_profile) = (&session.node, &session.agent_profile);
        format!("{step} {agent_profile}: {} {effort}", session.model_name)
    };
    run.sessions.iter().map(line).collect()
}

/// The words on what each seat of the step at `path` runs.
fn seats(run: &RunView, path: &str) -> Vec<String> {
    let mut nodes = run.route.nodes.iter();
    let node = nodes.find(|node| node.path.as_str() == path).unwrap();
    let line = |seat: &SeatView| {
        let picked = if seat.picked { ", picked" } else { "" };
        format!("{}: {}{picked}", seat.role, seat.model)
    };
    node.seats.iter().map(line).collect()
}

/// The open failure decision of `run`, as its screen reads it.
fn failure(engine: &Engine, run: &RunView) -> DecisionView {
    let mut open = run.decisions.iter().filter(|decision| decision.open);
    let decision = open
        .find(|decision| decision.kind == DecisionKind::Failure)
        .unwrap_or_else(|| panic!("the run waits on a failure: {run:#?}"));
    engine.get_decision(&run.id, &decision.id).unwrap()
}

/// Answers the open failure decision of `run` with `option` and, for a retry, another model.
async fn answer(
    engine: &Engine,
    run: &RunView,
    option: &str,
    model: Option<&str>,
) -> Result<RunView, ProtocolError> {
    let params = DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: failure(engine, run).id,
        option: OptionId::parse(option).unwrap(),
        text: None,
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: model.map(|text| text.parse().unwrap()),
        expected_revision: None,
        outside_plan: None,
    };
    engine.resolve_decision(&params, alice()).await
}

/// Answers what `ProtocolTestMode::AskQuestions` asks.
async fn answer_the_questions(engine: &Engine, run: &RunView) -> RunView {
    let question = run.decisions.iter().find(|asked| asked.open).unwrap();
    assert_eq!(question.kind, DecisionKind::Questions);
    let params = DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: question.id.clone(),
        option: OptionId::parse("answer").unwrap(),
        text: None,
        notes: Vec::new(),
        answers: BTreeMap::from([
            ("q-bool".to_owned(), true.into()),
            ("q-choice".to_owned(), "strict".into()),
            ("q-text".to_owned(), "none".into()),
        ]),
        model: None,
        expected_revision: None,
        outside_plan: None,
    };
    engine.resolve_decision(&params, alice()).await.unwrap()
}

/// Answers the open gate of `run`, of [`GATED`], and drives it.
async fn passes_its_gate(engine: &Engine, run: &RunView) -> RunView {
    engine
        .resolve_decision(&gate_answer(engine, run), alice())
        .await
        .unwrap()
}

fn gate_answer(engine: &Engine, run: &RunView) -> DecisionResolveParams {
    let mut waits = engine.get_run(&run.id).unwrap().decisions.into_iter();
    let gate = waits.find(|asked| asked.open).unwrap();
    assert_eq!(gate.kind, DecisionKind::Gate);
    DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: gate.id,
        option: OptionId::parse("go").unwrap(),
        text: None,
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: None,
        expected_revision: None,
        outside_plan: None,
    }
}

fn to_resume(run: &RunView, agent_profile: Option<&str>, model: Option<&str>) -> RunResumeParams {
    RunResumeParams {
        run_id: run.id.clone(),
        agent_profile_override: agent_profile.map(|name| AgentName::parse(name).unwrap()),
        model: model.map(|text| text.parse().unwrap()),
        grant: None,
    }
}

async fn resume(
    engine: &Engine,
    run: &RunView,
    agent_profile: Option<&str>,
    model: Option<&str>,
) -> Result<RunView, ProtocolError> {
    let params = to_resume(run, agent_profile, model);
    engine.resume_run(&params, alice()).await
}

fn events(engine: &Engine, run: &RunView) -> Vec<Event> {
    engine.events_for_run(&run.id).unwrap()
}

/// What the CLI of each session of `run` was asked for: `build: claude-opus-5-6`, or `auto` when
/// it chooses.
fn asked_of_the_clis(engine: &Engine, run: &RunView) -> Vec<String> {
    let asked = |event: &Event| match &event.body {
        EventBody::SessionOpened { node, model, .. } => Some(format!("{node}: {model}")),
        _ => None,
    };
    events(engine, run).iter().filter_map(asked).collect()
}

/// The sessions of `engine` run in `mode` from here on.
fn from_here_on(engine: &Engine, mode: ProtocolTestMode) -> Arc<TestProviderTrace> {
    let trace = TestProviderTrace::new();
    let factory = ProtocolTestProvider::factory(mode, Arc::clone(&trace));
    engine.set_provider_factory(factory);
    trace
}

fn quota_spent(first: usize) -> ProtocolTestMode {
    ProtocolTestMode::QuotaExhaustedFirst { fail_count: first }
}

fn refused_by(provider: &str, cause: SessionFailureCause) -> ProtocolTestMode {
    ProtocolTestMode::RefusedBy {
        provider: provider.to_owned(),
        cause,
    }
}

/// A pick and a model in the list work for the same agent profile. A named fallback brings its own
/// instructions. None of these instructions are workflow templates.
///
/// Reached by: `crates/domain/src/model.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/projection.rs`, `crates/engine/src/model_views.rs`
#[tokio::test]
async fn each_model_gets_only_its_agent_profiles_personality() {
    let project = Project::new(&[("build", BUILD)]);
    let builder = "Check the diff.\nKeep ${inputs.missing} literal.";
    let spare = "Use café in examples.";
    project.configure(
        "version: 1
agent_profiles:
  builder:
    provider: claude
    model: opus
    icon: owl
    fallback: [codex/gpt-6.2-sol, spare]
    personality: |
      Check the diff.
      Keep ${inputs.missing} literal.
  spare: { provider: codex, model: gpt-astra, icon: fox, personality: Use café in examples. }
",
    );
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let trace = from_here_on(&engine, quota_spent(2));
    let report = preflight(&engine, &request("build", &[]));
    let agent_profiles = report
        .execution
        .agent_profiles
        .iter()
        .map(|r| (r.name.as_str(), r.icon));
    assert_eq!(
        agent_profiles.collect::<Vec<_>>(),
        [("builder", Some(Owl)), ("spare", Some(Fox))]
    );
    let run = start(&engine, "build", &["claude-haiku-5-5"]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(run.route.nodes[0].seats[0].icon, Some(Owl));
    let icons = run.sessions.iter().map(|session| session.icon);
    assert_eq!(icons.collect::<Vec<_>>(), [Some(Owl), Some(Owl), Some(Fox)]);
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        [
            "build: claude-haiku-5-5",
            "build: gpt-6.2-sol",
            "build: gpt-6.3-astra"
        ]
    );
    let prompts = trace.received_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 3);
    for (prompt, own) in prompts.iter().zip([builder, builder, spare]) {
        for style in [builder, spare] {
            assert_eq!(
                prompt.matches(style).count(),
                usize::from(style == own),
                "{prompt}"
            );
        }
        assert!(prompt.contains("Build it"), "{prompt}");
    }
    let counts = run.sessions[2].accounting.as_ref().unwrap();
    let (style, _) = prompts[2].split_once("## Visit").unwrap();
    assert_eq!(counts.prompt_parts["personality"], style.len() as u64);
}

/// An icon alone leaves every byte of the visit as it is for an agent profile with no personality.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn an_agent_profile_without_a_personality_keeps_the_original_prompt() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let original = "## Visit `build` (visit #1)\n\nBuild it\n\n\
                    ### Declared Outputs (submit via `submit`, in the shape your contract shows)\n\
                    - `summary`: text";
    for field in ["", ", icon: owl", ", personality: '   '"] {
        project.configure(&format!(
            "version: 1\nagent_profiles:\n  builder: {{ provider: claude{field} }}\n  \
             other: {{ provider: claude, personality: Write a checklist. }}\n"
        ));
        let trace = from_here_on(&engine, ProtocolTestMode::AutoFulfill);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(*trace.received_prompts.lock().unwrap(), [original]);
        let counts = run.sessions[0].accounting.as_ref().unwrap();
        assert!(!counts.prompt_parts.contains_key("personality"));
    }
}

/// A retry reads the personality the run froze. A rebind takes the new one.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_run_keeps_the_personality_until_rebind() {
    let project = Project::new(&[("build", BUILD)]);
    let set = |style, icon| {
        project.configure(&format!(
            "version: 1\nagent_profiles:\n  builder: {{ provider: claude, icon: {icon}, personality: {style} }}\n"
        ))
    };
    let (first, second) = ("Give an example.", "Lead with the result.");
    set(first, "owl");
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let trace = from_here_on(&engine, quota_spent(2));
    let run = start(&engine, "build", &[]).await;
    set(second, "owl");
    let decision = failure(&engine, &run);
    let shown = serde_json::to_string(&decision).unwrap();
    assert!(!shown.contains(first) && !shown.contains(second), "{shown}");
    let drift = decision.config_drift.unwrap();
    assert!(
        drift.agent_profiles[0].to.contains("Personality updated"),
        "{drift:?}"
    );
    set(second, "fox");
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(failure(&engine, &run).stopped_on.unwrap().icon, Some(Owl));
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let icons = run.sessions.iter().map(|session| session.icon);
    assert_eq!(icons.collect::<Vec<_>>(), [Some(Owl), Some(Owl), Some(Fox)]);
    let prompts = trace.received_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 3);
    for (prompt, own) in prompts.iter().zip([first, first, second]) {
        assert_eq!(prompt.contains(first), own == first, "{prompt}");
        assert_eq!(prompt.contains(second), own == second, "{prompt}");
    }
}

/// An adaptive agent profile and its fallback can ask for the same model at the same effort. A restart
/// keeps the agent profile that was at work, even when its provider opens a fresh conversation.
///
/// Reached by: `crates/engine/src/exec_loop/cut.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn a_task_keeps_its_agent_profiles_personality_when_the_fallback_matches_its_effort() {
    let workflow = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, role: planner, prompt: Plan it, outputs: { tasks: tasks } }
  approve: { kind: gate, after: [plan], options: [{ id: go }] }
  build: { kind: tasks, after: [approve], plan: nodes.plan.tasks, prompt: Build it }
"#;
    let project = Project::new(&[("build", workflow)]);
    project.configure(
        "version: 1
agent_profiles:
  planner: { provider: codex, model: gpt-astra }
  builder: { provider: claude, model: opus, effort: adaptive, fallback: [spare], personality: Show the diff. }
  spare: { provider: claude, model: opus, effort: high, personality: List risks. }
",
    );
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = start(&engine, "build", &[]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let first = from_here_on(&engine, ProtocolTestMode::WaitForSteerOrInterrupt);
    stop_the_daemon_in(&engine, passes_its_gate(&engine, &run)).await;
    drop(engine);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let next = from_here_on(&engine, ProtocolTestMode::AutoFulfill);
    let run = goes_on_by_itself(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run)[1..], ["build builder: Opus 5.6 high"; 2]);
    for trace in [first, next] {
        let prompts = trace.received_prompts.lock().unwrap();
        let prompt = &prompts[0];
        assert!(prompt.contains("Show the diff."), "{prompt}");
        assert!(!prompt.contains("List risks."), "{prompt}");
    }
}

/// A version that comes out while a run waits changes nothing of it: the step it has yet to run
/// goes with the one its start fixed. The next run takes the new one.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_run_keeps_the_version_it_started_with() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    assert_eq!(seats(&run, "build"), ["builder: Opus 5.6 · High"]);

    offer(&engine, "claude", &["claude-opus-5-7", "claude-opus-5-6"]);
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run), ["build builder: Opus 5.6 high"; 2]);

    let next = start(&engine, "build", &[]).await;
    assert_eq!(ran(&next), ["build builder: Opus 5.7 high"]);
}

/// What a provider runs by default depends on what the session loads, and the person's own
/// settings can name a model. So a step that loads them asks its CLI for no version, and says
/// none before its session opens. Its rule still stands for the listed version in the other
/// steps, and a version a person picks is asked for wherever they pick it.
///
/// Reached by: `crates/domain/src/model.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_step_with_the_persons_settings_runs_their_default() {
    let steps = "version: 1
defaults: { role: plain, on_failure: { \"*\": ask } }
nodes:
  build: { kind: agent, prompt: Build it, outputs: { summary: text } }
  polish: { kind: agent, after: [build], loads: person, prompt: Polish it, outputs: { summary: text } }
";
    let plain = BUILD.replace("role: builder", "role: plain");
    let project = Project::new(&[("steps", steps), ("plain", &plain)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let stands_for = |workflow: &str| {
        let report = preflight(&engine, &request(workflow, &[]));
        assert!(report.ok(), "{report:#?}");
        let mut agent_profiles = report.execution.agent_profiles.into_iter();
        let plain = agent_profiles.find(|agent_profile| agent_profile.name.as_str() == "plain");
        plain.unwrap().model.map(|model| model.to_string())
    };
    assert_eq!(stands_for("plain").as_deref(), Some("Opus 5.6 · Medium"));
    assert_eq!(stands_for("steps"), None, "one of its steps runs another");

    let run = start(&engine, "steps", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        ["build: claude-opus-5-6", "polish: auto"]
    );
    assert_eq!(seats(&run, "build"), ["plain: Opus 5.6 · Medium"]);
    assert_eq!(seats(&run, "polish"), ["plain: Claude Code default"]);

    let run = start(&engine, "steps", &["polish=claude-haiku-5-5"]).await;
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        ["build: claude-opus-5-6", "polish: claude-haiku-5-5"]
    );

    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["claude-opus-5-6".into()],
        ..OrgPolicy::default()
    }));
    let refused = engine
        .start_run(&request("steps", &[]), alice())
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("policy_model_pin_required"));
    assert!(preflight(&engine, &request("plain", &[])).ok());
}

/// An agent profile a resume names starts on the step the run goes back to, so it runs the default of
/// what that step loads.
///
/// Reached by: `crates/domain/src/model.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn an_agent_profile_a_resume_names_loads_what_the_step_does() {
    for (loads, asked) in [("run", "build: claude-opus-5-6"), ("person", "build: auto")] {
        let project = Project::new(&[(
            "build",
            &BUILD.replace("prompt:", &format!("loads: {loads}, prompt:")),
        )]);
        let engine = project.engine(quota_spent(1));
        let run = start(&engine, "build", &[]).await;
        let stopped = answer(&engine, &run, "stop", None).await.unwrap();
        let run = resume(&engine, &stopped, Some("plain"), None)
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        let sessions = asked_of_the_clis(&engine, &run);
        assert_eq!(sessions, ["build: claude-opus-5-6", asked]);
    }
}

/// A model picked for the whole run is not for a step whose reviewers must not share one: they
/// keep their own, and the report says it before the start.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn a_pick_for_every_step_leaves_reviewers_that_must_differ() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let request = request("reviewed", &["claude-opus-5-5"]);
    let report = preflight(&engine, &request);
    assert!(report.ok(), "{report:#?}");
    let warned = "review keeps its own models: its reviewers must not share one.";
    assert_eq!(report.warnings, [warned]);

    let run = engine.start_run(&request, alice()).await.unwrap();
    let mut ran = ran(&run);
    ran[1..].sort();
    assert_eq!(
        ran,
        [
            "build builder: Opus 5.5 high",
            "review reviewer-alt: GPT 6.3 Astra medium",
            "review reviewer: Opus 5.6 medium",
        ]
    );
}

/// `auto` is the model a provider runs by default, in a pick as in a role: the run keeps the
/// version it is now, and nothing asks a CLI for a model called `auto`. A pick is a version, so
/// one that nothing names is refused.
///
/// Reached by: `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn auto_is_the_version_a_provider_runs_by_default() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    for (pick, asked) in [
        ("auto", "build: claude-opus-5-6"),
        ("codex/AUTO", "build: gpt-6.3-astra"),
    ] {
        let run = start(&engine, "build", &[pick]).await;
        assert_eq!(asked_of_the_clis(&engine, &run), [asked]);
    }
    let unsaid = request("build", &["antigravity/auto"]);
    let said = preflight(&engine, &unsaid).issues.remove(0);
    assert_eq!(
        (said.message.as_str(), said.fix.as_str()),
        (
            "Nothing says which model Antigravity runs by default.",
            "Pick a version."
        )
    );
}

/// A pick replaces the agent profile a step asks for and nothing else of its chain: when the account
/// of the picked model has no quota left, or has no access to it, the agent profile's fallback goes on,
/// and the session says which model it took over from and why.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_picked_model_that_cannot_go_on_leaves_the_step_to_the_fallback() {
    let backed = BUILD.replace("role: builder", "role: backed");
    let message = || "refused by the account".to_owned();
    for (cause, because) in [
        (
            SessionFailureCause::QuotaExhausted { message: message() },
            RelayCause::OutOfQuota,
        ),
        (
            SessionFailureCause::RefusedAuthentication { message: message() },
            RelayCause::Unavailable,
        ),
        (
            SessionFailureCause::RefusedModel { message: message() },
            RelayCause::Unavailable,
        ),
    ] {
        let project = Project::new(&[("backed", &backed)]);
        let engine = project.engine(refused_by("claude", cause));
        let run = start(&engine, "backed", &["claude-haiku-5-5"]).await;
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            ran(&run),
            [
                "build backed: Haiku 5.5 medium",
                "build spare: GPT 6.3 Astra medium"
            ]
        );
        let took = run.sessions[1].took_over.as_ref().expect("a takeover");
        assert_eq!(took.from, "Haiku 5.5");
        assert_eq!(took.because, because);
        assert_eq!(run.sessions[0].took_over, None);
    }
}

/// The list of an agent profile takes a model as it takes another agent profile. When the account of the agent profile
/// is refused, the model goes on in its place, at its level, and the session says which one it
/// took over from.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/model.rs`, `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_model_in_the_list_of_an_agent_profile_goes_on_in_its_place() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure(
        "version: 1
agent_profiles:
  builder: { provider: claude, model: opus, effort: high, fallback: [codex/gpt-astra] }
",
    );
    let message = "refused by the account".to_owned();
    let cause = SessionFailureCause::QuotaExhausted { message };
    let engine = project.engine(refused_by("claude", cause));
    let run = start(&engine, "build", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "build builder: Opus 5.6 high",
            "build builder: GPT 6.3 Astra high"
        ]
    );
    let took = run.sessions[1].took_over.as_ref().expect("a takeover");
    assert_eq!(took.from, "Opus 5.6");
}

/// A family in a list keeps the version it stood for when the run started. The definition a
/// person applies with `rebind` takes the one of that moment, for the list as for the agent profile.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/model_picks.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn a_list_keeps_its_versions_until_its_agent_profile_is_rebound() {
    let project = Project::new(&[("build", BUILD)]);
    let listing = |next: &str| {
        project.configure(&format!(
            "version: 1\nagent_profiles:\n  builder: {{ provider: claude, model: opus, \
             effort: high, fallback: [{next}] }}\n"
        ));
    };
    listing("codex/gpt-astra");
    let engine = project.engine(quota_spent(2));
    let run = start(&engine, "build", &[]).await;
    let first = [
        "build: claude-opus-5-6".to_owned(),
        "build: gpt-6.3-astra".to_owned(),
    ];
    assert_eq!(asked_of_the_clis(&engine, &run), first);

    offer(&engine, "codex", &["gpt-6.4-astra", "gpt-6.3-astra"]);
    from_here_on(&engine, quota_spent(2));
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(asked_of_the_clis(&engine, &run)[2..], first);

    from_here_on(&engine, quota_spent(1));
    listing("codex/gpt-astra:low, claude");
    let drift = failure(&engine, &run).config_drift.expect("a changed list");
    let opus = "Latest Opus · High · if it can't run:";
    let [change] = &drift.agent_profiles[..] else {
        panic!("{drift:#?}");
    };
    assert_eq!(change.from, Some(format!("{opus} Latest GPT Astra · High")));
    assert_eq!(
        change.to,
        format!("{opus} Latest GPT Astra · Low, then Claude Code default")
    );
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run)[4..],
        [
            "build builder: Opus 5.6 high",
            "build builder: GPT 6.4 Astra low"
        ]
    );
}

/// What a list names is checked before the run as an agent profile is: its provider, what the
/// organization allows, and what its provider lists. The plan says what each entry stands for.
///
/// Reached by: `crates/engine/src/execution.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/launch_check.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_model_in_a_list_is_checked_as_an_agent_profile_is() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    only(
        &engine,
        &["claude/*", "gpt-6.3-astra", "gpt-9-astra", "nobody/*"],
    );
    let unlisted = "Codex does not list `gpt-9-astra`. Yunta passes it as you wrote it.";
    for (next, stands_for, stops, warns) in [
        (
            "codex/gpt-6.3-astra",
            Some("GPT 6.3 Astra · High"),
            None,
            None,
        ),
        (
            "codex/gpt-astra:low",
            Some("GPT 6.3 Astra · Low"),
            None,
            None,
        ),
        (
            "codex/gpt-9-astra",
            Some("GPT 9 Astra · High"),
            None,
            Some(unlisted),
        ),
        (
            "codex/gpt-6.2-sol",
            Some("GPT 6.2 Sol · High"),
            Some("policy_model_denied"),
            None,
        ),
        (
            "nobody/large",
            Some("large · High"),
            Some("unknown_provider"),
            None,
        ),
    ] {
        project.configure(&format!(
            "version: 1\nagent_profiles:\n  builder: {{ provider: claude, model: opus, \
             effort: high, fallback: [{next}] }}\n"
        ));
        let report = preflight(&engine, &request("build", &[]));
        let builder = &report.execution.agent_profiles[0];
        let [ExecutionFallback::Model { model, .. }] = &builder.fallback[..] else {
            panic!("{next}: {builder:#?}");
        };
        let model = model.as_ref().map(ToString::to_string);
        assert_eq!(model.as_deref(), stands_for, "{next}");
        let refused = engine.start_run(&request("build", &[]), alice()).await;
        let refused = refused.err().and_then(|refusal| refusal.into_inner().rule);
        assert_eq!(refused.as_deref(), stops, "{next}: {report:#?}");
        assert_eq!(report.ok(), stops.is_none(), "{next}: {report:#?}");
        assert_eq!(report.warnings, Vec::from_iter(warns), "{next}");
    }
}

/// Reviewers that must differ never fall back: what takes over from one could be what another
/// runs. So nothing of its list stops the run, warns, or is said to take over.
///
/// Reached by: `crates/engine/src/reach.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_list_of_a_reviewer_that_must_differ_is_not_used() {
    let project = Project::new(&[("review", REVIEWED)]);
    project.configure(
        "version: 1
agent_profiles:
  builder: { provider: claude, model: opus }
  reviewer: { provider: claude, model: opus, fallback: [codex/gpt-6.2-sol, codex/gpt-9-astra] }
  reviewer-alt: { provider: codex, model: gpt-astra }
",
    );
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    only(&engine, &["claude-opus-5-6", "gpt-6.3-astra"]);
    let report = preflight(&engine, &request("review", &[]));
    assert!(report.ok(), "{report:#?}");
    assert_eq!(report.warnings, [""; 0]);
    let mut agent_profiles = report.execution.agent_profiles.iter();
    let reviewer = agent_profiles.find(|each| each.name.as_str() == "reviewer");
    let reviewer = reviewer.expect("a declared reviewer");
    assert_eq!(reviewer.fallback, []);
    assert!(reviewer.blocked.is_empty(), "{reviewer:#?}");
    // A review counts when its provider confirms the model.
    apart(
        &engine,
        saying("claude", vec![answers(OPUS)]),
        saying("codex", vec![answers("gpt-6.3-astra")]),
    );
    let run = start(&engine, "review", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");

    apart(
        &engine,
        ProtocolTestMode::AlwaysQuotaExhausted,
        saying("codex", vec![answers("gpt-6.3-astra")]),
    );
    let run = start(&engine, "review", &["@builder=codex/gpt-6.3-astra"]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let stopped = failure(&engine, &run).stopped_on.unwrap();
    assert_eq!(stopped.role.as_str(), "reviewer");
    let mut reviews = ran(&run).split_off(1);
    reviews.sort();
    assert_eq!(
        reviews,
        [
            "review reviewer-alt: GPT 6.3 Astra medium",
            "review reviewer: Opus 5.6 medium",
        ]
    );
}

/// The name of a provider in a list stands for the model it runs by default: the run keeps its
/// version, a report says it before the start, and the organization judges it, as any other model
/// of a list.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/model.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/launches.rs`
#[tokio::test]
async fn a_provider_in_a_list_is_the_model_it_runs_by_default() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure(
        "version: 1
agent_profiles:
  builder:
    provider: claude
    model: opus
    effort: high
    fallback: [codex, codex/gpt-6.3-astra:default]
",
    );
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    only(&engine, &[OPUS, ASTRA]);
    let report = preflight(&engine, &request("build", &[]));
    assert!(report.ok(), "{report:#?}");
    let next = report.execution.agent_profiles[0].fallback.iter();
    let next: Vec<_> = next
        .map(|each| match each {
            ExecutionFallback::AgentProfile { name } => format!("an agent profile, {name}"),
            ExecutionFallback::Model { rule, model, .. } => {
                let model = model.as_ref().map(ToString::to_string);
                format!("{rule}: {}", model.unwrap_or_default())
            }
        })
        .collect();
    assert_eq!(next, ["Codex default: GPT 6.3 Astra · Medium"]);
    apart(
        &engine,
        ProtocolTestMode::AlwaysQuotaExhausted,
        ProtocolTestMode::AlwaysQuotaExhausted,
    );
    let run = start(&engine, "build", &[]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "build builder: Opus 5.6 high",
            "build builder: GPT 6.3 Astra medium",
        ],
        "the two entries are one model, which is tried once"
    );
}

/// Who takes over, as a report of a start says it, is whom the run tries, in the same order: the
/// lists of the agent profiles in a list come after it, and what an earlier one launches is not there
/// again.
///
/// Reached by: `crates/engine/src/execution.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn a_report_says_who_takes_over_as_the_run_tries_them() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure(
        "version: 1
agent_profiles:
  builder:
    provider: claude
    model: opus
    effort: high
    fallback: [claude/claude-opus-5-6, second, codex/gpt-astra:medium, codex/gpt-astra]
  second: { provider: codex, model: gpt-astra, effort: medium, fallback: [claude/haiku, builder] }
",
    );
    let engine = project.engine(ProtocolTestMode::AlwaysQuotaExhausted);
    let plan = preflight(&engine, &request("build", &[])).execution;
    let agent_profile = |name: &str| {
        let mut agent_profiles = plan.agent_profiles.iter();
        agent_profiles
            .find(|each| each.name.as_str() == name)
            .unwrap()
    };
    let builder = agent_profile("builder");
    let next = builder.fallback.iter().map(|next| match next {
        ExecutionFallback::AgentProfile { name } => &agent_profile(name.as_str()).model,
        ExecutionFallback::Model { model, .. } => model,
    });
    let said = std::iter::once(&builder.model).chain(next);
    let said: Vec<_> = said.map(|it| it.as_ref().unwrap().to_string()).collect();
    let expected = [
        "Opus 5.6 · High",
        "GPT 6.3 Astra · Medium",
        "GPT 6.3 Astra · High",
        "Haiku 5.5 · Medium",
    ];
    assert_eq!(said, expected);

    let run = start(&engine, "build", &[]).await;
    let tried = run.sessions.iter().map(|session| {
        let effort = session.effort.as_deref();
        yunta_domain::model::at_effort(&session.model_name, effort)
    });
    assert_eq!(tried.collect::<Vec<_>>(), expected);
}

/// A rebind is judged by what the run still launches, as a start is: a model the organization
/// forbids withholds it when a session would launch with it, and not in the list of a reviewer
/// that must differ, which is never used.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/launches.rs`, `crates/engine/src/reach.rs`
#[tokio::test]
async fn a_rebind_is_judged_by_what_the_run_still_launches() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    only(&engine, &[OPUS, ASTRA, SOL]);
    let reviews = |codex: ProtocolTestMode| {
        apart(&engine, saying("claude", vec![answers(OPUS)]), codex);
    };
    reviews(ProtocolTestMode::AlwaysQuotaExhausted);
    let run = start(&engine, "reviewed", &[]).await;
    let stopped = failure(&engine, &run).stopped_on.unwrap();
    assert_eq!(stopped.role.as_str(), "reviewer-alt");
    let configure = |reviewer: &str| {
        let was = "reviewer-alt: { provider: codex, model: gpt-astra }";
        let is = format!("reviewer-alt: {reviewer}");
        project.configure(&AGENT_PROFILES.replace(was, &is));
    };

    configure("{ provider: claude, model: haiku }");
    let refused = answer(&engine, &run, "rebind", None).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("policy_model_denied"));

    configure("{ provider: codex, model: gpt-sol, fallback: [claude/haiku, codex/gpt-9-astra] }");
    reviews(saying("codex", vec![answers(SOL)]));
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let last = ran(&run).pop().unwrap();
    assert_eq!(last, "review reviewer-alt: GPT 6.2 Sol medium");
    let events = events(&engine, &run);
    let warned = events.iter().find_map(|event| match &event.body {
        EventBody::AgentProfileRebound { warnings, .. } => Some(warnings.clone()),
        _ => None,
    });
    assert_eq!(warned.unwrap(), [""; 0], "of a list that is never used");
}

/// A session says that its reviewer must differ from the others, inside a called workflow too, so
/// no screen offers a list that is not used.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/projection.rs`, `crates/render/src/relay.rs`, `web/src/features/models/relay.ts`
#[tokio::test]
async fn a_session_says_that_its_reviewer_must_differ() {
    let calls = "version: 1\nnodes:\n  first: { kind: call, workflow: differ }\n";
    let alike = REVIEWED.replace("    independence: model\n", "");
    let project = Project::new(&[("differ", REVIEWED), ("alike", &alike), ("calls", calls)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    apart(
        &engine,
        saying("claude", vec![answers(OPUS)]),
        saying("codex", vec![answers("gpt-6.3-astra")]),
    );
    let must_differ = Some(Distinct::Model);
    for (workflow, step, differs) in [
        ("differ", "review", must_differ),
        ("calls", "first/review", must_differ),
        ("alike", "review", None),
    ] {
        let run = start(&engine, workflow, &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        let said = run.sessions.iter();
        let said = said.map(|session| (session.node.as_str() == step, session.distinct));
        assert_eq!(
            said.collect::<Vec<_>>(),
            [(false, None), (true, differs), (true, differs)],
            "{workflow}"
        );
    }
}

/// A session says which reviewer it is as it opens, before its CLI says anything, so no screen
/// joins it to the work of another one or names it by its agent profile.
///
/// Reached by: `crates/engine/src/projection.rs`, `crates/domain/src/relay.rs`
#[tokio::test]
async fn a_session_says_which_reviewer_it_is_as_it_opens() {
    let project = Project::new(&[("differ", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    apart(
        &engine,
        saying("claude", vec![answers(OPUS)]),
        saying("codex", vec![answers("gpt-6.3-astra")]),
    );
    let run = start(&engine, "differ", &[]).await;
    let all = events(&engine, &run);
    let mut roles = Vec::new();
    for (at, event) in all.iter().enumerate() {
        let EventBody::SessionOpened { session, .. } = &event.body else {
            continue;
        };
        let so_far = project_run_view(&run.id, &all[..=at], None, None, &|_| None);
        let opened = so_far.sessions.into_iter().find(|it| it.id == *session);
        roles.push(opened.unwrap().accounting.unwrap().review_role);
    }
    roles.sort();
    let both = ["reviewer", "reviewer-alt"].map(|role| Some(role.to_owned()));
    assert_eq!(roles, [&[None], &both[..]].concat());
}

/// The sessions of Claude Code run in `claude` from here on, and those of the others in `others`.
fn apart(engine: &Engine, claude: ProtocolTestMode, others: ProtocolTestMode) {
    let claude = ProtocolTestProvider::factory(claude, TestProviderTrace::new());
    let others = ProtocolTestProvider::factory(others, TestProviderTrace::new());
    engine.set_provider_factory(Arc::new(move |kind| match kind {
        ProviderKind::Claude => claude(kind),
        _ => others(kind),
    }));
}

/// Every session of `provider` says `events` in its first turn, before it does its work.
fn saying(provider: &str, events: Vec<SessionEvent>) -> ProtocolTestMode {
    ProtocolTestMode::Saying {
        provider: provider.to_owned(),
        turns: vec![SaidInTurn {
            before_its_work: events,
            ..SaidInTurn::default()
        }],
    }
}

/// A CLI says that `model` answers, and nothing of the one before it.
fn answers(model: &str) -> SessionEvent {
    says_model(ModelReport::of(model))
}

/// A CLI says that `to` goes on in the place of `from`.
fn moves(from: &str, to: &str, because: Option<RelayCause>) -> SessionEvent {
    says_model(ModelReport {
        instead_of: Some(from.to_owned()),
        because,
        ..ModelReport::of(to)
    })
}

/// Who answered in place of the model `session` was asked for, and why: the one that runs, then
/// the ones that stopped.
fn others_of(session: &SessionView) -> Vec<String> {
    let says = |it: &StandInView, did: &str| {
        let why = it.because.map_or("no reason", RelayCause::label);
        format!("{did} {} for {}, {why}", it.model_name, it.from)
    };
    let runs = session.stand_in.iter().map(|it| says(it, "runs"));
    let ran = session.earlier_stand_ins.iter();
    runs.chain(ran.map(|it| says(it, "ran"))).collect()
}

/// The models `run` is charged for, turn by turn.
fn charged(engine: &Engine, run: &RunView) -> Vec<String> {
    let log = events(engine, run);
    let turns = log.iter().filter_map(|event| match &event.body {
        EventBody::TurnFinished { spent, .. } => Some(spent),
        _ => None,
    });
    let models = turns.flatten().map(|entry| entry.model.clone());
    models
        .map(|model| model.unwrap_or_else(|| "nobody".to_owned()))
        .collect()
}

const OPUS: &str = "claude-opus-5-6";
const HAIKU: &str = "claude-haiku-5-5";

/// A CLI can put another model in the place of the one its session was asked for. Nobody picked
/// that one, so the session keeps the name of its own, and the run and its receipt say beside it
/// who else answered. A turn is charged to the model its CLI counts. Another name for the same
/// model, a dated one or a gateway's, is no other model.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`, `crates/engine/src/exec_loop/judge.rs`
#[tokio::test]
async fn a_session_keeps_the_model_it_was_asked_for_when_its_cli_moves_to_another() {
    let flagged = Some(RelayCause::Flagged);
    for (said, others, pays) in [
        (
            vec![moves(OPUS, HAIKU, flagged)],
            "runs Haiku 5.5 for Opus 5.6, flagged request",
            HAIKU,
        ),
        (
            vec![answers(OPUS), answers(HAIKU)],
            "runs Haiku 5.5 for Opus 5.6, no reason",
            HAIKU,
        ),
        (
            vec![moves(OPUS, HAIKU, flagged), answers(OPUS)],
            "ran Haiku 5.5 for Opus 5.6, flagged request",
            OPUS,
        ),
        (
            vec![answers("claude-opus-5-6-20261101")],
            "",
            "claude-opus-5-6-20261101",
        ),
        (vec![answers("corp-large")], "", "corp-large"),
    ] {
        let project = Project::new(&[("build", BUILD)]);
        let case = format!("{said:?}");
        let engine = project.engine(saying("claude", said));
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{case}: {run:#?}");
        assert_eq!(ran(&run), ["build builder: Opus 5.6 high"], "{case}");
        assert_eq!(others_of(&run.sessions[0]).join(". "), others, "{case}");
        let receipt = engine.get_receipt(&run.id).unwrap();
        let session = &receipt.sessions[0];
        assert_eq!(session.model_name, "Opus 5.6", "{case}");
        assert_eq!(session.stand_in, run.sessions[0].stand_in, "{case}");
        assert_eq!(
            session.earlier_stand_ins, run.sessions[0].earlier_stand_ins,
            "{case}"
        );
        assert_eq!(charged(&engine, &run), [pays], "{case}");
    }
}

/// An answer says which model wrote it when that is not the session's own, from the first word
/// after the swap to the one before the way back, and the run says it at that very moment.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn an_answer_keeps_the_model_that_wrote_it() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = Arc::new(project.engine(saying(
        "claude",
        vec![
            says("Opus wrote this"),
            moves(OPUS, HAIKU, Some(RelayCause::Down)),
            says("Haiku wrote this"),
            answers(OPUS),
            says("Opus is back"),
        ],
    )));
    let heard = Arc::new(Mutex::new(Vec::new()));
    let (keeps, asks) = (Arc::clone(&heard), Arc::downgrade(&engine));
    engine.set_voice_sink(Arc::new(move |voice| {
        let run = asks.upgrade().unwrap().get_run(&voice.run_id).unwrap();
        let now = others_of(&run.sessions[0]).join(". ");
        let author = voice.stand_in.map(|it| it.model_name);
        keeps.lock().unwrap().push((voice.text, author, now));
    }));
    start(&engine, "build", &[]).await;
    let heard = heard.lock().unwrap();
    let (during, after) = (
        "runs Haiku 5.5 for Opus 5.6, no answer",
        "ran Haiku 5.5 for Opus 5.6, no answer",
    );
    let of = |text: &str, author: Option<&str>, now: &str| {
        (text.to_owned(), author.map(str::to_owned), now.to_owned())
    };
    assert_eq!(
        heard[..3],
        [
            of("Opus wrote this", None, ""),
            of("Haiku wrote this", Some("Haiku 5.5"), during),
            of("Opus is back", None, after),
        ]
    );
}

/// A call is of the model that made it. What runs right after a swap is the new one's, before that
/// one says a word, and a command that ends once its CLI moved stays with the one that ran it.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`,
/// `crates/engine/src/exec_loop/tool_calls.rs`, `crates/protocol/src/views.rs`
#[tokio::test]
async fn a_call_keeps_the_model_that_made_it() {
    let ends = || ToolPhase::Finished { is_error: false };
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(saying(
        "claude",
        vec![
            calls("cargo check", ToolPhase::Started),
            moves(OPUS, HAIKU, Some(RelayCause::Down)),
            calls("cargo test", ToolPhase::Started),
            calls("cargo check", ends()),
            answers(OPUS),
            calls("cargo fmt", ToolPhase::Started),
            calls("cargo fmt", ends()),
            calls("cargo test", ends()),
        ],
    ));
    let heard = Arc::new(Mutex::new(Vec::new()));
    let keeps = Arc::clone(&heard);
    engine.set_voice_sink(Arc::new(move |voice| {
        let command = voice.tool_call.and_then(|call| call.command);
        let by = voice.stand_in.map(|it| it.model_name);
        keeps.lock().unwrap().extend(command.map(|command| {
            let by = by.unwrap_or_else(|| "its own".to_owned());
            format!("{command}, {}: {by}", voice.kind)
        }));
    }));
    start(&engine, "build", &[]).await;
    let heard = heard.lock().unwrap();
    assert_eq!(
        heard[..6],
        [
            "cargo check, tool_started: its own",
            "cargo test, tool_started: Haiku 5.5",
            "cargo check, tool_finished: its own",
            "cargo fmt, tool_started: its own",
            "cargo fmt, tool_finished: its own",
            "cargo test, tool_finished: Haiku 5.5",
        ]
    );
}

/// An agent says its model again with every change of its other options, and Claude Code can name a
/// fallback by one ID in its notice and by another in the answers of every turn. The log keeps
/// each once, and again when another model answered in between.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/session_model.rs`
#[tokio::test]
async fn a_model_said_again_is_kept_once() {
    let dated = "claude-haiku-5-5-20251001";
    let project = Project::new(&[("build", BUILD)]);
    for (said, expected) in [
        (
            [OPUS, OPUS, HAIKU, HAIKU, OPUS, OPUS].map(answers).to_vec(),
            vec![OPUS, HAIKU, OPUS],
        ),
        (
            (0..3)
                .flat_map(|_| [moves(OPUS, HAIKU, Some(RelayCause::Down)), answers(dated)])
                .collect(),
            vec![HAIKU, dated],
        ),
    ] {
        let engine = project.engine(saying("claude", said));
        let run = start(&engine, "build", &[]).await;
        let events = events(&engine, &run);
        let kept = events.iter().filter_map(|event| match &event.body {
            EventBody::SessionModelResolved { said, .. } => Some(said.model.as_str()),
            _ => None,
        });
        assert_eq!(kept.collect::<Vec<_>>(), expected);
    }
}

/// What a CLI says of its model can wait in the queue when its turn ends. It still tells who
/// wrote that turn, and the organization still judges each model of it, even when the CLI is back
/// on its own by then. What the turn used counts for the model its CLI counted.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_model_said_at_the_end_of_a_turn_is_not_lost() {
    let late = |said: &[&str]| ProtocolTestMode::Saying {
        provider: "claude".to_owned(),
        turns: vec![SaidInTurn {
            after_its_end: said.iter().copied().map(answers).collect(),
            ..SaidInTurn::default()
        }],
    };
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(late(&[HAIKU]));
    let run = start(&engine, "build", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        others_of(&run.sessions[0]),
        ["runs Haiku 5.5 for Opus 5.6, no reason"]
    );
    assert_eq!(charged(&engine, &run), [OPUS]);

    for said in [&[HAIKU][..], &[HAIKU, OPUS]] {
        let engine = project.engine(late(said));
        only(&engine, &[OPUS]);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Waiting, "{said:?}: {run:#?}");
        let asks = failure(&engine, &run).question;
        assert!(asks.contains("answered with Haiku 5.5"), "{said:?}: {asks}");
        assert_eq!(charged(&engine, &run), [OPUS], "{said:?}");
    }
}

/// Waits until `is_due` says so of the events of the only run of `engine`, and says which run it is.
/// The run can be past that before this listens, and nothing more would say so, so this reads what
/// is there before it waits for more.
async fn once(engine: &Engine, is_due: impl Fn(&[Event]) -> bool) -> RunId {
    let (says, mut changed) = tokio::sync::mpsc::unbounded_channel();
    engine.set_run_event_sink(Arc::new(move |run| drop(says.send(run.clone()))));
    let is_due = |run: &RunId| is_due(&engine.events_for_run(run).unwrap());
    let there = engine.list_runs().unwrap();
    assert!(there.len() < 2, "it cannot tell one run from another");
    if let Some(run) = there.into_iter().find(|run| is_due(&run.id)) {
        return run.id;
    }
    while let Some(run) = changed.recv().await {
        if is_due(&run) {
            return run;
        }
    }
    panic!("the engine is gone");
}

/// The organization allows `models` alone.
fn only(engine: &Engine, models: &[&str]) {
    engine.set_active_policy(Some(OrgPolicy {
        models_allow: models.iter().map(ToString::to_string).collect(),
        ..OrgPolicy::default()
    }));
}

/// A CLI that goes on with a model the organization does not allow stops there, and nothing says
/// that this model answered. The same agent profile would meet the same end, so no route of the workflow
/// starts it again: the fallback of the role goes on, or a person decides. The fallback says why
/// the CLI moved, also when it was back on its own model by the time its session ended.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/domain/src/event.rs`, `crates/domain/src/policy.rs`
#[tokio::test]
async fn a_model_the_organization_does_not_allow_stops_the_session_that_moved_to_it() {
    let retried = BUILD.replace(
        r#"on_failure: { "*": ask }"#,
        r#"on_failure: { session: { retry: 2 }, "*": { retry: 2 } }"#,
    );
    let backed = BUILD.replace("role: builder", "role: backed");
    let project = Project::new(&[("build", &retried), ("backed", &backed)]);
    let unavailable = || moves(OPUS, HAIKU, Some(RelayCause::Unavailable));
    let rule = "Model `claude-haiku-5-5` is not allowed by organization policy";
    for (said, went_on, took_from, took_because) in [
        (
            vec![unavailable()],
            "Opus 5.6 is not available on this account. Claude Code chose Haiku 5.5.",
            "Opus 5.6",
            RelayCause::Unavailable,
        ),
        (
            vec![unavailable(), answers(OPUS)],
            "Opus 5.6 is not available on this account. Claude Code chose Haiku 5.5.",
            "Opus 5.6",
            RelayCause::Unavailable,
        ),
        (
            vec![answers(HAIKU)],
            "Claude Code answered with Haiku 5.5 in place of Opus 5.6 and gave no reason.",
            "Haiku 5.5",
            RelayCause::NotAllowed,
        ),
        (
            vec![answers(HAIKU), answers(OPUS)],
            "Claude Code answered with Haiku 5.5 in place of Opus 5.6 and gave no reason.",
            "Haiku 5.5",
            RelayCause::NotAllowed,
        ),
    ] {
        let engine = project.engine(saying("claude", said));
        only(&engine, &[OPUS, "codex/*"]);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        assert_eq!(ran(&run), ["build builder: Opus 5.6 high"]);
        assert_eq!(others_of(&run.sessions[0]), [""; 0]);
        let asks = failure(&engine, &run);
        for part in ["[policy_model_denied]", went_on, rule] {
            assert!(asks.question.contains(part), "{part}: {}", asks.question);
        }
        let stopped = asks.stopped_on.unwrap().model.unwrap();
        assert_eq!(stopped.to_string(), "Opus 5.6 · High");

        let run = start(&engine, "backed", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            ran(&run),
            [
                "build backed: Opus 5.6 medium",
                "build spare: GPT 6.3 Astra medium"
            ]
        );
        assert_eq!(others_of(&run.sessions[0]), [""; 0]);
        let took = run.sessions[1].took_over.as_ref().expect("a takeover");
        assert_eq!(
            (took.from.as_str(), took.because),
            (took_from, took_because)
        );
    }
}

/// An organization can change what it allows while a step works. The model of an agent profile and the one
/// that would take over are judged as each session opens and before each turn, so a model
/// forbidden meanwhile gets nothing more of the work. The step stops there and says why, as it does
/// when it cannot open its first session.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/session_policy.rs`, `crates/domain/src/policy.rs`
#[tokio::test]
async fn a_model_forbidden_while_a_step_works_gets_nothing_more() {
    let spare_is_forbidden = "provider `codex` is not allowed by organization policy";
    let own_is_forbidden = "model `claude-opus-5-6` is not allowed by organization policy";
    for (agent_profile, work, allowed, why) in [
        ("backed", TurnWork::Refused, "claude/*", spare_is_forbidden),
        ("builder", TurnWork::Nothing, HAIKU, own_is_forbidden),
        (
            "backed",
            TurnWork::Nothing,
            "codex/*",
            "provider `claude` is not allowed",
        ),
    ] {
        let case = format!("{agent_profile} under {allowed}");
        let project = Project::new(&[("build", &build_on(agent_profile))]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let trace = TestProviderTrace::new();
        let has_changed = Arc::new(Notify::new());
        let mode = ProtocolTestMode::Saying {
            provider: "claude".to_owned(),
            turns: vec![SaidInTurn {
                once: Some(Arc::clone(&has_changed)),
                work,
                ..SaidInTurn::default()
            }],
        };
        engine.set_provider_factory(ProtocolTestProvider::factory(mode, Arc::clone(&trace)));
        let works = |event: &Event| matches!(event.body, EventBody::TurnStarted { .. });
        let (run, ()) = tokio::join!(start(&engine, "build", &[]), async {
            once(&engine, |events| events.iter().any(works)).await;
            only(&engine, &[allowed]);
            has_changed.notify_one();
        });
        assert_eq!(run.status, RunStatus::Waiting, "{case}: {run:#?}");
        assert_eq!(run.sessions.len(), 1, "{case}: {:?}", ran(&run));
        assert_eq!(trace.received_prompts.lock().unwrap().len(), 1, "{case}");
        let asked = failure(&engine, &run).question;
        assert!(asked.contains(why), "{case}: {asked}");
    }
}

/// A CLI can say that another model answers as it opens, or between two turns. One that the
/// organization does not allow gets no turn, so nothing of the work is told to it.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/session_policy.rs`
#[tokio::test]
async fn a_model_the_organization_does_not_allow_gets_no_turn() {
    let as_it_opens = ProtocolTestMode::OpensOn {
        provider: "claude".to_owned(),
        model: HAIKU.to_owned(),
    };
    let between_two_turns = ProtocolTestMode::Saying {
        provider: "claude".to_owned(),
        turns: vec![SaidInTurn {
            work: TurnWork::Nothing,
            between_turns: vec![answers(HAIKU)],
            ..SaidInTurn::default()
        }],
    };
    for (mode, turns) in [(as_it_opens, 0), (between_two_turns, 1)] {
        let case = format!("{mode:?}");
        let project = Project::new(&[("build", &build_on("backed"))]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        only(&engine, &[OPUS, "codex/*"]);
        let trace = TestProviderTrace::new();
        let factory = ProtocolTestProvider::factory(mode, Arc::clone(&trace));
        engine.set_provider_factory(factory);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{case}: {run:#?}");
        assert_eq!(
            ran(&run),
            [
                "build backed: Opus 5.6 medium",
                "build spare: GPT 6.3 Astra medium"
            ],
            "{case}"
        );
        assert_eq!(others_of(&run.sessions[0]), [""; 0], "{case}");
        let told = trace.received_prompts.lock().unwrap();
        let of_the_next = 1;
        assert_eq!(told.len(), turns + of_the_next, "{case}: {told:?}");
    }
}

/// A receipt says which CLI ran each session, also one of an account with a name of its own.
///
/// Reached by: `crates/engine/src/exec_loop/judge.rs`, `crates/domain/src/relay.rs`
#[tokio::test]
async fn a_receipt_has_the_cli_of_every_account() {
    let project = Project::new(&[("build", &build_on("team"))]);
    let team = "  team: { provider: team }\nproviders: { team: { cli: claude } }\n";
    project.configure(&(AGENT_PROFILES.to_owned() + team));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = start(&engine, "build", &[]).await;
    let receipt = engine.get_receipt(&run.id).unwrap();
    let [conversation] = &conversations(&receipt.sessions)[..] else {
        panic!("one conversation: {receipt:#?}");
    };
    let figure = conversation.figure();
    let marks: Vec<_> = figure.parts().map(|(_, part)| part.cli).collect();
    assert_eq!(marks, [Some(KnownCli::Claude)]);
}

/// What a model the organization does not allow left in the tree of a task is not a task done. The
/// model a person goes on with reads it and closes the task, in a retry and in a resume.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn a_task_a_disallowed_model_worked_on_is_closed_by_another_model() {
    let workflow = r#"version: 1
defaults: { role: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, role: spare, prompt: Plan it, outputs: { tasks: tasks } }
  impl: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Do it }
"#;
    let plan = plans::filled(serde_json::json!({
        "claim": "Write the result",
        "steps": [{
            "id": "t1", "title": "Write it", "scope": ["src/**"],
            "criteria": [{ "cmd": "test -s src/result.txt", "proves": "it is there", "proof": [] }]
        }],
    }));
    let project = Project::new(&[("impl", workflow)]);
    for stops_first in [false, true] {
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        apart(
            &engine,
            saying("claude", vec![moves(OPUS, HAIKU, Some(RelayCause::Down))]),
            ProtocolTestMode::AutoFulfillWithPlan {
                plan: Box::new(serde_json::from_value(plan.clone()).unwrap()),
            },
        );
        only(&engine, &[OPUS, "codex/*"]);
        let run = start(&engine, "impl", &[]).await;
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        let src = PathBuf::from(&run.trees[0].path).join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("result.txt"), "written by Haiku\n").unwrap();

        from_here_on(&engine, ProtocolTestMode::AutoFulfill);
        let other = Some("codex/gpt-6.2-sol");
        let run = if stops_first {
            let stopped = answer(&engine, &run, "stop", None).await.unwrap();
            resume(&engine, &stopped, None, other).await.unwrap()
        } else {
            answer(&engine, &run, "retry", other).await.unwrap()
        };
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        let last = ran(&run).pop().unwrap();
        assert_eq!(last, "impl builder: GPT 6.2 Sol high", "{stops_first}");
    }
}

/// A session that ended on another model leaves the person's pick alone: the account the question
/// names is the one that ran out, and the way on starts on the model they picked, in a plain retry
/// and in a resume.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn the_way_on_after_a_swap_starts_on_the_model_that_was_picked() {
    let spent = SessionFailureCause::QuotaExhausted {
        message: "you hit your limit".to_owned(),
    };
    let project = Project::new(&[("build", BUILD)]);
    for stops_first in [false, true] {
        let engine = project.engine(saying(
            "claude",
            vec![
                moves(OPUS, HAIKU, Some(RelayCause::Flagged)),
                SessionEvent::Ended(SessionEnd::Failed(spent.clone())),
            ],
        ));
        let run = start(&engine, "build", &[]).await;
        let asks = failure(&engine, &run);
        assert!(asks.question.contains("Haiku 5.5"), "{}", asks.question);
        let on = asks.stopped_on.unwrap().model.unwrap();
        assert_eq!(on.to_string(), "Opus 5.6 · High");

        from_here_on(&engine, ProtocolTestMode::AutoFulfill);
        let run = if stops_first {
            let stopped = answer(&engine, &run, "stop", None).await.unwrap();
            let on = stopped.stopped_on.clone().unwrap().model.unwrap();
            assert_eq!(on.to_string(), "Opus 5.6 · High");
            resume(&engine, &stopped, None, None).await.unwrap()
        } else {
            answer(&engine, &run, "retry", None).await.unwrap()
        };
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            ["build: claude-opus-5-6"; 2]
        );
        let others: Vec<_> = run.sessions.iter().map(others_of).collect();
        assert_eq!(others[0].len(), 1);
        assert_eq!(others[1], [""; 0]);
    }
}

/// An agent profile a resume names takes the seat of the step the run goes back to. Who goes on when it
/// cannot is who its own list says, not the role it replaced, whose account just stopped the run.
///
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/launches.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn an_agent_profile_a_resume_names_brings_its_own_fallbacks_alone() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(2));
    let run = start(&engine, "build", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    let run = resume(&engine, &stopped, Some("spare"), None)
        .await
        .unwrap();
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        ["build: claude-opus-5-6", "build: gpt-6.3-astra"],
        "nobody is in the list of spare"
    );
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
}

/// The question of a step that failed on the agent profile a resume named is about that role: a retry
/// starts on it, or on the model the person picks in its place.
///
/// Reached by: `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_retry_after_a_resume_on_another_agent_profile_starts_on_what_the_person_sees() {
    for (model, goes_on_with) in [
        (Some("claude-haiku-5-5"), "build: claude-haiku-5-5"),
        (None, "build: gpt-6.3-astra"),
    ] {
        let project = Project::new(&[("build", BUILD)]);
        let engine = project.engine(ProtocolTestMode::AlwaysQuotaExhausted);
        let run = start(&engine, "build", &[]).await;
        let stopped = answer(&engine, &run, "stop", None).await.unwrap();
        let run = resume(&engine, &stopped, Some("spare"), None)
            .await
            .unwrap();
        let sees = failure(&engine, &run).stopped_on.unwrap();
        let before = asked_of_the_clis(&engine, &run).len();

        from_here_on(&engine, ProtocolTestMode::AutoFulfill);
        let run = answer(&engine, &run, "retry", model).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run).split_off(before),
            [goes_on_with]
        );
        assert_eq!(sees.role.as_str(), "spare");
        assert_eq!(sees.model.unwrap().to_string(), "GPT 6.3 Astra · Medium");
    }
}

/// A daemon that stops in the middle of a session goes on, once it starts again, with the agent profile
/// a person resumed with.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_restart_keeps_the_agent_profile_a_resume_named() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();

    from_here_on(&engine, ProtocolTestMode::WaitForSteerOrInterrupt);
    stop_the_daemon_in(&engine, resume(&engine, &stopped, Some("spare"), None)).await;
    drop(engine);

    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = goes_on_by_itself(&engine, &run.id).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        [
            "build: claude-opus-5-6",
            "build: gpt-6.3-astra",
            "build: gpt-6.3-astra"
        ]
    );
    assert_eq!(links(&run), [None, None, Some(1)], "the restart cut it");
}

/// Whoever took over a step and asked the person something goes on with the answer. The model that
/// could not go on is not asked again for a question it never made.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn the_one_that_asked_goes_on_with_the_answer() {
    let backed = BUILD.replace("role: builder", "role: backed");
    let project = Project::new(&[("backed", &backed)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let spent = ProtocolTestMode::AlwaysQuotaExhausted;
    apart(&engine, spent, ProtocolTestMode::AskQuestions);
    let run = start(&engine, "backed", &[]).await;
    let took_over = ["build: claude-opus-5-6", "build: gpt-6.3-astra"];
    assert_eq!(asked_of_the_clis(&engine, &run), took_over);

    let run = answer_the_questions(&engine, &run).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let since = asked_of_the_clis(&engine, &run).split_off(took_over.len());
    assert_eq!(since, ["build: gpt-6.3-astra"]);
    assert_eq!(links(&run), [None, Some(0), Some(1)]);
}

/// A model can ask the person something and have its next request, in the same turn, turned down.
/// The step waits for the answer all the same, and whoever goes on starts with it: the next one of
/// the list, or the model a person picks when nobody is next.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/cut.rs`
#[tokio::test]
async fn nobody_goes_on_before_the_person_answers_what_the_last_model_asked() {
    let asks = ProtocolTestMode::Saying {
        provider: "claude".to_owned(),
        turns: vec![SaidInTurn {
            work: TurnWork::AskThenRefused,
            ..SaidInTurn::default()
        }],
    };
    for (agent_profile, picks) in [("backed", None), ("builder", Some("codex/gpt-6.3-astra"))] {
        let project = Project::new(&[("build", &build_on(agent_profile))]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let trace = TestProviderTrace::new();
        let factory = ProtocolTestProvider::factory(asks.clone(), Arc::clone(&trace));
        engine.set_provider_factory(factory);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            ["build: claude-opus-5-6"],
            "{agent_profile}: nobody has the answer yet"
        );

        let mut run = answer_the_questions(&engine, &run).await;
        if picks.is_some() {
            run = answer(&engine, &run, "retry", picks).await.unwrap();
        }
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            ["build: claude-opus-5-6", "build: gpt-6.3-astra"]
        );
        let prompts = trace.received_prompts.lock().unwrap();
        let last = prompts.last().unwrap();
        assert!(
            last.contains("resolved as `answer`"),
            "{agent_profile}: {last}"
        );
    }
}

/// One reviewer can ask the person while another one still works, which goes on meanwhile: with the
/// next one of its list, when its model does not take the request, or with another turn of the same
/// one. The step does not fail for it, nor for one that has nobody next. The answer is part of what
/// each of them reads, so both reviews are made again with it.
///
/// Reached by: `crates/engine/src/exec_loop/budget.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_reviewer_goes_on_while_another_one_waits_for_an_answer() {
    let [opus, astra] = ["review: claude-opus-5-6", "review: gpt-6.3-astra"];
    let cases = [
        (
            "backed, reviewer-alt",
            TurnWork::Refused,
            vec![opus, astra, astra],
        ),
        ("backed, reviewer-alt", TurnWork::Nothing, vec![opus, astra]),
        (
            "reviewer, reviewer-alt",
            TurnWork::Refused,
            vec![opus, astra],
        ),
        (
            "reviewer-alt, reviewer",
            TurnWork::Refused,
            vec![opus, astra],
        ),
    ];
    for (reviewers, work, meanwhile) in cases {
        let review = format!(
            r#"version: 1
defaults: {{ on_failure: {{ "*": ask }} }}
nodes:
  review:
    kind: agent
    permissions: read
    roles: [{reviewers}]
    prompt: Review it
    outputs: {{ summary: text }}
"#
        );
        let project = Project::new(&[("review", &review)]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let asked = Arc::new(Notify::new());
        let slower = ProtocolTestMode::Saying {
            provider: "claude".to_owned(),
            turns: vec![SaidInTurn {
                once: Some(Arc::clone(&asked)),
                work,
                ..SaidInTurn::default()
            }],
        };
        apart(&engine, slower, ProtocolTestMode::AskQuestions);
        let (says, mut changed) = tokio::sync::mpsc::unbounded_channel();
        engine.set_run_event_sink(Arc::new(move |run| drop(says.send(run.clone()))));
        let once_it_waits = async {
            while let Some(run) = changed.recv().await {
                if engine.get_run(&run).unwrap().status == RunStatus::Waiting {
                    return asked.notify_one();
                }
            }
        };
        let (run, ()) = tokio::join!(start(&engine, "review", &[]), once_it_waits);
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        let mut before = asked_of_the_clis(&engine, &run);
        before.sort();
        assert_eq!(before, meanwhile, "{reviewers} {work:?}");

        from_here_on(&engine, ProtocolTestMode::AutoFulfill);
        let run = answer_the_questions(&engine, &run).await;
        assert_eq!(run.status, RunStatus::Finished, "{reviewers}: {run:#?}");
        let mut events = events(&engine, &run).into_iter();
        assert!(!events.any(|event| matches!(event.body, EventBody::NodeFailed { .. })));
        let mut since = asked_of_the_clis(&engine, &run).split_off(before.len());
        since.sort();
        assert_eq!(since, [opus, astra], "{reviewers} {work:?}");
    }
}

/// A person can give another model to a step that waits for their answer. The answer goes to that
/// one, which goes on with the same work and is their pick from there on, so a run never says that
/// a model took over where a person changed it.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/launches.rs`,
/// `crates/domain/src/relay.rs`
#[tokio::test]
async fn an_answer_goes_to_the_model_a_person_gave_meanwhile() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(ProtocolTestMode::AskQuestions);
    let run = start(&engine, "build", &[]).await;
    let given = Some("codex/gpt-6.3-astra");
    let run = resume(&engine, &run, None, given).await.unwrap();
    assert_eq!(run.sessions.len(), 1, "the question still waits");

    let run = answer_the_questions(&engine, &run).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let asked = ["build: claude-opus-5-6", "build: gpt-6.3-astra"];
    assert_eq!(asked_of_the_clis(&engine, &run), asked);
    assert_eq!(links(&run), [None, Some(0)]);
    assert_eq!(takeovers(&run), [None, None]);
    let read = conversations(&run.sessions);
    let read: Vec<_> = read.iter().map(|it| it.figure().to_string()).collect();
    assert_eq!(read, ["Opus 5.6 → GPT 6.3 Astra (changed by a person)"]);
}

/// A worker sends many events at once, and the one turn it reports of a session can come before or
/// after its CLI moves to another model. Each turn is charged once, to the model the worker says.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/worker/src/executor.rs`
#[tokio::test]
async fn a_batch_of_a_worker_charges_each_turn_once() {
    // A worker takes a run that waits on a gate, and none that waits on a failure.
    let gated =
        BUILD.to_owned() + "  ship: { kind: gate, after: [build], options: [{ id: go }] }\n";
    let project = Project::new(&[("gated", &gated)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = start(&engine, "gated", &[]).await;
    let before = run.usage.meter.as_ref().unwrap().spent;
    let paid = Arc::new(Mutex::new(Used::default()));
    let keeps = Arc::clone(&paid);
    engine.set_spend_hook(Arc::new(move |_, used| {
        let mut paid = keeps.lock().unwrap();
        *paid = paid.plus(used);
        Ok(())
    }));
    let worker_id = WorkerId::example().to_string();
    let claim = WorkerClaimParams {
        run_id: Some(run.id.clone()),
        worker_id: worker_id.clone(),
        pool: None,
    };
    let lease_epoch = engine.worker_claim(&claim).unwrap().lease.lease_epoch;
    let opened = events(&engine, &run)
        .into_iter()
        .find(|event| matches!(event.body, EventBody::SessionOpened { .. }))
        .unwrap();
    let of_a_session = |moves_first: bool| {
        let id = SessionId::from_parts(1, u128::from(moves_first));
        let mut opened = opened.body.clone();
        if let EventBody::SessionOpened { session, .. } = &mut opened {
            *session = id.clone();
        }
        let turn = EventBody::TurnFinished {
            metrics: None,
            session: id.clone(),
            spent: [ModelSpend {
                model: Some(if moves_first { HAIKU } else { OPUS }.to_owned()),
                tokens: TokenTotals {
                    uncached_input: 10,
                    ..TokenTotals::default()
                },
                cost: Cost::Unpriced,
            }]
            .into_iter()
            .collect(),
            stop_reason: "end_turn".into(),
        };
        let moves = EventBody::SessionModelResolved {
            session: id,
            said: ModelSaid {
                model: HAIKU.to_owned(),
                model_name: "Haiku 5.5".to_owned(),
                effort: None,
                instead_of: None,
                because: None,
            },
        };
        if moves_first {
            [opened, moves, turn]
        } else {
            [opened, turn, moves]
        }
    };
    let batch = WorkerAppendEventsParams {
        run_id: run.id.clone(),
        worker_id,
        lease_epoch,
        bodies: [false, true].into_iter().flat_map(of_a_session).collect(),
    };
    assert_eq!(engine.worker_append_events(&batch).unwrap(), 6);
    let used = Used {
        tokens: 20,
        unpriced_tokens: 20,
        ..Used::default()
    };
    assert_eq!(*paid.lock().unwrap(), used);
    let run = engine.get_run(&run.id).unwrap();
    assert_eq!(charged(&engine, &run)[1..], [OPUS, HAIKU]);
    assert_eq!(run.usage.meter.unwrap().spent, before.plus(used));
}

/// What a provider runs by default is what its sessions run when nobody picks, and not what a CLI
/// moved to in one of them.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_lists.rs`
#[tokio::test]
async fn a_stand_in_is_not_what_a_provider_runs_by_default() {
    let project = Project::new(&[("build", &BUILD.replace("role: builder", "role: team"))]);
    let providers = "providers: { team: { cli: claude } }\n";
    let agent_profile = "  team: { provider: team }\n";
    project.configure(&(AGENT_PROFILES.to_owned() + agent_profile + providers));
    let engine = project.engine(saying("claude", vec![answers(OPUS), answers(HAIKU)]));
    let run = start(&engine, "build", &[]).await;
    assert_eq!(
        others_of(&run.sessions[0]),
        ["runs Haiku 5.5 for Opus 5.6, no reason"]
    );
    assert_eq!(run.sessions[0].model_name, "Opus 5.6");
    let views = engine.provider_models(Refresh::Never, false).await;
    let team = views.iter().find(|view| view.provider.as_str() == "team");
    assert_eq!(team.unwrap().default_model.as_deref(), Some(OPUS));
}

/// A step nobody can go on with asks what to do in words that name the CLI and the model, and
/// names the session it stopped on. A retry with another model is for that session, and a later
/// pick wins over the one before.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/resolution.rs`
#[tokio::test]
async fn a_retry_goes_on_with_another_model() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(2));
    let run = start(&engine, "build", &[]).await;
    let asked = failure(&engine, &run);
    assert_eq!(
        asked.question,
        "Claude Code ran out of quota\nThe build step was using Opus 5.6, and builder has no \
         fallback. Wait and retry, or go on with another model."
    );
    let stopped = asked.stopped_on.expect("a session stopped");
    assert_eq!(stopped.step.as_str(), "build");
    assert_eq!(stopped.role.as_str(), "builder");
    assert_eq!(stopped.review_role, None);
    assert_eq!(stopped.distinct, None);
    let model = stopped.model.as_ref().map(ExactModel::to_string);
    assert_eq!(model.as_deref(), Some("Opus 5.6 · High"));

    let run = answer(&engine, &run, "retry", Some("claude-haiku-5-5:low"))
        .await
        .unwrap();
    assert_eq!(seats(&run, "build"), ["builder: Haiku 5.5 · Low, picked"]);
    let run = answer(&engine, &run, "retry", Some("codex/gpt-6.2-sol"))
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "build builder: Opus 5.6 high",
            "build builder: Haiku 5.5 low",
            "build builder: GPT 6.2 Sol high",
        ]
    );
}

/// When the fallbacks are out of quota too, the question says so, and names the model the step
/// began with, which is the one a person knows.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_quota_question_says_that_the_fallbacks_could_not_go_on() {
    let backed = BUILD.replace("role: builder", "role: backed");
    let project = Project::new(&[("backed", &backed)]);
    let engine = project.engine(ProtocolTestMode::AlwaysQuotaExhausted);
    let run = start(&engine, "backed", &[]).await;
    let asked = failure(&engine, &run);
    assert_eq!(
        asked.question,
        "Claude Code ran out of quota\nThe build step was using Opus 5.6, and its fallbacks \
         could not go on either. Wait and retry, or go on with another model."
    );
    let stopped = asked.stopped_on.expect("a session stopped");
    assert_eq!(stopped.role.as_str(), "backed");
    assert_eq!(stopped.model.unwrap().name, "Opus 5.6");
}

/// The account a person waits for is the one that ran out, which is the fallback's when the
/// provider of the first model refused it for another reason.
///
/// Reached by: `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_quota_question_names_the_account_that_ran_out() {
    let backed = BUILD.replace("role: builder", "role: backed");
    let project = Project::new(&[("backed", &backed)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let refusing = |provider, cause| {
        ProtocolTestProvider::factory(refused_by(provider, cause), TestProviderTrace::new())
    };
    let message = || "refused by the account".to_owned();
    let of_model = refusing(
        "claude",
        SessionFailureCause::RefusedModel { message: message() },
    );
    let of_quota = refusing(
        "codex",
        SessionFailureCause::QuotaExhausted { message: message() },
    );
    engine.set_provider_factory(Arc::new(move |kind| match kind {
        ProviderKind::Codex => of_quota(kind),
        _ => of_model(kind),
    }));
    let run = start(&engine, "backed", &[]).await;
    assert_eq!(
        failure(&engine, &run).question,
        "Codex ran out of quota\nThe build step went on with GPT 6.3 Astra because Opus 5.6 is \
         not available on this account. Wait and retry, or go on with another model."
    );
}

/// A step that runs no model has none to change: its failure names no session, and a retry with
/// a model is refused.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/live_models.rs`
#[tokio::test]
async fn a_failed_command_has_no_model_to_change() {
    let command = "version: 1\ndefaults: { on_failure: { \"*\": ask } }\nnodes:\n  check: { kind: command, run: lint }\n";
    let project = Project::new(&[("check", command)]);
    project.configure(&format!(
        "{AGENT_PROFILES}commands:\n  lint: {{ cmd: \"false\" }}\n"
    ));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = start(&engine, "check", &[]).await;
    assert_eq!(failure(&engine, &run).stopped_on, None);
    let refused = answer(&engine, &run, "retry", Some("claude-haiku-5-5"))
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("model_without_session"));
}

/// A run a person stopped says which session it stopped on, and goes on with the model the
/// person picks for it, or with the one it had.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_resume_goes_on_with_another_model() {
    for (model, goes_on_with) in [
        (Some("claude-haiku-5-5"), "build builder: Haiku 5.5 high"),
        (None, "build builder: Opus 5.6 high"),
    ] {
        let project = Project::new(&[("build", BUILD)]);
        let engine = project.engine(quota_spent(1));
        let run = start(&engine, "build", &[]).await;
        let stopped = answer(&engine, &run, "stop", None).await.unwrap();
        assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:#?}");
        let StoppedSessionView { step, role, .. } = stopped.stopped_on.clone().unwrap();
        assert_eq!((step.as_str(), role.as_str()), ("build", "builder"));

        let run = resume(&engine, &stopped, None, model).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(ran(&run).last().unwrap(), goes_on_with);
        assert_eq!(run.stopped_on, None);
    }
}

/// Starts `workflow`, whose sessions wait, and stops it in the middle of the first that speaks.
async fn stopped_in_a_session(engine: &Engine, workflow: &str) -> RunView {
    let (says, mut said) = tokio::sync::mpsc::channel(1);
    engine.set_voice_sink(Arc::new(move |voice| drop(says.try_send(voice.run_id))));
    let request = request(workflow, &[]);
    let stop = async {
        let run = said.recv().await.expect("a session that speaks");
        engine.stop_run(&run, alice()).await.unwrap()
    };
    let (_, stopped) = tokio::join!(engine.start_run(&request, alice()), stop);
    assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:#?}");
    stopped
}

/// A run a person stopped in the middle of a session names it too, and goes on with another
/// model the same way.
///
/// Reached by: `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_run_stopped_in_the_middle_of_a_session_goes_on_with_another_model() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(ProtocolTestMode::WaitForSteerOrInterrupt);
    let stopped = stopped_in_a_session(&engine, "build").await;
    let on = stopped
        .stopped_on
        .clone()
        .expect("the session it stopped on");
    assert_eq!((on.step.as_str(), on.role.as_str()), ("build", "builder"));
    assert_eq!(on.model.unwrap().to_string(), "Opus 5.6 · High");

    let fulfills = ProtocolTestMode::AutoFulfill;
    engine.set_provider_factory(ProtocolTestProvider::factory(
        fulfills,
        TestProviderTrace::new(),
    ));
    let run = resume(&engine, &stopped, None, Some("claude-haiku-5-5"))
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(run.stopped_on, None);
    assert_eq!(
        ran(&run),
        [
            "build builder: Opus 5.6 high",
            "build builder: Haiku 5.5 high"
        ]
    );
}

/// The same resume sent again, before the run did anything, is one resume. The run records it once
/// and both get one answer, though the first one gave the run the versions it lacked of an agent profile,
/// and though the run no longer says which step it stopped on.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_same_resume_sent_again_is_one_resume() {
    let beside_a_gate = BUILD.to_owned()
        + "  approve: { kind: gate, options: [{ id: go }] }
  polish: { kind: agent, after: [approve, build], prompt: Polish it, outputs: { summary: text } }
";
    let project = Project::new(&[("gated", &beside_a_gate)]);
    for (agent_profile, model, goes_on_with) in [
        (Some("spare"), None, Some("GPT 6.3 Astra · Medium")),
        (None, Some("claude-haiku-5-5"), Some("Haiku 5.5 · High")),
        (None, None, None),
    ] {
        let engine = project.engine_before_codex_lists(ProtocolTestMode::WaitForSteerOrInterrupt);
        let stopped = stopped_in_a_session(&engine, "gated").await;
        offer(&engine, "codex", &[ASTRA, SOL]);
        let params = to_resume(&stopped, agent_profile, model);
        let resumes = || engine.commit_resume(&params, alice()).unwrap();

        let first = resumes();
        let model = first.model.as_ref().map(ToString::to_string);
        assert_eq!(model.as_deref(), goes_on_with);
        let recorded = events(&engine, &stopped);
        assert_eq!(resumes(), first);
        assert_eq!(events(&engine, &stopped), recorded, "{params:?}");
    }
}

/// A pick that nobody takes writes no pick, and is one resume all the same when it is sent again.
/// Whoever asks hears both times why nobody takes it.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_pick_nobody_takes_sent_again_is_one_resume() {
    let review_after_a_gate = r#"version: 1
defaults: { on_failure: { "*": ask } }
nodes:
  approve: { kind: gate, options: [{ id: go }] }
  review:
    kind: agent
    after: [approve]
    permissions: read
    roles: [reviewer, reviewer-alt]
    independence: model
    prompt: Review it
    outputs: { summary: text }
"#;
    let project = Project::new(&[("gated", review_after_a_gate)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let waits = start(&engine, "gated", &[]).await;
    let params = to_resume(&waits, None, Some(HAIKU));
    let resumes = || engine.commit_resume(&params, alice()).unwrap();

    let first = resumes();
    let kept = "review keeps its own models: its reviewers must not share one.";
    assert_eq!(
        (&first.model, &first.warnings[..]),
        (&None, &[kept.to_owned()][..])
    );
    let recorded = events(&engine, &waits);
    assert_eq!(resumes(), first);
    assert_eq!(events(&engine, &waits), recorded);
}

/// A resume can come again while the first one sets the run going, before the run did anything.
/// Somebody drives it by then, because of that very resume, so it is answered as the first one was
/// and not refused as another model or agent profile would be. A daemon that stopped in the middle of a
/// session left this run going with nobody at work.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launches.rs`
#[tokio::test]
async fn a_resume_sent_again_as_the_first_sets_the_run_going_gets_its_answer() {
    type Meanwhile = Box<dyn FnOnce() + Send>;
    for (agent_profile, model) in [(Some("spare"), None), (None, Some("claude-haiku-5-5"))] {
        let project = Project::new(&[("build", BUILD)]);
        let cut = project.engine(ProtocolTestMode::WaitForSteerOrInterrupt);
        let run = stop_the_daemon_in(&cut, start(&cut, "build", &[])).await;
        drop(cut);

        let meanwhile = Arc::new(Mutex::new(None::<Meanwhile>));
        let next = Arc::clone(&meanwhile);
        let engine = project.engine_that_tells_time(ProtocolTestMode::AutoFulfill, move || {
            let now = next.lock().unwrap().take();
            now.into_iter().for_each(|sends| sends());
        });
        offer(&engine, "codex", &[ASTRA, SOL]);
        let engine = Arc::new(engine);
        let params = to_resume(&engine.get_run(&run).unwrap(), agent_profile, model);
        let first = engine.commit_resume(&params, alice()).unwrap();

        let (answers, answered) = std::sync::mpsc::channel();
        let (at_the_daemon, again) = (Arc::clone(&engine), params.clone());
        *meanwhile.lock().unwrap() = Some(Box::new(move || {
            let asked = at_the_daemon.ask_for_models_of_a_resume(&again, false);
            let asked = asked.now_or_never().expect("the lists are there");
            let resumed = asked.and_then(|()| at_the_daemon.commit_resume(&again, alice()));
            answers.send(resumed).unwrap();
        }));
        engine.drive_run(&run, alice()).await.unwrap();
        assert_eq!(answered.recv().unwrap().unwrap(), first, "{params:?}");
        let resumed = |event: &&Event| matches!(event.body, EventBody::RunResumed { .. });
        let recorded = engine.events_for_run(&run).unwrap();
        assert_eq!(recorded.iter().filter(resumed).count(), 1, "{params:?}");
        assert_eq!(engine.get_run(&run).unwrap().status, RunStatus::Finished);
    }
}

/// Only the same resume sent again is judged where the first one found the run. A model that comes
/// after somebody else's resume hears that the run goes on, and not what it would have heard while
/// the run was stopped: whoever corrected that would be refused again.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/launches.rs`
#[tokio::test]
async fn a_model_sent_after_another_resume_hears_that_the_run_goes_on() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::WaitForSteerOrInterrupt);
    let stopped = stopped_in_a_session(&engine, "reviewed").await;
    let one_for_both = to_resume(&stopped, None, Some("review=claude-haiku-5-5"));
    let why = || {
        let checked = engine.launches_of_a_resume(&one_for_both).unwrap_err();
        let recorded = engine.commit_resume(&one_for_both, alice());
        assert_eq!(recorded.unwrap_err(), checked);
        checked.into_inner().rule.unwrap().into_string()
    };
    assert_eq!(why(), "reviewers_share_model");
    let plain = to_resume(&stopped, None, None);
    engine.commit_resume(&plain, alice()).unwrap();
    assert_eq!(why(), "run_not_stopped");
}

/// A resume sent again once a newer version came out asks for that one, so it is another resume.
/// A run that waits for an answer takes it, and one that goes on refuses it as it does any other
/// model. Neither says a model that the run does not go on with.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_resume_sent_again_after_a_new_version_is_another_one() {
    let project = Project::new(&[("build", BUILD), ("gated", GATED)]);
    let picks = |engine: &Engine, run: &RunView| {
        let params = to_resume(run, None, Some("build=opus"));
        let resumed = engine.commit_resume(&params, alice())?;
        Ok::<_, ProtocolError>(resumed.model.unwrap().id)
    };
    let newer = "claude-opus-5-7";

    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let waits = start(&engine, "gated", &[]).await;
    assert_eq!(picks(&engine, &waits).unwrap(), OPUS);
    let recorded = events(&engine, &waits);
    assert_eq!(picks(&engine, &waits).unwrap(), OPUS);
    assert_eq!(events(&engine, &waits), recorded);
    offer(&engine, "claude", &[newer, OPUS]);
    assert_eq!(picks(&engine, &waits).unwrap(), newer);
    let run = passes_its_gate(&engine, &waits).await;
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        [format!("build: {newer}")]
    );

    let engine = project.engine(ProtocolTestMode::WaitForSteerOrInterrupt);
    let goes_on = stopped_in_a_session(&engine, "build").await;
    assert_eq!(picks(&engine, &goes_on).unwrap(), OPUS);
    let recorded = events(&engine, &goes_on);
    offer(&engine, "claude", &[newer, OPUS]);
    let refused = picks(&engine, &goes_on).unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("run_not_stopped"));
    assert_eq!(events(&engine, &goes_on), recorded);
}

/// A run stopped while a failed step waits for its answer goes back to that question, so it says
/// no session a resume goes on with, and a resume that picks a model for that step is refused
/// with where to give it. The question still takes it.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_failure_that_waits_takes_the_model_with_its_answer() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    let stopped = engine.stop_run(&run.id, alice()).await.unwrap();
    assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:#?}");
    assert_eq!(stopped.stopped_on, None);
    assert!(failure(&engine, &stopped).stopped_on.is_some());

    let before = events(&engine, &run);
    for model in ["claude-haiku-5-5", "build=claude-haiku-5-5"] {
        let refused = resume(&engine, &stopped, None, Some(model))
            .await
            .expect_err(model);
        assert_eq!(refused.rule.as_deref(), Some("failure_waits"), "{model}");
        assert_eq!(
            refused.problem,
            "build failed and waits for an answer. Answer it with retry and the model."
        );
        assert_eq!(events(&engine, &run), before, "{model}");
    }

    let waits = resume(&engine, &stopped, None, None).await.unwrap();
    assert_eq!(waits.status, RunStatus::Waiting, "{waits:#?}");
    let run = answer(&engine, &waits, "retry", Some("claude-haiku-5-5"))
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run).last().unwrap(), "build builder: Haiku 5.5 high");

    // A model for the agent profile is for more than the failed step, so a resume keeps it.
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    let stopped = engine.stop_run(&run.id, alice()).await.unwrap();
    let of_the_agent_profile = Some("@builder=claude-haiku-5-5");
    let waits = resume(&engine, &stopped, None, of_the_agent_profile)
        .await
        .unwrap();
    assert_eq!(waits.status, RunStatus::Waiting, "{waits:#?}");
    let run = answer(&engine, &waits, "retry", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run).last().unwrap(), "build builder: Haiku 5.5 high");
}

/// What cannot go on is refused before anything is written: the run waits as it did, and says
/// what to do in the words a start uses.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_refused_model_changes_nothing_of_the_run() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["claude/haiku".into()],
        ..OrgPolicy::default()
    }));
    let before = events(&engine, &run);
    for (option, model, rule) in [
        ("retry", "opsu", "unknown_model"),
        ("retry", "claude-haiku-5-5:max", "effort_not_offered"),
        ("retry", "review=claude-haiku-5-5", "unknown_node"),
        ("retry", "@reviewer=claude-haiku-5-5", "unknown_role"),
        ("retry", "claude-opus-5-5", "policy_model_denied"),
        ("retry", "gpt-6.2-sol", "policy_provider_denied"),
        ("stop", "claude-haiku-5-5", "model_without_retry"),
    ] {
        let refused = answer(&engine, &run, option, Some(model))
            .await
            .expect_err(model);
        assert_eq!(refused.rule.as_deref(), Some(rule), "{model}: {refused:?}");
        assert_eq!(events(&engine, &run), before, "{model}");
    }

    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    let before = events(&engine, &run);
    for (agent_profile, model, rule) in [
        (None, "opsu", "unknown_model"),
        (None, "claude-opus-5-5", "policy_model_denied"),
        (None, "gpt-6.2-sol", "policy_provider_denied"),
        (Some("spare"), "claude-haiku-5-5", "model_and_agent_profile"),
    ] {
        let refused = resume(&engine, &stopped, agent_profile, Some(model))
            .await
            .expect_err(model);
        assert_eq!(refused.rule.as_deref(), Some(rule), "{model}: {refused:?}");
        assert_eq!(events(&engine, &run), before, "{model}");
    }
}

/// An organization can refuse several versions a stopped run fixed. A person repairs them one by
/// one, each when its step comes: the model they pick lets the run go on, and what the other
/// steps would run is judged at their launch, which opens no session on a refused model.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_run_whose_models_are_refused_is_repaired_one_step_at_a_time() {
    let two = "version: 1
defaults: { on_failure: { \"*\": ask } }
nodes:
  build: { kind: agent, role: builder, prompt: Build it, outputs: { summary: text } }
  check: { kind: agent, role: small, after: [build], prompt: Check it, outputs: { summary: text } }
";
    let project = Project::new(&[("two", two)]);
    project.configure(&format!(
        "{AGENT_PROFILES}  small: {{ provider: claude, model: haiku }}\n"
    ));
    let engine = project.engine(quota_spent(1));
    offer(
        &engine,
        "claude",
        &[
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-haiku-5-5",
            "claude-haiku-5-4",
        ],
    );
    let run = start(&engine, "two", &[]).await;
    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["claude-opus-5-5".into(), "claude-haiku-5-4".into()],
        ..OrgPolicy::default()
    }));
    let before = events(&engine, &run);
    let refused = answer(&engine, &run, "retry", None).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("policy_model_denied"));
    assert_eq!(events(&engine, &run), before);

    let run = answer(&engine, &run, "retry", Some("opus")).await.unwrap();
    let asked = failure(&engine, &run);
    assert_eq!(asked.node.as_str(), "check");
    assert!(asked.question.contains("claude-haiku-5-5"), "{asked:#?}");
    let run = answer(&engine, &run, "retry", Some("haiku")).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "build builder: Opus 5.6 high",
            "build builder: Opus 5.5 high",
            "check small: Haiku 5.4 medium",
        ],
        "no session opened on a refused model"
    );
}

/// An answer sent again is the same one while it asks for the same model in the same words,
/// whatever its provider lists and the organization allows by then. Another model is another
/// answer, whoever sends it, and is told that the first one stands.
///
/// Reached by: `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_answer_sent_again_with_another_model_is_another_answer() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    let decision_id = failure(&engine, &run).id;
    let send = |model: Option<&str>| DecisionResolveParams {
        run_id: run.id.clone(),
        decision_id: decision_id.clone(),
        option: OptionId::parse("retry").unwrap(),
        text: None,
        answers: BTreeMap::new(),
        notes: Vec::new(),
        model: model.map(|text| text.parse().unwrap()),
        expected_revision: None,
        outside_plan: None,
    };
    let run = engine.resolve_decision(&send(Some("opus")), alice()).await;
    let run = run.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let before = events(&engine, &run);
    let changes: [&dyn Fn(); 3] = [
        &|| (),
        &|| offer(&engine, "claude", &["claude-opus-5-7", "claude-opus-5-6"]),
        &|| {
            engine.set_active_policy(Some(OrgPolicy {
                models_allow: vec!["claude/haiku".into()],
                ..OrgPolicy::default()
            }));
        },
    ];
    for change in changes {
        change();
        for (model, same) in [
            (Some("opus"), true),
            (Some("claude-opus-5-6"), false),
            (Some("opus:low"), false),
            (Some("codex/opus"), false),
            (None, false),
        ] {
            let again = engine.resolve_decision(&send(model), alice()).await;
            let rule = again.err().and_then(|refused| refused.into_inner().rule);
            let expected = (!same).then_some("decision_already_resolved");
            assert_eq!(rule.as_deref(), expected, "{model:?}");
        }
    }
    assert_eq!(events(&engine, &run), before);
}

/// Reviewers that must differ cannot be given the same model: the report says which ones and
/// which step, and the start is refused with the same words.
///
/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn reviewers_that_must_differ_never_share_a_model() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let same = request("reviewed", &["review@reviewer-alt=claude-opus-5-6"]);
    let said = "reviewer and reviewer-alt would both use Opus 5.6 in review, and this step asks \
                for different models.";
    let report = preflight(&engine, &same);
    let issues: Vec<_> = report.issues.iter().map(|each| &each.message).collect();
    assert_eq!(issues, [said]);
    let refused = engine.start_run(&same, alice()).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("reviewers_share_model"));
    assert!(refused.problem.starts_with(said), "{refused:?}");
    assert!(engine.list_runs().unwrap().is_empty());
}

/// Two reviews by one model are one review, whatever each reviewer was asked to run. The step says
/// which two, and the first one keeps its review: the other runs again, on its own model when its
/// CLI stays on it, or on another that the person picks.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn two_reviews_that_ended_on_one_model_do_not_count_as_two() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let picks = [("reviewer", "Opus 5.6"), ("reviewer-alt", "Opus 5.5")];
    let start_with = ["review@reviewer-alt=claude-opus-5-5"];
    for (picked, says) in [
        (None, saying("claude", vec![answers("claude-opus-5-5")])),
        (
            Some("codex/gpt-6.2-sol"),
            saying("codex", vec![answers("gpt-6.2-sol")]),
        ),
    ] {
        let engine = project.engine(saying("claude", vec![answers(HAIKU)]));
        let run = start(&engine, "reviewed", &start_with).await;
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        let asks = failure(&engine, &run);
        // They run at once, so either one can be done last, and that one runs again.
        let last = asks.stopped_on.unwrap().role;
        let its_own = |(role, _): &&(&str, &str)| last.as_str() == *role;
        let (_, own) = picks.iter().find(its_own).unwrap();
        let (first, _) = picks.iter().find(|pick| !its_own(pick)).unwrap();
        assert_eq!(
            asks.question,
            format!(
                "review failed: both {first} and {last} ran on Haiku 5.5, and this step asks for \
                 different models."
            )
        );

        from_here_on(&engine, says);
        let run = answer(&engine, &run, "retry", picked).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        let sessions = ran(&run);
        assert_eq!(sessions.len(), 4, "only one reviewer runs again");
        let runs = if picked.is_some() { "GPT 6.2 Sol" } else { own };
        assert_eq!(sessions[3], format!("review {last}: {runs} medium"));
    }
}

/// A review that a restart cut is made again from its start, so it counts for the model that makes
/// it again, and not for the one its CLI had put there before.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/cut.rs`
#[tokio::test]
async fn a_review_made_again_is_of_the_model_that_makes_it_again() {
    let build = "  build: { kind: agent, prompt: Build it, outputs: { summary: text } }\n";
    let alone = REVIEWED
        .replace(build, "")
        .replace("    after: [build]\n", "");
    let project = Project::new(&[("reviewed", &alone)]);
    project.configure(&AGENT_PROFILES.replace(
        "reviewer-alt: { provider: codex, model: gpt-astra }",
        "reviewer-alt: { provider: antigravity, model: claude-haiku-5-5 }",
    ));
    let cut = ProtocolTestMode::Saying {
        provider: "claude".to_owned(),
        turns: vec![SaidInTurn {
            before_its_work: vec![moves(OPUS, HAIKU, Some(RelayCause::Down))],
            work: TurnWork::WaitForInterrupt,
            ..SaidInTurn::default()
        }],
    };
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    offer(&engine, "antigravity", &[HAIKU]);
    apart(&engine, cut, saying("antigravity", vec![answers(HAIKU)]));
    let is_due = |events: &[Event]| {
        let has = |it: fn(&EventBody) -> bool| events.iter().any(|event| it(&event.body));
        has(|body| matches!(body, EventBody::ReviewCompleted { .. }))
            && has(
                |body| matches!(body, EventBody::SessionModelResolved { said, .. } if said.instead_of.is_some()),
            )
    };
    let work = request("reviewed", &[]);
    let (_, run) = tokio::join!(engine.start_run(&work, alice()), async {
        let run = once(&engine, is_due).await;
        engine.let_go_of_the_runs().await;
        run
    });
    drop(engine);

    let engine = project.engine(saying("claude", vec![answers(OPUS)]));
    let run = goes_on_by_itself(&engine, &run).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let mut reviews: Vec<_> = run.sessions.iter().map(others_of).zip(ran(&run)).collect();
    reviews.sort();
    let mut expected = [
        (
            vec!["runs Haiku 5.5 for Opus 5.6, no answer".to_owned()],
            "review reviewer: Opus 5.6 medium".to_owned(),
        ),
        (vec![], "review reviewer: Opus 5.6 medium".to_owned()),
        (
            vec![],
            "review reviewer-alt: Claude Haiku 5.5 medium".to_owned(),
        ),
    ];
    expected.sort();
    assert_eq!(reviews, expected);
}

/// Of two reviews by one model, the one to make again is that of the reviewer whose CLI moved to
/// it: the other one ran the model it was asked for, and would run it again.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn the_reviewer_whose_cli_moved_is_the_one_that_runs_again() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(saying("claude", vec![answers(HAIKU)]));
    let picks = ["review@reviewer-alt=claude-haiku-5-5"];
    let run = start(&engine, "reviewed", &picks).await;
    let asks = failure(&engine, &run);
    assert_eq!(asks.stopped_on.unwrap().role.as_str(), "reviewer");
    assert_eq!(
        asks.question,
        "review failed: both reviewer-alt and reviewer ran on Haiku 5.5, and this step asks for \
         different models."
    );
    from_here_on(&engine, saying("claude", vec![answers(OPUS)]));
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let last = ran(&run).pop().unwrap();
    assert_eq!(last, "review reviewer: Opus 5.6 medium");
}

/// Two reviewers must run two models, and a name nobody can place can be either one's: a review by
/// it does not count, whether its CLI started there or moved to it.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/domain/src/session_model.rs`
#[tokio::test]
async fn a_review_by_a_model_nobody_can_place_does_not_count() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    apart(
        &engine,
        saying("claude", vec![moves(OPUS, "corp-small", None)]),
        saying("codex", vec![answers("gpt-6.3-astra")]),
    );
    let run = start(&engine, "reviewed", &[]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let events = events(&engine, &run);
    let failures = events.iter().filter_map(|event| match &event.body {
        EventBody::NodeFailed { failure, .. } => Some(failure),
        _ => None,
    });
    let nobody_knows = Failure::Independence {
        reason: "Yunta cannot tell which model reviewer ran on, and this step asks for different \
                 models."
            .to_owned(),
    };
    assert_eq!(failures.collect::<Vec<_>>(), [&nobody_knows]);
}

/// A review that finished stays, so its reviewer is what it ran, for the answer and for the
/// launch after it: a pick for the whole step, or for the agent profile two reviewers share, is for the
/// one that stopped. The other keeps its own model when the step runs again, so the two still
/// differ then.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_pick_leaves_a_reviewer_that_finished_as_it_was() {
    // The double says no model of its own, and a review by another model waits for it.
    let reviewed = REVIEWED.replace("independence: model", "independence: provider");
    let twins = reviewed.replace("[reviewer, reviewer-alt]", "[reviewer, reviewer]");
    let project = Project::new(&[("reviewed", &reviewed), ("twins", &twins)]);
    let codex = "@review-2=codex/gpt-6.3-astra";
    for (workflow, picks, covers, alone, last) in [
        (
            "reviewed",
            vec![],
            "review=codex/gpt-6.2-sol",
            "@reviewer=claude-haiku-5-5",
            "review reviewer-alt: GPT 6.2 Sol medium",
        ),
        (
            "twins",
            vec![format!("review{codex}")],
            "@reviewer=codex/gpt-6.2-sol",
            "review@review-1=claude-haiku-5-5",
            "review reviewer: GPT 6.2 Sol medium",
        ),
    ] {
        let picks: Vec<&str> = picks.iter().map(String::as_str).collect();
        let message = "you hit your limit".to_owned();
        let engine = project.engine(refused_by(
            "codex",
            SessionFailureCause::QuotaExhausted { message },
        ));
        let run = start(&engine, workflow, &picks).await;
        from_here_on(&engine, ProtocolTestMode::AutoFulfill);

        let before = events(&engine, &run);
        let refused = answer(&engine, &run, "retry", Some(alone))
            .await
            .unwrap_err();
        assert_eq!(refused.rule.as_deref(), Some("review_finished"));
        assert_eq!(events(&engine, &run), before);

        let run = answer(&engine, &run, "retry", Some(covers)).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(ran(&run).last().unwrap(), last);
        let kept = events(&engine, &run)
            .into_iter()
            .filter(|event| matches!(event.body, EventBody::ModelPicked { .. }));
        assert_eq!(kept.count(), 1, "only the reviewer that stopped gets one");
    }
}

/// A model its provider refused is said with the stop, so no screen proposes it again: the one the
/// session had and the ones a person tried since. One that ran later is refused no more.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/render/src/next_model.rs`, `web/src/features/models/nextModel.ts`
#[tokio::test]
async fn a_stop_says_which_models_a_provider_refused() {
    let project = Project::new(&[("build", BUILD)]);
    let message = "the account does not have it".to_owned();
    let refuses = || {
        let message = message.clone();
        refused_by("claude", SessionFailureCause::RefusedModel { message })
    };
    let engine = project.engine(refuses());
    let refused = |run: &RunView| -> Vec<String> {
        let stopped = failure(&engine, run).stopped_on.expect("a session stopped");
        stopped
            .refused
            .into_iter()
            .map(|model| model.name)
            .collect()
    };
    let run = start(&engine, "build", &[]).await;
    assert_eq!(refused(&run), ["Opus 5.6"]);
    let haiku = Some("claude-haiku-5-5");
    let run = answer(&engine, &run, "retry", haiku).await.unwrap();
    assert_eq!(refused(&run), ["Opus 5.6", "Haiku 5.5"]);
    from_here_on(&engine, quota_spent(1));
    let run = answer(&engine, &run, "retry", haiku).await.unwrap();
    assert_eq!(
        refused(&run),
        ["Opus 5.6"],
        "its account is out of quota now"
    );
}

/// A CLI can put another model in the place of the one it was asked for, and then that one can be
/// refused too. A stop says every model that would meet the same end again, so no screen proposes
/// one: whoever ran as the session ended, and the ones before it that the provider does not have or
/// that did not take a request of this step. One that was only overloaded can go on. Each has the
/// ID of its provider's list, whatever its CLI calls it.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/domain/src/session_model.rs`, `crates/render/src/next_model.rs`, `web/src/features/models/nextModel.ts`
#[tokio::test]
async fn a_stop_says_every_model_that_did_not_take_the_work() {
    use RelayCause::{Flagged, Overloaded, Unavailable};
    use TurnWork::{Fulfill, NoSuchModel, Refused};
    const SONNET: &str = "claude-sonnet-5-6";
    let dated = "claude-haiku-5-5-20260929";
    let [all, opus_alone] = ["claude/*", OPUS];
    for (moved, work, allowed, refused) in [
        (
            vec![moves(OPUS, HAIKU, Some(Overloaded))],
            Refused,
            all,
            vec![HAIKU],
        ),
        (
            vec![moves(OPUS, dated, Some(Overloaded))],
            NoSuchModel,
            all,
            vec![HAIKU],
        ),
        (
            vec![moves(OPUS, HAIKU, Some(Flagged))],
            Refused,
            all,
            vec![OPUS, HAIKU],
        ),
        // The organization stopped the session, and Opus 5.6 is not on the account all the same.
        (
            vec![moves(OPUS, HAIKU, Some(Unavailable))],
            Fulfill,
            opus_alone,
            vec![OPUS],
        ),
        (
            vec![moves(OPUS, HAIKU, Some(Overloaded))],
            Fulfill,
            opus_alone,
            vec![],
        ),
        // Opus 5.6 answered again after it.
        (
            vec![moves(OPUS, HAIKU, Some(Flagged)), answers(OPUS)],
            NoSuchModel,
            all,
            vec![OPUS],
        ),
        // The last time, its CLI put another one in its place for no reason it gave.
        (
            vec![
                moves(OPUS, HAIKU, Some(Unavailable)),
                answers(OPUS),
                answers(SONNET),
            ],
            Refused,
            all,
            vec![SONNET],
        ),
    ] {
        let case = format!("{moved:?}, then {work:?}, under {allowed}");
        let project = Project::new(&[("build", BUILD)]);
        let engine = project.engine(ProtocolTestMode::Saying {
            provider: "claude".to_owned(),
            turns: vec![SaidInTurn {
                before_its_work: moved,
                work,
                ..SaidInTurn::default()
            }],
        });
        only(&engine, &[allowed]);
        let run = start(&engine, "build", &[]).await;
        let stopped = failure(&engine, &run).stopped_on.unwrap();
        let ids: Vec<_> = stopped.refused.iter().map(|it| it.id.as_str()).collect();
        assert_eq!(ids, refused, "{case}");
    }
}

/// A model for a run that stopped on one of several reviewers of an agent profile is for every session of
/// that agent profile from there on, its other reviewers and later steps included, so an account without
/// quota is one decision. Only where they must differ is it for that reviewer alone.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/live_models.rs`
#[tokio::test]
async fn a_model_to_go_on_with_is_for_every_reviewer_that_may_share_it() {
    let twins = REVIEWED
        .replace("[reviewer, reviewer-alt]", "[reviewer, reviewer]")
        .replace("    independence: model\n", "")
        + "  polish: { kind: agent, role: reviewer, after: [review], prompt: Polish it, outputs: { summary: text } }\n";
    let must_differ = twins.replace(
        "[reviewer, reviewer]\n",
        "[reviewer, reviewer]\n    independence: provider\n",
    );
    let project = Project::new(&[("twins", &twins), ("differ", &must_differ)]);
    let message = "you hit your limit".to_owned();
    let engine = project.engine(refused_by(
        "claude",
        SessionFailureCause::QuotaExhausted { message },
    ));
    let build = "@builder=codex/gpt-6.2-sol";
    let run = start(&engine, "twins", &[build]).await;
    assert_eq!(failure(&engine, &run).stopped_on.unwrap().review_role, None);
    let run = answer(&engine, &run, "retry", Some("codex/gpt-6.3-astra"))
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    let went_on = ran(&run);
    let last: Vec<&str> = went_on.iter().rev().take(3).map(String::as_str).collect();
    let review = "review reviewer: GPT 6.3 Astra medium";
    let polish = "polish reviewer: GPT 6.3 Astra medium";
    assert_eq!(last, [polish, review, review], "{went_on:?}");

    let picks = [build, "review@review-2=codex/gpt-6.3-astra"];
    let run = start(&engine, "differ", &picks).await;
    let role = failure(&engine, &run).stopped_on.unwrap().review_role;
    assert_eq!(role.as_ref().map(AgentName::as_str), Some("review-1"));
}

/// `rebind` takes what the configuration says now, so it drops the model picked before for that
/// agent profile, and the run fixes the version the new rule stands for then.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn a_rebind_drops_the_model_picked_for_its_agent_profile() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &["claude-haiku-5-5"]).await;
    project.configure(&AGENT_PROFILES.replace(
        "builder: { provider: claude, model: opus, effort: high }",
        "builder: { provider: codex, model: gpt-astra }",
    ));
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "build builder: Haiku 5.5 high",
            "build builder: GPT 6.3 Astra medium"
        ]
    );
    let events = events(&engine, &run);
    let rebound: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::AgentProfileRebound {
                agent_profile,
                versions,
                ..
            } => versions[agent_profile]
                .own
                .as_ref()
                .map(ToString::to_string),
            _ => None,
        })
        .collect();
    assert_eq!(rebound, ["GPT 6.3 Astra · Medium"]);
}

/// Why the open failure of `run` does not offer `rebind`, or `None` when it does.
fn rebind_withheld(engine: &Engine, run: &RunView) -> Option<String> {
    let mut menu = failure(engine, run).menu.into_iter();
    let rebind = menu
        .find(|entry| entry.option.as_str() == "rebind")
        .unwrap();
    assert_eq!(rebind.offered, rebind.not_offered_reason.is_none());
    rebind.not_offered_reason
}

/// A run can start before a CLI lists its models. The agent profile a person resumes it with stands for
/// the version listed at that moment, whether it names a family, leaves the model to its provider
/// or is that provider's bare name. The run says that version, and a retry and a restart launch
/// it again whatever came out meanwhile. An organization that allows only that version allows it.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/launches.rs`, `crates/engine/src/model_picks.rs`, `crates/domain/src/model.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn a_run_fixes_the_version_of_the_agent_profile_a_resume_names() {
    for (agent_profile, limited) in ["spare", "plain", "codex"]
        .into_iter()
        .flat_map(|agent_profile| [(agent_profile, false), (agent_profile, true)])
    {
        let project = Project::new(&[("build", BUILD)]);
        project.configure(
            "version: 1\nagent_profiles:\n  builder: { provider: claude, model: opus, effort: high }\n  \
             spare: { provider: codex, model: gpt-astra }\n  plain: { provider: codex }\n",
        );
        let started = |mode: ProtocolTestMode| {
            let engine = project.engine_before_codex_lists(mode);
            if limited {
                only(&engine, &[OPUS, ASTRA]);
            }
            engine
        };
        let engine = started(quota_spent(2));
        let run = start(&engine, "build", &[]).await;
        let stopped = answer(&engine, &run, "stop", None).await.unwrap();

        offer(&engine, "codex", &[ASTRA, SOL]);
        let run = resume(&engine, &stopped, Some(agent_profile), None).await;
        let run =
            run.unwrap_or_else(|refused| panic!("{agent_profile}, limited {limited}: {refused:?}"));
        let says = format!("{agent_profile}: GPT 6.3 Astra · Medium");
        assert_eq!(seats(&run, "build"), [says], "limited {limited}");
        let sees = failure(&engine, &run).stopped_on.unwrap().model.unwrap();
        assert_eq!(sees.id, ASTRA);

        let newer = ["gpt-6.4-astra", ASTRA];
        offer(&engine, "codex", &newer);
        from_here_on(&engine, ProtocolTestMode::WaitForSteerOrInterrupt);
        stop_the_daemon_in(&engine, answer(&engine, &run, "retry", None)).await;
        drop(engine);
        let engine = started(ProtocolTestMode::AutoFulfill);
        offer(&engine, "codex", &newer);
        let run = goes_on_by_itself(&engine, &run.id).await;
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        let astra = "build: gpt-6.3-astra";
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            ["build: claude-opus-5-6", astra, astra, astra],
            "{agent_profile}, limited {limited}"
        );
    }
}

/// A resume with an agent profile fixes the versions the run lacks, of that agent profile and of everyone in its
/// line, and moves none it had fixed.
///
/// Reached by: `crates/domain/src/model.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn a_resume_fixes_the_line_of_its_agent_profile_and_moves_nothing() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure(
        "version: 1
agent_profiles:
  builder: { provider: claude, model: haiku }
  spare: { provider: claude, model: opus, fallback: [codex/gpt-astra:low, last] }
  last: { provider: codex, model: gpt-sol }
",
    );
    let engine = project.engine_before_codex_lists(ProtocolTestMode::AlwaysQuotaExhausted);
    let run = start(&engine, "build", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();

    offer(&engine, "claude", &["claude-opus-5-7", OPUS, HAIKU]);
    offer(&engine, "codex", &[ASTRA, SOL]);
    let run = resume(&engine, &stopped, Some("spare"), None)
        .await
        .unwrap();
    let line = [
        "build spare: Opus 5.6 medium",
        "build spare: GPT 6.3 Astra low",
        "build last: GPT 6.2 Sol medium",
    ];
    assert_eq!(ran(&run)[1..], line);

    offer(&engine, "codex", &["gpt-6.4-astra", "gpt-6.4-sol"]);
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(ran(&run)[4..], line);
}

/// A rebind gives its agent profile the versions listed at that moment, and fixes those the run lacks of
/// an agent profile that the new list names, which did not change itself.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/model_picks.rs`, `crates/domain/src/model.rs`, `crates/domain/src/fold.rs`
#[tokio::test]
async fn a_rebind_fixes_what_the_run_lacks_of_the_agent_profiles_in_the_list() {
    let project = Project::new(&[("build", BUILD)]);
    let listing = |next: &str| {
        project.configure(&format!(
            "version: 1\nagent_profiles:\n  builder: {{ provider: claude, model: opus, fallback: [{next}] }}\n  \
             spare: {{ provider: codex, model: gpt-astra }}\n"
        ));
    };
    listing("");
    let engine = project.engine_before_codex_lists(quota_spent(1));
    let run = start(&engine, "build", &[]).await;

    listing("spare");
    offer(&engine, "claude", &["claude-opus-5-7", OPUS]);
    offer(&engine, "codex", &[ASTRA, SOL]);
    from_here_on(&engine, quota_spent(2));
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    let line = ["build: claude-opus-5-7", "build: gpt-6.3-astra"];
    assert_eq!(asked_of_the_clis(&engine, &run)[1..], line);

    offer(&engine, "codex", &["gpt-6.4-astra", ASTRA]);
    from_here_on(&engine, quota_spent(1));
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(asked_of_the_clis(&engine, &run)[3..], line);
}

/// A version nobody says stops a resume with an agent profile and a rebind as it stops a start, before
/// anything is written. The question still offers `rebind`, because its answer asks the CLIs for
/// the lists first.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn a_version_nobody_says_stops_what_a_person_gives_a_live_run() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine_before_codex_lists(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    let before = events(&engine, &run);
    let astra = (
        "Codex has not listed its models, so the newest GPT Astra is not known.".to_string(),
        "Pick a version, or look for new models and try again.".to_string(),
    );
    let refused = |answered: Result<RunView, ProtocolError>| {
        let refusal = answered.map(|run| ran(&run)).unwrap_err();
        assert_eq!(refusal.rule.as_deref(), Some("models_not_listed"));
        let refusal = refusal.into_inner();
        (refusal.problem, refusal.fix.unwrap_or_default())
    };

    project.configure(&AGENT_PROFILES.replace(
        "builder: { provider: claude, model: opus, effort: high }",
        "builder: { provider: codex, model: gpt-astra }",
    ));
    assert_eq!(rebind_withheld(&engine, &run), None);
    let said = refused(answer(&engine, &run, "rebind", None).await);
    assert_eq!(said, astra);
    assert_eq!(events(&engine, &run), before);

    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    let before = events(&engine, &run);
    for agent_profile in ["spare", "backed"] {
        let said = refused(resume(&engine, &stopped, Some(agent_profile), None).await);
        assert_eq!(said, astra, "{agent_profile}");
    }
    only(&engine, &[OPUS, ASTRA]);
    let said = refused(resume(&engine, &stopped, Some("codex"), None).await);
    assert_eq!(
        said,
        (
            "Codex has not listed its models, so its default is not known.".to_string(),
            "Pick a version, or look for new models and try again.".to_string(),
        )
    );
    assert_eq!(events(&engine, &run), before);
}

/// The agent profile a request puts in a step of a call is the one a rebind changes there. The one the
/// called workflow names runs nothing of it, so a change of that one is no change.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/live_models.rs`
#[tokio::test]
async fn a_rebind_inside_a_call_is_of_the_agent_profile_the_step_runs_on() {
    let calls = "version: 1\nnodes:\n  first: { kind: call, workflow: build }\n";
    let project = Project::new(&[("build", BUILD), ("calls", calls)]);
    let engine = project.engine(quota_spent(1));
    let request = RunRequest {
        agent_profiles: BTreeMap::from([(
            "first/build".to_owned(),
            AgentName::parse("spare").unwrap(),
        )]),
        ..request("calls", &[])
    };
    let run = engine.start_run(&request, alice()).await.unwrap();
    let builder = "builder: { provider: claude, model: opus, effort: high }";
    let unused = AGENT_PROFILES.replace(builder, "builder: { provider: claude, model: haiku }");

    project.configure(&unused);
    let refused = answer(&engine, &run, "rebind", None).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("rebind_unchanged"));

    project.configure(&unused.replace(
        "spare: { provider: codex, model: gpt-astra }",
        "spare: { provider: codex, model: gpt-sol }",
    ));
    let drift = failure(&engine, &run).config_drift.expect("a new spare");
    let changed: Vec<&str> = (drift.agent_profiles.iter())
        .map(|change| change.agent_profile.as_str())
        .collect();
    assert_eq!(changed, ["spare"]);
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "first/build spare: GPT 6.3 Astra medium",
            "first/build spare: GPT 6.2 Sol medium"
        ]
    );
}

/// What a start refuses of an agent profile's definition, a rebind to it refuses in the same words before
/// the run moves, and the question says it instead of offering it: a list that names nobody, a
/// level written wrong in one, and reviewers that would share a model.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn a_rebind_a_start_would_refuse_is_withheld() {
    let builder = "builder: { provider: claude, model: opus, effort: high }";
    let reviewer = "reviewer-alt: { provider: codex, model: gpt-astra }";
    for (workflow, spent, was, is, rule) in [
        (
            "build",
            "claude",
            builder,
            "builder: { provider: claude, model: opus, fallback: [opsu] }",
            "unknown_provider",
        ),
        (
            "build",
            "claude",
            builder,
            "builder: { provider: claude, model: haiku, fallback: [\"claude/opus:hgih\"] }",
            "effort_not_offered",
        ),
        (
            "reviewed",
            "codex",
            reviewer,
            "reviewer-alt: { provider: claude, model: opus }",
            "reviewers_share_model",
        ),
    ] {
        let project = Project::new(&[("build", BUILD), ("reviewed", REVIEWED)]);
        let message = "You've hit your limit".to_owned();
        let engine = project.engine(refused_by(
            spent,
            SessionFailureCause::QuotaExhausted { message },
        ));
        let run = start(&engine, workflow, &[]).await;
        let before = events(&engine, &run);

        project.configure(&AGENT_PROFILES.replace(was, is));
        let started = engine.start_run(&request(workflow, &[]), alice()).await;
        let of_a_start = started.map(|run| ran(&run)).unwrap_err();
        assert_eq!(of_a_start.rule.as_deref(), Some(rule));
        let withheld = rebind_withheld(&engine, &run);
        assert_eq!(withheld.as_ref(), Some(&of_a_start.problem), "{is}");
        let refused = answer(&engine, &run, "rebind", None).await;
        let refused = refused.map(|run| ran(&run)).unwrap_err();
        assert_eq!(
            (&refused.rule, &refused.problem, &refused.fix),
            (&of_a_start.rule, &of_a_start.problem, &of_a_start.fix),
            "{is}"
        );
        assert_eq!(events(&engine, &run), before);
    }
}

/// What follows a listed model in an entry of a list was meant as its level, so an entry with a
/// level written wrong is refused as a pick is, before its text reaches a CLI as an ID. An entry
/// of a provider with no list says nothing, because an ID may hold a `:` of its own.
///
/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/live_models.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn a_level_written_wrong_in_a_list_is_refused_as_in_a_pick() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let levels = "Use Low, Medium or High.";
    for (next, refused) in [
        (
            "claude/opus:hgih",
            Some("builder falls back to `claude/opus:hgih`, and Opus 5.6 has no Hgih."),
        ),
        (
            "codex/gpt-6.2-sol:hgih",
            Some("builder falls back to `codex/gpt-6.2-sol:hgih`, and GPT 6.2 Sol has no Hgih."),
        ),
        ("local/llama3:8b", None),
        ("claude/opus:low", None),
    ] {
        project.configure(&format!(
            "version: 1\nproviders: {{ local: {{ acp: [local-agent] }} }}\nagent_profiles:\n  \
             builder: {{ provider: claude, model: haiku, fallback: [\"{next}\"] }}\n"
        ));
        let report = preflight(&engine, &request("build", &[]));
        let said = report.issues.iter().find_map(|issue| match &issue.kind {
            PreflightIssueKind::Provider { issue: rule, .. } if rule == "effort_not_offered" => {
                Some((issue.message.as_str(), issue.fix.as_str()))
            }
            _ => None,
        });
        assert_eq!(said, refused.map(|message| (message, levels)), "{next}");
        let Some(message) = refused else { continue };
        assert_eq!(
            report.warnings, [""; 0],
            "it is not passed as it is written"
        );
        let started = engine.start_run(&request("build", &[]), alice()).await;
        let started = started.map(|run| ran(&run)).unwrap_err();
        assert_eq!(started.rule.as_deref(), Some("effort_not_offered"));
        assert_eq!(started.problem, message);
        assert_eq!(started.fix.as_deref(), Some(levels));
    }

    project.configure(
        "version: 1
agent_profiles:
  builder: { provider: claude, model: haiku }
  spare: { provider: codex, model: gpt-astra, fallback: [\"claude/opus:hgih\"] }
",
    );
    let run = start(&engine, "build", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    let before = events(&engine, &run);
    let resumed = resume(&engine, &stopped, Some("spare"), None).await;
    let resumed = resumed.map(|run| ran(&run)).unwrap_err();
    assert_eq!(resumed.rule.as_deref(), Some("effort_not_offered"));
    assert_eq!(events(&engine, &run), before);
}

/// A model is enough for an agent profile nobody configured: the run defines it for itself, and the
/// configuration's own agent profiles stay as they are.
///
/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`
#[tokio::test]
async fn a_picked_model_defines_an_agent_profile_nobody_configured() {
    let asks = BUILD.replace("role: builder", "role: scribe");
    let project = Project::new(&[("scribe", &asks)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let without = preflight(&engine, &request("scribe", &[]));
    assert!(!without.ok(), "{without:#?}");

    let picked = preflight(&engine, &request("scribe", &["@scribe=claude-haiku-5-5"]));
    assert!(picked.ok(), "{picked:#?}");
    let declared: Vec<_> = picked
        .execution
        .agent_profiles
        .iter()
        .map(|each| &each.name)
        .collect();
    assert!(declared.iter().all(|name| name.as_str() != "scribe"));
    let run = start(&engine, "scribe", &["@scribe=claude-haiku-5-5"]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run), ["build scribe: Haiku 5.5 medium"]);
}

/// A step inside a called workflow is named by its path, and only that call goes with the
/// model picked for it.
///
/// Reached by: `crates/engine/src/reach.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_pick_names_a_step_inside_a_called_workflow() {
    let calls = "version: 1\nnodes:\n  first: { kind: call, workflow: build }\n  second: { kind: call, workflow: build, after: [first] }\n";
    let project = Project::new(&[("build", BUILD), ("twice", calls)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let report = preflight(
        &engine,
        &request("twice", &["second/build=claude-haiku-5-5"]),
    );
    assert!(report.ok(), "{report:#?}");
    let picked: Vec<_> = (report.execution.steps.iter())
        .map(|step| (step.path.as_str(), step.seats[0].picked.is_some()))
        .collect();
    assert_eq!(picked, [("first/build", false), ("second/build", true)]);
    let run = start(&engine, "twice", &["second/build=claude-haiku-5-5"]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "first/build builder: Opus 5.6 high",
            "second/build builder: Haiku 5.5 high"
        ]
    );
}

/// `agy` is the program of Antigravity, and an agent profile can write that name. The lists and the
/// organization have the provider by its own, so every view says that one, and a policy that
/// allows it lets the run go on.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn an_agent_profile_can_write_another_name_of_its_provider() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure(
        "version: 1\nagent_profiles:\n  builder: { provider: agy, model: gemini-neon }\n",
    );
    let engine = project.engine(quota_spent(1));
    offer(&engine, "antigravity", &["gemini-4-neon"]);
    let allow = |provider: &str| {
        engine.set_active_policy(Some(OrgPolicy {
            providers_allow: vec![provider.to_owned()],
            ..OrgPolicy::default()
        }));
    };
    allow("antigravity");

    let report = preflight(&engine, &request("build", &[]));
    assert!(report.ok(), "{report:#?}");
    let builder = &report.execution.agent_profiles[0];
    let model = builder.model.as_ref().expect("a listed version");
    assert_eq!(builder.provider.as_str(), "antigravity");
    assert_eq!(model.provider, builder.provider);

    let run = start(&engine, "build", &[]).await;
    let stopped = |run: &RunView| {
        let stopped = failure(&engine, run).stopped_on.expect("a session");
        let model = stopped.model.expect("a known version");
        (stopped.provider.to_string(), model.provider.to_string())
    };
    let own = || ("antigravity".to_owned(), "antigravity".to_owned());
    assert_eq!(stopped(&run), own());

    project.configure("version: 1\n");
    let run = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run), ["build builder: Gemini 4 Neon medium"; 2]);
}

/// An organization that allows exact versions says nothing yet of a rule whose provider listed
/// none: the check asks for the list instead of refusing what a start would launch.
///
/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`, `crates/domain/src/policy.rs`
#[tokio::test]
async fn a_rule_nobody_listed_a_version_for_waits_for_the_list() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure(
        "version: 1\nproviders: { team: { cli: claude } }\n\
         agent_profiles:\n  builder: { provider: team, model: opus }\n",
    );
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    engine.set_active_policy(Some(OrgPolicy {
        models_allow: vec!["claude-opus-5-6".to_owned()],
        ..OrgPolicy::default()
    }));
    let request = request("build", &[]);
    let report = preflight(&engine, &request);
    let said: Vec<&str> = report
        .issues
        .iter()
        .map(|issue| match &issue.kind {
            PreflightIssueKind::Provider { issue, .. } => issue.as_str(),
            _ => panic!("{issue:#?}"),
        })
        .collect();
    assert_eq!(said, ["models_not_listed"]);
    let builder = &report.execution.agent_profiles[0];
    assert!(builder.blocked.is_empty(), "{builder:#?}");

    let team = ProviderId::parse("team").unwrap();
    let listed = ["claude-opus-5-6", "claude-opus-5-5"].map(|id| ListedModel {
        id: id.to_owned(),
        ..ListedModel::default()
    });
    let cli = Some(KnownCli::Claude);
    let offered = ProviderModels {
        cli,
        default_model: None,
        models: models(cli, listed.to_vec()),
    };
    engine.record_models(&engine.load_config().host, &team, offered);
    let report = preflight(&engine, &request);
    assert!(report.ok(), "{report:#?}");
}

/// The organization's limit is read against the version a rule stands for and the version a
/// person picks. A rule stands for the newest version the limit lets run, so one that comes out
/// stops nobody while the organization has not allowed it.
///
/// Reached by: `crates/domain/src/policy.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/model_lists.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn the_organization_judges_the_exact_version() {
    let plain = BUILD.replace("role: builder", "role: plain");
    let project = Project::new(&[("build", BUILD), ("plain", &plain)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let denied = Err("policy_model_denied");
    for (allowed, workflow, picks, ends) in [
        ("claude-opus-5-6", "build", &[][..], Ok("Opus 5.6")),
        ("claude-opus-5-5", "build", &[], Ok("Opus 5.5")),
        ("claude-opus-5-5", "plain", &[], Ok("Opus 5.5")),
        ("claude-opus-5-5", "build", &["opus"], Ok("Opus 5.5")),
        ("claude-opus-5-5", "build", &["claude-opus-5-6"], denied),
        ("claude/opus", "build", &[], Ok("Opus 5.6")),
        ("claude/opus", "build", &["claude-haiku-5-5"], denied),
        ("claude-haiku-5-5", "build", &[], denied),
        ("claude-haiku-5-5", "plain", &[], denied),
        ("codex/*", "build", &[], Err("policy_provider_denied")),
    ] {
        engine.set_active_policy(Some(OrgPolicy {
            models_allow: vec![allowed.to_owned()],
            ..OrgPolicy::default()
        }));
        let request = request(workflow, picks);
        let report = preflight(&engine, &request);
        let started = engine.start_run(&request, alice()).await;
        let started = match &started {
            Ok(run) => Ok(run.sessions[0].model_name.as_str()),
            Err(refusal) => Err(refusal.rule.as_deref().unwrap_or_default()),
        };
        assert_eq!(started, ends, "{allowed} {workflow} {picks:?}");
        assert_eq!(report.ok(), ends.is_ok(), "{allowed} {report:#?}");
    }
}

const ASTRA: &str = "gpt-6.3-astra";
const SOL: &str = "gpt-6.2-sol";

fn build_on(agent_profile: &str) -> String {
    BUILD.replace("role: builder", &format!("role: {agent_profile}"))
}

/// `provider` flags every request of its models as unsafe. Its CLI goes on with `to` where the
/// session lets it, and ends the turn where it does not or nobody says where to go.
fn flags(provider: &str, to: Option<&str>) -> ProtocolTestMode {
    ProtocolTestMode::Flagged {
        provider: provider.to_owned(),
        to: to.map(str::to_owned),
    }
}

/// What a model that was turned down writes before the interrupt reaches its CLI.
const TURNED_DOWN: &str = "Words of a model that was turned down.";

/// Every session of `provider` moves from `from` to `to`, whatever it was asked, writes at once,
/// and does its work before the interrupt can stop it.
fn moves_anyway(provider: &str, from: &str, to: &str, because: RelayCause) -> ProtocolTestMode {
    ProtocolTestMode::Saying {
        provider: provider.to_owned(),
        turns: vec![SaidInTurn {
            before_its_work: vec![
                moves(from, to, Some(because)),
                says(TURNED_DOWN),
                SessionEvent::ToolActivity {
                    call_id: "call-1".to_owned(),
                    tool: "Edit".to_owned(),
                    phase: ToolPhase::Started,
                    details: Box::default(),
                },
            ],
            work: TurnWork::FulfillOnceInterrupted,
            ..SaidInTurn::default()
        }],
    }
}

fn says(text: &str) -> SessionEvent {
    SessionEvent::Voice {
        delta: text.to_owned(),
    }
}

/// The agent runs `command`, which names its call.
fn calls(command: &str, phase: ToolPhase) -> SessionEvent {
    SessionEvent::ToolActivity {
        call_id: command.to_owned(),
        tool: "Bash".to_owned(),
        phase,
        details: Box::new(ToolDetails {
            command: Some(command.to_owned()),
            ..ToolDetails::default()
        }),
    }
}

/// Which session of `run` each one goes on from, by its place in it.
fn links(run: &RunView) -> Vec<Option<usize>> {
    let place = |id: &SessionId| run.sessions.iter().position(|session| session.id == *id);
    let from = |session: &SessionView| session.goes_on_from.as_ref().and_then(place);
    run.sessions.iter().map(from).collect()
}

/// Whom each session of `run` took over from, and why.
fn takeovers(run: &RunView) -> Vec<Option<(&str, RelayCause)>> {
    let took = run
        .sessions
        .iter()
        .map(|session| session.took_over.as_ref());
    took.map(|took| took.map(|took| (took.from.as_str(), took.because)))
        .collect()
}

/// While somebody is next in the line of a session, a flagged request goes to that one, and the
/// model its CLI would go on with never answers. It is so when the CLI ends the turn itself, as
/// Claude Code does when it is asked to, and when it moves all the same, as Codex always does. The
/// first way ends the turn with its cause alone: the process stays, and never says that it ended.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/providers/src/port.rs`
#[tokio::test]
async fn a_flagged_request_goes_to_the_next_one_of_the_line() {
    let claude_first = [
        "build backed: Opus 5.6 medium",
        "build spare: GPT 6.3 Astra medium",
    ];
    let codex_first = [
        "build gpt-backed: GPT 6.3 Astra medium",
        "build plain: Opus 5.6 medium",
    ];
    let flagged = RelayCause::Flagged;
    let listed_next = [
        "build listed: Opus 5.6 medium",
        "build listed: GPT 6.2 Sol high",
    ];
    for (agent_profile, mode, sessions, from) in [
        (
            "backed",
            flags("claude", Some(HAIKU)),
            claude_first,
            "Opus 5.6",
        ),
        (
            "listed",
            flags("claude", Some(HAIKU)),
            listed_next,
            "Opus 5.6",
        ),
        (
            "backed",
            moves_anyway("claude", OPUS, HAIKU, flagged),
            claude_first,
            "Opus 5.6",
        ),
        (
            "gpt-backed",
            moves_anyway("codex", ASTRA, SOL, flagged),
            codex_first,
            "GPT 6.3 Astra",
        ),
    ] {
        let case = format!("{agent_profile}, {mode:?}");
        let project = Project::new(&[("build", &build_on(agent_profile))]);
        let engine = project.engine(mode);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{case}: {run:#?}");
        assert_eq!(ran(&run), sessions, "{case}");
        assert_eq!(links(&run), [None, Some(0)], "{case}");
        assert_eq!(takeovers(&run), [None, Some((from, flagged))], "{case}");
        for session in &run.sessions {
            assert_eq!(others_of(session), [""; 0], "{case}: nobody else answered");
        }
        let receipt = engine.get_receipt(&run.id).unwrap();
        for (kept, session) in receipt.sessions.iter().zip(&run.sessions) {
            assert_eq!(kept.id, session.id, "{case}");
            assert_eq!(kept.goes_on_from, session.goes_on_from, "{case}");
            assert_eq!(kept.took_over, session.took_over, "{case}");
            assert_eq!(kept.stand_in, None, "{case}");
        }
    }
}

/// A CLI writes its first words some milliseconds after it says that it moved, before any interrupt
/// can reach it. Nothing of a model that was turned down is taken from that notice on, whether its
/// request goes to the next one or the organization does not allow it: no words or calls of it are
/// shown, none of its words are told to the next session, no file and no command is approved, and
/// Yunta's own tools answer it that the session is over. What the turn used counts for that model.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/session_policy.rs`, `crates/engine/src/tools/mod.rs`
#[tokio::test]
async fn nothing_of_a_model_that_was_turned_down_is_taken() {
    let project = Project::new(&[("build", &build_on("backed"))]);
    for (because, allowed) in [
        (RelayCause::Flagged, &["claude/*", "codex/*"]),
        (RelayCause::Down, &[OPUS, "codex/*"]),
    ] {
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        only(&engine, allowed);
        let trace = TestProviderTrace::new();
        engine.set_provider_factory(ProtocolTestProvider::factory(
            moves_anyway("claude", OPUS, HAIKU, because),
            Arc::clone(&trace),
        ));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let keeps = Arc::clone(&heard);
        engine.set_voice_sink(Arc::new(move |voice| {
            keeps.lock().unwrap().push((voice.session_id, voice.text));
        }));
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{because:?}: {run:#?}");
        assert_eq!(charged(&engine, &run)[0], HAIKU, "{because:?}");
        assert_eq!(run.sessions.len(), 2, "{because:?}");
        let turned_down = &run.sessions[0].id;

        let heard = heard.lock().unwrap();
        let shown: Vec<_> = heard.iter().filter(|(of, _)| of == turned_down).collect();
        assert!(shown.is_empty(), "{because:?}: {shown:?}");
        let prompts = trace.received_prompts.lock().unwrap();
        let told = prompts.last().unwrap();
        assert!(!told.contains(TURNED_DOWN), "{because:?}: {told}");

        let over = PermissionDecision::Deny {
            reason: SessionGate::CLOSED.to_owned(),
        };
        let permissions = trace.permissions.lock().unwrap();
        assert_eq!(*permissions, [over.clone(), over], "{because:?}");

        let answers = trace.tool_answers.lock().unwrap();
        let refused = answers.iter().map(|answer| {
            let rule = answer.pointer("/result/structuredContent/refused/rule");
            rule.map(|rule| rule.as_str().unwrap().to_owned())
        });
        assert_eq!(
            refused.collect::<Vec<_>>(),
            [Some("session-over".to_owned()), None],
            "{because:?}: {answers:#?}"
        );
    }
}

/// What stops a turn first decides. One that is over its limit when its request is flagged asks for
/// a greater one, because the next model would start on a limit of its own. One whose request was
/// flagged before goes to the next. So does one that was cut by what it said, when its CLI counts
/// less than the limit in the end, though it does not vouch for that count: no limit needed the
/// cut, and the model that was turned down never goes on.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_turn_that_went_over_its_limit_first_is_not_handed_over() {
    let limited = "prompt: Build it, max_tokens: 5000";
    let limited = build_on("backed").replace("prompt: Build it", limited);
    let project = Project::new(&[("build", &limited)]);
    let used = || SessionEvent::Usage(request_of(6_000));
    let flagged = || moves(OPUS, HAIKU, Some(RelayCause::Flagged));
    let ends_with_less = || SessionEvent::TurnEnded {
        turn_id: "turn-1".to_owned(),
        stop_reason: StopReason::Interrupted,
        usage: Some(TurnUsage {
            uncertain: true,
            ..turn_of(100)
        }),
        response_text: String::new(),
    };
    let next = "build spare: GPT 6.3 Astra medium";
    for (said, work, went_on, asks) in [
        (
            vec![used(), flagged()],
            TurnWork::Fulfill,
            None,
            Some(DecisionKind::Cap),
        ),
        (vec![flagged(), used()], TurnWork::Fulfill, Some(next), None),
        (
            vec![used(), flagged(), ends_with_less()],
            TurnWork::WaitForInterrupt,
            Some(next),
            None,
        ),
    ] {
        let engine = project.engine(ProtocolTestMode::Saying {
            provider: "claude".to_owned(),
            turns: vec![SaidInTurn {
                before_its_work: said,
                work,
                ..SaidInTurn::default()
            }],
        });
        let run = start(&engine, "build", &[]).await;
        assert_eq!(ran(&run).get(1).map(String::as_str), went_on, "{run:#?}");
        let open = run.decisions.iter().find(|decision| decision.open);
        assert_eq!(open.map(|decision| decision.kind), asks);
    }
}

/// With nobody to hand the work to, the model a CLI chooses goes on with a flagged request: for a
/// role without fallbacks, for the last one of a line, and for a reviewer that must not share its
/// model, who has no line whatever its role says.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn with_nobody_next_the_model_a_cli_chooses_goes_on() {
    let chosen = ["runs Haiku 5.5 for Opus 5.6, flagged request"];
    let reviewer = "reviewer: { provider: claude, model: opus";
    let backed = AGENT_PROFILES.replace(reviewer, &format!("{reviewer}, fallback: [plain]"));
    for (workflow, codex, last) in [
        (
            build_on("builder"),
            ProtocolTestMode::AutoFulfill,
            "build builder: Opus 5.6 high",
        ),
        (
            build_on("gpt-backed"),
            ProtocolTestMode::AlwaysQuotaExhausted,
            "build plain: Opus 5.6 medium",
        ),
        (
            REVIEWED.to_owned(),
            saying("codex", vec![answers(ASTRA)]),
            "review reviewer: Opus 5.6 medium",
        ),
    ] {
        let project = Project::new(&[("work", &workflow)]);
        project.configure(&backed);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        apart(&engine, flags("claude", Some(HAIKU)), codex);
        let run = start(&engine, "work", &[]).await;
        assert_eq!(run.status, RunStatus::Finished, "{last}: {run:#?}");
        let sessions = ran(&run);
        let at = sessions.iter().position(|session| session == last);
        let session = &run.sessions[at.unwrap_or_else(|| panic!("{last}: {sessions:#?}"))];
        assert_eq!(others_of(session), chosen, "{last}");
    }
}

/// What a request was flagged for is its own: the next step starts on the first of its line again.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn the_step_after_a_flagged_request_starts_on_its_own_model() {
    let steps = build_on("backed")
        + "  polish: { kind: agent, after: [build], prompt: Polish it, outputs: { summary: text } }\n";
    let project = Project::new(&[("steps", &steps)]);
    let engine = project.engine(flags("claude", Some(HAIKU)));
    let run = start(&engine, "steps", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        [
            "build: claude-opus-5-6",
            "build: gpt-6.3-astra",
            "polish: claude-opus-5-6",
            "polish: gpt-6.3-astra",
        ]
    );
}

/// A person can turn off the switch of Claude Code themselves, and then no model goes on with a
/// flagged request that has nobody next. The same model would meet the same request, so no route of
/// the workflow starts it again: the person decides, and reads which model did not take it and why
/// the step was on it. What they go on with starts at the top of the line, and no screen proposes a
/// model that did not take the request.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`, `crates/domain/src/event.rs`
#[tokio::test]
async fn a_flagged_request_nobody_takes_asks_the_person() {
    let quota = ProtocolTestMode::AlwaysQuotaExhausted;
    let message = || "refused by the account".to_owned();
    let [no_login, no_model] = [
        SessionFailureCause::RefusedAuthentication { message: message() },
        SessionFailureCause::RefusedModel { message: message() },
    ]
    .map(|cause| refused_by("codex", cause));
    let [opus, astra] = ["Opus 5.6", "GPT 6.3 Astra"];
    for (agent_profile, claude, codex, refused, question) in [
        (
            "builder",
            flags("claude", None),
            ProtocolTestMode::AutoFulfill,
            vec![opus],
            "Opus 5.6 does not take requests flagged as unsafe\nThe build step was using Opus \
             5.6, and builder has no fallback. Go on with another model.",
        ),
        (
            "backed",
            flags("claude", None),
            flags("codex", None),
            vec![opus, astra],
            "Opus 5.6 does not take requests flagged as unsafe\nThe build step was using Opus \
             5.6, and its fallbacks could not go on either. Go on with another model.",
        ),
        (
            "backed",
            quota.clone(),
            flags("codex", None),
            vec![astra],
            "GPT 6.3 Astra does not take requests flagged as unsafe\nThe build step went on with \
             GPT 6.3 Astra because Opus 5.6 ran out of quota. Go on with another model.",
        ),
        (
            "backed",
            flags("claude", None),
            quota,
            vec![opus],
            "Codex ran out of quota\nThe build step went on with GPT 6.3 Astra because Opus 5.6 \
             does not take requests flagged as unsafe. Wait and retry, or go on with another model.",
        ),
        (
            "backed",
            flags("claude", None),
            no_login,
            vec![opus],
            "Codex could not sign in\nThe build step went on with GPT 6.3 Astra because Opus 5.6 \
             does not take requests flagged as unsafe. Check the login of Codex and retry, or go \
             on with another model.",
        ),
        (
            "backed",
            flags("claude", None),
            no_model,
            vec![opus, astra],
            "GPT 6.3 Astra is not available on this account\nThe build step went on with GPT 6.3 \
             Astra because Opus 5.6 does not take requests flagged as unsafe. Go on with another \
             model.",
        ),
    ] {
        let retried = build_on(agent_profile).replace(
            r#"on_failure: { "*": ask }"#,
            r#"on_failure: { session: { retry: 2 }, "*": { retry: 2 } }"#,
        );
        let project = Project::new(&[("build", &retried)]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        apart(&engine, claude, codex);
        let run = start(&engine, "build", &[]).await;
        assert_eq!(run.status, RunStatus::Waiting, "{question}: {run:#?}");
        let sessions = if agent_profile == "backed" { 2 } else { 1 };
        assert_eq!(run.sessions.len(), sessions, "{question}: {run:#?}");
        let asks = failure(&engine, &run);
        assert_eq!(asks.question, question);
        let selector = asks.stopped_on.unwrap();
        assert_eq!(selector.model.unwrap().name, opus, "{question}");
        let not_proposed = selector.refused.iter().map(|model| model.name.as_str());
        assert_eq!(not_proposed.collect::<Vec<_>>(), refused, "{question}");

        from_here_on(&engine, ProtocolTestMode::AutoFulfill);
        let run = answer(&engine, &run, "retry", None).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{question}: {run:#?}");
        let last = asked_of_the_clis(&engine, &run).pop().unwrap();
        assert_eq!(last, "build: claude-opus-5-6", "{question}");
        assert_eq!(links(&run).pop().unwrap(), None, "a person started it");
    }
}

/// The task of a plan has a line as a step has: the next one takes a flagged request, and with
/// nobody next the person decides.
///
/// Reached by: `crates/engine/src/exec_loop/tasks.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_flagged_request_of_a_task_goes_to_the_next_one_of_its_line() {
    let workflow = |agent_profile: &str| {
        format!(
            r#"version: 1
defaults: {{ role: {agent_profile}, on_failure: {{ "*": ask }} }}
nodes:
  plan: {{ kind: agent, permissions: read, role: spare, prompt: Plan it, outputs: {{ tasks: tasks }} }}
  impl: {{ kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Do it }}
"#
        )
    };
    let project = Project::new(&[
        ("backed", &workflow("backed")),
        ("alone", &workflow("builder")),
    ]);
    let engine = project.engine(flags("claude", Some(HAIKU)));
    let run = start(&engine, "backed", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        ran(&run),
        [
            "plan spare: GPT 6.3 Astra medium",
            "impl backed: Opus 5.6 medium",
            "impl spare: GPT 6.3 Astra medium",
        ]
    );
    assert_eq!(links(&run), [None, None, Some(1)]);
    let took = Some(("Opus 5.6", RelayCause::Flagged));
    assert_eq!(takeovers(&run), [None, None, took]);

    let engine = project.engine(flags("claude", None));
    let run = start(&engine, "alone", &[]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    assert_eq!(
        failure(&engine, &run).question,
        "Opus 5.6 does not take requests flagged as unsafe\nThe impl step was using Opus 5.6, and \
         builder has no fallback. Go on with another model."
    );
}

/// A model the organization does not allow that a CLI moved to because of a flagged request is the
/// flagged request while somebody is next, and the forbidden model with nobody next.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_forbidden_model_for_a_flagged_request_is_a_flagged_request_while_somebody_is_next() {
    let project = Project::new(&[
        ("backed", &build_on("backed")),
        ("alone", &build_on("builder")),
    ]);
    let engine = project.engine(moves_anyway("claude", OPUS, HAIKU, RelayCause::Flagged));
    only(&engine, &[OPUS, "codex/*"]);
    let lost = |run: &RunView| {
        let events = events(&engine, run);
        let refusal = events.iter().find_map(|event| match &event.body {
            EventBody::SessionLost { refusal, .. } => Some(refusal.clone()),
            _ => None,
        });
        refusal.flatten()
    };
    let run = start(&engine, "backed", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(lost(&run), Some(LoggedCause::FlaggedRequest));
    let run = start(&engine, "alone", &[]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let asks = failure(&engine, &run).question;
    assert!(asks.contains("[policy_model_denied]"), "{asks}");
}

/// Several reviewers of a step have no single seat, so an agent profile to resume with cannot take it: the
/// resume is refused before it writes anything, and says what to do.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_agent_profile_for_a_step_with_several_reviewers_is_refused() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    apart(
        &engine,
        ProtocolTestMode::AutoFulfill,
        ProtocolTestMode::AlwaysQuotaExhausted,
    );
    let run = start(&engine, "reviewed", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    let before = events(&engine, &run);
    let refused = resume(&engine, &stopped, Some("backed"), None)
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("agent_profile_for_reviewers"));
    assert_eq!(
        refused.problem,
        "review has several reviewers, each with its own agent profile. Pick a model for one of them, as \
         review@reviewer=codex/gpt-6.3-astra."
    );
    assert_eq!(events(&engine, &run), before);
}

/// An agent profile to resume with takes the step that the run left halfway. A run stopped at a gate left
/// none, so the resume is refused before it writes anything. What the refusal says to do works.
///
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn an_agent_profile_with_no_step_to_take_is_refused() {
    let project = Project::new(&[("gated", GATED)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = start(&engine, "gated", &[]).await;
    let stopped = engine.stop_run(&run.id, alice()).await.unwrap();
    let before = events(&engine, &run);
    let refused = resume(&engine, &stopped, Some("spare"), None)
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("agent_profile_without_step"));
    assert_eq!(
        refused.problem,
        "This run left no step halfway, so spare has none to take. Pick a model for a step to \
         come, as <step>=codex/gpt-6.3-astra."
    );
    assert_eq!(events(&engine, &run), before);

    let picked = Some("build=codex/gpt-6.3-astra");
    let run = resume(&engine, &stopped, None, picked).await.unwrap();
    let run = passes_its_gate(&engine, &run).await;
    assert_eq!(asked_of_the_clis(&engine, &run), ["build: gpt-6.3-astra"]);
}

/// An agent profile a person resumes with has the seat of the step the run goes back to, for every reader:
/// the map says it, and the question of the step is about it. A resume that names no agent profile leaves
/// it there, and one that names the step's own gives it back. The step after it is its own role's.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/reach.rs`, `crates/engine/src/model_views.rs`
#[tokio::test]
async fn an_agent_profile_a_resume_names_has_the_seat_until_the_step_is_done() {
    let steps = BUILD.to_owned()
        + "  polish: { kind: agent, after: [build], prompt: Polish it, outputs: { summary: text } }\n";
    let project = Project::new(&[("steps", &steps)]);
    for (named, builds) in [
        (None, "build: gpt-6.3-astra"),
        (Some("builder"), "build: claude-opus-5-6"),
    ] {
        let engine = project.engine(quota_spent(2));
        let run = start(&engine, "steps", &[]).await;
        let stopped = answer(&engine, &run, "stop", None).await.unwrap();
        let run = resume(&engine, &stopped, Some("spare"), None)
            .await
            .unwrap();
        assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
        assert_eq!(seats(&run, "build"), ["spare: GPT 6.3 Astra · Medium"]);
        assert_eq!(seats(&run, "polish"), ["builder: Opus 5.6 · High"]);
        assert_eq!(
            failure(&engine, &run).question,
            "Codex ran out of quota\nThe build step was using GPT 6.3 Astra, and spare has no \
             fallback. Wait and retry, or go on with another model."
        );

        let stopped = answer(&engine, &run, "stop", None).await.unwrap();
        let on = stopped.stopped_on.as_ref().unwrap();
        assert_eq!(on.role.as_str(), "spare");
        let after = asked_of_the_clis(&engine, &run).len();
        let run = resume(&engine, &stopped, named, None).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run).split_off(after),
            [builds, "polish: claude-opus-5-6"]
        );
    }

    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "steps", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    let run = resume(&engine, &stopped, Some("spare"), None)
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        [
            "build: claude-opus-5-6",
            "build: gpt-6.3-astra",
            "polish: claude-opus-5-6"
        ]
    );
}

/// A model a person picks for a step that another agent profile has is for that one: what the resume says
/// goes on is what runs, whether the step failed or waits for an answer.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/exec_loop/cut.rs`
#[tokio::test]
async fn a_model_picked_after_a_resume_on_another_agent_profile_is_the_one_that_runs() {
    for asks in [false, true] {
        let project = Project::new(&[("build", BUILD)]);
        let engine = project.engine(quota_spent(2));
        let run = start(&engine, "build", &[]).await;
        let stopped = answer(&engine, &run, "stop", None).await.unwrap();
        if asks {
            from_here_on(&engine, ProtocolTestMode::AskQuestions);
        }
        let run = resume(&engine, &stopped, Some("spare"), None)
            .await
            .unwrap();
        let picks = Some("codex/gpt-6.2-sol");
        let run = if asks {
            let run = resume(&engine, &run, None, picks).await.unwrap();
            answer_the_questions(&engine, &run).await
        } else {
            let stopped = answer(&engine, &run, "stop", None).await.unwrap();
            resume(&engine, &stopped, None, picks).await.unwrap()
        };
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            [
                "build: claude-opus-5-6",
                "build: gpt-6.3-astra",
                "build: gpt-6.2-sol"
            ]
        );
        let read = conversations(&run.sessions);
        let read: Vec<_> = read.iter().map(|it| it.figure().to_string()).collect();
        let changed = "GPT 6.3 Astra → GPT 6.2 Sol (changed by a person)";
        assert_eq!(read.last().unwrap() == changed, asks, "{read:?}");
    }
}

/// Stops the daemon of `engine` in the middle of the first session of `work` that speaks, and
/// says which run it was of.
async fn stop_the_daemon_in(engine: &Engine, work: impl Future) -> RunId {
    let (says, mut said) = tokio::sync::mpsc::channel(1);
    engine.set_voice_sink(Arc::new(move |voice| drop(says.try_send(voice.run_id))));
    let shutdown = async {
        let run = said.recv().await.expect("a session that speaks");
        engine.let_go_of_the_runs().await;
        run
    };
    tokio::join!(work, shutdown).1
}

/// The daemon of `engine` starts again and goes on with `run` by itself.
async fn goes_on_by_itself(engine: &Engine, run: &RunId) -> RunView {
    engine
        .resume_interrupted_run(run, Actor::engine())
        .await
        .unwrap();
    engine.get_run(run).unwrap()
}

/// A daemon can stop between the refusal of one session and the start of the next one. Once it
/// starts again the work goes to the next one, which says whom it took over from, and the one that
/// could not go on is not asked again. With nobody next, the person decides.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_restart_between_one_and_the_next_goes_on_with_the_next() {
    for (agent_profile, cause, because) in [
        ("backed", LoggedCause::FlaggedRequest, RelayCause::Flagged),
        (
            "backed",
            LoggedCause::QuotaExhausted,
            RelayCause::OutOfQuota,
        ),
        ("builder", LoggedCause::FlaggedRequest, RelayCause::Flagged),
    ] {
        let project = Project::new(&[("build", &build_on(agent_profile))]);
        let engine = project.engine(ProtocolTestMode::WaitForSteerOrInterrupt);
        let work = request("build", &[]);
        let run = stop_the_daemon_in(&engine, engine.start_run(&work, alice())).await;
        drop(engine);

        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let log = engine.events_for_run(&run).unwrap();
        let last = log.last().unwrap();
        let session = engine.get_run(&run).unwrap().sessions[0].id.clone();
        let lost = Event {
            seq: last.seq.next(),
            actor: Actor::engine(),
            body: EventBody::SessionLost {
                session,
                cause: "the request was not taken".to_owned(),
                refusal: Some(cause),
            },
            ..last.clone()
        };
        engine.store_arc().append(&lost).unwrap();
        let run = goes_on_by_itself(&engine, &run).await;
        if agent_profile == "builder" {
            assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
            assert_eq!(ran(&run), ["build builder: Opus 5.6 high"]);
            let asks = failure(&engine, &run).question;
            assert!(asks.starts_with("Opus 5.6 does not take"), "{asks}");
            continue;
        }
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            ["build: claude-opus-5-6", "build: gpt-6.3-astra"]
        );
        assert_eq!(links(&run), [None, Some(0)]);
        assert_eq!(takeovers(&run), [None, Some(("Opus 5.6", because))]);
    }
}

/// A line that a restart cuts goes on with the one that was at work, also when it had taken over
/// from another. A line that a person starts again, with a resume, starts at its top.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_restart_goes_on_where_the_line_was_and_a_person_starts_it_again() {
    for by_a_person in [false, true] {
        let project = Project::new(&[("build", &build_on("backed"))]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let (spent, waits) = (
            ProtocolTestMode::AlwaysQuotaExhausted,
            ProtocolTestMode::WaitForSteerOrInterrupt,
        );
        apart(&engine, spent, waits);
        let work = request("build", &[]);
        if by_a_person {
            let (says, mut said) = tokio::sync::mpsc::channel(1);
            engine.set_voice_sink(Arc::new(move |voice| drop(says.try_send(voice.run_id))));
            let stop = async {
                let run = said.recv().await.expect("a session that speaks");
                engine.stop_run(&run, alice()).await.unwrap()
            };
            let (_, stopped) = tokio::join!(engine.start_run(&work, alice()), stop);
            from_here_on(&engine, ProtocolTestMode::AutoFulfill);
            let run = resume(&engine, &stopped, None, None).await.unwrap();
            assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
            assert_eq!(
                asked_of_the_clis(&engine, &run)[2..],
                ["build: claude-opus-5-6"]
            );
            assert_eq!(links(&run), [None, Some(0), None]);
            continue;
        }
        let run = stop_the_daemon_in(&engine, engine.start_run(&work, alice())).await;
        drop(engine);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let run = goes_on_by_itself(&engine, &run).await;
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(
            asked_of_the_clis(&engine, &run)[2..],
            ["build: gpt-6.3-astra"]
        );
        assert_eq!(links(&run), [None, Some(0), Some(1)]);
        let took = Some(("Opus 5.6", RelayCause::OutOfQuota));
        assert_eq!(takeovers(&run), [None, took, None]);
    }
}

/// What a person told a session goes with its work: the one that takes over reads each instruction
/// once and in order, the ones that travelled in the refused turn included.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/prompt.rs`, `crates/exec/src/prompt.rs`
#[tokio::test]
async fn what_the_person_said_goes_to_the_next_one_once_and_in_order() {
    let waits = |text: &str| SaidInTurn {
        before_its_work: vec![says(text)],
        work: TurnWork::WaitForInterrupt,
        ..SaidInTurn::default()
    };
    let refuses = SaidInTurn {
        work: TurnWork::Refused,
        ..SaidInTurn::default()
    };
    let project = Project::new(&[("build", &build_on("backed"))]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let trace = TestProviderTrace::new();
    engine.set_provider_factory(ProtocolTestProvider::factory(
        ProtocolTestMode::Saying {
            provider: "claude".to_owned(),
            turns: vec![waits("one"), waits("two"), refuses],
        },
        Arc::clone(&trace),
    ));
    let (speaks, mut spoke) = tokio::sync::mpsc::channel(8);
    engine.set_voice_sink(Arc::new(move |voice| {
        if ["one", "two"].contains(&voice.text.as_str()) {
            speaks.try_send((voice.run_id, voice.session_id)).unwrap();
        }
    }));
    let told = ["Keep the old name.", "Skip the docs.", "Use tabs."];
    let steer = async {
        for (messages, last) in [(&told[..0], told[0]), (&told[1..2], told[2])] {
            let (run_id, session_id) = spoke.recv().await.expect("a session that speaks");
            let say = |message: &str| SessionMessageParams {
                run_id: run_id.clone(),
                session_id: Some(session_id.clone()),
                message: Some(message.to_owned()),
                idempotency_key: None,
            };
            for message in messages {
                engine
                    .steer_session(&say(message), false, alice())
                    .await
                    .unwrap();
            }
            engine
                .steer_session(&say(last), true, alice())
                .await
                .unwrap();
        }
    };
    let work = request("build", &[]);
    let (run, ()) = tokio::join!(engine.start_run(&work, alice()), steer);
    let run = run.unwrap();
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(run.sessions.len(), 2);
    let prompts = trace.received_prompts.lock().unwrap();
    let [.., to_the_next] = &prompts[..] else {
        panic!("a prompt");
    };
    assert_eq!(prompts.len(), 4, "three turns of one, one of the next");
    let at = told.map(|text| {
        let found: Vec<_> = to_the_next.match_indices(text).map(|(at, _)| at).collect();
        assert_eq!(found.len(), 1, "{text}: {to_the_next}");
        found[0]
    });
    assert!(at.is_sorted(), "{to_the_next}");
}

/// A worker writes the events of its sessions itself, so a session can say that it goes on from one
/// that the log does not have, that opens later, that is itself or that is of another step. That
/// is no link, so no reader joins two seats or goes round in circles.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_link_that_makes_no_sense_is_no_link() {
    let gated = BUILD.to_owned()
        + "  polish: { kind: agent, after: [build], prompt: Polish it, outputs: { summary: text } }\n"
        + "  ship: { kind: gate, after: [polish], options: [{ id: go }] }\n";
    let project = Project::new(&[("gated", &gated)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let run = start(&engine, "gated", &[]).await;
    let of = |step: &str| {
        let log = events(&engine, &run);
        let opened = log.into_iter().map(|event| event.body);
        let mut opened = opened.filter(
            |body| matches!(body, EventBody::SessionOpened { node, .. } if node.as_str() == step),
        );
        opened.next().unwrap()
    };
    let id = |number: u128| SessionId::from_parts(1, number);
    let opens = |step: &str, number: u128, from: Option<u128>| {
        let mut opened = of(step);
        if let EventBody::SessionOpened {
            session,
            goes_on_from,
            ..
        } = &mut opened
        {
            *session = id(number);
            *goes_on_from = from.map(id);
        }
        opened
    };
    let lost = |number: u128| EventBody::SessionLost {
        session: id(number),
        cause: "quota_exhausted".to_owned(),
        refusal: Some(LoggedCause::QuotaExhausted),
    };
    let worker_id = WorkerId::example().to_string();
    let claim = WorkerClaimParams {
        run_id: Some(run.id.clone()),
        worker_id: worker_id.clone(),
        pool: None,
    };
    let lease_epoch = engine.worker_claim(&claim).unwrap().lease.lease_epoch;
    let batch = WorkerAppendEventsParams {
        run_id: run.id.clone(),
        worker_id,
        lease_epoch,
        bodies: vec![
            opens("build", 1, None),
            lost(1),
            opens("build", 2, Some(1)),
            opens("polish", 3, Some(1)),
            opens("build", 4, Some(99)),
            opens("build", 5, Some(5)),
            opens("build", 6, Some(7)),
            opens("build", 7, Some(6)),
        ],
    };
    engine.worker_append_events(&batch).unwrap();
    let run = engine.get_run(&run.id).unwrap();
    let ours = &run.sessions[..7];
    let from: Vec<_> = ours.iter().map(|it| it.goes_on_from.clone()).collect();
    assert_eq!(
        from,
        [None, Some(id(1)), None, None, None, None, Some(id(6))]
    );
    let took = &takeovers(&run)[..7];
    let from_the_first = Some(("Opus 5.6", RelayCause::OutOfQuota));
    assert_eq!(took, [None, from_the_first, None, None, None, None, None]);
}

/// A reviewer whose CLI moved for the turn that wrote the findings, and came back after it, wrote
/// them with the other model. A review is by every model that wrote part of it, so two that share
/// one of theirs are one review.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/domain/src/session_model.rs`
#[tokio::test]
async fn a_review_is_by_every_model_that_wrote_part_of_it() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    project.configure(&AGENT_PROFILES.replace(
        "reviewer-alt: { provider: codex, model: gpt-astra }",
        "reviewer-alt: { provider: antigravity, model: claude-haiku-5-5 }",
    ));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    offer(&engine, "antigravity", &[HAIKU]);
    let moves_and_comes_back = ProtocolTestMode::Saying {
        provider: "claude".to_owned(),
        turns: vec![SaidInTurn {
            before_its_work: vec![moves(OPUS, HAIKU, Some(RelayCause::Down))],
            after_its_end: vec![answers(OPUS)],
            ..SaidInTurn::default()
        }],
    };
    let stays = saying("antigravity", vec![answers(HAIKU)]);
    apart(&engine, moves_and_comes_back, stays);
    let run = start(&engine, "reviewed", &[]).await;
    assert_eq!(run.status, RunStatus::Waiting, "{run:#?}");
    let asks = failure(&engine, &run);
    assert_eq!(
        asks.question,
        "review failed: both reviewer-alt and reviewer ran on Claude Haiku 5.5, and this step asks \
         for different models."
    );
    assert_eq!(asks.stopped_on.unwrap().role.as_str(), "reviewer");
}
