//! Records `crates/testkit/data/run_thread.json`: a run in every state a person can find it in,
//! read as a client reads it. The screens are built against that file, and here it is the
//! expected answer of the thread as well.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use yunta_domain::event::EventBody;
use yunta_domain::id::{Digest, RunId, SessionId, Timestamp};
use yunta_domain::spend::Prices;
use yunta_engine::notes::AnswerDraft;
use yunta_engine::thread::RunReader;
use yunta_protocol::methods::RunVoiceParams;
use yunta_protocol::thread::{RunChanges, RunThread, ThreadEntry, ThreadEntryBody};
use yunta_testkit::run_thread::RecordedRun;

use crate::beside_the_plan;
use crate::building::{days_that_came, SECONDS_OF_A_DAY};
use crate::project::{reader, Project};
use crate::stories::{
    beside, history, small, webhooks, BESIDE, BESIDE_ALONE, HISTORY, HISTORY_REQUEST, REQUEST,
    SMALL, SMALL_REQUEST, WEBHOOKS,
};

/// How far apart two things an agent does are in the recording, in milliseconds: about as long as
/// a sentence takes.
const BETWEEN_MESSAGES: i64 = 4_000;

/// Set it to write the file instead of comparing with it.
const RECORDS: &str = "YUNTA_RECORD";

fn file() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../testkit/data/run_thread.json")
}

impl Project {
    fn record(&self, state: &str, run: &RunId) -> RecordedRun {
        let mut view = self.view(run);
        for decision in view.decisions.iter_mut().filter(|decision| decision.open) {
            // The daemon says it of whoever asks.
            decision.can_resolve = Some(true);
        }
        let mut thread = self.thread(run);
        self.keeps_prices_from_who_may_not_see_them(run);
        self.end_at_once(&mut thread);
        // Agents that start at once open in either order. The thread puts them in one.
        let order = sessions(&thread);
        (view.sessions).sort_by_key(|session| order.iter().position(|named| **named == session.id));
        let open = view.decisions.iter().find(|decision| decision.open);
        let (ana, nothing) = (reader("ana", true), AnswerDraft::default());
        let decision = open.map(|open| {
            let as_ana = (self.engine).get_decision_for_reader(run, &open.id, &nothing, &ana);
            as_ana.unwrap()
        });
        let rows = || thread.every_row().rev().map(|entry| &entry.body);
        let plan = rows().find_map(|body| match body {
            ThreadEntryBody::Plan { document, .. } => Some(document),
            _ => None,
        });
        let shows_changes = rows().any(|body| matches!(body, ThreadEntryBody::Changes { .. }));
        let starts = self.starts_of_agents(run);
        let voice = view.sessions.iter().map(|session| {
            let page = self.engine.run_voice(&RunVoiceParams {
                run_id: run.clone(),
                session_id: session.id.clone(),
                before: None,
                limit: None,
            });
            let mut said = page.unwrap().items;
            for (nth, message) in (1..).zip(&mut said) {
                let start = starts[&session.id].as_millis();
                message.at = Timestamp::from_millis(start + nth * BETWEEN_MESSAGES);
            }
            (session.id.clone(), said)
        });
        RecordedRun {
            state: state.to_owned(),
            decision,
            plan: plan.map(|plan| self.engine.run_plan(run, plan, &ana).unwrap()),
            changes: shows_changes.then(|| self.changes(run)),
            voice: voice.collect(),
            run: view,
            thread,
        }
    }

    fn keeps_prices_from_who_may_not_see_them(&self, run: &RunId) {
        let reader = RunReader {
            may_answer: true,
            may_message: true,
            may_start: true,
            prices: Prices::Hidden,
            ..RunReader::default()
        };
        let told = self.engine.run_thread(run, &reader).unwrap();
        let told = serde_json::to_string(&told).unwrap();
        assert!(!told.contains('$'), "{told}");
    }

    /// Agents that work at once share one clock, so when each of them did something depends on
    /// who was first. These two say it from when their step or task started instead.
    fn starts_of_agents(&self, run: &RunId) -> BTreeMap<SessionId, Timestamp> {
        let mut started = Timestamp::from_millis(0);
        let mut starts = BTreeMap::new();
        for event in self.engine.events_for_run(run).unwrap() {
            match event.body {
                EventBody::NodeStarted { .. } | EventBody::TaskStarted { .. } => started = event.at,
                EventBody::SessionOpened { session, .. } => {
                    starts.insert(session, started);
                }
                _ => {}
            }
        }
        starts
    }

