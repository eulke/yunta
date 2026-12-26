//! What people read about the models of a live run: what each step starts with, which session
//! took over from another, and the one a run cannot go on with.
//!
//! A view names what a session ran from the session's own record, and what a step starts with
//! from [`RunModels::candidates`](yunta_domain::model::RunModels::candidates), the reading its
//! launch uses. Why a session handed its work over comes from the cause its loss recorded, never
//! from the text of the CLI.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use yunta_domain::config::{provider_name, HostConfig, KnownCli, LoadsPolicy, RunnerConfig};
use yunta_domain::event::{DecisionKind, Event, EventBody, SessionFailureCause, StopReason};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{Digest, NodePath, ProviderId, RunnerName, SessionId, TaskId};
use yunta_domain::model::{name_of, ExactModel, ModelRule, ProviderModels};
use yunta_domain::workflow::{Node, Seat, WorkflowDefaults};
use yunta_protocol::views::{DistinctFrom, SeatView, StoppedSessionView, TookOverView};

use crate::execution::by_its_list;
use crate::reach::{distinct, loads, seats};

/// What a session records as its model when its CLI does not say which one it runs.
const UNSAID: &str = "auto";

/// A session as the run recorded it.
#[derive(Clone)]
struct Ran<'e> {
    session: &'e SessionId,
    /// The visit of a step it worked for. A fallback takes over within one.
    turn: Turn<'e>,
    runner: Option<&'e RunnerName>,
    model: ExactModel,
}

/// One session a visit of a step owes: one of its reviewers, or one of its tasks.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Turn<'e> {
    step: &'e NodePath,
    visit: u32,
    task: Option<&'e TaskId>,
    role: Option<&'e RunnerName>,
}

impl Ran<'_> {
    fn known(&self) -> Option<ExactModel> {
        (self.model.id != UNSAID).then(|| self.model.clone())
    }
}

/// What `model`, as a runner writes it, stands for while nothing says the version: it is called
/// by its rule.
fn by_its_rule(
    provider: &ProviderId,
    cli: Option<KnownCli>,
    model: Option<&str>,
    effort: Option<String>,
) -> ExactModel {
    let unlisted = ProviderModels {
        cli,
        ..ProviderModels::default()
    };
    ExactModel {
        name: ModelRule::read(model, &unlisted).label(&provider_name(provider, cli)),
        provider: provider.clone(),
        cli,
        id: model.unwrap_or(UNSAID).to_owned(),
        effort,
    }
}

/// Every session `events` opened, in order, each with the model its CLI said last.
fn sessions<'e>(events: impl IntoIterator<Item = &'e Event>) -> Vec<Ran<'e>> {
    let mut ran: Vec<Ran<'e>> = Vec::new();
    for event in events {
        match &event.body {
            EventBody::SessionOpened {
                session,
                task,
                node,
                visit,
                provider,
                model,
                model_name,
                cli,
                effort,
                review_role,
                runner_name,
                ..
            } => {
                let unsaid = by_its_rule(provider, *cli, None, effort.clone());
                ran.push(Ran {
                    session,
                    turn: Turn {
                        step: node,
                        visit: *visit,
                        task: task.as_ref(),
                        role: review_role.as_ref(),
                    },
                    runner: runner_name.as_ref(),
                    model: if model == UNSAID {
                        unsaid
                    } else {
                        ExactModel {
                            id: model.clone(),
                            name: model_name.clone().unwrap_or_else(|| name_of(*cli, model)),
                            ..unsaid
                        }
                    },
                });
            }
            EventBody::SessionModelResolved { session, model } => {
                let of_session = ran.iter_mut().rev().find(|ran| ran.session == session);
                if let Some(ran) = of_session.filter(|ran| ran.model.id != *model) {
                    ran.model.name = name_of(ran.model.cli, model);
                    ran.model.id.clone_from(model);
                }
            }
            _ => {}
        }
    }
    ran
}

/// What people call the model each session of `events` ran.
pub(crate) fn models_run<'e>(
    events: impl IntoIterator<Item = &'e Event>,
) -> BTreeMap<SessionId, ExactModel> {
    let ran = sessions(events).into_iter();
    ran.map(|ran| (ran.session.clone(), ran.model)).collect()
}

