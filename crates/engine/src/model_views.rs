//! What people read about the models of a live run: what each step starts with, which session
//! took over from another, and the one a run cannot go on with.
//!
//! [`SessionModels`] is the one reading of what a session runs, live and from the log. What a
//! person picked never changes by itself, so a session goes by its own model, the one it was
//! asked to run. The one its CLI put in its place is said beside it, and it is the one a spend and
//! a loss are counted on. A review is by every model that wrote part of it.
//!
//! A view names what a session ran from the session's own record, and what a step starts with
//! from [`RunModels::start`], the reading its launch uses. Why a session handed its work over
//! comes from the cause its loss recorded, never from the text of the CLI.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use yunta_domain::config::{
    provider_name, AgentProfile, AgentProfileIcon, HostConfig, KnownCli, LoadsPolicy, RunConfig,
};
use yunta_domain::event::{DecisionKind, Event, EventBody, SessionFailureCause, StopReason};
use yunta_domain::fold::{fold, RunState};
use yunta_domain::id::{AgentName, Digest, NodePath, OutputName, ProviderId, SessionId, TaskId};
use yunta_domain::model::{name_of, same_model, ExactModel, ModelRule, ProviderModels, RunModels};
use yunta_domain::relay::{conversations, Figure, SessionFacts, SessionRecord};
use yunta_domain::session_model::{RelayCause, SessionModel, StandInView, TookOverView};
use yunta_domain::workflow::{Node, Seat, WorkflowDefaults};
use yunta_protocol::views::{Distinct, DistinctFrom, SeatView, StoppedSessionView};

use crate::model_lists::OfferedModels;
use crate::reach::{distinct, loads, seats};
use crate::session_links::{SessionLinks, Work};

/// What a session records as its model when it leaves it to its CLI.
pub(crate) const UNSAID: &str = "auto";

/// A session as the run recorded it.
#[derive(Clone)]
struct Ran<'e> {
    session: &'e SessionId,
    work: Work<'e>,
    visit: u32,
    agent_profile: Option<&'e AgentName>,
    /// The model and the level its CLI was launched with, or [`UNSAID`].
    asked: (&'e str, Option<&'e str>),
    model: SessionModel,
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
                let name = model_name.as_deref();
                let asked = asked_model(provider, *cli, model, name, effort.clone());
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

/// The model that a session is asked to run, as its opening records it: `model` is [`UNSAID`]
/// when it leaves it to its CLI.
pub(crate) fn asked_model(
    provider: &ProviderId,
    cli: Option<KnownCli>,
    model: &str,
    name: Option<&str>,
    effort: Option<String>,
) -> ExactModel {
    let unsaid = by_its_rule(provider, cli, None, effort);
    if model == UNSAID {
        return unsaid;
    }
    ExactModel {
        id: model.to_owned(),
        name: name.map_or_else(|| name_of(cli, model), str::to_owned),
        ..unsaid
    }
}

