//! What a screen draws of a run where its model changes: who did each thing of a conversation, the
//! relay that goes before it, and who runs each step.
//!
//! `yunta_domain::relay` joins the sessions of a run into conversations and says who answers in
//! each. Here [`Thread`] puts what was said and done in order, with a [`Relay`] wherever another
//! model comes in, and [`step_agents`] gives the figure of whoever works in a step. A screen shows
//! a conversation in rows, one for each visit of its step: [`Shown::in_a_row`] gives what one of
//! them has, with how far the line along a stretch goes beside each thing.
//!
//! A model that takes over often runs a command or writes a file before it says a word, so a
//! stretch begins at the first thing of it, a tool or an answer.
//!
//! No screen looks for the author of something by its number: two sessions of one conversation
//! repeat a `seq`, so a [`Said`] names its entry by its place in what the screen gave.
//!
//! The web reads the same in `web/src/features/models/relay.ts`. The cases of
//! `crates/testkit/data/relay.json` hold both.

use std::collections::BTreeMap;

use yunta_domain::config::{provider_name, AgentProfileIcon, KnownCli};
use yunta_domain::id::{ProviderId, SessionId};
use yunta_domain::relay::{conversations, label_of_session, Conversation, Figure, Turn};
use yunta_domain::session_model::{RelayCause, StandInView, TookOverView};
use yunta_protocol::views::{NodeRouteView, SeatView, SessionView, StepStanding, VoiceMessage};

/// Something of a session that a screen shows, as the screen has it.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    /// Its place in what the screen has, by which a [`Said`] names it.
    pub at: usize,
    pub session: &'a SessionId,
    pub seq: u64,
    pub writer: Writer<'a>,
}

/// Which model of a session wrote an answer, or called a tool.
#[derive(Debug, Clone, Copy)]
pub enum Writer<'a> {
    /// The model its session was asked to run.
    OwnModel,
    /// The one that the CLI put in its place.
    StandIn(&'a StandInView),
}

impl<'a> From<Option<&'a StandInView>> for Writer<'a> {
    /// The writer of what says that it is of `stand_in`.
    fn from(stand_in: Option<&'a StandInView>) -> Self {
        stand_in.map_or(Self::OwnModel, Self::StandIn)
    }
}

impl<'a> Entry<'a> {
    /// `message` at its place `at` in what the screen has.
    #[must_use]
    pub fn of_message(at: usize, message: &'a VoiceMessage) -> Self {
        Self {
            at,
            session: &message.session_id,
            seq: message.seq,
            writer: message.stand_in.as_deref().into(),
        }
    }
}

/// A conversation as a screen shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub lines: Vec<ThreadLine>,
    /// Whether another model than the one a person picked is at work, so the line along what it
    /// does has no end yet.
    pub goes_on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadLine {
    Relay(Relay),
    Said(Said),
}

/// Another model comes in here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relay {
    /// The session where it answers.
    pub session: SessionId,
    /// The agent profile answering now. Its fallback list can belong to another agent profile.
    pub agent_profile: Option<String>,
    pub icon: Option<AgentProfileIcon>,
    /// How many relays that session had before it. With the session it says which one this is,
    /// while more comes in.
    pub nth: usize,
    /// The model that stopped and the one that goes on, with why in its label.
    pub figure: Figure,
    /// What happened, in whole sentences.
    pub sentence: String,
    /// The agent profile whose list says who takes over the next time, where that list changes anything.
    /// Only for a flagged request that the CLI gave to a model of its own: no list of Yunta comes
    /// before a chain that the person wrote in the CLI. Never for a reviewer that must differ from
    /// the others, which nobody takes over from.
    pub list_of: Option<String>,
}

/// One entry of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// The place the screen gave it.
    pub at: usize,
    /// Who wrote the answer or called the tool. A screen puts the name on answers alone: the line
    /// along a stretch tells its tools.
    pub author: Author,
    /// The place in its thread of the relay that its stretch began with. `None` where the model a
    /// person picked is at work.
    pub relay: Option<usize>,
}

impl Said {
    /// Whether it is of a stretch where another model than the pick is at work.
    #[must_use]
    pub const fn along(&self) -> bool {
        self.relay.is_some()
    }
}

/// What opens the list of [`Relay::list_of`].
pub const CHOOSE_WHO_TAKES_OVER: &str = "Choose who takes over";

