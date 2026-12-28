//! A run told from top to bottom, for `run.thread`: every row, line and count of it, worded once
//! so no screen composes a sentence of its own.
//!
//! `Told::from` reads the log once and says everything that is the same for whoever reads.
//! `Told::to` is the light part of each read: it says `you` where the reader is the one who
//! acted, and adds where the run is, whether it needs them and who takes their words. It also makes
//! the card of each plan, whose lanes go on with the clock while the log says nothing. Everything
//! that is not in the log of the run comes through `Sources`, so the same events always tell
//! the same thread and a test tells one with no daemon behind it.
//!
//! A row belongs to what it is about and never to its position: a visit of a step, a round of a
//! plan, a decision, an event. That gives it an id that holds while the run moves. Where it goes
//! is its `Place`, the sequence of the event that puts it there, so a row that moves changes
//! its place and keeps its id.
//!
//! The sentences are in `words`; what each kind of row knows of itself is in `step`, `plan` and
//! `decision`; `building` is how the steps of a plan go; `service` is the engine's side: what it
//! reads for a thread and what it keeps.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use jiff::tz::TimeZone;
use serde::de::DeserializeOwned;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::KnownCli;
use yunta_domain::document::{
    DocumentKind, Part, QuestionsDocument, RecommendationDocument, SpecDocument,
};
use yunta_domain::event::{
    included_change, Actor, CallInputDocument, CriterionJudgment, CriterionVerdict, DecisionKind,
    DecisionResolutionHow, Event, EventBody, Failure, RunOutcome, RunStatus, StopReason,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::grant::{at_cap, granted, raised};
use yunta_domain::id::{
    DecisionId, Digest, NodePath, RunId, RunnerName, SessionId, TaskId, Timestamp,
};
use yunta_domain::outline::{
    self, beside, gate_question, step_name, stops, OnceBuilt, PlansWritten, Progress,
    PullRequestNews, Reader, RouteStopKind, RouteStopMark,
};
use yunta_domain::plan::card::{PlanCard, PlanPanes};
use yunta_domain::plan::forecast::{self, Forecast, Said, WorkCost};
use yunta_domain::plan::telling::{self, Ahead};
use yunta_domain::plan::PlanDocument;
use yunta_domain::scheduler::{
    next, next_for_call, prefix_step, project_call_state, value_env_from_state, Step,
};
use yunta_domain::workflow::{GateNode, Node, NodeCriterion, NodeKind, ReadKind, TaskPlanSource};
use yunta_protocol::thread::{
    Addressee, AddresseeKind, ChangedFile, CheckFailure, ChecksState, FactTone, RunThread,
    StepDoes, ThreadEntry, ThreadEntryBody, ThreadNote,
};
use yunta_protocol::views::{DeliveryView, FindingView, PullRequestView};

use crate::exec_loop::tasks::max_parallel;
use crate::follow::NextStart;
use crate::model_views::{
    nobody_left, reviews_done, rule_in_words, seat_views, workers, NobodyLeft, Worker,
};
use crate::notes::DecisionNotes;
use crate::projection::{
    contest_asks, delivery_of, promised, scope_asks, Findings, ReadBlob, CONTEST_WAIVES,
};
use crate::reach::distinct;
use crate::tools::validate::validate_spec_against_plan;
use crate::working_time::{Moment, WorkingTime};

mod building;
mod decision;
mod plan;
mod service;
mod step;
pub(crate) mod words;

use building::{Building, Built, Stage, TaskWork};
use decision::{About, Answer, Asked};
use plan::{price, Followed, Outcome, PlanEntry, Seen, Standing, Written};
pub(crate) use service::KeptThreads;
pub use service::RunReader;
use step::{End, Share, Work};
use words::Reads;

/// Where a row goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    /// The event that puts it there.
    seq: u64,
    /// Among the rows of that event.
    order: u32,
}

impl Place {
    const fn at(seq: u64) -> Self {
        Self { seq, order: 0 }
    }
}

pub(crate) struct Sources<'a> {
    pub(crate) events: &'a [Event],
    /// Absent for a workflow that takes no request.
    pub(crate) request: Option<&'a str>,
    pub(crate) plan: &'a CheckedWorkflow,
    pub(crate) called: &'a dyn Fn(&RunState, &NodePath) -> Option<CheckedWorkflow>,
    pub(crate) read: ReadBlob<'a>,
    pub(crate) last_words: &'a dyn Fn(&SessionId) -> Option<String>,
    /// `None` when nobody can say it.
    pub(crate) changes: &'a dyn Fn(&RunState) -> Option<Vec<ChangedFile>>,
    pub(crate) redact: &'a dyn Fn(&str) -> String,
    /// How the plans of this workflow go here. Asked only for a run with a plan.
    pub(crate) forecast: &'a dyn Fn() -> Option<Forecast>,
    /// The branch the configuration names for the pull requests of the project.
    pub(crate) project_base: &'a dyn Fn() -> Option<String>,
    /// Whether the readers are on another machine.
    pub(crate) remote: bool,
}

impl Sources<'_> {
    fn text(&self, digest: &Digest) -> Option<String> {
        String::from_utf8((self.read)(digest)?).ok()
    }

    fn document<T: DeserializeOwned>(&self, digest: &Digest) -> Option<T> {
        serde_json::from_slice(&(self.read)(digest)?).ok()
    }

    /// A document of a plan with every text of it clean, so whoever reads it later cleans none.
    /// `None` too when a secret was where the document needs something else, as in an id.
    fn clean_document<T: DeserializeOwned>(&self, digest: &Digest) -> Option<T> {
        fn clean(value: &mut serde_json::Value, redact: &dyn Fn(&str) -> String) {
            match value {
                serde_json::Value::String(text) => *text = redact(text),
                serde_json::Value::Array(items) => {
                    items.iter_mut().for_each(|item| clean(item, redact));
                }
                serde_json::Value::Object(fields) => {
                    let taken = std::mem::take(fields).into_iter();
                    *fields = taken
                        .map(|(name, mut value)| {
                            clean(&mut value, redact);
                            (redact(&name), value)
                        })
                        .collect();
                }
                _ => {}
            }
        }
        let mut document = self.document(digest)?;
        clean(&mut document, self.redact);
        serde_json::from_value(document).ok()
    }

    fn clean(&self, text: &str) -> String {
        (self.redact)(text)
    }

    fn clean_some(&self, text: Option<String>) -> Option<String> {
        text.map(|text| self.clean(&text))
    }

    /// It is cleaned whole and cut after: nobody would know the half of a secret for one.
    fn output(&self, digest: &Digest) -> Option<String> {
        let printed = String::from_utf8_lossy(&(self.read)(digest)?).into_owned();
        Some(words::tail(&self.clean(&printed)))
    }
}

struct Row {
    place: Place,
    id: String,
    at: Timestamp,
    says: Says,
}

enum Says {
    /// As everybody reads it and as each person it names does.
    Worded {
        all: Box<ThreadEntryBody>,
        to: BTreeMap<String, ThreadEntryBody>,
    },
    /// The entry of a plan, by its place in [`Told::plan_entries`]. It is worded at each read: what
    /// it says goes on with the clock.
    Plan(usize),
}

impl Row {
    fn new<'a>(
        (place, id, at): (Place, String, Timestamp),
        people: impl IntoIterator<Item = &'a str>,
        say: impl Fn(Reads<'_>) -> ThreadEntryBody,
    ) -> Self {
        let people: BTreeSet<&str> = people.into_iter().collect();
        Self {
            place,
            id,
            at,
            says: Says::Worded {
                all: Box::new(say(Reads(None))),
                to: people
                    .into_iter()
                    .map(|person| (person.to_owned(), say(Reads(Some(person)))))
                    .collect(),
            },
        }
    }
}

/// The thread of a run before anybody reads it.
pub(crate) struct Told {
    state: RunState,
    plan: CheckedWorkflow,
    calls: BTreeMap<NodePath, CheckedWorkflow>,
    plans: BTreeMap<NodePath, PlansWritten>,
    red_checks: Option<String>,
    /// Who wrote the notes the work under way answers.
    noted_by: BTreeSet<String>,
    started: Option<Timestamp>,
    opened_pull_request: bool,
    time: WorkingTime,
    rows: Vec<Row>,
    written: Vec<Written>,
    /// Every place a plan shows, and each plan that shows nowhere yet, in the order of the plans.
    plan_entries: Vec<PlanEntry>,
    /// The plan each gate shows, among `written`.
    shows: BTreeMap<DecisionId, usize>,
    forecast: Option<Forecast>,
    /// How many decisions each person answered.
    answered: BTreeMap<String, u32>,
    open: BTreeMap<DecisionId, AnswerBox>,
    /// In the order of their rows.
    at_work: Vec<AtWork>,
}

/// An open decision, for whoever answers it and whoever only reads it.
struct AnswerBox {
    label: String,
    /// What the box says while its words answer it.
    prompt: &'static str,
    external: bool,
    /// Its questions, when it asks several. Who answers it has them to fill in.
    questions: Vec<String>,
}

struct AtWork {
    session: SessionId,
    /// Whom a person writes to: `overflow · builder`.
    addressee: String,
    role: String,
}

pub(crate) struct ReaderNow<'a> {
    /// The names their acts carry in the log.
    pub(crate) names: &'a BTreeSet<String>,
    pub(crate) now: Timestamp,
    /// Where the days of a plan begin: the zone of this machine.
    pub(crate) zone: &'a TimeZone,
    /// Whether the policy of this machine shows what tokens cost.
    pub(crate) prices: bool,
    /// The open decisions they can answer.
    pub(crate) answers: &'a BTreeSet<DecisionId>,
    /// The sessions that take their words now.
    pub(crate) messages: &'a BTreeSet<SessionId>,
    /// To an agent of the run, once it is there.
    pub(crate) may_message: bool,
    /// A run like this one.
    pub(crate) may_start: bool,
}

/// What is known of a run besides its log, which can change while the log does not.
#[derive(Default)]
pub(crate) struct Around {
    pub(crate) pull_request: Option<PullRequestView>,
    /// The runs that follow it, with when each was started.
    pub(crate) followed_by: Vec<(RunId, Timestamp)>,
    pub(crate) followed_is_gone: bool,
    pub(crate) next: NextStart,
}

/// What building the plan of a run that ended took, by its log. `None` when it built none.
pub(crate) fn what_building_took(from: &Sources<'_>) -> Option<forecast::Built> {
    Teller::of(from).what_building_took()
}

impl Told {
    pub(crate) fn from(from: &Sources<'_>) -> Self {
        Teller::of(from).told()
    }

    pub(crate) fn time(&self) -> &WorkingTime {
        &self.time
    }

