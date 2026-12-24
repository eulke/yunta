//! What the engine reads for a thread, and what it keeps of it.
//!
//! Several screens show the same run at once and each asks again on every event, so the thread
//! is built once for each revision of the log and every other reader takes it from memory. What a
//! reader adds is one light pass over rows already worded. The parts that can change while the
//! log does not, such as the pull request of a run that ended, are read in that pass and never
//! kept.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use yunta_domain::event::{EventBody, RunStatus};
use yunta_domain::fold::OpenDecision;
use yunta_domain::id::{RunId, SessionId};
use yunta_domain::outline::Stage;
use yunta_forge::port::PullRequestState;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunVoiceParams;
use yunta_protocol::thread::{ChangedFile, RunThread};
use yunta_protocol::views::PullRequestView;
use yunta_store::backend::ControlStore;
use yunta_store::traits::{EventStore, StoreError};

use super::{Around, NextStart, ReaderNow, Sources, Told};
use crate::engine::{store_error_to_protocol, Engine};
use crate::follow::whose_change_is_left;

/// Threads kept at once: the runs a team has on its screens, each a few hundred kilobytes at
/// most.
const KEPT_THREADS: usize = 32;

/// The last messages of an agent read to find the last thing it said: a turn ends with its
/// answer, so what follows the words is at most a few tool calls.
const LAST_MESSAGES: usize = 20;

/// The event that says which run a run follows is the second one, written with the one that
/// creates it.
const FIRST_EVENTS: usize = 2;

/// Whoever reads a run, by what the daemon lets them do in it. The default is a stranger on this
/// machine, who can only read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReader {
    /// The name they act under.
    pub actor: String,
    /// Every name their acts carry in the log.
    pub names: BTreeSet<String>,
    /// The groups a gate may want its approver to be in.
    pub groups: Vec<String>,
    /// Whether they are on another machine.
    pub remote: bool,
    /// Whether they may answer a decision, before what its gate says of who approves.
    pub answers: bool,
    /// Whether they may write to an agent of the run.
    pub messages: bool,
    /// Whether they may start a run like this one.
    pub starts: bool,
}

/// The thread of a run up to one event of its log.
struct Kept {
    /// The last event of the log it was built from.
    upto: u64,
    told: Arc<Told>,
    said: LastWords,
}

/// The last thing each agent said, by its session and the event that closed it. A closed session
/// says no more, so the next revision of the thread does not read it again.
type LastWords = BTreeMap<(SessionId, u64), Option<String>>;

/// The thread of one run, locked while it is built so that screens that ask together build it
/// once.
type Slot = Arc<Mutex<Option<Kept>>>;

/// The threads read lately, and which run each run follows.
#[derive(Default)]
pub(crate) struct KeptThreads {
    /// By run and by whether its readers are on another machine, the last one read first.
    slots: Mutex<VecDeque<((RunId, bool), Slot)>>,
    /// What a run follows never changes, so it is read once for each run.
    follows: Mutex<BTreeMap<RunId, Option<RunId>>>,
    #[cfg(test)]
    store_reads: std::sync::atomic::AtomicUsize,
}

