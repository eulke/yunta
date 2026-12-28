//! What a grant raises, how a person writes and reads an amount of a cap, what a cap decision
//! proposes to grant, and the words a cap stop reads with.
//!
//! A grant names a cap and, for a cap a node holds, the node. `RunState::granted` adds the run's
//! grants of a cap to that node's, and each enforcement site adds that sum to the limit it
//! configures. A grant only raises a limit: `CapKind::limited` says whether there is one where
//! the grant applies.
//!
//! An amount has two shapes. Events store it, and enforcement reads it, in the cap's base unit,
//! the one `CapKind` names (millionths of a dollar, tokens, milliseconds, bytes, a count). A
//! person writes and reads it in the cap's `Notation`, the one the configuration takes for the
//! same limit (`$25`, `40M`, `30m`, `2GiB`), so whoever wrote `session_wall: 30m` never reads or
//! types milliseconds. The engine parses a person's text here, with the cap, and every screen
//! forwards the text and shows the words written here. The alternative, base units on the wire
//! with each screen converting, puts a unit rule in every painter and lets them disagree.
//!
//! What was used beside its limit reads as the meter of the same run says it (`meter`), so a stop
//! and the bar above it never show two figures.
//!
//! The proposal of a cap decision lives here so the scheduler that opens the decision, the view
//! that shows it and `decision.resolve` that applies it agree on one amount and one scope, and
//! every screen reads the same sentence. The alternative, a label each painter derives from the
//! option id, cannot know the amount or the scope. A person who raises a limit that stopped nothing
//! is offered the same amounts ([`GrantProposal::ahead`]). A proposal of dollars or tokens is a round
//! amount, and [`GrantProposal::choices`] has the ones a person can tap instead of it.
//!
//! Words that can hold dollars take a [`Prices`]: who may not see prices reads how far past its
//! limit something is, and no amount.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::LimitsConfig;
use crate::event::{CapKind, LimitStop};
use crate::id::{
    ByteSize, DurationSpec, IdError, NodePath, SECS_PER_DAY, SECS_PER_HOUR, SECS_PER_MINUTE,
};
use crate::meter::{beside_limit, Metered};
use crate::spend::{parse_tokens, share, tokens_reading, write_tokens, Measure, Prices, Usd};
use crate::visits::Visits;
use crate::workflow::{Node, NodeKind};

/// Milliseconds in a second: wall time is stored in milliseconds and written in whole seconds.
const MILLIS_PER_SECOND: u64 = 1_000;
/// Bytes in a kibibyte, the smallest unit a size is written in.
const KIB: u64 = 1_024;
/// Bytes in a mebibyte, the step a measured size is rounded up to.
const MIB: u64 = KIB * KIB;
/// Bytes in a gibibyte, the largest unit a size is written in.
const GIB: u64 = MIB * KIB;
/// Millionths in ten cents, from where a proposal says no smaller part of a dollar.
const TEN_CENTS: u64 = 10 * Usd::CENT.micros();
/// Millionths in a dollar, from where a proposal says whole ones.
const DOLLAR: u64 = 10 * TEN_CENTS;

/// What one grant raises: a cap for the whole run, or that cap at one node. Not a cap name: the
/// same cap granted to two nodes is two scopes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GrantScope {
    pub cap: CapKind,
    pub node: Option<NodePath>,
}

impl GrantScope {
    /// What a grant of `cap` that names `node` raises. The run alone has some limits, and a grant of
    /// one raises the run's, whatever node it was asked for.
    #[must_use]
    pub fn of(cap: CapKind, node: Option<&NodePath>) -> Self {
        Self {
            cap,
            node: node.filter(|_| !cap.belongs_to_run()).cloned(),
        }
    }
}

impl CapKind {
    /// How a person writes an amount of this cap: the notation the configuration takes for the
    /// same limit.
    #[must_use]
    pub const fn notation(self) -> Notation {
        match self {
            Self::Cost | Self::SessionCost => Notation::Money,
            Self::Tokens | Self::SessionTokens => Notation::Tokens,
            Self::Visits | Self::Processes => Notation::Count,
            Self::WallTime => Notation::Duration,
            Self::Memory | Self::Disk => Notation::Size,
        }
    }

    /// Whether anything limits this cap where a grant of it applies: at `nodes`, the nodes the
    /// grant raises (the node it names, or the nodes of the run's workflow for a grant to the
    /// whole run), under the run's frozen `limits`. A grant adds to a limit, so where nothing
    /// limits the cap a grant has nothing to raise, and a grant of the run's tokens would put a
    /// limit on a run that has none. The visit cap always holds, and a disk ceiling of zero is
    /// none. A `call` node counts as limiting a cap its called nodes may hold, because those nodes
    /// are known only once the call runs.
    #[must_use]
    pub fn limited<'a>(
        self,
        limits: &LimitsConfig,
        nodes: impl IntoIterator<Item = &'a Node>,
    ) -> bool {
        let at_a_node = |holds: fn(&Node) -> bool| {
            nodes
                .into_iter()
                .any(|node| matches!(node.kind, NodeKind::Call(_)) || holds(node))
        };
        match self {
            Self::Cost => limits.run.cost.is_some(),
            Self::Tokens => limits.run.tokens.is_some(),
            Self::SessionCost => {
                limits.session.cost.is_some()
                    || at_a_node(|node| node.session_limit().cost.is_some())
            }
            Self::SessionTokens => {
                limits.session.tokens.is_some()
                    || at_a_node(|node| node.session_limit().tokens.is_some())
            }
            Self::Visits => true,
            Self::Memory => limits.session_memory.is_some(),
            Self::Processes => limits.session_processes.is_some(),
            Self::Disk => limits.disk.is_some_and(|disk| disk.0 > 0),
            Self::WallTime => {
                limits.session_wall.is_some() || at_a_node(|node| node.common.timeout.is_some())
            }
        }
    }

    /// What it limits, by name: `its limit of wall time`.
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Cost => "cost",
            Self::Tokens => "tokens",
            Self::SessionCost => "cost of one session",
            Self::SessionTokens => "tokens in one session",
            Self::WallTime => "wall time",
            Self::Visits => "visits",
            Self::Memory => "memory",
            Self::Processes => "processes",
            Self::Disk => "disk space",
        }
    }

    /// What `amount` of this cap is, after its number: `visits`, `of wall time`, `on disk`. One
    /// of what is counted is singular, and dollars say it before their number.
    const fn unit(self, amount: u64) -> Option<&'static str> {
        Some(match (self, amount) {
            (Self::Cost | Self::SessionCost, _) => return None,
            (Self::Tokens | Self::SessionTokens, 1) => "token",
            (Self::Tokens | Self::SessionTokens, _) => "tokens",
            (Self::WallTime, _) => "of wall time",
            (Self::Visits, 1) => "visit",
            (Self::Visits, _) => "visits",
            (Self::Memory, _) => "of memory",
            (Self::Processes, 1) => "process",
            (Self::Processes, _) => "processes",
            (Self::Disk, _) => "on disk",
        })
    }

    /// Whether `prices` keeps its amounts from who reads.
    #[must_use]
    pub fn is_hidden(self, prices: Prices) -> bool {
        prices == Prices::Hidden && self.measure() == Some(Measure::Cost)
    }
}

