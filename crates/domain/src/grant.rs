//! What a grant raises, how a person writes and reads an amount of a cap, what a cap decision
//! proposes to grant, and the words a cap stop reads with.
//!
//! A grant names a cap and, for a cap a node holds, the node. `RunState::granted` adds the run's
//! grants of a cap to that node's, and each enforcement site adds that sum to the limit it
//! configures. A grant only raises a limit: `CapKind::limited` says whether there is one where
//! the grant applies.
//!
//! An amount has two shapes. Events store it, and enforcement reads it, in the cap's base unit,
//! the one `CapKind` names (weighted tokens, milliseconds, bytes, a count). A person writes and
//! reads it in the cap's `Notation`, the one the configuration takes for the same limit
//! (`80000`, `30m`, `2GiB`), so whoever wrote `session_wall: 30m` never reads or types
//! milliseconds. The engine parses a person's text here, with the cap, and every screen forwards
//! the text and shows the words written here. The alternative, base units on the wire with each
//! screen converting, puts a unit rule in every painter and lets them disagree.
//!
//! The proposal of a cap decision lives here so the scheduler that opens the decision, the view
//! that shows it and `decision.resolve` that applies it agree on one amount and one scope, and
//! every screen reads the same sentence. The alternative, a label each painter derives from the
//! option id, cannot know the amount or the scope.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::config::LimitsConfig;
use crate::event::CapKind;
use crate::id::{
    ByteSize, DurationSpec, IdError, NodePath, SECS_PER_DAY, SECS_PER_HOUR, SECS_PER_MINUTE,
};
use crate::workflow::{Node, NodeKind};

/// Milliseconds in a second: wall time is stored in milliseconds and written in whole seconds.
const MILLIS_PER_SECOND: u64 = 1_000;
/// Bytes in a kibibyte, the smallest unit a size is written in.
const KIB: u64 = 1_024;
/// Bytes in a mebibyte, the step a measured size is rounded up to.
const MIB: u64 = KIB * KIB;
/// Bytes in a gibibyte, the largest unit a size is written in.
const GIB: u64 = MIB * KIB;

/// What one grant raises: a cap for the whole run, or that cap at one node. Not a cap name: the
/// same cap granted to two nodes is two scopes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GrantScope {
    pub cap: CapKind,
    pub node: Option<NodePath>,
}

impl CapKind {
    /// How a person writes an amount of this cap: the notation the configuration takes for the
    /// same limit.
    #[must_use]
    pub const fn notation(self) -> Notation {
        match self {
            Self::Tokens | Self::SessionTokens | Self::Visits | Self::Processes => Notation::Count,
            Self::WallTime => Notation::Duration,
            Self::Memory | Self::Disk => Notation::Size,
        }
    }