impl KeptThreads {
    fn slot(&self, run: &RunId, remote: bool) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let known = slots
            .iter()
            .position(|((of, far), _)| of == run && *far == remote)
            .and_then(|at| slots.remove(at));
        let (name, slot) = known.unwrap_or_else(|| ((run.clone(), remote), Slot::default()));
        slots.push_front((name, Arc::clone(&slot)));
        slots.truncate(KEPT_THREADS);
        slot
    }

    /// Forgets a run that no longer exists.
    pub(crate) fn forget(&self, run: &RunId) {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.retain(|((of, _), _)| of != run);
        let mut follows = self.follows.lock().unwrap_or_else(PoisonError::into_inner);
        follows.remove(run);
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
            .map(|(thread, _)| thread)
    }

    /// The same, with the stage its moment is of.
    pub(crate) fn thread_at_its_stage(
        self: &Arc<Self>,
        run: &RunId,
        reader: &RunReader,
    ) -> Result<(RunThread, Stage), ProtocolError> {
        let told = self.told(run, reader.remote)?;
        let state = told.state();
        let may_answer = |open: &&OpenDecision| {
            self.verify_open_decision_gate_approvers(run, open, &reader.actor, &reader.groups)
                .is_ok()
        };
        let answers = state
            .open_decisions
            .values()
            .filter(|_| reader.answers)
            .filter(may_answer)
            .map(|open| open.decision.clone())
            .collect();
        let messages = if reader.messages {
            self.sessions_taking_messages(run, state)
        } else {
            BTreeSet::new()
        };
        let now = ReaderNow {
            names: &reader.names,
            answers: &answers,
            messages: &messages,
            writes: reader.messages,
            starts: reader.starts,
        };
        Ok(told.to(run, &now, self.around(run, &told)?))
    }

    fn told(&self, run: &RunId, remote: bool) -> Result<Arc<Told>, ProtocolError> {
        let last = self
            .reads(|store| store.last_seq_for_run(run))?
            .ok_or_else(|| ProtocolError::not_found("run", run.as_str()))?
            .get();
        let slot = self.threads.slot(run, remote);
        let mut kept = slot.lock().unwrap_or_else(PoisonError::into_inner);
        // Another reader may have built it from a longer log meanwhile.
        if let Some(kept) = kept.as_ref().filter(|kept| kept.upto >= last) {
            return Ok(Arc::clone(&kept.told));
        }
        let said = kept.take().map(|kept| kept.said).unwrap_or_default();
        let built = self.tell(run, remote, said)?;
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

    /// Reads the log of `run` once and tells it. `said` is what the closed sessions said last, as
    /// the revision before knew it.
    fn tell(&self, run: &RunId, remote: bool, said: LastWords) -> Result<Kept, ProtocolError> {
        let mut events = self.reads(|store| store.events_for_run(run))?;
        let Some(upto) = events.last().map(|last| last.seq.get()) else {
            return Err(ProtocolError::not_found("run", run.as_str()));
        };
        let plan = self.checked_workflow_for_run(run).ok_or_else(|| {
            ProtocolError::refused(
                "run_workflow_gone",
                "The workflow this run started with can no longer be read, so nobody can tell its steps. `yunta status <run>` shows where it is.",
            )
        })?;
        let request = self.request_of(run, &events);
        if remote {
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
            project_base: &|| self.base_branch(&self.load_config_arc()),
            redact: &redact,
            remote,
        });
        Ok(Kept {
            upto,
            told: Arc::new(told),
            said: said.into_inner(),
        })
    }

    /// The last thing the agent of a session said, of what it said last.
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
        let ended = state.status == RunStatus::Finished;
        let read = match ended && told.opened_pull_request() {
            true => Some(self.get_run(run)?),
            false => None,
        };
        if let Some(read) = &read {
            self.follow_pull_request(read);
        }
        let pull_request = read.and_then(|read| read.pull_request);
        Ok(Around {
            next: self.next_start(run, told, pull_request.as_ref()),
            pull_request,
            forge_is_silent: self.ended_pull_requests.is_stale(run),
            followed_by: match ended {
                true => self.runs_that_follow(run, told)?,
                false => Vec::new(),
            },
            followed_is_gone,
        })
    }

    /// Where a run that follows this one starts, by what is known without asking anybody: the
    /// start itself asks the forge and git, and may find that the base has the change by then.
    fn next_start(&self, run: &RunId, told: &Told, own: Option<&PullRequestView>) -> NextStart {
        let (Some(base), Some(by)) = (told.project_base(), whose_change_is_left(run, told.state()))
        else {
            return NextStart::Fresh;
        };
        let passed_on = by != *run;
        let theirs = match passed_on {
            true => self.get_run(&by).ok().and_then(|by| by.pull_request),
            false => own.cloned(),
        };
        let merged = theirs.is_some_and(|known| {
            known.state == PullRequestState::Merged.name() && known.base_branch == base
        });
        match (merged, passed_on) {
            (true, _) => NextStart::Merged(base.to_owned()),
            (false, true) => NextStart::PassedOn(by),
            (false, false) => NextStart::ThisChange(by),
        }
    }

    /// The runs that follow `run`, the first one first. A run follows only an earlier one of the
    /// same project and workflow, which leaves few to look at.
    fn runs_that_follow(&self, run: &RunId, told: &Told) -> Result<Vec<RunId>, ProtocolError> {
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
                following.push(other.run);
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::Ordering;

    use yunta_domain::document::TokenTotals;
    use yunta_domain::event::{Actor, Surface};
    use yunta_domain::id::{NodePath, StepId, Timestamp};
    use yunta_domain::launch::SessionLaunch;
    use yunta_forge::port::InMemoryForge;
    use yunta_protocol::methods::RunRequest;

    use super::*;

    /// A working day of a busy run: this many visits of an agent, with this many turns each.
    const VISITS: u32 = 100;
    const TURNS: u32 = 98;

    /// Everything an agent does in one visit of the step `look`.
    fn visit(nth: u32) -> Vec<(Actor, EventBody)> {
        let node = NodePath::parse("look").unwrap();
        let session = SessionId::from_parts(1_767_225_600_000, u128::from(nth) + 1);
        let step = StepId::derive(&node, nth, None, yunta_domain::id::StepKind::Turn, 1);
        let mut events = vec![
            EventBody::NodeStarted {
                node: node.clone(),
                visit: nth,
                base_commit: "a".repeat(40),
                reads: Vec::new(),
                owed_by_route: None,
                run_changed_digest: None,
            },
            EventBody::SessionOpened {
                session: session.clone(),
                task: None,
                node: node.clone(),
                visit: nth,
                provider: yunta_domain::id::ProviderId::example(),
                model: "opus".to_owned(),
                resume_handle: None,
                requested_model: None,
                review_role: None,
                runner_name: None,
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
                usage: TokenTotals::default(),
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
            node,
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
        let project = root.path().join("project");
        std::fs::create_dir_all(project.join(".yunta/workflows")).unwrap();
        std::fs::write(
            project.join(".yunta/config.yaml"),
            "version: 1\nrunners: { builder: { provider: claude, model: opus } }\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".yunta/workflows/long.yaml"),
            "version: 1
defaults: { runner: builder, on_failure: { \"*\": ask } }
nodes:
  ready: { kind: gate, ask: always, message: Is it ready?, options: [{ id: yes, label: It is }] }
  look: { kind: agent, permissions: read, after: [ready], prompt: Look., outputs: { summary: text } }
",
        )
        .unwrap();
        let engine = Engine::open(
            project,
            root.path().join("person"),
            root.path().join("data"),
            Arc::new(InMemoryForge::new()),
            Arc::new(|| Timestamp::from_millis(1_767_225_600_000)),
            true,
            yunta_testkit::host::host_paths(root.path().join("home")),
        )
        .unwrap();
        let engine = Arc::new(engine);
        let start = RunRequest {
            workflow: "long".into(),
            ..RunRequest::default()
        };
        let run = engine
            .start_run(&start, Actor::person("ana", Surface::Web))
            .await
            .unwrap()
            .id;
        let store = engine.store_arc();
        for nth in 1..=VISITS {
            store
                .append_next_batch(&run, Timestamp::from_millis(1_767_225_600_000), visit(nth))
                .unwrap();
        }
        let long = store.last_seq_for_run(&run).unwrap().unwrap().get();
        assert!(long >= 20_000, "{long} events");

        let reads = || engine.threads.store_reads.swap(0, Ordering::Relaxed);
        let read = || {
            let thread = engine.run_thread(&run, &RunReader::default()).unwrap();
            (thread, reads())
        };
        let agents = VISITS as usize;
        let (thread, first) = read();
        assert_eq!(thread.revision, long);
        assert!(thread.entries.len() > agents);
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
                Timestamp::from_millis(1_767_225_600_000),
                visit(VISITS + 1),
            )
            .unwrap();
        let (moved, third) = read();
        assert_eq!(moved.entries.len(), thread.entries.len() + 1);
        assert_eq!(
            third, 3,
            "its length, its log, and the words of the agent that ended"
        );
    }
}