/// What `model`, as an agent profile writes it, stands for while nothing says the version: it is called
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
            visit,
            agent_profile_name,
            model,
            effort,
            ..
        } => Some(Ran {
            session,
            work: Work::opened(&event.body)?.1,
            visit: *visit,
            agent_profile: agent_profile_name.as_ref(),
            asked: (model, effort.as_deref()),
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

/// Why each session of `events` that handed its work over could not go on.
fn handed_over(events: &[Event]) -> BTreeMap<&SessionId, &SessionFailureCause> {
    let lost = events.iter().filter_map(|event| match &event.body {
        EventBody::SessionLost {
            session,
            refusal: Some(cause),
            ..
        } if cause.hands_over() => Some((session, cause)),
        _ => None,
    });
    lost.collect()
}

/// How a session came to do its work, when it goes on with the one of another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WentOn {
    /// The session whose work it goes on with.
    pub(crate) from: SessionId,
    /// The model that could not go on, when that session handed its work over.
    pub(crate) took_over: Option<TookOverView>,
}

/// The sessions of `events` that go on with the work of another one.
pub(crate) fn sessions_that_went_on(events: &[Event]) -> BTreeMap<SessionId, WentOn> {
    let (links, models) = (SessionLinks::of(events), models_run(events));
    let handed_over = handed_over(events);
    let went_on = links.iter().map(|(session, before)| {
        let took_over = models.of(before).zip(handed_over.get(before));
        let took_over = took_over.map(|(lost, cause)| could_not_go_on(lost, cause));
        let from = before.clone();
        (session.clone(), WentOn { from, took_over })
    });
    went_on.collect()
}

/// Who does the work of a session, as people read it in the row of its visit:
/// `builder · Opus 5.6 → GPT 6.3 Astra`.
#[derive(Debug, Clone)]
pub(crate) struct Worker {
    /// Which reviewer it is, or the agent profile that its conversation began with.
    pub(crate) role: String,
    /// The model its conversation began with and who answers, as this session leaves it.
    pub(crate) figure: Figure,
}

impl fmt::Display for Worker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} · {}", self.role, self.figure.names())
    }
}

/// A session of a log, as a relay reads it.
struct Recorded<'e> {
    ran: Ran<'e>,
    went_on: Option<WentOn>,
    stand_in: Option<StandInView>,
    earlier_stand_ins: Vec<StandInView>,
}

impl SessionRecord for Recorded<'_> {
    fn facts(&self) -> SessionFacts<'_> {
        let own = self.ran.model.own();
        let went_on = self.went_on.as_ref();
        SessionFacts {
            id: self.ran.session,
            goes_on_from: went_on.map(|it| &it.from),
            node: self.ran.work.step,
            task: self.ran.work.task.map(TaskId::as_str),
            role: self.ran.work.role.map(AgentName::as_str),
            provider: own.provider.as_str(),
            cli: own.cli,
            model: &own.id,
            model_name: &own.name,
            effort: own.effort.as_deref(),
            took_over: went_on.and_then(|it| it.took_over.as_ref()),
            stand_in: self.stand_in.as_ref(),
            earlier_stand_ins: &self.earlier_stand_ins,
        }
    }
}

/// Who does the work of each session of `events`.
pub(crate) fn workers(events: &[Event]) -> BTreeMap<SessionId, Worker> {
    let config = events.iter().find_map(|event| match &event.body {
        EventBody::RunCreated { config, .. } => Some(config),
        _ => None,
    });
    let mut went_on = sessions_that_went_on(events);
    let recorded = sessions(events).into_iter().map(|ran| Recorded {
        went_on: went_on.remove(ran.session),
        stand_in: ran.model.stand_in_view(),
        earlier_stand_ins: ran.model.earlier_views(),
        ran,
    });
    let recorded: Vec<_> = recorded.collect();
    let mut workers = BTreeMap::new();
    for conversation in conversations(&recorded) {
        let first = &conversation.first().ran;
        let agent_profile = first.work.role.or_else(|| {
            first
                .agent_profile
                .map(|id| config.map_or(id, |cfg| cfg.agent_profile_label(id)))
        });
        let provider = first.model.own().provider.as_str();
        let role = agent_profile.map_or(provider, AgentName::as_str);
        for so_far in conversation.as_it_grew() {
            let last = &so_far.last().ran;
            let worker = Worker {
                role: role.to_owned(),
                figure: so_far.figure_in(|it| it.ran.visit == last.visit),
            };
            workers.insert(last.session.clone(), worker);
        }
    }
    workers
}

