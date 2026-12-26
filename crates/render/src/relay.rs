//! What a screen draws of a run where its model changes: who wrote each answer of a conversation,
//! the relay that goes before it, and who runs each step.
//!
//! `yunta_domain::relay` joins the sessions of a run into conversations and says who answers in
//! each. Here [`Thread`] puts what was said in order, with a [`Relay`] wherever another model
//! comes in, and [`step_agents`] gives the figure of each seat of a step. [`Shown::all`] adds how
//! far the line along a stretch goes beside each thing, and [`Beside`] says all of it for a screen
//! that has the entries of a whole run as they came.
//!
//! No screen looks for the author of an answer by its number: two sessions of one conversation
//! repeat a `seq`, so a [`Said`] names its entry by its place in what the screen gave.
//!
//! The web reads the same in `web/src/features/models/relay.ts`. The cases of
//! `crates/testkit/data/relay.json` hold both.

use std::collections::BTreeMap;

use yunta_domain::config::{provider_name, KnownCli};
use yunta_domain::id::{ProviderId, SessionId};
use yunta_domain::relay::{conversations, label_of, label_of_session, Conversation, Figure, Turn};
use yunta_domain::session_model::{RelayCause, StandInView};
use yunta_protocol::views::{NodeRouteView, SessionView, VoiceMessage};

/// Something of a session that a screen shows, as the screen has it.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    /// Its place in what the screen has, by which a [`Said`] names it.
    pub at: usize,
    pub session: &'a SessionId,
    pub seq: u64,
    /// Absent for a tool call, a message of the person or a notice, which no model signs.
    pub writer: Option<Writer<'a>>,
}

/// Who wrote an answer.
#[derive(Debug, Clone, Copy)]
pub enum Writer<'a> {
    /// The model its session was asked to run.
    OwnModel,
    /// The one that the CLI put in its place.
    StandIn(&'a StandInView),
}

impl<'a> Writer<'a> {
    /// The writer of an answer that says it is by `stand_in`.
    #[must_use]
    pub fn of_answer(stand_in: Option<&'a StandInView>) -> Self {
        stand_in.map_or(Self::OwnModel, Self::StandIn)
    }
}

impl<'a> Entry<'a> {
    /// `message` at its place `at` in what the screen has.
    #[must_use]
    pub fn of_message(at: usize, message: &'a VoiceMessage) -> Self {
        let is_answer = message.kind == "voice" && message.tool_call.is_none();
        Self {
            at,
            session: &message.session_id,
            seq: message.seq,
            writer: is_answer.then(|| Writer::of_answer(message.stand_in.as_deref())),
        }
    }
}

/// A conversation as a screen shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub lines: Vec<ThreadLine>,
    /// Whether another model than the one a person picked is at work, so the line along its
    /// answers has no end yet.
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
    /// How many relays that session had before it. With the session it says which one this is,
    /// while more comes in.
    pub nth: usize,
    /// The model that stopped and the one that goes on, with why in its label.
    pub figure: Figure,
    /// What happened, in whole sentences.
    pub sentence: String,
    /// The runner whose list says who takes over the next time, where that list changes anything.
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
    /// Who wrote it, when it is an answer.
    pub author: Option<Author>,
    /// The place in its thread of the relay that its stretch began with. `None` where the model a
    /// person picked answers.
    pub relay: Option<usize>,
}

impl Said {
    /// Whether it is of a stretch where another model than the pick answers.
    #[must_use]
    pub const fn along(&self) -> bool {
        self.relay.is_some()
    }
}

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
    /// `lines`, which a screen shows one after the other. `goes_on` is the one of their thread.
    #[must_use]
    pub fn all(lines: Vec<ThreadLine>, goes_on: bool) -> Vec<Self> {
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
    /// `Opus 4.8`.
    pub name: String,
    pub cli: Option<KnownCli>,
    /// Whether it is the model a person picked.
    pub is_pick: bool,
}

