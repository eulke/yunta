//! Where the line of a step goes on when something cut its work.
//!
//! A line is the models a session tries, in order. A visit that begins the work of a step starts
//! at its top, whatever ran before: the first visit, a retry, a route back to the step, a resume
//! by a person, a model or an agent profile a person picked, and, for a reviewer, the answer to what
//! another one of its step asked, which every review reads. Two kinds of visit go on with work
//! that something cut instead: the answer to what its session asked, and a run that goes on by
//! itself after a restart of the daemon. They go on with the last session of that work, with the
//! same one of the line, or with the next one when that session was lost to a cause that hands
//! over. A failure of its node ends the work of a session, except that of one that asked a person
//! about a step: another step failed, and this one goes on with the answer.
//!
//! The log says which of the two a visit is and where the line was, because the process that was
//! walking it is gone. The rejected alternative, starting every visit at the top, asks the first
//! model again: one that ran out of quota or does not take the request turns it down once more.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::event::{
    ActorKind, DecisionKind, Event, EventBody, SessionFailureCause, PLAN_REPLACED,
};
use yunta_domain::id::{AgentName, DecisionId, ProviderId, SessionId};

use crate::exec_loop::prompt::{events_of_this_call, ResolvedAgentProfile};
use crate::model_views::UNSAID;
use crate::session_links::Work;

/// The session whose work a visit goes on with, and where in the line it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CutSession {
    pub(crate) session: SessionId,
    /// Who ran it, in the words the next one reads.
    pub(crate) agent_profile: String,
    /// Whether a person answered what it asked, and not a restart cut it.
    pub(crate) answered: bool,
    /// The place in the line. After the last one when nobody is left.
    pub(crate) at: usize,
    pub(crate) next: Next,
}

/// Who goes on with the work of a session, in respect of the one that ran it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    /// The same one of the line, in the conversation that `handle` resumes when there is one.
    Same { handle: Option<String> },
    /// The same agent profile with a new definition. Its old conversation still holds the old instructions.
    Rebound,
    /// The one after it, because `cause` ended the session. `detail` is how the log says it.
    After {
        cause: SessionFailureCause,
        detail: String,
    },
    /// Another one: a person chose it since, or the line no longer has the one that ran.
    Other,
}

/// What the log says of a session whose work is neither done nor started again.
#[derive(Clone)]
struct Open<'e> {
    session: &'e SessionId,
    provider: &'e ProviderId,
    model: &'e str,
    effort: Option<&'e str>,
    agent_profile: Option<&'e AgentName>,
    handle: Option<&'e str>,
    /// Whether its CLI was given what it has to do, so that its conversation holds it.
    was_told: bool,
    /// The decisions it waits for.
    asks: BTreeMap<&'e DecisionId, DecisionKind>,
    answered: bool,
    lost: Option<(&'e SessionFailureCause, &'e str)>,
    /// The agent profiles whose model a person picked since it opened.
    picked: BTreeSet<&'e AgentName>,
    /// The agent profiles whose definitions a person replaced while this session waited.
    rebound: BTreeSet<&'e AgentName>,
    /// Whether a person gave the seat of its step to an agent profile since it opened.
    seat_given: bool,
}

impl CutSession {
    /// The session that a visit for `work` goes on with, when its seat has `line` now. `None` when
    /// the visit begins the work.
    pub(crate) fn find(
        events: &[Event],
        work: Work<'_>,
        line: &[ResolvedAgentProfile],
    ) -> Option<Self> {
        let open = last_open(events_of_this_call(events, work.step), work)?;
        let chosen_since = open.seat_given
            || line
                .first()
                .is_some_and(|first| open.picked.contains(&first.name));
        let mut candidates = line.iter().enumerate().filter(|(_, one)| {
            open.agent_profile.is_none_or(|name| name == &one.name)
                && one.provider_id == *open.provider
                && one.model.as_deref().unwrap_or(UNSAID) == open.model
        });
        // An adaptive agent profile gives each task its own level, so one with the exact level is first.
        let exact = candidates
            .clone()
            .find(|(_, one)| one.effort.as_deref() == open.effort);
        let place =
            exact.or_else(|| candidates.find(|(_, one)| one.adapts_to_the_task().is_some()));
        let place = place.filter(|_| !chosen_since);
        let (at, next) = match (open.lost, place) {
            (Some((cause, detail)), place) => (
                place.map_or(0, |(at, _)| at + 1),
                Next::After {
                    cause: cause.clone(),
                    detail: detail.to_owned(),
                },
            ),
            (None, Some((at, one))) if open.rebound.contains(&one.name) => (at, Next::Rebound),
            (None, Some((at, _))) => {
                let handle = open.handle.filter(|_| open.was_told);
                let handle = handle.map(str::to_owned);
                (at, Next::Same { handle })
            }
            (None, None) => (0, Next::Other),
        };
        let agent_profile = open.agent_profile.map(|name| {
            let original = events.iter().find_map(|event| match &event.body {
                EventBody::RunCreated { config, .. } => Some(config.agent_profile_label(name)),
                _ => None,
            });
            original.unwrap_or(name).to_string()
        });
        Some(Self {
            session: open.session.clone(),
            agent_profile: agent_profile.unwrap_or_else(|| open.provider.to_string()),
            answered: open.answered,
            at,
            next,
        })
    }
}