/// How a person writes an amount of a cap, the way the configuration writes that cap's limit.
/// Not the base unit: events store milliseconds and bytes, and a person writes `10m` and
/// `512MiB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notation {
    /// Dollars, as `Usd` reads them: `$25`, `0.50`. The base unit is a millionth of one.
    Money,
    /// Tokens, bare or with a unit: `600,000`, `40M`. The base unit is one token.
    Tokens,
    /// A whole number, bare or grouped in threes as it reads: `20000`, `20,000`. The base unit
    /// is the count itself.
    Count,
    /// A duration in whole seconds, as `DurationSpec` reads one: `10m`, `1h 30m`. The base unit
    /// is milliseconds.
    Duration,
    /// A size, as `ByteSize` reads one: `512MiB`, `2GiB`, or a bare number of bytes. The base
    /// unit is bytes.
    Size,
}

impl Notation {
    /// Reads a person's `text` as an amount in the base unit. Refuses a text this notation does
    /// not hold, zero, and an amount larger than the base unit holds.
    pub fn parse(self, text: &str) -> Result<u64, AmountRefusal> {
        let text = text.trim();
        let refused = |reason: fn(String, Self) -> AmountRefusal| reason(text.to_string(), self);
        let amount = match self {
            Self::Money => Usd::parse(text)
                .map_err(|err| refused(AmountRefusal::from_id_error(&err)))?
                .micros(),
            Self::Tokens => {
                parse_tokens(text).map_err(|err| refused(AmountRefusal::from_id_error(&err)))?
            }
            Self::Count => count_digits(text)
                .ok_or_else(|| refused(AmountRefusal::not_in_notation))?
                .parse::<u64>()
                .map_err(|_| refused(AmountRefusal::too_large))?,
            Self::Duration => DurationSpec::parse(text)
                .map_err(|err| refused(AmountRefusal::from_id_error(&err)))?
                .as_secs()
                .checked_mul(MILLIS_PER_SECOND)
                .ok_or_else(|| refused(AmountRefusal::too_large))?,
            Self::Size => ByteSize::parse(text)
                .map_err(|err| refused(AmountRefusal::from_id_error(&err)))?
                .as_bytes(),
        };
        if amount == 0 {
            return Err(refused(AmountRefusal::zero));
        }
        Ok(amount)
    }

    /// `amount`, in the base unit, as this notation writes it: `$7`, `10M`, `20000`, `7m 30s`,
    /// `512MiB`. A duration is written in whole seconds with the largest units first, rounded up;
    /// a size in the largest of `GiB`, `MiB` and `KiB` that holds it exactly, else as bytes.
    /// `parse` reads the text back to the same amount whenever the amount is above zero and a
    /// duration is whole seconds.
    #[must_use]
    pub fn write(self, amount: u64) -> String {
        match self {
            Self::Money => Usd::from_micros(amount).write(),
            Self::Tokens => write_tokens(amount),
            Self::Count => amount.to_string(),
            Self::Duration => write_duration(amount.div_ceil(MILLIS_PER_SECOND)),
            Self::Size => write_size(amount),
        }
    }

    /// `amount`, of a limit or of a grant, as a person reads it: as `write` gives it, with a
    /// count's digits grouped in threes (`20,000`). `parse` reads this form back too, so an amount
    /// a screen shows can be typed as shown.
    #[must_use]
    pub fn whole(self, amount: u64) -> String {
        match self {
            Self::Count => grouped(amount),
            Self::Money | Self::Tokens | Self::Duration | Self::Size => self.write(amount),
        }
    }

    /// `amount`, of what was used, as a person reads it: dollars and tokens are rounded (`$3.95`,
    /// `8.68M`), and the rest reads as [`Notation::whole`] gives it.
    #[must_use]
    pub fn reading(self, amount: u64) -> String {
        match self {
            Self::Money => Usd::from_micros(amount).reading(),
            Self::Tokens => tokens_reading(amount),
            Self::Count | Self::Duration | Self::Size => self.whole(amount),
        }
    }

    /// The step a measured amount rounds up to before it is written, so a stop over its cap reads
    /// over it: one second, one MiB, one. Dollars and tokens round as they are read instead, to
    /// the figure a meter shows.
    #[must_use]
    pub const fn grain(self) -> u64 {
        match self {
            Self::Money | Self::Tokens | Self::Count => 1,
            Self::Duration => MILLIS_PER_SECOND,
            Self::Size => MIB,
        }
    }

    /// `amount` rounded up to a whole number of grains.
    #[must_use]
    pub const fn round_up(self, amount: u64) -> u64 {
        let grain = self.grain();
        amount.div_ceil(grain).saturating_mul(grain)
    }

    /// The notation as a person asks for it, with an example: `give a duration such as 10m`.
    const fn ask(self) -> &'static str {
        match self {
            Self::Money => "give an amount such as $5",
            Self::Tokens => "give tokens such as 10M",
            Self::Count => "give a whole number",
            Self::Duration => "give a duration such as 10m",
            Self::Size => "give a size such as 512MiB",
        }
    }

    /// What a text of this notation is: `a duration`.
    const fn what(self) -> &'static str {
        match self {
            Self::Money => "an amount of dollars",
            Self::Tokens => "a count of tokens",
            Self::Count => "a whole number",
            Self::Duration => "a duration",
            Self::Size => "a size",
        }
    }
}

/// Why a person's text is not an amount a grant of a cap takes. Each refusal's words name the
/// cap's notation with an example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmountRefusal {
    /// The text is not written in the notation: `600000` for wall time.
    NotInNotation { text: String, notation: Notation },
    /// The text says zero, and a grant adds something.
    Zero { text: String, notation: Notation },
    /// The text is written in the notation but larger than the base unit holds.
    TooLarge { text: String, notation: Notation },
}

impl AmountRefusal {
    fn not_in_notation(text: String, notation: Notation) -> Self {
        Self::NotInNotation { text, notation }
    }

    fn zero(text: String, notation: Notation) -> Self {
        Self::Zero { text, notation }
    }

    fn too_large(text: String, notation: Notation) -> Self {
        Self::TooLarge { text, notation }
    }

    /// The refusal for a text `DurationSpec` or `ByteSize` refused with `err`.
    fn from_id_error(err: &IdError) -> fn(String, Notation) -> Self {
        match err {
            IdError::TooLarge { .. } => Self::too_large,
            IdError::Invalid { .. } => Self::not_in_notation,
        }
    }
}

impl fmt::Display for AmountRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInNotation { text, notation } if text.is_empty() => {
                write!(f, "no amount given; {}", notation.ask())
            }
            Self::NotInNotation { text, notation } => {
                write!(f, "`{text}` is not {}; {}", notation.what(), notation.ask())
            }
            Self::Zero { text, notation } => {
                write!(f, "`{text}` grants nothing; {}", notation.ask())
            }
            Self::TooLarge { text, notation } => write!(
                f,
                "`{text}` is more than a grant can hold; {}",
                notation.ask()
            ),
        }
    }
}