    /// The reviewers of one change end with the last of them.
    fn end_at_once(&self, thread: &mut RunThread) {
        let mut last = BTreeMap::new();
        for entry in thread.every_row() {
            if let ThreadEntryBody::Step {
                node,
                visit,
                ended_at,
                ..
            } = &entry.body
            {
                let end = last.entry((node.clone(), *visit)).or_insert(*ended_at);
                *end = (*end).max(*ended_at);
            }
        }
        let end = |entry: &mut ThreadEntry| {
            if let ThreadEntryBody::Step {
                node,
                visit,
                ended_at: Some(ended_at),
                ..
            } = &mut entry.body
            {
                *ended_at = last[&(node.clone(), *visit)].unwrap_or(*ended_at);
            }
        };
        for entry in &mut thread.entries {
            if let ThreadEntryBody::Step { inside, .. } | ThreadEntryBody::Checks { inside, .. } =
                &mut entry.body
            {
                inside.iter_mut().for_each(end);
            }
            end(entry);
        }
    }

    fn changes(&self, run: &RunId) -> RunChanges {
        let mut changes = self.engine.run_changes(run, None).unwrap();
        for file in &mut changes.files {
            let read = self.engine.run_changes(run, Some(&file.path)).unwrap();
            *file = read
                .files
                .into_iter()
                .find(|of| of.path == file.path)
                .unwrap();
        }
        changes
    }
}

/// The sessions of every row, in the order of the thread.
fn sessions(thread: &RunThread) -> Vec<&SessionId> {
    let named = thread.every_row().map(|entry| match &entry.body {
        ThreadEntryBody::Step { sessions, .. } => sessions.iter().collect(),
        ThreadEntryBody::Plan { sessions, .. } => sessions.values().flatten().collect(),
        _ => Vec::new(),
    });
    named.flatten().collect()
}

async fn records_the_story() -> Vec<Value> {
    let mut at = Project::with(&[("webhooks", WEBHOOKS)], webhooks);
    let mut states = Vec::new();
    at.cast.hold("plan");
    let run = at.starts("webhooks", Some(REQUEST)).await;
    at.is_there("plan").await;
    states.push(at.record("planning", &run));

    at.cast.let_go("plan");
    at.settles().await;
    states.push(at.record("plan_gate", &run));

    at.answers_with(&run, "adjust", |answer| {
        answer.text = Some("Add a proof that attempts 0 to 4 keep today's delays.".to_owned());
        answer.notes = vec![yunta_protocol::methods::PartNote {
            part: yunta_domain::document::Part::parse("choice:past-64").unwrap(),
            passage: None,
            text: "Agreed. The queue gives up after a day.".to_owned(),
        }];
    })
    .await;
    at.settles().await;
    states.push(at.record("plan_gate_round_2", &run));

    at.cast.hold("overflow");
    at.cast.hold("docs");
    at.answers(&run, "approve").await;
    at.is_there("overflow").await;
    at.is_there("docs").await;
    states.push(at.record("building", &run));

    at.cast.let_go("overflow");
    at.lands(&run, "overflow").await;
    at.cast.let_go("docs");
    at.settles().await;
    states.push(at.record("checks_failed", &run));

    at.starts_the_database();
    at.answers(&run, "retry").await;
    at.settles().await;
    states.push(at.record("ship", &run));

    at.answers(&run, "ship").await;
    at.settles().await;
    states.push(at.record("delivered", &run));
    stable(&at, states)
}

async fn records_the_rest() -> Vec<Value> {
    let mut at = Project::with(SMALL, small);
    let mut states = Vec::new();
    for (state, workflow) in [
        ("questions", "brief"),
        ("outside_plan", "guide"),
        ("repaired", "waits"),
    ] {
        let run = at.runs(workflow, Some(SMALL_REQUEST)).await;
        states.push(at.record(state, &run));
    }

    at.limits_visits(3);
    let run = at.runs("report", None).await;
    while at.open(&run).kind != yunta_domain::event::DecisionKind::Cap {
        at.answers(&run, "retry").await;
        at.settles().await;
    }
    states.push(at.record("cap", &run));

    let run = at.two_agents_ask().await;
    states.push(at.record("two_decisions", &run));

    at.cast.hold("change");
    let run = at.starts("retry", Some(SMALL_REQUEST)).await;
    at.is_there("change").await;
    at.engine
        .stop_run(&run, crate::project::ana())
        .await
        .unwrap();
    at.settles().await;
    states.push(at.record("stopped", &run));

    let run = at.runs("wording", None).await;
    at.hands.pass(90);
    at.engine
        .close_run(&run, crate::project::ana())
        .await
        .unwrap();
    states.push(at.record("closed", &run));

    for (state, workflow) in [("called_gate", "release"), ("no_changes", "look")] {
        let run = at.runs(workflow, None).await;
        states.push(at.record(state, &run));
    }

    at.cast.hold("fix");
    let run = at.starts("fix", Some(SMALL_REQUEST)).await;
    at.is_there("fix").await;
    states.push(at.record("self_plan", &run));
    let stable = stable(&at, states);
    at.cast.let_go("fix");
    at.settles().await;
    stable
}

