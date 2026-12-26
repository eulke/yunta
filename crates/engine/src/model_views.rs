//! What people read about the models of a live run: what each step starts with, which session
//! took over from another, and the one a run cannot go on with.
//!
//! [`SessionModels`] is the one reading of what a session runs, live and from the log. What a
//! person picked never changes by itself, so a session goes by its own model, the one it was
//! asked to run. The one its CLI put in its place is said beside it, and it is the one a review,
//! a spend and a loss are counted on.
//!
//! A view names what a session ran from the session's own record, and what a step starts with
//! from [`RunModels::candidates`](yunta_domain::model::RunModels::candidates), the reading its
//! launch uses. Why a session handed its work over comes from the cause its loss recorded, never
//! from the text of the CLI.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::config::{provider_name, HostConfig, KnownCli, LoadsPolicy, RunnerConfig};
use yunta_domain::event::{
    DecisionKind, Event, EventBody, Failure, SessionFailureCause, StopReason,
};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{Digest, NodePath, OutputName, ProviderId, RunnerName, SessionId, TaskId};
use yunta_domain::model::{name_of, same_model, ExactModel, ModelRule, ProviderModels};
use yunta_domain::session_model::SessionModel;
use yunta_domain::workflow::{Node, Seat, WorkflowDefaults};
use yunta_protocol::views::{Distinct, DistinctFrom, SeatView, StoppedSessionView, TookOverView};

use crate::execution::by_its_list;
use crate::reach::{distinct, loads, seats};

/// What a session records as its model when it leaves it to its CLI.
pub(crate) const UNSAID: &str = "auto";

/// A session as the run recorded it.
#[derive(Clone)]
struct Ran<'e> {
    session: &'e SessionId,
    /// The visit of a step it worked for. A fallback takes over within one.
    turn: Turn<'e>,
    runner: Option<&'e RunnerName>,
    /// The provider, the ID and the level it was opened with. The list of a runner can put
    /// several models in its place.
    asked: (&'e ProviderId, &'e str, Option<&'e str>),
    model: SessionModel,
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
    /// Its own model, which a plain retry launches again. `None` while nobody says which it is.
    fn known(&self) -> Option<ExactModel> {
        let own = self.model.own();
        (own.id != UNSAID).then(|| own.clone())
    }
}

/// The model of each session, read from the events of a run one after another. In between, it
/// says what each one ran at that moment.
#[derive(Debug, Default)]
pub(crate) struct SessionModels(BTreeMap<SessionId, SessionModel>);

impl SessionModels {
    pub(crate) fn read(&mut self, body: &EventBody) {
        match body {
            EventBody::SessionOpened {
                session,
                provider,
                model,
                model_name,
                cli,
                effort,
                ..
            } => {
                let unsaid = by_its_rule(provider, *cli, None, effort.clone());
                let asked = if model == UNSAID {
                    unsaid
                } else {
                    ExactModel {
                        id: model.clone(),
                        name: model_name.clone().unwrap_or_else(|| name_of(*cli, model)),
                        ..unsaid
                    }
                };
                self.0.insert(session.clone(), SessionModel::asked(asked));
            }
            EventBody::SessionModelResolved { session, said } => {
                if let Some(model) = self.0.get_mut(session) {
                    model.hears(said);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn of(&self, session: &SessionId) -> Option<&SessionModel> {
        self.0.get(session)
    }

    pub(crate) fn take(&mut self, session: &SessionId) -> Option<SessionModel> {
        self.0.remove(session)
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

/// Every session `events` opened, in order, each with its model.
fn sessions(events: &[Event]) -> Vec<Ran<'_>> {
    let mut models = models_run(events);
    let opened = events.iter().filter_map(|event| match &event.body {
        EventBody::SessionOpened {
            session,
            task,
            node,
            visit,
            review_role,
            runner_name,
            provider,
            model,
            effort,
            ..
        } => Some(Ran {
            session,
            turn: Turn {
                step: node,
                visit: *visit,
                task: task.as_ref(),
                role: review_role.as_ref(),
            },
            runner: runner_name.as_ref(),
            asked: (provider, model, effort.as_deref()),
            model: models.take(session)?,
        }),
        _ => None,
    });
    opened.collect()
}

/// The model of each session of `events`, as the last of them leaves it.
pub(crate) fn models_run<'e>(events: impl IntoIterator<Item = &'e Event>) -> SessionModels {
    let mut models = SessionModels::default();
    for event in events {
        models.read(&event.body);
    }
    models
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
                let next = |(lost, _): &&(&Ran<'_>, _)| {
                    (lost.runner, lost.asked) != (ran.runner, ran.asked)
                };
                if let Some((first, cause)) = before.filter(next) {
                    takeovers.insert(session.clone(), handed_over(&first.model, cause));
                }
            }
            _ => {}
        }
    }
    takeovers
}

/// Which model of `lost`, a session that `cause` ended, could not go on. When its CLI had moved
/// to one the organization does not allow, what people need to know is why it moved.
fn handed_over(lost: &SessionModel, cause: &SessionFailureCause) -> TookOverView {
    let disallowed = matches!(cause, SessionFailureCause::DisallowedModel { .. });
    let moved = lost.last_stand_in().filter(|_| disallowed);
    if let Some((moved, why)) = moved.and_then(|moved| Some((moved, moved.because?))) {
        return TookOverView {
            from: moved.from.clone(),
            because: why.words().to_owned(),
        };
    }
    let lost = moved.map_or_else(|| lost.now(), |moved| &moved.model);
    TookOverView {
        from: lost.name.clone(),
        because: could_not_go_on(cause).to_owned(),
    }
}

/// Why a model could not go on, to read after its name.
fn could_not_go_on(cause: &SessionFailureCause) -> &'static str {
    match cause {
        SessionFailureCause::QuotaExhausted => "ran out of quota",
        SessionFailureCause::RefusedAuthentication | SessionFailureCause::RefusedModel => {
            "is not available on this account"
        }
        SessionFailureCause::DisallowedModel { .. } => "is not allowed by the organization",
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

/// A finished review of a step.
#[derive(Clone)]
pub(crate) struct Review<'e> {
    pub(crate) role: &'e RunnerName,
    pub(crate) session: &'e SessionId,
    pub(crate) candidate: &'e str,
    pub(crate) contract: &'e Digest,
    pub(crate) outputs: &'e BTreeMap<OutputName, serde_json::Value>,
    /// The one that ran when it was done.
    pub(crate) model: ExactModel,
    /// Whether its CLI put that one in the place of the reviewer's own.
    pub(crate) moved: bool,
}

/// The reviews of a step that count beside each other.
pub(crate) struct Reviews<'e> {
    pub(crate) counted: Vec<Review<'e>>,
    /// Why a review is made again: its reviewer ended on the model of another one, and the step
    /// asks for different models.
    pub(crate) alike: Option<String>,
}

