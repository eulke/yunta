//! What a plan leaves to a person: a step somebody else does, a day that has to come first, and a
//! plan an agent made for itself that cannot be built in one go. What the steps of a plan do
//! around a question or a day is in [`crate::building`].

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use yunta_domain::document::DocumentKind;
use yunta_domain::event::{DecisionKind, EventBody, RunStatus, TaskCloser};
use yunta_domain::id::RunId;
use yunta_domain::plan::card::{PlanBlockBody, PlanStepState, StepRow};
use yunta_forge::port::ForgePort;
use yunta_protocol::thread::{AddresseeKind, RunThread, ThreadEntryBody};

use crate::building::{
    after_a_day, answers, asked, days_that_came, events, lets_go, plays, question_about, says_done,
    step, times, told, told_of, BUILT, LOOKED_AT, SECONDS_OF_A_DAY,
};
use crate::cast::{writes, Act, Scene, Script};
use crate::plans::last_plan;
use crate::project::{ana, line, reader, steps, Project};

fn one_is_asked_after_a_day(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![step("a", &[]), asked("b", &["a"], after_a_day())];
    plays(scene, steps, |_| None)
}

async fn goes_on(at: &mut Project, run: &RunId) {
    at.goes_on(run);
    at.settles().await;
}

/// The day counts from when the step it waits for closed, to the minute.
///
/// Reached by: `crates/domain/src/plan/work.rs`, `crates/engine/src/engine.rs`
#[tokio::test]
async fn a_question_that_waits_a_day_opens_once_and_when_the_day_is_over() {
    let mut at = Project::with(&[("built", BUILT)], one_is_asked_after_a_day);
    let run = at.runs("built", None).await;
    let rests = ["starts", "a starts", "a closed", "b waits", "rests"];
    assert_eq!(told(&at, &run), rests);
    assert_eq!(at.view(&run).status, RunStatus::Held);

    at.hands.pass(SECONDS_OF_A_DAY - 60);
    assert_eq!(days_that_came(&at), 0, "it is 23:59");
    goes_on(&mut at, &run).await;
    assert_eq!(times(&at, &run, "b asks"), 0);

    at.hands.pass(60);
    assert_eq!(days_that_came(&at), 1, "it is 24:00");
    for _ in 0..10 {
        goes_on(&mut at, &run).await;
        at.hands.pass(60);
        assert_eq!(days_that_came(&at), 0);
    }
    assert_eq!(times(&at, &run, "b asks"), 1);
    assert_eq!(at.view(&run).status, RunStatus::Waiting);
}

#[tokio::test]
async fn a_day_that_came_while_nobody_was_there_asks_once() {
    let mut at = Project::with(&[("built", BUILT)], one_is_asked_after_a_day);
    let run = at.runs("built", None).await;
    at.hands.pass(3 * SECONDS_OF_A_DAY);
    at.restarts();
    assert_eq!(days_that_came(&at), 1);
    assert_eq!(days_that_came(&at), 0);
    goes_on(&mut at, &run).await;
    assert_eq!(times(&at, &run, "b asks"), 1);
    answers(&at, &run, "b", "start_it");
    goes_on(&mut at, &run).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(says_done(&at, &run), ["a", "b"]);
    let answered = answer_in_the_thread(&at, &run);
    assert_eq!(answered, "Go ahead with step 2, you chose it");
}

/// What the thread says of the one question of the run once it has its answer.
fn answer_in_the_thread(at: &Project, run: &RunId) -> String {
    let rows = at.thread(run).entries;
    let asked = rows
        .iter()
        .filter(|entry| matches!(entry.body, ThreadEntryBody::Decision { .. }));
    let asked: Vec<String> = asked.map(line).collect();
    let [one] = asked.as_slice() else {
        panic!("one question: {asked:#?}");
    };
    one.rsplit(" | ").next().unwrap().to_owned()
}

/// A step that Marta does, once `after` are closed.
fn of_marta(id: &str, after: &[&str]) -> Value {
    json!({
        "id": id, "title": format!("Read {id} aloud"), "does": "She reads it to the room.",
        "who": "Marta", "leaves": "What the room said", "depends_on": after,
    })
}