/// The sessions of `events` that run in place of another one, whose account could not go on.
pub(crate) fn takeovers(events: &[Event]) -> BTreeMap<SessionId, TookOverView> {
    let ran = sessions(events);
    let find = |session: &SessionId| ran.iter().find(|ran| ran.session == session);
    let mut lost: BTreeMap<Turn<'_>, (&Ran<'_>, &SessionFailureCause)> = BTreeMap::new();
    let mut takeovers = BTreeMap::new();
    for event in events {
        match &event.body {
            EventBody::SessionLost {
                session,
                refusal: Some(cause),
                ..
            } => {
                if let Some(ran) = find(session) {
                    lost.insert(ran.turn, (ran, cause));
                }
            }
            EventBody::SessionOpened { session, .. } => {
                let Some(ran) = find(session) else {
                    continue;
                };
                let before = lost.get(&ran.turn);
                if let Some((first, cause)) = before.filter(|(lost, _)| lost.runner != ran.runner) {
                    let view = TookOverView {
                        from: first.model.name.clone(),
                        because: could_not_go_on(cause).to_owned(),
                    };
                    takeovers.insert(session.clone(), view);
                }
            }
            _ => {}
        }
    }
    takeovers
}

/// What people read each session of `events` ran, with why for one that took over from another:
/// `GPT 6.2 Sol · Medium, because Haiku 5.5 ran out of quota`.
pub(crate) fn models_in_words(events: &[Event]) -> BTreeMap<SessionId, String> {
    let took_over = takeovers(events);
    let ran = models_run(events).into_iter().map(|(session, model)| {
        let words = model.to_string();
        let words = match took_over.get(&session) {
            Some(before) => before.after(&words),
            None => words,
        };
        (session, words)
    });
    ran.collect()
}

/// Why a model could not go on, to read after its name.
fn could_not_go_on(cause: &SessionFailureCause) -> &'static str {
    match cause {
        SessionFailureCause::QuotaExhausted => "ran out of quota",
        SessionFailureCause::RefusedAuthentication | SessionFailureCause::RefusedModel => {
            "is not available on this account"
        }
        _ => "could not start",
    }
}

/// The sessions a visit of `node`, at `step`, opens in the run of `state`, each with the model it
/// starts with.
pub(crate) fn seat_views(
    step: &NodePath,
    node: &Node,
    defaults: &WorkflowDefaults,
    state: &RunState,
) -> Vec<SeatView> {
    let seats = seats(node, defaults, &state.config);
    let loads = loads(node, defaults, &state.config);
    let view = |seat: Seat| {
        let (model, picked) = start_of(step, loads, &seat, state)?;
        Some(SeatView {
            cli: model.cli,
            model: model.to_string(),
            role: seat.role,
            runner: seat.runner,
            picked,
        })
    };
    seats.into_iter().filter_map(view).collect()
}

/// What `seat` of `step`, whose sessions load `loads`, starts with in the run of `state`, called
/// by its rule when nothing says the version, and whether a person picked it.
fn start_of(
    step: &NodePath,
    loads: LoadsPolicy,
    seat: &Seat,
    state: &RunState,
) -> Option<(ExactModel, bool)> {
    let (models, config) = (&state.models, &state.config);
    let picked = models.picked_for(step, seat);
    if let Some(exact) = picked.or_else(|| models.fixed(config, loads, &seat.runner)) {
        return Some((exact.clone(), picked.is_some()));
    }
    let candidates = models.candidates(config, loads, step, seat);
    let first = candidates.into_iter().next()?;
    let cli = KnownCli::lookup(first.provider.as_str());
    let model = by_its_rule(&first.provider, cli, first.model.as_deref(), first.effort);
    Some((model, false))
}

/// What `runner`, whose provider runs `cli`, asks for: `Latest Opus · High`.
pub(crate) fn rule_in_words(runner: &RunnerConfig, cli: Option<KnownCli>) -> String {
    let (model, effort) = (runner.model.as_deref(), runner.effort.clone());
    by_its_rule(&runner.provider, cli, model, effort).to_string()
}

/// The reviews of `step` that still count for the commit the run of `state` is at: which session
/// made the last one of each reviewer. A visit that finished took its own with it.
pub(crate) fn reviews_done<'e>(
    events: &'e [Event],
    state: &RunState,
    step: &NodePath,
) -> BTreeMap<&'e RunnerName, &'e SessionId> {
    let visit = state.nodes.get(step).map(|node| node.visits);
    let mut done = BTreeMap::new();
    let mut contract: Option<&Digest> = None;
    for event in events.iter().rev() {
        match &event.body {
            EventBody::NodeFinished {
                node, visit: of, ..
            } if node == step && Some(*of) != visit => break,
            EventBody::ReviewCompleted {
                node,
                role,
                session,
                candidate,
                contract: read,
                ..
            } if node == step => {
                if *candidate != state.head_commit || contract.is_some_and(|other| other != read) {
                    break;
                }
                contract = Some(read);
                done.entry(role).or_insert(session);
            }
            _ => {}
        }
    }
    done
}

/// What each reviewer of `step` whose review still counts ran.
pub(crate) fn reviewers_that_ran(
    events: &[Event],
    state: &RunState,
    step: &NodePath,
) -> BTreeMap<RunnerName, ExactModel> {
    let ran = sessions(events);
    let model = |session: &SessionId| {
        let of_session = ran.iter().find(|ran| ran.session == session);
        of_session.map(|ran| ran.model.clone())
    };
    let done = reviews_done(events, state, step).into_iter();
    done.filter_map(|(role, session)| Some((role.clone(), model(session)?)))
        .collect()
}