impl std::error::Error for AmountRefusal {}

/// The digits of a count as a person writes one: bare (`20000`), or grouped in threes the way
/// [`grouped`] writes it (`20,000`). `None` for any other text, a misplaced comma included.
pub(crate) fn count_digits(text: &str) -> Option<String> {
    let mut groups = text.split(',');
    let first = groups.next()?;
    let rest: Vec<&str> = groups.collect();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let in_threes = rest.is_empty() || (first.len() <= 3 && rest.iter().all(|g| g.len() == 3));
    (digits(first) && rest.iter().all(|g| digits(g)) && in_threes)
        .then(|| std::iter::once(first).chain(rest).collect())
}

/// `secs` with the largest units first and zero parts left out: `1h 30m`, `45s`, `0s`.
fn write_duration(secs: u64) -> String {
    if secs == 0 {
        return "0s".to_string();
    }
    let mut rest = secs;
    let mut parts = Vec::new();
    for (unit, size) in [
        ("d", SECS_PER_DAY),
        ("h", SECS_PER_HOUR),
        ("m", SECS_PER_MINUTE),
        ("s", 1),
    ] {
        let count = rest / size;
        rest %= size;
        if count > 0 {
            parts.push(format!("{count}{unit}"));
        }
    }
    parts.join(" ")
}

/// `bytes` in the largest of `GiB`, `MiB` and `KiB` that holds it exactly, else as bytes.
fn write_size(bytes: u64) -> String {
    [("GiB", GIB), ("MiB", MIB), ("KiB", KIB)]
        .into_iter()
        .find(|(_, size)| bytes > 0 && bytes.is_multiple_of(*size))
        .map_or_else(
            || bytes.to_string(),
            |(unit, size)| format!("{}{unit}", bytes / size),
        )
}

/// When a grant is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantMoment {
    /// By the decision about what the cap stopped. `wanted` and `kept` are the ones of its
    /// [`LimitStop`].
    AtStop { wanted: Option<u64>, kept: u64 },
    /// To a person who raises a limit that stopped nothing.
    Ahead,
}

/// The grant a cap decision offers, and applies when the person names no amount, or the one a
/// person is offered who raises a limit before it stops anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantProposal {
    pub cap: CapKind,
    /// In the cap's base unit, a round amount or a whole number of its notation's grains.
    pub amount: u64,
    /// The node whose cap rises; absent for a grant to the whole run.
    pub node: Option<NodePath>,
    /// What is used of the cap, and its limit.
    pub used: u64,
    pub allowed: u64,
    pub moment: GrantMoment,
}

impl GrantProposal {
    /// For `node`, which `stop` stopped: a quarter of the limit, and at least what lets the run go
    /// on, rounded up to an amount a person would say.
    #[must_use]
    pub fn for_cap(stop: &LimitStop, node: &NodePath) -> Self {
        let LimitStop {
            cap,
            used,
            allowed,
            kept,
            wanted,
        } = *stop;
        Self {
            cap,
            amount: 0,
            node: (!cap.belongs_to_run()).then(|| node.clone()),
            used,
            allowed,
            moment: GrantMoment::AtStop { wanted, kept },
        }
        .proposed()
    }

    /// For `node`, or for the whole run, whose limit of `allowed` stopped nothing yet: a quarter
    /// of the cap, as [`Self::for_cap`] does.
    #[must_use]
    pub fn ahead(cap: CapKind, used: u64, allowed: u64, node: Option<NodePath>) -> Self {
        Self {
            cap,
            amount: 0,
            node: node.filter(|_| !cap.belongs_to_run()),
            used,
            allowed,
            moment: GrantMoment::Ahead,
        }
        .proposed()
    }

    fn proposed(self) -> Self {
        let enough = (self.allowed / 4).max(self.needed());
        let amount = match self.cap.measure() {
            Some(measure) => round_amount(measure, enough),
            None => self.cap.notation().round_up(enough),
        };
        Self { amount, ..self }
    }

    /// What the run keeps of the limit for the steps after its tasks, when this lets a task go on.
    #[must_use]
    pub const fn kept(&self) -> u64 {
        match self.moment {
            GrantMoment::AtStop { kept, .. } => kept,
            GrantMoment::Ahead => 0,
        }
    }

    /// How far past the limit what it stopped would be with `more`.
    fn past_with(&self, more: u64) -> u64 {
        let taken = self.used.saturating_add(self.kept());
        taken.saturating_add(more).saturating_sub(self.allowed)
    }

    /// The least that lets the run go on: what it went over by, with room for the turn or the visit
    /// that could not start, or for a first bit of a turn where nobody said how much it needs.
    fn needed(&self) -> u64 {
        let least = match (self.cap.measure(), self.moment) {
            (Some(_), GrantMoment::AtStop { wanted, .. }) => wanted.unwrap_or(1),
            (Some(_), GrantMoment::Ahead) => 1,
            (None, _) => u64::from(self.cap == CapKind::Visits),
        };
        self.past_with(least).max(1)
    }

    /// The amounts a person can tap: this one and its neighbors on the ladder of round amounts,
    /// one below and two above, the smallest first. What was used past the limit comes out of an
    /// amount first: one that leaves less than half of itself brings the person back at once, and is
    /// not worth a tap. None is over `most`, what an organization leaves to grant. Empty for a cap
    /// that counts neither dollars nor tokens.
    #[must_use]
    pub fn choices(&self, most: Option<u64>) -> Vec<u64> {
        let Some(measure) = self.cap.measure() else {
            return Vec::new();
        };
        let least = self.needed().max(self.past_with(0).saturating_mul(2));
        let below = ladder(measure)
            .take_while(|step| *step < self.amount)
            .last()
            .filter(|step| *step >= least);
        let above = ladder(measure)
            .skip_while(|step| *step <= self.amount)
            .take(2);
        below
            .into_iter()
            .chain([self.amount])
            .chain(above)
            .filter(|amount| most.is_none_or(|most| *amount <= most))
            .collect()
    }

    /// The option's words, which say what it gives: `Grant 1 more process`, `Grant 7m 30s more`.
    /// The step that stopped is the one the decision is about, so a limit of the whole run alone
    /// says whose it is: `Grant the run $7 more`, `Grant the run 1 more visit`. With no decision
    /// around it, it always does: `Grant sort $0.20 more`, `Grant each session $2 more`.
    #[must_use]
    pub fn label(&self, prices: Prices) -> String {
        let whose = match (self.moment, &self.node) {
            (GrantMoment::AtStop { .. }, Some(_)) => String::new(),
            (GrantMoment::AtStop { .. } | GrantMoment::Ahead, node) => {
                format!("{} ", whom(self.cap, node.as_ref()))
            }
        };
        if self.cap.is_hidden(prices) {
            return match share(self.amount, self.allowed, 100) {
                Some(percent) => format!("Grant {whose}{percent}% more"),
                None => format!("Grant {whose}more"),
            };
        }
        let amount = self.cap.notation().whole(self.amount);
        // `7m 30s` says what it is an amount of, and a bare number does not.
        match (self.cap.notation(), self.cap.unit(self.amount)) {
            (Notation::Count | Notation::Tokens, Some(unit)) => {
                format!("Grant {whose}{amount} more {unit}")
            }
            _ => format!("Grant {whose}{amount} more"),
        }
    }