/// Every review of the visit `visit` of `step` in `events`, in the order they were done, and the
/// ones a failed visit before it left. A visit that finished took its own with it.
pub(crate) fn reviews_of<'e>(
    events: &'e [Event],
    step: &NodePath,
    visit: Option<u32>,
) -> Vec<Review<'e>> {
    let mut models = SessionModels::default();
    let mut reviews = Vec::new();
    for event in events {
        models.read(&event.body);
        match &event.body {
            EventBody::NodeFinished {
                node, visit: of, ..
            } if node == step && Some(*of) != visit => reviews.clear(),
            EventBody::ReviewCompleted {
                node,
                role,
                session,
                candidate,
                contract,
                outputs,
                ..
            } if node == step => {
                if let Some(model) = models.of(session) {
                    reviews.push(Review {
                        role,
                        session,
                        candidate,
                        contract,
                        outputs,
                        model: model.now().clone(),
                        moved: model.stand_in().is_some(),
                    });
                }
            }
            _ => {}
        }
    }
    reviews
}

impl<'e> Reviews<'e> {
    /// The ones that count of `reviews`, which are in the order they were done: the last of each
    /// reviewer, and one of two that `distinct` says must not share a model and do. The first
    /// counts, except that a reviewer whose CLI moved goes after the one that ran its own model:
    /// that one would run it again.
    pub(crate) fn that_count(reviews: Vec<Review<'e>>, distinct: Option<Distinct>) -> Self {
        let mut last: Vec<Review<'e>> = Vec::new();
        for review in reviews {
            last.retain(|before| before.role != review.role);
            last.push(review);
        }
        last.sort_by_key(|review| review.moved);
        let mut these = Self {
            counted: Vec::new(),
            alike: None,
        };
        for review in last {
            let shares = |other: &&Review<'_>| {
                let (one, other) = (&review.model, &other.model);
                is_one_model((one.cli, &one.id), (other.cli, &other.id))
            };
            let must_differ = distinct == Some(Distinct::Model);
            let same = these.counted.iter().find(shares).filter(|_| must_differ);
            if let Some(first) = same {
                these.alike.get_or_insert(format!(
                    "{} and {} both ran on {}, and this step asks for different models.",
                    first.role, review.role, first.model.name
                ));
            } else {
                these.counted.push(review);
            }
        }
        these
    }

    /// What each reviewer whose review counts ran.
    pub(crate) fn models(&self) -> BTreeMap<RunnerName, ExactModel> {
        let counted = self.counted.iter();
        counted
            .map(|review| (review.role.clone(), review.model.clone()))
            .collect()
    }
}

/// Whether two IDs, each of a provider of the CLI beside it, are one model, so that two reviewers
/// cannot have one each. An agent that runs a model of Claude Code or Codex writes its ID as they
/// do, so either CLI can tell.
pub(crate) fn is_one_model(
    (one_cli, one): (Option<KnownCli>, &str),
    (other_cli, other): (Option<KnownCli>, &str),
) -> bool {
    let says_so = |cli| same_model(cli, one, other) == Some(true);
    says_so(one_cli) || says_so(other_cli)
}