/// The last session of `work` in `events`, unless something finished the work or began it again
/// since.
fn last_open<'e>(events: &'e [Event], work: Work<'_>) -> Option<Open<'e>> {
    let mut last: Option<Open<'e>> = None;
    let mut asked_beside = BTreeSet::new();
    let said = |handle: &'e Option<String>| {
        let handle = handle.as_deref().map(str::trim);
        handle.filter(|handle| !handle.is_empty())
    };
    for event in events {
        let body = &event.body;
        if ends(body, work) {
            // What a step beside this one came to takes nothing from what a person is asked, or
            // answered with nobody there to read it.
            let of_a_step_beside = work.task.is_some()
                && matches!(
                    body,
                    EventBody::NodeFailed { .. } | EventBody::NodeRouted { .. }
                );
            let is_asked = |open: &Open<'_>| !open.asks.is_empty() || open.answered;
            if !(of_a_step_beside && last.as_ref().is_some_and(is_asked)) {
                last = None;
            }
            continue;
        }
        if let EventBody::SessionOpened {
            session,
            provider,
            model,
            effort,
            agent_profile_name,
            resume_handle,
            ..
        } = body
        {
            if Work::opened(body).is_some_and(|(_, of)| of == work) {
                last = Some(Open {
                    session,
                    provider,
                    model,
                    effort: effort.as_deref(),
                    agent_profile: agent_profile_name.as_ref(),
                    handle: said(resume_handle),
                    was_told: false,
                    asks: BTreeMap::new(),
                    answered: false,
                    lost: None,
                    picked: BTreeSet::new(),
                    rebound: BTreeSet::new(),
                    seat_given: false,
                });
            }
            continue;
        }
        if let EventBody::DecisionOpened {
            decision,
            node,
            parked_session: Some(session),
            ..
        } = body
        {
            let is_of_another = last.as_ref().is_none_or(|open| open.session != session);
            if work.role.is_some() && node == work.step && is_of_another {
                asked_beside.insert(decision);
            }
        }
        let Some(open) = &mut last else {
            continue;
        };
        match body {
            EventBody::TurnStarted { session, .. } if session == open.session => {
                open.was_told = true;
            }
            // The next turn says what to repair, and the conversation does not hold it yet.
            EventBody::TaskStarted {
                node,
                task,
                repair: Some(_),
                ..
            } if node == work.step && Some(task) == work.task => open.was_told = false,
            EventBody::SessionClosed {
                session,
                resume_handle,
                ..
            } if session == open.session => open.handle = said(resume_handle).or(open.handle),
            EventBody::SessionLost {
                session,
                cause,
                refusal,
            } if session == open.session => {
                let hands_over = refusal.as_ref().filter(|cause| cause.hands_over());
                open.lost = hands_over.map(|why| (why, cause.as_str()));
            }
            EventBody::DecisionOpened {
                decision,
                decision_kind:
                    kind @ (DecisionKind::Questions
                    | DecisionKind::OutsidePlan
                    | DecisionKind::Contest
                    | DecisionKind::JudgeChange
                    | DecisionKind::Reopen),
                parked_session: Some(session),
                ..
            } if session == open.session => {
                open.asks.insert(decision, *kind);
            }
            EventBody::DecisionResolved {
                decision, option, ..
            } => match open.asks.remove(decision) {
                // The run goes back to an earlier step, and this one begins again after it.
                Some(DecisionKind::Reopen) if option.as_str() != "keep" => last = None,
                Some(_) if option.as_str() == PLAN_REPLACED => last = None,
                Some(_) => open.answered = true,
                None => {
                    let asked_nothing = open.asks.is_empty() && !open.answered;
                    if asked_nothing && asked_beside.contains(decision) {
                        last = None;
                    }
                }
            },
            EventBody::AgentProfileRebound { agent_profile, .. } => {
                open.rebound.insert(agent_profile);
            }
            EventBody::ModelPicked { pick, .. } => {
                let is_for_it = pick.step.as_ref().is_none_or(|step| step == work.step)
                    && (pick.role.as_ref()).is_none_or(|role| Some(role) == work.role);
                open.picked.extend(is_for_it.then_some(&pick.agent_profile));
            }
            EventBody::RunResumed {
                agent_profile_override,
                step,
                ..
            } if event.actor.kind != ActorKind::Engine => {
                if open.asks.is_empty() && !open.answered {
                    last = None;
                } else if agent_profile_override.is_some() && step.as_ref() == Some(work.step) {
                    open.seat_given = true;
                }
            }
            _ => {}
        }
    }
    last
}