/// How far the line along a stretch goes beside one thing of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Along {
    /// More of the stretch follows, or another model comes in.
    Through,
    /// It is the last thing of the stretch.
    Ends,
    /// It is the last thing so far, and its model is at work.
    GoesOn,
}

/// A line of a thread among the ones a screen shows, with how far the line of its stretch goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    Relay(Relay, Along),
    /// `None` for what is of no stretch.
    Said(Said, Option<Along>),
}

impl Shown {
    /// What a row shows of `conversation`, where the row has the sessions that `has` says and
    /// `entries` is what they said. Where the first of it is of a stretch that began in an earlier
    /// row, the relay of that stretch comes first.
    #[must_use]
    pub fn in_a_row(
        conversation: &Conversation<'_, SessionView>,
        entries: &[Entry<'_>],
        has: impl Fn(&SessionId) -> bool,
    ) -> Vec<Self> {
        let Thread { lines, goes_on } = Thread::of(conversation, entries);
        let first = lines.iter().find_map(|line| match line {
            ThreadLine::Relay(_) => None,
            ThreadLine::Said(said) => Some(said.relay),
        });
        let began = first.flatten();
        let lines = lines.into_iter().enumerate();
        let lines = lines.filter(|(place, line)| match line {
            ThreadLine::Relay(relay) => has(&relay.session) || Some(*place) == began,
            ThreadLine::Said(_) => true,
        });
        let lines = lines.map(|(_, line)| line).collect();
        Self::all(lines, goes_on && has(&conversation.last().id))
    }

    /// `lines`, one after the other. `goes_on` says whether the stretch of the last one does.
    fn all(lines: Vec<ThreadLine>, goes_on: bool) -> Vec<Self> {
        let is_along = |line: &ThreadLine| match line {
            ThreadLine::Relay(_) => true,
            ThreadLine::Said(said) => said.along(),
        };
        let mut after = None;
        let shown = lines.into_iter().rev().map(|line| {
            let next = after.replace(is_along(&line));
            let along = match next {
                Some(true) => Along::Through,
                None if goes_on => Along::GoesOn,
                Some(false) | None => Along::Ends,
            };
            match line {
                ThreadLine::Relay(relay) => Self::Relay(relay, along),
                ThreadLine::Said(said) => {
                    let along = said.along().then_some(along);
                    Self::Said(said, along)
                }
            }
        });
        let mut shown: Vec<_> = shown.collect();
        shown.reverse();
        shown
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    /// A CLI can replace the model while the session keeps its agent profile.
    pub agent_profile: Option<String>,
    pub icon: Option<AgentProfileIcon>,
    /// `Opus 4.8`.
    pub name: String,
    pub cli: Option<KnownCli>,
    /// Whether it is the model a person picked.
    pub is_pick: bool,
}

/// Who works for a while. Two things in a row of one of these are one stretch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stretch<'a> {
    /// The model of a session, by the place in the conversation where it came in.
    Own { since: usize, is_pick: bool },
    StandIn {
        name: &'a str,
        from: &'a str,
        because: Option<RelayCause>,
    },
}

impl Stretch<'_> {
    const fn of_own(turn: &Turn<'_, SessionView>) -> Self {
        Self::Own {
            since: turn.model_since,
            is_pick: turn.is_pick,
        }
    }

    const fn is_pick(self) -> bool {
        matches!(self, Self::Own { is_pick: true, .. })
    }
}

/// A step of a conversation.
enum Step<'a> {
    /// The session of `turn` begins, on another model than the one `before` it ran.
    TakesOver {
        before: &'a SessionView,
        turn: Turn<'a, SessionView>,
    },
    /// The entry `at`, or the end of what the session of `turn` has, with who is at work there.
    Moment {
        turn: Turn<'a, SessionView>,
        at: Option<usize>,
        writer: Writer<'a>,
    },
}