    /// The plan `document` holds as a person reads it, in the last place it shows. `in_base` is
    /// whether a file was there when the run started.
    pub(crate) fn plan_as_read(
        &self,
        document: &Digest,
        reader: &ReaderNow<'_>,
        in_base: &dyn Fn(&str) -> bool,
    ) -> Option<(PlanCard, PlanPanes)> {
        let entry = self.last_entry_of(document)?;
        let planned_by = self.written.get(entry.plan)?.planned_by();
        let around = telling::Around {
            in_base,
            planned_by: planned_by.as_deref(),
        };
        self.of_plan(entry, reader, |written, before, seen| {
            written.told(entry, before, seen, |telling| {
                (telling.card(), telling.panes(around))
            })
        })
    }

    /// The card of the plan in `document` for whoever answers `decision`: of the round that
    /// decision shows, and else as the plan stands in the last place it shows. An agent can send
    /// one document in two rounds.
    pub(crate) fn card_at(
        &self,
        decision: &DecisionId,
        document: &Digest,
        reader: &ReaderNow<'_>,
    ) -> Option<PlanCard> {
        let entry = match self.shows.get(decision) {
            Some(plan) => {
                let mut entries = self.plan_entries.iter();
                entries.rfind(|entry| entry.plan == *plan)
            }
            None => self.last_entry_of(document),
        }?;
        self.of_plan(entry, reader, |written, before, seen| {
            written.told(entry, before, seen, |telling| telling.card())
        })
    }

    fn last_entry_of(&self, document: &Digest) -> Option<&PlanEntry> {
        self.plan_entries.iter().rfind(|entry| {
            let written = self.written.get(entry.plan);
            written.is_some_and(|written| written.digest == *document)
        })
    }

    /// Hands `tell` the plan of `entry` with the round before it and what `reader` sees now.
    fn of_plan<T>(
        &self,
        entry: &PlanEntry,
        reader: &ReaderNow<'_>,
        tell: impl FnOnce(&Written, Option<&Written>, &Seen<'_>) -> T,
    ) -> Option<T> {
        let written = self.written.get(entry.plan)?;
        let before = written.before.and_then(|before| self.written.get(before));
        let mut people = written.people();
        let seen = Seen {
            reads: Reads(people.find(|person| reader.names.contains(*person))),
            names: reader.names,
            now: self.time.moment(reader.now),
            zone: reader.zone,
            prices: reader.prices,
            forecast: self.forecast.as_ref(),
            run: &self.state,
        };
        Some(tell(written, before, &seen))
    }

    pub(crate) fn state(&self) -> &RunState {
        &self.state
    }

    pub(crate) fn started(&self) -> Option<Timestamp> {
        self.started
    }

    pub(crate) fn opened_pull_request(&self) -> bool {
        self.opened_pull_request
    }

    /// The thread as one person reads it, and the stage its moment is of.
    pub(crate) fn to(
        &self,
        run: &RunId,
        reader: &ReaderNow<'_>,
        around: Around,
    ) -> (RunThread, outline::Stage) {
        let progress = Progress {
            state: &self.state,
            plan: &self.plan,
            calls: &self.calls,
            plans: &self.plans,
            red_checks: self.red_checks.as_deref(),
        };
        let whom = Reader {
            answers: reader.answers,
            wrote_the_note: !self.noted_by.is_disjoint(reader.names),
        };
        let news = around.pull_request.as_ref().map(|known| PullRequestNews {
            number: known.number,
            state: &known.state,
            stale: known.stale,
        });
        let moment = progress.moment(&whom);
        let thread = RunThread {
            run: run.clone(),
            revision: self.state.last_seq,
            outlook: progress.outlook(&whom, news),
            moment: moment.words,
            entries: self.entries(reader, &around),
            addressees: self.addressees(reader, &around),
        };
        (thread, moment.stage)
    }

    fn entries(&self, reader: &ReaderNow<'_>, around: &Around) -> Vec<ThreadEntry> {
        let answered = |name: &String| self.answered.get(name).copied().unwrap_or_default();
        let worded = |row: &Row| match &row.says {
            Says::Worded { all, to } => {
                let mut names = reader.names.iter();
                let mine = names.find_map(|name| to.get(name));
                Some(mine.unwrap_or(all).clone())
            }
            Says::Plan(entry) => {
                let entry = self.plan_entries.get(*entry)?;
                self.of_plan(entry, reader, |written, before, seen| {
                    written.entry(entry, before, seen)
                })
            }
        };
        let of_the_run = self.rows.iter().filter_map(|row| {
            let mut body = worded(row)?;
            match &mut body {
                ThreadEntryBody::Request { follows, .. } if around.followed_is_gone => {
                    *follows = None;
                }
                ThreadEntryBody::Outcome {
                    decisions_by_reader,
                    pull_request,
                    ..
                } => {
                    *decisions_by_reader = reader.names.iter().map(answered).sum();
                    pull_request.clone_from(&around.pull_request);
                }
                ThreadEntryBody::Decision {
                    decision, detail, ..
                } if !reader.answers.contains(decision) => {
                    let asks = self.open.get(decision).into_iter();
                    for question in asks.flat_map(|open| &open.questions) {
                        detail.push('\n');
                        detail.push_str(question);
                    }
                }
                _ => {}
            }
            Some(ThreadEntry {
                id: row.id.clone(),
                at: row.at,
                body,
            })
        });
        let after = around.followed_by.iter().map(|(run, at)| ThreadEntry {
            id: format!("followed_by:{run}"),
            at: *at,
            body: ThreadEntryBody::FollowedBy { run: run.clone() },
        });
        of_the_run.chain(after).collect()
    }

    /// Who takes the reader's words now: the open decisions they can answer, then the agents at
    /// work, then the one that comes next. A run that stopped or ended takes them as another run
    /// first. A stop leaves its decisions open, so they can be answered before it goes on.
    fn addressees(&self, reader: &ReaderNow<'_>, around: &Around) -> Vec<Addressee> {
        let next = reader.may_start.then(|| next_run(&self.state, around));
        match self.state.status {
            RunStatus::Closed => Vec::new(),
            RunStatus::Finished => next.into_iter().collect(),
            RunStatus::Stopped => next.into_iter().chain(self.asks(reader)).collect(),
            RunStatus::Running | RunStatus::Waiting => {
                let sessions = self
                    .at_work
                    .iter()
                    .filter(|agent| reader.messages.contains(&agent.session))
                    .map(|agent| Addressee {
                        to: AddresseeKind::Session {
                            session: agent.session.clone(),
                        },
                        label: format!("To {}", agent.addressee),
                        prompt: format!("Message {}…", agent.role),
                        note: None,
                        external: false,
                    });
                let mut takes: Vec<Addressee> = self.asks(reader).chain(sessions).collect();
                if takes.is_empty() && reader.may_message && self.state.open_decisions.is_empty() {
                    takes.extend(self.next_agent());
                }
                takes
            }
        }
    }

    /// The open decisions the reader can answer, oldest first.
    fn asks<'a>(&'a self, reader: &'a ReaderNow<'_>) -> impl Iterator<Item = Addressee> + 'a {
        let mut open: Vec<_> = self.state.open_decisions.values().collect();
        open.sort_by_key(|open| open.opened_at_seq);
        open.into_iter()
            .filter(|open| reader.answers.contains(&open.decision))
            .filter_map(|open| {
                let answers = self.open.get(&open.decision)?;
                Some(Addressee {
                    to: AddresseeKind::Decision {
                        decision: open.decision.clone(),
                    },
                    label: answers.label.clone(),
                    prompt: answers.prompt.to_owned(),
                    note: None,
                    external: answers.external,
                })
            })
    }

    /// The agent that is about to start: of a step that already did, or of the next one. Not one
    /// a person's answer comes before.
    fn next_agent(&self) -> Option<Addressee> {
        let stops = stops(&self.state, &self.plan);
        let next = stops
            .iter()
            .filter(|stop| {
                matches!(
                    stop.mark,
                    RouteStopMark::Running | RouteStopMark::Ahead | RouteStopMark::Asks
                )
            })
            .find(|stop| stop.kind == RouteStopKind::Agent || stop.mark == RouteStopMark::Asks)
            .filter(|stop| stop.mark != RouteStopMark::Asks)?;
        let node = next.node.clone()?;
        let step = step_name(&node);
        let runner = next.only_runner();
        Some(Addressee {
            label: match runner {
                Some(runner) if runner.as_str() != step => format!("To {step} · {runner}"),
                _ => format!("To {step}"),
            },
            prompt: format!("Message {}…", runner.map_or(step.as_str(), |r| r.as_str())),
            note: Some(format!(
                "{} has not started yet",
                runner.map_or(step.as_str(), |r| r.as_str())
            )),
            external: false,
            to: AddresseeKind::NextAgent { node },
        })
    }
}

fn next_run(state: &RunState, around: &Around) -> Addressee {
    let (includes, note) = match &around.next {
        NextStart::Fresh => (None, "From a fresh base".to_owned()),
        NextStart::Merged(base) => (None, format!("From {base}, which already has this change")),
        NextStart::ThisChange(run) => (Some(run), "From this run's branch".to_owned()),
        NextStart::PassedOn(run) => (Some(run), format!("From the change of {}", run.short_id())),
    };
    let (label, prompt) = if state.status == RunStatus::Stopped {
        ("Start over", "What should change?")
    } else {
        ("Start a follow-up", "What should change next?")
    };
    Addressee {
        to: AddresseeKind::NextRun {
            includes: includes.cloned(),
        },
        label: label.to_owned(),
        prompt: prompt.to_owned(),
        note: Some(note),
        external: false,
    }
}

/// The run's own checks over one commit.
struct Judged {
    place: Place,
    at: Timestamp,
    point: String,
    attempt: u32,
    commit: String,
    results: Vec<CriterionJudgment>,
}

/// What an agent asks a person to allow.
struct Asking {
    question: String,
    detail: String,
    /// The same for the row of the agent once somebody answered.
    asked: String,
}

/// Where a building is.
#[derive(Clone, Copy)]
struct BuildingAt {
    /// Among the plans of the run.
    plan: usize,
    /// Among the buildings of that plan.
    building: usize,
}

struct FailedTry {
    failure: Failure,
    attempt: u32,
}

/// A session of an agent.
struct Opened {
    seq: u64,
    at: Moment,
    /// The weighted tokens it used, once its provider said some.
    used: Option<u64>,
}

