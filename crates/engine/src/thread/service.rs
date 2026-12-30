//! What the engine reads for a thread, and what it keeps of it.
//!
//! Several screens show the same run at once and each asks again on every event, so the thread
//! is built once for each revision of the log and every other reader takes it from memory. What a
//! reader adds is one light pass over rows already worded. The parts that can change while the
//! log does not, such as the pull request of a run that ended, are read in that pass and never
//! kept.
//!
//! What a plan takes is told by the runs before it that built one. The log of a run that ended is
//! closed, so what it says of its building is read once and kept while the daemon lives. Twenty long
//! logs take more than a second and nobody waits for them: a plan goes with the guess of its author
//! until [`Engine::learn_from_earlier_runs`] read them, and whoever follows the run reads it again.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::task::JoinHandle;
use yunta_domain::check::CheckedWorkflow;
use yunta_domain::event::{EventBody, RunStatus};
use yunta_domain::fold::{OpenDecision, RunState};
use yunta_domain::id::{DecisionId, Digest, RunId, SessionId, Timestamp};
use yunta_domain::outline::Stage;
use yunta_domain::plan::card::{DiffersRow, NotInThePlan, PlanCard, PlanPanes};
use yunta_domain::plan::difference::ChangedTest;
use yunta_domain::plan::forecast::{self, Built, Forecast};
use yunta_domain::spend::Prices;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunVoiceParams;
use yunta_protocol::thread::{ChangedFile, RunThread};
use yunta_store::backend::ControlStore;
use yunta_store::traits::{EventStore, StoreError};

use super::{what_building_took, Around, ReaderNow, Sources, ToApprove, Told};
use crate::engine::{store_error_to_protocol, Engine};
use crate::follow::NextStart;
use crate::working_time::WorkingTime;

/// Threads kept at once: the runs a team has on its screens, each a few hundred kilobytes at
/// most.
const KEPT_THREADS: usize = 32;

/// The last messages of an agent read to find the last thing it said: a turn ends with its
/// answer, so what follows the words is at most a few tool calls.
const LAST_MESSAGES: usize = 20;

/// The event that says which run a run follows is the second one, written with the one that
/// creates it.
const FIRST_EVENTS: usize = 2;

/// The default is a stranger on this machine, who can only read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReader {
    pub actor: String,
    /// Every name their acts carry in the log.
    pub names: BTreeSet<String>,
    /// The groups a gate may want its approver to be in.
    pub groups: Vec<String>,
    /// Whether they are on another machine.
    pub remote: bool,
    /// Whether the organization lets them see what things cost.
    pub prices: Prices,
    /// A decision, before what its gate says of who approves.
    pub may_answer: bool,
    /// An agent of the run.
    pub may_message: bool,
    /// A run like this one.
    pub may_start: bool,
}

/// The thread of a run up to one event of its log.
struct Kept {
    /// Absent once it has to be told again though its log did not grow.
    upto: Option<u64>,
    told: Arc<Told>,
    said: LastWords,
}

/// The last thing each agent said, by its session and the event that closed it. A closed session
/// says no more, so the next revision of the thread does not read it again.
type LastWords = BTreeMap<(SessionId, u64), Option<String>>;

/// The thread of one run, locked while it is built so that screens that ask together build it
/// once.
type Slot = Arc<Mutex<Option<Kept>>>;

/// The thread of a run for the readers it tells the same to: one on another machine reads less,
/// and one who may not see prices reads no dollars.
#[derive(Clone, PartialEq, Eq)]
struct ThreadOf {
    run: RunId,
    remote: bool,
    prices: Prices,
}

impl ThreadOf {
    fn read_by(run: &RunId, reader: &RunReader) -> Self {
        Self {
            run: run.clone(),
            remote: reader.remote,
            prices: reader.prices,
        }
    }
}

/// The runs before one that has a plan, while nobody read the log of some of them.
struct Unread {
    /// The last one to end first.
    earlier: Vec<RunId>,
    /// What its plan goes with meanwhile.
    told: Option<Forecast>,
}

#[derive(Default)]
pub(crate) struct KeptThreads {
    /// The last one read first.
    slots: Mutex<VecDeque<(ThreadOf, Slot)>>,
    /// What a run follows never changes, so it is read once for each run.
    follows: Mutex<BTreeMap<RunId, Option<RunId>>>,
    /// What building its plan took each run that ended. The ones that say nothing are here too, so
    /// nobody reads their log again.
    built: Mutex<BTreeMap<RunId, Option<Built>>>,
    /// What a run waits to hear from the ones before it, by that run.
    unread: Mutex<BTreeMap<RunId, Unread>>,
    #[cfg(test)]
    store_reads: std::sync::atomic::AtomicUsize,
}