impl Thread {
    /// `conversation` with what `entries` has of it, session by session and then by `seq`. The
    /// entries of other sessions are left out.
    #[must_use]
    pub fn of(conversation: &Conversation<'_, SessionView>, entries: &[Entry<'_>]) -> Self {
        let role = role_of(conversation);
        let steps = steps_of(conversation, entries);
        let mut lines = Vec::new();
        let mut began_at: Vec<(Stretch<'_>, usize)> = Vec::new();
        let mut now = Stretch::Own {
            since: 0,
            is_pick: true,
        };
        for (place, step) in steps.iter().enumerate() {
            let (turn, at, writer) = match step {
                Step::TakesOver { before, turn } => {
                    now = Stretch::of_own(turn);
                    began_at.push((now, lines.len()));
                    lines.push(ThreadLine::Relay(takeover(role, before, turn.session)));
                    continue;
                }
                Step::Moment { turn, at, writer } => (turn, *at, *writer),
            };
            let next = stretch_of(turn, writer);
            match writer {
                Writer::StandIn(stand_in) if next != now => {
                    let after = steps.iter().skip(place + 1);
                    let is_back = gives_back(after, next);
                    let agent_profile = leads(conversation, turn);
                    began_at.push((next, lines.len()));
                    lines.push(ThreadLine::Relay(swap(
                        turn.session,
                        agent_profile,
                        stand_in,
                        is_back,
                    )));
                }
                Writer::StandIn(_) | Writer::OwnModel => {}
            }
            now = next;
            lines.extend(at.map(|at| {
                let mut latest = began_at.iter().rev();
                let relay = latest.find(|(stretch, _)| *stretch == now && !now.is_pick());
                ThreadLine::Said(Said {
                    at,
                    author: author(turn, writer),
                    relay: relay.map(|(_, place)| *place),
                })
            }));
        }
        let mut had: BTreeMap<SessionId, usize> = BTreeMap::new();
        for line in &mut lines {
            if let ThreadLine::Relay(relay) = line {
                let had = had.entry(relay.session.clone()).or_default();
                relay.nth = *had;
                *had += 1;
            }
        }
        Self {
            lines,
            goes_on: conversation.last().active && !now.is_pick(),
        }
    }
}

fn steps_of<'a>(
    conversation: &Conversation<'a, SessionView>,
    entries: &[Entry<'a>],
) -> Vec<Step<'a>> {
    let mut steps = Vec::new();
    for (place, turn) in conversation.turns().enumerate() {
        let before = turn.before.filter(|_| turn.model_since == place);
        steps.extend(before.map(|before| Step::TakesOver { before, turn }));

        let own = entries.iter().filter(|it| it.session == &turn.session.id);
        let mut own: Vec<_> = own.collect();
        own.sort_by_key(|entry| entry.seq);
        let last = own.last().map(|entry| entry.writer);
        steps.extend(own.into_iter().map(|entry| Step::Moment {
            turn,
            at: Some(entry.at),
            writer: entry.writer,
        }));
        // The model it runs now may have done nothing yet.
        steps.push(Step::Moment {
            turn,
            at: None,
            writer: runs_now(turn.session, last),
        });
    }
    // A reason stands for the whole stretch, wherever in it the CLI said it.
    fill_reasons(steps.iter_mut());
    fill_reasons(steps.iter_mut().rev());
    steps
}

/// Gives each thing with no reason the one that came before it in its stretch.
fn fill_reasons<'a: 's, 's>(steps: impl Iterator<Item = &'s mut Step<'a>>) {
    let mut last: Option<&'a StandInView> = None;
    for step in steps {
        let Step::Moment { writer, .. } = step else {
            last = None;
            continue;
        };
        match writer {
            Writer::OwnModel => last = None,
            Writer::StandIn(it) => match last.filter(|last| last.is_same_model(it)) {
                Some(last) if it.because.is_none() => *it = last,
                _ => last = Some(it),
            },
        }
    }
}

/// The model that `session` runs, where `last` did the last thing.
fn runs_now<'a>(session: &'a SessionView, last: Option<Writer<'a>>) -> Writer<'a> {
    let stopped = |name: &str| {
        let mut earlier = session.earlier_stand_ins.iter();
        earlier.any(|it| it.model_name == name)
    };
    match (&session.stand_in, last) {
        (Some(stand_in), _) => Writer::StandIn(stand_in),
        // What it does reaches a screen before the session that says who came in.
        (None, Some(Writer::StandIn(last))) if !stopped(&last.model_name) => Writer::StandIn(last),
        (None, _) => Writer::OwnModel,
    }
}

const fn stretch_of<'a>(turn: &Turn<'a, SessionView>, writer: Writer<'a>) -> Stretch<'a> {
    match writer {
        Writer::OwnModel => Stretch::of_own(turn),
        Writer::StandIn(stand_in) => Stretch::StandIn {
            name: stand_in.model_name.as_str(),
            from: stand_in.from.as_str(),
            because: stand_in.because,
        },
    }
}