const HEARD: &str = "Say it twice, the room is loud.";

fn marta_between_two(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![step("a", &[]), of_marta("b", &["a"]), step("c", &["b"])];
    plays(scene, steps, |id| {
        let heard = if scene.is_told(HEARD) {
            "done, and done\n"
        } else {
            "done\n"
        };
        (id == "c").then(|| vec![writes("src/c.txt", heard)])
    })
}

/// Reached by: `crates/engine/src/exec_loop/steps.rs`, `crates/engine/src/engine.rs`,
/// `crates/engine/src/exec_loop/prompt.rs`
#[tokio::test]
async fn a_step_somebody_else_does_is_closed_by_who_says_it_is_done() {
    let mut at = Project::with(&[("built", BUILT)], marta_between_two);
    let run = at.runs("built", None).await;
    assert_eq!(
        told(&at, &run),
        ["starts", "a starts", "a closed", "b asks", "rests"]
    );
    let asks = at.open(&run);
    assert_eq!(asks.kind, DecisionKind::StepDone);
    let before = at.view(&run).head_commit;
    let rows: Vec<String> = at.thread(&run).entries.iter().map(line).collect();
    assert!(
        rows.contains(&"plan (builder · Opus 5.6 · High) done: 3 steps, 2 with a proof".into()),
        "{rows:#?}"
    );

    at.answers_with(&run, "it_is_done", |answer| {
        answer.text = Some(HEARD.to_owned())
    })
    .await;
    at.settles().await;
    let rest = [
        "b told it_is_done",
        "b closed",
        "goes on",
        "c starts",
        "c closed",
        "ends",
    ];
    assert_eq!(told(&at, &run)[5..], rest, "nobody here starts it");
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    let answered = answer_in_the_thread(&at, &run);
    assert_eq!(answered, format!("Step 2 is done, you said so \"{HEARD}\""));

    let log = events(&at, &run);
    let answered = log
        .iter()
        .position(|event| {
            matches!(&event.body, EventBody::DecisionResolved { decision, .. } if *decision == asks.decision)
        })
        .unwrap();
    let closed = &log[answered + 1];
    let EventBody::TaskClosed {
        task,
        commit,
        closed_by,
        ..
    } = &closed.body
    else {
        panic!("the answer closes the step: {:?}", closed.body);
    };
    assert_eq!((task.as_str(), commit), ("b", &None));
    let by = TaskCloser::Person {
        decision: asks.decision,
    };
    assert_eq!((closed_by, &closed.actor), (&by, &ana()));

    // What she says reaches the one that waited for her.
    let head = at.view(&run).head_commit;
    assert_eq!(at.text_at(&head, "src/c.txt"), "done, and done\n");
    assert_eq!(at.text_at(&before, "src/a.txt"), "done\n");
}

/// The same step waits for whoever can answer and for somebody else in the eyes of the others, in
/// the thread and on the page of the plan.
///
/// Reached by: `crates/engine/src/thread/service.rs`, `crates/domain/src/plan/telling.rs`
#[tokio::test]
async fn a_step_that_asks_says_to_each_reader_whether_it_waits_for_them() {
    let mut at = Project::with(&[("built", BUILT)], marta_between_two);
    let run = at.runs("built", None).await;
    for (name, may, waits) in [
        ("ana", true, "needs you"),
        ("luz", false, "waiting for an approver"),
    ] {
        let thread = at.read(&run, name, may);
        let (card, document) = last_plan(&thread);
        let line = card.steps().find(|line| line.step.id.as_str() == "b");
        let says = &line.unwrap().says;
        assert_eq!(
            says.last().map(String::as_str),
            Some(waits),
            "{name}: {says:?}"
        );
        let page = at.engine.run_plan(&run, document, &reader(name, may));
        assert_eq!(page.unwrap().card, *card, "{name}");
    }
}

fn everybody_else(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        of_marta("a", &[]),
        of_marta("b", &["a"]),
        of_marta("c", &[]),
    ];
    plays(scene, steps, |_| None)
}