impl KeptThreads {
    fn slot(&self, thread: ThreadOf) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let known = slots
            .iter()
            .position(|(of, _)| *of == thread)
            .and_then(|at| slots.remove(at));
        let slot = known.map_or_else(Slot::default, |(_, slot)| slot);
        slots.push_front((thread, Arc::clone(&slot)));
        slots.truncate(KEPT_THREADS);
        slot
    }

    /// The next reader of `run` has it told again, with what its agents said already at hand.
    fn tell_again(&self, run: &RunId) {
        let slots: Vec<Slot> = {
            let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            let of_run = slots.iter().filter(|(of, _)| of.run == *run);
            of_run.map(|(_, slot)| Arc::clone(slot)).collect()
        };
        // Whoever is telling it now ends first, and what they tell is not the last word either.
        for slot in slots {
            let mut kept = slot.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(kept) = kept.as_mut() {
                kept.upto = None;
            }
        }
    }

    pub(crate) fn forget(&self, run: &RunId) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.retain(|(of, _)| of.run != *run);
        let mut unread = self.unread.lock().unwrap_or_else(PoisonError::into_inner);
        unread.remove(run);
        let mut follows = self.follows.lock().unwrap_or_else(PoisonError::into_inner);
        follows.remove(run);
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        built.remove(run);
    }
}

impl Engine {
    /// The run as `reader` reads it from top to bottom. A run that ended asks its forge what
    /// became of its pull request, and nobody waits for that: the answer reaches whoever follows
    /// the run, who then reads it again.
    pub fn run_thread(
        self: &Arc<Self>,
        run: &RunId,
        reader: &RunReader,
    ) -> Result<RunThread, ProtocolError> {
        self.thread_at_its_stage(run, reader)
            .map(|(thread, _, _)| thread)
    }

    /// The thread, the stage its moment is of, and how the time of the run went.
    pub(crate) fn thread_at_its_stage(
        self: &Arc<Self>,
        run: &RunId,
        reader: &RunReader,
    ) -> Result<(RunThread, Stage, WorkingTime), ProtocolError> {
        let under_way = self.budgets.under_way(run);
        let told = self.told(ThreadOf::read_by(run, reader))?;
        let state = told.state();
        let answers = self.answers_of(run, state, reader);
        let messages = if reader.may_message {
            self.sessions_taking_messages(run, state)
        } else {
            BTreeSet::new()
        };
        let now = ReaderNow {
            names: &reader.names,
            now: self.now(),
            zone: &self.time_zone(),
            live: &under_way.still_open_in(state),
            organization: self.limit_for_any_run(),
            answers: &answers,
            messages: &messages,
            may_message: reader.may_message,
            may_start: reader.may_start,
        };
        let (thread, stage) = told.to(run, &now, self.around(run, &told)?);
        self.learn_from_earlier_runs(run);
        Ok((thread, stage, told.time().clone()))
    }

    /// The plan `document` holds as `reader` sees it in the thread of `run`. `None` when the thread
    /// cannot be told, or has no such plan.
    pub(crate) fn plan_as_read(
        &self,
        run: &RunId,
        document: &Digest,
        reader: &RunReader,
        in_base: &dyn Fn(&str) -> bool,
    ) -> Option<(PlanCard, PlanPanes)> {
        self.sees(run, reader, |told, now| {
            told.plan_as_read(document, now, in_base)
        })
    }

    /// The card of the plan in `document` for whoever answers `decision`, as `reader` sees it in the
    /// thread of `run`. `None` when the thread cannot be told, or does not show the plan.
    pub(crate) fn card_at(
        &self,
        run: &RunId,
        decision: &DecisionId,
        document: &Digest,
        reader: &RunReader,
    ) -> Option<PlanCard> {
        self.sees(run, reader, |told, now| {
            told.card_at(decision, document, now)
        })
    }

    /// What saying yes to the plan `decision` shows means. `None` when it asks about no plan, or no
    /// step waits to go by it.
    pub(crate) fn to_approve(
        &self,
        run: &RunId,
        decision: &DecisionId,
        remote: bool,
    ) -> Result<Option<ToApprove>, ProtocolError> {
        let told = self.told(ThreadOf {
            run: run.clone(),
            remote,
            prices: self.prices(),
        })?;
        Ok(told.to_approve(decision).cloned())
    }

    /// The thread of `run` as anybody reads it, for what the run itself does with it.
    fn told_to_anybody(&self, run: &RunId) -> Result<Arc<Told>, ProtocolError> {
        self.told(ThreadOf {
            run: run.clone(),
            remote: false,
            prices: self.prices(),
        })
    }

    /// The tests that were there before `run` and are not as it found them, which a review answers
    /// for. None while no plan of the run is built.
    pub(crate) fn changed_tests(&self, run: &RunId) -> Result<Vec<ChangedTest>, ProtocolError> {
        Ok(self.told_to_anybody(run)?.changed_tests().to_vec())
    }