    /// The limit it leaves, and how much of it is left to what goes on: `New limit $32, $5.55
    /// left`, and `New limit $15, $0.40 left for the tasks` when the run keeps a part for the steps
    /// after them. `metered` is what the run or the session has used of the limit up to now, with
    /// that part among what is set aside, and only a cap of what agents use has one. A session that
    /// ended says no more than the limit: the next one of its step has all of it.
    #[must_use]
    pub fn new_limit(&self, metered: Option<&Metered>) -> String {
        let raised = self
            .cap
            .measure()
            .zip(metered)
            .and_then(|(measure, metered)| {
                let raised = metered.raised(measure, self.amount);
                let left = raised.left(measure).filter(|_| !raised.ended);
                Some((raised.limit.of(measure)?, left))
            });
        let (limit, left) =
            raised.unwrap_or_else(|| (self.allowed.saturating_add(self.amount), None));
        let limit = format!("New limit {}", self.cap.notation().whole(limit));
        match left {
            Some(left) if self.kept() > 0 => format!("{limit}, {left} for the tasks"),
            Some(left) => format!("{limit}, {left}"),
            None => limit,
        }
    }
}

/// `amount` rounded up to one a person would say: whole dollars from a dollar on, tens of cents
/// from ten cents on, else whole cents; tokens in two leading figures.
fn round_amount(measure: Measure, amount: u64) -> u64 {
    let step = match measure {
        Measure::Cost if amount >= DOLLAR => DOLLAR,
        Measure::Cost if amount >= TEN_CENTS => TEN_CENTS,
        Measure::Cost => Usd::CENT.micros(),
        Measure::Tokens => 10_u64.pow(amount.checked_ilog10().unwrap_or(0).saturating_sub(1)),
    };
    amount.div_ceil(step).saturating_mul(step)
}

/// The round amounts of `measure` from the smallest one a person says: 1, 2.5 and 5 times each
/// power of ten, in whole cents and in whole tokens.
fn ladder(measure: Measure) -> impl Iterator<Item = u64> {
    let first = match measure {
        Measure::Cost => Usd::CENT.micros(),
        Measure::Tokens => 1,
    };
    std::iter::successors(Some(first), |power| power.checked_mul(10)).flat_map(move |power| {
        let half = power.checked_mul(5);
        let quarter =
            half.filter(|half| (half / 2).is_multiple_of(first) && half.is_multiple_of(2));
        [Some(power), quarter.map(|half| half / 2), half]
            .into_iter()
            .flatten()
    })
}

/// Who reached a limit, as a decision about it is called: `The run reached its limit`,
/// `sort reached its limit of wall time`. A meter stands beside a limit of what agents use, and
/// nothing beside these words shows the other ones, so those say what they limit.
#[must_use]
pub fn who_reached(cap: CapKind, step: &str) -> String {
    let who = if cap.belongs_to_run() {
        "The run"
    } else {
        step
    };
    match cap.measure() {
        Some(_) => format!("{who} reached its limit"),
        None => format!("{who} reached its limit of {}", cap.noun()),
    }
}

/// What a decision about a limit asks: `The run reached its limit. How should it go on?`,
/// `sort reached its limit. How should the run go on?`.
#[must_use]
pub fn cap_question(cap: CapKind, step: &str) -> String {
    let goes_on = if cap.belongs_to_run() {
        "it"
    } else {
        "the run"
    };
    format!("{}. How should {goes_on} go on?", who_reached(cap, step))
}

/// What stopped `node` at a cap, in one line. A limit of what agents use says who reached it:
/// `The run reached its limit: $26.45, over the run's limit of $25`. The visits stop the run and not
/// the step, which did not start: `The run reached its limit of visits. 3 visits, at the run's limit
/// of 3: 3 to report`. The others say what stopped: `sort stopped: 30m 1s of wall time, over its
/// limit of 30m`. `visits` are those of the run until then, for whoever has them.
#[must_use]
pub fn cap_stop(
    node: &NodePath,
    stop: &LimitStop,
    prices: Prices,
    visits: Option<&Visits>,
) -> String {
    let who = who_reached(stop.cap, node.as_str());
    match (stop.cap, stop.cap.measure()) {
        (_, Some(_)) => format!("{who}: {}", at_cap(stop, prices)),
        (CapKind::Visits, None) => format!("{who}. {}", at_cap_by_step(stop, prices, visits)),
        (_, None) => format!("{node} stopped: {}", at_cap(stop, prices)),
    }
}

/// [`at_cap`] with who used it, where the run counts that: `4 visits, at the run's limit of 4: 1 to
/// fetch, 1 to clean and 2 to report`. `visits` are those of the run until then.
#[must_use]
pub fn at_cap_by_step(stop: &LimitStop, prices: Prices, visits: Option<&Visits>) -> String {
    let at_cap = at_cap(stop, prices);
    match visits.and_then(Visits::by_step) {
        Some(by_step) if stop.cap == CapKind::Visits => format!("{at_cap}: {by_step}"),
        _ => at_cap,
    }
}

/// How far something got: `9 processes, over its limit of 8`, `$26.45, over the run's limit of $25`. A
/// measured amount rounds up to the cap's grain, so a step over its limit reads over it. Under the
/// limit it says what did not fit: `$22.31 used of the run's $25, and the next session sets aside
/// $5`, `$10.60 used of the run's $12, which keeps $4 for the steps after the tasks`. One whose
/// limit a grant raised since is under it too: `$26.45 used of the run's $32`.
#[must_use]
pub fn at_cap(stop: &LimitStop, prices: Prices) -> String {
    let LimitStop {
        cap, used, allowed, ..
    } = *stop;
    if let Some(measure) = cap.measure() {
        if cap.is_hidden(prices) {
            return at_hidden_limit(stop);
        }
        return at_spend_limit(stop, measure);
    }
    let notation = cap.notation();
    let relation = match used.cmp(&allowed) {
        Ordering::Less => "under",
        Ordering::Equal => "at",
        Ordering::Greater => "over",
    };
    let whose = if cap.belongs_to_run() {
        "the run's"
    } else {
        "its"
    };
    let used = notation.round_up(used);
    let unit = cap
        .unit(used)
        .map(|unit| format!(" {unit}"))
        .unwrap_or_default();
    format!(
        "{}{unit}, {relation} {whose} limit of {}",
        notation.whole(used),
        notation.whole(allowed)
    )
}

