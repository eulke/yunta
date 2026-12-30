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
//! `decision`; `building` is how the steps of a plan go, `beside` what the work did that no plan
//! names, and `repeats` makes one row of what the run did again by itself; `service` is the
//! engine's side: what it reads for a thread and what it keeps.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use jiff::tz::TimeZone;
use serde::de::DeserializeOwned;
use yunta_domain::breakdown::counted;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::config::KnownCli;
use yunta_domain::document::{
    DocumentKind, Part, QuestionsDocument, RecommendationDocument, SpecDocument,
};
use yunta_domain::event::{
    included_change, Actor, CallInputDocument, CriterionJudgment, CriterionVerdict, DecisionKind,
    DecisionResolutionHow, Event, EventBody, Failure, RunStatus, StopReason, TaskRef,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::grant::{at_cap_by_step, cap_question, granted, raised};
use yunta_domain::id::{
    AgentName, DecisionId, Digest, NodePath, RunId, Seq, SessionId, TaskId, Timestamp,
};
use yunta_domain::mark::{Mark, Marked};
use yunta_domain::model::capital;
use yunta_domain::outline::{
    self, beside, gate_question, standing_by_log, step_name, Judgment, OnceBuilt, PlansWritten,
    Progress, PullRequestNews, Reader, Route, RouteStopKind, StepStanding,
};
use yunta_domain::outside_plan::Leeway;
use yunta_domain::plan::approval::PlanApproval;
use yunta_domain::plan::card::{
    DiffersRow, NotInThePlan, PlanBlockBody, PlanCard, PlanPanes, PlanTarget,
};
use yunta_domain::plan::difference::ChangedTest;
use yunta_domain::plan::forecast::{self, Forecast, Said, WorkCost};
use yunta_domain::plan::telling::{self, were_left_out, Ahead, StepQuestion, Telling};
use yunta_domain::plan::work::{PlanStepsNow, PlanWork};
use yunta_domain::plan::PlanDocument;
use yunta_domain::scheduler::{project_call_state, value_env_from_state};
use yunta_domain::spend::{Prices, SpendLimit, Used};
use yunta_domain::visits::{
    asks_about_the_checks_at, step_of_check, StepVisit, VisitTarget, VisitsSign,
};
use yunta_domain::workflow::{GateNode, Node, NodeCriterion, NodeKind, ReadKind, TaskPlanSource};
use yunta_protocol::thread::{
    Addressee, AddresseeKind, ChangedFile, CheckFailure, ChecksState, RunThread, StepDoes,
    ThreadEntry, ThreadEntryBody, ThreadNote, VisitLine, Visited,
};
use yunta_protocol::usage::{sessions_cost, UsageView};
use yunta_protocol::views::{DeliveryView, FindingView, PullRequestView};

use crate::changes::Found;
use crate::exec_loop::budget::LiveSpends;
use crate::exec_loop::steps::{IT_IS_DONE, START_IT};
use crate::exec_loop::tasks::max_parallel;
use crate::follow::NextStart;
use crate::left_out::steps_left_out;
use crate::limit_stops::starts_again;
use crate::model_views::{
    nobody_left, reviews_done, rule_in_words, seat_views, workers, NobodyLeft, Worker,
};
use crate::notes::DecisionNotes;
use crate::outside;
use crate::projection::{
    contest_asks, delivery_of, promised, red_checks, Findings, ReadBlob, CONTEST_WAIVES,
};
use crate::reach::distinct;
use crate::tasks_at_work::{self, is_built_in_one_go, Stage};
use crate::tools::validate::validate_spec_against_plan;
use crate::working_time::{Moment, WorkingTime};

mod beside;
mod building;
mod decision;
mod plan;
mod repeats;
mod service;
mod step;
pub(crate) mod words;

use beside::Beside;
use building::{Building, Built, LeftOut};
use decision::{About, Answer, Asked};
use plan::{Followed, Outcome, PlanEntry, Seen, Standing, Written};
use repeats::{put_inside, Tells, VisitTold};
pub(crate) use service::KeptThreads;
pub use service::RunReader;
use step::{End, Question, Share, Work};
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
    /// What the run found when it started. Asked only for a run with a plan.
    pub(crate) found: &'a dyn Fn(&RunState) -> Option<Arc<Found>>,
    /// What one of those files said then. Asked only for a test that somebody writes again before
    /// its step.
    pub(crate) text_found: &'a dyn Fn(&RunState, &str) -> Option<Arc<String>>,
    /// Whether the readers are on another machine.
    pub(crate) remote: bool,
    /// Whether they may see what things cost.
    pub(crate) prices: Prices,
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
    tells: Tells,
    says: Says,
    /// What the run did before and because of it, which has no other place.
    inside: Vec<Row>,
    /// Whether another visit came after the one it tells.
    is_over: bool,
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
        tells: Tells,
        people: impl IntoIterator<Item = &'a str>,
        say: impl Fn(Reads<'_>) -> ThreadEntryBody,
    ) -> Self {
        let people: BTreeSet<&str> = people.into_iter().collect();
        Self {
            place,
            id,
            at,
            tells,
            inside: Vec::new(),
            is_over: false,
            says: Says::Worded {
                all: Box::new(say(Reads(None))),
                to: people
                    .into_iter()
                    .map(|person| (person.to_owned(), say(Reads(Some(person)))))
                    .collect(),
            },
        }
    }

    /// The entry of a plan, by its place in [`Told::plan_entries`].
    fn of_plan((place, id, at): (Place, String, Timestamp), entry: usize) -> Self {
        Self {
            place,
            id,
            at,
            tells: Tells::Apart,
            inside: Vec::new(),
            is_over: false,
            says: Says::Plan(entry),
        }
    }

    /// The row and what is inside it, as whoever has one of these `names` reads them. `plan` words
    /// the entry of a plan.
    fn read(
        &self,
        names: &BTreeSet<String>,
        plan: &dyn Fn(usize) -> Option<ThreadEntryBody>,
    ) -> Option<ThreadEntry> {
        let mut body = match &self.says {
            Says::Worded { all, to } => {
                let theirs = names.iter().find_map(|name| to.get(name));
                theirs.unwrap_or(all).clone()
            }
            Says::Plan(entry) => plan(*entry)?,
        };
        if let ThreadEntryBody::Step { inside, over, .. }
        | ThreadEntryBody::Checks { inside, over, .. } = &mut body
        {
            let held = self.inside.iter().filter_map(|row| row.read(names, plan));
            *inside = held.map(without_sign).collect();
            *over = self.is_over;
        }
        let entry = ThreadEntry {
            id: self.id.clone(),
            at: self.at,
            body,
        };
        Some(match self.is_over {
            true => without_sign(entry),
            false => entry,
        })
    }
}