/// The step a resume of the run of `state` goes on with: the one a provider's limit reached, whose
/// failure a person answered by stopping, that failed last with nothing to take its place, or
/// whose session the stop cut. `None` for a run that goes on, and for one that stopped between two
/// sessions or while a failed step waits for its answer.
pub(crate) fn stopped_step(events: &[Event], state: &RunState) -> Option<NodePath> {
    let answered = |step: &NodePath| !failure_waits(state, step);
    match state.stop_reason.as_ref()? {
        StopReason::ProviderLimit { .. } => limited_step(events),
        // It needs a grant to go on, whatever its model.
        StopReason::Cap { .. } => failed_step(events, state).filter(answered),
        StopReason::Person | StopReason::EngineFault { .. } => failed_step(events, state)
            .filter(answered)
            .or_else(|| cut_step(events, state).filter(answered)),
    }
}

/// The failed steps of the run of `state` whose question a person has not answered.
pub(crate) fn failures_that_wait(state: &RunState) -> impl Iterator<Item = &NodePath> {
    let open = state.open_decisions.values();
    open.filter(|open| open.kind == DecisionKind::Failure)
        .map(|open| &open.node)
}

/// Whether the failure of `step`, or of the call it runs in, waits for its answer. A resume goes
/// back to that question, whose `retry` takes the model.
fn failure_waits(state: &RunState, step: &NodePath) -> bool {
    failures_that_wait(state).any(|asked| asked == step || step.strip_prefix(asked).is_some())
}

fn limited_step(events: &[Event]) -> Option<NodePath> {
    let of_turn = |event: &Event| match &event.body {
        EventBody::TurnFinished { session, .. } => Some(session.clone()),
        _ => None,
    };
    let last = events.iter().rev().find_map(of_turn)?;
    let ran = sessions(events);
    let of_session = ran.iter().find(|ran| *ran.session == last);
    of_session.map(|ran| ran.turn.step.clone())
}

/// The step of the last session, while its visit is not over and no question holds it.
fn cut_step(events: &[Event], state: &RunState) -> Option<NodePath> {
    let ran = sessions(events);
    let Ran { session, turn, .. } = ran.last()?;
    let visit = state.nodes.get(turn.step)?.last_finished_visit;
    let goes_on = visit != Some(turn.visit) && !state.parked_sessions.contains_key(*session);
    goes_on.then(|| turn.step.clone())
}

fn failed_step(events: &[Event], state: &RunState) -> Option<NodePath> {
    if let Some(step) = failure_answered_by_stopping(events) {
        return Some(step.clone());
    }
    let mut failed = events.iter().rev().filter_map(|event| match &event.body {
        EventBody::NodeFailed { node, .. } => Some(node),
        _ => None,
    });
    let last = failed.next()?;
    // A call fails right after the step it called, which is the one to go on with.
    let called = failed.find(|node| node.strip_prefix(last).is_some());
    let still = |node: &&NodePath| {
        let state = state.nodes.get(*node);
        state.is_some_and(|node| node.last_failed.is_some())
    };
    called.filter(still).or(Some(last).filter(still)).cloned()
}

/// The step whose failure decision a person answered with `stop`, when nothing ran since.
fn failure_answered_by_stopping(events: &[Event]) -> Option<&NodePath> {
    let mut before = events.iter().rev();
    let stopped = before.find_map(|event| match &event.body {
        EventBody::NodeStarted { .. } => Some(None),
        EventBody::DecisionResolved {
            decision, option, ..
        } => Some((option.as_str() == "stop").then_some(decision)),
        _ => None,
    })??;
    before.find_map(|event| match &event.body {
        EventBody::DecisionOpened {
            decision,
            decision_kind: DecisionKind::Failure,
            node,
            ..
        } if decision == stopped => Some(node),
        _ => None,
    })
}

