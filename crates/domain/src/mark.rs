//! What a screen paints for a state: one drawing, one tone and one word, the same wherever the state
//! shows and wherever it is counted.
//!
//! Each closed set of states says the [`Mark`] of each of its values in one table, written with
//! [`marks!`](crate::marks). A set and its table live in the same crate: the tables of this one are
//! at the end of this file. A new value that no table names does not compile, so a state cannot
//! reach a screen that has to make up a sign for it. To add a set, write its table and give it to
//! the generator of the web's types, which copies [`Marked::MARKS`].
//!
//! A mark says how a thing stands and never why: a cause, such as [`FailureKind`](crate::event::FailureKind),
//! stays in words beside it. The icon of a kind of step is no mark either.
//!
//! Its word is the same for every state that has it, except where the state tells more: how the
//! thing ended or what it is doing, `merged` or `syncing`. The table has that word beside the mark,
//! so no screen words a state by itself.
//!
//! Whether a person's answer is missing is part of the mark and not a flag beside it, because the
//! drawing tells it: solid while an answer is missing, an outline otherwise. With a flag a screen
//! could draw a solid failure that nobody is asked about.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// How something stands. Declared in the order in which a count lists its parts, so what needs a
/// person comes first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// It failed, and a person must say how to go on.
    FailedNeedsYou,
    /// It failed, and nobody is asked: the run takes care of it, or it is over.
    Failed,
    NeedsYou,
    Running,
    /// Something ended it before its work was done.
    Stopped,
    NotStarted,
    /// Over, with nothing to do.
    NotNeeded,
    Done,
    /// Only a visit that is over: a decision sent its work back.
    SentBack,
    /// Only a visit that is over: its agent asked a person, and the next visit has the answer.
    Asked,
}

impl Mark {
    pub const ALL: [Self; 10] = [
        Self::FailedNeedsYou,
        Self::Failed,
        Self::NeedsYou,
        Self::Running,
        Self::Stopped,
        Self::NotStarted,
        Self::NotNeeded,
        Self::Done,
        Self::SentBack,
        Self::Asked,
    ];

    /// The word a screen says where nothing more exact applies. Both failures say the same one: the
    /// drawing tells them apart, and so does whatever asks for the answer.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::FailedNeedsYou | Self::Failed => "failed",
            Self::NeedsYou => "needs you",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::NotStarted => "not started",
            Self::NotNeeded => "not needed",
            Self::Done => "done",
            Self::SentBack => "sent back",
            Self::Asked => "asked",
        }
    }

    /// Whether a person's answer is missing. The drawing is solid while it is.
    #[must_use]
    pub const fn asks(self) -> bool {
        matches!(self, Self::FailedNeedsYou | Self::NeedsYou)
    }

    /// Whether what it marks came to its end, or goes on only if a person says how. What has a
    /// number is called by it until then, and its sign takes that place.
    #[must_use]
    pub const fn has_ended(self) -> bool {
        match self {
            Self::NeedsYou | Self::Running | Self::NotStarted => false,
            Self::FailedNeedsYou
            | Self::Failed
            | Self::Stopped
            | Self::NotNeeded
            | Self::Done
            | Self::SentBack
            | Self::Asked => true,
        }
    }
}

/// Who must answer what waits, for whoever reads that it does. It changes the word of a [`Mark`] and
/// never its drawing, which is the same for everybody.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answerer {
    Reader,
    /// Somebody else, because the reader may not.
    Approver,
    /// Nobody knows who reads: a message, a shared notification, a total of many runs.
    Unknown,
}

impl Answerer {
    pub const ALL: [Self; 3] = [Self::Reader, Self::Approver, Self::Unknown];

    /// Who answers a decision, by what the daemon says of its reader. Until it says so, the reader
    /// is the one it waits for.
    #[must_use]
    pub const fn of(can_resolve: Option<bool>) -> Self {
        match can_resolve {
            Some(false) => Self::Approver,
            Some(true) | None => Self::Reader,
        }
    }

