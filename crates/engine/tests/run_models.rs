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
use std::path::PathBuf;
use std::sync::Arc;

use tempfile::TempDir;
use yunta_domain::config::{HostConfig, KnownCli};
use yunta_domain::event::{Actor, DecisionKind, Event, EventBody, RunStatus, Surface};
use yunta_domain::id::{OptionId, ProviderId, RunnerName, Timestamp};
use yunta_domain::model::{models, ExactModel, ListedModel, ProviderModels};
use yunta_domain::policy::OrgPolicy;
use yunta_engine::engine::{Clock, Engine};
use yunta_forge::port::InMemoryForge;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{DecisionResolveParams, PreflightMode, RunRequest, RunResumeParams};
use yunta_protocol::views::{
    DecisionView, PreflightIssueKind, PreflightReport, RunView, SeatView, StoppedSessionView,
};
use yunta_providers::declaration::ProviderKind;
use yunta_providers::port::{SessionEvent, SessionFailureCause};
use yunta_testkit::agent_double::{
    ProtocolTestMode, ProtocolTestProvider, SaidInTurn, TestProviderTrace,
};

const RUNNERS: &str = "version: 1
runners:
  builder: { provider: claude, model: opus, effort: high }
  plain: { provider: claude }
  backed: { provider: claude, model: opus, fallback: [spare] }
  reviewer: { provider: claude, model: opus }
  reviewer-alt: { provider: codex, model: gpt-astra }
  spare: { provider: codex, model: gpt-astra }
";

/// One step, on the runner `builder`.
const BUILD: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  build: { kind: agent, prompt: Build it, outputs: { summary: text } }
"#;

/// A step on `builder`, then two reviewers that must not share a model.
const REVIEWED: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  build: { kind: agent, prompt: Build it, outputs: { summary: text } }
  review:
    kind: agent
    after: [build]
    permissions: read
    runners: [reviewer, reviewer-alt]
    independence: model
    prompt: Review it
    outputs: { summary: text }
"#;

const LEVELS: [&str; 3] = ["low", "medium", "high"];

/// A repository with [`RUNNERS`] and the workflows a test names.
struct Project(TempDir);

impl Project {
    fn new(workflows: &[(&str, &str)]) -> Self {
        let project = Self(TempDir::new().unwrap());
        let yunta = project.dir("repo/.yunta");
        std::fs::create_dir_all(yunta.join("workflows")).unwrap();
        std::fs::write(yunta.join("config.yaml"), RUNNERS).unwrap();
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
        let clock: Clock = Arc::new(|| Timestamp::from_millis(1_780_000_000_000));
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
        offer(&engine, "codex", &["gpt-6.3-astra", "gpt-6.2-sol"]);
        engine
    }