/// Which model of `lost`, a session that `cause` ended, could not go on. When its CLI tried to go
/// on with one the organization does not allow, what people need to know is why it moved.
fn could_not_go_on(lost: &SessionModel, cause: &SessionFailureCause) -> TookOverView {
    let ran = &lost.now().name;
    let (from, because) = match cause {
        SessionFailureCause::DisallowedModel { stand_in, .. } => {
            let forbidden = (&stand_in.model_name, RelayCause::NotAllowed);
            // One that ran until the organization forbade it is itself who could not go on.
            let moved = stand_in.because.filter(|_| stand_in.model_name != *ran);
            moved.map_or(forbidden, |because| (&stand_in.from, because))
        }
        _ => (ran, RelayCause::from(cause)),
    };
    TookOverView {
        from: from.clone(),
        because,
    }
}

/// A bare provider has no agent profile icon.
pub(crate) fn agent_profile_icon(state: &RunState, name: &AgentName) -> Option<AgentProfileIcon> {
    state.config.agent_profiles.get(name)?.icon
}

/// The sessions a visit of `node`, at `step`, opens in the run of `state`, each with the model it
/// starts with.
pub(crate) fn seat_views(
    step: &NodePath,
    node: &Node,
    defaults: &WorkflowDefaults,
    state: &RunState,
) -> Vec<SeatView> {
    let seats = seats(step, node, defaults, &state.config, &state.taken_seats);
    let loads = loads(node, defaults, &state.config);
    let view = |seat: Seat| {
        let (model, picked) = start_of(step, loads, &seat, &state.models, &state.config)?;
        Some(SeatView {
            binding: seat.binding,
            cli: model.cli,
            model: model.to_string(),
            role: seat.role,
            icon: agent_profile_icon(state, &seat.agent_profile),
            agent_profile: state
                .config
                .agent_profile_label(&seat.agent_profile)
                .clone(),
            picked,
        })
    };
    seats.into_iter().filter_map(view).collect()
}

/// What `seat` of `step`, whose sessions load `loads`, starts with in a run of `config` with
/// `models`, called by its rule when nothing says the version, and whether a person picked it.
pub(crate) fn start_of(
    step: &NodePath,
    loads: LoadsPolicy,
    seat: &Seat,
    models: &RunModels,
    config: &RunConfig,
) -> Option<(ExactModel, bool)> {
    let picked = models.picked_for(step, seat);
    if let Some(exact) = picked.or_else(|| models.fixed(config, loads, &seat.agent_profile)) {
        return Some((exact.clone(), picked.is_some()));
    }
    let first = models.start(config, loads, step, seat)?;
    let cli = KnownCli::lookup(first.provider.as_str());
    let model = by_its_rule(&first.provider, cli, first.model.as_deref(), first.effort);
    Some((model, false))
}

/// What `agent_profile`, whose provider runs `cli`, asks for: `Latest Opus · High`.
pub(crate) fn rule_in_words(agent_profile: &AgentProfile, cli: Option<KnownCli>) -> String {
    let (model, effort) = (agent_profile.model.as_deref(), agent_profile.effort.clone());
    by_its_rule(&agent_profile.provider, cli, model, effort).to_string()
}

/// A finished review of a step.
#[derive(Clone)]
pub(crate) struct Review<'e> {
    pub(crate) role: &'e AgentName,
    pub(crate) session: &'e SessionId,
    pub(crate) candidate: &'e str,
    pub(crate) contract: &'e Digest,
    pub(crate) outputs: &'e BTreeMap<OutputName, serde_json::Value>,
    /// Every model that wrote part of it, each once.
    pub(crate) models: Vec<ExactModel>,
    /// Whether its CLI put one of them in the place of the reviewer's own.
    pub(crate) moved: bool,
}