/// Who answers for a while. Two answers in a row of one of these are one stretch.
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
    /// The entry `at`, or the end of what the session of `turn` has. `answers` says who answers
    /// there, when that says it.
    Moment {
        turn: Turn<'a, SessionView>,
        at: Option<usize>,
        answers: Option<Writer<'a>>,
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
        // The place of each relay, with the stretch it began.
        let mut begun: Vec<(Stretch<'_>, usize)> = Vec::new();
        let mut now = Stretch::Own {
            since: 0,
            is_pick: true,
        };
        for (place, step) in steps.iter().enumerate() {
            let (turn, at, answers) = match step {
                Step::TakesOver { before, turn } => {
                    now = Stretch::of_own(turn);
                    begun.push((now, lines.len()));
                    lines.push(ThreadLine::Relay(takeover(role, before, turn.session)));
                    continue;
                }
                Step::Moment { turn, at, answers } => (turn, *at, *answers),
            };
            let next = answers.map_or(now, |writer| stretch_of(turn, writer));
            if let Some(Writer::StandIn(stand_in)) = answers.filter(|_| next != now) {
                if at.is_none() && passes_over(steps.get(place + 1), stand_in) {
                    continue;
                }
                let after = steps.iter().skip(place + 1);
                let is_back = gives_back(after, next);
                let runner = leads(conversation, turn);
                begun.push((next, lines.len()));
                lines.push(ThreadLine::Relay(swap(
                    turn.session,
                    runner,
                    stand_in,
                    is_back,
                )));
            }
            now = next;
            lines.extend(at.map(|at| {
                let mut begun = begun.iter().rev();
                let relay = begun.find(|(stretch, _)| *stretch == now && !now.is_pick());
                ThreadLine::Said(Said {
                    at,
                    author: answers.map(|writer| author(turn, writer)),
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

    /// The last `count` entries that a screen `shows`, with the relays among them. Where the first
    /// of them is of a stretch that began before, the relay of that stretch comes first.
    #[must_use]
    pub fn last(self, count: usize, shows: impl Fn(&Said) -> bool) -> Vec<ThreadLine> {
        let shown = self.lines.iter().enumerate().rev();
        let mut shown = shown.filter_map(|(place, line)| match line {
            ThreadLine::Said(said) if shows(said) => Some((place, said.relay)),
            ThreadLine::Said(_) | ThreadLine::Relay(_) => None,
        });
        // With fewer than `count`, everything since the beginning is among them.
        let (from, relay) = shown.nth(count.saturating_sub(1)).unwrap_or((0, None));
        let lines = self.lines.into_iter().enumerate();
        let last = lines.filter(|(place, line)| match line {
            ThreadLine::Relay(_) => *place >= from || Some(*place) == relay,
            ThreadLine::Said(said) => *place >= from && shows(said),
        });
        last.map(|(_, line)| line).collect()
    }
}

/// What goes beside the entries of a whole run, on a screen that has them as they came and not by
/// conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Beside {
    entries: BTreeMap<usize, BesideEntry>,
    /// Where another model came in and has said nothing yet.
    pub at_the_end: Vec<(Relay, Along)>,
}

/// What goes beside one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BesideEntry {
    /// The relays that go before it, with how far the line goes under each.
    pub relays: Vec<(Relay, Along)>,
    /// The role and the visit that its conversation is of.
    pub role: String,
    pub visit: String,
    /// Who wrote it, when it is an answer.
    pub author: Option<Author>,
    pub along: Option<Along>,
}

impl Beside {
    #[must_use]
    pub fn of(sessions: &[SessionView], entries: &[Entry<'_>]) -> Self {
        let mut beside = Self::default();
        for conversation in conversations(sessions) {
            let (role, visit) = (role_of(&conversation), visit_of(&conversation));
            let Thread { lines, goes_on } = Thread::of(&conversation, entries);
            let mut waiting = Vec::new();
            for line in Shown::all(lines, goes_on) {
                match line {
                    Shown::Relay(relay, along) => waiting.push((relay, along)),
                    Shown::Said(said, along) => {
                        let entry = BesideEntry {
                            relays: std::mem::take(&mut waiting),
                            role: role.to_owned(),
                            visit: visit.clone(),
                            author: said.author,
                            along,
                        };
                        beside.entries.insert(said.at, entry);
                    }
                }
            }
            // One that ended says nothing more, and its answers can be gone from the screen.
            if conversation.last().active {
                beside.at_the_end.extend(waiting);
            }
        }
        beside
    }

    /// What goes beside the entry `at`. `None` for one of no session that the run has.
    #[must_use]
    pub fn entry(&self, at: usize) -> Option<&BesideEntry> {
        self.entries.get(&at)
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
        let last_answer = own.iter().rev().find_map(|entry| entry.writer);
        steps.extend(own.into_iter().map(|entry| Step::Moment {
            turn,
            at: Some(entry.at),
            answers: entry.writer,
        }));
        // The model it runs now may have answered nothing yet.
        steps.push(Step::Moment {
            turn,
            at: None,
            answers: Some(runs_now(turn.session, last_answer)),
        });
    }
    // A reason stands for the whole stretch, wherever in it the CLI said it.
    fill_reasons(steps.iter_mut());
    fill_reasons(steps.iter_mut().rev());
    steps
}

/// Gives each answer with no reason the one that came before it in its stretch.
fn fill_reasons<'a: 's, 's>(steps: impl Iterator<Item = &'s mut Step<'a>>) {
    let mut last: Option<&'a StandInView> = None;
    for step in steps {
        let Step::Moment { answers, .. } = step else {
            last = None;
            continue;
        };
        match answers {
            None => {}
            Some(Writer::OwnModel) => last = None,
            Some(Writer::StandIn(it)) => {
                let same = |last: &&StandInView| {
                    (&last.model_name, &last.from) == (&it.model_name, &it.from)
                };
                match last.filter(same) {
                    Some(last) if it.because.is_none() => *it = last,
                    _ => last = Some(it),
                }
            }
        }
    }
}

/// The model that `session` runs, where `last` wrote its last answer.
fn runs_now<'a>(session: &'a SessionView, last: Option<Writer<'a>>) -> Writer<'a> {
    let stopped = |name: &str| {
        let mut earlier = session.earlier_stand_ins.iter();
        earlier.any(|it| it.model_name == name)
    };
    match (&session.stand_in, last) {
        (Some(stand_in), _) => Writer::StandIn(stand_in),
        // An answer reaches a screen before the session that says who came in.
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

/// Whether `step` gives the work to another session for the model that `stand_in` came in for, so
/// `stand_in`, which has said nothing, is no part of what a person follows.
fn passes_over(step: Option<&Step<'_>>, stand_in: &StandInView) -> bool {
    let Some(Step::TakesOver { turn, .. }) = step else {
        return false;
    };
    let took_over = turn.session.took_over.as_ref();
    took_over.is_some_and(|it| it.from == stand_in.from)
}

/// Whether `stretch`, which the steps `after` go on with, ends where the model it came in for
/// answers again.
fn gives_back<'a, 's>(after: impl Iterator<Item = &'s Step<'a>>, stretch: Stretch<'a>) -> bool
where
    'a: 's,
{
    let mut after = after.filter_map(|step| match step {
        Step::TakesOver { .. } => Some(None),
        Step::Moment { turn, answers, .. } => {
            let answers = (*answers)?;
            let ends = stretch_of(turn, answers) != stretch;
            ends.then_some(Some(answers))
        }
    });
    matches!(after.next(), Some(Some(Writer::OwnModel)))
}

fn author(turn: &Turn<'_, SessionView>, writer: Writer<'_>) -> Author {
    let (name, is_pick) = match writer {
        Writer::OwnModel => (&turn.session.model_name, turn.is_pick),
        Writer::StandIn(stand_in) => (&stand_in.model_name, false),
    };
    Author {
        name: name.clone(),
        cli: turn.session.cli,
        is_pick,
    }
}

/// The runner whose list says who takes over from the session of `turn`: the one its step names, or
/// the one a person has named since. One that took over does so in the place of that runner, and a
/// session after a restart is where the one before it was.
fn leads<'a>(
    conversation: &Conversation<'a, SessionView>,
    turn: &Turn<'a, SessionView>,
) -> &'a str {
    let is_named = |turn: &Turn<'a, SessionView>| {
        let runner = &turn.session.runner;
        turn.session.took_over.is_none() && turn.before.is_none_or(|it| it.runner != *runner)
    };
    let named = conversation.back_from(turn).find(is_named);
    &named
        .map_or(conversation.first(), |turn| turn.session)
        .runner
}

/// The CLI of `session`, which `runner` leads, went on with `stand_in`.
fn swap(session: &SessionView, runner: &str, stand_in: &StandInView, is_back: bool) -> Relay {
    let from = (stand_in.from.as_str(), session.cli);
    let to = (stand_in.model_name.as_str(), session.cli);
    let is_flagged = stand_in.because == Some(RelayCause::Flagged);
    Relay {
        session: session.id.clone(),
        nth: 0,
        figure: Figure::relay(from, to, label_of(stand_in.because)),
        sentence: stand_in.sentence(&cli_name(session), is_back),
        list_of: (is_flagged && session.distinct.is_none()).then(|| runner.to_owned()),
    }
}

/// `next` goes on with the work of `before` on another model.
fn takeover(role: &str, before: &SessionView, next: &SessionView) -> Relay {
    let took_over = next.took_over.as_ref();
    let stand_in = before.stand_in.as_ref();
    let answered = stand_in.map_or(&before.model_name, |it| &it.model_name);
    let from = took_over.map_or(answered, |it| &it.from);
    let to = &next.model_name;
    let on = if from == to {
        format!(" on {}", cli_name(next))
    } else {
        String::new()
    };
    let why = match took_over {
        Some(it) => format!("{from} {}.", it.because.words()),
        None => "A person changed the model.".to_owned(),
    };
    let label = label_of_session(took_over);
    Relay {
        session: next.id.clone(),
        nth: 0,
        figure: Figure::relay((from, before.cli), (to, next.cli), label),
        sentence: format!(
            "{why} {role} goes on with {to}{on}, which gets the files as they are and a summary."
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

/// The role that `conversation` is of: which reviewer it is, or the runner its step names. A
/// session that took over can run another runner, and is still of that role.
#[must_use]
pub fn role_of<'a>(conversation: &Conversation<'a, SessionView>) -> &'a str {
    let first = conversation.first();
    let accounting = first.accounting.as_ref();
    let reviewer = accounting.and_then(|it| it.review_role.as_deref());
    reviewer.unwrap_or(&first.runner)
}

/// The visit that `conversation` is of, as an answer says it: `implement`, and from the second one
/// on `implement · visit 2`. A session that goes on after an answer or a restart opens a visit of
/// its own, and is still of the one where its conversation began.
#[must_use]
pub fn visit_of(conversation: &Conversation<'_, SessionView>) -> String {
    let SessionView { node, visit, .. } = conversation.first();
    if *visit > 1 {
        format!("{node} · visit {visit}")
    } else {
        node.to_string()
    }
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

/// Who has one seat of a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepAgent {
    /// Which reviewer it is. Absent when the step has one session.
    pub role: Option<String>,
    pub figure: Figure,
}

/// Who runs the step `node` of a run with `sessions`: for each seat its last conversation, when that
/// one is of this visit, else what the seat starts with. A run whose steps say no seats has its
/// conversations alone.
///
/// A conversation can begin on an earlier visit: the answer to a question and a restart of the
/// daemon each open a visit of their own.
#[must_use]
pub fn step_agents(sessions: &[SessionView], node: &NodeRouteView) -> Vec<StepAgent> {
    let conversations = conversations(sessions);
    let of_step = || sessions.iter().rev().filter(|it| it.node == node.path);
    let ran = |role: Option<&str>| {
        let mut last = of_step().filter_map(|session| {
            let mut all = conversations.iter();
            all.find(|conversation| conversation.has(&session.id))
        });
        let last = last.find(|it| role.is_none_or(|role| role_of(it) == role))?;
        (last.last().visit == node.visits).then(|| last.figure())
    };
    if node.seats.is_empty() {
        let alone = ran(None).map(|figure| StepAgent { role: None, figure });
        return alone.into_iter().collect();
    }
    let is_alone = node.seats.len() == 1;
    let agents = node.seats.iter().map(|seat| {
        let role = (!is_alone).then(|| seat.role.as_str());
        let starts = || Figure::model(&seat.model, seat.cli);
        StepAgent {
            role: role.map(str::to_owned),
            figure: ran(role).unwrap_or_else(starts),
        }
    });
    agents.collect()
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{json, Value};
    use yunta_domain::relay::Part;
    use yunta_domain::session_model::StandInView;

    use super::*;

    /// The cases that both readings are held to.
    #[derive(Deserialize)]
    struct Cases {
        causes: BTreeMap<String, (String, String)>,
        conversations: Vec<Case>,
        links: Vec<Links>,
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
        #[serde(default)]
        is_tool: bool,
        stand_in: Option<StandInView>,
    }

    /// What one conversation reads as.
    #[derive(Debug, PartialEq, Deserialize)]
    struct Reads {
        name: String,
        sessions: Vec<u8>,
        plain: String,
        spoken: String,
        parts: Vec<String>,
        head: Vec<String>,
        thread: Vec<Value>,
        goes_on: bool,
    }

    #[derive(Deserialize)]
    struct Links {
        case: String,
        sessions: Vec<Value>,
        conversations: Vec<Vec<u8>>,
    }

    #[derive(Deserialize)]
    struct Step {
        case: String,
        visits: u32,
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
            writer: (!entry.is_tool).then(|| Writer::of_answer(entry.stand_in.as_ref())),
        });
        entries.collect()
    }

    /// `builder · build · visit 1`, where an answer leaves out the first visit.
    fn name(conversation: &Conversation<'_, SessionView>) -> String {
        let visit = visit_of(conversation);
        let first = if visit.contains(" · visit ") {
            ""
        } else {
            " · visit 1"
        };
        format!("{} · {visit}{first}", role_of(conversation))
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
            "runner": text("runner", "builder"),
            "cli": of.get("cli").cloned().unwrap_or_else(|| provider.clone().into()),
            "provider": provider,
            "model": text("model", &model_name),
            "model_name": model_name,
            "active": of["is_over"] != true,
            "parked": false,
            "backend": "seatbelt",
            "accounting": {
                "task": of["task"],
                "review_role": of["review_role"],
                "tokens": yunta_domain::document::TokenTotals::default(),
                "turns": 0,
                "in_flight_weighted": 0,
                "prompt_bytes": 0,
                "tool_calls": 0,
                "tool_errors": 0,
                "repair_turns": 0,
            },
        });
        for key in [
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
                let author = said.author.as_ref().map(|author| {
                    let pick = if author.is_pick { " (pick)" } else { "" };
                    format!(" {}{pick}", author.name)
                });
                format!("{}{along}{}", said.at, author.unwrap_or_default()).into()
            }
        }
    }

    /// Every surface says who answers in a conversation the same way: its figure, its plain text,
    /// who wrote each answer, and what a relay says.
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
                    name: name(&conversation),
                    sessions: conversation.sessions().map(|it| number(&it.id)).collect(),
                    plain: figure.to_string(),
                    spoken: figure.spoken(),
                    parts: parts(&figure),
                    head: parts(&conversation.head()),
                    thread: thread.lines.iter().map(line).collect(),
                    goes_on: thread.goes_on,
                }
            });
            assert_eq!(reads.collect::<Vec<_>>(), of.reads, "{}", of.case);
        }
    }

    /// A screen that has the entries of a whole run as they came reads of each one what its
    /// conversation says.
    ///
    /// Reached by: `crates/testkit/data/relay.json`
    #[test]
    fn beside_a_run_an_entry_says_what_it_says_in_its_conversation() {
        for of in cases().conversations {
            let sessions: Vec<_> = of.sessions.iter().map(session).collect();
            let ids: Vec<_> = of.entries.iter().map(|entry| id(entry.session)).collect();
            let entries = entries_of(&of.entries, &ids);
            let beside = Beside::of(&sessions, &entries);
            let mut in_order: Vec<Value> = Vec::new();
            for reads in of.reads {
                in_order.extend(reads.thread.into_iter().filter(Value::is_string));
            }
            let place = |said: &Value| {
                let said = said.as_str().unwrap_or_default();
                let at = said.split(' ').next().unwrap_or_default();
                at.parse::<usize>().expect("an entry has its place")
            };
            in_order.sort_by_key(place);
            let said = (0..entries.len() + 1).filter_map(|at| {
                let BesideEntry { author, along, .. } = beside.entry(at)?;
                let said = Said {
                    at,
                    author: author.clone(),
                    relay: along.map(|_| 0),
                };
                Some(line(&ThreadLine::Said(said)))
            });
            assert_eq!(said.collect::<Vec<_>>(), in_order, "{}", of.case);
        }
    }

    /// The last things said keep the relay of the stretch they belong to, though what came right
    /// after it is not among them.
    ///
    /// Reached by: `crates/desktop/src/views/talk.rs`
    #[test]
    fn the_last_entries_keep_the_relay_of_their_stretch() {
        let opus = json!({ "model_name": "Opus 4.8", "from": "Opus 5.6", "because": "down" });
        let sessions = [session(&json!({ "id": 1, "stand_in": opus }))];
        let stand_in = sessions[0].stand_in.as_ref();
        let entries = [None, stand_in, stand_in, stand_in].into_iter().zip(0_u8..);
        let entries = entries.map(|(by, at)| Entry {
            at: usize::from(at),
            session: &sessions[0].id,
            seq: u64::from(at),
            // The last one is a tool call, which the screen says elsewhere.
            writer: (at < 3).then(|| Writer::of_answer(by)),
        });
        let entries: Vec<_> = entries.collect();
        let last = |count| {
            let conversation = Conversation::of(&sessions[0]);
            let last =
                Thread::of(&conversation, &entries).last(count, |said| said.author.is_some());
            let place = |line: &ThreadLine| match line {
                ThreadLine::Relay(_) => "relay".to_owned(),
                ThreadLine::Said(said) => said.at.to_string(),
            };
            last.iter().map(place).collect::<Vec<_>>()
        };
        assert_eq!(last(1), ["relay", "2"]);
        assert_eq!(last(2), ["relay", "1", "2"]);
        assert_eq!(last(3), ["0", "relay", "1", "2"]);
    }

    /// Where the CLI of a session that took over goes on with another model for one answer, what
    /// that session says after it is still of the stretch that the takeover began.
    ///
    /// Reached by: `crates/desktop/src/views/talk.rs`
    #[test]
    fn an_answer_after_a_swap_keeps_the_relay_of_its_own_session() {
        let sol =
            json!({ "model_name": "GPT 6.2 Sol", "from": "GPT 6.3 Astra", "because": "flagged" });
        let sessions = [
            session(&json!({ "id": 1, "is_over": true })),
            session(&json!({
                "id": 2,
                "goes_on_from": 1,
                "provider": "codex",
                "model_name": "GPT 6.3 Astra",
                "took_over": { "from": "Opus 5.6", "because": "out_of_quota" },
                "earlier_stand_ins": [sol],
            })),
        ];
        let entries = [sessions[1].earlier_stand_ins.first(), None];
        let entries = entries.into_iter().enumerate().map(|(at, by)| Entry {
            at,
            session: &sessions[1].id,
            seq: at as u64,
            writer: Some(Writer::of_answer(by)),
        });
        let entries: Vec<_> = entries.collect();
        let conversations = conversations(&sessions);
        let last = Thread::of(&conversations[0], &entries).last(1, |_| true);
        let figure = |line: &ThreadLine| match line {
            ThreadLine::Relay(relay) => relay.figure.names(),
            ThreadLine::Said(said) => said.at.to_string(),
        };
        assert_eq!(
            last.iter().map(figure).collect::<Vec<_>>(),
            ["Opus 5.6 → GPT 6.3 Astra", "1"]
        );
    }

    /// A screen that has what a run said as it came tells each relay of a session from the others,
    /// and says how far the line along a stretch goes: past everything of it, a tool call too, to
    /// where another model comes in or to the last thing of it.
    ///
    /// Reached by: `crates/desktop/src/views/session_view.rs`, `crates/desktop/src/views/talk.rs`
    #[test]
    fn a_line_goes_along_its_stretch() {
        let opus = json!({ "model_name": "Opus 4.8", "from": "Opus 5.6", "because": "flagged" });
        let sessions = [
            session(&json!({ "id": 1, "earlier_stand_ins": [opus] })),
            session(&json!({ "id": 2, "node": "review", "stand_in": opus })),
        ];
        let (stands_in, [first, other]) = (sessions[1].stand_in.as_ref(), &sessions);
        let own = Some(Writer::OwnModel);
        let by_opus = Some(Writer::of_answer(stands_in));
        let entries = [
            (first, own),
            (first, by_opus),
            (other, own),
            (first, None),
            (first, own),
            (first, by_opus),
            (first, own),
        ];
        let entries = entries
            .into_iter()
            .enumerate()
            .map(|(at, (of, writer))| Entry {
                at,
                session: &of.id,
                seq: at as u64,
                writer,
            });
        let beside = Beside::of(&sessions, &entries.collect::<Vec<_>>());
        let relays = |relays: &[(Relay, Along)]| {
            let which =
                |(relay, along): &(Relay, Along)| (number(&relay.session), relay.nth, *along);
            relays.iter().map(which).collect::<Vec<_>>()
        };
        let ends = Some(Along::Ends);
        let seen = (0..7).map(|at| {
            let entry = beside.entry(at).expect("it is of a session of the run");
            (relays(&entry.relays), entry.along)
        });
        assert_eq!(
            seen.collect::<Vec<_>>(),
            [
                (Vec::new(), None),
                (vec![(1, 0, Along::Through)], Some(Along::Through)),
                (Vec::new(), None),
                (Vec::new(), ends),
                (Vec::new(), None),
                (vec![(1, 1, Along::Through)], ends),
                (Vec::new(), None),
            ]
        );
        assert_eq!(relays(&beside.at_the_end), [(2, 0, Along::GoesOn)]);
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
                seat["runner"] = seat["role"].clone();
                seat["picked"] = json!(false);
                seat
            });
            let node = json!({
                "path": "build",
                "kind": "agent",
                "in_walk": true,
                "status": "running",
                "visits": of.visits,
                "seats": seats.collect::<Vec<_>>(),
            });
            let node: NodeRouteView = serde_json::from_value(node).expect("a step");
            let sessions: Vec<_> = of.sessions.iter().map(session).collect();
            let agents = step_agents(&sessions, &node).into_iter().map(|agent| {
                let figure = agent.figure.to_string();
                match agent.role {
                    Some(role) => json!({ "role": role, "figure": figure }),
                    None => json!({ "figure": figure }),
                }
            });
            assert_eq!(agents.collect::<Vec<_>>(), of.agents, "{}", of.case);
        }
    }
}
