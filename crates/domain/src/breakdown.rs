//! What a total is made of, and how a count reads.
//!
//! A screen says a total and writes only its exceptions beside it: `7 tools · ✕ 1 failed`. Whoever
//! asks gets every part. The parts come from the states of the things counted, so a part has the
//! same sign and the same word as one of them alone.
//!
//! The total is worked out from the parts and never kept beside them, so one that does not add up
//! cannot be written.

use std::collections::BTreeMap;

use crate::grant::grouped;
use crate::mark::{Answerer, Mark, Marked};

/// The parts of a total, in the order of [`Mark`]. What was not needed is no part of a total, so
/// whoever counts leaves it out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Breakdown {
    parts: Vec<BreakdownPart>,
}

/// How many of the things counted stand the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakdownPart {
    pub mark: Mark,
    pub count: u32,
    /// The one that all of them have, else one that is true of any with that mark.
    pub word: &'static str,
}

impl Breakdown {
    /// Counts one thing for each state, for a reader who can answer what waits. What failed is one
    /// part, which asks when any of it does: two parts with the same word and almost the same sign
    /// would read as a mistake.
    pub fn of<S: Marked>(states: impl IntoIterator<Item = S>) -> Self {
        Self::read_by(|_| Answerer::Reader, states)
    }

    /// The same count where `answerer` says who must answer what each of them waits for.
    pub fn read_by<S: Marked>(
        answerer: impl Fn(&S) -> Answerer,
        states: impl IntoIterator<Item = S>,
    ) -> Self {
        let mut parts: BTreeMap<Mark, BreakdownPart> = BTreeMap::new();
        for state in states {
            let (mark, word) = (state.mark(), answerer(&state).word_of(&state));
            let first = BreakdownPart {
                mark,
                count: 0,
                word,
            };
            let part = parts.entry(mark).or_insert(first);
            part.count = part.count.saturating_add(1);
            if part.word != word {
                // True of all of them, whoever must answer each.
                part.word = Answerer::Unknown.word(mark);
            }
        }
        if let Some(asks) = parts.get(&Mark::FailedNeedsYou).copied() {
            let nobody_asked = parts.remove(&Mark::Failed).map_or(0, |part| part.count);
            let failed = BreakdownPart {
                count: asks.count.saturating_add(nobody_asked),
                word: Mark::FailedNeedsYou.word(),
                ..asks
            };
            parts.insert(Mark::FailedNeedsYou, failed);
        }
        Self {
            parts: parts.into_values().collect(),
        }
    }

    #[must_use]
    pub fn total(&self) -> u32 {
        self.parts
            .iter()
            .fold(0, |sum, part| sum.saturating_add(part.count))
    }

    #[must_use]
    pub fn done(&self) -> u32 {
        self.of_part(|mark| mark == Mark::Done)
    }

    #[must_use]
    pub fn failed(&self) -> u32 {
        self.of_part(|mark| matches!(mark, Mark::FailedNeedsYou | Mark::Failed))
    }

    fn of_part(&self, is_it: fn(Mark) -> bool) -> u32 {
        let part = self.parts.iter().find(|part| is_it(part.mark));
        part.map_or(0, |part| part.count)
    }

    #[must_use]
    pub fn parts(&self) -> &[BreakdownPart] {
        &self.parts
    }

    /// The parts a screen writes beside the total: what failed, what needs a person and what
    /// stopped. The rest says nothing that the total does not.
    pub fn exceptions(&self) -> impl Iterator<Item = &BreakdownPart> {
        self.parts.iter().filter(|part| {
            matches!(
                part.mark,
                Mark::FailedNeedsYou | Mark::Failed | Mark::NeedsYou | Mark::Stopped
            )
        })
    }

