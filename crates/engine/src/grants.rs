//! What people may add to a limit of a run: the amounts they are offered, whether one may be
//! granted, and what it leaves.
//!
//! One rule ([`Engine::check_grant`]) judges every grant: `run.grant`, the one of `run.resume`, and
//! the answer to a cap decision. One function ([`Engine::offer`]) makes every offer: the decision
//! about what a limit stopped shows it, `decision.resolve` applies it when the person names no
//! amount, and `run.grant_preview` shows it to a person who raises a limit that stopped nothing. So
//! an amount a person can tap is one the engine takes. The alternative, a screen that works out
//! what is left and proposes an amount of its own, offers what the organization then refuses.
//!
//! A grant adds to a limit and never sets one: a run with no limit in dollars has nothing to raise
//! in dollars. The words of a proposal are the domain's (`yunta_domain::grant`), and the figures
//! beside it are the ones of the run's meter (`yunta_protocol::usage`).

use yunta_domain::event::{Actor, CapKind, DecisionKind, Event, EventBody, Failure};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::grant::GrantProposal;
use yunta_domain::id::{NodePath, RunId, SessionId};
use yunta_domain::meter::Metered;
use yunta_domain::spend::{Measure, Prices, SpendLimit};
use yunta_domain::workflow::Node;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    RunGrantParams, RunGrantPreviewParams, RunGrantResult, RunResumeParams,
};
use yunta_protocol::usage::{run_metered, session_metered};
use yunta_protocol::views::{GrantProposalView, WrittenAmount};

use crate::engine::{written, Engine};
use crate::exec_loop::budget::{LiveSpends, MS_PER_SECOND};

/// What the organization's limit of any run leaves for a grant of one measure to one run. Read
/// when a grant is offered and again when it is recorded, never stored: a grant or a new policy
/// changes it.
struct OrganizationRoom {
    measure: Measure,
    /// The organization's limit, in the measure's base unit.
    limit: u64,
    /// The most a grant may add before the run's limit passes `limit`.
    room: u64,
}

impl OrganizationRoom {
    /// The rule a grant past the limit is refused with.
    const fn rule(&self) -> &'static str {
        match self.measure {
            Measure::Cost => "policy_max_cost_per_run",
            Measure::Tokens => "policy_max_tokens_per_run",
        }
    }

    /// Why nothing can be granted, under `rule`: a run may use all the organization lets it.
    fn none_left(&self, rule: &str) -> ProtocolError {
        self.refused(
            rule,
            &format!(
                "your organization lets a run use {}, and this run may use that much already",
                self.measure.write(self.limit)
            ),
            "this run may use all your organization lets a run use already",
        )
    }

    /// A refusal that says `fix`, and `without_prices` to who may not see prices when the amounts
    /// of `fix` are dollars.
    fn refused(&self, rule: &str, fix: &str, without_prices: &str) -> ProtocolError {
        let refusal = ProtocolError::refused(rule, fix);
        match self.measure {
            Measure::Cost => refusal.or_without_prices(without_prices),
            Measure::Tokens => refusal,
        }
    }
}

/// A grant the engine takes as it is, beside what a screen shows with it.
pub(crate) struct OfferedGrant {
    pub(crate) proposal: GrantProposal,
    /// What the run, or the session, used of the limit up to now.
    now: Option<Metered>,
    /// The most the organization leaves to grant.
    most: Option<u64>,
}

impl OfferedGrant {
    /// It as a person reads it who sees `prices`. `written` is what the amount they are writing
    /// would grant.
    pub(crate) fn view(
        &self,
        written: Option<Result<GrantProposal, ProtocolError>>,
        prices: Prices,
    ) -> GrantProposalView {
        let now = self.now.as_ref();
        let view = GrantProposalView {
            written: written.map(|grant| match grant {
                Ok(grant) => WrittenAmount::grants(&grant, now),
                Err(refusal) => WrittenAmount::Refused {
                    reason: refusal.for_prices(prices).fix,
                },
            }),
            ..GrantProposalView::of(&self.proposal, now, self.most)
        };
        match prices {
            Prices::Shown => view,
            Prices::Hidden => view.without_prices(),
        }
    }
}

