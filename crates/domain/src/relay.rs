//! Who answers in a run. A change of model is a relay, inside one session or from one session to
//! the next, and people read both as one conversation.
//!
//! [`conversations`] joins the sessions of a run by the link each one has to the one whose work it
//! goes on with. [`Conversation::figure`] says the model a person picked and the one that answers
//! now, in the parts a screen draws, and its `Display` is the plain text of what has nothing to
//! open: a command, a receipt, a pull request.
//!
//! A reader asks a conversation, never a session: the model of one session alone hides who a
//! person picked, or who took over from it. A session is whatever says its [`SessionFacts`], so
//! the log of a run and its receipt are read the same way.
//!
//! What only a screen needs, the author of each answer and the sentence that a relay opens on, is
//! in `yunta_render::relay`. The web reads the same in `web/src/features/models/relay.ts`, and the
//! cases of `crates/testkit/data/relay.json` hold both.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::config::KnownCli;
use crate::document::ReceiptSession;
use crate::id::{NodePath, SessionId};
use crate::model::{at_effort, says_default};
use crate::session_model::{RelayCause, StandInView, TookOverView};

/// What a conversation reads of one of its sessions.
#[derive(Debug, Clone, Copy)]
pub struct SessionFacts<'a> {
    pub id: &'a SessionId,
    pub goes_on_from: Option<&'a SessionId>,
    pub node: &'a NodePath,
    pub task: Option<&'a str>,
    /// Which reviewer it is. Absent for a step with one session.
    pub role: Option<&'a str>,
    pub provider: &'a str,
    /// Absent for an agent Yunta knows nothing about.
    pub cli: Option<KnownCli>,
    /// The ID of the model it was asked to run.
    pub model: &'a str,
    pub model_name: &'a str,
    pub effort: Option<&'a str>,
    pub took_over: Option<&'a TookOverView>,
    pub stand_in: Option<&'a StandInView>,
    pub earlier_stand_ins: &'a [StandInView],
}

/// A session as the log of a run or its receipt keeps it.
pub trait SessionRecord {
    fn facts(&self) -> SessionFacts<'_>;
}

impl SessionRecord for ReceiptSession {
    fn facts(&self) -> SessionFacts<'_> {
        SessionFacts {
            id: &self.id,
            goes_on_from: self.goes_on_from.as_ref(),
            node: &self.node,
            task: self.task.as_ref().map(|task| task.as_str()),
            role: self.role.as_ref().map(|role| role.as_str()),
            provider: self.provider.as_str(),
            cli: self.cli,
            model: &self.model,
            model_name: &self.model_name,
            effort: None,
            took_over: self.took_over.as_ref(),
            stand_in: self.stand_in.as_ref(),
            earlier_stand_ins: &self.earlier_stand_ins,
        }
    }
}

/// The sessions that go on with one piece of work, in order.
#[derive(Debug, Clone)]
pub struct Conversation<'a, S> {
    first: &'a S,
    rest: Vec<Turn<'a, S>>,
}

/// One session of a conversation.
#[derive(Debug)]
pub struct Turn<'a, S> {
    pub session: &'a S,
    /// The one whose work it goes on with. Absent for the first.
    pub before: Option<&'a S>,
    /// The place in the conversation of the session where the model it was asked to run came in.
    /// Two sessions in a row of one model share it.
    pub model_since: usize,
    /// Whether a person picked that model: the first one, and one that goes on with the work of
    /// another that could go on.
    pub is_pick: bool,
}

impl<S> Clone for Turn<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S> Copy for Turn<'_, S> {}