    /// Whether anything limits this cap where a grant of it applies: at `nodes`, the nodes the
    /// grant raises (the node it names, or the nodes of the run's workflow for a grant to the
    /// whole run), under the run's frozen `limits`. A grant adds to a limit, so where nothing
    /// limits the cap a grant has nothing to raise, and a grant of the run's tokens would turn an
    /// unlimited budget into a capped one. Each limit says "none" its own way: a token budget of
    /// zero, a size unset or zero, a count or duration unset, a node with no `timeout` or no
    /// `max_weighted_tokens`. The visit cap always holds. A `call` node counts as limiting a
    /// cap its called nodes may hold, because those nodes are known only once the call runs.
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
            Self::Tokens => limits.weighted_tokens_per_run > 0,
            Self::Visits => true,
            Self::Memory => limits.session_memory.is_some(),
            Self::Processes => limits.session_processes.is_some(),
            Self::Disk => limits.disk.is_some_and(|disk| disk.0 > 0),
            Self::SessionTokens => {
                limits.weighted_tokens_per_session > 0
                    || at_a_node(|node| {
                        let own = match &node.kind {
                            NodeKind::Agent(agent) => agent.max_weighted_tokens,
                            NodeKind::Tasks(tasks) => tasks.max_weighted_tokens,
                            NodeKind::Command(_)
                            | NodeKind::Gate(_)
                            | NodeKind::Call(_)
                            | NodeKind::PullRequest(_) => None,
                        };
                        own.is_some_and(|tokens| tokens > 0)
                    })
            }
            Self::WallTime => {
                limits.session_wall.is_some() || at_a_node(|node| node.common.timeout.is_some())
            }
        }
    }

    /// What it limits, by name: `its limit of wall time`.
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Tokens => "weighted tokens",
            Self::SessionTokens => "weighted tokens in one session",
            Self::WallTime => "wall time",
            Self::Visits => "step visits",
            Self::Memory => "memory",
            Self::Processes => "processes",
            Self::Disk => "disk space",
        }
    }

    /// What `amount` of this cap is, after its number: `visits`, `of wall time`, `on disk`. One
    /// of what is counted is singular.
    #[must_use]
    pub const fn unit(self, amount: u64) -> &'static str {
        match (self, amount) {
            (Self::Tokens | Self::SessionTokens, 1) => "token",
            (Self::Tokens | Self::SessionTokens, _) => "tokens",
            (Self::WallTime, _) => "of wall time",
            (Self::Visits, 1) => "visit",
            (Self::Visits, _) => "visits",
            (Self::Memory, _) => "of memory",
            (Self::Processes, 1) => "process",
            (Self::Processes, _) => "processes",
            (Self::Disk, _) => "on disk",
        }
    }
}