    #[must_use]
    pub const fn word(self, mark: Mark) -> &'static str {
        match (mark, self) {
            (Mark::NeedsYou, Self::Approver) => "waiting for an approver",
            (Mark::NeedsYou, Self::Unknown) => "waiting for an answer",
            _ => mark.word(),
        }
    }

    /// The word of `state` for this reader.
    #[must_use]
    pub fn word_of(self, state: &impl Marked) -> &'static str {
        state.own_word().unwrap_or_else(|| self.word(state.mark()))
    }
}

/// A closed set of states, each of which a screen paints with one [`Mark`].
pub trait Marked {
    /// Each value by its Rust name, for the generator of the web's types. Not the value that waits
    /// for a decision, whose mark is the one of the kind of that decision.
    const MARKS: &'static [(&'static str, Mark)];
    /// The values that say more than their mark does, each with its word.
    const WORDS: &'static [(&'static str, &'static str)];

    fn mark(&self) -> Mark;

    /// Absent where the word of the mark says it all.
    fn own_word(&self) -> Option<&'static str>;

    /// The word of this state for a reader who can answer it. [`Answerer::word_of`] has it for the
    /// others.
    fn word(&self) -> &'static str {
        self.own_word().unwrap_or_else(|| self.mark().word())
    }
}

/// A mark counted or painted by itself, where what has it is no state of one set.
impl Marked for Mark {
    const MARKS: &'static [(&'static str, Mark)] = &[];
    const WORDS: &'static [(&'static str, &'static str)] = &[];

    fn mark(&self) -> Mark {
        *self
    }

    fn own_word(&self) -> Option<&'static str> {
        None
    }
}

impl<S: Marked> Marked for &S {
    const MARKS: &'static [(&'static str, Mark)] = S::MARKS;
    const WORDS: &'static [(&'static str, &'static str)] = S::WORDS;

    fn mark(&self) -> Mark {
        (**self).mark()
    }

    fn own_word(&self) -> Option<&'static str> {
        (**self).own_word()
    }
}

/// The table of one or more sets: which [`Mark`] each value has, and its own word where it says more
/// than the mark does.
///
/// ```
/// use yunta_domain::event::DecisionKind;
/// use yunta_domain::mark::{Mark, Marked};
///
/// enum Review {
///     Running,
///     Waiting { on: DecisionKind },
///     Done { reports: usize },
///     Withdrawn,
/// }
///
/// yunta_domain::marks! {
///     Review, asks in Waiting {
///         Running => Running,
///         Done => Done,
///         Withdrawn => NotNeeded as "withdrawn",
///     }
/// }
///
/// assert_eq!(Review::Done { reports: 2 }.mark(), Mark::Done);
/// assert_eq!(Review::Done { reports: 2 }.word(), "done");
/// assert_eq!(Review::Withdrawn.word(), "withdrawn");
/// let failed = Review::Waiting { on: DecisionKind::Failure };
/// assert_eq!(failed.mark(), Mark::FailedNeedsYou);
/// ```
///
/// A value it does not name does not compile:
///
/// ```compile_fail
/// enum Review {
///     Running,
///     Done,
/// }
///
/// yunta_domain::marks! {
///     Review {
///         Running => Running,
///     }
/// }
/// ```
#[macro_export]
macro_rules! marks {
    (@word) => { None };
    (@word $word:literal) => { Some($word) };
    ($($set:ty $(, asks in $waits:ident)? {
        $($value:ident => $mark:ident $(as $word:literal)?),+ $(,)?
    })+) => {$(
        impl $crate::mark::Marked for $set {
            const MARKS: &'static [(&'static str, $crate::mark::Mark)] =
                &[$((stringify!($value), $crate::mark::Mark::$mark)),+];
            const WORDS: &'static [(&'static str, &'static str)] =
                &[$($((stringify!($value), $word),)?)+];

            fn mark(&self) -> $crate::mark::Mark {
                match self {
                    $(Self::$value { .. } => $crate::mark::Mark::$mark,)+
                    $(Self::$waits { on, .. } => $crate::mark::Marked::mark(on),)?
                }
            }

            fn own_word(&self) -> Option<&'static str> {
                match self {
                    $(Self::$value { .. } => $crate::marks!(@word $($word)?),)+
                    $(Self::$waits { on, .. } => $crate::mark::Marked::own_word(on),)?
                }
            }
        }
    )+};
}