fn at_spend_limit(stop: &LimitStop, measure: Measure) -> String {
    let LimitStop {
        cap,
        used,
        allowed,
        kept,
        wanted,
    } = *stop;
    let limit = measure.write(allowed);
    let (shown, relation) = against_limit(measure, used, allowed);
    if used < allowed {
        let mut says = if cap.belongs_to_run() {
            format!("{shown} used of the run's {limit}")
        } else {
            format!("{shown} used of the {limit} one session may use")
        };
        if kept > 0 {
            says += &format!(
                ", which keeps {} for the steps after the tasks",
                measure.write(kept)
            );
        }
        if let Some(wanted) = wanted {
            says += &format!(
                ", and the next session sets aside {}",
                measure.write(wanted)
            );
        }
        return says;
    }
    if cap.belongs_to_run() {
        format!("{shown}, {relation} the run's limit of {limit}")
    } else {
        format!("{shown}, {relation} its limit of {limit} for one session")
    }
}

/// What was used as it reads beside its limit, and where it stands against it: `$26.45` and
/// `over`, `39.9M tokens` and `under`.
pub(crate) fn against_limit(measure: Measure, used: u64, allowed: u64) -> (String, &'static str) {
    let shown = beside_limit(measure, used, allowed);
    let shown = match measure {
        Measure::Cost => shown,
        Measure::Tokens => format!("{shown} tokens"),
    };
    let relation = if used < allowed {
        "under"
    } else if used == allowed {
        "at"
    } else if measure.reading(used) == measure.reading(allowed) {
        // Both figures of the sentence are one, so the words have to tell them apart.
        "just over"
    } else {
        "over"
    };
    (shown, relation)
}

/// [`at_spend_limit`] for who may not see prices: how much of the limit is used, and no amount.
fn at_hidden_limit(stop: &LimitStop) -> String {
    let LimitStop {
        cap,
        used,
        allowed,
        kept,
        wanted,
    } = *stop;
    let whose = if cap.belongs_to_run() {
        "the run's limit"
    } else {
        "its limit for one session"
    };
    let mut says = match share(used, allowed, 100) {
        Some(percent) => format!("{percent}% of {whose}"),
        None => format!("over {whose}"),
    };
    if used < allowed && kept > 0 {
        says += ", which keeps a part for the steps after the tasks";
    }
    if used < allowed && wanted.is_some() {
        says += ", and the next session sets aside more than what is left";
    }
    says
}

/// What a recorded grant raised, as a person reads it once it is granted: `Granted sort 1 more
/// visit`, `Granted the run $7 more`.
#[must_use]
pub fn granted(cap: CapKind, amount: u64, node: Option<&NodePath>, prices: Prices) -> String {
    format!("Granted {}", raised(cap, amount, node, prices))
}

/// Whom a grant is for: `sort`, `the run`. A limit of one session raised with no step named is
/// that of every session of the run: `each session`.
fn whom(cap: CapKind, node: Option<&NodePath>) -> String {
    match node {
        Some(node) => node.to_string(),
        None if matches!(cap, CapKind::SessionCost | CapKind::SessionTokens) => {
            "each session".to_string()
        }
        None => "the run".to_string(),
    }
}

/// Whom a grant is for and what it gives, after the verb of the sentence that says it: `sort 7m
/// 30s more of wall time`, `each session $2 more`.
#[must_use]
pub fn raised(cap: CapKind, amount: u64, node: Option<&NodePath>, prices: Prices) -> String {
    let whose = whom(cap, node);
    if cap.is_hidden(prices) {
        return format!("{whose} more");
    }
    let unit = cap
        .unit(amount)
        .map(|unit| format!(" {unit}"))
        .unwrap_or_default();
    format!("{whose} {} more{unit}", cap.notation().whole(amount))
}