    /// A total that fills up, for who reads words and sees no sign: `2 of 3 tasks done, 1 failed`.
    /// Without its noun, one and many, where the title beside it has it: `2 of 3 done`.
    #[must_use]
    pub fn done_says(&self, noun: Option<(&str, &str)>) -> String {
        let total = self.total();
        let total = match noun {
            Some((one, many)) => counted(total as usize, one, many),
            None => grouped(u64::from(total)),
        };
        let done = format!("{} of {total} done", grouped(u64::from(self.done())));
        let beside = self.exceptions().map(BreakdownPart::said);
        std::iter::once(done)
            .chain(beside)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A total that stays open, for the same reader: `7 tools · 1 failed`.
    #[must_use]
    pub fn total_says(&self, (one, many): (&str, &str)) -> String {
        let total = counted(self.total() as usize, one, many);
        let beside = self.exceptions().map(BreakdownPart::said);
        std::iter::once(total)
            .chain(beside)
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

impl BreakdownPart {
    /// `3 failed`, `1 needs you`, `2 need you`.
    #[must_use]
    pub fn said(&self) -> String {
        let needs_you = Mark::NeedsYou.word();
        let word = match self.count {
            2.. if self.word == needs_you => "need you",
            _ => self.word,
        };
        format!("{} {word}", grouped(u64::from(self.count)))
    }
}

/// `1 file`, `1,200 files`. Every count a person reads goes through here, so none says `1 files`.
#[must_use]
pub fn counted(count: usize, one: &str, many: &str) -> String {
    let noun = if count == 1 { one } else { many };
    format!("{} {noun}", grouped(count as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::DecisionKind;
    use crate::merge_queue::MergeQueueItemState;

    fn part(mark: Mark, count: u32) -> BreakdownPart {
        let word = mark.word();
        BreakdownPart { mark, count, word }
    }

    #[test]
    fn the_parts_add_up_to_the_total_in_the_order_of_the_marks() {
        let tasks = Breakdown::of([Mark::Done, Mark::Failed, Mark::Running, Mark::Done]);
        assert_eq!(tasks.total(), 4);
        assert_eq!(tasks.done(), 2);
        assert_eq!(
            tasks.parts(),
            [
                part(Mark::Failed, 1),
                part(Mark::Running, 1),
                part(Mark::Done, 2)
            ]
        );
    }

    #[test]
    fn a_total_that_fills_up_reads_as_a_sentence() {
        let noun = Some(("task", "tasks"));
        let tasks = Breakdown::of([Mark::Done, Mark::FailedNeedsYou, Mark::Done]);
        assert_eq!(tasks.done_says(noun), "2 of 3 tasks done, 1 failed");
        assert_eq!(tasks.done_says(None), "2 of 3 done, 1 failed");
        let asks = [Mark::NeedsYou, Mark::Stopped, Mark::NeedsYou, Mark::Done];
        assert_eq!(
            Breakdown::of(asks).done_says(None),
            "1 of 4 done, 2 need you, 1 stopped"
        );
        let asks = [Mark::NeedsYou, Mark::NotStarted];
        assert_eq!(
            Breakdown::of(asks).done_says(noun),
            "0 of 2 tasks done, 1 needs you"
        );
        assert_eq!(
            Breakdown::of([Mark::Running]).done_says(noun),
            "0 of 1 task done"
        );
        let many = std::iter::repeat_n(Mark::Done, 1200);
        assert_eq!(Breakdown::of(many).done_says(None), "1,200 of 1,200 done");
    }

    #[test]
    fn a_total_that_stays_open_says_only_its_exceptions() {
        let tools = [Mark::Done, Mark::Failed, Mark::Running, Mark::Done];
        assert_eq!(
            Breakdown::of(tools).total_says(("tool", "tools")),
            "4 tools · 1 failed"
        );
        let one = Breakdown::of([Mark::Done]);
        assert_eq!(one.total_says(("tool", "tools")), "1 tool");
    }

    #[test]
    fn a_part_says_the_word_that_all_of_it_has() {
        let queue = [
            MergeQueueItemState::Syncing,
            MergeQueueItemState::Merged,
            MergeQueueItemState::Repairing,
            MergeQueueItemState::AwaitingReapproval,
            MergeQueueItemState::AwaitingReapproval,
        ];
        let queue = Breakdown::of(queue);
        let said: Vec<_> = queue.parts().iter().map(BreakdownPart::said).collect();
        assert_eq!(said, ["2 waiting for an approver", "2 running", "1 merged"]);
        let answerer = |asked: &DecisionKind| match asked {
            DecisionKind::Questions => Answerer::Reader,
            _ => Answerer::Approver,
        };
        let asked = [DecisionKind::Questions, DecisionKind::Reopen];
        let asked = Breakdown::read_by(answerer, asked);
        assert_eq!(
            asked.done_says(None),
            "0 of 2 done, 2 waiting for an answer"
        );
    }

    #[test]
    fn what_failed_is_one_part_that_asks_when_any_of_it_does() {
        let cases = [Mark::Failed, Mark::FailedNeedsYou, Mark::Failed];
        assert_eq!(
            Breakdown::of(cases).parts(),
            [part(Mark::FailedNeedsYou, 3)]
        );
        assert_eq!(
            Breakdown::of([Mark::Failed, Mark::Failed]).parts(),
            [part(Mark::Failed, 2)]
        );
    }

    #[test]
    fn only_the_exceptions_go_beside_a_total() {
        let each = Breakdown::of(Mark::ALL);
        let beside: Vec<_> = each.exceptions().copied().collect();
        assert_eq!(
            beside,
            [
                part(Mark::FailedNeedsYou, 2),
                part(Mark::NeedsYou, 1),
                part(Mark::Stopped, 1)
            ]
        );
        assert_eq!(Breakdown::of([Mark::Done]).exceptions().count(), 0);
    }

    #[test]
    fn nothing_counted_has_no_parts() {
        let none = Breakdown::of::<Mark>([]);
        assert_eq!((none.total(), none.done()), (0, 0));
        assert!(none.parts().is_empty());
    }

    #[test]
    fn a_count_reads_right_for_one_and_for_thousands() {
        assert_eq!(counted(0, "file", "files"), "0 files");
        assert_eq!(counted(1, "file", "files"), "1 file");
        assert_eq!(counted(1200, "file", "files"), "1,200 files");
        assert_eq!(counted(2, "criterion", "criteria"), "2 criteria");
    }
}