/// The conversations of `sessions`, in the order their first ones come. Each has its sessions in
/// the order of the list, with every one after the one it goes on from.
#[must_use]
pub fn conversations<S: SessionRecord>(sessions: &[S]) -> Vec<Conversation<'_, S>> {
    let links = links(sessions);
    let mut chains: BTreeMap<usize, Vec<(usize, usize, usize)>> = BTreeMap::new();
    for at in 0..sessions.len() {
        let before = std::iter::successors(link(&links, at), |at| link(&links, *at));
        let latest = before.clone().fold(at, usize::max);
        let depth = before.clone().count();
        let first = before.last().unwrap_or(at);
        chains.entry(first).or_default().push((latest, depth, at));
    }
    let joined = chains.into_iter().filter_map(|(first, mut chain)| {
        chain.sort_unstable();
        let mut conversation = Conversation::of(sessions.get(first)?);
        let mut place = BTreeMap::from([(first, 0)]);
        for (_, _, at) in chain.into_iter().skip(1) {
            let session = sessions.get(at)?;
            let before = *place.get(&link(&links, at)?)?;
            place.insert(at, conversation.rest.len() + 1);
            conversation.goes_on(before, session);
        }
        Some(conversation)
    });
    joined.collect()
}

fn link(links: &[Option<usize>], at: usize) -> Option<usize> {
    links.get(at).copied().flatten()
}

/// The place of the session each of `sessions` goes on from.
///
/// A worker sends its own events, so a link can name a session that is not there, one of another
/// step, task or role, or go round in a circle. None of those is a link.
fn links<S: SessionRecord>(sessions: &[S]) -> Vec<Option<usize>> {
    let facts: Vec<_> = sessions.iter().map(SessionRecord::facts).collect();
    let mut place = BTreeMap::new();
    for (at, session) in facts.iter().enumerate() {
        place.entry(session.id).or_insert(at);
    }
    let links = facts.iter().map(|session| {
        let from = *place.get(session.goes_on_from?)?;
        let same_seat = are_of_one_seat(session, facts.get(from)?);
        same_seat.then_some(from)
    });
    let links: Vec<_> = links.collect();
    let goes_round = |at: usize| {
        let mut seen = BTreeSet::new();
        let before = std::iter::successors(link(&links, at), |at| link(&links, *at));
        let mut before = before.take_while(|at| seen.insert(*at));
        before.any(|from| from == at)
    };
    let sound = links.iter().enumerate();
    let sound = sound.map(|(at, from)| from.filter(|_| !goes_round(at)));
    sound.collect()
}

fn are_of_one_seat(one: &SessionFacts<'_>, other: &SessionFacts<'_>) -> bool {
    (one.node, one.task, one.role) == (other.node, other.task, other.role)
}

/// Whether `next`, which goes on from `before`, was asked to run another model.
///
/// Most say what they took over from. One that does not can still run another model, as after a
/// change of the configuration.
fn changes_model(before: &SessionFacts<'_>, next: &SessionFacts<'_>) -> bool {
    let can_be_one = can_be(before, next) || can_be(next, before);
    next.took_over.is_some() || before.provider != next.provider || !can_be_one
}

/// Whether the model `one` was asked to run can be the one of `other`: by its name, because the
/// CLI chooses and says which one later, or because it says no version, as `Opus` for `Opus 5.6`.
fn can_be(one: &SessionFacts<'_>, other: &SessionFacts<'_>) -> bool {
    let says_a_version = one.model.contains(|letter: char| letter.is_ascii_digit());
    let is_in_it = |word: &str| other.model_name.split(' ').any(|it| it == word);
    one.model_name == other.model_name
        || says_default(one.model)
        || (!says_a_version && one.model_name.split(' ').all(is_in_it))
}

/// A model that wrote part of a conversation, or was asked to.
#[derive(Debug, Clone)]
struct Speaker<'a> {
    name: &'a str,
    effort: Option<&'a str>,
    cli: Option<KnownCli>,
    /// Why it came in, beside it. Absent where nothing asks.
    label: Option<Cow<'static, str>>,
}

impl<'a, S: SessionRecord> Conversation<'a, S> {
    /// The conversation of `session` alone, for what says one session.
    #[must_use]
    pub const fn of(session: &'a S) -> Self {
        Self {
            first: session,
            rest: Vec::new(),
        }
    }

    fn goes_on(&mut self, before: usize, session: &'a S) {
        let from = self.turns().nth(before);
        let same = from.filter(|from| !changes_model(&from.session.facts(), &session.facts()));
        self.rest.push(Turn {
            session,
            before: from.map(|from| from.session),
            model_since: same.map_or(self.rest.len() + 1, |from| from.model_since),
            is_pick: same.map_or(session.facts().took_over.is_none(), |from| from.is_pick),
        });
    }

