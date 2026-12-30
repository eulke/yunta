//! A model that cannot go on, as the thread tells it: which one took over by itself, and which one
//! a person picked.

use serde_json::json;
use yunta_domain::id::AgentName;
use yunta_domain::model::ModelPick;
use yunta_domain::session_model::RelayCause;
use yunta_protocol::methods::RunResumeParams;
use yunta_protocol::thread::{RunThread, ThreadEntryBody};
use yunta_providers::port::SessionFailureCause;

use crate::cast::{says, stays_in, submits, Act, Scene, Script};
use crate::project::{ana, lines, Project};
use crate::stories::SMALL_REQUEST;

const SAY: &str = "version: 1
defaults: { role: builder, on_failure: { \"*\": ask } }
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

pub fn sonnet() -> ModelPick {
    ModelPick {
        role: Some(AgentName::parse("builder").unwrap()),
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
            format!(
                "answer (builder · Sonnet 5.6 · High) [Visited 2 times: failed once, then done] \
                 done: {DONE}"
            ),
        ]
    );
}

/// A run that stopped in the middle of its step goes on with what the person gives it, and says
/// the model of it: they pick a model, or name an agent profile, which says nothing by its name.
///
/// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/model_views.rs`
#[tokio::test]
async fn a_run_that_a_person_resumes_says_the_model_it_goes_on_with() {
    let alt = AgentName::parse("reviewer-alt").unwrap();
    for (model, agent_profile_override, how, by) in [
        (
            Some(sonnet()),
            None,
            "with Sonnet 5.6 · High for builder",
            "builder",
        ),
        (
            None,
            Some(alt),
            "on reviewer-alt with Sonnet 5.6 · High",
            "reviewer-alt",
        ),
        (None, None, "", "builder"),
    ] {
        let mut at = Project::with(&[("say", SAY)], |_| answers());
        at.cast.hold("answer");
        let run = at.starts("say", Some(SMALL_REQUEST)).await;
        at.is_there("answer").await;
        at.engine.stop_run(&run, ana()).await.unwrap();
        at.settles().await;
        at.cast.let_go("answer");
        let resume = RunResumeParams {
            run_id: run.clone(),
            grant: None,
            agent_profile_override,
            model,
        };
        at.engine.resume_run(&resume, ana()).await.unwrap();
        at.goes_on(&run);
        at.settles().await;
        let told = lines(&at.thread(&run));
        let resumed = format!("done: You resumed the run {how}");
        assert_eq!(told[3], resumed.trim_end(), "{told:#?}");
        assert!(
            told[4].starts_with(&format!("answer ({by} · ")),
            "{told:#?}"
        );
        assert!(told[4].ends_with(&format!(") done: {DONE}")), "{told:#?}");
    }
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

/// Sonnet takes the place of Opus and asks a question. The session that has the answer runs on
/// Opus alone.
fn another_model_asks(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("resolved as `") {
        return answers();
    }
    let question =
        json!({ "id": "from", "text": "From which attempt?", "type": "text", "required": true });
    vec![
        Act::AnswersAs("claude-sonnet-5-6"),
        Act::Calls("ask", json!({ "questions": [question] })),
    ]
}

/// The sessions of two visits are one conversation, and each visit is a row that names who worked
/// in it.
///
/// Reached by: `crates/engine/src/model_views.rs`, `crates/domain/src/relay.rs`
#[tokio::test]
async fn a_row_does_not_name_who_answered_in_an_earlier_visit() {
    let mut at = Project::with(&[("say", SAY)], another_model_asks);
    let run = at.runs("say", Some(SMALL_REQUEST)).await;
    at.answers_with(&run, "answer", |answer| {
        answer.answers = [("from".to_owned(), json!("The first"))].into();
    })
    .await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    assert_eq!(
        [&told[1], &told[3]],
        [
            "answer (builder · Opus 5.6 → Sonnet 5.6) (over) asked: Asked 1 question",
            &format!("answer (builder · Opus 5.6 · High) done: {DONE}"),
        ],
        "{told:#?}"
    );
}

/// The configuration changes while the question waits, and the answer applies it.
#[tokio::test]
async fn an_answer_that_applies_the_configuration_says_what_its_agent_profile_runs() {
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
defaults: { role: builder, on_failure: { \"*\": ask } }
inputs: { request: { type: text } }
nodes:
  review: { kind: agent, permissions: read, roles: [reviewer, reviewer-alt], independence: model, prompt: Review the wait., outputs: { summary: text } }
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

/// Each CLI says which model answers, and Opus has no quota left.
fn reviews_without_opus(scene: &Scene<'_>) -> Vec<Act> {
    let answers = match scene.model {
        "claude-opus-5-6" => return opus_has_no_quota(scene),
        "claude-haiku-5-5" => "claude-haiku-5-5",
        _ => "claude-sonnet-5-6",
    };
    vec![
        Act::AnswersAs(answers),
        submits("summary", json!("It stops growing.")),
        says(DONE),
    ]
}

/// What each row of a step says last when it is open: why its work is not done.
fn whys(thread: &RunThread) -> Vec<(String, Option<String>)> {
    let rows = thread.every_row();
    let rows = rows.filter_map(|entry| match &entry.body {
        ThreadEntryBody::Step { label, why, .. } => Some((label.clone(), why.clone())),
        _ => None,
    });
    rows.collect()
}

/// The first reviewer has no quota left, and the CLI of the second one does not take the request.
fn no_reviewer_can(scene: &Scene<'_>) -> Vec<Act> {
    if scene.model == "claude-opus-5-6" {
        return opus_has_no_quota(scene);
    }
    vec![Act::Fails(SessionFailureCause::FlaggedRequest {
        message: "This request triggered safeguards".into(),
    })]
}

/// A question tells why its step failed, so the row keeps it to itself until somebody answers, and
/// then nothing else in the thread says it.
///
/// Reached by: `crates/engine/src/thread/step.rs`, `crates/engine/src/thread.rs`
#[tokio::test]
async fn a_row_says_why_it_failed_once_no_question_does() {
    let mut at = Project::with(&[("say", SAY)], opus_has_no_quota);
    let run = at.runs("say", Some(SMALL_REQUEST)).await;
    let answer = "answer".to_owned();
    assert_eq!(whys(&at.thread(&run)), [(answer.clone(), None)]);

    at.answers_with(&run, "retry", |answer| answer.model = Some(sonnet()))
        .await;
    at.settles().await;
    let out = "The provider account's quota is exhausted".to_owned();
    assert_eq!(
        whys(&at.thread(&run)),
        [(answer.clone(), Some(out)), (answer, None)]
    );
}

/// The step fails with what stopped one of its reviewers. The row of another one says what stopped
/// that one, and says it while the question is open, which tells of the first alone.
///
/// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn each_reviewer_says_what_stopped_it() {
    let mut at = Project::with(&[("review", REVIEWED)], no_reviewer_can);
    let run = at.runs("review", Some(SMALL_REQUEST)).await;
    let thread = at.thread(&run);
    let flagged = "The model does not take requests flagged as unsafe";
    let told = lines(&thread);
    assert_eq!(
        told[1..3],
        [
            "review · reviewer (reviewer · Opus 5.6 · High) failed and asks: The provider \
             account's quota is exhausted"
                .to_owned(),
            format!(
                "review · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) failed and asks: {flagged}"
            ),
        ],
        "{told:#?}"
    );
    let [reviewer, alt] = ["reviewer", "reviewer-alt"].map(|role| format!("review · {role}"));
    assert_eq!(
        whys(&thread),
        [(reviewer, None), (alt, Some(flagged.to_owned()))]
    );
}

/// Opus does not take the request while the other reviewer asks the person. Both make their review
/// once they are told the answer.
fn one_asks_and_opus_is_flagged(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told("resolved as `") {
        return reviews(scene, "claude-opus-5-6");
    }
    if scene.model == "claude-opus-5-6" {
        return vec![Act::Fails(SessionFailureCause::FlaggedRequest {
            message: "This request triggered safeguards".into(),
        })];
    }
    another_model_asks(scene)
}

/// A reviewer that stopped while another one waits for an answer does not work any more, and its
/// step has not failed. Its row says why it stopped and what comes, and then stays as it ended.
///
/// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/cut.rs`, `crates/engine/src/thread/step.rs`
#[tokio::test]
async fn a_reviewer_that_stopped_says_that_it_waits_for_the_answer_to_another() {
    let mut at = Project::with(&[("review", REVIEWED)], one_asks_and_opus_is_flagged);
    let run = at.runs("review", Some(SMALL_REQUEST)).await;
    let rows = |at: &Project| -> Vec<String> {
        let told = lines(&at.thread(&run)).into_iter();
        told.filter(|line| line.starts_with("review · ")).collect()
    };
    let last = |at: &Project| -> Vec<Option<String>> {
        let whys = whys(&at.thread(&run)).into_iter();
        whys.map(|(_, why)| why).collect()
    };
    let flagged = "review · reviewer (reviewer · Opus 5.6 · High)";
    let asked = "review · reviewer-alt (reviewer-alt · Sonnet 5.6 · High)";
    let why = "The model does not take requests flagged as unsafe";
    let waits = format!("{why} · it starts again with the answer");
    assert_eq!(
        rows(&at),
        [
            format!("{flagged} stopped: {waits}"),
            format!("{asked} needs you: "),
        ]
    );
    assert_eq!(last(&at), [Some(waits), None]);

    at.answers_with(&run, "answer", |answer| {
        answer.answers = [("from".to_owned(), json!("The first"))].into();
    })
    .await;
    at.settles().await;
    assert_eq!(
        rows(&at),
        [
            format!("{flagged} (over) failed: {why}"),
            format!("{asked} (over) asked: Asked 1 question"),
            format!("{flagged} done: No findings"),
            format!("{asked} done: No findings"),
        ]
    );
    assert_eq!(last(&at), [Some(why.to_owned()), None, None, None]);
}

/// A retry makes the reviews that are missing. One that stays opens no session, so it has the row
/// where it was made and no other.
///
/// Reached by: `crates/engine/src/thread.rs`
#[tokio::test]
async fn a_review_that_stays_has_no_row_in_the_visit_after() {
    let mut at = Project::with(&[("review", REVIEWED)], reviews_without_opus);
    let run = at.runs("review", Some(SMALL_REQUEST)).await;
    at.answers_with(&run, "retry", |answer| {
        answer.model = Some("review@reviewer=claude/claude-haiku-5-5".parse().unwrap());
    })
    .await;
    at.settles().await;
    let told = lines(&at.thread(&run));
    let rows = told.iter().filter(|line| line.starts_with("review · "));
    assert_eq!(
        rows.collect::<Vec<_>>(),
        [
            "review · reviewer (reviewer · Opus 5.6 · High) (over) failed: The provider \
             account's quota is exhausted",
            "review · reviewer-alt (reviewer-alt · Sonnet 5.6 · High) done: No findings",
            "review · reviewer (reviewer · Haiku 5.5) [Visited 2 times: failed once, then done] \
             done: No findings",
        ],
        "{told:#?}"
    );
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
            format!("Opus 5.6 · High) failed and asks: {unknown}"),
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