    /// What to look at before the change that `decision` asks about leaves the branch.
    pub(crate) fn caution_at(&self, run: &RunId, decision: &DecisionId) -> Option<NotInThePlan> {
        self.told_to_anybody(run).ok()?.caution_at(decision)
    }

    /// The files no plan of `run` names, each with who changed it and why, for whoever reads the
    /// change where the run is not.
    pub(crate) fn not_in_the_plan(&self, run: &RunId) -> Vec<DiffersRow> {
        let nobody = RunReader {
            prices: self.prices(),
            ..RunReader::default()
        };
        let rows = self.sees(run, &nobody, |told, now| Some(told.not_in_the_plan(now)));
        rows.unwrap_or_default()
    }

    /// The open questions of `run` that wait for `reader`. A plan says of each of its steps whether
    /// its reader is who must answer, so whoever tells one asks this first.
    fn answers_of(
        &self,
        run: &RunId,
        state: &RunState,
        reader: &RunReader,
    ) -> BTreeSet<DecisionId> {
        let RunReader { actor, groups, .. } = reader;
        let waits_for_them = |open: &&OpenDecision| {
            reader.may_answer
                && self
                    .verify_open_decision_gate_approvers(run, open, actor, groups)
                    .is_ok()
        };
        let open = state.open_decisions.values().filter(waits_for_them);
        open.map(|open| open.decision.clone()).collect()
    }