marks! {
    // A run held for a day waits for nobody: it goes on by itself when the day comes.
    crate::event::RunStatus {
        Running => Running,
        Held => Running as "resumes later",
        Waiting => NeedsYou,
        Stopped => Stopped,
        Finished => Done as "finished",
        Closed => NotNeeded as "closed",
    }
    crate::event::RunOutcome {
        Delivered => Done as "delivered",
        NoChanges => NotNeeded as "finished without changes",
    }
    // What waits takes the sign of the decision it waits on, so a failure that asks how to go on
    // looks like a failure and not like a question.
    crate::event::DecisionKind {
        Failure => FailedNeedsYou,
        Gate => NeedsYou,
        PullRequest => Running as "watching the pull request",
        Questions => NeedsYou,
        OutsidePlan => NeedsYou,
        StartStep => NeedsYou,
        StepDone => NeedsYou,
        Contest => NeedsYou,
        JudgeChange => NeedsYou,
        Cap => NeedsYou,
        Reopen => NeedsYou,
    }
    crate::event::CriterionVerdict {
        Green => Done as "passed",
        Red => Failed,
        NoResult => Failed as "no result",
        Skipped => NotNeeded as "skipped",
    }
    crate::event::HookResult {
        Passed => Done as "passed",
        Failed => Failed,
        TimedOut => Failed as "timed out",
        Interrupted => Stopped as "interrupted",
    }
    crate::event::KnowledgeStatus {
        Ok => Done,
        Timeout => Failed as "timed out",
        Error => Failed,
    }
    crate::outline::StepStanding, asks in Waiting {
        Ahead => NotStarted,
        Asks => NotStarted,
        Answered => Done,
        Running => Running,
        Done => Done,
        Failed => Failed,
        Stopped => Stopped,
        LeftOut => NotNeeded,
    }
    // Nobody builds a plan that is only proposed. The gate that shows it is what asks.
    crate::plan::card::PlanStanding {
        Proposed => NotStarted as "proposed",
        Building => Running,
        Stopped => Stopped,
        Built => Done as "built",
        Replaced => NotNeeded as "replaced",
    }
    // A result with no verdict says beside it who will tell.
    crate::plan::card::OutcomeStands {
        Open => NotStarted as "not checked yet",
        Holds => Done as "holds",
        Fails => Failed,
        Dropped => NotNeeded as "did not happen",
    }
    // A step of a plan can be anything a person would do, a booking or a letter, and `running` is
    // said of a program.
    crate::plan::card::PlanStepState, asks in Waiting {
        Proposed => NotStarted,
        Pending => NotStarted,
        Running => Running as "working now",
        Stopped => Stopped,
        Done => Done,
        Failed => Failed,
        LeftOut => NotNeeded as "left out",
    }
    crate::outline::SessionStanding {
        Running => Running,
        Waiting => NeedsYou,
        Closed => NotNeeded as "closed",
    }
    crate::visits::StepOutcome {
        Done => Done,
        Failed => Failed,
        SentBack => SentBack,
        Asked => Asked,
        Stopped => Stopped,
    }
    crate::workspaces::WorkStatus {
        NeedsSelection => NeedsYou,
        Requested => NeedsYou,
        Ready => NotStarted as "ready",
        Running => Running,
        Finished => Done,
        Declined => NotNeeded as "declined",
        Closed => NotNeeded as "closed",
        Stopped => Stopped,
    }
    // Nobody is asked about an item that left the queue. One that is ready merges by itself.
    crate::merge_queue::MergeQueueItemState {
        Queued => NotStarted as "queued",
        Syncing => Running as "syncing",
        Rejudging => Running as "judging again",
        Repairing => Running as "repairing",
        AwaitingReapproval => NeedsYou as "waiting for an approver",
        ReadyToMerge => Running as "ready to merge",
        Merged => Done as "merged",
        Evicted => Failed as "evicted",
        Paused => Stopped,
    }
    crate::initiative::InitiativeState {
        Defined => NotStarted,
        Running => Running,
        Paused => Stopped,
        Completed => Done,
        Aborted => NotNeeded as "aborted",
        Failed => Failed,
    }
    crate::initiative::InitiativeStageStatus {
        Pending => NotStarted,
        Running => Running,
        Succeeded => Done,
        NoChanges => NotNeeded as "no changes",
        Skipped => NotNeeded,
        Failed => Failed,
        MergedNeedsCompensation => NeedsYou as "merged, needs compensation",
    }
    crate::learning::LearningProposalStatus {
        DraftPrOpen => NeedsYou as "draft pull request open",
        Merged => Done as "merged",
        Dismissed => NotNeeded as "dismissed",
        EvaluatedEffective => Done as "effective",
        EvaluatedConfounded => NotNeeded as "confounded",
        Reverted => NotNeeded as "reverted",
    }
}

