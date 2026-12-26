//! A model that cannot go on, as the thread tells it: which one took over by itself, and which one
//! a person picked.

use serde_json::json;
use yunta_domain::id::RunnerName;
use yunta_domain::model::ModelPick;
use yunta_domain::session_model::RelayCause;
use yunta_protocol::methods::RunResumeParams;
use yunta_providers::port::SessionFailureCause;

use crate::cast::{says, stays_in, submits, Act, Scene, Script};
use crate::project::{ana, lines, Project};
use crate::stories::SMALL_REQUEST;

const SAY: &str = "version: 1
defaults: { runner: builder, on_failure: { \"*\": ask } }
inputs: { request: { type: text } }
nodes:
  answer: { kind: agent, permissions: read, prompt: Say when the wait stops growing., outputs: { summary: text } }
";

/// The question of a step whose account has no quota left.
const ASKED: &str =
    "Claude Code ran out of quota. How should the run go on? | The answer step was \
                     using Opus 5.6, and builder has no fallback. Wait and retry, or go on with \
                     another model.";

const DONE: &str = "It stops growing at attempt 5.";

fn answers() -> Vec<Act> {
    vec![
        stays_in("answer", "cat src/retry.rs"),
        submits("summary", json!("At attempt 5.")),
        says(DONE),
    ]
}

/// The account runs out before Opus says a word.
fn opus_has_no_quota(scene: &Scene<'_>) -> Vec<Act> {
    if scene.model == "claude-opus-5-6" {
        return vec![Act::Fails(SessionFailureCause::QuotaExhausted {
            message: "You've hit your limit".into(),
        })];
    }
    answers()
}

fn opus_is_not_on_this_plan(scene: &Scene<'_>) -> Vec<Act> {
    if scene.model == "claude-opus-5-6" {
        return vec![Act::Fails(SessionFailureCause::RefusedModel {
            message: "model not found".into(),
        })];
    }
    answers()
}

fn sonnet() -> ModelPick {
    ModelPick {
        runner: Some(RunnerName::parse("builder").unwrap()),
        model: "claude-sonnet-5-6".into(),
        ..ModelPick::default()
    }
}

#[tokio::test]
async fn an_answer_with_another_model_says_which_one_the_run_goes_on_with() {
    let mut at = Project::with(&[("say", SAY)], opus_has_no_quota);
    let run = at.runs("say", Some(SMALL_REQUEST)).await;
    let told = lines(&at.thread(&run));
    assert_eq!(told[2], format!("{ASKED} | open"), "{told:#?}");

    at.answers_with(&run, "retry", |answer| answer.model = Some(sonnet()))
        .await;
    at.settles().await;
    assert_eq!(
        lines(&at.thread(&run))[2..4],
        [
            format!("{ASKED} | Goes on with Sonnet 5.6 · High for builder, you chose it"),
            format!("answer (builder · Sonnet 5.6 · High) done: {DONE}"),
        ]
    );
}

#[tokio::test]
async fn a_run_resumed_with_another_model_says_who_picked_it() {
    let mut at = Project::with(&[("say", SAY)], |_| answers());
    at.cast.hold("answer");
    let run = at.starts("say", Some(SMALL_REQUEST)).await;
    at.is_there("answer").await;
    at.engine.stop_run(&run, ana()).await.unwrap();
    at.settles().await;
    at.cast.let_go("answer");
    let resume = RunResumeParams {
        run_id: run.clone(),
        grant_tokens: None,
        runner_override: None,
        model: Some(sonnet()),
        delegated_actor: None,
    };
    at.engine.resume_run(&resume, ana()).await.unwrap();
    at.goes_on(&run);
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[3..5],
        [
            "good: You resumed the run with Sonnet 5.6 · High for builder".to_owned(),
            format!("answer (builder · Sonnet 5.6 · High) done: {DONE}"),
        ],
        "{told:#?}"
    );
}

#[tokio::test]
async fn a_step_says_why_another_model_took_over() {
    let mut at = Project::with(&[("say", SAY)], opus_is_not_on_this_plan);
    at.builder_falls_back();
    let run = at.runs("say", Some(SMALL_REQUEST)).await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[1],
        format!("answer (builder · Opus 5.6 → Sonnet 5.6) done: {DONE}"),
        "{told:#?}"
    );
    let sessions = at.view(&run).sessions;
    let took_over = sessions[1].took_over.as_ref().unwrap();
    assert_eq!(took_over.from, "Opus 5.6");
    assert_eq!(took_over.because, RelayCause::Unavailable);
}

/// The configuration changes while the question waits, and the answer applies it.
#[tokio::test]
async fn an_answer_that_applies_the_configuration_says_what_its_runner_runs() {
    let mut at = Project::with(&[("say", SAY)], opus_has_no_quota);
    let run = at.runs("say", Some(SMALL_REQUEST)).await;
    at.builder_runs_sonnet();
    at.answers(&run, "rebind").await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        told[2],
        format!("{ASKED} | builder goes on with Sonnet 5.6 · High, you chose it"),
        "{told:#?}"
    );
}

const REVIEWED: &str = "version: 1
defaults: { runner: builder, on_failure: { \"*\": ask } }
inputs: { request: { type: text } }
nodes:
  review: { kind: agent, permissions: read, runners: [reviewer, reviewer-alt], independence: model, prompt: Review the wait., outputs: { summary: text } }
";

/// Both CLIs say which model answers. The one of the first reviewer says `not_opus`.
fn reviews(scene: &Scene<'_>, not_opus: &'static str) -> Vec<Act> {
    let answers = if scene.model == "claude-opus-5-6" {
        not_opus
    } else {
        "claude-sonnet-5-6"
    };
    vec![
        Act::AnswersAs(answers),
        submits("summary", json!("It stops growing.")),
        says(DONE),
    ]
}

/// No check of the project failed when the reviews of a step are not by the different models it
/// asks for, or nobody can tell. So the step does not say that one did.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/thread/words.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_step_that_wants_different_models_says_why_its_reviews_do_not_count() {
    let sonnet_too: Script = |scene| reviews(scene, "claude-sonnet-5-6");
    let nobody_knows: Script = |scene| reviews(scene, "corp-small");
    let alike = "Both reviewer-alt and reviewer ran on Sonnet 5.6, and this step asks for \
                 different models.";
    let unknown = "Yunta cannot tell which model reviewer ran on, and this step asks for \
                   different models.";
    for (script, why, first) in [
        (
            sonnet_too,
            alike,
            "Opus 5.6 → Sonnet 5.6) done: No findings".to_owned(),
        ),
        (
            nobody_knows,
            unknown,
            format!("Opus 5.6 · High) failed: {unknown}"),
        ),
    ] {
        let mut at = Project::with(&[("review", REVIEWED)], script);
        let run = at.runs("review", Some(SMALL_REQUEST)).await;
        assert_eq!(
            lines(&at.thread(&run))[1..],
            [
                format!("review · reviewer (reviewer · {first}"),
                "review · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) done: No findings".into(),
                format!(
                    "review failed. How should the run go on? | {why} Retry runs the same step \
                     again on the same commit. | open"
                ),
            ]
        );
    }
}