#[tokio::test]
async fn a_plan_of_steps_for_other_people_is_a_list_of_questions() {
    let mut at = Project::with(&[("built", BUILT)], everybody_else);
    let run = at.runs("built", None).await;
    let base = at.view(&run).head_commit;
    let rows: Vec<String> = at.thread(&run).entries.iter().map(line).collect();
    assert!(
        rows.contains(&"plan (builder · Opus 5.6 · High) done: 3 steps".into()),
        "nothing here proves what other people do: {rows:#?}"
    );
    assert_eq!(told(&at, &run), ["starts", "a asks", "c asks", "rests"]);
    for (step, option) in [("a", "it_is_done"), ("b", "it_is_done"), ("c", "leave_out")] {
        answers(&at, &run, step, option);
        goes_on(&mut at, &run).await;
    }
    assert_eq!(told(&at, &run).last().unwrap(), "ends");
    let view = at.view(&run);
    assert_eq!((view.status, view.head_commit), (RunStatus::Finished, base));
    assert_eq!(view.sessions.len(), 1, "only the one that planned");
}

/// One agent plans for itself, and a command comes after it.
const OWN: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  work: { kind: tasks, plan: self, prompt: "Plan and build it." }
  tell: { kind: command, after: [work], script: "true" }
"#;

/// Its agent goes on working after it hands the plan in, until its session is over.
fn plans_a_stop_for_itself(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![step("a", &[]), asked("b", &["a"], lets_go())];
    let mut acts = plays(scene, steps, |id| {
        let of_its_plan = scene.is_told("Everything says done.");
        let says = if of_its_plan {
            "done by its plan\n"
        } else {
            "done\n"
        };
        Some(vec![writes(crate::building::file_of(id), says)])
    });
    if !scene.is_told("### Current Task (`") {
        acts.push(writes("src/h.txt", "done too soon\n"));
    }
    acts
}

fn plans_and_builds(scene: &Scene<'_>) -> Vec<Act> {
    let mut acts = plays(scene, vec![step("a", &[]), step("b", &["a"])], |_| None);
    acts.push(writes("src/a.txt", "done\n"));
    acts.push(writes("src/b.txt", "done\n"));
    acts
}

/// Reached by: `crates/engine/src/exec_loop/own_plan.rs`, `crates/engine/src/exec_loop/tasks.rs`,
/// `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn an_own_plan_with_a_stop_is_built_step_by_step_after_its_session_ends() {
    let mut at = Project::with(&[("own", OWN)], plans_a_stop_for_itself);
    let run = at.runs("own", None).await;
    assert_eq!(
        told(&at, &run),
        ["starts", "a starts", "a closed", "b asks", "rests"]
    );
    let log = events(&at, &run);
    let seq = |of: &dyn Fn(&EventBody) -> bool| {
        let event = log.iter().find(|event| of(&event.body));
        event.expect("it happened").seq
    };
    let handed_in = seq(&|body| {
        matches!(
            body,
            EventBody::DocumentAccepted {
                doc_kind: DocumentKind::Tasks,
                ..
            }
        )
    });
    let its_session_ends = seq(&|body| matches!(body, EventBody::SessionClosed { .. }));
    let first_step = seq(&|body| matches!(body, EventBody::TaskStarted { .. }));
    assert!(handed_in < its_session_ends && its_session_ends < first_step);
    let rows: Vec<String> = at.thread(&run).entries.iter().map(line).collect();
    assert!(
        rows.contains(&"work (builder · Opus 5.6 · High) done: 2 steps, each with a proof".into()),
        "the one that planned is over while the run waits: {rows:#?}"
    );

    at.answers(&run, "start_it").await;
    at.settles().await;
    let rest = ["b told start_it", "goes on", "b starts", "b closed", "ends"];
    assert_eq!(told(&at, &run)[5..], rest);
    let view = at.view(&run);
    assert_eq!(view.status, RunStatus::Finished);
    assert_eq!(
        says_done(&at, &run),
        ["a", "b"],
        "what it did after handing in its plan is nobody's work"
    );
    assert_eq!(
        at.text_at(&view.head_commit, "src/b.txt"),
        "done by its plan\n"
    );

    // Both parts are the work of one node, and it leaves its plan as one that built it all.
    assert_eq!(view.sessions.len(), 3);
    assert!(view
        .sessions
        .iter()
        .all(|session| session.node.as_str() == "work"));
    let of_each = view.sessions.iter().map(|session| {
        let used = session.accounting.as_ref().unwrap();
        used.tokens.output
    });
    let of_the_run = view.usage.models.iter().map(|model| model.tokens.output);
    assert_eq!(of_the_run.sum::<u64>(), of_each.sum::<u64>());
    let left = events(&at, &run)
        .into_iter()
        .find_map(|event| match event.body {
            EventBody::NodeFinished { node, outputs, .. } if node.as_str() == "work" => {
                Some(outputs)
            }
            _ => None,
        });
    let left = left.unwrap();
    let plan = left.values().next().expect("its plan");
    assert_eq!(plan["tasks"], json!(["a", "b"]));
}