#[cfg(feature = "full")]
marks! {
    // It went out and had to come back.
    crate::cluster::DeploymentOutcome {
        Deployed => Done as "deployed",
        RolledBack => Failed as "rolled back",
        Failed => Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{CriterionVerdict, DecisionKind};
    use crate::workspaces::WorkStatus;

    /// A sign is solid only for a question and for a failure somebody must answer, so a solid sign
    /// always means the same.
    #[test]
    fn only_a_question_and_a_failure_ask() {
        let asks = Mark::ALL.into_iter().filter(|mark| mark.asks());
        assert_eq!(
            asks.collect::<Vec<_>>(),
            [Mark::FailedNeedsYou, Mark::NeedsYou]
        );
    }

    #[test]
    fn who_reads_changes_the_word_of_what_waits_and_no_other() {
        let words = |mark| Answerer::ALL.map(|answerer| answerer.word(mark));
        assert_eq!(
            words(Mark::NeedsYou),
            [
                "needs you",
                "waiting for an approver",
                "waiting for an answer"
            ]
        );
        for mark in Mark::ALL.into_iter().filter(|mark| *mark != Mark::NeedsYou) {
            assert_eq!(words(mark), [mark.word(); 3]);
        }
        assert_eq!(Answerer::of(Some(false)), Answerer::Approver);
        assert_eq!(Answerer::of(None), Answerer::Reader);
    }

    #[test]
    fn what_a_person_must_answer_comes_first() {
        let mut each = Mark::ALL;
        each.sort();
        assert_eq!(each, Mark::ALL);
        assert!(Mark::FailedNeedsYou < Mark::Failed);
        assert!(Mark::NeedsYou < Mark::Running);
    }

    #[test]
    fn only_a_forge_wait_needs_no_person() {
        for (kind, mark) in DecisionKind::MARKS {
            assert_eq!(mark.asks(), *kind != "PullRequest", "{kind}");
        }
        assert_eq!(DecisionKind::Failure.mark(), Mark::FailedNeedsYou);
        assert_eq!(DecisionKind::Gate.mark(), Mark::NeedsYou);
    }

    #[test]
    fn a_value_with_fields_has_its_mark() {
        let red = CriterionVerdict::Red { exit_code: 1 };
        assert_eq!(red.mark(), Mark::Failed);
        assert_eq!(CriterionVerdict::Green.mark(), Mark::Done);
    }

    #[test]
    fn a_state_says_the_word_of_its_mark_unless_it_has_its_own() {
        let red = CriterionVerdict::Red { exit_code: 1 };
        assert_eq!((red.word(), red.own_word()), ("failed", None));
        assert_eq!(CriterionVerdict::Green.word(), "passed");
        assert!(CriterionVerdict::WORDS.contains(&("Green", "passed")));
        let (waits, declined) = (WorkStatus::Requested, WorkStatus::Declined);
        assert_eq!(waits.word(), "needs you");
        assert_eq!(Answerer::Unknown.word_of(&waits), "waiting for an answer");
        assert_eq!(Answerer::Unknown.word_of(&declined), "declined");
    }
}