/// The reviews of a step that count beside each other.
pub(crate) struct Reviews<'e> {
    pub(crate) counted: Vec<Review<'e>>,
    /// Why a review is made again: a model wrote part of it and part of another one, and the step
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
    // Not the sessions whose CLI moved before their own model wrote anything.
    let mut own_wrote = BTreeSet::new();
    for event in events {
        models.read(&event.body);
        if let Some(writer) = writer_of(event) {
            let is_its_own = |model: &SessionModel| model.stand_in().is_none();
            if models.of(&writer).is_some_and(is_its_own) {
                own_wrote.insert(writer);
            }
        }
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
                    let own = own_wrote.contains(session).then_some(model.own());
                    let put_there = model.stand_in().into_iter().chain(model.earlier());
                    let put_there: Vec<_> = put_there.map(|it| &it.model).collect();
                    reviews.push(Review {
                        role,
                        session,
                        candidate,
                        contract,
                        outputs,
                        moved: !put_there.is_empty(),
                        models: own.into_iter().chain(put_there).cloned().collect(),
                    });
                }
            }
            _ => {}
        }
    }
    reviews
}

/// The session that wrote what `event` keeps, or whose turn it ends.
fn writer_of(event: &Event) -> Option<SessionId> {
    match &event.body {
        EventBody::TurnFinished { session, .. }
        | EventBody::DocumentAccepted {
            session: Some(session),
            ..
        } => Some(session.clone()),
        EventBody::FindingPosted { .. } => SessionId::parse(&event.actor.id).ok(),
        _ => None,
    }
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
            let wrote_too = |model: &&ExactModel| {
                let is_it =
                    |one: &ExactModel| is_one_model((one.cli, &one.id), (model.cli, &model.id));
                review.models.iter().any(is_it)
            };
            let shared = |other: &Review<'e>| {
                let model = other.models.iter().find(wrote_too)?;
                Some((other.role, model.name.clone()))
            };
            let must_differ = distinct == Some(Distinct::Model);
            let same = these.counted.iter().find_map(shared);
            if let Some((first, model)) = same.filter(|_| must_differ) {
                these.alike.get_or_insert(format!(
                    "both {first} and {} ran on {model}, and this step asks for different models.",
                    review.role
                ));
            } else {
                these.counted.push(review);
            }
        }
        these
    }

    /// What each reviewer whose review counts ran.
    pub(crate) fn models(&self) -> BTreeMap<AgentName, Vec<ExactModel>> {
        let counted = self.counted.iter();
        counted
            .map(|review| (review.role.clone(), review.models.clone()))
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
        StopReason::Person | StopReason::ProjectLimit(_) | StopReason::EngineFault { .. } => {
            failed_step(events, state)
                .filter(answered)
                .or_else(|| cut_step(events, state).filter(answered))
        }
    }
}

/// The step a resume of the run of `state` goes back to: the one it stopped on, or the one whose
/// question a person has yet to answer. `None` for a run that stopped between two sessions.
pub(crate) fn step_to_go_back_to(events: &[Event], state: &RunState) -> Option<NodePath> {
    stopped_step(events, state)
        .or_else(|| failed_step(events, state))
        .or_else(|| Some(open_session(events, state)?.work.step.clone()))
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
    of_session.map(|ran| ran.work.step.clone())
}

/// The step of the last session, while its visit is not over and no question holds it.
fn cut_step(events: &[Event], state: &RunState) -> Option<NodePath> {
    let last = open_session(events, state)?;
    let is_parked = state.parked_sessions.contains_key(last.session);
    (!is_parked).then(|| last.work.step.clone())
}

/// The last session, while its visit is not over.
fn open_session<'e>(events: &'e [Event], state: &RunState) -> Option<Ran<'e>> {
    let last = sessions(events).pop()?;
    let finished = state.nodes.get(last.work.step)?.last_finished_visit;
    (finished != Some(last.visit)).then_some(last)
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