/// What a person grants of `cap` in its base unit, read from the `text` they wrote in the cap's
/// notation.
fn amount_to_grant(cap: CapKind, text: &str) -> Result<u64, ProtocolError> {
    (cap.notation().parse(text))
        .map_err(|refusal| ProtocolError::invalid("grant_amount", refusal.to_string()))
}

/// What a resume grants the run before it goes on: the cap, and how much in its base unit.
pub(crate) fn granted_on_resume(
    params: &RunResumeParams,
) -> Result<Option<(CapKind, u64)>, ProtocolError> {
    let grant = params.grant.as_ref().map(|grant| {
        let cap = CapKind::of_run(grant.cap);
        Ok((cap, amount_to_grant(cap, &grant.amount)?))
    });
    grant.transpose()
}

/// What the cap that stopped `node` last proposes to grant. `None` when no cap stopped it.
fn proposed_at_stop(events: &[Event], node: &NodePath) -> Option<GrantProposal> {
    events.iter().rev().find_map(|event| match &event.body {
        EventBody::NodeFailed {
            node: failed,
            failure: Failure::Cap(stop),
            ..
        } if failed == node => Some(GrantProposal::for_cap(stop, node)),
        _ => None,
    })
}

/// The limit of `cap` that holds now, with its grants: at `node`, whose definition is `step`, or
/// for the whole run without them. `None` when no single limit holds there: each step of the run
/// has its own, or `node` calls a workflow whose steps do.
fn limit_in_force(
    state: &RunState,
    cap: CapKind,
    node: Option<&NodePath>,
    step: Option<&Node>,
) -> Option<u64> {
    let limits = &state.config.limits;
    let raised = |limit: u64| limit.saturating_add(state.granted(cap, node));
    match cap {
        CapKind::Cost | CapKind::Tokens => state.run_limit().of(cap.measure()?),
        CapKind::SessionCost | CapKind::SessionTokens => {
            let own = step.map_or(SpendLimit::NONE, Node::session_limit);
            limits.session.tighter(own).of(cap.measure()?).map(raised)
        }
        CapKind::Visits => Some(state.effective_visits_cap(node).into()),
        CapKind::WallTime => {
            let own = step.and_then(|step| step.common.timeout);
            let limit = own.into_iter().chain(limits.session_wall).min()?;
            Some(raised(limit.as_secs().saturating_mul(MS_PER_SECOND)))
        }
        CapKind::Memory => limits.session_memory.map(|limit| raised(limit.as_bytes())),
        CapKind::Processes => limits.session_processes.map(|limit| raised(limit.into())),
        CapKind::Disk => (limits.disk)
            .filter(|limit| limit.as_bytes() > 0)
            .map(|limit| raised(limit.as_bytes())),
    }
}

impl Engine {
    /// Validates the grant's amount, its scope, the run and step it names, and the organization's
    /// limit before consuming a delegated bridge replay key for `run.grant`.
    pub fn validate_grant_run(&self, params: &RunGrantParams) -> Result<(), ProtocolError> {
        let amount = amount_to_grant(params.cap, &params.amount)?;
        let (events, state) = self.existing_run(&params.run_id)?;
        let node = params.node.as_ref();
        self.check_grant(&params.run_id, &state, &events, params.cap, amount, node)
    }

