//! What past runs used: added up for `run.stats`, and side by side for `workflow.usage`.
//!
//! Whoever asks says which runs count, because a caller may not see them all, and the figure of a
//! run a person cannot open would tell them what it used.
//!
//! `workflow.usage` opens with New run and Studio, on a store that can have thousands of runs. The
//! store has a row for each one with its workflow and when it began, so the ones of another
//! workflow cost nothing more. The log is read of the newest [`RUNS_READ`] alone, from its
//! snapshot. It does not stop at the first runs that fill the screen, because nothing in them says
//! that a step they skipped worked before. The rejected alternative, adding up every session of
//! the workflow, takes longer with every run.

use yunta_domain::fold::RunState;
use yunta_domain::id::{NodePath, SessionId};
use yunta_domain::meter::{Meter, Metered};
use yunta_domain::spend::SpendLimit;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::usage::{
    amount_alone, run_metered, session_metered, PastRunUsage, PastSessionUsage, PastStepUsage,
    StatsView, WorkflowUsageView, PAST_SHOWN,
};
use yunta_store::traits::{EventStore, RunSummary};

use crate::engine::{store_err, Engine};

/// How many of the newest runs are read for a step that rarely works, and for the models a project
/// used: enough to find one that a run in four opens [`PAST_SHOWN`] times, and few enough to
/// answer before a person sees the screen wait.
pub(crate) const RUNS_READ: usize = 24;

impl Engine {
    /// What the runs that `counts` accepts used in all. How long each took is from the first
    /// event of its log to the last one, the time it waited for people included.
    pub fn stats(&self, counts: impl Fn(&RunSummary) -> bool) -> Result<StatsView, ProtocolError> {
        if self
            .active_policy()
            .is_some_and(|policy| !policy.metrics_allowed)
        {
            return Err(ProtocolError::refused(
                "feature_disabled",
                "organization metrics are disabled by policy",
            ));
        }
        let mut wall_ms: u64 = 0;
        let mut states = Vec::new();
        for summary in self.store_arc().list_runs().map_err(store_err)? {
            if !counts(&summary) {
                continue;
            }
            // A run whose log does not read counts for nothing, as in the list of runs.
            let Ok(state) = self.load_existing_run_state(&summary.run) else {
                continue;
            };
            let took =
                (summary.updated_at.as_millis()).saturating_sub(summary.created_at.as_millis());
            wall_ms = wall_ms.saturating_add(u64::try_from(took).unwrap_or(0));
            states.push(state);
        }
        Ok(StatsView::of(&states, wall_ms))
    }

    /// What the last runs of `workflow` that `counts` accepts used, and the last sessions of each
    /// of their steps, the newest first.
    pub fn workflow_usage(
        &self,
        workflow: &str,
        counts: impl Fn(&RunSummary) -> bool,
    ) -> Result<WorkflowUsageView, ProtocolError> {
        let newest = self.newest_runs(|run| run.workflow.as_str() == workflow && counts(run))?;
        let mut shown = WorkflowUsageView::default();
        for run in newest.take(RUNS_READ) {
            let under_way = self.budgets.under_way(&run.run);
            let Ok(state) = self.load_existing_run_state(&run.run) else {
                continue;
            };
            let live = under_way.still_open_in(&state);
            if shown.runs.len() < PAST_SHOWN {
                shown.runs.push(PastRunUsage {
                    run: run.run.clone(),
                    started_at: run.created_at,
                    status: state.status,
                    meter: without_limit(run_metered(&state, &live, SpendLimit::NONE)),
                });
            }
            // A session has its time in its ID, so these go from the oldest to the newest: the
            // steps in the order they worked.
            for (_, node) in sessions_with_a_step(&state) {
                if !shown.steps.iter().any(|step| step.node == *node) {
                    shown.steps.push(PastStepUsage {
                        node: node.clone(),
                        sessions: Vec::new(),
                    });
                }
            }
            for (session, node) in sessions_with_a_step(&state).rev() {
                let mut steps = shown.steps.iter_mut();
                let step = steps.find(|step| step.node == *node);
                let Some(step) = step.filter(|step| step.sessions.len() < PAST_SHOWN) else {
                    continue;
                };
                let live = live.get(session);
                step.sessions.push(PastSessionUsage {
                    run: run.run.clone(),
                    session: session.clone(),
                    started_at: session.opened_at(),
                    meter: without_limit(session_metered(&state, session, live, SpendLimit::NONE)),
                });
            }
        }
        Ok(shown)
    }

    /// The runs that `counts` accepts, the last one that began first. It asks about a run when it
    /// comes to it, so nobody pays for the ones past what the caller takes.
    pub(crate) fn newest_runs(
        &self,
        counts: impl Fn(&RunSummary) -> bool,
    ) -> Result<impl Iterator<Item = RunSummary>, ProtocolError> {
        let mut runs = self.store_arc().list_runs().map_err(store_err)?;
        runs.sort_by(|a, b| (b.created_at, &b.run).cmp(&(a.created_at, &a.run)));
        Ok(runs.into_iter().filter(move |run| counts(run)))
    }
}

fn sessions_with_a_step(
    state: &RunState,
) -> impl DoubleEndedIterator<Item = (&SessionId, &NodePath)> {
    let sessions = state.sessions.iter();
    sessions.filter_map(|(session, kept)| Some((session, &kept.origin.as_ref()?.node)))
}

/// What `metered` says was used. The limit it had then is another run's.
fn without_limit(metered: Metered) -> Option<Meter> {
    amount_alone(metered.spent.plus(metered.in_progress), metered.at_least)
}