/// Whether `stretch`, which the steps `after` go on with, ends where the model it came in for is
/// back.
fn gives_back<'a, 's>(after: impl Iterator<Item = &'s Step<'a>>, stretch: Stretch<'a>) -> bool
where
    'a: 's,
{
    let mut after = after.filter_map(|step| match step {
        Step::TakesOver { .. } => Some(None),
        Step::Moment { turn, writer, .. } => {
            let ends = stretch_of(turn, *writer) != stretch;
            ends.then_some(Some(*writer))
        }
    });
    matches!(after.next(), Some(Some(Writer::OwnModel)))
}

/// The agent profile as the session opened, even after a rebind.
pub(crate) fn agent_profile_of(
    session: &SessionView,
) -> (Option<String>, Option<AgentProfileIcon>) {
    if session.agent_profile.is_empty() {
        return (None, None);
    }
    (Some(session.agent_profile.clone()), session.icon)
}

fn author(turn: &Turn<'_, SessionView>, writer: Writer<'_>) -> Author {
    let (name, is_pick) = match writer {
        Writer::OwnModel => (&turn.session.model_name, turn.is_pick),
        Writer::StandIn(stand_in) => (&stand_in.model_name, false),
    };
    let (agent_profile, icon) = agent_profile_of(turn.session);
    Author {
        agent_profile,
        icon,
        name: name.clone(),
        cli: turn.session.cli,
        is_pick,
    }
}

/// The agent profile whose list says who takes over from the session of `turn`: the one its step names, or
/// the one a person has named since. One that took over does so in the place of that agent profile, and a
/// session after a restart is where the one before it was.
fn leads<'a>(
    conversation: &Conversation<'a, SessionView>,
    turn: &Turn<'a, SessionView>,
) -> &'a str {
    let is_named = |turn: &Turn<'a, SessionView>| {
        let agent_profile = &turn.session.agent_profile;
        turn.session.took_over.is_none()
            && turn
                .before
                .is_none_or(|it| it.agent_profile != *agent_profile)
    };
    let named = conversation.back_from(turn).find(is_named);
    &named
        .map_or(conversation.first(), |turn| turn.session)
        .agent_profile
}

/// The CLI of `session`, which `leader` leads, went on with `stand_in`.
fn swap(session: &SessionView, leader: &str, stand_in: &StandInView, is_back: bool) -> Relay {
    let is_flagged = stand_in.because == Some(RelayCause::Flagged);
    let (agent_profile, icon) = agent_profile_of(session);
    Relay {
        session: session.id.clone(),
        agent_profile,
        icon,
        nth: 0,
        figure: Figure::of_stand_in(stand_in, session.cli),
        sentence: stand_in.sentence(&cli_name(session), is_back),
        list_of: (is_flagged && session.distinct.is_none()).then(|| leader.to_owned()),
    }
}

/// `next` goes on with the work of `before` on another model.
fn takeover(role: &str, before: &SessionView, next: &SessionView) -> Relay {
    let took_over = next.took_over.as_ref();
    let stand_in = before.stand_in.as_ref();
    let answered = stand_in.map_or(&before.model_name, |it| &it.model_name);
    // A CLI can try to move to a model that the organization does not allow, which does nothing.
    let was_cut = |it: &&TookOverView| it.because == RelayCause::NotAllowed && it.from != *answered;
    let cut = took_over.filter(was_cut);
    let from = took_over.filter(|_| cut.is_none());
    let from = from.map_or(answered, |it| &it.from);
    let to = &next.model_name;
    let on = if from == to {
        format!(" on {}", cli_name(next))
    } else {
        String::new()
    };
    let why = match (cut, took_over) {
        (Some(it), _) => {
            let (cli, words) = (cli_name(before), it.because.words());
            format!("{cli} tried to move to {}, which {words}.", it.from)
        }
        (None, Some(it)) => format!("{from} {}.", it.because.words()),
        (None, None) => "A person changed the model.".to_owned(),
    };
    let label = label_of_session(took_over, from);
    let (agent_profile, icon) = agent_profile_of(next);
    let handoff = match agent_profile.as_deref() {
        Some(name) if name != role && name != before.agent_profile => {
            format!("{name} takes over as {role}")
        }
        _ => format!("{role} goes on"),
    };
    Relay {
        session: next.id.clone(),
        agent_profile,
        icon,
        nth: 0,
        figure: Figure::relay((from, before.cli), (to, next.cli), label),
        sentence: format!(
            "{why} {handoff} with {to}{on}, which gets the files as they are and a summary."
        ),
        list_of: None,
    }
}

