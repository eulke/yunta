//! Reads from the engine everything the page about a run is written from.
//!
//! It only reads: the log, the store, the repository and the workflow the run froze. What it
//! returns holds no path of the machine, no configuration and none of the technical inputs of an
//! answer, because whoever asks may be allowed to see less than the person who started the run.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use yunta_domain::breakdown::counted;
use yunta_domain::document::DocumentKind;
use yunta_domain::event::{Event, EventBody, Failure, RunStatus};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{Digest, NodePath, RunId, SessionId};
use yunta_domain::outline::Stage;
use yunta_domain::spend::Prices;
use yunta_domain::visits::VisitTarget;
use yunta_domain::workflow::{Node, NodeKind, PermissionsMode};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunVoiceParams;
use yunta_protocol::thread::RunThread;
use yunta_protocol::views::{RunView, SessionView, VoiceMessage};
use yunta_store::traits::EventStore as _;

use super::brief::{took, RunRecord, StandingPlan, StepWords};
use crate::changes::Unread;
use crate::engine::{store_error_to_protocol, Engine};
use crate::notes::AnswerDraft;
use crate::thread::RunReader;

/// The last 20 finished runs of a workflow: enough for a median, and recent enough to be of the
/// project as it is.
const COMPARED_RUNS: usize = 20;

/// 3 runs: with fewer, one odd run is half of what is usual.
const FEWEST_RUNS: usize = 3;

/// 400 messages of one session, its latest: about what an hour of work says.
const KEPT_MESSAGES: usize = 400;

pub(super) struct Whereabouts {
    pub(super) view: RunView,
    pub(super) events: Vec<Event>,
    pub(super) thread: RunThread,
    pub(super) stage: Stage,
}

impl Engine {
    pub(super) fn whereabouts(
        self: &Arc<Self>,
        run: &RunId,
        reader: &RunReader,
    ) -> Result<Whereabouts, ProtocolError> {
        let (thread, stage) = self.thread_at_its_stage(run, reader)?;
        Ok(Whereabouts {
            view: self.get_run(run)?,
            events: self.events_for_run(run)?,
            thread,
            stage,
        })
    }