/// `row` for who already reads from another one how many visits there were.
fn without_sign(mut row: ThreadEntry) -> ThreadEntry {
    if let ThreadEntryBody::Step { sign, .. } | ThreadEntryBody::Checks { sign, .. } = &mut row.body
    {
        *sign = None;
    }
    row
}

/// The thread of a run before anybody reads it.
pub(crate) struct Told {
    prices: Prices,
    state: RunState,
    plan: CheckedWorkflow,
    calls: BTreeMap<NodePath, CheckedWorkflow>,
    plans: BTreeMap<NodePath, PlansWritten>,
    /// The steps of the plan each node builds.
    steps: BTreeMap<NodePath, PlanStepsNow>,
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
    /// What saying yes means at each open gate that asks about a plan.
    to_approve: BTreeMap<DecisionId, ToApprove>,
    forecast: Option<Forecast>,
    beside: Beside,
    visits: Vec<Visited>,
    /// How many decisions each person answered.
    answered: BTreeMap<String, u32>,
    open: BTreeMap<DecisionId, AnswerBox>,
    /// The gates that show what the run changed.
    asks_about_the_change: BTreeSet<DecisionId>,
    /// In the order of their rows.
    at_work: Vec<AtWork>,
}

/// A plan that waits for a yes.
#[derive(Clone)]
pub(crate) struct ToApprove {
    /// What whoever answers reads and picks.
    pub(crate) approval: PlanApproval,
    /// What the step that goes by the plan may do outside of it with nothing picked. It says which
    /// picks are refused.
    pub(crate) leeway: Leeway,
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
    /// What the turns under way used so far.
    pub(crate) live: &'a LiveSpends,
    /// What the organization lets any run use.
    pub(crate) organization: SpendLimit,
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

    /// `None` when `decision` asks about no plan, or no step waits to go by the one it shows.
    pub(crate) fn to_approve(&self, decision: &DecisionId) -> Option<&ToApprove> {
        self.to_approve.get(decision)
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
        let mut people = written.named().chain(entry.beside.people());
        let seen = Seen {
            reads: Reads(people.find(|person| reader.names.contains(*person))),
            names: reader.names,
            answers: reader.answers,
            now: self.time.moment(reader.now),
            zone: reader.zone,
            prices: self.prices,
            live: reader.live,
            limit: self.state.run_limit().tighter(reader.organization),
            forecast: self.forecast.as_ref(),
            run: &self.state,
        };
        Some(tell(written, before, &seen))
    }

    /// The tests that were there before the run and are not as it found them.
    pub(crate) fn changed_tests(&self) -> &[ChangedTest] {
        &self.beside.tests
    }

    /// What to look at before the change `decision` asks about leaves the branch. `None` when it
    /// asks about something else, or the plan names all that changed.
    pub(crate) fn caution_at(&self, decision: &DecisionId) -> Option<NotInThePlan> {
        let asks = self.asks_about_the_change.contains(decision);
        asks.then(|| self.beside.caution()).flatten()
    }