    /// Whether the session `id` is one of its own.
    #[must_use]
    pub fn has(&self, id: &SessionId) -> bool {
        self.sessions().any(|session| session.facts().id == id)
    }

    #[must_use]
    pub const fn first(&self) -> &'a S {
        self.first
    }

    #[must_use]
    pub fn last(&self) -> &'a S {
        self.rest.last().map_or(self.first, |turn| turn.session)
    }

    /// Its sessions, in order.
    pub fn sessions(&self) -> impl Iterator<Item = &'a S> + '_ {
        self.turns().map(|turn| turn.session)
    }

    /// What `say` reads of its sessions, each once.
    pub fn each_once<T: PartialEq>(&self, say: impl Fn(&'a S) -> T) -> Vec<T> {
        let mut said = Vec::new();
        for one in self.sessions().map(say) {
            if !said.contains(&one) {
                said.push(one);
            }
        }
        said
    }

    /// It as each of its sessions left it: with the first alone, then with the first two, and so
    /// on.
    pub fn as_it_grew(&self) -> impl Iterator<Item = Self> + '_ {
        (0..=self.rest.len()).map(|count| Self {
            first: self.first,
            rest: self.rest.iter().take(count).copied().collect(),
        })
    }

    pub fn turns(&self) -> impl Iterator<Item = Turn<'a, S>> + '_ {
        let first = Turn {
            session: self.first,
            before: None,
            model_since: 0,
            is_pick: true,
        };
        std::iter::once(first).chain(self.rest.iter().copied())
    }

    /// `turn` and the ones it goes on from, the nearest first.
    pub fn back_from(&self, turn: &Turn<'a, S>) -> impl Iterator<Item = Turn<'a, S>> + '_ {
        let of = |session: &S| {
            let mut turns = self.turns();
            turns.find(|turn| std::ptr::eq(turn.session, session))
        };
        std::iter::successors(Some(*turn), move |turn| of(turn.before?))
    }

    /// The model a person picked first and the one that answers, for a list, a map and plain
    /// text. Only a model alone has its level, the one it runs at now.
    #[must_use]
    pub fn figure(&self) -> Figure {
        self.figure_in(|_| true)
    }

    /// The same for who reads only the sessions that `is_open` says, with the last one among them:
    /// a model that is gone by then is named only where it answered.
    #[must_use]
    pub fn figure_in(&self, is_open: impl Fn(&S) -> bool) -> Figure {
        let pick = asked(&self.first.facts());
        if let Some(answers) = self.taker() {
            return Figure::change(&pick, &answers)
                .with_level_alone(answers.effort)
                .labeled(answers.label);
        }
        let others = self.others_in(is_open);
        let label = others.last().and_then(|other| other.label.clone());
        let mut figure = Figure::alone(Part::of(&pick, false));
        let mut named = BTreeSet::from([pick.name]);
        for other in others.iter().filter(|other| named.insert(other.name)) {
            figure.joins(Joint::And, Part::of(other, true));
        }
        let effort = self.last().facts().effort;
        figure.with_level_alone(effort).labeled(label)
    }

    /// The same for the head of the conversation, from the last model that a person picked and
    /// with the level of the one that answers. That pick stands there alone while it answers: who
    /// else did is said below, where it did.
    #[must_use]
    pub fn head(&self) -> Figure {
        let picked = self.turns().filter(|turn| turn.is_pick).last();
        let picked = picked.and_then(|turn| self.turns().nth(turn.model_since));
        let pick = asked(&picked.map_or(self.first, |turn| turn.session).facts());
        let last = self.last().facts();
        let took_over = self.turns().last().is_some_and(|turn| !turn.is_pick);
        let stand_in = last.stand_in.map(|it| put_there(&last, it));
        match stand_in.or_else(|| took_over.then(|| asked(&last))) {
            Some(answers) => Figure::change(&pick, &answers).with_level(answers.effort),
            None => Figure::alone(Part::of(&pick, false)).with_level(last.effort),
        }
    }

    /// The model that answers now, or answered last, when it is not the one a person picked first.
    fn taker(&self) -> Option<Speaker<'a>> {
        let last = self.turns().last()?;
        let facts = last.session.facts();
        let stand_in = facts.stand_in.map(|it| put_there(&facts, it));
        stand_in.or_else(|| self.own_taker(&last))
    }

    /// Everyone but the first pick in the sessions that `is_open` says, in the order they came in,
    /// as many times as they did.
    fn others_in(&self, is_open: impl Fn(&S) -> bool) -> Vec<Speaker<'a>> {
        let mut others = Vec::new();
        let mut came_in = BTreeSet::new();
        for turn in self.turns().filter(|turn| is_open(turn.session)) {
            let facts = turn.session.facts();
            let own = self.own_taker(&turn);
            others.extend(own.filter(|_| came_in.insert(turn.model_since)));
            let stand_ins = facts.earlier_stand_ins.iter().chain(facts.stand_in);
            others.extend(stand_ins.map(|it| put_there(&facts, it)));
        }
        others
    }

    /// The model `turn` was asked to run, when it is not the one a person picked first.
    fn own_taker(&self, turn: &Turn<'a, S>) -> Option<Speaker<'a>> {
        let came_in = self.turns().nth(turn.model_since)?.session;
        let (first, session) = (self.first.facts(), turn.session.facts());
        let is_back = turn.is_pick
            && (first.provider, first.model_name) == (session.provider, session.model_name);
        (turn.model_since > 0 && !is_back).then(|| Speaker {
            label: Some(label_of_session(
                came_in.facts().took_over,
                first.model_name,
            )),
            ..asked(&session)
        })
    }
}

