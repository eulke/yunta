//! The runs of the preview: one in each state a person can meet, as a daemon answered it, and what
//! the preview says when the window of one asks.
//!
//! The answers were recorded from real runs, at another time and some of them from one run at
//! several moments. Each state gets a run and decisions of its own here, whose last act was moments
//! ago. The palette brings one at a time, so the lists of the preview stay as a day's work looks.
//!
//! No recorded run had another model come in, so [`relays`] writes that into one of them. The cards
//! of other plans than the one they build are recorded apart, and [`plans`] puts each in a run.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{json, Value};
use yunta_domain::event::RunStatus;
use yunta_domain::id::{Digest, RunId, SessionId};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{AckResult, Method};
use yunta_protocol::thread::{
    Addressee, AddresseeKind, DecisionState, Outlook, RunChanges, RunPlan, RunThread, StepDoes,
    StepState, ThreadEntry, ThreadEntryBody,
};
use yunta_protocol::views::{DecisionView, Page, RunView, VoiceMessage};

use super::{models, plans, relays};
use crate::clock::Clock;
use crate::workspace::DesktopStore;

const RECORDED: &str = include_str!("../../../testkit/data/run_thread.json");

/// The first moment of the recording that is a moment: a smaller number counts something.
const FIRST_MOMENT_MS: i64 = 1_500_000_000_000;

/// How long ago the last thing each run did was: long enough to read as over.
const SINCE_THE_LAST_ACT_MS: i64 = 12_000;

/// The recorded state where two agents work at once.
const AT_WORK: &str = "building";

/// The letters of a recorded id that every state shares. The two after them tell its state.
const SHARED_ID: usize = 24;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RecordedRun {
    pub(crate) state: String,
    pub(crate) run: RunView,
    pub(crate) thread: RunThread,
    #[serde(default)]
    pub(crate) decision: Option<DecisionView>,
    #[serde(default)]
    pub(super) plan: Option<RunPlan>,
    #[serde(default)]
    changes: Option<RunChanges>,
    #[serde(default)]
    pub(crate) voice: BTreeMap<SessionId, Vec<VoiceMessage>>,
}

impl RecordedRun {
    /// `plan_gate_round_2` as a person reads it: `Plan gate round 2`.
    pub(crate) fn words(&self) -> String {
        let words = self.state.replace('_', " ");
        let mut letters = words.chars();
        let first = letters.next().map(|first| first.to_ascii_uppercase());
        first.into_iter().chain(letters).collect()
    }
}

static RUNS: LazyLock<Vec<RecordedRun>> = LazyLock::new(|| {
    let now = Clock::default().now();
    read(RECORDED, now.as_millis()).unwrap_or_default()
});

pub(crate) fn runs() -> &'static [RecordedRun] {
    &RUNS
}

fn read(recorded: &str, now: i64) -> serde_json::Result<Vec<RecordedRun>> {
    let states: Vec<Value> = serde_json::from_str(recorded)?;
    let called = |name: &str| {
        let mut states = states.iter();
        states.find(|state| state.get("state").is_some_and(|state| state == name))
    };
    let mut runs = Vec::new();
    for state in &states {
        runs.push(one_run(state.clone(), runs.len(), now)?);
    }
    if let Some(state) = called(AT_WORK) {
        let run = one_run(state.clone(), runs.len(), now)?;
        runs.push(relays::answered_by_others(run));
    }
    for shown in plans::cards(now)? {
        if let Some(state) = called(shown.base) {
            let run = one_run(state.clone(), runs.len(), now)?;
            runs.push(plans::shows(run, shown));
        }
    }
    Ok(runs)
}

/// `state` as a run of its own that goes on at `now`.
fn one_run(mut state: Value, at: usize, now: i64) -> serde_json::Result<RecordedRun> {
    let mut last = 0;
    each_moment(&mut state, &mut |moment| last = last.max(*moment));
    let later = now - SINCE_THE_LAST_ACT_MS - last;
    each_moment(&mut state, &mut |moment| *moment += later);
    let decisions = state.pointer("/run/decisions").and_then(Value::as_array);
    let decisions = decisions
        .into_iter()
        .flatten()
        .map(|decision| decision.get("id"));
    let ids = std::iter::once(state.pointer("/run/id")).chain(decisions);
    let ids = ids.flatten().filter_map(Value::as_str);
    let text = ids.fold(state.to_string(), |text, id| {
        let shared: String = id.chars().take(SHARED_ID).collect();
        text.replace(id, &format!("{shared}{at:02}"))
    });
    serde_json::from_str(&text)
}

fn each_moment(value: &mut Value, moves: &mut impl FnMut(&mut i64)) {
    match value {
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| each_moment(value, moves)),
        Value::Object(fields) => {
            (fields.values_mut()).for_each(|value| each_moment(value, moves));
        }
        Value::Number(number) => {
            let moment = number.as_i64().filter(|number| *number >= FIRST_MOMENT_MS);
            if let Some(mut moment) = moment {
                moves(&mut moment);
                *number = moment.into();
            }
        }
        Value::Null | Value::Bool(_) | Value::String(_) => {}
    }
}