/// Whether `body` is the end of `work`, or sends the run somewhere that begins it again.
fn ends(body: &EventBody, work: Work<'_>) -> bool {
    match body {
        EventBody::NodeRouted { .. } => true,
        EventBody::NodeFinished { node, .. } | EventBody::NodeFailed { node, .. } => {
            node == work.step
        }
        EventBody::TaskClosed { node, task, .. } => node == work.step && Some(task) == work.task,
        EventBody::ReviewCompleted { node, role, .. } => {
            node == work.step && Some(role) == work.role
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use yunta_domain::event::{
        Actor, DecisionResolutionHow, Failure, FailureKind, RouteRule, Surface,
    };
    use yunta_domain::id::{
        Digest, NodeId, NodePath, OptionId, RunId, Seq, StepId, StepKind, TaskId, Timestamp,
    };
    use yunta_domain::launch::SessionLaunch;
    use yunta_domain::model::{ExactModel, ModelPick, PickedModel};
    use yunta_providers::declaration::ProviderDeclaration;

    use super::*;

    const FLAGGED: SessionFailureCause = SessionFailureCause::FlaggedRequest;

    fn step() -> NodePath {
        NodePath::parse("fix/build").unwrap()
    }

    fn id(number: u128) -> SessionId {
        SessionId::from_parts(1, number)
    }

    fn agent_profile(name: &str) -> AgentName {
        AgentName::parse(name).unwrap()
    }

    /// One of the line: `builder claude opus high`.
    fn one(text: &str) -> ResolvedAgentProfile {
        let [name, provider, model, effort] = text.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{text}")
        };
        let declaration = ProviderDeclaration::resolve_checked(provider, None).unwrap();
        ResolvedAgentProfile {
            name: agent_profile(name),
            provider_id: ProviderId::parse(provider).unwrap(),
            kind: declaration.kind,
            declaration,
            model: Some(model.to_owned()),
            model_name: None,
            effort: Some(effort.to_owned()),
        }
    }

    /// The session `number` of the first task of the step, which runs `text` as [`one`] writes it.
    fn opens(number: u128, text: &str) -> EventBody {
        let one = one(text);
        EventBody::SessionOpened {
            session: id(number),
            task: Some(TaskId::parse("first").unwrap()),
            node: step(),
            visit: 1,
            provider: one.provider_id,
            model: one.model.unwrap(),
            resume_handle: Some(format!("handle-{number}")),
            model_name: None,
            cli: None,
            effort: one.effort,
            review_role: None,
            agent_profile_name: Some(one.name),
            goes_on_from: None,
            launch: SessionLaunch::example(),
        }
    }

    /// The session `number` of the review of `role`, which runs `text` as [`one`] writes it.
    fn reviews(role: &str, number: u128, text: &str) -> EventBody {
        let mut opened = opens(number, text);
        if let EventBody::SessionOpened {
            task, review_role, ..
        } = &mut opened
        {
            (*task, *review_role) = (None, Some(agent_profile(role)));
        }
        opened
    }

    fn turn(number: u128) -> EventBody {
        EventBody::TurnStarted {
            allocation: None,
            session: id(number),
            step: StepId::derive(&step(), 1, None, StepKind::Turn, 1),
            carried_messages: Vec::new(),
        }
    }

    fn lost(number: u128, refusal: Option<SessionFailureCause>) -> EventBody {
        EventBody::SessionLost {
            session: id(number),
            cause: "why".to_owned(),
            refusal,
        }
    }

    /// The session `number` asks a person, and has one question at most.
    fn asks(number: u128, kind: DecisionKind) -> EventBody {
        EventBody::DecisionOpened {
            decision: DecisionId::from_parts(1, number),
            decision_kind: kind,
            node: step(),
            menu: Vec::new(),
            commit: None,
            expires_at: None,
            parked_session: Some(id(number)),
            discarded_auto: None,
            allowed_approvers: None,
            about: None,
        }
    }

    fn answer(option: &str) -> EventBody {
        answer_to(1, option)
    }

    fn answer_to(number: u128, option: &str) -> EventBody {
        EventBody::DecisionResolved {
            decision: DecisionId::from_parts(1, number),
            option: OptionId::parse(option).unwrap(),
            text: None,
            checked_revision: None,
            how: DecisionResolutionHow::Person,
            outside_plan: None,
        }
    }

    fn resumes(named: Option<&str>) -> EventBody {
        EventBody::RunResumed {
            agent_profile_override: named.map(agent_profile),
            step: named.map(|_| step()),
            versions: BTreeMap::new(),
        }
    }

    fn picks(of: &str) -> EventBody {
        EventBody::ModelPicked {
            pick: PickedModel {
                step: None,
                agent_profile: agent_profile(of),
                role: None,
                model: ExactModel {
                    provider: ProviderId::parse("codex").unwrap(),
                    cli: None,
                    id: "astra".to_owned(),
                    name: "Astra".to_owned(),
                    effort: None,
                },
            },
            asked: ModelPick::default(),
            warnings: Vec::new(),
        }
    }

    fn ends_task(task: &str) -> EventBody {
        EventBody::TaskClosed {
            node: step(),
            task: TaskId::parse(task).unwrap(),
            passed: true,
            commit: None,
            plan_digest: None,
            plan_origin: None,
            spec_digest: None,
            spec_origin: None,
            closed_by: yunta_domain::event::TaskCloser::Engine,
        }
    }

    fn enters(call: &str) -> EventBody {
        EventBody::CallEntered {
            node: NodePath::parse(call).unwrap(),
            visit: 2,
            workflow: yunta_domain::id::WorkflowName::parse("fix").unwrap(),
            workflow_digest: Digest::example(),
            inputs: BTreeMap::new(),
            given_gates: BTreeMap::new(),
            call_depth: 1,
            workflow_pack: None,
            workflow_pack_digest: None,
            input_documents: BTreeMap::new(),
            prompt_files: BTreeMap::new(),
        }
    }

    fn repairs() -> EventBody {
        EventBody::TaskStarted {
            repair: Some(yunta_domain::event::TaskRepair {
                previous_base: "base".to_owned(),
                task_commit: "commit".to_owned(),
            }),
            isolated: true,
            binding_seq: None,
            node: step(),
            task: TaskId::parse("first").unwrap(),
            visit: 1,
            base_commit: "head".to_owned(),
        }
    }

    /// Where the first task goes on after `bodies`, as [`work_goes_on`] writes it.
    fn goes_on(bodies: Vec<EventBody>, daemon: bool) -> String {
        let (step, first) = (step(), TaskId::parse("first").unwrap());
        let work = Work {
            step: &step,
            task: Some(&first),
            role: None,
        };
        work_goes_on(work, bodies, daemon)
    }

    /// Where `work` goes on after `bodies`, of which a person did the resumes unless `daemon` did,
    /// with the line builder, spare: `1 handle-1` is the second one, in the conversation that
    /// `handle-1` resumes.
    fn work_goes_on(work: Work<'_>, bodies: Vec<EventBody>, daemon: bool) -> String {
        let person = Actor::person("alice", Surface::Cli);
        let events: Vec<Event> = (1..)
            .zip(bodies)
            .map(|(seq, body)| Event {
                run: RunId::example(),
                seq: Seq::new(seq).unwrap(),
                at: Timestamp::from_millis(1),
                actor: if daemon {
                    Actor::engine()
                } else {
                    person.clone()
                },
                body,
            })
            .collect();
        let line = ["builder claude opus high", "spare codex astra adaptive"].map(one);
        let Some(cut) = CutSession::find(&events, work, &line) else {
            return "begins".to_owned();
        };
        let how = match cut.next {
            Next::Same { handle } => handle.unwrap_or_else(|| "no handle".to_owned()),
            Next::Rebound => "fresh".to_owned(),
            Next::After { detail, .. } => format!("after, {detail}"),
            Next::Other => "other".to_owned(),
        };
        let answered = if cut.answered { ", answered" } else { "" };
        format!("{} {how}{answered}", cut.at)
    }

    /// Only the answer to a session and a restart of the daemon go on with its work. Everything
    /// else starts at the top of the line.
    ///
    /// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/exec_loop/session.rs`, `crates/engine/src/exec_loop/tasks.rs`
    #[test]
    fn a_line_goes_on_where_the_log_says_its_work_was_cut() {
        use DecisionKind::{OutsidePlan, Questions, Reopen};
        let opus = |number| opens(number, "builder claude opus high");
        let astra = |number| opens(number, "spare codex astra low");
        let mut unnamed = astra(1);
        if let EventBody::SessionOpened {
            agent_profile_name, ..
        } = &mut unnamed
        {
            *agent_profile_name = None;
        }
        let fails = || EventBody::NodeFailed {
            node: step(),
            visit: 1,
            failure: Failure::Session { cause: FLAGGED },
        };
        let rebind = |name| EventBody::AgentProfileRebound {
            agent_profile: agent_profile(name),
            config: yunta_domain::config::AgentProfile {
                personality: Some("Check the evidence.".parse().unwrap()),
                ..yunta_domain::config::AgentProfile::new(ProviderId::parse("claude").unwrap())
            },
            versions: BTreeMap::new(),
            warnings: Vec::new(),
        };
        let routed = || EventBody::NodeRouted {
            from: step(),
            to: NodePath::from_node(&NodeId::parse("plan").unwrap()),
            round: 1,
            rule: RouteRule::Failure(FailureKind::Session),
        };
        let (daemon, person) = (true, false);
        for (case, by, bodies, expected) in [
            ("nothing ran", daemon, vec![resumes(None)], "begins"),
            (
                "a restart",
                daemon,
                vec![opus(1), turn(1), resumes(None)],
                "0 handle-1",
            ),
            (
                "a restart with no agent profile name in the log",
                daemon,
                vec![unnamed, turn(1), resumes(None)],
                "1 handle-1",
            ),
            (
                "a restart before the session was told a thing",
                daemon,
                vec![opus(1), resumes(None)],
                "0 no handle",
            ),
            (
                "a restart before the session was told what to repair",
                daemon,
                vec![opus(1), turn(1), repairs(), resumes(None)],
                "0 no handle",
            ),
            (
                "a restart while the second of the line worked",
                daemon,
                vec![
                    opus(1),
                    turn(1),
                    lost(1, Some(FLAGGED)),
                    astra(2),
                    turn(2),
                    resumes(None),
                ],
                "1 handle-2",
            ),
            (
                "a restart between one and the next",
                daemon,
                vec![opus(1), turn(1), lost(1, Some(FLAGGED)), resumes(None)],
                "1 after, why",
            ),
            (
                "a restart with nobody next",
                daemon,
                vec![astra(1), turn(1), lost(1, Some(FLAGGED)), resumes(None)],
                "2 after, why",
            ),
            (
                "a restart after a process that died",
                daemon,
                vec![opus(1), turn(1), lost(1, None), resumes(None)],
                "0 handle-1",
            ),
            (
                "a restart on a model the line no longer has",
                daemon,
                vec![
                    opens(1, "builder claude haiku high"),
                    turn(1),
                    resumes(None),
                ],
                "0 other",
            ),
            (
                "a restart after another task closed",
                daemon,
                vec![opus(1), turn(1), ends_task("second")],
                "0 handle-1",
            ),
            (
                "a task that closed",
                daemon,
                vec![opus(1), turn(1), ends_task("first")],
                "begins",
            ),
            (
                "a step that failed",
                daemon,
                vec![opus(1), turn(1), lost(1, Some(FLAGGED)), fails()],
                "begins",
            ),
            (
                "a step beside it that failed while the question waits",
                person,
                vec![
                    opus(1),
                    turn(1),
                    asks(1, OutsidePlan),
                    fails(),
                    answer("approve"),
                ],
                "0 handle-1, answered",
            ),
            (
                "an answer after the waiting agent profile gets new instructions",
                person,
                vec![
                    opus(1),
                    turn(1),
                    asks(1, OutsidePlan),
                    fails(),
                    rebind("builder"),
                    answer("approve"),
                ],
                "0 fresh, answered",
            ),
            (
                "an answer after a different agent profile gets new instructions",
                person,
                vec![
                    opus(1),
                    turn(1),
                    asks(1, OutsidePlan),
                    fails(),
                    rebind("reviewer"),
                    answer("approve"),
                ],
                "0 handle-1, answered",
            ),
            (
                "a step beside it that failed before anybody read the answer",
                person,
                vec![
                    opus(1),
                    turn(1),
                    asks(1, OutsidePlan),
                    answer("approve"),
                    fails(),
                    routed(),
                ],
                "0 handle-1, answered",
            ),
            (
                "a question of a plan that another one replaced",
                daemon,
                vec![
                    opus(1),
                    turn(1),
                    asks(1, OutsidePlan),
                    answer(PLAN_REPLACED),
                ],
                "begins",
            ),
            (
                "a route to another step",
                daemon,
                vec![opus(1), turn(1), routed()],
                "begins",
            ),
            (
                "another call of the workflow it is in",
                daemon,
                vec![opus(1), turn(1), enters("fix")],
                "begins",
            ),
            (
                "a resume by a person",
                person,
                vec![opus(1), turn(1), resumes(None)],
                "begins",
            ),
            (
                "an answer",
                person,
                vec![astra(1), turn(1), asks(1, Questions), answer("answer")],
                "1 handle-1, answered",
            ),
            (
                "a resume by a person while the question waits",
                person,
                vec![
                    opus(1),
                    turn(1),
                    asks(1, Questions),
                    resumes(None),
                    answer("answer"),
                ],
                "0 handle-1, answered",
            ),
            (
                "an agent profile that a person names while the question waits",
                person,
                vec![
                    astra(1),
                    turn(1),
                    asks(1, Questions),
                    resumes(Some("builder")),
                    answer("answer"),
                ],
                "0 other, answered",
            ),
            (
                "a model that a person picks for the seat while the question waits",
                person,
                vec![
                    astra(1),
                    turn(1),
                    asks(1, Questions),
                    picks("builder"),
                    answer("answer"),
                ],
                "0 other, answered",
            ),
            (
                "a model that a person picks for another seat",
                person,
                vec![
                    astra(1),
                    turn(1),
                    asks(1, Questions),
                    picks("reviewer"),
                    answer("answer"),
                ],
                "1 handle-1, answered",
            ),
            (
                "a step that stays closed",
                person,
                vec![opus(1), turn(1), asks(1, Reopen), answer("keep")],
                "0 handle-1, answered",
            ),
            (
                "a step that opens again",
                person,
                vec![opus(1), turn(1), asks(1, Reopen), answer("plan")],
                "begins",
            ),
        ] {
            assert_eq!(goes_on(bodies, by == daemon), expected, "{case}");
        }
    }

    /// Every review reads what a person answers to one reviewer, so the review of another one that
    /// asked nothing begins again, at the top of its line. One that asked too goes on with its own
    /// answer.
    ///
    /// Reached by: `crates/engine/src/exec_loop/session.rs`
    #[test]
    fn an_answer_to_one_reviewer_begins_the_review_of_another_again() {
        use DecisionKind::Questions;
        let (step, first) = (step(), agent_profile("first"));
        let of_the_first = Work {
            step: &step,
            task: None,
            role: Some(&first),
        };
        let opus = || reviews("first", 1, "builder claude opus high");
        let astra = || reviews("first", 1, "spare codex astra low");
        let other_asks = || {
            let opened = reviews("second", 2, "builder claude opus high");
            [opened, turn(2), asks(2, Questions)]
        };
        for (case, before, after, expected) in [
            (
                "its model did not take the request and nobody is next",
                vec![astra(), turn(1), lost(1, Some(FLAGGED))],
                vec![answer_to(2, "answer")],
                "begins",
            ),
            (
                "the daemon started again while it worked",
                vec![opus(), turn(1), lost(1, None)],
                vec![resumes(None), answer_to(2, "answer")],
                "begins",
            ),
            (
                "the daemon started again and the question waits",
                vec![opus(), turn(1), lost(1, None)],
                vec![resumes(None)],
                "0 handle-1",
            ),
            (
                "it asked first, and has its answer first",
                vec![astra(), turn(1), asks(1, Questions)],
                vec![answer_to(1, "answer"), answer_to(2, "answer")],
                "1 handle-1, answered",
            ),
            (
                "it asked first, and has its answer last",
                vec![astra(), turn(1), asks(1, Questions)],
                vec![answer_to(2, "answer"), answer_to(1, "answer")],
                "1 handle-1, answered",
            ),
        ] {
            let bodies = [before, other_asks().to_vec(), after].concat();
            assert_eq!(work_goes_on(of_the_first, bodies, true), expected, "{case}");
        }
    }
}