/// What `node`, at `step`, failed on in the run of `state`, and what a plain retry of it starts
/// on: the first model of its line, whoever ran last. `None` for a step that opens no session.
/// Each model is as `offered` has it under `host`, to be found among the ones to pick from.
pub(crate) fn stopped_on(
    step: &NodePath,
    node: &Node,
    defaults: &WorkflowDefaults,
    events: &[Event],
    state: &RunState,
    host: &HostConfig,
    offered: &OfferedModels,
) -> Option<StoppedSessionView> {
    let seats = seats(step, node, defaults, &state.config, &state.taken_seats);
    let loads = loads(node, defaults, &state.config);
    let distinct = distinct(&node.kind);
    let finished = reviews_done(events, state, step, distinct).models();
    let is_owed = |role: &AgentName| !finished.contains_key(role);
    let ran = sessions(events);
    let last = last_visit(&ran, events, step)
        .into_iter()
        .rev()
        .find(|ran| ran.work.role.is_none_or(is_owed));
    let role = last.and_then(|ran| ran.work.role);
    let seat = seats
        .iter()
        .find(|seat| role.map_or_else(|| is_owed(&seat.role), |role| seat.role == *role))
        .or(seats.first())?;
    let listed = |model: ExactModel| offered.as_listed(host, model);
    let start = |seat: &Seat| {
        let (model, _) = start_of(step, loads, seat, &state.models, &state.config)?;
        Some(model)
    };
    let first = state.models.start(&state.config, loads, step, seat)?;
    let provider = host.launches_as(&first.provider);
    // Its CLI said what it is when it ran, which the run may not know in any other way.
    let is_the_first = |ran: &&Ran<'_>| {
        let (model, effort) = ran.asked;
        let effort_is_its_own = first.effort.as_deref() == Some("adaptive");
        ran.work.step == step
            && ran.model.own().provider == provider
            && model == first.model.as_deref().unwrap_or(UNSAID)
            && (effort_is_its_own || effort == first.effort.as_deref())
    };
    let known = ran.iter().rev().find(is_the_first).and_then(Ran::known);
    let model = known.or_else(|| first.name.is_some().then(|| start(seat)).flatten());
    let others = seats.iter().filter(|other| other.role != seat.role);
    let others = others.flat_map(|other| match finished.get(&other.role) {
        Some(ran) => ran.clone(),
        None => start(other).into_iter().collect(),
    });
    let role = seat.requested();
    let is_one_of_several = seat.role != *role && distinct.is_some();
    Some(StoppedSessionView {
        step: step.clone(),
        role: role.clone(),
        icon: agent_profile_icon(state, &seat.agent_profile),
        review_role: is_one_of_several.then(|| seat.role.clone()),
        provider,
        model: model.map(listed),
        refused: refused_models(events, step)
            .into_iter()
            .map(listed)
            .collect(),
        distinct: distinct.map(|by| DistinctFrom {
            by,
            others: others.map(listed).collect(),
        }),
    })
}

/// The sessions of `ran` that the last visit of `step` in `events` opened. A restart cuts a visit
/// in two, and the session it cut is of the same one.
fn last_visit<'r, 'e>(ran: &'r [Ran<'e>], events: &[Event], step: &NodePath) -> Vec<&'r Ran<'e>> {
    let (mut ended, mut open): (Vec<&SessionId>, Vec<_>) = (Vec::new(), Vec::new());
    for event in events {
        match &event.body {
            EventBody::SessionOpened { session, node, .. } if node == step => open.push(session),
            EventBody::NodeStarted { node, .. } if node == step => ended.clear(),
            EventBody::NodeFailed { node, .. } | EventBody::NodeFinished { node, .. }
                if node == step =>
            {
                ended = std::mem::take(&mut open);
            }
            _ => {}
        }
    }
    let its = if open.is_empty() { ended } else { open };
    let of_visit = ran.iter().filter(|ran| its.contains(&ran.session));
    of_visit.collect()
}