    /// Grants more of a cap to a live or stopped run, for one step or for the whole run. What it
    /// granted is worded for who sees `prices`.
    pub fn grant_run(
        &self,
        params: &RunGrantParams,
        actor: Actor,
        prices: Prices,
    ) -> Result<RunGrantResult, ProtocolError> {
        let amount = amount_to_grant(params.cap, &params.amount)?;
        let node = params.node.as_ref();
        self.record_checked(&params.run_id, None, |events, state| {
            self.check_grant(&params.run_id, state, events, params.cap, amount, node)?;
            let granted = EventBody::GrantRecorded {
                cap: params.cap,
                amount,
                node: params.node.clone(),
            };
            Ok((vec![(actor.clone(), granted)], ()))
        })?;
        Ok(RunGrantResult {
            run: self.get_run(&params.run_id)?,
            granted: yunta_domain::grant::granted(params.cap, amount, node, prices),
        })
    }

    /// What a grant could be before anyone signs it: the amounts to tap with the limit each one
    /// leaves, and what the text a person writes would do. Nothing is recorded. A run that waits
    /// for an answer about that same limit is offered what its decision offers. Worded for who sees
    /// `prices`.
    pub fn preview_grant(
        &self,
        params: &RunGrantPreviewParams,
        prices: Prices,
    ) -> Result<GrantProposalView, ProtocolError> {
        let (run_id, cap, node) = (&params.run_id, params.cap, params.node.as_ref());
        let (events, live) = self.budgets.snapshot(self, run_id)?;
        if events.is_empty() {
            return Err(ProtocolError::not_found("run", run_id.as_str()));
        }
        let state = events.iter().fold(RunState::default(), fold);
        let steps = self.steps_a_grant_raises(run_id, &state, &events, cap, node)?;
        let asked_about = |stop: &GrantProposal| {
            stop.cap == cap && (node.is_none() || stop.node.as_ref() == node)
        };
        let waits = (state.open_decisions.values())
            .filter(|open| open.kind == DecisionKind::Cap)
            .find_map(|open| proposed_at_stop(&events, &open.node).filter(asked_about));
        let proposal = match waits {
            Some(stop) => stop,
            None => {
                let step = node.and_then(|_| steps.first());
                let allowed = limit_in_force(&state, cap, node, step).ok_or_else(|| {
                    ProtocolError::refused(
                        "grant_scope",
                        format!(
                            "each step has its own limit of {}; name the step to raise",
                            cap.noun()
                        ),
                    )
                })?;
                let used = self.used_of(run_id, &state, &events, &live, cap, node);
                GrantProposal::ahead(cap, used, allowed, node.cloned())
            }
        };
        let offered = self.offer(run_id, &state, &events, &live, proposal)?;
        let written = written(params.text.as_deref())
            .map(|text| self.grant_as_written(run_id, &state, &events, &offered.proposal, text));
        Ok(offered.view(written, prices))
    }

    /// Whether `amount` of `cap`, in its base unit, may be granted to `node` of `run_id`, or to
    /// the whole run when `node` is absent: there is a limit there for the grant to raise, and the
    /// amount fits the room the organization's limit leaves. Read over the run's `events` and the
    /// `state` they fold to.
    pub(crate) fn check_grant(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        cap: CapKind,
        amount: u64,
        node: Option<&NodePath>,
    ) -> Result<(), ProtocolError> {
        self.steps_a_grant_raises(run_id, state, events, cap, node)?;
        let Some(organization) = self.room_for_a_grant(state, cap) else {
            return Ok(());
        };
        if amount <= organization.room {
            return Ok(());
        }
        let measure = organization.measure;
        let limit = state.run_limit().of(measure).unwrap_or(0);
        Err(organization.refused(
            organization.rule(),
            &format!(
                "that would raise the run's limit to {}, and your organization lets a run use {}",
                measure.write(limit.saturating_add(amount)),
                measure.write(organization.limit)
            ),
            "that would raise the run's limit past what your organization lets a run use",
        ))
    }