/// `n` with a comma between groups of three digits, as screens write a count: `82,063`.
#[must_use]
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend::SpendLimit;

    fn dollars(text: &str) -> u64 {
        Usd::parse(text).unwrap().micros()
    }

    /// Every cap reads its stop and its proposal in the notation the configuration takes for
    /// its limit, with a measured amount rounded up to the cap's grain, and the text a screen
    /// prefills from the proposal parses back to the amount the proposal grants.
    #[test]
    fn every_cap_reads_its_stop_and_proposal_in_the_notation_a_person_configures() {
        let sort = NodePath::parse("sort").unwrap();
        let cases = [
            (
                CapKind::Cost,
                dollars("26.445347"),
                dollars("25"),
                "The run reached its limit: $26.45, over the run's limit of $25",
                "Grant the run $7 more",
                "$7",
            ),
            (
                CapKind::Tokens,
                41_234_567,
                40_000_000,
                "The run reached its limit: 41.2M tokens, over the run's limit of 40M",
                "Grant the run 10M more tokens",
                "10M",
            ),
            (
                CapKind::SessionCost,
                dollars("0.5167"),
                dollars("0.50"),
                "sort reached its limit: $0.52, over its limit of $0.50 for one session",
                "Grant $0.20 more",
                "$0.20",
            ),
            (
                CapKind::SessionTokens,
                620_000,
                600_000,
                "sort reached its limit: 620K tokens, over its limit of 600K for one session",
                "Grant 150K more tokens",
                "150K",
            ),
            (
                CapKind::WallTime,
                1_800_400,
                1_800_000,
                "sort stopped: 30m 1s of wall time, over its limit of 30m",
                "Grant 7m 30s more",
                "7m 30s",
            ),
            (
                CapKind::Visits,
                13,
                12,
                "The run reached its limit of visits. 13 visits, over the run's limit of 12",
                "Grant the run 3 more visits",
                "3",
            ),
            (
                CapKind::Memory,
                2 * GIB + 1,
                2 * GIB,
                "sort stopped: 2049MiB of memory, over its limit of 2GiB",
                "Grant 512MiB more",
                "512MiB",
            ),
            (
                CapKind::Processes,
                9,
                8,
                "sort stopped: 9 processes, over its limit of 8",
                "Grant 2 more processes",
                "2",
            ),
            (
                CapKind::Disk,
                5 * GIB + 300 * KIB,
                5 * GIB,
                "sort stopped: 5121MiB on disk, over its limit of 5GiB",
                "Grant 1280MiB more",
                "1280MiB",
            ),
        ];
        assert_eq!(cases.map(|case| case.0), CapKind::ALL);
        for (cap, used, allowed, stop, label, written) in cases {
            let stopped = LimitStop::at(cap, used, allowed);
            assert_eq!(cap_stop(&sort, &stopped, Prices::Shown, None), stop);
            let proposal = GrantProposal::for_cap(&stopped, &sort);
            assert_eq!(proposal.label(Prices::Shown), label);
            let notation = cap.notation();
            assert_eq!(notation.write(proposal.amount), written);
            assert_eq!(notation.parse(written), Ok(proposal.amount), "{cap}");
        }
    }

    /// The question of a decision about a limit names who reached it.
    #[test]
    fn a_decision_asks_about_who_reached_the_limit() {
        for (cap, question) in [
            (
                CapKind::Cost,
                "The run reached its limit. How should it go on?",
            ),
            (
                CapKind::Tokens,
                "The run reached its limit. How should it go on?",
            ),
            (
                CapKind::SessionCost,
                "sort reached its limit. How should the run go on?",
            ),
            (
                CapKind::Visits,
                "The run reached its limit of visits. How should it go on?",
            ),
            (
                CapKind::WallTime,
                "sort reached its limit of wall time. How should the run go on?",
            ),
        ] {
            assert_eq!(cap_question(cap, "sort"), question, "{cap}");
        }
    }

    /// The figures of a stop are the ones the meter shows: what is under the limit never reads as
    /// the limit, and what is over it by less than a person reads says so in words.
    #[test]
    fn a_stop_at_a_limit_of_what_agents_use_says_its_figures() {
        let at = |cap, used, allowed, wanted| {
            let stop = LimitStop::at(cap, used, allowed);
            at_cap(&LimitStop { wanted, ..stop }, Prices::Shown)
        };
        let of_25 = |used: &str, wanted: Option<&str>| {
            let wanted = wanted.map(dollars);
            at(CapKind::Cost, dollars(used), dollars("25"), wanted)
        };
        assert_eq!(
            of_25("22.314", Some("5")),
            "$22.31 used of the run's $25, and the next session sets aside $5"
        );
        assert_eq!(of_25("24.996", None), "$24.99 used of the run's $25");
        assert_eq!(of_25("25", None), "$25.00, at the run's limit of $25");
        assert_eq!(
            of_25("25.001", Some("5")),
            "$25.00, just over the run's limit of $25"
        );
        assert_eq!(
            at(CapKind::Tokens, 38_200_000, 40_000_000, Some(5_000_000)),
            "38.2M tokens used of the run's 40M, and the next session sets aside 5M"
        );
        assert_eq!(
            at(CapKind::Tokens, 40_000_100, 40_000_000, None),
            "40.0M tokens, just over the run's limit of 40M"
        );
        assert_eq!(
            at(CapKind::SessionTokens, 550_000, 600_000, None),
            "550K tokens used of the 600K one session may use"
        );
    }

    /// A task stops before the run's whole limit when the run keeps a part of it, so its stop says
    /// both, and what lets the task go on covers the part that is kept.
    #[test]
    fn a_task_stopped_by_what_the_run_keeps_reads_the_whole_limit_and_is_offered_enough() {
        let sort = NodePath::parse("sort").unwrap();
        let of_12 = |used: &str, wanted: Option<&str>| LimitStop {
            kept: dollars("4"),
            wanted: wanted.map(dollars),
            ..LimitStop::at(CapKind::Cost, dollars(used), dollars("12"))
        };
        let stopped = of_12("10.60", None);
        assert_eq!(
            at_cap(&stopped, Prices::Shown),
            "$10.60 used of the run's $12, which keeps $4 for the steps after the tasks"
        );
        assert_eq!(
            at_cap(&of_12("7.20", Some("1")), Prices::Shown),
            "$7.20 used of the run's $12, which keeps $4 for the steps after the tasks, and the \
             next session sets aside $1"
        );
        assert_eq!(
            at_cap(&of_12("12.30", None), Prices::Shown),
            "$12.30, over the run's limit of $12"
        );
        assert_eq!(
            at_cap(&stopped, Prices::Hidden),
            "88% of the run's limit, which keeps a part for the steps after the tasks"
        );

        let grant = GrantProposal::for_cap(&stopped, &sort);
        let choices = [dollars("3"), dollars("5"), dollars("10")];
        assert_eq!(
            (grant.amount, grant.choices(None)),
            (choices[0], choices.to_vec())
        );
        let metered = Metered {
            spent: SpendLimit::only(Measure::Cost, dollars("10.60")).as_used(),
            reserved: SpendLimit::only(Measure::Cost, dollars("4")).as_used(),
            limit: SpendLimit::only(Measure::Cost, dollars("12")),
            ..Metered::default()
        };
        assert_eq!(
            grant.new_limit(Some(&metered)),
            "New limit $15, $0.40 left for the tasks"
        );
        for amount in choices {
            let raised = LimitStop {
                allowed: stopped.allowed + amount,
                ..stopped
            };
            assert!(raised.has_room(), "{amount} stops the task again");
        }
        assert!(!stopped.has_room());
    }

    #[test]
    fn who_may_not_see_prices_reads_a_stop_and_a_grant_with_no_dollars() {
        let sort = NodePath::parse("sort").unwrap();
        let (used, allowed) = (dollars("26.445347"), dollars("25"));
        let stop = |cap, used, wanted| {
            let stop = LimitStop::at(cap, used, allowed);
            cap_stop(&sort, &LimitStop { wanted, ..stop }, Prices::Hidden, None)
        };
        assert_eq!(
            stop(CapKind::Cost, used, None),
            "The run reached its limit: 105% of the run's limit"
        );
        assert_eq!(
            stop(CapKind::SessionCost, used, None),
            "sort reached its limit: 105% of its limit for one session"
        );
        assert_eq!(
            stop(CapKind::Cost, dollars("22.31"), Some(dollars("5"))),
            "The run reached its limit: 89% of the run's limit, and the next session sets aside \
             more than what is left"
        );
        let proposal = GrantProposal::for_cap(&LimitStop::at(CapKind::Cost, used, allowed), &sort);
        assert_eq!(proposal.label(Prices::Hidden), "Grant the run 28% more");
        assert_eq!(
            granted(CapKind::Cost, dollars("7"), None, Prices::Hidden),
            "Granted the run more"
        );
        // Tokens are no price, so they stay.
        assert_eq!(
            granted(CapKind::Tokens, 10_000_000, None, Prices::Hidden),
            "Granted the run 10M more tokens"
        );
    }

    /// A proposal covers a quarter of the cap or the whole overrun, at the scope its cap takes,
    /// rounded up to whole grains so the text a screen sends back grants it exactly.
    #[test]
    fn a_proposal_covers_a_quarter_or_the_overrun_in_whole_grains() {
        let sort = NodePath::parse("sort").unwrap();
        let proposal =
            |cap, used, allowed| GrantProposal::for_cap(&LimitStop::at(cap, used, allowed), &sort);
        let wall = proposal(CapKind::WallTime, 13_300, 10_000);
        assert_eq!(
            (wall.amount, wall.label(Prices::Shown)),
            (4_000, "Grant 4s more".into())
        );
        let memory = proposal(CapKind::Memory, GIB + 300 * MIB + 5, GIB);
        assert_eq!(memory.label(Prices::Shown), "Grant 301MiB more");
        // Gates took the run past its limit, and the step that asks needs a visit of its own.
        assert_eq!(proposal(CapKind::Visits, 9, 4).amount, 6);
        assert_eq!(proposal(CapKind::Processes, 0, 0).amount, 1);
        assert_eq!(
            proposal(CapKind::Disk, 0, 0).label(Prices::Shown),
            "Grant 1MiB more"
        );
        for measure in Measure::ALL {
            assert_eq!(proposal(CapKind::of_run(measure), 2, 1).node, None);
            let of_a_session = proposal(CapKind::of_session(measure), 2, 1);
            assert_eq!(of_a_session.node.as_ref(), Some(&sort));
        }
    }

    /// Dollars and tokens are proposed in amounts a person would say, with the neighbors a person
    /// can tap. The proposal always lets the turn that stopped go on.
    #[test]
    fn a_proposal_of_dollars_or_tokens_is_round_and_offers_its_neighbors() {
        let sort = NodePath::parse("sort").unwrap();
        /// The limit, what was used, what the next turn sets aside, the proposal, the choices.
        type Stop<'a> = (&'a str, &'a str, Option<&'a str>, &'a str, &'a [&'a str]);
        let costs: [Stop<'_>; 9] = [
            ("25", "26.45", None, "$7", &["$5", "$7", "$10", "$25"]),
            ("25", "22.31", Some("5"), "$7", &["$5", "$7", "$10", "$25"]),
            // Two and a half would not cover what the next turn needs.
            ("10", "9.50", Some("3.20"), "$3", &["$3", "$5", "$10"]),
            (
                "0.50",
                "0.52",
                None,
                "$0.20",
                &["$0.10", "$0.20", "$0.25", "$0.50"],
            ),
            ("0.10", "0.11", None, "$0.03", &["$0.03", "$0.05", "$0.10"]),
            ("20", "20", None, "$5", &["$2.50", "$5", "$10", "$25"]),
            ("4", "14", None, "$11", &["$11", "$25", "$50"]),
            (
                "1,500",
                "1,500.20",
                None,
                "$375",
                &["$250", "$375", "$500", "$1,000"],
            ),
            ("0", "0", None, "$0.01", &["$0.01", "$0.05", "$0.10"]),
        ];
        for (allowed, used, wanted, amount, choices) in costs {
            let (allowed, used) = (dollars(allowed), dollars(used));
            let wanted = wanted.map(dollars);
            let stop = LimitStop::at(CapKind::Cost, used, allowed);
            let proposal = GrantProposal::for_cap(&LimitStop { wanted, ..stop }, &sort);
            let write = |amount: u64| Notation::Money.write(amount);
            assert_eq!(write(proposal.amount), amount);
            let offered: Vec<_> = proposal.choices(None).into_iter().map(write).collect();
            assert_eq!(offered, choices, "{amount}");
            let room = allowed + proposal.amount - used;
            assert!(room >= wanted.unwrap_or(1), "{amount} leaves no room");
        }

        let tokens: [(u64, u64, &str, &[&str]); 5] = [
            (40_000_000, 41_200_000, "10M", &["5M", "10M", "25M", "50M"]),
            (600_000, 620_000, "150K", &["100K", "150K", "250K", "500K"]),
            (4_321_000, 4_321_000, "1.1M", &["1M", "1.1M", "2.5M", "5M"]),
            (8, 8, "2", &["1", "2", "5", "10"]),
            // Of the 2.5K under it, 32 tokens would be left.
            (20_000, 22_468, "5K", &["5K", "10K", "25K"]),
        ];
        for (allowed, used, amount, choices) in tokens {
            let stop = LimitStop::at(CapKind::Tokens, used, allowed);
            let proposal = GrantProposal::for_cap(&stop, &sort);
            let write = |amount: u64| Notation::Tokens.write(amount);
            assert_eq!(write(proposal.amount), amount);
            let offered: Vec<_> = proposal.choices(None).into_iter().map(write).collect();
            assert_eq!(offered, choices, "{amount}");
        }
    }

    /// An organization's ceiling leaves out the amounts it would refuse, and a cap of time or of
    /// visits has none to tap.
    #[test]
    fn no_choice_is_over_what_the_organization_leaves() {
        let sort = NodePath::parse("sort").unwrap();
        let (used, allowed) = (dollars("26.45"), dollars("25"));
        let stop = LimitStop::at(CapKind::Cost, used, allowed);
        let mut proposal = GrantProposal::for_cap(&stop, &sort);
        let most = dollars("8");
        assert_eq!(proposal.choices(Some(most)), [dollars("5"), dollars("7")]);
        proposal.amount = dollars("6");
        assert_eq!(
            proposal.choices(Some(dollars("6"))),
            [dollars("5"), dollars("6")]
        );
        let visits = GrantProposal::for_cap(&LimitStop::at(CapKind::Visits, 12, 12), &sort);
        assert!(visits.choices(None).is_empty());
    }

    #[test]
    fn a_grant_says_the_limit_it_leaves() {
        let sort = NodePath::parse("sort").unwrap();
        let (used, allowed) = (dollars("26.45"), dollars("25"));
        let grant = GrantProposal::for_cap(&LimitStop::at(CapKind::Cost, used, allowed), &sort);
        let metered = Metered {
            spent: SpendLimit::only(Measure::Cost, used).as_used(),
            limit: SpendLimit::only(Measure::Cost, allowed),
            ..Metered::default()
        };
        assert_eq!(grant.new_limit(Some(&metered)), "New limit $32, $5.55 left");
        let little = GrantProposal {
            amount: dollars("1"),
            ..grant.clone()
        };
        assert_eq!(
            little.new_limit(Some(&metered)),
            "New limit $26, $0.45 over"
        );
        assert_eq!(grant.new_limit(None), "New limit $32");
        let ended = Metered {
            ended: true,
            ..metered
        };
        assert_eq!(grant.new_limit(Some(&ended)), "New limit $32");
        let half_an_hour = LimitStop::at(CapKind::WallTime, 1_800_400, 1_800_000);
        let wall = GrantProposal::for_cap(&half_an_hour, &sort);
        assert_eq!(wall.new_limit(Some(&metered)), "New limit 37m 30s");
    }

    /// A grant of a limit raises one that somebody set, and puts none where nobody did.
    #[test]
    fn a_cap_is_limited_where_somebody_set_its_limit() {
        let workflow = crate::workflow::parse_workflow(
            "version: 1\nnodes:\n  sort: {kind: agent, prompt: Sort, max_cost: $0.50}\n  \
             check: {kind: command, script: \"true\"}\n",
        )
        .unwrap();
        let nodes = || workflow.nodes.values();
        let mut limits = LimitsConfig::default();
        for (cap, limited) in [
            (CapKind::Cost, false),
            (CapKind::Tokens, false),
            (CapKind::SessionCost, true),
            (CapKind::SessionTokens, false),
        ] {
            assert_eq!(cap.limited(&limits, nodes()), limited, "{cap}");
        }
        limits.run.tokens = Some(40_000_000);
        limits.session.tokens = Some(8_000_000);
        for (cap, limited) in [
            (CapKind::Cost, false),
            (CapKind::Tokens, true),
            (CapKind::SessionTokens, true),
        ] {
            assert_eq!(cap.limited(&limits, nodes()), limited, "{cap}");
        }
    }

    /// A person's text reads in the cap's notation; a bare number of milliseconds is not a
    /// duration, and each refusal names the notation with an example.
    #[test]
    fn a_grant_reads_the_notation_the_configuration_takes() {
        for (cap, text, amount) in [
            (CapKind::Cost, "$7", 7_000_000),
            (CapKind::SessionCost, " 0.25 ", 250_000),
            (CapKind::Tokens, " 20000 ", 20_000),
            (CapKind::SessionTokens, "1.5M", 1_500_000),
            (CapKind::Visits, "20,000", 20_000),
            (CapKind::Tokens, "1,234,567", 1_234_567),
            (CapKind::WallTime, "10m", 600_000),
            (CapKind::WallTime, "1h 30m", 5_400_000),
            (CapKind::Memory, "512MiB", 512 * MIB),
            (CapKind::Disk, "2GiB", 2 * GIB),
            (CapKind::Disk, "1500", 1_500),
        ] {
            assert_eq!(cap.notation().parse(text), Ok(amount), "{cap} {text}");
        }
        for (cap, text, words) in [
            (
                CapKind::WallTime,
                "600000",
                "`600000` is not a duration; give a duration such as 10m",
            ),
            (
                CapKind::Memory,
                "lots",
                "`lots` is not a size; give a size such as 512MiB",
            ),
            (
                CapKind::Visits,
                "2,00",
                "`2,00` is not a whole number; give a whole number",
            ),
            (
                CapKind::Visits,
                "2000,000",
                "`2000,000` is not a whole number; give a whole number",
            ),
            (
                CapKind::Processes,
                "",
                "no amount given; give a whole number",
            ),
            (
                CapKind::Tokens,
                "",
                "no amount given; give tokens such as 10M",
            ),
            (
                CapKind::Tokens,
                "$5",
                "`$5` is not a count of tokens; give tokens such as 10M",
            ),
            (
                CapKind::Cost,
                "5M",
                "`5M` is not an amount of dollars; give an amount such as $5",
            ),
            (
                CapKind::Cost,
                "$0",
                "`$0` grants nothing; give an amount such as $5",
            ),
            (
                CapKind::WallTime,
                "0s",
                "`0s` grants nothing; give a duration such as 10m",
            ),
            (
                CapKind::Processes,
                "99999999999999999999",
                "`99999999999999999999` is more than a grant can hold; give a whole number",
            ),
        ] {
            let refusal = cap.notation().parse(text).unwrap_err();
            assert_eq!(refusal.to_string(), words);
        }
        let too_large = |cap: CapKind, text: &str| {
            matches!(
                cap.notation().parse(text),
                Err(AmountRefusal::TooLarge { .. })
            )
        };
        assert!(too_large(CapKind::WallTime, "999999999999999999d"));
        assert!(too_large(CapKind::WallTime, "18446744073709552s"));
        assert!(too_large(CapKind::Disk, "9999999999999GiB"));
        assert!(matches!(
            CapKind::Tokens.notation().parse("0"),
            Err(AmountRefusal::Zero { .. })
        ));
        assert!(matches!(
            CapKind::Tokens.notation().parse("+5"),
            Err(AmountRefusal::NotInNotation { .. })
        ));
    }

    #[test]
    fn durations_and_sizes_write_in_their_largest_whole_units() {
        for (ms, text) in [
            (0, "0s"),
            (45_000, "45s"),
            (5_400_000, "1h 30m"),
            (93_600_000, "1d 2h"),
            (1_500, "2s"),
        ] {
            assert_eq!(Notation::Duration.write(ms), text);
        }
        for (bytes, text) in [
            (0, "0"),
            (1_000, "1000"),
            (KIB, "1KiB"),
            (1_536 * KIB, "1536KiB"),
            (3 * GIB, "3GiB"),
        ] {
            assert_eq!(Notation::Size.write(bytes), text);
        }
    }

    /// What a recorded grant raised reads with its unit words and its scope.
    #[test]
    fn a_recorded_grant_reads_with_its_unit_and_its_scope() {
        let sort = NodePath::parse("sort").unwrap();
        let granted = |cap, amount, node| granted(cap, amount, node, Prices::Shown);
        assert_eq!(
            granted(CapKind::WallTime, 450_000, Some(&sort)),
            "Granted sort 7m 30s more of wall time"
        );
        assert_eq!(
            granted(CapKind::Cost, dollars("7"), None),
            "Granted the run $7 more"
        );
        assert_eq!(
            granted(CapKind::SessionCost, dollars("0.20"), Some(&sort)),
            "Granted sort $0.20 more"
        );
        assert_eq!(
            granted(CapKind::SessionCost, dollars("2"), None),
            "Granted each session $2 more"
        );
        assert_eq!(
            granted(CapKind::Memory, 512 * MIB, Some(&sort)),
            "Granted sort 512MiB more of memory"
        );
    }

    /// A limit that stopped nothing is raised by the same amounts as one that did, and with no
    /// decision about a step around it, the grant says whom it is for.
    #[test]
    fn a_limit_raised_before_it_stops_anything_is_offered_the_same_amounts() {
        let sort = Some(NodePath::parse("sort").unwrap());
        let ahead = GrantProposal::ahead;
        let run = ahead(CapKind::Cost, dollars("22.31"), dollars("25"), sort.clone());
        assert_eq!(run.node, None, "the limit is the run's");
        assert_eq!(run.label(Prices::Shown), "Grant the run $7 more");
        assert_eq!(run.label(Prices::Hidden), "Grant the run 28% more");
        let dollars_of = |cents: Vec<u64>| cents.into_iter().map(|it| it / DOLLAR);
        assert!(dollars_of(run.choices(None)).eq([5, 7, 10, 25]));

        for (cap, used, allowed, node, label) in [
            (
                CapKind::SessionCost,
                0,
                dollars("0.50"),
                sort.clone(),
                "Grant sort $0.20 more",
            ),
            (
                CapKind::SessionCost,
                0,
                dollars("8"),
                None,
                "Grant each session $2 more",
            ),
            (
                CapKind::Tokens,
                8_680_000,
                40_000_000,
                None,
                "Grant the run 10M more tokens",
            ),
            (CapKind::Visits, 1, 3, sort, "Grant the run 1 more visit"),
        ] {
            let proposal = ahead(cap, used, allowed, node);
            assert_eq!(proposal.label(Prices::Shown), label);
        }
    }

    #[test]
    fn one_visit_is_singular_wherever_it_is_said() {
        let sort = NodePath::parse("sort").unwrap();
        let stop = |visits| LimitStop::at(CapKind::Visits, visits, visits);
        let proposal = GrantProposal::for_cap(&stop(1), &sort);
        assert_eq!(proposal.label(Prices::Shown), "Grant the run 1 more visit");
        assert_eq!(
            granted(CapKind::Visits, 1, None, Prices::Shown),
            "Granted the run 1 more visit"
        );
        assert_eq!(
            at_cap(&stop(1), Prices::Shown),
            "1 visit, at the run's limit of 1"
        );
        assert_eq!(
            cap_stop(&sort, &stop(3), Prices::Shown, None),
            "The run reached its limit of visits. 3 visits, at the run's limit of 3"
        );
    }

    /// A cap reads back from the name it prints, which is the name events store.
    #[test]
    fn every_cap_name_is_its_stored_name() {
        for cap in CapKind::ALL {
            assert_eq!(serde_json::to_value(cap).unwrap(), cap.as_str());
            assert_eq!(cap.as_str().parse::<CapKind>(), Ok(cap));
        }
        assert_eq!("wall-time".parse::<CapKind>(), Ok(CapKind::WallTime));
        assert!("depth".parse::<CapKind>().is_err());
    }

    #[test]
    fn counts_group_every_three_digits() {
        for (n, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1,000"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(grouped(n), text);
        }
    }
}
