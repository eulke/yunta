//! Reads from the engine everything the page about a run is written from.
//!
//! It only reads: the log, the store, the repository and the workflow the run froze. What it
//! returns holds no path of the machine, no configuration and none of the technical inputs of an
//! answer, because whoever asks may be allowed to see less than the person who started the run.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::document::DocumentKind;
use yunta_domain::event::{Event, EventBody, Failure, RunStatus};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{DecisionId, Digest, NodePath, RunId, SessionId};
use yunta_domain::workflow::{Node, NodeKind, PermissionsMode};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::RunVoiceParams;
use yunta_protocol::views::{DecisionView, RunView, SessionView, VoiceMessage};
use yunta_store::traits::EventStore as _;

use super::brief::{step_times, RunRecord, StandingPlan, StepWords};
use super::moment::Moment;
use crate::changes::Unread;
use crate::engine::{store_error_to_protocol, Engine};
use crate::notes::AnswerDraft;

/// The last 20 finished runs of a workflow: enough for a median, and recent enough to be of the
/// project as it is.
const COMPARED_RUNS: usize = 20;

/// 3 runs: with fewer, one odd run is half of what is usual.
const FEWEST_RUNS: usize = 3;

/// 400 messages of one session, its latest: about what an hour of work says.
const KEPT_MESSAGES: usize = 400;

/// Where a run is, read without the rest of its record.
pub(super) struct Whereabouts {
    pub(super) view: RunView,
    pub(super) events: Vec<Event>,
    pub(super) moment: Moment,
}

impl Engine {
    /// Where `run` is, for a reader who may be `remote`.
    pub(super) fn whereabouts(
        &self,
        run: &RunId,
        remote: bool,
    ) -> Result<Whereabouts, ProtocolError> {
        let view = self.get_run(run)?;
        let events = self.events_for_run(run)?;
        let waits_on = view.decisions.iter().find(|decision| decision.open);
        let open = waits_on
            .map(|decision| self.decision_of(run, &decision.id, remote))
            .transpose()?;
        let moment = Moment::of(&view, open.as_ref(), &|path| {
            self.step_of(run, &events, path)
        });
        Ok(Whereabouts {
            view,
            events,
            moment,
        })
    }

    /// Everything a question about `run` may be answered from.
    pub(super) fn run_record(&self, run: &RunId, remote: bool) -> Result<RunRecord, ProtocolError> {
        let Whereabouts {
            view,
            events,
            moment,
        } = self.whereabouts(run, remote)?;
        let state = events.iter().fold(RunState::default(), fold);
        let change = match self.run_diff(run, &state, &events) {
            Ok(files) => Ok(files),
            Err(Unread::Gone(why)) => Err(why.to_string()),
            Err(Unread::Failed(_)) => Err("The change could not be read.".to_string()),
        };
        let decisions = view
            .decisions
            .iter()
            .map(|decision| self.decision_of(run, &decision.id, remote))
            .collect::<Result<Vec<_>, _>>()?;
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
            decisions,
            said,
            change,
            moment,
            view,
            events,
        })
    }

    fn decision_of(
        &self,
        run: &RunId,
        decision: &DecisionId,
        remote: bool,
    ) -> Result<DecisionView, ProtocolError> {
        self.get_decision_for_reader(run, decision, &AnswerDraft::default(), remote)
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
            plan: self.run_plan(run, document).ok()?,
        })
    }

    /// What each command and check of the run printed, as far as it was kept.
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

    /// The median time of each step over the last finished runs of the same workflow in the same
    /// project. A step that fewer than [`FEWEST_RUNS`] of them finished is left out.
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
            for (node, visits) in step_times(&self.events_for_run(&other.run)?) {
                let last = visits.iter().rev().find_map(|time| {
                    let to = time.to?;
                    Some(to.as_millis().saturating_sub(time.from.as_millis()))
                });
                if let Some(took) = last {
                    taken.entry(node).or_default().push(took);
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

/// What a step does, from its kind and what it is allowed to touch.
fn what_it_does(node: &Node) -> StepWords {
    let mut runs = None;
    let mut answers = BTreeMap::new();
    let does = match &node.kind {
        NodeKind::Agent(agent) => {
            let who = if agent.runners.len() > 1 {
                format!("{} agents work on it, each apart from the others", agent.runners.len())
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
        NodeKind::Gate(gate) => {
            let labels = gate.options.iter();
            answers.extend(labels.map(|option| (option.id.to_string(), option.label.clone())));
            "The run waits for a person's answer".to_string()
        }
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
        answers,
    }
}