/// What people call the CLI of `session`.
fn cli_name(session: &SessionView) -> String {
    let provider = ProviderId::parse(&session.provider);
    provider.map_or_else(
        |_| session.provider.clone(),
        |provider| provider_name(&provider, session.cli),
    )
}

/// The role that `conversation` is of: which reviewer it is, or the agent profile its step names. A
/// session that took over can run another agent profile, and is still of that role.
#[must_use]
pub fn role_of<'a>(conversation: &Conversation<'a, SessionView>) -> &'a str {
    let first = conversation.first();
    let accounting = first.accounting.as_ref();
    let reviewer = accounting.and_then(|it| it.review_role.as_deref());
    reviewer.unwrap_or(&first.agent_profile)
}

/// The conversation of `sessions` that the session `id` is of.
#[must_use]
pub fn conversation_of<'a>(
    sessions: &'a [SessionView],
    id: &SessionId,
) -> Option<Conversation<'a, SessionView>> {
    let mut all = conversations(sessions).into_iter();
    all.find(|conversation| conversation.has(id))
}

/// Who works in a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepAgent {
    /// Which reviewer it is, or which task it is at. Absent where the whole step reads the same.
    pub role: Option<String>,
    /// Who actually works, or the configured agent profile until the first session opens.
    pub agent_profile: Option<String>,
    pub icon: Option<AgentProfileIcon>,
    pub figure: Figure,
}