#[tokio::test]
async fn an_own_plan_that_nothing_stops_is_built_where_it_was_written() {
    let mut at = Project::with(&[("own", OWN)], plans_and_builds);
    let run = at.runs("own", None).await;
    assert_eq!(told(&at, &run), ["starts", "a closed", "b closed", "ends"]);
    let view = at.view(&run);
    assert_eq!(view.status, RunStatus::Finished);
    assert_eq!(view.sessions.len(), 1);
    assert_eq!(says_done(&at, &run), ["a", "b"]);
}

/// One session did every step, so there is no moment at which the log says that some are done and
/// others are not. A daemon that died there would have the agent do them all again.
///
/// Reached by: `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn the_steps_of_an_own_plan_are_closed_at_once() {
    let mut at = Project::with(&[("own", OWN)], plans_and_builds);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (saw, engine) = (Arc::clone(&seen), Arc::downgrade(&at.engine));
    at.engine.set_run_event_sink(Arc::new(move |run| {
        if let Some(engine) = engine.upgrade() {
            let log = engine.events_for_run(run).unwrap();
            saw.lock().unwrap().push(told_of(&log, "work"));
        }
    }));
    let run = at.runs("own", None).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    let mut seen = std::mem::take(&mut *seen.lock().unwrap());
    seen.dedup();
    let whole = ["starts", "a closed", "b closed", "ends"];
    assert_eq!(seen, [&[][..], &whole[..1], &whole]);
}

/// The same agent, and one that edits beside it while its plan waits for a person.
const OWN_AND_ANOTHER: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  work: { kind: tasks, plan: self, prompt: "Plan and build it." }
  beside: { kind: agent, permissions: edit, scope: tree, prompt: "Write the guide." }
"#;

fn one_writes_beside_it(scene: &Scene<'_>) -> Vec<Act> {
    match scene.is_told("Write the guide.") {
        true => vec![writes("src/g.txt", "done\n")],
        false => plans_a_stop_for_itself(scene),
    }
}

fn one_undoes_its_first_step(scene: &Scene<'_>) -> Vec<Act> {
    match scene.is_told("Write the guide.") {
        true => vec![writes("src/a.txt", "gone\n")],
        false => plans_a_stop_for_itself(scene),
    }
}

/// The first step is on the branch and the plan is not over, so nothing is published of it yet.
/// Whoever edits meanwhile has to leave that step as it is, and can.
///
/// Reached by: `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn what_an_own_plan_closed_holds_for_who_edits_while_it_waits() {
    let scripts: [(Script, &str); 2] = [
        (one_writes_beside_it, "ends"),
        (one_undoes_its_first_step, "fails"),
    ];
    for (script, goes) in scripts {
        let mut at = Project::with(&[("both", OWN_AND_ANOTHER)], script);
        let run = at.runs("both", None).await;
        let log = events(&at, &run);
        let rests = ["a starts", "a closed", "b asks", "rests"];
        let told = told_of(&log, "beside");
        assert_eq!(told, [&rests[..], &["starts", goes]].concat());
        question_about(&at, &run, "b");
    }
}