pub(crate) fn answer(
    store: &DesktopStore,
    method: Method,
    params: &Value,
) -> Result<Value, ProtocolError> {
    match method {
        Method::ProviderModels => return Ok(json!(models::lists(store.clock.now()))),
        Method::ProviderStatus => return Ok(json!(models::statuses())),
        _ => {}
    }
    let word = |name: &str| params.get(name).and_then(Value::as_str);
    let id = word("run_id").and_then(|id| RunId::parse(id).ok());
    let id = id.ok_or_else(|| missing("run"))?;
    let recorded = runs().iter().find(|held| held.run.id == id);
    let Some(it) = recorded else {
        let run = store.runs.iter().find(|run| run.id == id);
        let run = run.ok_or_else(|| missing("run"))?;
        let asked = word("decision_id");
        let mut loaded = store.loaded_decisions.values();
        let decision = loaded.find(|held| match asked {
            Some(asked) => held.id.as_str() == asked,
            None => held.run == run.id && held.open,
        });
        return an_example(store, run, decision, method);
    };
    match method {
        Method::RunGet | Method::RunSync => Ok(json!(it.run)),
        Method::RunThread => Ok(json!(it.thread)),
        Method::DecisionGet => {
            let asked = word("decision_id");
            let held = (it.decision.as_ref()).filter(|held| Some(held.id.as_str()) == asked);
            held.map(|held| json!(held))
                .ok_or_else(|| missing("decision"))
        }
        Method::DecisionMarkOpened => Ok(json!(AckResult {
            ok: true,
            detail: word("place").map(str::to_string),
        })),
        Method::RunPlan => {
            let digest = word("document").and_then(|digest| Digest::parse(digest).ok());
            let plan = it.plan.as_ref().filter(|_| digest.is_some());
            plan.map(|plan| json!(plan)).ok_or_else(|| missing("plan"))
        }
        Method::RunChanges => {
            let mut changes = it.changes.clone().ok_or_else(|| missing("change"))?;
            if let Some(path) = word("path") {
                changes.files.retain(|file| file.path == path);
            }
            Ok(json!(changes))
        }
        Method::RunVoice => {
            let session = word("session_id").and_then(|id| SessionId::parse(id).ok());
            let said = session.and_then(|session| it.voice.get(&session));
            Ok(json!(Page {
                items: said.cloned().unwrap_or_default(),
                next_cursor: None,
            }))
        }
        _ => Err(only_an_example()),
    }
}

/// A run of the preview that nobody recorded: a line of the lists, with nothing behind it.
fn an_example(
    store: &DesktopStore,
    run: &RunView,
    decision: Option<&DecisionView>,
    method: Method,
) -> Result<Value, ProtocolError> {
    match method {
        Method::RunGet | Method::RunSync => Ok(json!(run)),
        Method::DecisionGet => decision
            .map(|held| json!(held))
            .ok_or_else(|| missing("decision")),
        Method::RunThread => {
            let at = store.clock.now();
            let entry = |id: String, body| ThreadEntry { id, at, body };
            let request = ThreadEntryBody::Request {
                text: run.request.clone().unwrap_or_default(),
                by: "you".to_string(),
                follows: None,
            };
            let asks = decision.and_then(|held| held.stopped_on.as_ref());
            let step = run.stopped_on.as_ref().or(asks).map(|session| {
                let model = session.model.as_ref().map(ToString::to_string);
                let by = [Some(session.runner.to_string()), model];
                let by: Vec<String> = by.into_iter().flatten().collect();
                let body = ThreadEntryBody::Step {
                    node: session.step.clone(),
                    visit: 1,
                    does: StepDoes::Agent,
                    label: session.step.to_string(),
                    by: Some(by.join(" · ")),
                    model_changed: false,
                    state: if asks.is_some() {
                        StepState::Failed
                    } else {
                        StepState::Stopped
                    },
                    summary: String::new(),
                    why: None,
                    task: None,
                    sessions: Vec::new(),
                    ended_at: Some(at),
                    output: None,
                    findings: Vec::new(),
                };
                entry(format!("step:{}:1", session.step), body)
            });
            let question = decision.map(|held| {
                let (question, detail) =
                    (held.question.split_once('\n')).unwrap_or((held.question.as_str(), ""));
                let body = ThreadEntryBody::Decision {
                    decision: held.id.clone(),
                    decision_kind: held.kind,
                    node: held.node.clone(),
                    question: question.to_string(),
                    detail: detail.to_string(),
                    caution: None,
                    state: DecisionState::Open { deadline: None },
                };
                entry(format!("decision:{}", held.id), body)
            });
            let answers = decision.map(|held| Addressee {
                to: AddresseeKind::Decision {
                    decision: held.id.clone(),
                },
                label: format!("Answer {}", held.node),
                prompt: "Add a note to your answer…".to_string(),
                note: None,
                external: false,
            });
            let next_run = run.stopped_on.as_ref().map(|_| Addressee {
                to: AddresseeKind::NextRun { includes: None },
                label: "Start over".to_string(),
                prompt: "What should change?".to_string(),
                note: Some("From a fresh base".to_string()),
                external: false,
            });
            let moment = match run.status {
                RunStatus::Waiting => "Waiting",
                RunStatus::Finished => "Finished",
                RunStatus::Stopped => "Stopped",
                _ => "Running",
            };
            Ok(json!(RunThread {
                run: run.id.clone(),
                revision: run.revision,
                outlook: Outlook {
                    text: "An example in a list. The palette has a run in each state.".to_string(),
                    at: None,
                },
                moment: moment.to_string(),
                entries: std::iter::once(entry("request".to_string(), request))
                    .chain(step)
                    .chain(question)
                    .collect(),
                addressees: answers.or(next_run).into_iter().collect(),
            }))
        }
        _ => Err(only_an_example()),
    }
}