    /// Hands `read` the thread of `run` and what `reader` sees now, with nothing else they may do
    /// there.
    fn sees<T>(
        &self,
        run: &RunId,
        reader: &RunReader,
        read: impl FnOnce(&Told, &ReaderNow<'_>) -> Option<T>,
    ) -> Option<T> {
        let under_way = self.budgets.under_way(run);
        let told = self.told(ThreadOf::read_by(run, reader)).ok()?;
        let now = ReaderNow {
            names: &reader.names,
            now: self.now(),
            zone: &self.time_zone(),
            live: &under_way.still_open_in(told.state()),
            organization: self.limit_for_any_run(),
            answers: &self.answers_of(run, told.state(), reader),
            messages: &BTreeSet::new(),
            may_message: false,
            may_start: false,
        };
        read(&told, &now)
    }

    fn told(&self, thread: ThreadOf) -> Result<Arc<Told>, ProtocolError> {
        let run = &thread.run;
        let last = self
            .reads(|store| store.last_seq_for_run(run))?
            .ok_or_else(|| ProtocolError::not_found("run", run.as_str()))?
            .get();
        let slot = self.threads.slot(thread.clone());
        let mut kept = slot.lock().unwrap_or_else(PoisonError::into_inner);
        // Another reader may have built it from a longer log meanwhile.
        if let Some(kept) = kept.as_ref().filter(|kept| kept.upto >= Some(last)) {
            return Ok(Arc::clone(&kept.told));
        }
        let said = kept.take().map(|kept| kept.said).unwrap_or_default();
        let built = self.tell(&thread, said)?;
        let told = Arc::clone(&built.told);
        *kept = Some(built);
        Ok(told)
    }

    /// Reads the store for a thread. Every read of it goes through here, so that a test can hold
    /// how many one thread takes.
    fn reads<T>(
        &self,
        read: impl FnOnce(&ControlStore) -> Result<T, StoreError>,
    ) -> Result<T, ProtocolError> {
        #[cfg(test)]
        self.threads
            .store_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        read(&self.store_arc()).map_err(store_error_to_protocol)
    }

    /// Reads the log of the run once and tells it. `said` is what the closed sessions said last,
    /// as the revision before knew it.
    fn tell(&self, thread: &ThreadOf, said: LastWords) -> Result<Kept, ProtocolError> {
        let ThreadOf {
            run,
            remote,
            prices,
        } = thread;
        let mut events = self.reads(|store| store.events_for_run(run))?;
        let Some(upto) = events.last().map(|last| last.seq.get()) else {
            return Err(ProtocolError::not_found("run", run.as_str()));
        };
        let plan = self.checked_workflow_for_run(run).ok_or_else(|| {
            ProtocolError::refused(
                "run_workflow_gone",
                "the workflow this run started with can no longer be read",
            )
            .with_fix("Run `yunta status <run>` to inspect the run.")
        })?;
        let request = self.request_of(run, &events);
        if *remote {
            for event in &mut events {
                event.body.redact_launch_for_remote();
            }
        }
        let closed: BTreeMap<SessionId, u64> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::SessionClosed { session, .. } => {
                    Some((session.clone(), event.seq.get()))
                }
                _ => None,
            })
            .collect();
        let said = RefCell::new(said);
        let redactor = OnceCell::new();
        let redact = |text: &str| redactor.get_or_init(|| self.active_redactor()).redact(text);
        let told = Told::from(&Sources {
            events: &events,
            request: request.as_deref(),
            plan: &plan,
            called: &|state, call| {
                let frame = state.active_calls.get(call)?;
                self.checked_workflow_for_call_in(run, &events, state, call, frame)
            },
            read: &|digest| self.recent_blob(digest),
            last_words: &|session| match closed.get(session) {
                Some(closed) => said
                    .borrow_mut()
                    .entry((session.clone(), *closed))
                    .or_insert_with(|| self.last_words(run, session))
                    .clone(),
                None => self.last_words(run, session),
            },
            changes: &|state| {
                let files = self.run_diff(run, state, &events).ok()?;
                let counted = files.iter().map(|file| ChangedFile {
                    path: file.path.clone(),
                    previous_path: file.previous_path.clone(),
                    added: file.added,
                    removed: file.removed,
                });
                Some(counted.collect())
            },
            redact: &redact,
            forecast: &|| self.how_plans_go(run, &plan),
            project_base: &|| self.project_base(),
            found: &|state| self.found_by(run, state),
            text_found: &|state, path| self.text_found_by(run, state, path),
            remote: *remote,
            prices: *prices,
        });
        Ok(Kept {
            upto: Some(upto),
            told: Arc::new(told),
            said: said.into_inner(),
        })
    }

    /// How the plans of the workflow of `run`, which is `plan`, go in this project, by the runs
    /// whose log somebody read. `None` while too few of them built one.
    fn how_plans_go(&self, run: &RunId, plan: &CheckedWorkflow) -> Option<Forecast> {
        if !plan.builds_a_plan() {
            return None;
        }
        let earlier = self.finished_like(run).ok()?;
        let mut is_all = true;
        let told = {
            let built = self.threads.built.lock();
            let built = built.unwrap_or_else(PoisonError::into_inner);
            forecast_by(&earlier, |run| {
                let known = built.get(run);
                is_all &= known.is_some();
                known.copied().flatten()
            })
        };
        let mut unread = (self.threads.unread.lock()).unwrap_or_else(PoisonError::into_inner);
        if is_all {
            unread.remove(run);
        } else {
            unread.insert(run.clone(), Unread { earlier, told });
        }
        told
    }

    /// Reads the logs that say how long the plan of `run` takes and what it costs, when somebody
    /// read that plan without them. The reader does not wait for the work it returns. Whoever
    /// follows the run hears when they say something else than what the plan went with.
    pub fn learn_from_earlier_runs(self: &Arc<Self>, run: &RunId) -> Option<JoinHandle<()>> {
        let mut unread = (self.threads.unread.lock()).unwrap_or_else(PoisonError::into_inner);
        let Unread { earlier, told } = unread.remove(run)?;
        let (engine, run) = (Arc::clone(self), run.clone());
        Some(tokio::task::spawn_blocking(move || {
            let learnt = forecast_by(&earlier, |run| engine.what_building_took(run));
            if learnt != told {
                engine.threads.tell_again(&run);
                engine.emit_run_event(&run);
            }
        }))
    }

    fn what_building_took(&self, run: &RunId) -> Option<Built> {
        let built = || {
            let built = self.threads.built.lock();
            built.unwrap_or_else(PoisonError::into_inner)
        };
        if let Some(known) = built().get(run) {
            return *known;
        }
        let events = self.reads(|store| store.events_for_run(run)).ok()?;
        let took = self.checked_workflow_for_run(run).and_then(|plan| {
            what_building_took(&Sources {
                events: &events,
                request: None,
                plan: &plan,
                called: &|state, call| {
                    let frame = state.active_calls.get(call)?;
                    self.checked_workflow_for_call_in(run, &events, state, call, frame)
                },
                read: &|digest| self.recent_blob(digest),
                last_words: &|_| None,
                changes: &|_| None,
                redact: &str::to_owned,
                forecast: &|| None,
                project_base: &|| None,
                found: &|_| None,
                text_found: &|_, _| None,
                remote: false,
                prices: Prices::Shown,
            })
        });
        built().insert(run.clone(), took);
        took
    }

    /// The finished runs of the workflow of `run` in its project, the last one to end first.
    pub(crate) fn finished_like(&self, run: &RunId) -> Result<Vec<RunId>, ProtocolError> {
        let runs = self.reads(|store| store.list_runs())?;
        let Some(this) = runs.iter().find(|summary| summary.run == *run) else {
            return Ok(Vec::new());
        };
        let alike = runs.iter().filter(|other| {
            other.run != *run
                && other.workflow == this.workflow
                && other.project == this.project
                && other.status == RunStatus::Finished
        });
        let mut alike: Vec<_> = alike.collect();
        alike.sort_by_key(|other| std::cmp::Reverse(other.updated_at));
        Ok(alike.into_iter().map(|other| other.run.clone()).collect())
    }

    fn last_words(&self, run: &RunId, session: &SessionId) -> Option<String> {
        let last = RunVoiceParams {
            run_id: run.clone(),
            session_id: session.clone(),
            before: None,
            limit: Some(LAST_MESSAGES),
        };
        let last = self.reads(|store| Ok(crate::voice::page(store, &last)));
        let said = |message: &yunta_protocol::views::VoiceMessage| {
            message.tool_call.is_none() && !message.text.trim().is_empty()
        };
        let mut messages = last.ok()?.ok()?.items.into_iter().rev();
        messages.find(said).map(|message| message.text)
    }

    fn around(self: &Arc<Self>, run: &RunId, told: &Told) -> Result<Around, ProtocolError> {
        let state = told.state();
        let followed_is_gone = match &state.follows {
            Some(follows) => self
                .reads(|store| store.get_run_status(follows.run.as_str()))?
                .is_none(),
            None => false,
        };
        let read = match state.status.is_final() && told.opened_pull_request() {
            true => Some(self.get_run(run)?),
            false => None,
        };
        if let Some(read) = &read {
            self.follow_pull_request(read);
        }
        let pull_request = read.and_then(|read| read.pull_request);
        Ok(Around {
            next: match state.status {
                RunStatus::Stopped | RunStatus::Finished => {
                    self.next_start(run, state, pull_request.as_ref())
                }
                RunStatus::Running | RunStatus::Waiting | RunStatus::Held | RunStatus::Closed => {
                    NextStart::default()
                }
            },
            pull_request,
            // Nobody follows a run that goes on.
            followed_by: match state.status {
                RunStatus::Running | RunStatus::Waiting | RunStatus::Held => Vec::new(),
                RunStatus::Stopped | RunStatus::Finished | RunStatus::Closed => {
                    self.runs_that_follow(run, told)?
                }
            },
            followed_is_gone,
        })
    }

    /// The runs that follow `run`, the first one first. A run follows only an earlier one of the
    /// same project and workflow, which leaves few to look at.
    fn runs_that_follow(
        &self,
        run: &RunId,
        told: &Told,
    ) -> Result<Vec<(RunId, Timestamp)>, ProtocolError> {
        let state = told.state();
        let mut later: Vec<_> = self
            .reads(|store| store.list_runs())?
            .into_iter()
            .filter(|other| {
                other.run != *run
                    && state.project.as_ref() == Some(&other.project)
                    && state.workflow.as_ref() == Some(&other.workflow)
                    && told
                        .started()
                        .is_none_or(|started| other.created_at >= started)
            })
            .collect();
        later.sort_by_key(|other| other.created_at);
        let mut following = Vec::new();
        for other in later {
            if self.run_followed_by(&other.run)?.as_ref() == Some(run) {
                following.push((other.run, other.created_at));
            }
        }
        Ok(following)
    }

    fn run_followed_by(&self, run: &RunId) -> Result<Option<RunId>, ProtocolError> {
        let known = |follows: &Mutex<BTreeMap<RunId, Option<RunId>>>| {
            let follows = follows.lock().unwrap_or_else(PoisonError::into_inner);
            follows.get(run).cloned()
        };
        if let Some(known) = known(&self.threads.follows) {
            return Ok(known);
        }
        let (first, _) =
            self.reads(|store| store.events_for_run_page(run, 0, Some(FIRST_EVENTS)))?;
        let followed = first.into_iter().find_map(|event| match event.body {
            EventBody::RunFollows { run, .. } => Some(run),
            _ => None,
        });
        let mut follows = self
            .threads
            .follows
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        follows.insert(run.clone(), followed.clone());
        Ok(followed)
    }
}