/// The same agent, and a person who looks at its change and can send it back.
const OWN_LOOKED_AT: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  work: { kind: tasks, plan: self, prompt: "Plan and build it." }
  look:
    kind: gate
    after: [work]
    message: Is it right?
    shows: [changes]
    options: [{ id: fine, label: It is fine }, { id: adjust, label: Ask for changes, to: work }]
"#;

fn plans_a_stop_when_it_is_sent_back(scene: &Scene<'_>) -> Vec<Act> {
    let of_a_step = scene.is_told("### Current Task (`");
    if !of_a_step && !scene.is_told(KEEP_IT) {
        return plans_and_builds(scene);
    }
    plays(scene, vec![asked("c", &[], lets_go())], |id| {
        let says = if scene.is_told(KEEP_IT) {
            "done, and told of it again\n"
        } else {
            "done\n"
        };
        Some(vec![writes(crate::building::file_of(id), says)])
    })
}

/// The plan is the answer to what a person wrote, so no step of it owes them another.
///
/// Reached by: `crates/engine/src/exec_loop/tasks.rs`
#[tokio::test]
async fn a_note_that_an_own_plan_answers_is_not_asked_of_its_steps() {
    let script = plans_a_stop_when_it_is_sent_back;
    let mut at = Project::with(&[("looked", OWN_LOOKED_AT)], script);
    let run = at.runs("looked", None).await;
    at.answers_with(&run, "adjust", |answer| {
        answer.text = Some(KEEP_IT.to_owned())
    })
    .await;
    at.settles().await;
    at.answers(&run, "start_it").await;
    at.settles().await;
    assert_eq!(says_done(&at, &run), ["a", "b", "c"]);
    let head = at.view(&run).head_commit;
    assert_eq!(at.text_at(&head, "src/c.txt"), "done\n");
}

/// A daemon that dies while the plan waits for its yes has the next one go on with that plan.
#[tokio::test]
async fn an_own_plan_goes_on_after_a_restart_and_is_not_written_again() {
    let mut at = Project::with(&[("own", OWN)], plans_a_stop_for_itself);
    let run = at.runs("own", None).await;
    at.restarts();
    answers(&at, &run, "b", "start_it");
    goes_on(&mut at, &run).await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    assert_eq!(times(&at, &run, "a starts"), 1);
    assert_eq!(at.view(&run).sessions.len(), 3);
}

fn one_waits_for_a_yes(scene: &Scene<'_>) -> Vec<Act> {
    let ask = json!({ "what": "Let go of the old table", "when": "after a look at both" });
    let steps = vec![asked("a", &[], ask), step("b", &["a"])];
    plays(scene, steps, |_| None)
}

/// The questions that are open, as the thread words them, in the order of whom it asks first.
fn asked_in(thread: &RunThread) -> Vec<String> {
    let entry = |id: &str| thread.entries.iter().find(|entry| entry.id.contains(id));
    let of_each = thread.addressees.iter().filter_map(|takes| {
        let AddresseeKind::Decision { decision } = &takes.to else {
            return None;
        };
        match &entry(decision.as_str())?.body {
            ThreadEntryBody::Decision { question, .. } => Some(question.clone()),
            _ => None,
        }
    });
    of_each.collect()
}

/// The run cannot go on past its own question, so it goes first, and the one about a step is as
/// open as it.
///
/// Reached by: `crates/domain/src/fold.rs`, `crates/engine/src/thread.rs`,
/// `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_question_of_the_run_goes_before_one_about_a_step() {
    for step_first in [false, true] {
        let mut at = Project::with(&[("looked-at", LOOKED_AT)], one_waits_for_a_yes);
        let run = at.runs("looked-at", None).await;
        let thread = at.thread(&run);
        let questions = asked_in(&thread);
        assert_eq!(questions.len(), 2, "{questions:?}");
        assert_eq!(questions[1], "Let go of the old table?");
        let about_the_step = question_about(&at, &run, "a");
        let view = at.view(&run);
        let open: Vec<_> = view.decisions.iter().filter(|it| it.open).collect();
        assert_eq!(open.len(), 2);
        let mut of_the_run = open.iter().filter(|it| it.id != about_the_step);
        let of_the_run = of_the_run.next().unwrap().id.clone();

        let mut answers = [(&of_the_run, "fine"), (&about_the_step, "start_it")];
        if step_first {
            answers.reverse();
        }
        for (decision, option) in answers {
            assert_eq!(at.view(&run).status, RunStatus::Waiting);
            at.sends(&run, decision, option, ana(), |_| {}).unwrap();
            goes_on(&mut at, &run).await;
        }
        assert_eq!(at.view(&run).status, RunStatus::Finished);
        assert_eq!(says_done(&at, &run), ["a", "b"]);
    }
}