/// What a plan leaves to a person: a step somebody else does, a day that has to come, a yes, and
/// what the change is without the steps that got none.
async fn records_the_stops() -> Vec<Value> {
    let mut at = Project::with(&[("history", HISTORY)], history);
    let mut states = Vec::new();
    at.cast.hold("guide");
    let run = at.starts("history", Some(HISTORY_REQUEST)).await;
    at.is_there("guide").await;
    states.push(at.record("step_asks", &run));

    at.hands.pass(60);
    at.signs(&run, "it_is_done", |answer| {
        answer.text = Some("They found it, with every attempt.".to_owned());
    });
    at.cast.let_go("guide");
    at.settles().await;
    states.push(at.record("resumes_later", &run));

    at.hands.pass(SECONDS_OF_A_DAY);
    assert_eq!(days_that_came(&at), 1);
    at.goes_on(&run);
    at.settles().await;
    states.push(at.record("step_to_start", &run));

    at.answers_with(&run, "leave_out", |answer| {
        answer.text = Some("Billing still reads the old one. We look again in spring.".to_owned());
    })
    .await;
    at.settles().await;
    states.push(at.record("steps_left_out", &run));
    stable(&at, states)
}

/// What the work did beside its plan: while the review looks at it, in the question that ships it,
/// and with nobody to review it.
async fn records_what_differs() -> Vec<Value> {
    let mut at = beside_the_plan::project(BESIDE, beside);
    let run = beside_the_plan::is_reviewed(&mut at).await;
    let mut states = vec![at.record("beside_reviewing", &run)];
    beside_the_plan::is_to_ship(&mut at).await;
    states.push(at.record("beside_to_ship", &run));
    let mut reviewed = stable(&at, states);

    let mut at = beside_the_plan::project(BESIDE_ALONE, beside);
    let run = at.starts("beside", Some(REQUEST)).await;
    beside_the_plan::builds(&mut at, &run).await;
    at.settles().await;
    let alone = vec![at.record("beside_unreviewed", &run)];
    reviewed.extend(stable(&at, alone));
    reviewed
}

/// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/projection.rs`,
/// `crates/domain/src/outline.rs`, `crates/protocol/src/thread.rs`
#[tokio::test]
async fn a_run_reads_as_it_is_recorded_in_every_state() {
    let (story, rest, stops, differs) = tokio::join!(
        records_the_story(),
        records_the_rest(),
        records_the_stops(),
        records_what_differs(),
    );
    let recorded = story.into_iter().chain(rest).chain(stops).chain(differs);
    let recorded: Vec<Value> = recorded.collect();
    if std::env::var_os(RECORDS).is_some() {
        let text = serde_json::to_string_pretty(&recorded).unwrap() + "\n";
        std::fs::write(file(), text).unwrap();
        return;
    }
    let kept = std::fs::read_to_string(file()).unwrap_or_default();
    let kept: Vec<Value> = serde_json::from_str(&kept).unwrap_or_default();
    let mut differs = Vec::new();
    for state in &recorded {
        let name = &state["state"];
        match kept.iter().find(|kept| kept["state"] == *name) {
            Some(kept) => differences(name.as_str().unwrap(), kept, state, &mut differs),
            None => differs.push(format!("{name} is not in the file")),
        }
    }
    if kept.len() != recorded.len() {
        differs.push(format!(
            "{} states in the file, {} here",
            kept.len(),
            recorded.len()
        ));
    }
    assert!(
        differs.is_empty(),
        "crates/testkit/data/run_thread.json does not say what the engine answers:\n{}\n\n\
         When this is what a client should read, record it: \
         {RECORDS}=1 cargo test -p yunta-engine --test run_thread a_run_reads_as_it_is_recorded",
        differs.join("\n"),
    );
}