/// The models whose last session in `events` says that they would stop again: their provider does
/// not have them for the account, or they did not take a flagged request of `step`. Another step
/// makes requests of its own. A session that went on with another model says so too of the one that
/// stopped.
fn refused_models(events: &[Event], step: &NodePath) -> Vec<ExactModel> {
    let refusals = events.iter().filter_map(|event| match &event.body {
        EventBody::SessionLost {
            session,
            refusal: Some(cause),
            ..
        } => Some((session, cause)),
        _ => None,
    });
    let refusals: BTreeMap<&SessionId, _> = refusals.collect();
    let mut refused: Vec<ExactModel> = Vec::new();
    for ran in sessions(events) {
        let last = ran.model.now();
        let refusal = refusals.get(ran.session).copied();
        let stopped = refusal.and_then(|cause| why_it_stopped(last, cause));
        let models = ran.model.replaced().chain([(last, stopped)]);
        for (model, because) in models.filter(|(model, _)| model.id != UNSAID) {
            let is_it = |it: &ExactModel| {
                it.provider == model.provider && same_model(it.cli, &it.id, &model.id) == Some(true)
            };
            refused.retain(|it| !is_it(it));
            let would_stop_again = match because {
                Some(RelayCause::Unavailable) => true,
                Some(RelayCause::Flagged) => ran.work.step == step,
                _ => false,
            };
            if would_stop_again {
                refused.push(model.clone());
            }
        }
    }
    refused
}

/// Why `last`, the model that ran as `cause` ended its session, stopped, when that is something of
/// the model. A refused login is of the account, whatever it runs.
fn why_it_stopped(last: &ExactModel, cause: &SessionFailureCause) -> Option<RelayCause> {
    match cause {
        SessionFailureCause::RefusedModel => Some(RelayCause::Unavailable),
        SessionFailureCause::FlaggedRequest => Some(RelayCause::Flagged),
        SessionFailureCause::DisallowedModel { stand_in, .. } => {
            stand_in.because.filter(|_| stand_in.from == last.name)
        }
        _ => None,
    }
}

/// What a person reads when a step failed and nobody was left to go on with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NobodyLeft {
    /// What could not go on: `Claude Code ran out of quota`.
    pub(crate) what: String,
    /// What the step was using, why nothing took over and what a person can do.
    pub(crate) step: String,
}

impl fmt::Display for NobodyLeft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\n{}", self.what, self.step)
    }
}

/// Why `step` failed last in `events` on `cause` with nobody left to go on. For a fallback, why
/// the step was on it comes first. `None` when no session says so, for a cause that hands no work
/// over, and for one that says all there is by itself.
pub(crate) fn nobody_left(
    events: &[Event],
    step: &NodePath,
    cause: &SessionFailureCause,
) -> Option<NobodyLeft> {
    let says_it_all = matches!(cause, SessionFailureCause::DisallowedModel { .. });
    if says_it_all || !cause.hands_over() {
        return None;
    }
    let state = events.iter().fold(RunState::default(), fold);
    let (ran, handed_over) = (sessions(events), handed_over(events));
    let links = SessionLinks::of(events);
    let ended_so = |ran: &&&Ran<'_>| handed_over.get(ran.session) == Some(&cause);
    let of_step = ran.iter().filter(|ran| ran.work.step == step);
    let last = of_step.rev().find(|ran| ended_so(&ran))?;
    // The one the others of its line took over from is the one a person knows about.
    let line = links.up_to(last.session);
    let line: Vec<&Ran<'_>> = line
        .iter()
        .filter_map(|session| ran.iter().find(|ran| ran.session == *session))
        .collect();
    let at = line.iter().position(|ran| ended_so(&ran))?;
    let out = line.get(at)?;
    let ran_out = out.model.now();
    let account = provider_name(&ran_out.provider, ran_out.cli);
    let is_unsaid = ran_out.id == UNSAID;
    let model = if is_unsaid {
        "its default model"
    } else {
        &ran_out.name
    };
    let words = RelayCause::from(cause).words();
    let way_on = match cause {
        SessionFailureCause::QuotaExhausted => "Wait and retry, or go on with another model.",
        SessionFailureCause::RefusedAuthentication => {
            &format!("Check the login of {account} and retry, or go on with another model.")
        }
        _ => "Go on with another model.",
    };
    let what = match cause {
        SessionFailureCause::QuotaExhausted => format!("{account} {words}"),
        SessionFailureCause::RefusedAuthentication => format!("{account} could not sign in"),
        _ if is_unsaid => format!("The default model of {account} {words}"),
        _ => format!("{model} {words}"),
    };
    let agent_profile = out.agent_profile?;
    let falls_back = |name: &AgentName| {
        let agent_profile = state.config.agent_profiles.get(name);
        agent_profile.is_some_and(|agent_profile| !agent_profile.fallback.is_empty())
    };
    let went_on = sessions_that_went_on(events);
    let before = line.iter().take(at + 1).rev();
    let took_over = before
        .filter_map(|ran| went_on.get(ran.session)?.took_over.as_ref())
        .next();
    let was = if let Some(TookOverView { from, because }) = took_over {
        format!("went on with {model} because {from} {}", because.words())
    } else if !falls_back(agent_profile) {
        let agent_profile = state.config.agent_profile_label(agent_profile);
        format!("was using {model}, and {agent_profile} has no fallback")
    } else if at + 1 < line.len() {
        format!("was using {model}, and its fallbacks could not go on either")
    } else {
        format!("was using {model}")
    };
    Some(NobodyLeft {
        what,
        step: format!("The {step} step {was}. {way_on}"),
    })
}