/// What a person ships shows what it is without.
const SHIPPED: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Build one step. }
  ship:
    kind: gate
    after: [work]
    message: Ship it?
    shows: [changes]
    options: [{ id: ship, label: Ship it }, { id: adjust, label: Ask for changes, to: plan }]
  pr: { kind: pull_request, after: [ship], title: Let go of the old table }
"#;

fn the_second_of_three_asks(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![
        step("a", &[]),
        asked("b", &["a"], lets_go()),
        step("c", &["b"]),
    ];
    plays(scene, steps, |_| None)
}

fn rows_of(thread: &RunThread) -> &[StepRow] {
    &steps(last_plan(thread).0).rows
}

/// The steps of the last plan with their states and what stands under each.
fn steps_of(thread: &RunThread) -> Vec<(PlanStepState, String)> {
    let (card, _) = last_plan(thread);
    let steps = card.steps();
    steps
        .map(|line| (line.state, line.says.join(", ")))
        .collect()
}

/// Reached by: `crates/engine/src/left_out.rs`, `crates/engine/src/thread.rs`,
/// `crates/engine/src/projection.rs`, `crates/engine/src/exec_loop/judge.rs`,
/// `crates/domain/src/plan/telling/differing.rs`
#[tokio::test]
async fn what_a_person_left_out_is_said_until_the_change_is_delivered() {
    let mut at = Project::with(&[("shipped", SHIPPED)], the_second_of_three_asks);
    let run = at.runs("shipped", None).await;
    let asks = at.thread(&run);
    assert_eq!(asks.outlook.text, "The run waits for your answer");
    let on = DecisionKind::StartStep;
    assert_eq!(steps_of(&asks)[1].0, PlanStepState::Waiting { on });

    at.answers_with(&run, "leave_out", |answer| {
        answer.text = Some("Billing still reads it.".to_owned());
    })
    .await;
    at.settles().await;
    let thread = at.thread(&run);
    let told: Vec<String> = thread.entries.iter().map(line).collect();
    assert!(
        told.contains(
            &"Let go of the old table? |  | Steps 2 and 3 were left out, you chose it \"Billing still reads it.\""
                .to_owned()
        ),
        "{told:#?}"
    );
    assert_eq!(
        told.last().unwrap(),
        "Ship it? | Steps 2 and 3 were left out. | open"
    );
    assert_eq!(
        steps_of(&thread)[1..],
        [
            (PlanStepState::LeftOut, "left out".to_owned()),
            (PlanStepState::LeftOut, "left out with 2".to_owned())
        ]
    );
    let ship = at.open(&run).decision;
    let read = at.engine.get_decision(&run, &ship).unwrap();
    assert_eq!(read.detail.as_deref(), Some("Steps 2 and 3 were left out."));

    at.answers(&run, "ship").await;
    at.settles().await;
    let number = at.view(&run).pull_request.unwrap().number;
    let sent = at.forge.get_pull_request(number).unwrap();
    assert!(
        sent.body.starts_with("Steps 2 and 3 were left out.\n\n"),
        "{}",
        sent.body
    );
}

/// The plan, and then a step that writes anywhere.
const THEN_FIXES: &str = r#"version: 1
defaults: { runner: builder, on_failure: { "*": ask } }
nodes:
  plan: { kind: agent, permissions: read, prompt: "Plan it.", outputs: { tasks: tasks } }
  work: { kind: tasks, after: [plan], plan: nodes.plan.tasks, prompt: Build one step. }
  fix: { kind: agent, permissions: edit, scope: tree, after: [work], prompt: Fix what is left. }