fn differences(at: &str, kept: &Value, read: &Value, out: &mut Vec<String>) {
    match (kept, read) {
        (Value::Object(kept), Value::Object(read)) => {
            let keys: std::collections::BTreeSet<_> = kept.keys().chain(read.keys()).collect();
            for key in keys {
                let of = |map: &serde_json::Map<String, Value>| {
                    map.get(key).cloned().unwrap_or(Value::Null)
                };
                differences(&format!("{at}.{key}"), &of(kept), &of(read), out);
            }
        }
        (Value::Array(kept), Value::Array(read)) if kept.len() == read.len() => {
            for (index, (kept, read)) in kept.iter().zip(read).enumerate() {
                differences(&format!("{at}[{index}]"), kept, read, out);
            }
        }
        _ if kept != read => out.push(format!("{at}\n  file: {kept}\n  here: {read}")),
        _ => {}
    }
}

/// The states with every value that another recording would not repeat replaced by one it does.
/// An id, a commit or a digest becomes the next one of its kind, by the order in which the
/// states say them, so two places that name the same thing still do.
fn stable(at: &Project, states: Vec<RecordedRun>) -> Vec<Value> {
    let mut names = Names {
        root: at.root().to_string_lossy().into_owned(),
        ..Names::default()
    };
    for state in &states {
        // Agents that start at once do it in either order. The thread puts them in one.
        for entry in state.thread.every_row() {
            if let ThreadEntryBody::Step { sessions, .. } = &entry.body {
                sessions.iter().for_each(|session: &SessionId| {
                    names.of_id(session.as_str());
                });
            }
        }
    }
    states
        .into_iter()
        .map(|state| {
            let mut state = serde_json::to_value(state).unwrap();
            names.learn(&state);
            names.replace("", &mut state);
            // What the agents said is in the order of the ids they had, and the ones that start at
            // once get theirs in either order.
            let voice = state.get_mut("voice").and_then(Value::as_object_mut);
            voice.unwrap().sort_keys();
            state
        })
        .collect()
}

#[derive(Default)]
struct Names {
    root: String,
    given: BTreeMap<String, String>,
    ids: u128,
    commits: usize,
    digests: usize,
}

impl Names {
    fn of_id(&mut self, id: &str) -> String {
        if let Some(given) = self.given.get(id) {
            return given.clone();
        }
        self.ids += 1;
        // Ends that differ, as real ones do: a person tells runs apart by the last six letters.
        let end = self.ids.wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c) & ((1 << 80) - 1);
        let given = RunId::from_parts(1_786_096_800_000, end);
        let short = |id: &str| id[id.len() - 6..].to_owned();
        self.given.insert(short(id), short(given.as_str()));
        self.given.insert(
            short(id).to_lowercase(),
            short(given.as_str()).to_lowercase(),
        );
        self.given.insert(id.to_owned(), given.as_str().to_owned());
        given.as_str().to_owned()
    }

    fn of_hex(&mut self, hex: &str) {
        if self.given.contains_key(hex) {
            return;
        }
        let (kind, count) = match hex.len() {
            40 => ("commit", &mut self.commits),
            _ => ("digest", &mut self.digests),
        };
        *count += 1;
        let digest = Digest::of_bytes(format!("{kind} {count}").as_bytes()).to_string();
        let digest = digest.rsplit(':').next().unwrap();
        // A commit is also said by its first letters.
        for length in [7, 8, 12, hex.len()] {
            self.given
                .insert(hex[..length].to_owned(), digest[..length].to_owned());
        }
    }

    fn learn(&mut self, value: &Value) {
        match value {
            Value::String(text) => self.learn_from(text),
            Value::Array(items) => items.iter().for_each(|item| self.learn(item)),
            Value::Object(fields) => {
                for (name, field) in fields {
                    self.learn(field);
                    self.learn_from(name);
                }
            }
            _ => {}
        }
    }

    fn learn_from(&mut self, text: &str) {
        for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
            let hex = word
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if hex && matches!(word.len(), 40 | 64) {
                self.of_hex(word);
            } else if RunId::parse(word).is_ok() {
                self.of_id(word);
            }
        }
    }

    fn replace(&self, field: &str, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.renamed(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.replace(field, item)),
            Value::Object(fields) => {
                *fields = std::mem::take(fields)
                    .into_iter()
                    .map(|(name, mut field)| {
                        self.replace(&name, &mut field);
                        (self.renamed(&name), field)
                    })
                    .collect();
            }
            // How long a check took on this machine.
            Value::Number(_) if matches!(field, "duration_ms" | "command_ms") => {
                *value = Value::from(2_400);
            }
            _ => {}
        }
    }

    fn renamed(&self, text: &str) -> String {
        let text = text.replace(&self.root, "/home/ana");
        let mut renamed = String::with_capacity(text.len());
        for part in text.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
            let end = part
                .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
                .len();
            let (word, rest) = part.split_at(end);
            renamed.push_str(self.given.get(word).map_or(word, String::as_str));
            renamed.push_str(rest);
        }
        renamed
    }
}