/// Reads the log event by event and keeps what each row needs to say.
struct Teller<'a> {
    from: &'a Sources<'a>,
    notes: DecisionNotes,
    workers: BTreeMap<SessionId, Worker>,
    /// `Includes the change of a run`, for one that starts from it.
    includes: Option<String>,
    state: RunState,
    calls: BTreeMap<NodePath, CheckedWorkflow>,
    given: BTreeMap<NodePath, BTreeMap<String, CallInputDocument>>,
    started: Option<(Timestamp, Actor)>,
    works: Vec<Work>,
    /// The rows of the visit each step is in.
    current: BTreeMap<NodePath, Vec<usize>>,
    of_session: BTreeMap<SessionId, usize>,
    sessions: BTreeMap<SessionId, Opened>,
    time: WorkingTime,
    /// The one the last event happened at.
    now: Moment,
    plans: Vec<Written>,
    building: BTreeMap<NodePath, BuildingAt>,
    asked: Vec<Asked>,
    judged: Vec<Judged>,
    findings: Findings,
    /// The last visit of each step that failed and did not do its work since.
    failed: BTreeMap<NodePath, FailedTry>,
    questions: BTreeMap<SessionId, Digest>,
    /// What each decision is about, said by the event before the one that opens it.
    asking: BTreeMap<DecisionId, Asking>,
    /// The decision the event before answered: what follows in the same act is what came of it.
    just_answered: Option<usize>,
    /// The model a person picked in the act under way. One that covers several runners leaves an
    /// event for each, and reads as the first.
    picked: Option<String>,
    fault: Option<String>,
    lost_worker: bool,
    /// The last one the run opened.
    pull_request: Option<u64>,
    noted_by: BTreeSet<String>,
    answered: BTreeMap<String, u32>,
    rows: Vec<Row>,
}

impl<'a> Teller<'a> {
    fn of(from: &'a Sources<'a>) -> Self {
        let mut teller = Self::new(from);
        for event in from.events {
            // The log of a run that ended is closed.
            if teller.state.status.is_final() {
                break;
            }
            teller.hear(event);
        }
        teller
    }

    fn new(from: &'a Sources<'a>) -> Self {
        Self {
            from,
            notes: DecisionNotes::read(from.events),
            workers: workers(from.events),
            includes: included_change(from.events),
            state: RunState::default(),
            calls: BTreeMap::new(),
            given: BTreeMap::new(),
            started: None,
            works: Vec::new(),
            current: BTreeMap::new(),
            of_session: BTreeMap::new(),
            sessions: BTreeMap::new(),
            time: WorkingTime::default(),
            now: WorkingTime::default().moment(Timestamp::from_millis(0)),
            plans: Vec::new(),
            building: BTreeMap::new(),
            asked: Vec::new(),
            judged: Vec::new(),
            findings: Findings::default(),
            failed: BTreeMap::new(),
            questions: BTreeMap::new(),
            asking: BTreeMap::new(),
            just_answered: None,
            picked: None,
            fault: None,
            lost_worker: false,
            pull_request: None,
            noted_by: BTreeSet::new(),
            answered: BTreeMap::new(),
            rows: Vec::new(),
        }
    }

    fn workflow_of(&self, node: &NodePath) -> Option<&CheckedWorkflow> {
        match node.parent() {
            None => Some(self.from.plan),
            Some(call) => self.calls.get(&call),
        }
    }

    fn node(&self, path: &NodePath) -> Option<&Node> {
        self.workflow_of(path)?.workflow.nodes.get(&path.leaf())
    }

    /// The model the first session of `step` starts on from here.
    fn starts_on(&self, step: &NodePath) -> Option<String> {
        let defaults = &self.workflow_of(step)?.workflow.defaults;
        let seats = seat_views(step, self.node(step)?, defaults, &self.state);
        Some(seats.into_iter().next()?.model)
    }