/// What the first of `earlier` that built a plan say of the next one.
fn forecast_by(earlier: &[RunId], took: impl FnMut(&RunId) -> Option<Built>) -> Option<Forecast> {
    let built = earlier.iter().filter_map(took);
    Forecast::of(&built.take(forecast::MOST).collect::<Vec<_>>())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicI64, Ordering};

    use yunta_domain::event::{Actor, DecisionKind, DecisionResolutionHow, RunOutcome, Surface};
    use yunta_domain::id::{NodePath, OptionId, StepId, TaskId};
    use yunta_domain::launch::SessionLaunch;
    use yunta_domain::plan::card::PlanBlockBody;
    use yunta_domain::plan::telling::Approval;
    use yunta_domain::plan::PlanDocument;
    use yunta_domain::spend::Spend;
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;
    use yunta_protocol::thread::ThreadEntryBody;
    use yunta_store::traits::BlobStore as _;

    use super::*;

    /// A working day of a busy run: this many visits of an agent, with this many turns each.
    const VISITS: u32 = 100;
    const TURNS: u32 = 98;

    /// The first moment of 2026, in milliseconds.
    const MORNING: i64 = 1_767_225_600_000;
    const MINUTE: i64 = 60_000;

    /// A question to wait at, so that no agent starts and the test writes the rest of the log.
    const LONG: &str = "version: 1