fn missing(what: &str) -> ProtocolError {
    let message = format!("The preview has no such {what}");
    ProtocolError::new(ErrorCode::NotFound, None, message)
}

fn only_an_example() -> ProtocolError {
    let fix = "This is a preview. Connect to a daemon to work on a run.";
    ProtocolError::new(ErrorCode::Refused, None, fix)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn every_state_is_a_run_of_its_own_that_goes_on_now() {
        let now = 1_900_000_000_000;
        let held = read(RECORDED, now).expect("the recording reads");
        assert!(held.len() > 6, "{} states", held.len());
        let runs: BTreeSet<_> = held.iter().map(|held| held.run.id.clone()).collect();
        assert_eq!(runs.len(), held.len());
        let asked = held.iter().flat_map(|held| &held.run.decisions);
        let decisions: BTreeSet<_> = asked.clone().map(|decision| decision.id.clone()).collect();
        assert_eq!(decisions.len(), asked.count());
        for held in &held {
            assert_eq!(held.thread.run, held.run.id, "{}", held.state);
            let entries = held.thread.entries.iter();
            let last = entries.map(|entry| entry.at.as_millis()).max();
            assert!(last.is_some_and(|last| last <= now), "{}", held.state);
        }
    }

    /// Its models are written over the recording by the names of its steps.
    ///
    /// Reached by: `crates/testkit/data/run_thread.json`
    #[test]
    fn other_models_come_in_to_a_run_at_work() {
        let held = read(RECORDED, 1_900_000_000_000).expect("the recording reads");
        let of_others = held.iter().find(|held| held.words() == "Another model");
        let of_others = of_others.expect("a run where another model comes in");
        let changed = of_others.thread.entries.iter().filter(|entry| {
            let ThreadEntryBody::Step { model_changed, .. } = &entry.body else {
                return false;
            };
            *model_changed
        });
        assert_eq!(changed.count(), 3);
        let sessions = &of_others.run.sessions;
        let went = sessions
            .iter()
            .filter(|it| !it.earlier_stand_ins.is_empty());
        let stays = sessions.iter().filter(|it| it.stand_in.is_some());
        let took_over = sessions.iter().filter(|it| it.took_over.is_some());
        assert_eq!((went.count(), stays.count(), took_over.count()), (1, 1, 1));

        let works = of_others.thread.entries.iter().filter_map(|entry| {
            let ThreadEntryBody::Step {
                by, model_changed, ..
            } = &entry.body
            else {
                return None;
            };
            by.as_deref().filter(|_| *model_changed)
        });
        let relays = [
            "builder · Opus 5.6 + Opus 4.8",
            "builder · Opus 5.6 → Opus 4.8",
            "builder · Opus 5.6 → GPT 6.3 Astra",
        ];
        assert_eq!(works.collect::<Vec<_>>(), relays);
    }

    /// Reached by: `crates/testkit/data/plan_cards.json`
    #[test]
    fn every_recorded_card_has_a_run_that_shows_it() {
        let now = 1_900_000_000_000;
        let held = read(RECORDED, now).expect("the recording reads");
        let shown = plans::cards(now).expect("the cards read");
        assert!(shown.len() > 12, "{} cards", shown.len());
        for shown in shown {
            let run = held.iter().find(|held| held.state == shown.state);
            let run = run.unwrap_or_else(|| panic!("no run shows {}", shown.state));
            let mut cards = run
                .thread
                .entries
                .iter()
                .filter_map(|entry| match &entry.body {
                    ThreadEntryBody::Plan { card, .. } => Some(card),
                    _ => None,
                });
            assert_eq!(cards.next_back(), Some(&shown.card), "{}", shown.state);
            let plan = run.plan.as_ref().expect("a plan to open");
            let mut steps = plan.panes.steps.iter().map(|pane| &pane.step.id);
            assert!(
                steps.all(|id| plan.plan.steps.iter().any(|step| step.id == *id)),
                "{} opens the steps of its own plan",
                shown.state
            );
        }
    }
}