    /// The same repository with `runners` in place of [`RUNNERS`].
    fn configure(&self, runners: &str) {
        std::fs::write(self.dir("repo/.yunta/config.yaml"), runners).unwrap();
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

/// Each session of `run` in order: its step, its runner, and the model a person reads.
fn ran(run: &RunView) -> Vec<String> {
    let line = |session: &yunta_protocol::views::SessionView| {
        let effort = session.effort.as_deref().unwrap_or("no effort");
        let (step, runner) = (&session.node, &session.runner);
        format!("{step} {runner}: {} {effort}", session.model_name)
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
        model: model.map(|text| text.parse().unwrap()),
        delegated_actor: None,
        expected_revision: None,
    };
    engine.resolve_decision(&params, alice()).await
}

async fn resume(
    engine: &Engine,
    run: &RunView,
    runner: Option<&str>,
    model: Option<&str>,
) -> Result<RunView, ProtocolError> {
    let params = RunResumeParams {
        run_id: run.id.clone(),
        runner_override: runner.map(|name| RunnerName::parse(name).unwrap()),
        model: model.map(|text| text.parse().unwrap()),
        grant_tokens: None,
        delegated_actor: None,
    };
    engine.resume_run(&params, alice()).await
}

fn events(engine: &Engine, run: &RunView) -> Vec<Event> {
    engine.events_for_run(&run.id).unwrap()
}

/// What the CLI of each session of `run` was asked for: `build: claude-opus-5-6`.
fn asked_of_the_clis(engine: &Engine, run: &RunView) -> Vec<String> {
    let asked = |event: &Event| match &event.body {
        EventBody::SessionOpened {
            node,
            requested_model,
            ..
        } => Some(format!(
            "{node}: {}",
            requested_model.as_deref().unwrap_or("nothing")
        )),
        _ => None,
    };
    events(engine, run).iter().filter_map(asked).collect()
}

/// The sessions of `engine` run in `mode` from here on.
fn from_here_on(engine: &Engine, mode: ProtocolTestMode) {
    let factory = ProtocolTestProvider::factory(mode, TestProviderTrace::new());
    engine.set_provider_factory(factory);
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
defaults: { runner: plain, on_failure: { \"*\": ask } }
nodes:
  build: { kind: agent, prompt: Build it, outputs: { summary: text } }
  polish: { kind: agent, after: [build], loads: person, prompt: Polish it, outputs: { summary: text } }
";
    let plain = BUILD.replace("runner: builder", "runner: plain");
    let project = Project::new(&[("steps", steps), ("plain", &plain)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let stands_for = |workflow: &str| {
        let report = preflight(&engine, &request(workflow, &[]));
        assert!(report.ok(), "{report:#?}");
        let mut runners = report.execution.runners.into_iter();
        let plain = runners.find(|runner| runner.name.as_str() == "plain");
        plain.unwrap().model.map(|model| model.to_string())
    };
    assert_eq!(stands_for("plain").as_deref(), Some("Opus 5.6 · Medium"));
    assert_eq!(stands_for("steps"), None, "one of its steps runs another");

    let run = start(&engine, "steps", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        ["build: claude-opus-5-6", "polish: nothing"]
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

/// A runner a resume names starts on the step the run goes back to, so it runs the default of
/// what that step loads.
///
/// Reached by: `crates/domain/src/model.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_runner_a_resume_names_loads_what_the_step_does() {
    for (loads, asked) in [
        ("run", "build: claude-opus-5-6"),
        ("person", "build: nothing"),
    ] {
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

/// `auto` is the model a provider runs by default, in a pick as in a runner: the run keeps the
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

/// A pick replaces the runner a step asks for and nothing else of its chain: when the account
/// of the picked model has no quota left, or has no access to it, the runner's fallback goes on,
/// and the session says which model it took over from and why.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_picked_model_that_cannot_go_on_leaves_the_step_to_the_fallback() {
    let backed = BUILD.replace("runner: builder", "runner: backed");
    let message = || "refused by the account".to_owned();
    for (cause, because) in [
        (
            SessionFailureCause::QuotaExhausted { message: message() },
            "ran out of quota",
        ),
        (
            SessionFailureCause::RefusedAuthentication { message: message() },
            "is not available on this account",
        ),
        (
            SessionFailureCause::RefusedModel { message: message() },
            "is not available on this account",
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

/// A session of `provider` whose CLI says `models` before it answers, in this order.
fn answering_with(provider: &str, models: &[&str]) -> ProtocolTestMode {
    let said = |model: &&str| SessionEvent::ModelResolved {
        model: (*model).to_owned(),
    };
    ProtocolTestMode::Saying {
        provider: provider.to_owned(),
        turns: vec![SaidInTurn {
            before_its_work: models.iter().map(said).collect(),
            after_its_end: Vec::new(),
        }],
    }
}

/// A CLI can put another model in the place of the one its session was asked for. Nobody picked
/// that one, so the session keeps the name of its own.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_session_keeps_the_model_it_was_asked_for_when_its_cli_moves_to_another() {
    let project = Project::new(&[("build", BUILD)]);
    let moved = answering_with("claude", &["claude-opus-5-6", "claude-haiku-5-5"]);
    let engine = project.engine(moved);
    let run = start(&engine, "build", &[]).await;
    assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
    assert_eq!(ran(&run), ["build builder: Opus 5.6 high"]);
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
    assert_eq!(stopped.runner.as_str(), "builder");
    assert_eq!(stopped.role, None);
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
    let backed = BUILD.replace("runner: builder", "runner: backed");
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
    // The pick is for the runner the step asks for, not for the fallback that stopped last.
    assert_eq!(stopped.runner.as_str(), "backed");
    assert_eq!(stopped.model.unwrap().name, "GPT 6.3 Astra");
}

/// The account a person waits for is the one that ran out, which is the fallback's when the
/// provider of the first model refused it for another reason.
///
/// Reached by: `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_quota_question_names_the_account_that_ran_out() {
    let backed = BUILD.replace("runner: builder", "runner: backed");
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
        "{RUNNERS}commands:\n  lint: {{ cmd: \"false\" }}\n"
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
        let StoppedSessionView { step, runner, .. } = stopped.stopped_on.clone().unwrap();
        assert_eq!((step.as_str(), runner.as_str()), ("build", "builder"));

        let run = resume(&engine, &stopped, None, model).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        assert_eq!(ran(&run).last().unwrap(), goes_on_with);
        assert_eq!(run.stopped_on, None);
    }
}

/// A run a person stopped in the middle of a session names it too, and goes on with another
/// model the same way.
///
/// Reached by: `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_run_stopped_in_the_middle_of_a_session_goes_on_with_another_model() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(ProtocolTestMode::WaitForSteerOrInterrupt);
    let (says, mut said) = tokio::sync::mpsc::channel(1);
    engine.set_voice_sink(Arc::new(move |voice| drop(says.try_send(voice.run_id))));
    let request = request("build", &[]);
    let stop = async {
        let run = said.recv().await.expect("a session that speaks");
        engine.stop_run(&run, alice()).await.unwrap()
    };
    let (_, stopped) = tokio::join!(engine.start_run(&request, alice()), stop);
    assert_eq!(stopped.status, RunStatus::Stopped, "{stopped:#?}");
    let on = stopped
        .stopped_on
        .clone()
        .expect("the session it stopped on");
    assert_eq!((on.step.as_str(), on.runner.as_str()), ("build", "builder"));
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
            refused.fix,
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

    // A model for the runner is for more than the failed step, so a resume keeps it.
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &[]).await;
    let stopped = engine.stop_run(&run.id, alice()).await.unwrap();
    let of_the_runner = Some("@builder=claude-haiku-5-5");
    let waits = resume(&engine, &stopped, None, of_the_runner)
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
        ("retry", "@reviewer=claude-haiku-5-5", "unknown_runner"),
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
    for (runner, model, rule) in [
        (None, "opsu", "unknown_model"),
        (None, "claude-opus-5-5", "policy_model_denied"),
        (None, "gpt-6.2-sol", "policy_provider_denied"),
        (Some("spare"), "claude-haiku-5-5", "model_and_runner"),
    ] {
        let refused = resume(&engine, &stopped, runner, Some(model))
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
  build: { kind: agent, runner: builder, prompt: Build it, outputs: { summary: text } }
  check: { kind: agent, runner: small, after: [build], prompt: Check it, outputs: { summary: text } }
";
    let project = Project::new(&[("two", two)]);
    project.configure(&format!(
        "{RUNNERS}  small: {{ provider: claude, model: haiku }}\n"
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
        model: model.map(|text| text.parse().unwrap()),
        delegated_actor: None,
        expected_revision: None,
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
            let rule = again.err().and_then(|refused| refused.rule);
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
    assert!(refused.fix.starts_with(said), "{refused:?}");
    assert!(engine.list_runs().unwrap().is_empty());
}

/// A review that finished stays, so its reviewer is what it ran, for the answer and for the
/// launch after it: a pick for the whole step, or for the runner two reviewers share, is for the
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

/// A model for a run that stopped on one of several reviewers of a runner is for every session of
/// that runner from there on, its other reviewers and later steps included, so an account without
/// quota is one decision. Only where they must differ is it for that reviewer alone.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/engine/src/live_models.rs`
#[tokio::test]
async fn a_model_to_go_on_with_is_for_every_reviewer_that_may_share_it() {
    let twins = REVIEWED
        .replace("[reviewer, reviewer-alt]", "[reviewer, reviewer]")
        .replace("    independence: model\n", "")
        + "  polish: { kind: agent, runner: reviewer, after: [review], prompt: Polish it, outputs: { summary: text } }\n";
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
    assert_eq!(failure(&engine, &run).stopped_on.unwrap().role, None);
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
    let role = failure(&engine, &run).stopped_on.unwrap().role;
    assert_eq!(role.as_ref().map(RunnerName::as_str), Some("review-1"));
}

/// `rebind` takes what the configuration says now, so it drops the model picked before for that
/// runner, and the run fixes the version the new rule stands for then.
///
/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/model.rs`
#[tokio::test]
async fn a_rebind_drops_the_model_picked_for_its_runner() {
    let project = Project::new(&[("build", BUILD)]);
    let engine = project.engine(quota_spent(1));
    let run = start(&engine, "build", &["claude-haiku-5-5"]).await;
    project.configure(&RUNNERS.replace(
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
            EventBody::RunnerRebound { model, .. } => model.as_ref().map(ToString::to_string),
            _ => None,
        })
        .collect();
    assert_eq!(rebound, ["GPT 6.3 Astra · Medium"]);
}

/// A model is enough for a runner nobody configured: the run defines it for itself, and the
/// configuration's own runners stay as they are.
///
/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/execution.rs`
#[tokio::test]
async fn a_picked_model_defines_a_runner_nobody_configured() {
    let asks = BUILD.replace("runner: builder", "runner: scribe");
    let project = Project::new(&[("scribe", &asks)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let without = preflight(&engine, &request("scribe", &[]));
    assert!(!without.ok(), "{without:#?}");

    let picked = preflight(&engine, &request("scribe", &["@scribe=claude-haiku-5-5"]));
    assert!(picked.ok(), "{picked:#?}");
    let declared: Vec<_> = picked
        .execution
        .runners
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

/// `agy` is the program of Antigravity, and a runner can write that name. The lists and the
/// organization have the provider by its own, so every view says that one, and a policy that
/// allows it lets the run go on.
///
/// Reached by: `crates/domain/src/config.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_runner_can_write_another_name_of_its_provider() {
    let project = Project::new(&[("build", BUILD)]);
    project.configure("version: 1\nrunners:\n  builder: { provider: agy, model: gemini-neon }\n");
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
    let builder = &report.execution.runners[0];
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
         runners:\n  builder: { provider: team, model: opus }\n",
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
    let builder = &report.execution.runners[0];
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
    let plain = BUILD.replace("runner: builder", "runner: plain");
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