    pub(super) fn run_record(
        self: &Arc<Self>,
        run: &RunId,
        reader: &RunReader,
    ) -> Result<RunRecord, ProtocolError> {
        let Whereabouts {
            mut view,
            mut events,
            mut thread,
            ..
        } = self.whereabouts(run, reader)?;
        if reader.prices == Prices::Hidden {
            view = view.without_prices();
            thread = thread.without_prices();
        }
        if reader.remote {
            for event in &mut events {
                event.body.redact_launch_for_remote();
            }
        }
        let state = events.iter().fold(RunState::default(), fold);
        let change = match self.run_diff(run, &state, &events) {
            Ok(files) => Ok(files),
            Err(Unread::Gone(why)) => Err(why.to_string()),
            Err(Unread::Failed(_)) => Err("The change could not be read.".to_string()),
        };
        let decisions = view
            .decisions
            .iter()
            .map(|decision| {
                let draft = AnswerDraft::default();
                let (id, remote, prices) = (&decision.id, reader.remote, reader.prices);
                let shown = self.get_decision_for_reader(run, id, &draft, remote, prices)?;
                Ok(match prices {
                    Prices::Shown => shown,
                    Prices::Hidden => shown.without_prices(),
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        let said = view
            .sessions
            .iter()
            .map(|session| Ok((session.id.clone(), self.said_by(run, session)?)))
            .collect::<Result<BTreeMap<SessionId, _>, ProtocolError>>()?;
        Ok(RunRecord {
            steps: self.step_words(run, &view, &events),
            plan: self.standing_plan(run, &events),
            usual: self.usual_times(run)?,
            outputs: self.printed(&events),
            now: self.now(),
            prices: reader.prices,
            remote: reader.remote,
            decisions,
            said,
            change,
            thread,
            view,
            events,
        })
    }

    fn step_of(&self, run: &RunId, events: &[Event], path: &NodePath) -> Option<Node> {
        let mut workflow = self.workflow_for_node_path(run, events, path)?;
        workflow.nodes.shift_remove(&path.leaf())
    }

    fn said_by(
        &self,
        run: &RunId,
        session: &SessionView,
    ) -> Result<Vec<VoiceMessage>, ProtocolError> {
        let page = self.run_voice(&RunVoiceParams {
            run_id: run.clone(),
            session_id: session.id.clone(),
            before: None,
            limit: Some(KEPT_MESSAGES),
        })?;
        Ok(page.items)
    }

    fn step_words(
        &self,
        run: &RunId,
        view: &RunView,
        events: &[Event],
    ) -> BTreeMap<NodePath, StepWords> {
        view.route
            .stops
            .iter()
            .filter_map(|stop| stop.node.as_ref())
            .filter_map(|path| {
                Some((
                    path.clone(),
                    what_it_does(&self.step_of(run, events, path)?),
                ))
            })
            .collect()
    }

    /// The last plan a step of the run wrote, whether or not anybody approved it.
    fn standing_plan(&self, run: &RunId, events: &[Event]) -> Option<StandingPlan> {
        let written: Vec<(&NodePath, &Digest)> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::DocumentAccepted {
                    node,
                    doc_kind: DocumentKind::Tasks,
                    digest,
                    origin_seq: None,
                    ..
                } => Some((node, digest)),
                _ => None,
            })
            .collect();
        let (node, document) = *written.last()?;
        let round = written.iter().filter(|(by, _)| *by == node).count();
        Some(StandingPlan {
            node: node.clone(),
            round: u32::try_from(round).unwrap_or(u32::MAX),
            document: document.clone(),
            plan: self.run_plan(run, document).ok(),
        })
    }

    fn printed(&self, events: &[Event]) -> BTreeMap<Digest, String> {
        let outputs: BTreeSet<&Digest> = events
            .iter()
            .flat_map(|event| match &event.body {
                EventBody::NodeFailed {
                    failure: Failure::Command { output, .. },
                    ..
                } => output.iter().collect(),
                EventBody::CriteriaJudged { results, .. }
                | EventBody::DeliveryJudged { results, .. } => results
                    .iter()
                    .filter_map(|judgment| judgment.output.as_ref())
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        outputs
            .into_iter()
            .filter_map(|digest| {
                let printed = self.recent_blob(digest)?;
                Some((
                    digest.clone(),
                    String::from_utf8_lossy(&printed).into_owned(),
                ))
            })
            .collect()
    }

    /// A step that fewer than [`FEWEST_RUNS`] runs finished is left out.
    fn usual_times(&self, run: &RunId) -> Result<BTreeMap<NodePath, i64>, ProtocolError> {
        let runs = self
            .store_arc()
            .list_runs()
            .map_err(store_error_to_protocol)?;
        let Some(this) = runs.iter().find(|summary| summary.run == *run) else {
            return Ok(BTreeMap::new());
        };
        let mut alike: Vec<_> = runs
            .iter()
            .filter(|other| {
                other.run != *run
                    && other.workflow == this.workflow
                    && other.project == this.project
                    && other.status == RunStatus::Finished
            })
            .collect();
        alike.sort_by_key(|other| std::cmp::Reverse(other.updated_at));
        let mut taken: BTreeMap<NodePath, Vec<i64>> = BTreeMap::new();
        for other in alike.into_iter().take(COMPARED_RUNS) {
            let events = self.events_for_run(&other.run)?;
            let state = events.iter().fold(RunState::default(), fold);
            for (target, visits) in state.visits.iter() {
                let VisitTarget::Step { node } = target else {
                    continue;
                };
                if let Some(took) = visits.iter().rev().find_map(took) {
                    taken.entry(node.clone()).or_default().push(took);
                }
            }
        }
        Ok(taken
            .into_iter()
            .filter(|(_, times)| times.len() >= FEWEST_RUNS)
            .filter_map(|(node, times)| Some((node, median(times)?)))
            .collect())
    }
}

fn median(mut times: Vec<i64>) -> Option<i64> {
    times.sort_unstable();
    times.get(times.len() / 2).copied()
}

fn what_it_does(node: &Node) -> StepWords {
    let mut runs = None;
    let does = match &node.kind {
        NodeKind::Agent(agent) => {
            let who = if agent.runners.len() > 1 {
                let agents = counted(agent.runners.len(), "agent", "agents");
                format!("{agents} work on it, each apart from the others")
            } else {
                "An agent works on it".to_string()
            };
            if agent.permissions == PermissionsMode::Edit {
                format!("{who} and can change the repository")
            } else {
                format!("{who} and cannot change the repository")
            }
        }
        NodeKind::Command(command) => {
            runs = command
                .run
                .as_ref()
                .map(|(_, name)| name.to_string())
                .or_else(|| command.script.as_ref().map(|(_, script)| script.clone()));
            "It runs a command, with no agent".to_string()
        }
        NodeKind::Tasks(_) => {
            "Agents build the tasks of the plan, and the engine runs each task's checks before it accepts the task"
                .to_string()
        }
        NodeKind::Gate(_) => "The run waits for a person's answer".to_string(),
        NodeKind::Call(call) => format!("It runs the workflow `{}`", call.workflow),
        NodeKind::PullRequest(pull_request) => if pull_request.draft {
            "It opens a draft pull request, after the run's own checks of the change"
        } else {
            "It opens a pull request, after the run's own checks of the change"
        }
        .to_string(),
    };
    StepWords {
        does,
        runs,
        described: node.common.description.clone(),
    }
}