    /// The steps whose limit of `cap` a grant to `node` raises, or one to the whole run when
    /// `node` is absent. Refused when the scope does not suit the cap, when the run has no such
    /// step, when nothing limits the cap there, and when only the organization does.
    fn steps_a_grant_raises(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        cap: CapKind,
        node: Option<&NodePath>,
    ) -> Result<Vec<Node>, ProtocolError> {
        if let Some(node) = node.filter(|_| cap.belongs_to_run()) {
            let sessions = cap.measure().map_or(cap, CapKind::of_session);
            return Err(ProtocolError::refused(
                "grant_scope",
                format!(
                    "`{cap}` limits the whole run and no step of it; grant `{sessions}` to `{node}` to raise what each of its sessions may use, or grant `{cap}` with no step"
                ),
            ));
        }
        let workflow = match node {
            Some(node) => Some(
                self.workflow_for_node_path(run_id, events, node)
                    .filter(|workflow| workflow.nodes.contains_key(&node.leaf()))
                    .ok_or_else(|| {
                        ProtocolError::invalid(
                            "unknown_node",
                            format!(
                                "run `{run_id}` has no node `{node}`; name a node of its workflow"
                            ),
                        )
                    })?,
            ),
            None => self.workflow_for_run(run_id),
        };
        let raised: Vec<Node> = workflow
            .into_iter()
            .flat_map(|workflow| workflow.nodes)
            .filter(|(id, _)| node.is_none_or(|node| *id == node.leaf()))
            .map(|(_, step)| step)
            .collect();
        if cap.limited(&state.config.limits, &raised) {
            return Ok(raised);
        }
        if let Some(organization) = self.room_for_a_grant(state, cap) {
            return Err(organization.none_left(organization.rule()));
        }
        let limit = cap.noun();
        Err(ProtocolError::refused(
            "grant_no_limit",
            match node {
                Some(node) => {
                    format!("{node} has no limit of {limit}, so there is nothing to raise")
                }
                None if cap.belongs_to_run() => {
                    format!("The run has no limit of {limit}, so there is nothing to raise")
                }
                None => format!("No step has a limit of {limit}, so there is nothing to raise"),
            },
        ))
    }

    /// What the organization's limit leaves for a grant of `cap` to the run of `state`, or `None`
    /// for a cap the organization does not bound. A run with no limit of its own is held at the
    /// organization's already, so a grant has no room.
    fn room_for_a_grant(&self, state: &RunState, cap: CapKind) -> Option<OrganizationRoom> {
        let measure = cap.measure().filter(|_| cap.belongs_to_run())?;
        let limit = self.limit_for_any_run().of(measure)?;
        let own = state.run_limit().of(measure);
        Some(OrganizationRoom {
            measure,
            limit,
            room: own.map_or(0, |own| limit.saturating_sub(own)),
        })
    }

    /// The grant a cap decision on `node` of `run_id` offers now, for the cap that stopped `node`.
    /// Refused, with the reason `grant` is withheld, when no cap did and when it cannot be offered.
    pub(crate) fn offered_grant(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        live: &LiveSpends,
        node: &NodePath,
    ) -> Result<OfferedGrant, ProtocolError> {
        let proposal = proposed_at_stop(events, node).ok_or_else(|| {
            ProtocolError::refused(
                "grant_without_cap",
                format!(
                    "no limit stopped `{node}`, so there is nothing to grant; choose another option"
                ),
            )
        })?;
        self.offer(run_id, state, events, live, proposal)
    }

    /// `proposal`, at most the room the organization's limit leaves, once [`Self::check_grant`]
    /// takes it. Refused when there is no room.
    fn offer(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        live: &LiveSpends,
        mut proposal: GrantProposal,
    ) -> Result<OfferedGrant, ProtocolError> {
        let organization = self.room_for_a_grant(state, proposal.cap);
        if let Some(organization) = &organization {
            if organization.room == 0 {
                return Err(organization.none_left("option_not_offered"));
            }
            proposal.amount = proposal.amount.min(organization.room);
        }
        let (cap, node) = (proposal.cap, proposal.node.as_ref());
        self.check_grant(run_id, state, events, cap, proposal.amount, node)?;
        Ok(OfferedGrant {
            now: self.metered_for_a_grant(run_id, state, events, live, &proposal),
            most: organization.map(|organization| organization.room),
            proposal,
        })
    }