/// The session `node`, at `step`, failed on in the run of `state`: what a retry can run on
/// another model. `None` for a step that opens no session. Each provider has the name its list
/// has under `host`, to be found among the models to pick from.
pub(crate) fn stopped_on(
    step: &NodePath,
    node: &Node,
    defaults: &WorkflowDefaults,
    events: &[Event],
    state: &RunState,
    host: &HostConfig,
) -> Option<StoppedSessionView> {
    let seats = seats(node, defaults, &state.config);
    let loads = loads(node, defaults, &state.config);
    let visit = state.nodes.get(step).map_or(0, |node| node.visits);
    let ran = sessions(events);
    let finished = reviewers_that_ran(events, state, step);
    let still_owed =
        |role: Option<&RunnerName>| role.is_none_or(|role| !finished.contains_key(role));
    let last = ran
        .iter()
        .rev()
        .find(|ran| ran.turn.step == step && ran.turn.visit == visit && still_owed(ran.turn.role));
    let role = last.and_then(|ran| ran.turn.role);
    let seat = seats
        .iter()
        .find(|seat| match role {
            Some(role) => seat.role == *role,
            None => still_owed(Some(&seat.role)),
        })
        .or(seats.first())?;
    let start = |seat: &Seat| Some(by_its_list(host, &start_of(step, loads, seat, state)?.0));
    let (provider, model) = match last {
        Some(ran) => (ran.model.provider.clone(), ran.known()),
        None => {
            let candidates = state.models.candidates(&state.config, loads, step, seat);
            let first = candidates.first()?;
            let known = first.name.is_some().then(|| start(seat)).flatten();
            (host.launches_as(&first.provider), known)
        }
    };
    let others = seats.iter().filter(|other| other.role != seat.role);
    let others = others.filter_map(|other| {
        let ran = finished.get(&other.role).cloned();
        ran.or_else(|| start(other))
    });
    let distinct = distinct(&node.kind);
    let is_one_of_several = seat.role != seat.runner && distinct.is_some();
    Some(StoppedSessionView {
        step: step.clone(),
        runner: seat.runner.clone(),
        role: is_one_of_several.then(|| seat.role.clone()),
        provider,
        model,
        refused: refused_models(events),
        distinct: distinct.map(|by| DistinctFrom {
            by,
            others: others.collect(),
        }),
    })
}

/// The models whose last session in `events` was refused by its provider, which does not have
/// them for the account.
fn refused_models(events: &[Event]) -> Vec<ExactModel> {
    let refusals = events.iter().filter_map(|event| match &event.body {
        EventBody::SessionLost {
            session,
            refusal: Some(SessionFailureCause::RefusedModel),
            ..
        } => Some(session),
        _ => None,
    });
    let refusals: BTreeSet<&SessionId> = refusals.collect();
    let mut refused: Vec<ExactModel> = Vec::new();
    for ran in sessions(events) {
        let Some(model) = ran.known() else {
            continue;
        };
        refused.retain(|it| (&it.provider, &it.id) != (&model.provider, &model.id));
        if refusals.contains(ran.session) {
            refused.push(model);
        }
    }
    refused
}

/// What a person reads when an account without quota fails a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutOfQuota {
    /// `Claude Code ran out of quota`
    pub(crate) account: String,
    /// What the step was using, why nothing took over and what a person can do.
    pub(crate) step: String,
}

impl fmt::Display for OutOfQuota {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\n{}", self.account, self.step)
    }
}

/// The account behind the last failure of `step` in `events`, when it has no quota left. For the
/// account of a fallback, why the step was on it comes first. `None` when no session of that
/// visit says so.
pub(crate) fn out_of_quota(events: &[Event], step: &NodePath) -> Option<OutOfQuota> {
    let state = events.iter().fold(RunState::default(), fold);
    let visit = state.nodes.get(step)?.visits;
    let ran = sessions(events);
    let refused = |event: &Event| match &event.body {
        EventBody::SessionLost {
            session,
            refusal: Some(SessionFailureCause::QuotaExhausted),
            ..
        } => {
            let mut of_visit = ran
                .iter()
                .filter(|ran| ran.turn.step == step && ran.turn.visit == visit);
            of_visit.find(|ran| ran.session == session)
        }
        _ => None,
    };
    let last = events.iter().rev().find_map(refused)?;
    // The one the others of its chain took over from is the account a person knows about.
    let first = |event: &Event| refused(event).filter(|ran| ran.turn == last.turn);
    let out = events.iter().find_map(first)?;
    let account = provider_name(&out.model.provider, out.model.cli);
    let model = if out.model.id == UNSAID {
        "its default model"
    } else {
        &out.model.name
    };
    let runner = out.runner?;
    let falls_back = |name: &RunnerName| {
        let runner = state.config.runners.get(name);
        runner.is_some_and(|runner| !runner.fallback.is_empty())
    };
    let tried = ran.iter().filter(|ran| ran.turn == out.turn).count();
    let was = if let Some(before) = takeovers(events).get(out.session) {
        let TookOverView { from, because } = before;
        format!("went on with {model} because {from} {because}")
    } else if !falls_back(runner) {
        format!("was using {model}, and {runner} has no fallback")
    } else if tried > 1 {
        format!("was using {model}, and its fallbacks could not go on either")
    } else {
        format!("was using {model}")
    };
    Some(OutOfQuota {
        account: format!("{account} ran out of quota"),
        step: format!("The {step} step {was}. Wait and retry, or go on with another model."),
    })
}