    /// The files the plans do not name, each with who changed it and why, as `reader` reads them.
    pub(crate) fn not_in_the_plan(&self, reader: &ReaderNow<'_>) -> Vec<DiffersRow> {
        let mut entries = self.plan_entries.iter();
        let built = entries.rfind(|entry| matches!(entry.stands, Standing::Built(_)));
        let card = built.and_then(|entry| {
            self.of_plan(entry, reader, |written, before, seen| {
                written.told(entry, before, seen, |telling| telling.card())
            })
        });
        let blocks = card.into_iter().flat_map(|card| card.blocks);
        let rows = blocks.flat_map(|block| match block.body {
            PlanBlockBody::Differs { rows } => rows,
            _ => Vec::new(),
        });
        // The others are the steps somebody left out.
        let of_files = rows.filter(|row| matches!(row.link.to, PlanTarget::Evidence { .. }));
        of_files.collect()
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
            steps: &self.steps,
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
            visits: self.visits.clone(),
            addressees: self.addressees(reader, &around),
        };
        (thread, moment.stage)
    }

    fn entries(&self, reader: &ReaderNow<'_>, around: &Around) -> Vec<ThreadEntry> {
        let answered = |name: &String| self.answered.get(name).copied().unwrap_or_default();
        let plan = |entry: usize| {
            let entry = self.plan_entries.get(entry)?;
            self.of_plan(entry, reader, |written, before, seen| {
                written.entry(entry, before, seen)
            })
        };
        let of_the_run = self.rows.iter().filter_map(|row| {
            let mut entry = row.read(reader.names, &plan)?;
            self.say_costs(&mut entry, reader.live);
            match &mut entry.body {
                ThreadEntryBody::Request { follows, .. } if around.followed_is_gone => {
                    *follows = None;
                }
                ThreadEntryBody::Outcome {
                    decisions_by_reader,
                    pull_request,
                    cost,
                    ..
                } => {
                    *decisions_by_reader = reader.names.iter().map(answered).sum();
                    pull_request.clone_from(&around.pull_request);
                    *cost = self.cost_of_the_run(reader.live);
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
            Some(entry)
        });
        let after = around.followed_by.iter().map(|(run, at)| ThreadEntry {
            id: format!("followed_by:{run}"),
            at: *at,
            body: ThreadEntryBody::FollowedBy { run: run.clone() },
        });
        of_the_run.chain(after).collect()
    }

    /// Says in `row`, and in each one inside it, what its own sessions cost.
    fn say_costs(&self, row: &mut ThreadEntry, live: &LiveSpends) {
        if let ThreadEntryBody::Step { sessions, cost, .. } = &mut row.body {
            *cost = self.cost_of(sessions, live);
        }
        if let ThreadEntryBody::Step { inside, .. } | ThreadEntryBody::Checks { inside, .. } =
            &mut row.body
        {
            for row in inside {
                self.say_costs(row, live);
            }
        }
    }

    /// What the sessions of a row used, with what the open ones used so far. No session works in
    /// two visits, so no two rows count the same one.
    fn cost_of(&self, sessions: &[SessionId], live: &LiveSpends) -> Option<String> {
        match self.prices {
            Prices::Shown => sessions_cost(&self.state, sessions, live),
            Prices::Hidden => None,
        }
    }

    fn cost_of_the_run(&self, live: &LiveSpends) -> Option<String> {
        match self.prices {
            // What a run used reads the same under any limit.
            Prices::Shown => UsageView::of(&self.state, live, SpendLimit::NONE).cost_in_words(),
            Prices::Hidden => None,
        }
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
            RunStatus::Running | RunStatus::Waiting | RunStatus::Held => {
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
                // The next agent of a run that waits for a day may be days away.
                let next_is_near =
                    self.state.status != RunStatus::Held && self.state.open_decisions.is_empty();
                if takes.is_empty() && reader.may_message && next_is_near {
                    takes.extend(self.next_agent());
                }
                takes
            }
        }
    }

    /// The open decisions the reader can answer, each in its
    /// [turn](yunta_domain::fold::OpenDecision::turn).
    fn asks<'a>(&'a self, reader: &'a ReaderNow<'_>) -> impl Iterator<Item = Addressee> + 'a {
        let mut open: Vec<_> = self.state.open_decisions.values().collect();
        open.sort_by_key(|open| open.turn());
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
        let stops = Route::of(&self.state, &self.plan, &self.calls).stops();
        let next = stops
            .iter()
            .filter(|stop| {
                matches!(
                    stop.standing,
                    StepStanding::Running | StepStanding::Ahead | StepStanding::Asks
                )
            })
            .find(|stop| stop.kind == RouteStopKind::Agent || stop.standing == StepStanding::Asks)
            .filter(|stop| stop.standing != StepStanding::Asks)?;
        let node = next.node.clone()?;
        let step = step_name(&node);
        let agent_profile = next.only_role();
        Some(Addressee {
            label: match agent_profile {
                Some(agent_profile) if agent_profile.as_str() != step => {
                    format!("To {step} · {agent_profile}")
                }
                _ => format!("To {step}"),
            },
            prompt: format!(
                "Message {}…",
                agent_profile.map_or(step.as_str(), |r| r.as_str())
            ),
            note: Some(format!(
                "{} has not started yet",
                agent_profile.map_or(step.as_str(), |r| r.as_str())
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
    // by hand: what a person can start from here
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
    /// How many times that point was judged, with this one.
    visit: usize,
    commit: String,
    results: Vec<CriterionJudgment>,
}

/// What an agent asks a person to allow.
struct Asking {
    question: String,
    detail: String,
    /// What to look at before the answer.
    caution: Option<String>,
    /// The same for the row of the agent once somebody answered.
    asked: String,
    /// As in [`Asked::once_answered`].
    once_answered: Vec<(&'static str, String)>,
}

/// Where a building is.
#[derive(Clone, Copy)]
struct BuildingAt {
    /// Among the plans of the run.
    plan: usize,
    /// Among the buildings of that plan.
    building: usize,
}

/// A session of an agent.
struct Opened {
    seq: u64,
    at: Moment,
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
    /// What failed last at each step that did not do its work since, as a person reads it.
    failed: BTreeMap<NodePath, Failure>,
    questions: BTreeMap<SessionId, Digest>,
    /// What each decision is about, said by the event before the one that opens it.
    asking: BTreeMap<DecisionId, Asking>,
    /// The decision the event before answered: what follows in the same act is what came of it.
    just_answered: Option<usize>,
    /// The model a person picked in the act under way. One that covers several agent profiles leaves an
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
        self.state = fold(std::mem::take(&mut self.state), event);
        self.findings.hear(&event.body, self.from.read);
        let seq = event.seq.get();
        let at = event.at;
        self.time.hear(&self.state, at);
        self.now = self.time.moment(at);
        if !matches!(
            event.body,
            EventBody::GrantRecorded { .. }
                | EventBody::AgentProfileRebound { .. }
                | EventBody::TaskLeftOut { .. }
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
        let now = self.now;
        let building = tasks_at_work::step_of(&event.body);
        if let Some(building) = building.and_then(|step| self.building_of(step)) {
            building.hear(&event.body, now);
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
            EventBody::SessionClosed { session, .. } | EventBody::SessionLost { session, .. } => {
                let row = self.of_session.get(session).copied();
                let handed_over = row.is_some_and(|row| self.handed_its_plan_over(row));
                if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
                    work.closed = Some(at);
                    if handed_over {
                        work.end = Some((at, End::Done));
                    }
                    if let EventBody::SessionLost { refusal, .. } = &event.body {
                        work.lost.clone_from(refusal);
                    }
                }
            }
            EventBody::TaskClosed {
                node,
                task,
                passed,
                spec_digest,
                ..
            } => {
                if let (Some(at), Some(digest)) = (self.building.get(node).copied(), spec_digest) {
                    let proofs = self.from.clean_document(digest);
                    if let (Some(plan), Some(proofs)) = (self.plans.get_mut(at.plan), proofs) {
                        plan.proofs = Some(proofs);
                    }
                }
                let row = self.row_of(node, &Share::Task(task.clone()));
                if let Some(work) = row.and_then(|row| self.works.get_mut(row)) {
                    work.end = Some((at, if *passed { End::Done } else { End::NotPassed }));
                }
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
            EventBody::NodeFailed { node, failure, .. } => self.step_fails(node, failure, at),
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
                let target = VisitTarget::checks_at(delivery_point);
                self.judged.push(Judged {
                    place: Place::at(seq),
                    at,
                    visit: self.state.visits.of(&target).len(),
                    point: delivery_point.clone(),
                    commit: commit.clone(),
                    results: results.clone(),
                });
                self.failed
                    .remove(&asks_about_the_checks_at(delivery_point));
            }
            EventBody::OutsideAsked {
                decision: Some(decision),
                session,
                task,
                plan,
                files,
                why,
                for_a_setting,
                ..
            } => {
                let of_a_plan = plan.and_then(|seq| {
                    let plan = self.plan_of(seq)?;
                    outside::numbered(&plan.document, task.as_ref()?)
                });
                let who = of_a_plan.unwrap_or_else(|| self.who_asks(session, Work::asks_as));
                let more = counted(files.len(), "more file", "more files");
                self.asking.insert(
                    decision.clone(),
                    Asking {
                        question: outside::question(&who, files),
                        detail: words::sentence(why),
                        caution: outside::look_first(files, *for_a_setting),
                        asked: format!("Asked to change {more}"),
                        once_answered: words::once_answered_about(&outside::paths_of(files)),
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
                        caution: None,
                        asked: "Contested a check".to_owned(),
                        once_answered: Vec::new(),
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

    /// What the sessions `which` picks used. `None` when nobody can say what it cost: a part of it
    /// has no price, or a turn ended without a word of what it used.
    fn priced(&self, which: impl Fn(&SessionId, &Opened) -> bool) -> Option<Used> {
        let picked = self.sessions.iter();
        let picked = picked.filter(|(id, opened)| which(id, opened));
        let kept = picked.filter_map(|(id, _)| self.state.sessions.get(id));
        kept.map(|kept| (kept.spent.used(), kept.at_least))
            .try_fold(Used::default(), |all, (used, at_least)| {
                (!at_least && used.unpriced_tokens == 0).then(|| all.plus(used))
            })
    }

    /// Who asks, as `said` puts it: by its label, or in the middle of a sentence.
    fn who_asks(&self, session: &SessionId, said: impl Fn(&Work) -> String) -> String {
        self.of_session
            .get(session)
            .and_then(|row| self.works.get(*row))
            .map_or_else(|| "the agent".to_owned(), said)
    }

    fn work(&self, node: &NodePath, visit: u32, does: StepDoes, share: Share) -> Work {
        let target = share.target(node);
        Work {
            place: Place::at(0),
            at: Timestamp::from_millis(0),
            node: node.clone(),
            visit,
            nth: self.state.visits.of(&target).len(),
            target,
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
        }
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
            Some(kind @ NodeKind::Agent(agent)) if agent.roles.len() > 1 => {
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
    fn reviewers_done(&self, node: &NodePath, kind: &NodeKind, seq: u64) -> BTreeSet<AgentName> {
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
        let nth = unfinished.unwrap_or_else(|| {
            let alone = is_built_in_one_go(&written.document, &written.node, node);
            let building = Building::new(node, seq, at, alone);
            written.buildings.push(building);
            written.buildings.len() - 1
        });
        // Before the one it builds now starts, because it may be the same.
        if let Some(before) = self.building_of(node) {
            before.tasks.gives_way();
        }
        let now = BuildingAt {
            plan,
            building: nth,
        };
        self.building.insert(node.clone(), now);
        let now = self.now;
        if let Some(building) = self.building_of(node) {
            building.starts(visit, seq, at, now);
        }
    }

    fn building_of(&mut self, node: &NodePath) -> Option<&mut Building> {
        let at = self.building.get(node)?;
        self.plans.get_mut(at.plan)?.buildings.get_mut(at.building)
    }

    /// Whether this is the work of an agent that wrote the plan of its own step for others to
    /// build. It ends with its session, long before the step does.
    fn handed_its_plan_over(&self, row: usize) -> bool {
        let Some(work) = self.works.get(row) else {
            return false;
        };
        let at = self.building.get(&work.node);
        let plan = at.and_then(|at| self.plans.get(at.plan));
        work.share == Share::Whole
            && plan.is_some_and(|plan| {
                plan.node == work.node && plan.visit == work.visit && plan.document.has_a_stop()
            })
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
        let first = Opened { seq, at: self.now };
        self.sessions.entry(session.clone()).or_insert(first);
        if let Some(work) = self.works.get_mut(row) {
            if !work.sessions.contains(session) {
                work.sessions.push(session.clone());
            }
            (work.closed, work.lost) = (None, None);
            work.by = by;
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
            existing_tests: None,
        };
        match self.plans.get_mut(until) {
            Some(corrected) => *corrected = written,
            None => self.plans.push(written),
        }
        let builds_it = self
            .node(node)
            .is_some_and(|node| matches!(node.kind, NodeKind::Tasks(_)));
        if builds_it {
            self.builds(until, node, visit, seq, at);
            if self.building_of(node).is_some_and(|it| it.by_its_author) {
                self.author_builds(node, row);
            }
        }
    }

    /// The agent that planned for itself goes on to build every task, in the same session.
    fn author_builds(&mut self, node: &NodePath, row: Option<usize>) {
        let author = row.and_then(|row| self.works.get(row));
        let plan = self.building.get(node).map(|at| at.plan);
        let plan = plan.and_then(|plan| self.plans.get(plan));
        let (Some(author), Some(plan)) = (author, plan) else {
            return;
        };
        let sessions = author.sessions.clone();
        let steps = plan.document.steps.iter().map(|step| step.id.clone());
        let steps: Vec<TaskId> = steps.collect();
        let now = self.now;
        if let Some(building) = self.building_of(node) {
            building.author_builds(steps, &sessions, now);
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
        self.failed.insert(node.clone(), failure.clone());
        let mut spared = BTreeSet::new();
        if let Some(building) = self.building_of(node) {
            let tasks = building.tasks.iter();
            let not_failed = tasks.filter(|(_, work)| work.stage() != Stage::Failed);
            spared.extend(not_failed.map(|(task, _)| task.clone()));
        }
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
            about: task,
            ..
        } = &event.body
        else {
            return;
        };
        let seq = event.seq.get();
        let step = step_name(node);
        let asks = |said: fn(&Work) -> String| {
            let session = parked_session.as_ref()?;
            Some(self.who_asks(session, said))
        };
        let asker = asks(Work::label);
        let who = asks(Work::asks_as);
        let mut recommender = None;
        let mut caution = None;
        let mut once_answered = Vec::new();
        let about = match decision_kind {
            DecisionKind::Gate | DecisionKind::PullRequest => {
                let (about, by) = self.gate(node, event.seq);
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
                let shows_a_plan = self.plan_shown(node).is_some();
                let question = gate_question(self.gate_node(node), node, shows_a_plan);
                let mut labels = menu.iter().map(|option| option.label.as_str());
                let detail = match labels.find_map(|label| words::said_after(*decision_kind, label))
                {
                    // An agent asks for it, and its label says why.
                    Some(why) => {
                        let asked = "Asked to change an answer".to_owned();
                        self.asks_for(parked_session.as_ref(), asked);
                        let who = capital(who.as_deref().unwrap_or("an agent"));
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
                let said = format!("Asked {}", counted(many, "question", "questions"));
                self.asks_for(parked_session.as_ref(), said);
                About::Questions(asked)
            }
            DecisionKind::OutsidePlan | DecisionKind::Contest => {
                let asking = self.asking.remove(decision).unwrap_or_else(|| Asking {
                    question: format!("{step} asks for a permission"),
                    detail: String::new(),
                    caution: None,
                    asked: "Asked for a permission".to_owned(),
                    once_answered: Vec::new(),
                });
                self.asks_for(parked_session.as_ref(), asking.asked);
                caution = asking.caution;
                once_answered = asking.once_answered;
                About::Asks {
                    question: asking.question,
                    detail: asking.detail,
                }
            }
            DecisionKind::JudgeChange => {
                let who = who.unwrap_or_else(|| outside::named(&step));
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
            DecisionKind::Cap => match self.failed.get(node) {
                Some(Failure::Cap(stop)) => {
                    let (prices, visits) = (self.from.prices, Some(&self.state.visits));
                    About::Asks {
                        question: cap_question(stop.cap, &step),
                        detail: words::sentence(&at_cap_by_step(stop, prices, visits)),
                    }
                }
                _ => About::Asks {
                    question: words::how_to_go_on(&format!("{step} reached a limit")),
                    detail: String::new(),
                },
            },
            DecisionKind::StartStep | DecisionKind::StepDone => {
                let asks = task.as_ref().and_then(|task| {
                    StepQuestion::of(&self.work_around(task)?, &task.task, *decision_kind)
                });
                if let Some(task) = task
                    .as_ref()
                    .filter(|_| *decision_kind == DecisionKind::StepDone)
                {
                    let now = self.now;
                    if let Some(building) = self.building_of(&task.node) {
                        building.somebody_else_starts(&task.task, now);
                    }
                }
                let id = task.as_ref().map_or(step.as_str(), |of| of.task.as_str());
                let yes = match decision_kind {
                    DecisionKind::StartStep => START_IT,
                    _ => IT_IS_DONE,
                };
                let came_to = asks.as_ref().map(|asks| asks.once_said_yes.clone());
                once_answered.extend(came_to.map(|says| (yes, says)));
                About::Asks {
                    question: match (&asks, decision_kind) {
                        (Some(asks), _) => asks.asks.clone(),
                        // Of a plan nobody can read, its id is what there is.
                        (None, DecisionKind::StepDone) => format!("Is {id} done?"),
                        (None, _) => format!("Go ahead with {id}?"),
                    },
                    detail: asks.and_then(|asks| asks.detail).unwrap_or_default(),
                }
            }
            DecisionKind::Failure => match red_checks(self.from.events, node, seq) {
                Some(checks) => About::RedChecks(words::checks_label(checks)),
                None => {
                    let sign = self.state.visits.sign_of_node(node);
                    About::Failure {
                        cause: self.failed.get(node).cloned(),
                        again: sign.and_then(|sign| sign.failed_again()),
                        nobody_left: self.nobody_left(node, seq),
                    }
                }
            },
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
            caution,
            once_answered,
            recommender,
            answer: None,
        });
    }

    /// The plan that the event at `accepted` brought.
    fn plan_of(&self, accepted: Seq) -> Option<&Written> {
        self.plans.iter().find(|plan| plan.seq == accepted.get())
    }

    /// The work on the plan `task` is a step of.
    fn work_around(&self, task: &TaskRef) -> Option<PlanWork<'_>> {
        let plan = &self.plan_of(task.plan)?.document;
        let events = self.from.events;
        Some(PlanWork::logged(plan, &task.node, task.plan, events))
    }

    /// What left `node` without its agent, when that is why the question at `seq` is open.
    fn nobody_left(&self, node: &NodePath, seq: u64) -> Option<NobodyLeft> {
        let Failure::Session { cause } = self.failed.get(node)? else {
            return None;
        };
        let events = self.from.events;
        let before = events.partition_point(|event| event.seq.get() < seq);
        nobody_left(events.get(..before)?, node, cause)
    }

    /// The question about the visit of its step that `row` is part of, while it is open.
    fn question_about(&self, row: usize, work: &Work) -> Option<Question> {
        let rows = self.current.get(&work.node)?;
        let mut open = self.state.open_decisions.values();
        let asked = open.find(|open| {
            open.node == work.node
                && rows.contains(&row)
                && self.state.asks_about_the_last_visit(open)
        })?;
        // A step with several reviewers asks about the first of them that failed.
        let tells_why = matches!(&work.end, Some((_, End::Failed(failure)))
            if self.failed.get(&work.node) == Some(failure));
        Some(Question {
            kind: asked.kind,
            tells_why,
        })
    }

    /// Whether these are the checks judged last, and a question that is open is about them.
    fn asks_about_the_checks(&self, judged: &Judged) -> bool {
        let last = self.judged.last();
        let mut open = self.state.open_decisions.values();
        last.is_some_and(|last| last.place == judged.place)
            && open.any(|open| self.state.checks_asked_about(open).is_some())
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

    /// What the gate asked at `seq` shows, and who recommends an answer.
    fn gate(&self, node: &NodePath, seq: Seq) -> (About, Option<String>) {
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
        let plan = self.plan_shown(node);
        let before = self.from.events.partition_point(|event| event.seq < seq);
        let before = self.from.events.get(..before).filter(|_| changes);
        let left_out = before.and_then(|before| steps_left_out(before, self.from.read));
        (
            About::Gate {
                question: gate_question(gate, node, plan.is_some()),
                plan,
                changes,
                recommended,
                findings: findings.into_iter().flatten().collect(),
                left_out: left_out.map(|says| self.from.clean(&says)),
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
            Row::new(place, Tells::Person, person, |reads| {
                ThreadEntryBody::Fact {
                    text: format!("{} interrupted {to}", reads.opens(actor)),
                    mark: None,
                }
            })
        } else {
            Row::new(place, Tells::Person, person, |reads| {
                ThreadEntryBody::Message {
                    session: session.clone(),
                    to: to.clone(),
                    by: reads.name(actor),
                    text: text.clone(),
                    interrupts,
                    idempotency_key: key.filter(|_| reads.is(&actor.id)).cloned(),
                }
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
        let (theirs, text, mark) = match &event.body {
            EventBody::RunStopped { reason } => {
                let (theirs, text) = match reason {
                    StopReason::Person => (true, "stopped the run".to_owned()),
                    // Its question, in the row above, says who reached which.
                    StopReason::Cap { .. } => (false, "The run stopped at a limit".to_owned()),
                    StopReason::ProjectLimit(limit) => {
                        let title = limit.title();
                        let again = starts_again(limit);
                        (false, format!("{title}, so the run stopped. {again}"))
                    }
                    StopReason::ProviderLimit { .. } => {
                        (false, "The provider's limit was reached".to_owned())
                    }
                    StopReason::EngineFault { .. } => {
                        let failed = "Yunta failed and stopped the run";
                        let detail = self.fault.iter().map(|detail| format!(": {detail}"));
                        (
                            false,
                            detail.fold(failed.to_owned(), |said, more| said + &more),
                        )
                    }
                };
                (theirs, text, Some(Mark::Stopped))
            }
            EventBody::RunResumed {
                agent_profile_override,
                step,
                ..
            } => {
                let mut how = String::new();
                if let Some(agent_profile) = agent_profile_override {
                    how.push_str(&format!(" on {agent_profile}"));
                }
                let model = self.picked.take();
                let starts_on = || self.starts_on(step.as_ref()?);
                if let Some(model) = model.or_else(starts_on) {
                    how.push_str(&format!(" with {model}"));
                }
                let text = match by_person {
                    true => format!("resumed the run{how}"),
                    false => format!("The run went on{how}"),
                };
                (by_person, text, Some(Mark::Done))
            }
            EventBody::TaskLeftOut { task, .. } => {
                let work = self.work_around(task);
                let says =
                    work.map(|work| were_left_out(work.plan(), &work.undone_without(&task.task)));
                if let Some(says) = says {
                    self.came_of_an_answer(&says);
                }
                return;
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
                if self.came_of_an_answer(&granted(*cap, *amount, node, self.from.prices)) {
                    return;
                }
                let granted = format!("granted {}", raised(*cap, *amount, node, self.from.prices));
                (true, granted, Some(Mark::Done))
            }
            EventBody::AgentProfileRebound {
                agent_profile,
                config,
                versions,
                ..
            } => {
                let cli = KnownCli::lookup(config.provider.as_str());
                let version = versions.get(agent_profile).and_then(|its| its.own.as_ref());
                let model = version.map_or_else(|| rule_in_words(config, cli), ToString::to_string);
                let changed = format!("{agent_profile} goes on with {model}");
                if self.came_of_an_answer(&changed) {
                    return;
                }
                (false, changed, None)
            }
            EventBody::EngineFault { detail, .. } => {
                self.fault = Some(detail.clone());
                return;
            }
            EventBody::WorkerLost { .. } => {
                self.lost_worker = true;
                let lost = "The worker of this run was lost".to_owned();
                (false, lost, Some(Mark::Failed))
            }
            EventBody::WorkerLeased { .. } if self.lost_worker => {
                self.lost_worker = false;
                let went_on = "Another worker went on with the run".to_owned();
                (false, went_on, Some(Mark::Done))
            }
            EventBody::BranchRebound { new_branch, .. } => (
                false,
                format!("The branch of the run is {new_branch} from here"),
                None,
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
            match theirs {
                true => Tells::Person,
                false => Tells::ByItself,
            },
            theirs.then_some(actor.id.as_str()),
            |reads| ThreadEntryBody::Fact {
                text: if theirs {
                    format!("{} {text}", reads.opens(actor))
                } else {
                    text.clone()
                },
                mark,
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
        let delivery: Option<DeliveryView> = self
            .judged
            .last()
            .map(|judged| delivery_of(&judged.commit, &judged.results));
        let body = ThreadEntryBody::Outcome {
            headline: capital(self.state.word()),
            delivery,
            took_ms: u64::try_from(took).unwrap_or_default(),
            decisions_by_reader: 0,
            branch: self.state.bound_branch.clone(),
            pull_request: None,
            receipt: self.state.receipt.clone(),
            cost: None,
        };
        let place = (Place { seq, order: 3 }, "outcome".to_owned(), at);
        self.rows
            .push(Row::new(place, Tells::Apart, [], |_| body.clone()));
    }

    fn checks(&self, judgment: Option<&Judgment>) -> Vec<Row> {
        let promised = self.promised();
        let tells = |target: &VisitTarget, visits: &[StepVisit]| {
            Tells::Visit(VisitTold {
                target: target.clone(),
                reviewer: None,
                reason: visits.last().and_then(|visit| visit.reason.clone()),
            })
        };
        let mut rows: Vec<Row> = self
            .judged
            .iter()
            .map(|judged| {
                let id = format!("checks:{}:{}", judged.point, judged.visit);
                let target = VisitTarget::checks_at(&judged.point);
                let visits = self.state.visits.of(&target);
                let visits = visits.get(..judged.visit).unwrap_or(visits);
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
                let checks = judged.results.iter();
                let nodes = checks.filter_map(|check| step_of_check(&check.name));
                let body = ThreadEntryBody::Checks {
                    commit: judged.commit.clone(),
                    nodes: nodes.collect(),
                    label: words::checks_label(&judged.results),
                    state: if counts.passed {
                        ChecksState::Passed
                    } else if self.asks_about_the_checks(judged) {
                        ChecksState::Asking
                    } else {
                        ChecksState::Failed
                    },
                    passed: counts.passed_checks,
                    failed: counts.failed_checks,
                    visit: u32::try_from(judged.visit).unwrap_or(u32::MAX),
                    failures,
                    sign: VisitsSign::of(&target, visits),
                    inside: Vec::new(),
                    over: false,
                };
                let place = (judged.place, id, judged.at);
                Row::new(place, tells(&target, visits), [], |_| body.clone())
            })
            .collect();
        rows.extend(judgment.and_then(|judgment| {
            let target = VisitTarget::checks_at(&judgment.point);
            let visits = judgment.visits.of(&target);
            let now = visits.last()?;
            let mut before = self.judged.iter();
            let before = before.rfind(|judged| judged.point == judgment.point);
            let body = ThreadEntryBody::Checks {
                commit: judgment.commit.clone(),
                nodes: judgment.checks.iter().cloned().collect(),
                label: before.map_or_else(
                    || "Checks".to_owned(),
                    |judged| words::checks_label(&judged.results),
                ),
                state: ChecksState::Running,
                passed: 0,
                failed: 0,
                visit: now.number,
                failures: Vec::new(),
                sign: VisitsSign::of(&target, visits),
                inside: Vec::new(),
                over: false,
            };
            let id = format!("checks:{}:{}", judgment.point, now.number);
            let place = Place {
                seq: self.state.last_seq,
                order: 1,
            };
            let place = (place, id, now.started.at);
            Some(Row::new(place, tells(&target, visits), [], |_| {
                body.clone()
            }))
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
        let place = (Place { seq, order: 1 }, "changes".to_owned(), at);
        Some(Row::new(place, Tells::Apart, [], |_| body.clone()))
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
        let person = [actor.id.as_str()];
        Some(Row::new(place, Tells::Apart, person, |reads| {
            ThreadEntryBody::Request {
                text: text.clone(),
                by: reads.name(actor),
                follows: self.state.follows.clone(),
            }
        }))
    }

    fn progress<'b>(
        &'b self,
        plans: &'b BTreeMap<NodePath, PlansWritten>,
        steps: &'b BTreeMap<NodePath, PlanStepsNow>,
    ) -> Progress<'b> {
        Progress {
            state: &self.state,
            plan: self.from.plan,
            calls: &self.calls,
            plans,
            steps,
            red_checks: None,
        }
    }

    /// Reads where every step of the plans that somebody builds stands, now that the log is all
    /// heard. What it leaves is of the plan each node builds now.
    fn reads_the_steps(&mut self) -> BTreeMap<NodePath, PlanStepsNow> {
        let mut now = BTreeMap::new();
        let mut plans = std::mem::take(&mut self.plans);
        for (at, plan) in plans.iter_mut().enumerate() {
            let Ok(accepted) = Seq::new(plan.seq) else {
                continue;
            };
            let events = self.from.events;
            for (nth, building) in plan.buildings.iter_mut().enumerate() {
                let steps =
                    building.stands_as_logged(&plan.document, accepted, events, |decision| {
                        self.left_out_by(decision)
                    });
                let current = self.building.get(&building.node);
                if current.is_some_and(|it| it.plan == at && it.building == nth) {
                    now.insert(building.node.clone(), steps);
                }
            }
        }
        self.plans = plans;
        now
    }

    fn left_out_by(&self, decision: &DecisionId) -> Option<LeftOut> {
        let mut asked = self.asked.iter();
        let answer = asked
            .find(|asked| asked.decision == *decision)?
            .answer
            .as_ref()?;
        let words = answer.text.as_ref().and_then(|text| self.from.text(text));
        Some(LeftOut {
            by: answer.actor.clone(),
            words: words.map(|words| self.from.clean(&words)),
        })
    }

    /// What the run knows of `plan` where `building` builds it, or before anybody does.
    fn plan_entry(
        &self,
        progress: &Progress<'_>,
        at: usize,
        plan: &Written,
        building: Option<usize>,
        beside: &Beside,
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
                let outcome = self.outcome_of(building, gate.as_ref(), beside);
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
            beside: beside.of_entry(at, building),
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
            let mut last = steps.filter_map(|step| building.tasks.get(&step.id)?.sessions.last());
            last.find_map(|session| self.workers.get(session).map(Worker::to_string))
        });
        let will_start = || {
            let defaults = &self.workflow_of(builder)?.workflow.defaults;
            let seats = seat_views(builder, self.node(builder)?, defaults, &self.state);
            let first = seats.into_iter().next()?;
            Some(format!("{} · {}", first.role, first.model))
        };
        let ahead = Ahead {
            builder: at_work.or_else(will_start),
            at_once: self.at_once(builder, &plan.document),
            then,
            asks,
        };
        (ahead, gate)
    }

    /// What saying yes at `gate` means, while it is open and a step waits for the plan it shows. A
    /// step that started since the plan was written goes by it already, whatever is answered here.
    fn to_approve(&self, progress: &Progress<'_>, gate: &Asked) -> Option<ToApprove> {
        self.state.open_decisions.get(&gate.decision)?;
        let plan = self.plans.get(gate.plan()?)?;
        let step = progress.goes_by(&plan.node)?;
        let started = self.state.nodes.get(&step);
        let started = started.and_then(|step| step.last_started_seq);
        if started.is_some_and(|started| started > plan.seq) {
            return None;
        }
        let project_base = (self.from.project_base)();
        let asks = progress.once_built(&step, project_base.as_deref()).asks;
        let workflow = &self.workflow_of(&step)?.workflow;
        let leeway = Leeway::of(&self.state, workflow, &step.leaf(), None, &[]);
        let yes = gate.menu.iter().filter(|option| option.says_yes());
        let yes = yes.map(|option| option.id.clone()).collect();
        let telling = Telling {
            proofs: plan.proofs.as_ref(),
            existing_tests: plan.existing_tests.as_ref(),
            ..Telling::alone(&plan.document)
        };
        let asks = asks.as_ref().map(|(_, asks)| asks);
        let added = self.gate_node(&gate.node).and_then(GateNode::says);
        Some(ToApprove {
            approval: PlanApproval {
                added: added.map(str::to_owned),
                ..telling.approval(&leeway, asks, yes)
            },
            leeway,
        })
    }

    /// How many steps of `plan` that `builder` builds at the same time.
    fn at_once(&self, builder: &NodePath, plan: &PlanDocument) -> Option<NonZeroUsize> {
        let NodeKind::Tasks(tasks) = &self.node(builder)?.kind else {
            return None;
        };
        Some(match &tasks.plan {
            // One agent, in the session that wrote it.
            TaskPlanSource::SelfPlan if !plan.has_a_stop() => NonZeroUsize::MIN,
            _ => max_parallel(tasks, &self.state.config.limits),
        })
    }

    /// `gate` is the one that asks a person about what `building` leaves.
    fn outcome_of(&self, building: &Building, gate: Option<&NodePath>, beside: &Beside) -> Outcome {
        let ended = self.state.status.is_final();
        let over = ended && building.built.is_none();
        let own = building.sessions();
        let asked = building.built.and_then(|built| {
            // A step can also stop at its gate for a check that failed, and that is another question.
            let mut asked = self.asked.iter().filter(|it| it.kind == DecisionKind::Gate);
            let asked = asked.find(|it| it.place.seq > built.seq && Some(&it.node) == gate)?;
            Some((asked.moment, asked.answer.is_some()))
        });
        let files = (building.built.is_some() || over).then(|| {
            let changes = (self.from.changes)(&self.state);
            let changes = changes.map(|files| files.len());
            // The commits go with the branch, and what the run kept stays.
            changes.or(beside.files_kept)
        });
        let sessions = self.sessions.iter();
        let sessions =
            sessions.filter(|(id, opened)| opened.seq >= building.since || own.contains(*id));
        Outcome {
            asked,
            over,
            sessions: sessions.map(|(id, _)| id.clone()).collect(),
            files: files.flatten(),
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
        let steps = self.priced(|id, _| is_of_steps(id));
        let after = self
            .priced(|id, opened| !is_of_steps(id) && (building.since..until).contains(&opened.seq));
        let cost = steps.zip(after);
        let cost = cost.filter(|(steps, after)| !steps.plus(*after).is_zero());
        Some(forecast::Built {
            said: Said::by(&plan.document, self.at_once(&building.node, &plan.document)),
            took: building.at_work()?,
            after: end.work_since(building.ended()?),
            cost: cost.map(|(steps, after)| WorkCost {
                steps: steps.cost,
                after: after.cost,
            }),
        })
    }

    /// Everything the run came to, in the order in which it first did.
    fn visits(&self, judgment: Option<&Judgment>) -> Vec<Visited> {
        let state = &self.state;
        let visits = judgment.map_or(&state.visits, |judgment| &judgment.visits);
        let mut visited: Vec<(&VisitTarget, &[StepVisit])> = visits.iter().collect();
        visited.sort_by_key(|(_, visits)| visits.first().map(|first| first.started.seq));
        let visited = visited.into_iter().map(|(target, visits)| {
            let now = match target {
                VisitTarget::Step { node } => standing_by_log(state, node).mark(),
                VisitTarget::Task { .. } => {
                    let asked = state.visits.waits_for(target);
                    let asked = asked.and_then(|decision| state.open_decisions.get(decision));
                    asked.map_or(Mark::Running, |open| open.kind.mark())
                }
                VisitTarget::Check { .. } | VisitTarget::Checks { .. } => Mark::Running,
            };
            let line = |visit: &StepVisit| VisitLine {
                number: visit.number,
                mark: visit.end.as_ref().map_or(now, |end| end.how.mark()),
                went: visit.went(target, now).to_string(),
                more: (visit.more().iter())
                    .map(|more| self.from.clean(more))
                    .collect(),
                started: visit.started,
                ended: visit.end.as_ref().map(|end| end.at),
            };
            Visited {
                target: target.clone(),
                sign: VisitsSign::of(target, visits),
                visits: visits.iter().map(line).collect(),
            }
        });
        visited.collect()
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
            let question = self.question_about(at, work);
            let place = (work.place, work.id(), work.at);
            let tells = Tells::Visit(work.told(&self.state));
            let mut row = Row::new(place, tells, work.people(), |reads| {
                let findings = &clean_findings;
                work.entry(&self.state, findings, question, self.from, reads)
            });
            row.is_over = work.gave_way(&self.state);
            rows.push(row);
        }
        let steps = self.reads_the_steps();
        self.reads_the_tests();
        let plans = BTreeMap::new();
        let progress = self.progress(&plans, &steps);
        let beside = self.beside(|builder| progress.is_to_be_reviewed(builder));
        let mut plan_entries = Vec::new();
        for (at_plan, plan) in self.plans.iter().enumerate() {
            let places = plan.places();
            if places.is_empty() {
                plan_entries.push(self.plan_entry(&progress, at_plan, plan, None, &beside));
            }
            for (id, place, at, building) in places {
                rows.push(Row::of_plan((place, id, at), plan_entries.len()));
                plan_entries.push(self.plan_entry(&progress, at_plan, plan, building, &beside));
            }
        }
        let differs = beside.caution();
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
            let waiting = open.and_then(|open| {
                let gate = self.gate_node(&open.node)?;
                yunta_domain::outline::pull_request_wait(&self.state, open, gate)
            });
            let people = asked
                .answer
                .iter()
                .map(|answer| answer.actor.id.as_str())
                .chain(plan.into_iter().flat_map(Written::people));
            let id = format!("decision:{}", asked.decision);
            let place = (asked.place, id, asked.at);
            rows.push(Row::new(place, Tells::Person, people, |reads| {
                asked.entry(
                    &self.state,
                    plan,
                    &notes,
                    (takes.as_deref(), differs.as_ref(), waiting.as_deref()),
                    self.from,
                    reads,
                )
            }));
        }
        let judgment = Judgment::under_way(&self.state, self.from.plan, &self.calls);
        rows.extend(self.checks(judgment.as_ref()));
        rows.extend(self.changes());
        rows.sort_by_key(|row| row.place);
        let rows = put_inside(rows);
        let visits = self.visits(judgment.as_ref());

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
        let to_approve = self.asked.iter().filter_map(|asked| {
            let to_approve = self.to_approve(&progress, asked)?;
            Some((asked.decision.clone(), to_approve))
        });
        let to_approve = to_approve.collect();
        let about_the_change = self.asked.iter().filter(|asked| asked.shows_changes());
        let asks_about_the_change = about_the_change.map(|asked| asked.decision.clone());
        let asks_about_the_change = asks_about_the_change.collect();
        let forecast = (!self.plans.is_empty()).then(self.from.forecast).flatten();
        Told {
            prices: self.from.prices,
            plan: self.from.plan.clone(),
            calls: self.calls,
            plans,
            steps,
            red_checks,
            noted_by: self.noted_by,
            started: self.started.map(|(at, _)| at),
            opened_pull_request: self.pull_request.is_some(),
            time: self.time,
            rows,
            written: self.plans,
            plan_entries,
            shows,
            to_approve,
            forecast,
            beside,
            visits,
            answered: self.answered,
            open,
            asks_about_the_change,
            at_work,
            state: self.state,
        }
    }
}