    fn hear(&mut self, event: &Event) {
        // The run forgets whose turn it was once the turn is told.
        self.counts(&event.body);
        self.state = fold(std::mem::take(&mut self.state), event);
        self.findings.hear(&event.body, self.from.read);
        let seq = event.seq.get();
        let at = event.at;
        self.time.hear(&self.state, at);
        self.now = self.time.moment(at);
        if !matches!(
            event.body,
            EventBody::GrantRecorded { .. }
                | EventBody::RunnerRebound { .. }
                | EventBody::ModelPicked { .. }
        ) {
            self.just_answered = None;
        }
        if !matches!(
            event.body,
            EventBody::ModelPicked { .. } | EventBody::RunResumed { .. }
        ) {
            self.picked = None;
        }
        match &event.body {
            EventBody::RunCreated { .. } => self.started = Some((at, event.actor.clone())),
            EventBody::CallEntered {
                node,
                input_documents,
                ..
            } => {
                let inside = |path: &NodePath| path.strip_prefix(node).is_some();
                self.calls.retain(|path, _| !inside(path));
                self.given.retain(|path, _| !inside(path));
                self.failed.retain(|path, _| !inside(path));
                self.given.insert(node.clone(), input_documents.clone());
                if let Some(called) = (self.from.called)(&self.state, node) {
                    self.calls.insert(node.clone(), called);
                }
            }
            EventBody::NodeStarted { node, visit, .. } => self.step_starts(node, *visit, seq, at),
            EventBody::SessionOpened {
                session,
                task,
                node,
                visit,
                review_role,
                ..
            } => {
                let by = self.workers.get(session).cloned();
                let share = match (task, review_role) {
                    (Some(task), _) => Share::Task(task.clone()),
                    (None, Some(role)) => Share::Reviewer(role.clone()),
                    (None, None) => Share::Whole,
                };
                self.session_opens(session, share, node, *visit, by, seq, at);
            }
            EventBody::DocumentAccepted {
                node,
                visit,
                doc_kind,
                digest,
                session,
                ..
            } => self.document_arrives(node, *visit, *doc_kind, digest, session.as_ref(), at),
            EventBody::TaskStarted { node, task, .. } => self.task_starts(node, task, seq, at),
            EventBody::CriteriaJudged {
                node,
                task: Some(task),
                results,
                ..
            } => {
                if let Some(work) = self.task_work(node, task) {
                    work.hear(results);
                }
            }
            // The agent that plans for itself is judged on every task at once.
            EventBody::CriteriaJudged {
                node,
                task: None,
                results,
                ..
            } => {
                let promised = self.promised();
                let Some(building) = self.building_of(node) else {
                    return;
                };
                for result in results {
                    let of = promised.get(&result.name).map(|(task, _)| task);
                    if let Some(work) = of.and_then(|task| building.tasks.get_mut(task)) {
                        work.hear([result]);
                    }
                }
            }
            EventBody::SessionClosed { session, .. } | EventBody::SessionLost { session, .. } => {
                let row = self.of_session.get(session).copied();
                if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
                    work.closed = Some(at);
                    if let EventBody::SessionLost { refusal, .. } = &event.body {
                        work.lost.clone_from(refusal);
                    }
                }
            }
            EventBody::TaskClosed {
                node,
                task,
                passed,
                commit,
                spec_digest,
                ..
            } => {
                if let (Some(at), Some(digest)) = (self.building.get(node).copied(), spec_digest) {
                    let proofs = self.from.clean_document(digest);
                    if let (Some(plan), Some(proofs)) = (self.plans.get_mut(at.plan), proofs) {
                        plan.proofs = Some(proofs);
                    }
                }
                self.task_closes(node, task, *passed, commit.clone(), at);
            }
            EventBody::NoteAnswered {
                note,
                session,
                followed,
                ..
            } => {
                let row = self.of_session.get(session).copied();
                if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
                    work.answered.push(note.author.clone());
                    if *followed {
                        let text = self.notes.on(&note.decision);
                        let text = text.and_then(|notes| self.from.text(notes.get(note)?));
                        let note = Followed {
                            author: note.author.clone(),
                            part: note.part.clone(),
                            text: self.from.clean(&text.unwrap_or_default()),
                        };
                        // Its agent hands in the plan that follows a note before it answers the
                        // note, or after.
                        let written = |plan: &&mut Written| {
                            plan.node == work.node && plan.visit == work.visit
                        };
                        if let Some(plan) = self.plans.iter_mut().rfind(written) {
                            plan.notes.push(note.clone());
                        }
                        work.followed.push(note);
                    }
                }
            }
            EventBody::FindingPosted { id, node, .. } => {
                let by_session = SessionId::parse(&event.actor.id)
                    .ok()
                    .and_then(|session| self.of_session.get(&session).copied());
                let row = by_session.or_else(|| self.current.get(node)?.last().copied());
                if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
                    work.findings.retain(|known| known != id);
                    work.findings.push(id.clone());
                }
            }
            EventBody::ReviewCompleted { session, .. } => {
                let row = self.of_session.get(session).copied();
                if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
                    work.end = Some((at, End::Done));
                }
            }
            EventBody::NodeFinished { node, .. } => {
                self.failed.remove(node);
                for row in self.current.get(node).into_iter().flatten() {
                    if let Some(work) = self.works.get_mut(*row).filter(|work| work.end.is_none()) {
                        work.end = Some((at, End::Done));
                    }
                }
                let built = Built { seq, at: self.now };
                if let Some(building) = self.building_of(node) {
                    building.built = Some(built);
                }
            }
            EventBody::NodeFailed {
                node,
                failure,
                retry_at,
                ..
            } => {
                self.step_fails(node, failure, at);
                for row in self.current.get(node).into_iter().flatten() {
                    if let Some(work) = self.works.get_mut(*row) {
                        work.tries_again = retry_at.is_some();
                    }
                }
            }
            EventBody::PullRequestOpened { number, .. } => {
                self.pull_request = Some(*number);
                let opens =
                    |work: &&mut Work| work.does == StepDoes::PullRequest && work.end.is_none();
                if let Some(work) = self.works.iter_mut().rev().find(opens) {
                    work.pull_request = Some(*number);
                }
            }
            EventBody::DeliveryJudged {
                commit,
                delivery_point,
                results,
                ..
            } if !results.is_empty() => {
                let judged = self.judged.iter();
                let before = judged.filter(|judged| judged.point == *delivery_point);
                self.judged.push(Judged {
                    place: Place::at(seq),
                    at,
                    attempt: u32::try_from(before.count()).unwrap_or(u32::MAX) + 1,
                    point: delivery_point.clone(),
                    commit: commit.clone(),
                    results: results.clone(),
                });
                self.failed
                    .retain(|node, _| node.as_str() != delivery_point);
            }
            EventBody::ScopeRequested {
                decision: Some(decision),
                session,
                paths,
                reason,
            } => {
                let who = self.who_asks(session);
                self.asking.insert(
                    decision.clone(),
                    Asking {
                        question: scope_asks(&who, paths),
                        detail: words::sentence(reason),
                        asked: format!("Asked to edit {}", words::count(paths.len(), "more file")),
                    },
                );
            }
            EventBody::CriterionContested {
                decision: Some(decision),
                node,
                task,
                criterion,
                reason,
                ..
            } => {
                let who = task
                    .as_ref()
                    .map_or_else(|| step_name(node), ToString::to_string);
                self.asking.insert(
                    decision.clone(),
                    Asking {
                        question: contest_asks(criterion, &who),
                        detail: format!("{} {CONTEST_WAIVES}", words::sentence(reason)),
                        asked: "Contested a check".to_owned(),
                    },
                );
            }
            EventBody::DecisionOpened { .. } => self.decision_opens(event),
            EventBody::DecisionResolved {
                decision,
                option,
                text,
                how,
                ..
            } => self.decision_answered(decision, option, text.as_ref(), *how, &event.actor),
            EventBody::MessageAccepted {
                session,
                text,
                interrupt,
                idempotency_key,
            } => {
                let sent = (text, *interrupt, idempotency_key.as_ref());
                self.message(session, sent, &event.actor, seq, at);
            }
            _ => self.fact(event),
        }
    }

    /// What a turn used, by the session it was of. One the log tells twice counts once.
    fn counts(&mut self, body: &EventBody) {
        let EventBody::TurnFinished {
            session,
            usage,
            metrics,
            ..
        } = body
        else {
            return;
        };
        let is_final = !metrics.as_ref().is_some_and(|metrics| metrics.unsettled);
        if !is_final || usage.weighted_tokens == 0 {
            return;
        }
        if self.state.owns_charge(session, metrics.as_ref()) {
            if let Some(opened) = self.sessions.get_mut(session) {
                let used = opened.used.get_or_insert(0);
                *used = used.saturating_add(usage.weighted_tokens);
            }
        }
    }

    /// The weighted tokens of the sessions `which` picks. `None` when no provider said any.
    fn used(&self, which: impl Fn(&SessionId, &Opened) -> bool) -> Option<u64> {
        let picked = self
            .sessions
            .iter()
            .filter(|(id, opened)| which(id, opened));
        picked
            .filter_map(|(_, opened)| opened.used)
            .reduce(u64::saturating_add)
    }

    fn who_asks(&self, session: &SessionId) -> String {
        self.of_session
            .get(session)
            .and_then(|row| self.works.get(*row))
            .map_or_else(|| "the agent".to_owned(), Work::label)
    }

    fn work(&self, node: &NodePath, visit: u32, does: StepDoes, share: Share) -> Work {
        Work {
            place: Place::at(0),
            at: Timestamp::from_millis(0),
            node: node.clone(),
            visit,
            attempt: self.next_attempt(node),
            does,
            share,
            by: None,
            sessions: Vec::new(),
            documents: Vec::new(),
            findings: Vec::new(),
            answered: Vec::new(),
            followed: Vec::new(),
            pull_request: None,
            end: None,
            asked: None,
            closed: None,
            lost: None,
            tries_again: false,
        }
    }

    /// Which try of the step comes next, since it last did its work.
    fn next_attempt(&self, node: &NodePath) -> u32 {
        self.failed.get(node).map_or(1, |last| last.attempt + 1)
    }

    fn add(&mut self, work: Work) -> usize {
        let row = self.works.len();
        self.current.entry(work.node.clone()).or_default().push(row);
        self.works.push(work);
        row
    }

    fn step_starts(&mut self, node: &NodePath, visit: u32, seq: u64, at: Timestamp) {
        for row in self.current.remove(node).into_iter().flatten() {
            if let Some(work) = self.works.get_mut(row) {
                work.gives_way(at);
            }
        }
        let shares: Vec<(StepDoes, Share)> = match self.node(node).map(|node| &node.kind) {
            Some(kind @ NodeKind::Agent(agent)) if agent.runners.len() > 1 => {
                let done = self.reviewers_done(node, kind, seq);
                let to_do = agent.review_seats().into_iter();
                to_do
                    .filter(|seat| !done.contains(&seat.role))
                    .map(|seat| (StepDoes::Agent, Share::Reviewer(seat.role)))
                    .collect()
            }
            Some(NodeKind::Agent(_)) => vec![(StepDoes::Agent, Share::Whole)],
            Some(NodeKind::Command(_)) => vec![(StepDoes::Command, Share::Whole)],
            Some(NodeKind::PullRequest(_)) => vec![(StepDoes::PullRequest, Share::Whole)],
            Some(NodeKind::Tasks(tasks)) => {
                let plan = self.plan_to_build(node, &tasks.plan);
                if let Some(plan) = plan {
                    self.builds(plan, node, visit, seq, at);
                }
                Vec::new()
            }
            Some(NodeKind::Gate(_) | NodeKind::Call(_)) | None => Vec::new(),
        };
        for (order, (does, share)) in (0..).zip(shares) {
            let work = Work {
                place: Place { seq, order },
                at,
                ..self.work(node, visit, does, share)
            };
            self.add(work);
        }
    }

    /// The reviewers of `node`, a step of this `kind`, whose review stays when a visit of it starts
    /// at `seq`. They open no session in it, unless what they read changed since.
    fn reviewers_done(&self, node: &NodePath, kind: &NodeKind, seq: u64) -> BTreeSet<RunnerName> {
        let events = self.from.events;
        let before = events.partition_point(|event| event.seq.get() < seq);
        let events = events.get(..before).unwrap_or_default();
        let reviews = reviews_done(events, &self.state, node, distinct(kind));
        reviews.counted.iter().map(|it| it.role.clone()).collect()
    }

    /// The plan a step builds, as its workflow names it. A step that plans for itself builds
    /// what it wrote in an earlier visit, once it has.
    fn plan_to_build(&self, node: &NodePath, source: &TaskPlanSource) -> Option<usize> {
        let TaskPlanSource::Ref(source) = source else {
            return self.building.get(node).map(|at| at.plan);
        };
        let source = source.trim().trim_end_matches('?');
        if let Some(input) = source.strip_prefix("inputs.") {
            let given = self.given.get(&node.parent()?)?.get(input)?;
            return self.plan_with(&given.digest);
        }
        let (step, _) = source.strip_prefix("nodes.")?.split_once('.')?;
        let writer = yunta_domain::id::NodeId::parse(step).ok()?;
        self.last_plan_of(&beside(node, &writer))
    }

    fn plan_with(&self, digest: &Digest) -> Option<usize> {
        self.plans.iter().rposition(|plan| plan.digest == *digest)
    }

    /// The last plan a step wrote, or a step of the workflow it calls did.
    fn last_plan_of(&self, writer: &NodePath) -> Option<usize> {
        self.plans
            .iter()
            .rposition(|plan| plan.node == *writer || plan.node.strip_prefix(writer).is_some())
    }

    fn builds(&mut self, plan: usize, node: &NodePath, visit: u32, seq: u64, at: Timestamp) {
        let Some(written) = self.plans.get_mut(plan) else {
            return;
        };
        let unfinished = written
            .buildings
            .iter()
            .position(|building| building.node == *node && building.built.is_none());
        let nth = match unfinished {
            Some(nth) => nth,
            None => {
                written.buildings.push(Building {
                    node: node.clone(),
                    visit,
                    place: Place::at(seq),
                    at,
                    since: seq,
                    tasks: BTreeMap::new(),
                    built: None,
                    by_its_author: written.node == *node,
                });
                written.buildings.len() - 1
            }
        };
        if let Some(building) = written.buildings.get_mut(nth) {
            building.place = Place::at(seq);
            building.at = at;
            building.visit = visit;
            building.tasks.values_mut().for_each(TaskWork::waits);
        }
        let at = BuildingAt {
            plan,
            building: nth,
        };
        self.building.insert(node.clone(), at);
    }

    fn building_of(&mut self, node: &NodePath) -> Option<&mut Building> {
        let at = self.building.get(node)?;
        self.plans.get_mut(at.plan)?.buildings.get_mut(at.building)
    }

    fn task_work(&mut self, node: &NodePath, task: &TaskId) -> Option<&mut TaskWork> {
        let building = self.building_of(node)?;
        Some(building.tasks.entry(task.clone()).or_default())
    }

    /// The row of a task in the visit its step is in, right after the plan it belongs to.
    fn task_row(&mut self, node: &NodePath, task: &TaskId, seq: u64, at: Timestamp) -> usize {
        let share = Share::Task(task.clone());
        let known = self.row_of(node, &share);
        known.unwrap_or_else(|| {
            let building = self.building_of(node).map(|b| (b.place.seq, b.visit));
            let (seq, visit) = building.unwrap_or((seq, 1));
            // Agents that start at once are in the order of their plan, whoever was first.
            let of_plan = self.building.get(node).and_then(|at| {
                let plan = &self.plans.get(at.plan)?.document;
                plan.steps.iter().position(|item| item.id == *task)
            });
            let nth = of_plan.unwrap_or_else(|| self.current.get(node).map_or(0, Vec::len));
            let order = u32::try_from(nth).unwrap_or(u32::MAX).saturating_add(1);
            let work = Work {
                place: Place { seq, order },
                at,
                ..self.work(node, visit, StepDoes::Agent, share)
            };
            self.add(work)
        })
    }

    fn row_of(&self, node: &NodePath, share: &Share) -> Option<usize> {
        let rows = self.current.get(node)?;
        rows.iter().copied().find(|row| {
            self.works
                .get(*row)
                .is_some_and(|work| work.share == *share)
        })
    }

    fn task_starts(&mut self, node: &NodePath, task: &TaskId, seq: u64, at: Timestamp) {
        let row = self.task_row(node, task, seq, at);
        if let Some(work) = self.works.get_mut(row) {
            work.end = None;
        }
        let now = self.now;
        if let Some(work) = self.task_work(node, task) {
            work.starts(now);
        }
    }

    fn task_closes(
        &mut self,
        node: &NodePath,
        task: &TaskId,
        passed: bool,
        commit: Option<String>,
        at: Timestamp,
    ) {
        let now = self.now;
        if let Some(work) = self.task_work(node, task) {
            work.closes(passed, commit, now);
        }
        let row = self.row_of(node, &Share::Task(task.clone()));
        if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
            work.end = Some((at, if passed { End::Done } else { End::NotPassed }));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn session_opens(
        &mut self,
        session: &SessionId,
        share: Share,
        node: &NodePath,
        visit: u32,
        by: Option<Worker>,
        seq: u64,
        at: Timestamp,
    ) {
        let row = match &share {
            Share::Task(task) => self.task_row(node, task, seq, at),
            // A step that plans for itself has no row until the agent that plans is there.
            Share::Whole | Share::Reviewer(_) => self.row_of(node, &share).unwrap_or_else(|| {
                let work = Work {
                    place: Place::at(seq),
                    at,
                    ..self.work(node, visit, StepDoes::Agent, share.clone())
                };
                self.add(work)
            }),
        };
        self.of_session.insert(session.clone(), row);
        let (opened, used) = (self.now, None);
        self.sessions.entry(session.clone()).or_insert(Opened {
            seq,
            at: opened,
            used,
        });
        // The agent that builds its own plan starts no step by name.
        let building = self.building_of(node).filter(|it| it.by_its_author);
        for work in building.into_iter().flat_map(|it| it.tasks.values_mut()) {
            work.goes_on(session, opened);
        }
        if let Some(work) = self.works.get_mut(row) {
            if !work.sessions.contains(session) {
                work.sessions.push(session.clone());
            }
            (work.closed, work.lost) = (None, None);
            work.by.clone_from(&by);
        }
        if let Share::Task(task) = &share {
            if let Some(work) = self.task_work(node, task) {
                if !work.sessions.contains(session) {
                    work.sessions.push(session.clone());
                }
                work.by = by;
            }
        }
    }

    fn document_arrives(
        &mut self,
        node: &NodePath,
        visit: u32,
        kind: DocumentKind,
        digest: &Digest,
        session: Option<&SessionId>,
        at: Timestamp,
    ) {
        // A call hands out what a step inside it wrote: the same document, not another one.
        let hands_out = self
            .node(node)
            .is_some_and(|node| matches!(node.kind, NodeKind::Call(_)));
        if hands_out {
            return;
        }
        let row = session
            .and_then(|session| self.of_session.get(session).copied())
            .or_else(|| self.current.get(node)?.last().copied());
        if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
            work.documents.push((kind, digest.clone()));
        }
        match (kind, session) {
            (DocumentKind::Questions, Some(session)) => {
                self.questions.insert(session.clone(), digest.clone());
            }
            (DocumentKind::Spec, _) => {
                let proofs: Option<SpecDocument> = self.from.clean_document(digest);
                if let (Some(plan), Some(proofs)) = (self.plans.last_mut(), proofs) {
                    if validate_spec_against_plan(&proofs, &plan.document).is_ok() {
                        plan.proofs = Some(proofs);
                        plan.proven_by.extend(session.cloned());
                    }
                }
            }
            (DocumentKind::Tasks, _) => self.plan_arrives(node, visit, digest, row, at),
            _ => {}
        }
    }

    fn plan_arrives(
        &mut self,
        node: &NodePath,
        visit: u32,
        digest: &Digest,
        row: Option<usize>,
        at: Timestamp,
    ) {
        let Some(document) = self.from.clean_document::<PlanDocument>(digest) else {
            return;
        };
        let of_step = |plan: &Written| plan.node == *node;
        let before = self.plans.iter().rposition(of_step);
        // An agent that hands in its plan again in the same visit corrects it: nobody saw the
        // first one, so the second takes its place and its round.
        let corrects = before.filter(|before| {
            self.plans
                .get(*before)
                .is_some_and(|plan| plan.visit == visit && plan.buildings.is_empty())
        });
        let until = corrects.unwrap_or(self.plans.len());
        let before = self.plans.iter().take(until).rposition(of_step);
        let earlier = before.and_then(|before| self.plans.get_mut(before));
        let round = earlier.as_ref().map_or(1, |earlier| earlier.round + 1);
        let changed = earlier.map(|earlier| {
            earlier.replaced_by = Some(round);
            document.changed_steps(&earlier.document)
        });
        let author = row.and_then(|row| self.works.get(row));
        let notes = author.map_or_else(Vec::new, |work| work.followed.clone());
        let by = author.and_then(|work| {
            let mut sessions = work.sessions.iter();
            let since = sessions.find_map(|session| self.sessions.get(session))?;
            Some((work.by.clone()?, self.now.work_since(since.at)))
        });
        let seq = self.state.last_seq;
        let written = Written {
            node: node.clone(),
            visit,
            seq,
            round,
            digest: digest.clone(),
            document,
            by,
            proofs: None,
            proven_by: BTreeSet::new(),
            shown: None,
            buildings: Vec::new(),
            replaced_by: None,
            before,
            changed,
            notes,
        };
        match self.plans.get_mut(until) {
            Some(corrected) => *corrected = written,
            None => self.plans.push(written),
        }
        let builds_it = self
            .node(node)
            .is_some_and(|node| matches!(node.kind, NodeKind::Tasks(_)));
        if builds_it {
            self.building.remove(node);
            self.builds(until, node, visit, seq, at);
            self.author_builds(node, row);
        }
    }

    /// The agent that planned for itself goes on to build every task, in the same session.
    fn author_builds(&mut self, node: &NodePath, row: Option<usize>) {
        let author = row.and_then(|row| self.works.get(row));
        let Some((by, sessions)) = author.map(|work| (work.by.clone(), work.sessions.clone()))
        else {
            return;
        };
        let Some(at) = self.building.get(node) else {
            return;
        };
        let tasks = self.plans.get(at.plan).map(|plan| &plan.document.steps);
        let tasks: Vec<TaskId> = tasks
            .into_iter()
            .flatten()
            .map(|task| task.id.clone())
            .collect();
        let now = self.now;
        for task in tasks {
            if let Some(work) = self.task_work(node, &task) {
                work.starts(now);
                work.by.clone_from(&by);
                work.sessions.clone_from(&sessions);
            }
        }
    }

    /// Every check of the plans of the run by its name, with its task and what it proves.
    fn promised(&self) -> BTreeMap<String, (TaskId, String)> {
        let checks = self
            .plans
            .iter()
            .flat_map(|plan| promised(&plan.document, plan.proofs.as_ref()));
        checks
            .filter_map(|check| {
                let task = TaskId::parse(&check.task_id).ok()?;
                Some((check.criterion_id, (task, check.proves)))
            })
            .collect()
    }

    fn check_says(&self, name: &str, promised: &BTreeMap<String, (TaskId, String)>) -> String {
        if let Some((_, proves)) = promised.get(name) {
            return proves.clone();
        }
        let of_step = name.rsplit_once(":c").and_then(|(node, nth)| {
            let NodeKind::Agent(agent) = &self.node(&NodePath::parse(node).ok()?)?.kind else {
                return None;
            };
            let nth = nth.parse::<usize>().ok()?.checked_sub(1)?;
            agent.criteria.get(nth)
        });
        match of_step {
            Some(
                NodeCriterion::Cmd { proves, .. }
                | NodeCriterion::Run { proves, .. }
                | NodeCriterion::Expect { proves, .. },
            ) => proves.clone(),
            None => words::own_check(name).to_owned(),
        }
    }

    /// A step that builds a plan fails for one of its tasks. The others ended their work or were
    /// in the middle of it, and nothing of it stays: they wait for the next visit.
    fn step_fails(&mut self, node: &NodePath, failure: &Failure, at: Timestamp) {
        let promised = self.promised();
        let red: &[String] = match failure {
            Failure::Criteria { red } | Failure::Guards { red } => red,
            Failure::Merge {
                broken_criteria, ..
            } => broken_criteria,
            _ => &[],
        };
        let of_tasks: BTreeSet<&TaskId> = red
            .iter()
            .filter_map(|name| promised.get(name).map(|(task, _)| task))
            .collect();
        let says = |red: &[String]| -> Vec<String> {
            let says = red.iter().map(|name| self.check_says(name, &promised));
            says.collect()
        };
        let failure = match failure {
            Failure::Criteria { red } => Failure::Criteria { red: says(red) },
            Failure::Guards { red } => Failure::Guards { red: says(red) },
            Failure::Merge {
                conflicts,
                broken_criteria,
            } => Failure::Merge {
                conflicts: conflicts.clone(),
                broken_criteria: says(broken_criteria),
            },
            _ => failure.clone(),
        };
        let mut spared = BTreeSet::new();
        let now = self.now;
        if let Some(building) = self.building_of(node) {
            for (task, work) in &mut building.tasks {
                let fails = match of_tasks.is_empty() {
                    true => !work.passes(),
                    false => of_tasks.contains(task),
                };
                if work.stage == Stage::Working {
                    match fails {
                        true => work.fails(&failure, now),
                        false => work.waits(),
                    }
                }
                if !fails {
                    spared.insert(task.clone());
                }
            }
        }
        let failed = FailedTry {
            failure: failure.clone(),
            attempt: self.next_attempt(node),
        };
        self.failed.insert(node.clone(), failed);
        for row in self.current.get(node).into_iter().flatten() {
            let Some(work) = self.works.get_mut(*row) else {
                continue;
            };
            let spared = matches!(&work.share, Share::Task(task) if spared.contains(task));
            // The step says what stopped the first of its reviewers that stopped.
            let own = match (&work.share, &work.lost) {
                (Share::Reviewer(_), Some(cause)) => Some(Failure::Session {
                    cause: cause.clone(),
                }),
                _ => None,
            };
            match &work.end {
                None if spared => work.end = Some((at, End::Cut)),
                None => {
                    let failure = own.unwrap_or_else(|| failure.clone());
                    work.end = Some((at, End::Failed(failure)));
                }
                // The step says why its task did not pass.
                Some((ended, End::NotPassed)) => {
                    work.end = Some((*ended, End::Failed(failure.clone())));
                }
                Some(_) => {}
            }
        }
    }

    fn decision_opens(&mut self, event: &Event) {
        let EventBody::DecisionOpened {
            decision,
            decision_kind,
            node,
            menu,
            parked_session,
            ..
        } = &event.body
        else {
            return;
        };
        let seq = event.seq.get();
        let step = step_name(node);
        let asker = parked_session
            .as_ref()
            .map(|session| self.who_asks(session));
        let mut recommender = None;
        let about = match decision_kind {
            DecisionKind::Gate => {
                let (about, by) = self.gate(node);
                recommender = by;
                if let About::Gate {
                    plan: Some(plan), ..
                } = &about
                {
                    if let Some(plan) = self.plans.get_mut(*plan) {
                        plan.shown = Some((Place::at(seq), event.at, decision.clone()));
                    }
                }
                about
            }
            DecisionKind::Reopen => {
                let question = gate_question(self.gate_node(node), node);
                let mut labels = menu.iter().map(|option| option.label.as_str());
                let detail = match labels.find_map(|label| words::said_after(*decision_kind, label))
                {
                    // An agent asks for it, and its label says why.
                    Some(why) => {
                        let asked = "Asked to change an answer".to_owned();
                        self.asks_for(parked_session.as_ref(), asked);
                        let who = words::capitalized(asker.as_deref().unwrap_or("An agent"));
                        let why = words::sentence(why);
                        format!("{who} asks to change the answer it had. {why}")
                    }
                    None => "The answer it had is asked again.".to_owned(),
                };
                About::Asks { question, detail }
            }
            DecisionKind::Questions => {
                let asked: Option<QuestionsDocument> = parked_session
                    .as_ref()
                    .and_then(|session| self.questions.get(session))
                    .and_then(|asked| self.from.document(asked));
                let many = asked.as_ref().map_or(1, |asked| asked.questions.len());
                let said = format!("Asked {}", words::count(many, "question"));
                self.asks_for(parked_session.as_ref(), said);
                About::Questions(asked)
            }
            DecisionKind::Scope | DecisionKind::Contest => {
                let asking = self.asking.remove(decision).unwrap_or_else(|| Asking {
                    question: format!("{step} asks for a permission"),
                    detail: String::new(),
                    asked: "Asked for a permission".to_owned(),
                });
                self.asks_for(parked_session.as_ref(), asking.asked);
                About::Asks {
                    question: asking.question,
                    detail: asking.detail,
                }
            }
            DecisionKind::JudgeChange => {
                let who = asker.as_deref().unwrap_or(&step);
                let mut labels = menu.iter().map(|option| option.label.as_str());
                let files = labels.find_map(|label| words::said_after(*decision_kind, label));
                self.asks_for(
                    parked_session.as_ref(),
                    "Asked to change what judges its work".to_owned(),
                );
                let question = format!("Let {who} change what judges its work?");
                About::Asks {
                    question,
                    detail: files.unwrap_or_default().to_owned(),
                }
            }
            DecisionKind::Cap => About::Asks {
                question: words::how_to_go_on(&format!("{step} reached a limit")),
                detail: match self.failed.get(node).map(|last| &last.failure) {
                    Some(Failure::Cap { cap, used, allowed }) => {
                        words::sentence(&at_cap(*cap, *used, *allowed))
                    }
                    _ => String::new(),
                },
            },
            DecisionKind::Failure => {
                let of_its_visit = self.failed.get(node);
                let checks = self
                    .judged
                    .last()
                    .filter(|judged| of_its_visit.is_none() && judged.point == node.as_str());
                match checks {
                    Some(judged) => About::RedChecks(words::checks_label(&judged.results)),
                    None => About::Failure {
                        cause: of_its_visit.map(|last| last.failure.clone()),
                        attempt: of_its_visit.map_or(1, |last| last.attempt),
                        nobody_left: self.nobody_left(node, seq),
                    },
                }
            }
        };
        self.asked.push(Asked {
            place: Place { seq, order: 2 },
            at: event.at,
            moment: self.now,
            decision: decision.clone(),
            kind: *decision_kind,
            node: node.clone(),
            asker,
            menu: menu.clone(),
            about,
            recommender,
            answer: None,
        });
    }

    /// What left `node` without its agent, when that is why the question at `seq` is open.
    fn nobody_left(&self, node: &NodePath, seq: u64) -> Option<NobodyLeft> {
        let Failure::Session { cause } = &self.failed.get(node)?.failure else {
            return None;
        };
        let events = self.from.events;
        let before = events.partition_point(|event| event.seq.get() < seq);
        nobody_left(events.get(..before)?, node, cause)
    }

    /// Whether a question that is open tells why the work of `row` failed. A step asks about the
    /// last failure of its last visit.
    fn is_asked_about(&self, row: usize, work: &Work) -> bool {
        let Some((_, End::Failed(failure))) = &work.end else {
            return false;
        };
        let last = self.failed.get(&work.node);
        let is_last = last.is_some_and(|last| last.failure == *failure)
            && (self.current.get(&work.node)).is_some_and(|rows| rows.contains(&row));
        let mut asked = self.asked.iter();
        is_last
            && !self.state.status.is_final()
            && asked.any(|asked| {
                asked.node == work.node
                    && matches!(asked.kind, DecisionKind::Failure | DecisionKind::Cap)
                    && self.state.open_decisions.contains_key(&asked.decision)
            })
    }

    /// Keeps what the agent of a session asked, for the row its visit leaves once it is answered.
    fn asks_for(&mut self, session: Option<&SessionId>, asked: String) {
        let row = session.and_then(|session| self.of_session.get(session));
        if let Some(work) = row.and_then(|row| self.works.get_mut(*row)) {
            work.asked = Some(asked);
        }
    }

    fn gate_node(&self, node: &NodePath) -> Option<&GateNode> {
        match &self.node(node)?.kind {
            NodeKind::Gate(gate) => Some(gate),
            _ => None,
        }
    }

    /// What a gate shows and asks, and who recommends an answer to it.
    fn gate(&self, node: &NodePath) -> (About, Option<String>) {
        let gate = self.gate_node(node);
        let shows = |kind: &ReadKind| {
            gate.is_some_and(|gate| gate.shows.iter().any(|read| read.kind == *kind))
        };
        let changes = shows(&ReadKind::Changes);
        let findings = shows(&ReadKind::Findings);
        let findings = findings.then(|| self.state.open_findings.values().copied());
        let adviser = gate
            .and_then(|gate| gate.recommended_by.as_ref())
            .map(|(_, step)| beside(node, step));
        let advice = adviser.as_ref().and_then(|adviser| {
            self.works
                .iter()
                .rev()
                .find(|work| work.node == *adviser || work.node.strip_prefix(adviser).is_some())
        });
        let recommended = advice.and_then(|work| {
            let (_, digest) = work
                .documents
                .iter()
                .rfind(|(kind, _)| *kind == DocumentKind::Recommendation)?;
            let recommended: RecommendationDocument = self.from.document(digest)?;
            let mut gates = recommended.gates.into_iter();
            let of_this = gates.find(|(gate, _)| gate.as_str() == node.leaf().as_str());
            of_this.map(|(_, said)| said)
        });
        let by = advice
            .and_then(|work| work.by.as_ref().map(|by| by.role.clone()))
            .or_else(|| adviser.as_ref().map(step_name));
        (
            About::Gate {
                question: gate_question(gate, node),
                plan: self.plan_shown(node),
                changes,
                recommended,
                findings: findings.into_iter().flatten().collect(),
                includes: self.includes.clone().filter(|_| changes),
                external: gate.is_some_and(|gate| gate.external.is_some()),
            },
            by,
        )
    }

    /// The plan a gate shows: the last of what it reads that is one, by the conditions of its
    /// workflow as the run stands.
    fn plan_shown(&self, node: &NodePath) -> Option<usize> {
        let workflow = self.workflow_of(node)?;
        let gate = self.gate_node(node)?;
        let depends = |read: &yunta_domain::workflow::ReadSpec| {
            read.when.is_some()
                || matches!(
                    read.kind,
                    ReadKind::NodeOutput { optional: true, .. }
                        | ReadKind::Input { optional: true, .. }
                )
        };
        let values = gate.shows.iter().any(depends).then(|| {
            let inside = node.parent().and_then(|call| {
                let frame = self.state.active_calls.get(&call)?;
                Some(project_call_state(&self.state, &call, frame))
            });
            value_env_from_state(inside.as_ref().unwrap_or(&self.state), workflow)
        });
        let chosen = yunta_domain::scheduler::gate_outputs(gate, values.as_ref());
        gate.shows
            .iter()
            .enumerate()
            .filter(|(index, _)| chosen.as_ref().is_none_or(|chosen| chosen.includes(*index)))
            .filter_map(|(_, read)| match &read.kind {
                ReadKind::NodeOutput {
                    node: writer,
                    output,
                    ..
                } => {
                    let written = workflow.declared_outputs_for(writer);
                    let is_plan = written.get(output)
                        == Some(&yunta_domain::workflow::OutputType::Document(
                            DocumentKind::Tasks,
                        ));
                    is_plan.then(|| self.last_plan_of(&beside(node, writer)))?
                }
                ReadKind::Input { name, .. } => {
                    let given = self.given.get(&node.parent()?)?.get(name.as_str())?;
                    (given.doc_kind == DocumentKind::Tasks)
                        .then(|| self.plan_with(&given.digest))?
                }
                _ => None,
            })
            .next_back()
    }

    fn decision_answered(
        &mut self,
        decision: &DecisionId,
        option: &yunta_domain::id::OptionId,
        text: Option<&Digest>,
        how: DecisionResolutionHow,
        actor: &Actor,
    ) {
        if how == DecisionResolutionHow::Person {
            *self.answered.entry(actor.id.clone()).or_default() += 1;
        }
        let Some(row) = self
            .asked
            .iter()
            .rposition(|asked| asked.decision == *decision)
        else {
            return;
        };
        self.just_answered = Some(row);
        // Whoever wrote last is who the work under way answers.
        self.noted_by = if self.notes.sent_back(decision, option).is_some() {
            let notes = self.notes.on(decision).into_iter().flatten();
            notes.map(|(note, _)| note.author.clone()).collect()
        } else {
            BTreeSet::new()
        };
        if let Some(asked) = self.asked.get_mut(row) {
            asked.answer = Some(Answer {
                actor: actor.clone(),
                how,
                option: option.clone(),
                text: text.cloned(),
                applied: None,
            });
        }
    }

    /// Without what a person wrote of the whole decision.
    fn notes_on(&self, asked: &Asked) -> Vec<ThreadNote> {
        let plan = match &asked.about {
            About::Gate {
                plan: Some(plan), ..
            } => self.plans.get(*plan),
            _ => None,
        };
        self.notes
            .on(&asked.decision)
            .into_iter()
            .flatten()
            .filter(|(key, _)| key.part != Part::Decision)
            .filter_map(|(key, digest)| {
                Some(ThreadNote {
                    place: words::place(&key.part, key.passage, plan.map(|plan| &plan.document)),
                    text: self.from.text(digest)?,
                })
            })
            .collect()
    }

    fn message(
        &mut self,
        session: &SessionId,
        (text, interrupts, key): (&Digest, bool, Option<&String>),
        actor: &Actor,
        seq: u64,
        at: Timestamp,
    ) {
        let to = self
            .of_session
            .get(session)
            .and_then(|row| self.works.get(*row))
            .map_or_else(|| "the agent".to_owned(), Work::addressee);
        let text = self.from.clean(&self.from.text(text).unwrap_or_default());
        let place = (Place::at(seq), format!("message:{seq}"), at);
        let person = [actor.id.as_str()];
        self.rows.push(if text.trim().is_empty() {
            Row::new(place, person, |reads| ThreadEntryBody::Fact {
                text: format!("{} interrupted {to}", reads.opens(actor)),
                tone: FactTone::Neutral,
            })
        } else {
            Row::new(place, person, |reads| ThreadEntryBody::Message {
                session: session.clone(),
                to: to.clone(),
                by: reads.name(actor),
                text: text.clone(),
                interrupts,
                idempotency_key: key.filter(|_| reads.is(&actor.id)).cloned(),
            })
        });
    }

    /// What happened to the run itself.
    fn fact(&mut self, event: &Event) {
        let actor = &event.actor;
        let by_person = matches!(
            actor.kind,
            yunta_domain::event::ActorKind::Person | yunta_domain::event::ActorKind::Bridge
        );
        // What a person did reads with their name, and what happened by itself does not.
        let (theirs, text, tone) = match &event.body {
            EventBody::RunStopped { reason } => match reason {
                StopReason::Person => (true, "stopped the run".to_owned(), FactTone::Neutral),
                StopReason::Cap { cap } => (
                    false,
                    format!(
                        "The run stopped at its limit of {}",
                        cap.as_str().replace('_', " ")
                    ),
                    FactTone::Bad,
                ),
                StopReason::ProviderLimit { .. } => (
                    false,
                    "The provider's limit was reached".to_owned(),
                    FactTone::Neutral,
                ),
                StopReason::EngineFault { .. } => (
                    false,
                    match &self.fault {
                        Some(detail) => format!("Yunta failed and stopped the run: {detail}"),
                        None => "Yunta failed and stopped the run".to_owned(),
                    },
                    FactTone::Bad,
                ),
            },
            EventBody::RunResumed {
                runner_override,
                step,
                ..
            } => {
                let mut how = String::new();
                if let Some(runner) = runner_override {
                    how.push_str(&format!(" on {runner}"));
                }
                let model = self.picked.take();
                let starts_on = || self.starts_on(step.as_ref()?);
                if let Some(model) = model.or_else(starts_on) {
                    how.push_str(&format!(" with {model}"));
                }
                if by_person {
                    (true, format!("resumed the run{how}"), FactTone::Good)
                } else {
                    (false, format!("The run went on{how}"), FactTone::Good)
                }
            }
            EventBody::ModelPicked { pick, asked, .. } => {
                if self.picked.is_none() {
                    let model = words::picked(&pick.model, asked);
                    self.came_of_an_answer(&format!("Goes on with {model}"));
                    self.picked = Some(model);
                }
                return;
            }
            EventBody::GrantRecorded { cap, amount, node } => {
                let node = node.as_ref();
                if self.came_of_an_answer(&granted(*cap, *amount, node)) {
                    return;
                }
                let granted = format!("granted {}", raised(*cap, *amount, node));
                (true, granted, FactTone::Good)
            }
            EventBody::RunnerRebound {
                runner,
                config,
                versions,
                ..
            } => {
                let cli = KnownCli::lookup(config.provider.as_str());
                let version = versions.get(runner).and_then(|its| its.own.as_ref());
                let model = version.map_or_else(|| rule_in_words(config, cli), ToString::to_string);
                let changed = format!("{runner} goes on with {model}");
                if self.came_of_an_answer(&changed) {
                    return;
                }
                (false, changed, FactTone::Neutral)
            }
            EventBody::EngineFault { detail, .. } => {
                self.fault = Some(detail.clone());
                return;
            }
            EventBody::WorkerLost { .. } => {
                self.lost_worker = true;
                let lost = "The worker of this run was lost".to_owned();
                (false, lost, FactTone::Bad)
            }
            EventBody::WorkerLeased { .. } if self.lost_worker => {
                self.lost_worker = false;
                let went_on = "Another worker went on with the run".to_owned();
                (false, went_on, FactTone::Good)
            }
            EventBody::BranchRebound { new_branch, .. } => (
                false,
                format!("The branch of the run is {new_branch} from here"),
                FactTone::Neutral,
            ),
            EventBody::RunFinished { .. } | EventBody::RunClosed => {
                self.outcome(event.seq.get(), event.at);
                return;
            }
            _ => return,
        };
        let seq = event.seq.get();
        let text = self.from.clean(&text);
        self.rows.push(Row::new(
            (Place::at(seq), format!("fact:{seq}"), event.at),
            theirs.then_some(actor.id.as_str()),
            |reads| ThreadEntryBody::Fact {
                text: if theirs {
                    format!("{} {text}", reads.opens(actor))
                } else {
                    text.clone()
                },
                tone,
            },
        ));
    }

    /// Whether the event is what the engine did with the answer just before it, which then says
    /// so: a second row would tell the same act twice.
    fn came_of_an_answer(&mut self, did: &str) -> bool {
        let answer = self
            .just_answered
            .and_then(|row| self.asked.get_mut(row))
            .and_then(|asked| asked.answer.as_mut());
        let Some(answer) = answer else {
            return false;
        };
        answer.applied = Some(match answer.applied.take() {
            Some(before) => format!("{before}, {did}"),
            None => did.to_owned(),
        });
        true
    }

    fn outcome(&mut self, seq: u64, at: Timestamp) {
        let started = self.started.as_ref().map_or(at, |(started, _)| *started);
        let took = at.as_millis().saturating_sub(started.as_millis());
        let headline = match (self.state.status, self.state.outcome) {
            (RunStatus::Closed, _) => "Closed",
            (_, Some(RunOutcome::NoChanges)) => "Finished without changes",
            _ => "Delivered",
        };
        let delivery: Option<DeliveryView> = self
            .judged
            .last()
            .map(|judged| delivery_of(&judged.commit, &judged.results));
        let body = ThreadEntryBody::Outcome {
            headline: headline.to_owned(),
            delivery,
            took_ms: u64::try_from(took).unwrap_or_default(),
            decisions_by_reader: 0,
            branch: self.state.bound_branch.clone(),
            pull_request: None,
            receipt: self.state.receipt.clone(),
        };
        let place = Place { seq, order: 3 };
        self.rows
            .push(Row::new((place, "outcome".to_owned(), at), [], |_| {
                body.clone()
            }));
    }

    /// The judgment the run is in, which leaves no event until it ends.
    fn judging(&self) -> Option<(String, String)> {
        let mut workflows = std::iter::once(self.from.plan).chain(self.calls.values());
        // A judgment with nothing to check says nothing, so it does not show while it goes.
        let has_checks =
            !self.plans.is_empty() || workflows.any(|plan| !plan.invariants.is_empty());
        if self.state.status != RunStatus::Running
            || !self.state.open_decisions.is_empty()
            || !has_checks
        {
            return None;
        }
        let of_calls = self.state.active_calls.iter().flat_map(|(call, frame)| {
            let steps = self
                .calls
                .get(call)
                .map(|plan| next_for_call(&project_call_state(&self.state, call, frame), plan));
            let steps = steps.unwrap_or_default().into_iter();
            steps.map(|step| prefix_step(call, frame.visit, step))
        });
        next(&self.state, self.from.plan)
            .into_iter()
            .chain(of_calls)
            .find_map(|step| match step {
                Step::DeliveryJudge {
                    commit,
                    delivery_point,
                    ..
                } => Some((commit, delivery_point)),
                _ => None,
            })
    }

    fn checks(&self) -> Vec<Row> {
        let promised = self.promised();
        let mut rows: Vec<Row> = self
            .judged
            .iter()
            .map(|judged| {
                let id = format!("checks:{}:{}", judged.point, judged.attempt);
                let failures: Vec<CheckFailure> = words::failed(&judged.results)
                    .map(|failed| {
                        let (exit_code, cause) = match &failed.verdict {
                            CriterionVerdict::Red { exit_code } => (Some(*exit_code), None),
                            CriterionVerdict::NoResult { cause } => (None, Some(cause.clone())),
                            _ => (None, None),
                        };
                        let printed = failed.output.as_ref().and_then(|out| self.from.output(out));
                        let said = [self.from.clean_some(cause), printed];
                        let said: Vec<String> = said.into_iter().flatten().collect();
                        CheckFailure {
                            name: match promised.get(&failed.name) {
                                Some((task, proves)) => format!("{task}: {proves}"),
                                None => self.check_says(&failed.name, &promised),
                            },
                            exit_code,
                            output: said.join("\n"),
                        }
                    })
                    .collect();
                let counts = delivery_of(&judged.commit, &judged.results);
                let body = ThreadEntryBody::Checks {
                    commit: judged.commit.clone(),
                    label: words::checks_label(&judged.results),
                    state: if counts.passed {
                        ChecksState::Passed
                    } else {
                        ChecksState::Failed
                    },
                    passed: counts.passed_checks,
                    failed: counts.failed_checks,
                    attempt: judged.attempt,
                    failures,
                };
                Row::new((judged.place, id, judged.at), [], |_| body.clone())
            })
            .collect();
        rows.extend(self.judging().map(|(commit, point)| {
            let of_point = self.judged.iter().filter(|judged| judged.point == point);
            let attempt = u32::try_from(of_point.count()).unwrap_or(u32::MAX) + 1;
            let body = ThreadEntryBody::Checks {
                commit,
                label: self
                    .judged
                    .iter()
                    .rfind(|judged| judged.point == point)
                    .map_or_else(
                        || "Checks".to_owned(),
                        |judged| words::checks_label(&judged.results),
                    ),
                state: ChecksState::Working,
                passed: 0,
                failed: 0,
                attempt,
                failures: Vec::new(),
            };
            let at = self
                .from
                .events
                .last()
                .map_or(Timestamp::from_millis(0), |last| last.at);
            let id = format!("checks:{point}:{attempt}");
            let place = Place {
                seq: self.state.last_seq,
                order: 1,
            };
            Row::new((place, id, at), [], |_| body.clone())
        }));
        rows
    }

    /// What the run changed: right before the open gate that shows it, else at its end.
    fn changes(&self) -> Option<Row> {
        let open = self.asked.iter().rfind(|asked| {
            matches!(asked.about, About::Gate { changes: true, .. })
                && self.state.open_decisions.contains_key(&asked.decision)
        });
        let ended = self.state.status.is_final();
        let (seq, at, decision) = match open {
            Some(asked) if !ended => (asked.place.seq, asked.at, Some(asked.decision.clone())),
            _ if ended => {
                let last = self.from.events.iter().rfind(|event| {
                    matches!(
                        event.body,
                        EventBody::RunFinished { .. } | EventBody::RunClosed
                    )
                })?;
                (last.seq.get(), last.at, None)
            }
            _ => return None,
        };
        let files = (self.from.changes)(&self.state).filter(|files| !files.is_empty())?;
        let body = ThreadEntryBody::Changes {
            decision,
            base: self.state.base_sha.clone(),
            head: self.state.head_commit.clone(),
            files,
        };
        let place = Place { seq, order: 1 };
        Some(Row::new((place, "changes".to_owned(), at), [], |_| {
            body.clone()
        }))
    }

    fn request(&self) -> Option<Row> {
        let (at, actor) = self.started.as_ref()?;
        let text = self.from.request.map_or_else(
            || {
                let workflow = self.state.workflow.as_ref();
                format!("Run {}", workflow.map_or("", |name| name.as_str()))
            },
            |request| self.from.clean(request),
        );
        let place = (Place::at(0), "request".to_owned(), *at);
        Some(Row::new(place, [actor.id.as_str()], |reads| {
            ThreadEntryBody::Request {
                text: text.clone(),
                by: reads.name(actor),
                follows: self.state.follows.clone(),
            }
        }))
    }

    fn progress<'b>(&'b self, plans: &'b BTreeMap<NodePath, PlansWritten>) -> Progress<'b> {
        Progress {
            state: &self.state,
            plan: self.from.plan,
            calls: &self.calls,
            plans,
            red_checks: None,
        }
    }

    /// What the run knows of `plan` where `building` builds it, or before anybody does.
    fn plan_entry(
        &self,
        progress: &Progress<'_>,
        at: usize,
        plan: &Written,
        building: Option<usize>,
    ) -> PlanEntry {
        let ended = self.state.status.is_final();
        let of_plan = |asked: &&Asked| asked.plan() == Some(at);
        let answer = self.asked.iter().rfind(of_plan).and_then(|asked| {
            let answer = asked.answer.as_ref()?;
            let sent_back = self.notes.sent_back(&asked.decision, &answer.option);
            sent_back.is_none().then_some(answer)
        });
        let approved_by = answer.filter(|answer| answer.is_a_persons());
        let under_way = building.and_then(|building| plan.buildings.get(building));
        let replaced = plan.replaced_by.filter(|_| {
            // One that was built stays built, whatever came after it.
            under_way.is_none_or(|building| building.built.is_none())
        });
        let builder = match under_way {
            _ if replaced.is_some() => None,
            Some(building) => Some(building.node.clone()),
            None if ended => None,
            None => progress.builder_of(&plan.node),
        };
        let (ahead, gate) = builder.map_or((None, None), |builder| {
            let (ahead, gate) = self.ahead(progress, &builder, plan, under_way);
            (Some(ahead), gate)
        });
        let stands = match (replaced, under_way) {
            (Some(by), _) => Standing::Replaced(by),
            (None, Some(building)) => {
                let outcome = self.outcome_of(building, gate.as_ref());
                match building.built {
                    Some(_) => Standing::Built(outcome),
                    None => Standing::Building(outcome),
                }
            }
            (None, None) if ended || answer.is_some() => Standing::Settled,
            (None, None) => Standing::Proposed,
        };
        PlanEntry {
            plan: at,
            building,
            stands,
            ahead,
            approved_by: approved_by.map(|answer| answer.actor.id.clone()),
        }
    }

    /// What the run does with `plan`, which `builder` builds, and the gate that asks about it.
    fn ahead(
        &self,
        progress: &Progress<'_>,
        builder: &NodePath,
        plan: &Written,
        building: Option<&Building>,
    ) -> (Ahead, Option<NodePath>) {
        let project_base = (self.from.project_base)();
        let OnceBuilt { then, asks } = progress.once_built(builder, project_base.as_deref());
        let (gate, asks) = asks.unzip();
        let steps = plan.document.steps.iter().rev();
        let at_work = building.and_then(|building| {
            let mut by = steps.filter_map(|step| building.tasks.get(&step.id)?.by.as_ref());
            by.next().map(ToString::to_string)
        });
        let will_start = || {
            let defaults = &self.workflow_of(builder)?.workflow.defaults;
            let seats = seat_views(builder, self.node(builder)?, defaults, &self.state);
            let first = seats.into_iter().next()?;
            Some(format!("{} · {}", first.role, first.model))
        };
        let ahead = Ahead {
            builder: at_work.or_else(will_start),
            at_once: self.at_once(builder),
            then,
            asks,
        };
        (ahead, gate)
    }

    /// How many steps of a plan `builder` builds at the same time.
    fn at_once(&self, builder: &NodePath) -> Option<NonZeroUsize> {
        match &self.node(builder)?.kind {
            NodeKind::Tasks(tasks) => match &tasks.plan {
                TaskPlanSource::SelfPlan => Some(NonZeroUsize::MIN),
                TaskPlanSource::Ref(_) => Some(max_parallel(tasks, &self.state.config.limits)),
            },
            _ => None,
        }
    }

    /// `gate` is the one that asks a person about what `building` leaves.
    fn outcome_of(&self, building: &Building, gate: Option<&NodePath>) -> Outcome {
        let ended = self.state.status.is_final();
        let over = ended && building.built.is_none();
        let own = building.sessions();
        let asked = building.built.and_then(|built| {
            // A step can also stop at its gate for a check that failed, and that is another question.
            let mut asked = self.asked.iter().filter(|it| it.kind == DecisionKind::Gate);
            let asked = asked.find(|it| it.place.seq > built.seq && Some(&it.node) == gate)?;
            Some((asked.moment, asked.answer.is_some()))
        });
        let files = (building.built.is_some() || over)
            .then(|| (self.from.changes)(&self.state))
            .flatten();
        Outcome {
            asked,
            over,
            spent: self.used(|id, opened| opened.seq >= building.since || own.contains(id)),
            files: files.map(|files| files.len()),
            pull_request: self.pull_request.filter(|_| building.built.is_some()),
        }
    }

    /// What building the last plan the run built took, for the forecast of another one.
    fn what_building_took(&self) -> Option<forecast::Built> {
        let mut buildings = self.plans.iter().rev().flat_map(|plan| {
            let buildings = plan.buildings.iter().rev();
            buildings.map(move |building| (plan, building))
        });
        let (plan, building) = buildings.find(|(_, building)| building.built.is_some())?;
        let built = building.built?;
        let mut asked = self.asked.iter();
        let asked = asked.find(|it| it.place.seq > built.seq && it.stops_for_a_person());
        let (until, end) = asked.map_or((u64::MAX, self.now), |it| (it.place.seq, it.moment));
        let own = building.sessions();
        let is_of_steps = |id: &SessionId| own.contains(id) || plan.proven_by.contains(id);
        let steps = self.used(|id, _| is_of_steps(id));
        let after = self
            .used(|id, opened| !is_of_steps(id) && (building.since..until).contains(&opened.seq));
        Some(forecast::Built {
            said: Said::by(&plan.document, self.at_once(&building.node)),
            took: building.at_work()?,
            after: end.work_since(building.ended()?),
            cost: steps.or(after).is_some().then(|| WorkCost {
                steps: price(steps.unwrap_or_default()),
                after: price(after.unwrap_or_default()),
            }),
        })
    }

    fn told(mut self) -> Told {
        let findings: &[FindingView] = self.findings.known_so_far();
        let clean_findings: Vec<FindingView> = findings
            .iter()
            .map(|finding| FindingView {
                summary: self.from.clean(&finding.summary),
                detail: self.from.clean_some(finding.detail.clone()),
                answer: self.from.clean_some(finding.answer.clone()),
                ..finding.clone()
            })
            .collect();
        let mut rows = std::mem::take(&mut self.rows);
        rows.extend(self.request());
        for (at, work) in self.works.iter().enumerate() {
            if !work.shows() {
                continue;
            }
            let is_asked_about = self.is_asked_about(at, work);
            rows.push(Row::new(
                (work.place, work.id(), work.at),
                work.people(),
                |reads| {
                    work.entry(
                        &self.state,
                        &clean_findings,
                        is_asked_about,
                        self.from,
                        reads,
                    )
                },
            ));
        }
        let plans = BTreeMap::new();
        let progress = self.progress(&plans);
        let mut plan_entries = Vec::new();
        for (at_plan, plan) in self.plans.iter().enumerate() {
            let places = plan.places();
            if places.is_empty() {
                plan_entries.push(self.plan_entry(&progress, at_plan, plan, None));
            }
            for (id, place, at, building) in places {
                rows.push(Row {
                    place,
                    id,
                    at,
                    says: Says::Plan(plan_entries.len()),
                });
                plan_entries.push(self.plan_entry(&progress, at_plan, plan, building));
            }
        }
        for asked in &self.asked {
            let plan = match &asked.about {
                About::Gate {
                    plan: Some(plan), ..
                } => self.plans.get(*plan),
                _ => None,
            };
            let notes = self.notes_on(asked);
            let open = self.state.open_decisions.get(&asked.decision);
            let takes = open.and_then(|open| progress.answers_itself(open));
            let people = asked
                .answer
                .iter()
                .map(|answer| answer.actor.id.as_str())
                .chain(plan.into_iter().flat_map(Written::people));
            let id = format!("decision:{}", asked.decision);
            rows.push(Row::new((asked.place, id, asked.at), people, |reads| {
                asked.entry(
                    &self.state,
                    plan,
                    &notes,
                    takes.as_deref(),
                    self.from,
                    reads,
                )
            }));
        }
        rows.extend(self.checks());
        rows.extend(self.changes());
        rows.sort_by_key(|row| row.place);

        let open = |asked: &&Asked| self.state.open_decisions.contains_key(&asked.decision);
        let red_checks = self
            .asked
            .iter()
            .filter(open)
            .find_map(|asked| match &asked.about {
                About::RedChecks(checks) => Some(checks.clone()),
                _ => None,
            });
        let open = self
            .asked
            .iter()
            .filter(open)
            .map(|asked| {
                let answers = AnswerBox {
                    label: format!("Answer {}", asked.whom()),
                    prompt: asked.prompt(),
                    external: matches!(asked.about, About::Gate { external: true, .. }),
                    questions: asked
                        .questions()
                        .map(|text| self.from.clean(text))
                        .collect(),
                };
                (asked.decision.clone(), answers)
            })
            .collect();
        let mut at_work: Vec<(&SessionId, &Work)> = self
            .state
            .active_sessions
            .keys()
            .filter(|session| !self.state.parked_sessions.contains_key(*session))
            .filter_map(|session| {
                let row = *self.of_session.get(session)?;
                Some((session, self.works.get(row)?))
            })
            .collect();
        // Which of two agents that start at once opens first is up to the machine.
        at_work.sort_by_key(|(_, work)| work.place);
        let at_work = at_work
            .into_iter()
            .map(|(session, work)| {
                let role = work.by.as_ref().map_or("the agent", |by| &by.role);
                AtWork {
                    session: session.clone(),
                    addressee: work.addressee(),
                    role: role.to_owned(),
                }
            })
            .collect();
        let plans = self
            .plans
            .iter()
            .flat_map(|plan| plan.written(&self.state))
            .collect();
        let shows = self.asked.iter().filter_map(|asked| {
            let plan = asked.plan()?;
            Some((asked.decision.clone(), plan))
        });
        let shows = shows.collect();
        let forecast = (!self.plans.is_empty()).then(self.from.forecast).flatten();
        Told {
            plan: self.from.plan.clone(),
            calls: self.calls,
            plans,
            red_checks,
            noted_by: self.noted_by,
            started: self.started.map(|(at, _)| at),
            opened_pull_request: self.pull_request.is_some(),
            time: self.time,
            rows,
            written: self.plans,
            plan_entries,
            shows,
            forecast,
            answered: self.answered,
            open,
            at_work,
            state: self.state,
        }
    }
}