"#;

fn fixes_what_was_left_out(scene: &Scene<'_>) -> Vec<Act> {
    if !scene.is_told("Fix what is left.") {
        return the_second_of_three_asks(scene);
    }
    if scene.is_told("Closing judgment refused") {
        return vec![Act::NeedsFile("src/b.txt", "The first step reads it.")];
    }
    vec![
        writes("src/a.txt", "done\n// Read from b.\n"),
        writes("src/b.txt", "done\n"),
    ]
}

/// Nobody approved a change that goes with a step a person left out, whoever makes it.
///
/// Reached by: `crates/engine/src/outside.rs`, `crates/domain/src/plan/difference.rs`,
/// `crates/domain/src/plan/work.rs`
#[tokio::test]
async fn a_file_of_a_step_left_out_is_outside_the_plan_for_everybody() {
    let mut at = Project::with(&[("fixed", THEN_FIXES)], fixes_what_was_left_out);
    let run = at.runs("fixed", None).await;
    at.answers(&run, "leave_out").await;
    at.settles().await;
    assert_eq!(at.view(&run).status, RunStatus::Finished);
    let refused = at.cast.told("Closing judgment refused");
    assert_eq!(refused.len(), 1, "it said no reason: {refused:#?}");
    let thread = at.thread(&run);
    let mut blocks = last_plan(&thread).0.blocks.iter();
    let differs = blocks.find_map(|block| match &block.body {
        PlanBlockBody::Differs { rows } => Some(rows),
        _ => None,
    });
    let differs = differs.expect("what differs").iter();
    assert_eq!(
        differs
            .map(|row| (&*row.what, &*row.why))
            .collect::<Vec<_>>(),
        [
            ("Fix also added `src/b.txt`", "The first step reads it."),
            (
                "Steps 2 and 3 were left out",
                "You left step 2 out. Step 3 waits for it."
            ),
        ]
    );
}

const KEEP_IT: &str = "Keep the old table and write that down.";

fn plans_again_without_it(scene: &Scene<'_>) -> Vec<Act> {
    if scene.is_told(KEEP_IT) || scene.is_told("### Current Task (`d`)") {
        return plays(scene, vec![step("d", &[])], |_| None);
    }
    the_second_of_three_asks(scene)
}

/// Reached by: `crates/engine/src/left_out.rs`
#[tokio::test]
async fn a_plan_written_again_is_not_without_what_the_one_before_was() {
    let mut at = Project::with(&[("shipped", SHIPPED)], plans_again_without_it);
    let run = at.runs("shipped", None).await;
    at.answers(&run, "leave_out").await;
    at.settles().await;
    let ship = at.open(&run).decision;
    let read = at.engine.get_decision(&run, &ship).unwrap();
    assert_eq!(read.detail.as_deref(), Some("Steps 2 and 3 were left out."));

    at.answers_with(&run, "adjust", |answer| {
        answer.text = Some(KEEP_IT.to_owned())
    })
    .await;
    at.settles().await;
    assert_eq!(says_done(&at, &run), ["a", "d"]);
    let ship = at.open(&run).decision;
    let read = at.engine.get_decision(&run, &ship).unwrap();
    // What the plan before named and this one does not is all it says.
    assert_eq!(
        read.detail.as_deref(),
        Some("One file was not in the plan.")
    );
    let told: Vec<String> = at.thread(&run).entries.iter().map(line).collect();
    assert_eq!(told.last().unwrap(), "Ship it? |  | open");
}

/// Marta does the first and the last, and both of the others wait for the first.
fn marta_before_two(scene: &Scene<'_>) -> Vec<Act> {
    let steps = vec![of_marta("a", &[]), step("b", &["a"]), of_marta("c", &["a"])];
    plays(scene, steps, |_| None)
}