defaults: { role: builder, on_failure: { \"*\": ask } }
nodes:
  ready: { kind: gate, ask: always, message: Is it ready?, options: [{ id: yes, label: It is }] }
  look: { kind: agent, permissions: read, after: [ready], prompt: Look., outputs: { summary: text } }
";

    const BUILDS: &str = "version: 1
defaults: { role: builder, on_failure: { \"*\": ask } }
nodes:
  ready: { kind: gate, ask: always, message: Is it ready?, options: [{ id: yes, label: It is }] }
  plan: { kind: agent, permissions: read, after: [ready], prompt: Plan., outputs: { tasks: tasks } }
  go:
    kind: gate
    after: [plan]
    ask: always
    message: Build it like this?
    shows: [nodes.plan.tasks]
    options: [{ id: yes, label: Build it }]
  work: { kind: tasks, after: [go], plan: nodes.plan.tasks, prompt: Build one step. }
";

    /// A project with one workflow, and the clock of its engine.
    struct Here {
        engine: Arc<Engine>,
        now: Arc<AtomicI64>,
    }

    impl Here {
        fn with(root: &Path, workflow: &str) -> Self {
            let project = root.join("project");
            std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
            std::fs::write(
                project.join(".yunta/config.yaml"),
                "version: 1\nagent_profiles: { builder: { provider: claude, model: opus } }\n",
            )
            .unwrap();
            std::fs::write(project.join(".yunta/workflows/long.yaml"), workflow).unwrap();
            let now = Arc::new(AtomicI64::new(MORNING));
            let clock = Arc::clone(&now);
            let engine = Engine::open(
                project,
                root.join("person"),
                root.join("data"),
                Arc::new(InMemoryForge::new()),
                Arc::new(move || Timestamp::from_millis(clock.load(Ordering::Relaxed))),
                true,
                yunta_testkit::host::host_paths(root.join("home")),
            )
            .unwrap();
            engine.set_time_zone(jiff::tz::TimeZone::UTC);
            Self {
                engine: Arc::new(engine),
                now,
            }
        }

        async fn starts(&self) -> RunId {
            let start = RunRequest {
                workflow: "long".into(),
                ..RunRequest::default()
            };
            let run = self.engine.start_run(&start, person("ana")).await;
            run.unwrap().id
        }

        /// Writes `events` in the log of `run`, a minute after the last thing that happened.
        fn writes(&self, run: &RunId, events: Vec<(Actor, EventBody)>) {
            let now = self.now.fetch_add(MINUTE, Ordering::Relaxed) + MINUTE;
            let store = self.engine.store_arc();
            let written = store.append_next_batch(run, Timestamp::from_millis(now), events);
            written.unwrap().expect("the run goes on");
        }

        /// Writes how `run` went until its first step was at work, with a yes of Ben to its plan.
        fn builds(&self, run: &RunId, plan: &PlanDocument) {
            let by_engine = |body| (Actor::engine(), body);
            let (planned, go, work) = (step("plan"), step("go"), step("work"));
            let gate = |nth| DecisionId::from_parts(MORNING.unsigned_abs(), nth);
            let yes = |decision| EventBody::DecisionResolved {
                decision,
                option: OptionId::parse("yes").unwrap(),
                text: None,
                how: DecisionResolutionHow::Person,
                checked_revision: None,
                outside_plan: None,
            };
            let ready = self.engine.get_run(run).unwrap().decisions.remove(0).id;
            self.writes(run, vec![(person("ana"), yes(ready))]);
            let bytes = serde_json::to_vec(plan).unwrap();
            let document = self.engine.blobs().put(&bytes, u64::MAX).unwrap();
            let mut events = visit(&planned, 1, None);
            let accepted = EventBody::DocumentAccepted {
                node: planned.clone(),
                visit: 1,
                output: "tasks".parse().unwrap(),
                doc_kind: yunta_domain::document::DocumentKind::Tasks,
                digest: document,
                session: None,
                origin_seq: None,
            };
            events.insert(2, by_engine(accepted));
            self.writes(run, events);
            let opened = EventBody::DecisionOpened {
                decision: gate(1),
                decision_kind: DecisionKind::Gate,
                node: go,
                menu: Vec::new(),
                commit: None,
                expires_at: None,
                parked_session: None,
                discarded_auto: None,
                allowed_approvers: None,
                about: None,
            };
            self.writes(run, vec![by_engine(opened)]);
            self.writes(run, vec![(person("ben"), yes(gate(1)))]);
            let started = EventBody::TaskStarted {
                repair: None,
                isolated: false,
                binding_seq: None,
                node: work.clone(),
                task: plan.steps[0].id.clone(),
                visit: 1,
                base_commit: "a".repeat(40),
            };
            let mut events = visit(&work, 1, Some(&plan.steps[0].id));
            // Its agent is still there.
            events.truncate(events.len() - 2);
            events.insert(1, by_engine(started));
            self.writes(run, events);
        }

        /// Writes the end of a run [`Self::builds`] left at work.
        fn ends(&self, run: &RunId, plan: &PlanDocument) {
            let work = step("work");
            let events = [
                EventBody::TaskClosed {
                    node: work.clone(),
                    task: plan.steps[0].id.clone(),
                    passed: true,
                    commit: None,
                    plan_digest: None,
                    plan_origin: None,
                    spec_digest: None,
                    spec_origin: None,
                    closed_by: yunta_domain::event::TaskCloser::Engine,
                },
                EventBody::NodeFinished {
                    node: work,
                    visit: 1,
                    outputs: BTreeMap::new(),
                },
                EventBody::RunFinished {
                    outcome: RunOutcome::Delivered,
                    receipt: Digest::of_bytes(b"receipt"),
                },
            ];
            let events = events.map(|body| (Actor::engine(), body));
            self.writes(run, events.to_vec());
        }

        /// How often the store was read since the last time somebody asked.
        fn reads(&self) -> usize {
            self.engine.threads.store_reads.swap(0, Ordering::Relaxed)
        }

        /// The time of the plan of `run`, as `reader` reads it: `2 min, of about 5 min`.
        fn time_of_its_plan(&self, run: &RunId, reader: &RunReader) -> String {
            let thread = self.engine.run_thread(run, reader).unwrap();
            let mut entries = thread.entries.into_iter().rev();
            let card = entries.find_map(|entry| match entry.body {
                ThreadEntryBody::Plan { card, .. } => Some(card),
                _ => None,
            });
            let blocks = card.unwrap().blocks.into_iter();
            let mut facts = blocks.filter_map(|block| match block.body {
                PlanBlockBody::Facts { facts } => Some(facts),
                _ => None,
            });
            let time = facts.next().unwrap().remove(0);
            format!("{}, {}", time.value, time.small.unwrap_or_default())
        }
    }

    fn person(name: &str) -> Actor {
        Actor::person(name, Surface::Web)
    }

    fn step(name: &str) -> NodePath {
        NodePath::parse(name).unwrap()
    }

    fn one_step() -> PlanDocument {
        yunta_testkit::plans::parser()
    }

    /// What one visit of `node` leaves, with one agent that opens, works and closes.
    fn visit(node: &NodePath, nth: u32, task: Option<&TaskId>) -> Vec<(Actor, EventBody)> {
        let of_node = node.as_str().bytes().next().unwrap();
        let entropy = (u128::from(nth) << 8) | u128::from(of_node);
        let session = SessionId::from_parts(MORNING.unsigned_abs(), entropy);
        let step = StepId::derive(node, nth, task, yunta_domain::id::StepKind::Turn, 1);
        let mut events = vec![
            EventBody::NodeStarted {
                node: node.clone(),
                visit: nth,
                base_commit: "a".repeat(40),
                reads: Vec::new(),
                run_changed_digest: None,
            },
            EventBody::SessionOpened {
                session: session.clone(),
                task: task.cloned(),
                node: node.clone(),
                visit: nth,
                provider: yunta_domain::id::ProviderId::example(),
                model: "opus".to_owned(),
                resume_handle: None,
                model_name: None,
                cli: None,
                effort: None,
                review_role: None,
                agent_profile_name: None,
                goes_on_from: None,
                launch: SessionLaunch::example(),
            },
        ];
        for _ in 0..TURNS {
            events.push(EventBody::TurnStarted {
                allocation: None,
                session: session.clone(),
                step: step.clone(),
                carried_messages: Vec::new(),
            });
            events.push(EventBody::TurnFinished {
                session: session.clone(),
                spent: Spend::default(),
                stop_reason: "end_turn".to_owned(),
                metrics: None,
            });
        }
        events.push(EventBody::SessionClosed {
            session,
            reason: "done".to_owned(),
            hosts_used: Vec::new(),
            resume_handle: None,
        });
        events.push(EventBody::NodeFinished {
            node: node.clone(),
            visit: nth,
            outputs: BTreeMap::new(),
        });
        events
            .into_iter()
            .map(|body| (Actor::engine(), body))
            .collect()
    }

    /// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/voice.rs`
    #[tokio::test]
    async fn a_long_run_is_read_once_for_each_revision_and_each_agent_once_for_all() {
        let root = tempfile::TempDir::new().unwrap();
        let at = Here::with(root.path(), LONG);
        let (engine, run) = (Arc::clone(&at.engine), at.starts().await);
        let (store, look) = (engine.store_arc(), step("look"));
        for nth in 1..=VISITS {
            store
                .append_next_batch(
                    &run,
                    Timestamp::from_millis(MORNING),
                    visit(&look, nth, None),
                )
                .unwrap();
        }
        let long = store.last_seq_for_run(&run).unwrap().unwrap().get();
        assert!(long >= 20_000, "{long} events");

        at.reads();
        let read = || {
            let thread = engine.run_thread(&run, &RunReader::default()).unwrap();
            (thread, at.reads())
        };
        let agents = VISITS as usize;
        let (thread, first) = read();
        assert_eq!(thread.revision, long);
        assert!(thread.every_row().count() > agents);
        assert_eq!(
            first,
            2 + agents,
            "its length, its log, and the words of each agent"
        );

        let (again, second) = read();
        assert_eq!(again, thread);
        assert_eq!(second, 1, "nothing happened since");

        store
            .append_next_batch(
                &run,
                Timestamp::from_millis(MORNING),
                visit(&look, VISITS + 1, None),
            )
            .unwrap();
        let (moved, third) = read();
        assert_eq!(moved.every_row().count(), thread.every_row().count() + 1);
        assert_eq!(
            third, 3,
            "its length, its log, and the words of the agent that ended"
        );
    }

    /// Reached by: `crates/engine/src/thread.rs`, `crates/engine/src/working_time.rs`
    #[tokio::test]
    async fn the_card_of_a_plan_goes_on_with_the_clock_and_nobody_reads_the_store() {
        let root = tempfile::TempDir::new().unwrap();
        let at = Here::with(root.path(), BUILDS);
        let run = at.starts().await;
        at.builds(&run, &one_step());
        let nobody = RunReader::default();
        at.now.fetch_add(2 * MINUTE, Ordering::Relaxed);
        assert_eq!(at.time_of_its_plan(&run, &nobody), "2 min, of about 5 min");
        at.reads();

        at.now.fetch_add(2 * MINUTE, Ordering::Relaxed);
        assert_eq!(at.time_of_its_plan(&run, &nobody), "4 min, of about 5 min");
        assert_eq!(at.reads(), 1, "only how long its log is");

        at.ends(&run, &one_step());
        at.now.fetch_add(60 * MINUTE, Ordering::Relaxed);
        assert_eq!(
            at.time_of_its_plan(&run, &nobody),
            "5 min, planned about 5 min"
        );
    }

    /// Reached by: `crates/engine/src/thread.rs`
    #[tokio::test]
    async fn a_plan_knows_whether_its_reader_said_yes_to_it() {
        let root = tempfile::TempDir::new().unwrap();
        let at = Here::with(root.path(), BUILDS);
        let run = at.starts().await;
        at.builds(&run, &one_step());
        let as_read_by = |name: &str| {
            let reader = RunReader {
                actor: name.to_owned(),
                names: BTreeSet::from([name.to_owned()]),
                ..RunReader::default()
            };
            let approved = at.engine.sees(&run, &reader, |told, now| {
                let entry = told.plan_entries.last()?;
                told.of_plan(entry, now, |written, before, seen| {
                    written.told(entry, before, seen, |telling| telling.approved)
                })
            });
            approved.unwrap()
        };
        assert_eq!(as_read_by("ben"), Approval::Reader);
        assert_eq!(as_read_by("ana"), Approval::Another);
    }

    /// Reached by: `crates/engine/src/side_chat/gather.rs`
    #[tokio::test]
    async fn what_an_earlier_run_took_is_read_once_while_the_daemon_lives() {
        let root = tempfile::TempDir::new().unwrap();
        let at = Here::with(root.path(), BUILDS);
        for _ in 0..forecast::ENOUGH {
            let run = at.starts().await;
            at.builds(&run, &one_step());
            at.ends(&run, &one_step());
        }
        let (says, mut hears) = tokio::sync::mpsc::unbounded_channel();
        let sink = move |run: &RunId| drop(says.send(run.clone()));
        at.engine.set_run_event_sink(Arc::new(sink));
        let nobody = RunReader::default();
        let run = at.starts().await;
        at.builds(&run, &one_step());
        at.reads();
        while hears.try_recv().is_ok() {}
        let guess = at.time_of_its_plan(&run, &nobody);
        assert_eq!(guess, "1 min, of about 5 min", "nobody waits for a log");

        assert_eq!(hears.recv().await, Some(run.clone()), "and here it is");
        assert_eq!(
            at.reads(),
            3 + forecast::ENOUGH,
            "its length, its log and the list of runs, and then a log of each"
        );
        assert_eq!(at.time_of_its_plan(&run, &nobody), "1 min, of about 1 min");
        assert_eq!(at.reads(), 3, "its length, its log and the list");

        at.ends(&run, &one_step());
        at.time_of_its_plan(&run, &nobody);
        assert_eq!(
            at.reads(),
            4,
            "its length, its log, and the list of runs: for the ones like it and for who follows it"
        );
    }
}