    /// `offered` with the amount a person wrote in `text`. Refused where the answer that carries
    /// it would be.
    pub(crate) fn grant_as_written(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        offered: &GrantProposal,
        text: &str,
    ) -> Result<GrantProposal, ProtocolError> {
        let amount = amount_to_grant(offered.cap, text)?;
        let node = offered.node.as_ref();
        self.check_grant(run_id, state, events, offered.cap, amount, node)?;
        Ok(GrantProposal {
            amount,
            ..offered.clone()
        })
    }

    /// What `proposal` is measured against, as the meter of the run or of the session it raises
    /// counts it, with what the run keeps from the tasks it lets go on among what is set aside.
    /// `None` for a cap that counts neither dollars nor tokens, and for a grant to every session of
    /// the run, which has no one meter.
    fn metered_for_a_grant(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        live: &LiveSpends,
        proposal: &GrantProposal,
    ) -> Option<Metered> {
        let measure = proposal.cap.measure()?;
        match &proposal.node {
            None if !proposal.cap.belongs_to_run() => None,
            None => {
                let run = run_metered(state, live, self.limit_for_any_run());
                let kept = SpendLimit::only(measure, proposal.kept()).as_used();
                Some(Metered {
                    reserved: run.reserved.plus(kept),
                    ..run
                })
            }
            Some(node) => {
                let sessions = self.metered_sessions(run_id, state, events, live, node);
                let used = |now: &Metered| now.spent.plus(now.in_progress).of(measure);
                let stopped = sessions.iter().find(|now| used(now) == proposal.used);
                stopped.or(sessions.first()).copied()
            }
        }
    }

    /// What each session of `node` used against its limit, the last one first.
    fn metered_sessions(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        live: &LiveSpends,
        node: &NodePath,
    ) -> Vec<Metered> {
        let workflow = self.workflow_for_node_path(run_id, events, node);
        let own = workflow
            .as_ref()
            .and_then(|workflow| workflow.nodes.get(&node.leaf()))
            .map_or(SpendLimit::NONE, Node::session_limit);
        let of_node = |session: &&SessionId| {
            let kept = state.sessions.get(*session);
            kept.and_then(|kept| kept.origin.as_ref())
                .is_some_and(|origin| origin.node == *node)
        };
        (state.sessions.keys().rev())
            .filter(of_node)
            .map(|session| session_metered(state, session, live.get(session), own))
            .collect()
    }

    /// What is used of `cap`, in its base unit: by the run, or by the last session of `node`. Zero
    /// where nobody counts it between two stops.
    fn used_of(
        &self,
        run_id: &RunId,
        state: &RunState,
        events: &[Event],
        live: &LiveSpends,
        cap: CapKind,
        node: Option<&NodePath>,
    ) -> u64 {
        let used = |now: Metered| {
            let measure = cap.measure()?;
            Some(now.spent.plus(now.in_progress).of(measure))
        };
        let counted = match (cap, node) {
            (CapKind::Cost | CapKind::Tokens, _) => {
                used(run_metered(state, live, self.limit_for_any_run()))
            }
            (CapKind::SessionCost | CapKind::SessionTokens, Some(node)) => {
                let sessions = self.metered_sessions(run_id, state, events, live, node);
                sessions.first().copied().and_then(used)
            }
            (CapKind::Visits, Some(node)) => {
                state.nodes.get(node).map(|visited| visited.visits.into())
            }
            (
                CapKind::SessionCost
                | CapKind::SessionTokens
                | CapKind::Visits
                | CapKind::WallTime
                | CapKind::Memory
                | CapKind::Processes
                | CapKind::Disk,
                _,
            ) => None,
        };
        counted.unwrap_or(0)
    }
}