/// A new round keeps what a step left on the branch, and asks again about what somebody else did.
/// So the step it asks about can have one behind it that is done.
///
/// Reached by: `crates/engine/src/left_out.rs`, `crates/engine/src/outside.rs`,
/// `crates/engine/src/projection.rs`, `crates/engine/src/thread.rs`,
/// `crates/domain/src/plan/difference.rs`, `crates/domain/src/plan/telling.rs`
#[tokio::test]
async fn a_step_that_is_built_is_not_left_out_with_the_one_it_waited_for() {
    let mut at = Project::with(&[("shipped", SHIPPED)], marta_before_two);
    let run = at.runs("shipped", None).await;
    for step in ["a", "c"] {
        answers(&at, &run, step, "it_is_done");
        goes_on(&mut at, &run).await;
    }
    at.answers_with(&run, "adjust", |answer| {
        answer.text = Some("Read it aloud once more.".to_owned());
    })
    .await;
    at.settles().await;
    let again = ["starts", "b closed", "a asks", "rests"];
    assert!(
        told(&at, &run).ends_with(&again.map(str::to_owned)),
        "{:?}",
        told(&at, &run)
    );

    let asked = question_about(&at, &run, "a");
    let read = at.engine.get_decision(&run, &asked).unwrap();
    let mut menu = read.menu.iter();
    let undone = menu.find_map(|option| option.leaves_undone.as_deref());
    assert_eq!(undone, Some("Steps 1 and 3 stay undone."));

    answers(&at, &run, "a", "leave_out");
    goes_on(&mut at, &run).await;
    let thread = at.thread(&run);
    assert_eq!(
        steps_of(&thread),
        [
            (PlanStepState::LeftOut, "Marta, left out".to_owned()),
            (PlanStepState::Done, "after 1".to_owned()),
            (PlanStepState::LeftOut, "Marta, left out with 1".to_owned())
        ]
    );
    let told: Vec<String> = thread.entries.iter().map(line).collect();
    let answered = "| Steps 1 and 3 were left out, you said so";
    let is_answered = |line: &&String| line.ends_with(answered);
    assert_eq!(told.iter().filter(is_answered).count(), 1, "{told:#?}");
    assert_eq!(
        told.last().unwrap(),
        "Ship it? | Steps 1 and 3 were left out. | open"
    );
    let ship = at.open(&run).decision;
    let read = at.engine.get_decision(&run, &ship).unwrap();
    // The plan still names the file of the step that is done.
    assert_eq!(read.detail.as_deref(), Some("Steps 1 and 3 were left out."));
}

/// A run that waits for a day belongs with the ones that go on, and says until when.
///
/// Reached by: `crates/domain/src/outline.rs`, `crates/engine/src/thread/building.rs`
#[tokio::test]
async fn a_run_at_rest_says_when_it_goes_on() {
    let mut at = Project::with(&[("built", BUILT)], one_is_asked_after_a_day);
    let run = at.runs("built", None).await;
    let closed = events(&at, &run)
        .into_iter()
        .find_map(|event| matches!(event.body, EventBody::TaskClosed { .. }).then_some(event.at));
    let day = closed.unwrap().as_millis() + SECONDS_OF_A_DAY * 1_000;
    let thread = at.thread(&run);
    assert_eq!(thread.outlook.text, "Resumes");
    assert_eq!(thread.outlook.at.map(|at| at.as_millis()), Some(day));
    assert!(
        thread.addressees.is_empty(),
        "nobody is there to read a message: {:?}",
        thread.addressees
    );
    assert_eq!(steps_of(&thread)[1].0, PlanStepState::Pending);
    let asks = rows_of(&thread).iter().find_map(|row| match row {
        StepRow::Person { until, .. } => Some(until.map(|until| until.as_millis())),
        _ => None,
    });
    assert_eq!(asks, Some(Some(day)), "the card says until when as well");
    let resumes_at = |at: &Project| at.view(&run).resumes_at.map(|at| at.as_millis());
    assert_eq!(resumes_at(&at), Some(day), "and so do the lists");

    at.hands.pass(SECONDS_OF_A_DAY);
    assert_eq!(days_that_came(&at), 1);
    goes_on(&mut at, &run).await;
    assert_eq!(resumes_at(&at), None, "it waits for a person now");
}