/// How a person writes an amount of a cap, the way the configuration writes that cap's limit.
/// Not the base unit: events store milliseconds and bytes, and a person writes `10m` and
/// `512MiB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notation {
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

    /// `amount`, in the base unit, as this notation writes it: `20000`, `7m 30s`, `512MiB`. A
    /// duration is written in whole seconds with the largest units first, rounded up; a size in
    /// the largest of `GiB`, `MiB` and `KiB` that holds it exactly, else as bytes. `parse` reads
    /// the text back to the same amount whenever the amount is above zero and a duration is
    /// whole seconds.
    #[must_use]
    pub fn write(self, amount: u64) -> String {
        match self {
            Self::Count => amount.to_string(),
            Self::Duration => write_duration(amount.div_ceil(MILLIS_PER_SECOND)),
            Self::Size => write_size(amount),
        }
    }

    /// `amount` as a person reads it: as `write` gives it, with a count's digits grouped in
    /// threes (`20,000`). `parse` reads this form back too, so an amount a screen shows can be
    /// typed as shown.
    #[must_use]
    pub fn reading(self, amount: u64) -> String {
        match self {
            Self::Count => grouped(amount),
            Self::Duration | Self::Size => self.write(amount),
        }
    }

    /// The step a measured amount and a proposal round up to before they are written, so a stop
    /// over its cap reads over it and a proposal's text is exact: one second, one MiB, one.
    #[must_use]
    pub const fn grain(self) -> u64 {
        match self {
            Self::Count => 1,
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
            Self::Count => "give a whole number",
            Self::Duration => "give a duration such as 10m",
            Self::Size => "give a size such as 512MiB",
        }
    }

    /// What a text of this notation is: `a duration`.
    const fn what(self) -> &'static str {
        match self {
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
fn count_digits(text: &str) -> Option<String> {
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

/// The grant a cap decision offers, and applies when the person names no amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantProposal {
    pub cap: CapKind,
    /// In the cap's base unit, a whole number of its notation's grains.
    pub amount: u64,
    /// The node whose cap rises; absent for a cap that is the run's alone.
    pub node: Option<NodePath>,
}

impl GrantProposal {
    /// For `node`, which reached `allowed` of `cap` with `used`: a quarter of the cap, at least
    /// what the node went over by and at least one grain, rounded up to whole grains so its
    /// notation is exact.
    #[must_use]
    pub fn for_cap(cap: CapKind, used: u64, allowed: u64, node: &NodePath) -> Self {
        let notation = cap.notation();
        let wanted = (allowed / 4)
            .max(used.saturating_sub(allowed))
            .max(notation.grain());
        Self {
            cap,
            amount: notation.round_up(wanted),
            node: (!cap.belongs_to_run()).then(|| node.clone()),
        }
    }

    /// The option's words, which say what it gives: `Grant 1 more visit`, `Grant 7m 30s more`. The
    /// step that stopped is the one the decision is about, so a limit of the whole run alone says
    /// whose it is: `Grant the run 20,000 more tokens`.
    #[must_use]
    pub fn label(&self) -> String {
        let whose = if self.node.is_some() { "" } else { "the run " };
        let amount = self.cap.notation().reading(self.amount);
        // `7m 30s` says what it is an amount of, and a bare number does not.
        match self.cap.notation() {
            Notation::Count => {
                let unit = self.cap.unit(self.amount);
                format!("Grant {whose}{amount} more {unit}")
            }
            Notation::Duration | Notation::Size => format!("Grant {whose}{amount} more"),
        }
    }
}

/// What stopped `node` at a cap, as every screen reads it:
/// `sort stopped: 30m 1s of wall time, over its limit of 30m`.
#[must_use]
pub fn cap_stop(node: &NodePath, cap: CapKind, used: u64, allowed: u64) -> String {
    format!("{node} stopped: {}", at_cap(cap, used, allowed))
}

/// `3 visits, at its limit of 3`. The measured amount rounds up to the cap's grain, so a step over
/// its limit reads over it.
#[must_use]
pub fn at_cap(cap: CapKind, used: u64, allowed: u64) -> String {
    let notation = cap.notation();
    let relation = if used > allowed { "over" } else { "at" };
    let whose = if cap.belongs_to_run() {
        "the run's"
    } else {
        "its"
    };
    let used = notation.round_up(used);
    // What the run weighs of them, which is no count of a provider's.
    let weighted = if matches!(cap, CapKind::Tokens | CapKind::SessionTokens) {
        "weighted "
    } else {
        ""
    };
    format!(
        "{} {weighted}{}, {relation} {whose} limit of {}",
        notation.reading(used),
        cap.unit(used),
        notation.reading(allowed)
    )
}

/// What a recorded grant raised, as a person reads it once it is granted: `Granted sort 1 more
/// visit`, `Granted the run 20,000 more tokens`.
#[must_use]
pub fn granted(cap: CapKind, amount: u64, node: Option<&NodePath>) -> String {
    format!("Granted {}", raised(cap, amount, node))
}

/// What a grant a screen offers outside a decision raises, in the words `granted` answers it
/// with: `Grant the run 500,000 more tokens`. Not a cap decision's option: that one is
/// [`GrantProposal::label`], which leaves out the step that stopped.
#[must_use]
pub fn offer(cap: CapKind, amount: u64, node: Option<&NodePath>) -> String {
    format!("Grant {}", raised(cap, amount, node))
}

/// Whom a grant is for and what it gives, after the verb of the sentence that says it: `sort 7m
/// 30s more of wall time`.
#[must_use]
pub fn raised(cap: CapKind, amount: u64, node: Option<&NodePath>) -> String {
    let whose = node.map_or_else(|| "the run".to_string(), ToString::to_string);
    format!(
        "{whose} {} more {}",
        cap.notation().reading(amount),
        cap.unit(amount)
    )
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

    /// Every cap reads its stop and its proposal in the notation the configuration takes for
    /// its limit, with a measured amount rounded up to the cap's grain, and the text a screen
    /// prefills from the proposal parses back to the amount the proposal grants.
    #[test]
    fn every_cap_reads_its_stop_and_proposal_in_the_notation_a_person_configures() {
        let sort = NodePath::parse("sort").unwrap();
        let cases = [
            (
                CapKind::Tokens,
                82_063,
                80_000,
                "sort stopped: 82,063 weighted tokens, over the run's limit of 80,000",
                "Grant the run 20,000 more tokens",
                "20000",
            ),
            (
                CapKind::SessionTokens,
                82_063,
                80_000,
                "sort stopped: 82,063 weighted tokens, over its limit of 80,000",
                "Grant 20,000 more tokens",
                "20000",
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
                "sort stopped: 13 visits, over its limit of 12",
                "Grant 3 more visits",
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
            assert_eq!(cap_stop(&sort, cap, used, allowed), stop);
            let proposal = GrantProposal::for_cap(cap, used, allowed, &sort);
            assert_eq!(proposal.label(), label);
            let notation = cap.notation();
            assert_eq!(notation.write(proposal.amount), written);
            assert_eq!(notation.parse(written), Ok(proposal.amount), "{cap}");
        }
    }

    /// A proposal covers a quarter of the cap or the whole overrun, at the scope its cap takes,
    /// rounded up to whole grains so the text a screen sends back grants it exactly.
    #[test]
    fn a_proposal_covers_a_quarter_or_the_overrun_in_whole_grains() {
        let sort = NodePath::parse("sort").unwrap();
        let wall = GrantProposal::for_cap(CapKind::WallTime, 13_300, 10_000, &sort);
        assert_eq!((wall.amount, wall.label()), (4_000, "Grant 4s more".into()));
        let memory = GrantProposal::for_cap(CapKind::Memory, GIB + 300 * MIB + 5, GIB, &sort);
        assert_eq!(memory.label(), "Grant 301MiB more");
        assert_eq!(
            GrantProposal::for_cap(CapKind::Visits, 9, 4, &sort).amount,
            5
        );
        assert_eq!(
            GrantProposal::for_cap(CapKind::Processes, 0, 0, &sort).amount,
            1
        );
        assert_eq!(
            GrantProposal::for_cap(CapKind::Disk, 0, 0, &sort).label(),
            "Grant 1MiB more"
        );
        assert_eq!(
            GrantProposal::for_cap(CapKind::Tokens, 82_063, 80_000, &sort).node,
            None
        );
    }

    /// A person's text reads in the cap's notation; a bare number of milliseconds is not a
    /// duration, and each refusal names the notation with an example.
    #[test]
    fn a_grant_reads_the_notation_the_configuration_takes() {
        for (cap, text, amount) in [
            (CapKind::Tokens, " 20000 ", 20_000),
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
            (CapKind::Tokens, "", "no amount given; give a whole number"),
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

    /// What a recorded grant raised, and a grant offered before it is sent, read with their
    /// unit words and their scope.
    #[test]
    fn a_recorded_grant_reads_with_its_unit_and_its_scope() {
        let sort = NodePath::parse("sort").unwrap();
        assert_eq!(
            granted(CapKind::WallTime, 450_000, Some(&sort)),
            "Granted sort 7m 30s more of wall time"
        );
        assert_eq!(
            granted(CapKind::Tokens, 20_000, None),
            "Granted the run 20,000 more tokens"
        );
        assert_eq!(
            offer(CapKind::Tokens, 500_000, None),
            "Grant the run 500,000 more tokens"
        );
        assert_eq!(
            offer(CapKind::Memory, 512 * MIB, Some(&sort)),
            "Grant sort 512MiB more of memory"
        );
    }

    #[test]
    fn one_visit_is_singular_wherever_it_is_said() {
        let sort = NodePath::parse("sort").unwrap();
        let proposal = GrantProposal::for_cap(CapKind::Visits, 1, 1, &sort);
        assert_eq!(proposal.label(), "Grant 1 more visit");
        assert_eq!(
            granted(CapKind::Visits, 1, Some(&sort)),
            "Granted sort 1 more visit"
        );
        assert_eq!(at_cap(CapKind::Visits, 1, 1), "1 visit, at its limit of 1");
        assert_eq!(
            cap_stop(&sort, CapKind::Visits, 3, 3),
            "sort stopped: 3 visits, at its limit of 3"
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