fn asked<'a>(session: &SessionFacts<'a>) -> Speaker<'a> {
    Speaker {
        name: session.model_name,
        effort: session.effort,
        cli: session.cli,
        label: None,
    }
}

fn put_there<'a>(session: &SessionFacts<'a>, stand_in: &'a StandInView) -> Speaker<'a> {
    Speaker {
        name: &stand_in.model_name,
        effort: stand_in.effort.as_deref(),
        cli: session.cli,
        label: Some(label_of(stand_in.because).into()),
    }
}

/// Why a CLI put another model there, beside it.
#[must_use]
pub fn label_of(because: Option<RelayCause>) -> &'static str {
    because.map_or("no reason given", RelayCause::label)
}

/// Why a session goes on with another model, beside a figure that begins with `first`. Yunta says
/// what each one took over from, so one that says nothing is there because a person changed the
/// model.
#[must_use]
pub fn label_of_session(took_over: Option<&TookOverView>, first: &str) -> Cow<'static, str> {
    let Some(TookOverView { from, because }) = took_over else {
        return "changed by a person".into();
    };
    // Beside another name alone, it would read as if that one were not allowed.
    if *because == RelayCause::NotAllowed && from != first {
        return format!("{from} {}", because.label()).into();
    }
    because.label().into()
}

/// Who answers, in the parts a screen draws: `Opus 5.6 → Opus 4.8`, `GPT 6.3 Astra + GPT 6.2 Sol`,
/// or one model alone.
///
/// Its `Display` is the plain text, with why the last of them came in: `Opus 5.6 → Opus 4.8
/// (flagged request)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Figure {
    first: Part,
    rest: Vec<(Joint, Part)>,
    label: Option<Cow<'static, str>>,
}

/// How a model of a figure follows the one before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joint {
    /// It answers now, in the place of the one before.
    Then,
    /// It answered part of it.
    And,
}

impl Joint {
    #[must_use]
    pub const fn sign(self) -> &'static str {
        match self {
            Self::Then => "→",
            Self::And => "+",
        }
    }

    /// What a screen reader says.
    #[must_use]
    pub const fn spoken(self) -> &'static str {
        match self {
            Self::Then => "then",
            Self::And => "and",
        }
    }
}

/// One model of a figure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Whether the mark of `cli` goes before its name. The first has it, and another one only when
    /// its CLI is another.
    pub marked: bool,
    pub cli: Option<KnownCli>,
    pub name: String,
    /// The level it runs at, where the figure says it: `high`.
    pub effort: Option<String>,
    /// Whether it does not answer now.
    pub muted: bool,
}