/// Who runs the step `node` of a run with `sessions`: the conversations that are of this visit, or
/// what a seat starts with until one is. Reviewers are told apart always, and tasks once they do
/// not read the same.
///
/// A conversation can begin on an earlier visit: the answer to a question and a restart of the
/// daemon each open a visit of their own. A reviewer whose review of an earlier visit stays opens
/// none in this one, so it is who made that review.
#[must_use]
pub fn step_agents(sessions: &[SessionView], node: &NodeRouteView) -> Vec<StepAgent> {
    let mut ran = conversations(sessions);
    ran.retain(|it| it.last().node == node.path);
    let is_of_this_visit = |it: &Conversation<'_, SessionView>| it.last().visit == node.visits;
    let starts = |seat: &SeatView| StepAgent {
        role: None,
        agent_profile: Some(seat.agent_profile.to_string()),
        icon: seat.icon,
        figure: Figure::model(&seat.model, seat.cli),
    };
    let worked = |it: &Conversation<'_, SessionView>| {
        let (agent_profile, icon) = agent_profile_of(it.last());
        StepAgent {
            role: None,
            agent_profile,
            icon,
            figure: it.figure(),
        }
    };
    if node.seats.len() > 1 {
        let agents = node.seats.iter().map(|seat| {
            let review = node
                .review_roles
                .get(seat.role.as_str())
                .and_then(Option::as_ref);
            let own = ran.iter().rfind(|it| match review {
                Some(session) => &it.last().id == session,
                None => {
                    role_of(it) == seat.role.as_str()
                        && (node.standing == StepStanding::Done || is_of_this_visit(it))
                }
            });
            StepAgent {
                role: Some(seat.role.to_string()),
                ..own.map_or_else(|| starts(seat), worked)
            }
        });
        return agents.collect();
    }
    ran.retain(is_of_this_visit);
    let mut agents: Vec<_> = ran.iter().map(worked).collect();
    let Some(first) = agents.first() else {
        return node.seats.iter().map(starts).collect();
    };
    if agents.iter().all(|agent| agent == first) {
        agents.truncate(1);
        return agents;
    }
    for (agent, it) in agents.iter_mut().zip(&ran) {
        let accounting = it.first().accounting.as_ref();
        let task = accounting.and_then(|it| it.task.as_deref());
        agent.role = Some(task.unwrap_or(role_of(it)).to_owned());
    }
    agents
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{json, Value};
    use yunta_domain::relay::{label_of, Part};
    use yunta_domain::session_model::StandInView;

    use super::*;

    /// The cases that both readings are held to.
    #[derive(Deserialize)]
    struct Cases {
        causes: BTreeMap<String, (String, String)>,
        conversations: Vec<Case>,
        links: Vec<Links>,
        rows: Vec<Row>,
        steps: Vec<Step>,
    }

    #[derive(Deserialize)]
    struct Case {
        case: String,
        sessions: Vec<Value>,
        entries: Vec<Heard>,
        reads: Vec<Reads>,
    }

    /// An entry as a screen has it.
    #[derive(Deserialize)]
    struct Heard {
        session: u8,
        seq: u64,
        stand_in: Option<StandInView>,
    }

    /// What one conversation reads as.
    #[derive(Debug, PartialEq, Deserialize)]
    struct Reads {
        sessions: Vec<u8>,
        plain: String,
        spoken: String,
        parts: Vec<String>,
        thread: Vec<Value>,
        goes_on: bool,
    }

    #[derive(Deserialize)]
    struct Links {
        case: String,
        sessions: Vec<Value>,
        conversations: Vec<Vec<u8>>,
    }

    /// What a row that has the sessions `row` shows of the conversation of `sessions`: each relay
    /// by its models and its number, and each thing said by its place, with how far the line goes
    /// beside it.
    #[derive(Deserialize)]
    struct Row {
        case: String,
        sessions: Vec<Value>,
        entries: Vec<Heard>,
        row: Vec<u8>,
        shows: Vec<String>,
    }

    #[derive(Deserialize)]
    struct Step {
        case: String,
        visits: u32,
        #[serde(default)]
        standing: Option<StepStanding>,
        #[serde(default)]
        review_roles: BTreeMap<String, Option<u8>>,
        seats: Vec<Value>,
        sessions: Vec<Value>,
        agents: Vec<Value>,
    }

    fn cases() -> Cases {
        let cases = include_str!("../../testkit/data/relay.json");
        serde_json::from_str(cases).expect("the cases parse")
    }

    fn id(number: u8) -> SessionId {
        SessionId::from_parts(7, number.into())
    }

    /// `heard` as a screen gives it, where `ids` has the session of each.
    fn entries_of<'a>(heard: &'a [Heard], ids: &'a [SessionId]) -> Vec<Entry<'a>> {
        let entries = heard.iter().zip(ids).enumerate();
        let entries = entries.map(|(at, (entry, session))| Entry {
            at,
            session,
            seq: entry.seq,
            writer: entry.stand_in.as_ref().into(),
        });
        entries.collect()
    }

    /// The number a case gives the session `id`.
    fn number(id: &SessionId) -> u8 {
        let mut numbers = 0..=u8::MAX;
        let number = numbers.find(|number| &self::id(*number) == id);
        number.expect("a session of the case")
    }

    /// A session of `run.get` with what a case says of it, and a common value for the rest.
    fn session(of: &Value) -> SessionView {
        let text = |key: &str, or: &str| of[key].as_str().unwrap_or(or).to_owned();
        let number = |key: &str| of[key].as_u64().and_then(|it| u8::try_from(it).ok());
        let provider = text("provider", "claude");
        let model_name = text("model_name", "Opus 5.6");
        let mut session = json!({
            "id": id(number("id").expect("an id")),
            "goes_on_from": number("goes_on_from").map(id),
            "node": text("node", "build"),
            "visit": of["visit"].as_u64().unwrap_or(1),
            "agent_profile": text("agent_profile", "builder"),
            "cli": of.get("cli").cloned().unwrap_or_else(|| provider.clone().into()),
            "provider": provider,
            "model": text("model", &model_name),
            "model_name": model_name,
            "active": of["is_over"] != true,
            "standing": if of["is_over"] == true { "closed" } else { "running" },
            "backend": "seatbelt",
            "accounting": {
                "task": of["task"],
                "review_role": of["review_role"],
                "tokens": yunta_domain::spend::TokenTotals::default(),
                "turns": 0,
                "prompt_bytes": 0,
                "tool_calls": 0,
                "tool_errors": 0,
                "repair_turns": 0,
            },
        });
        for key in [
            "icon",
            "effort",
            "distinct",
            "took_over",
            "stand_in",
            "earlier_stand_ins",
        ] {
            if let Some(said) = of.get(key) {
                session[key] = said.clone();
            }
        }
        serde_json::from_value(session).expect("a session")
    }

    /// Reached by: `crates/domain/src/relay.rs`, `crates/protocol/src/views.rs`
    #[test]
    fn each_answer_keeps_its_agent_profile_through_a_fallback_a_cli_swap_and_a_rebind() {
        let stand_in = json!({"model_name": "Opus 4.8", "from": "Opus 5.6", "because": "flagged"});
        let sessions = [
            session(&json!({"id": 1, "agent_profile": "builder", "icon": "cat"})),
            session(&json!({
                "id": 2, "goes_on_from": 1, "agent_profile": "reserve", "icon": "owl",
                "took_over": {"from": "Opus 5.6", "because": "down"}, "stand_in": stand_in
            })),
            session(
                &json!({"id": 3, "goes_on_from": 2, "agent_profile": "reserve", "icon": "fox"}),
            ),
        ];
        let heard: Vec<Heard> = serde_json::from_value(json!([
            {"session": 3, "seq": 1}, {"session": 1, "seq": 1},
            {"session": 2, "seq": 1, "stand_in": stand_in}
        ]))
        .expect("entries from all three sessions");
        let ids = heard.iter().map(|it| id(it.session)).collect::<Vec<_>>();
        let conversation = conversation_of(&sessions, &id(2)).expect("one conversation");
        let thread = Thread::of(&conversation, &entries_of(&heard, &ids));
        let lines = thread.lines.iter().map(|line| match line {
            ThreadLine::Relay(relay) => ("relay", relay.agent_profile.as_deref(), relay.icon),
            ThreadLine::Said(Said { author, .. }) => (
                author.name.as_str(),
                author.agent_profile.as_deref(),
                author.icon,
            ),
        });
        assert_eq!(
            lines.collect::<Vec<_>>(),
            [
                ("Opus 5.6", Some("builder"), Some(AgentProfileIcon::Cat)),
                ("relay", Some("reserve"), Some(AgentProfileIcon::Owl)),
                ("relay", Some("reserve"), Some(AgentProfileIcon::Owl)),
                ("Opus 4.8", Some("reserve"), Some(AgentProfileIcon::Owl)),
                ("Opus 5.6", Some("reserve"), Some(AgentProfileIcon::Fox)),
            ]
        );
    }

    fn parts(figure: &Figure) -> Vec<String> {
        let part = |(joint, part): (Option<yunta_domain::relay::Joint>, &Part)| {
            let joint = joint.map(|joint| format!("{} ", joint.spoken()));
            let cli = part.cli.map_or("unknown", |cli| cli.profile().id);
            let mark = part.marked.then(|| format!("[{cli}] "));
            let muted = if part.muted { " (muted)" } else { "" };
            let (joint, mark) = (joint.unwrap_or_default(), mark.unwrap_or_default());
            format!("{joint}{mark}{}{muted}", part.words())
        };
        figure.parts().map(part).collect()
    }

    fn line(line: &ThreadLine) -> Value {
        match line {
            ThreadLine::Relay(relay) => json!({
                "session": number(&relay.session),
                "figure": relay.figure.to_string(),
                "sentence": relay.sentence,
                "list_of": relay.list_of,
            }),
            ThreadLine::Said(said) => {
                let along = if said.along() { " ┆" } else { "" };
                let Author { name, is_pick, .. } = &said.author;
                let pick = if *is_pick { " (pick)" } else { "" };
                format!("{}{along} {name}{pick}", said.at).into()
            }
        }
    }

    /// Every surface says who answers in a conversation the same way: its figure, its plain text,
    /// who did each thing, and what a relay says.
    ///
    /// Reached by: `crates/domain/src/relay.rs`, `crates/domain/src/session_model.rs`,
    /// `crates/testkit/data/relay.json`, `web/src/features/models/relay.ts`
    #[test]
    fn a_conversation_reads_the_same_on_every_surface() {
        for of in cases().conversations {
            let sessions: Vec<_> = of.sessions.iter().map(session).collect();
            let ids: Vec<_> = of.entries.iter().map(|entry| id(entry.session)).collect();
            let entries = entries_of(&of.entries, &ids);
            let reads = conversations(&sessions).into_iter().map(|conversation| {
                let figure = conversation.figure();
                let thread = Thread::of(&conversation, &entries);
                Reads {
                    sessions: conversation.sessions().map(|it| number(&it.id)).collect(),
                    plain: figure.to_string(),
                    spoken: figure.spoken(),
                    parts: parts(&figure),
                    thread: thread.lines.iter().map(line).collect(),
                    goes_on: thread.goes_on,
                }
            });
            assert_eq!(reads.collect::<Vec<_>>(), of.reads, "{}", of.case);
        }
    }

    fn in_words(shown: Shown) -> String {
        let (words, along) = match shown {
            Shown::Relay(relay, along) => (
                format!("{} #{}", relay.figure.names(), relay.nth),
                Some(along),
            ),
            Shown::Said(said, along) => (said.at.to_string(), along),
        };
        let along = match along {
            None => "",
            Some(Along::Through) => " ┆",
            Some(Along::Ends) => " ┴",
            Some(Along::GoesOn) => " …",
        };
        format!("{words}{along}")
    }

    /// A screen shows a conversation in rows, one for each visit of its step.
    ///
    /// Reached by: `crates/domain/src/relay.rs`, `crates/testkit/data/relay.json`,
    /// `web/src/features/models/relay.ts`
    #[test]
    fn a_row_shows_its_part_of_a_conversation() {
        for of in cases().rows {
            let sessions: Vec<_> = of.sessions.iter().map(session).collect();
            let ids: Vec<_> = of.entries.iter().map(|entry| id(entry.session)).collect();
            let entries = entries_of(&of.entries, &ids);
            let has = |id: &SessionId| of.row.contains(&number(id));
            let conversations = conversations(&sessions);
            let [conversation] = conversations.as_slice() else {
                panic!("{}: one conversation", of.case);
            };
            let shown = Shown::in_a_row(conversation, &entries, has).into_iter();
            assert_eq!(
                shown.map(in_words).collect::<Vec<_>>(),
                of.shows,
                "{}",
                of.case
            );
        }
    }

    /// A worker sends its own events, so a link can say anything.
    ///
    /// Reached by: `crates/domain/src/relay.rs`, `crates/testkit/data/relay.json`,
    /// `web/src/features/models/relay.ts`
    #[test]
    fn a_link_that_makes_no_sense_joins_nothing() {
        for of in cases().links {
            let sessions: Vec<_> = of.sessions.iter().map(session).collect();
            let joined = conversations(&sessions).into_iter().map(|conversation| {
                let ids = conversation.sessions().map(|it| number(&it.id));
                ids.collect::<Vec<_>>()
            });
            assert_eq!(joined.collect::<Vec<_>>(), of.conversations, "{}", of.case);
        }
    }

    /// Reached by: `crates/domain/src/session_model.rs`, `crates/testkit/data/relay.json`,
    /// `web/src/features/models/relay.ts`
    #[test]
    fn a_cause_has_one_label_and_one_sentence() {
        for (cause, (label, words)) in cases().causes {
            let of: RelayCause = serde_json::from_value(json!(cause)).expect("a cause");
            assert_eq!(
                (label_of(Some(of)), of.words()),
                (&*label, &*words),
                "{cause}"
            );
        }
    }

    /// Reached by: `crates/domain/src/relay.rs`, `crates/testkit/data/relay.json`,
    /// `web/src/features/models/relay.ts`
    #[test]
    fn a_step_says_who_runs_each_of_its_seats() {
        for of in cases().steps {
            let seats = of.seats.into_iter().map(|mut seat| {
                if seat["agent_profile"].is_null() {
                    seat["agent_profile"] = seat["role"].clone();
                }
                if seat["picked"].is_null() {
                    seat["picked"] = json!(false);
                }
                seat
            });
            let reviews = of.review_roles.into_iter();
            let reviews = reviews.map(|(role, session)| (role, session.map(id)));
            let node = json!({
                "path": "build",
                "kind": "agent",
                "in_walk": true,
                "standing": of.standing.unwrap_or(StepStanding::Running),
                "review_roles": reviews.collect::<BTreeMap<_, _>>(),
                "visits": of.visits,
                "seats": seats.collect::<Vec<_>>(),
            });
            let node: NodeRouteView = serde_json::from_value(node).expect("a step");
            let sessions: Vec<_> = of.sessions.iter().map(session).collect();
            let agents = step_agents(&sessions, &node).into_iter().map(|agent| {
                let mut shown =
                    json!({ "agent_profile": agent.agent_profile, "figure": agent.figure.to_string() });
                if let Some(role) = agent.role {
                    shown["role"] = role.into();
                }
                if let Some(icon) = agent.icon {
                    shown["icon"] = json!(icon);
                }
                shown
            });
            assert_eq!(agents.collect::<Vec<_>>(), of.agents, "{}", of.case);
        }
    }
}