#[cfg(test)]
mod tests {
    use yunta_domain::session_model::ModelSaid;

    use super::*;

    /// The reviewer whose CLI moved can still run its own model, and the other one already did,
    /// so the order they were done in only tells between two that moved.
    ///
    /// Reached by: `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/live_models.rs`
    #[test]
    fn of_two_reviews_by_one_model_the_one_whose_cli_moved_is_made_again() {
        let [logic, style] = ["logic", "style"].map(|role| AgentName::parse(role).unwrap());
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
                models: vec![ExactModel {
                    provider: ProviderId::parse("claude").unwrap(),
                    cli: Some(KnownCli::Claude),
                    id: "claude-haiku-5-5".to_owned(),
                    name: "Haiku 5.5".to_owned(),
                    effort: None,
                }],
                moved,
            });
            let count = |distinct| Reviews::that_count(reviews.to_vec(), distinct);
            let differ = count(Some(Distinct::Model));
            let counted: Vec<_> = differ.counted.iter().map(|review| review.role).collect();
            assert_eq!(counted.len(), 1);
            assert_ne!(counted[0], again, "{done:?}");
            assert!(differ.alike.unwrap().contains(" ran on Haiku 5.5"));
            assert_eq!(count(None).counted.len(), 2);
        }
    }

    /// An organization can forbid the model that a CLI had moved to a while before. That one is
    /// who could not go on then, and not the one it came in for.
    #[test]
    fn a_model_that_ran_until_it_was_forbidden_is_who_could_not_go_on() {
        let claude = ProviderId::parse("claude").unwrap();
        let cli = Some(KnownCli::Claude);
        let opus = asked_model(&claude, cli, "claude-opus-5-6", Some("Opus 5.6"), None);
        let mut lost = SessionModel::asked(opus);
        lost.hears(&ModelSaid {
            model: "claude-haiku-5-5".to_owned(),
            model_name: "Haiku 5.5".to_owned(),
            effort: None,
            instead_of: Some("claude-opus-5-6".to_owned()),
            because: Some(RelayCause::Overloaded),
        });
        let cause = SessionFailureCause::DisallowedModel {
            stand_in: lost.stand_in_view().unwrap(),
            detail: String::new(),
        };
        let took_over = could_not_go_on(&lost, &cause);
        let read = (took_over.from.as_str(), took_over.because);
        assert_eq!(read, ("Haiku 5.5", RelayCause::NotAllowed));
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