/// The reviews of `step`, whose reviewers must not share what `distinct` says, that still count
/// for the commit the run of `state` is at.
pub(crate) fn reviews_done<'e>(
    events: &'e [Event],
    state: &RunState,
    step: &NodePath,
    distinct: Option<Distinct>,
) -> Reviews<'e> {
    let visit = state.nodes.get(step).map(|node| node.visits);
    let mut reviews = reviews_of(events, step, visit);
    // The last one tells which inputs count, and an older one on others counts no more.
    let contract = reviews.last().map(|last| last.contract);
    let is_old = |review: &Review<'_>| {
        review.candidate != state.head_commit || Some(review.contract) != contract
    };
    let current = reviews.iter().rposition(is_old).map_or(0, |at| at + 1);
    Reviews::that_count(reviews.split_off(current), distinct)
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
    let distinct = distinct(&node.kind);
    let finished = reviews_done(events, state, step, distinct).models();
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
        Some(ran) => (ran.model.own().provider.clone(), ran.known()),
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

/// Why `step` failed last in `events` when two of its reviews are by one model. `None` when it
/// failed on anything else.
pub(crate) fn reviews_alike(events: &[Event], step: &NodePath) -> Option<String> {
    let state = events.iter().fold(RunState::default(), fold);
    let Some(Failure::Guards { red }) = &state.nodes.get(step)?.last_failed else {
        return None;
    };
    let alike = reviews_done(events, &state, step, Some(Distinct::Model)).alike?;
    red.contains(&alike).then_some(alike)
}

/// What a person reads when the last failure of `step` in `events` is an account without quota:
/// the account, then what the step was using and why nothing took over. When the account is that
/// of a fallback, why the step was on it comes first. `None` when no session of that visit says
/// so.
pub(crate) fn out_of_quota(events: &[Event], step: &NodePath) -> Option<String> {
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
    let ran_out = out.model.now();
    let account = provider_name(&ran_out.provider, ran_out.cli);
    let model = if ran_out.id == UNSAID {
        "its default model"
    } else {
        &ran_out.name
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
    Some(format!(
        "{account} ran out of quota\nThe {step} step {was}. Wait and retry, or go on with another model."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reviewer whose CLI moved can still run its own model, and the other one already did,
    /// so the order they were done in only tells between two that moved.
    ///
    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/live_models.rs`
    #[test]
    fn of_two_reviews_by_one_model_the_one_whose_cli_moved_is_made_again() {
        let [logic, style] = ["logic", "style"].map(|role| RunnerName::parse(role).unwrap());
        let session = SessionId::from_parts(20, 7);
        let contract = Digest::of_bytes(b"inputs");
        let outputs = BTreeMap::new();
        for (done, again) in [
            ([(&logic, true), (&style, false)], &logic),
            ([(&style, false), (&logic, true)], &logic),
            ([(&logic, true), (&style, true)], &style),
        ] {
            let reviews = done.map(|(role, moved)| Review {
                role,
                session: &session,
                candidate: "head",
                contract: &contract,
                outputs: &outputs,
                model: ExactModel {
                    provider: ProviderId::parse("claude").unwrap(),
                    cli: Some(KnownCli::Claude),
                    id: "claude-haiku-5-5".to_owned(),
                    name: "Haiku 5.5".to_owned(),
                    effort: None,
                },
                moved,
            });
            let count = |distinct| Reviews::that_count(reviews.to_vec(), distinct);
            let differ = count(Some(Distinct::Model));
            let counted: Vec<_> = differ.counted.iter().map(|review| review.role).collect();
            assert_eq!(counted.len(), 1);
            assert_ne!(counted[0], again, "{done:?}");
            assert!(differ.alike.unwrap().contains(" both ran on Haiku 5.5"));
            assert_eq!(count(None).counted.len(), 2);
        }
    }

    #[test]
    fn a_model_is_one_whichever_cli_runs_it() {
        const CLAUDE: Option<KnownCli> = Some(KnownCli::Claude);
        const AGENT: Option<KnownCli> = Some(KnownCli::Antigravity);
        let haiku = "claude-haiku-5-5";
        for (one, other, same) in [
            ((CLAUDE, haiku), (AGENT, haiku), true),
            ((CLAUDE, "claude-haiku-5-5-20251001"), (AGENT, haiku), true),
            ((AGENT, haiku), (CLAUDE, "anthropic/claude-haiku-5-5"), true),
            ((CLAUDE, "claude-opus-5-6"), (AGENT, haiku), false),
            (
                (CLAUDE, haiku),
                (Some(KnownCli::Codex), "gpt-6.2-sol"),
                false,
            ),
            ((CLAUDE, haiku), (None, "corp-small"), false),
            ((None, "corp-small"), (None, "corp-small"), true),
        ] {
            assert_eq!(is_one_model(one, other), same, "{one:?} and {other:?}");
        }
    }
}