impl Part {
    fn of(speaker: &Speaker<'_>, muted: bool) -> Self {
        Self {
            marked: true,
            cli: speaker.cli,
            name: speaker.name.to_owned(),
            effort: None,
            muted,
        }
    }

    /// `Opus 4.8 · High`.
    #[must_use]
    pub fn words(&self) -> String {
        at_effort(&self.name, self.effort.as_deref())
    }
}

impl Figure {
    /// A relay from the model `from` of `cli` to `to` of `next_cli`, with why in `label`.
    #[must_use]
    pub fn relay(
        (from, cli): (&str, Option<KnownCli>),
        (to, next_cli): (&str, Option<KnownCli>),
        label: impl Into<Cow<'static, str>>,
    ) -> Self {
        let speaker = |name, cli| Speaker {
            name,
            effort: None,
            cli,
            label: None,
        };
        Self::change(&speaker(from, cli), &speaker(to, next_cli)).labeled(Some(label.into()))
    }

    /// The relay to `stand_in`, which `cli` put in the place of another of its models.
    #[must_use]
    pub fn of_stand_in(stand_in: &StandInView, cli: Option<KnownCli>) -> Self {
        let (from, to) = (&stand_in.from, &stand_in.model_name);
        Self::relay((from, cli), (to, cli), label_of(stand_in.because))
    }

    /// The model `words` of `cli` alone, as something says it already with its level.
    #[must_use]
    pub fn model(words: &str, cli: Option<KnownCli>) -> Self {
        Self::alone(Part {
            marked: true,
            cli,
            name: words.to_owned(),
            effort: None,
            muted: false,
        })
    }

    const fn alone(first: Part) -> Self {
        Self {
            first,
            rest: Vec::new(),
            label: None,
        }
    }

    /// `from`, then `to`, or the name once when both have the same one.
    fn change(from: &Speaker<'_>, to: &Speaker<'_>) -> Self {
        let to_part = Part::of(to, false);
        if from.name == to.name {
            return Self::alone(to_part);
        }
        let mut figure = Self::alone(Part::of(from, true));
        figure.joins(Joint::Then, to_part);
        figure
    }

    fn joins(&mut self, joint: Joint, next: Part) {
        let marked = next.cli != self.first.cli;
        self.rest.push((joint, Part { marked, ..next }));
    }

    fn with_level(mut self, effort: Option<&str>) -> Self {
        let last = self
            .rest
            .last_mut()
            .map_or(&mut self.first, |(_, part)| part);
        last.effort = effort.map(str::to_owned);
        self
    }

    fn with_level_alone(self, effort: Option<&str>) -> Self {
        if self.rest.is_empty() {
            self.with_level(effort)
        } else {
            self
        }
    }

    fn labeled(self, label: Option<Cow<'static, str>>) -> Self {
        Self { label, ..self }
    }

    /// Whether another model than the one a person picked answered too.
    #[must_use]
    pub const fn is_relayed(&self) -> bool {
        !self.rest.is_empty()
    }

    /// Its models in order, each with how it follows the one before.
    pub fn parts(&self) -> impl Iterator<Item = (Option<Joint>, &Part)> {
        let rest = self.rest.iter().map(|(joint, part)| (Some(*joint), part));
        std::iter::once((None, &self.first)).chain(rest)
    }

    /// Why the last of its models came in, in a few words. Absent for a model that never gave its
    /// place.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// `Opus 5.6 → Opus 4.8`.
    #[must_use]
    pub fn names(&self) -> String {
        self.joined(Joint::sign)
    }

    /// `Opus 5.6 then Opus 4.8`, for a reader who does not see the figure.
    #[must_use]
    pub fn spoken(&self) -> String {
        self.joined(Joint::spoken)
    }

    fn joined(&self, joint: impl Fn(Joint) -> &'static str) -> String {
        let mut said = self.first.words();
        for (how, part) in &self.rest {
            said.push_str(&format!(" {} {}", joint(*how), part.words()));
        }
        said
    }
}

impl fmt::Display for Figure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.names())?;
        match &self.label {
            Some(label) => write!(f, " ({label})"),
            None => Ok(()),
        }
    }
}
