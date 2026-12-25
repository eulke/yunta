//! What opens beside the thread, one thing at a time, and what was read for it.
//!
//! An [`Evidence`] says what is open and where its reader is in it. Its rows are painted from
//! [`Reads`], which keeps every answer and what it was read at: a plan is read again when one of
//! its proofs is judged, and a change when the run moves to another commit. What was there stays
//! on screen meanwhile.
//!
//! The keys move over [`Item`]s, the smallest things a person can point at: a line of a file, a
//! criterion, a risk, an event. An item carries the [`Mark`] a quote of it takes, so what a note
//! is about is what the painter showed and nothing worked out again from a row number.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::text::Line;
use serde_json::Value;
use yunta_domain::document::{Part, Passage, Receipt};
use yunta_domain::id::{DecisionId, Digest, RunId, TaskId, Timestamp};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::{
    DecisionGetParams, RunChangesParams, RunEventsParams, RunIdParams, RunPlanParams,
};
use yunta_protocol::thread::{RunChanges, RunPlan};
use yunta_protocol::views::{DecisionView, VerifyReport};
use yunta_render::run_window::{KeptNote, Quoted};

use super::laid::{Look, Stop};
use crate::run_calls::RunCall;

/// Events a first read of the record takes, and each one further back: a few screens of them, and
/// far under what a socket line carries.
const EVENTS_READ: u64 = 200;

/// A section of the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Events,
    Receipt,
    Usage,
    Steps,
    Details,
}

impl Section {
    pub(crate) const ALL: [Self; 5] = [
        Self::Events,
        Self::Receipt,
        Self::Usage,
        Self::Steps,
        Self::Details,
    ];

    pub(crate) const fn words(self) -> &'static str {
        match self {
            Self::Events => "Events",
            Self::Receipt => "Receipt",
            Self::Usage => "Usage",
            Self::Steps => "Steps",
            Self::Details => "Details",
        }
    }
}

/// What the evidence is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum About {
    Task {
        document: Digest,
        task: TaskId,
    },
    /// What a plan says besides its tasks: how it works, its choices, what it leaves out, its
    /// risks.
    RestOfPlan {
        document: Digest,
    },
    File {
        path: String,
    },
    /// What the reviewers of the run found.
    Findings,
    /// What the last answer to this decision asked for, and what came of it.
    RoundBefore {
        decision: DecisionId,
    },
    Record(Section),
}

/// Where an open evidence is asked to go, once what it shows is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Aim {
    pub(crate) part: Part,
    pub(crate) line: Option<u32>,
    pub(crate) removed: bool,
}

/// What is open beside the thread.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Evidence {
    pub(crate) about: About,
    /// The item with the keys, by its place in what is painted.
    pub(crate) on: usize,
    /// The other end of a range.
    pub(crate) from: Option<usize>,
    pub(crate) aim: Option<Aim>,
    /// The keys got to where it was asked to go.
    pub(crate) arrived: bool,
    /// The row on top. The painter keeps the item with the keys in view.
    pub(crate) top: usize,
    /// What a person opened of what rests folded, by the names the painter gives.
    pub(crate) unfolded: BTreeSet<String>,
    /// The events of this step, or of this kind, alone.
    pub(crate) step: Option<String>,
    pub(crate) kind: Option<String>,
}

impl Evidence {
    pub(crate) const fn new(about: About) -> Self {
        Self {
            about,
            on: 0,
            from: None,
            aim: None,
            arrived: false,
            top: 0,
            unfolded: BTreeSet::new(),
            step: None,
            kind: None,
        }
    }

    pub(crate) fn at(about: About, aim: Aim) -> Self {
        Self {
            aim: Some(aim),
            ..Self::new(about)
        }
    }

    /// The items between both ends of the range, or the one with the keys.
    pub(crate) fn range(&self) -> std::ops::RangeInclusive<usize> {
        let from = self.from.unwrap_or(self.on);
        from.min(self.on)..=from.max(self.on)
    }

    /// The parts of a decision that opening this shows.
    pub(crate) fn opens(&self) -> Vec<Part> {
        match &self.about {
            About::Task { task, .. } => vec![Part::Task { task: task.clone() }],
            About::RestOfPlan { .. } => {
                vec![Part::Plan, Part::Choices, Part::OutOfScope, Part::Risks]
            }
            About::File { path } => vec![Part::ChangedFile { path: path.clone() }],
            About::Findings => vec![Part::Findings],
            About::RoundBefore { .. } | About::Record(_) => Vec::new(),
        }
    }
}

/// What a quote of an item takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) part: Part,
    pub(crate) document: Option<Digest>,
    pub(crate) line: Option<u32>,
    pub(crate) removed: bool,
    pub(crate) words: String,
}

/// What Enter does on an item.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ItemAct {
    /// Opens or closes something that rests folded: the JSON of an event, a stretch of a file.
    Fold(String),
    EventsFurtherBack,
    /// Goes to the next step, or kind, the events can be filtered by.
    NextStep,
    NextKind,
    Verify,
    /// Reads again what could not be read.
    TryAgain,
    /// What the same row does in the thread.
    Press(Stop),
    /// Copies these words, and says that it copied `what`.
    Copy {
        what: &'static str,
        words: String,
    },
    SaveReceipt,
    /// Opens another evidence.
    Open(Box<Evidence>),
    /// Goes to an entry of the thread.
    Entry(String),
    CompareInHealth,
}

/// One thing of the evidence the keys can be on.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Item {
    pub(crate) rows: Vec<Line<'static>>,
    pub(crate) mark: Option<Mark>,
    pub(crate) does: Option<ItemAct>,
    /// Space between two things, which the keys go over.
    pub(crate) still: bool,
}

/// Everything the items of a [`Sheet`] are painted from, so that a frame that shows the same
/// paints nothing again.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Shown {
    pub(crate) about: About,
    pub(crate) aim: Option<Aim>,
    pub(crate) unfolded: BTreeSet<String>,
    pub(crate) step: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) look: Look,
    /// How many times the daemon said something.
    pub(crate) news: u64,
    /// The clock and what the agents said, where one of them is at work in it.
    pub(crate) live: Option<(Timestamp, u64)>,
    pub(crate) notes: Vec<KeptNote>,
    pub(crate) quotes_as: Option<&'static str>,
    pub(crate) has_graph: bool,
    pub(crate) prices: Option<bool>,
}

/// The evidence as it was last painted.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sheet {
    pub(crate) of: Option<Shown>,
    pub(crate) items: std::sync::Arc<Vec<Item>>,
    pub(crate) height: usize,
}

impl Sheet {
    /// The next item the keys can be on from `from`, `by` of them away or as near as there is.
    pub(crate) fn step(&self, from: usize, by: isize) -> usize {
        let mut at = from;
        for _ in 0..by.unsigned_abs() {
            let next = if by < 0 {
                let before = self.items.get(..at).unwrap_or(&[]);
                before.iter().rposition(|item| !item.still)
            } else {
                let after = self.items.iter().skip(at + 1);
                after
                    .map(|item| !item.still)
                    .position(|rests| rests)
                    .map(|by| at + 1 + by)
            };
            let Some(next) = next else {
                break;
            };
            at = next;
        }
        at
    }

    pub(crate) fn first(&self) -> usize {
        self.items.iter().position(|item| !item.still).unwrap_or(0)
    }

    pub(crate) fn last(&self) -> usize {
        self.items.iter().rposition(|item| !item.still).unwrap_or(0)
    }

    /// What the items of `range` say as one quote. A range over two places takes the place of its
    /// first item alone.
    pub(crate) fn quoted(&self, range: std::ops::RangeInclusive<usize>) -> Option<Quoted> {
        let items = self.items.get(range)?;
        let marks: Vec<&Mark> = items.iter().filter_map(|item| item.mark.as_ref()).collect();
        let first = *marks.first()?;
        let same: Vec<&&Mark> = (marks.iter())
            .filter(|mark| {
                mark.part == first.part
                    && mark.removed == first.removed
                    && mark.line.is_some() == first.line.is_some()
            })
            .collect();
        let lines = same.iter().filter_map(|mark| mark.line);
        let passage = (lines.clone().min().zip(lines.max()))
            .and_then(|(start, end)| Passage::new(start, end).ok());
        let words = if passage.is_some() {
            let words: Vec<&str> = same.iter().map(|mark| mark.words.as_str()).collect();
            words.join("\n")
        } else {
            first.words.clone()
        };
        Some(Quoted {
            part: first.part.clone(),
            passage,
            document: first.document.clone(),
            removed: first.removed,
            words,
        })
    }

    /// The first item at `aim`.
    pub(crate) fn find(&self, aim: &Aim) -> Option<usize> {
        self.items.iter().position(|item| {
            item.mark.as_ref().is_some_and(|mark| {
                mark.part == aim.part
                    && (aim.line.is_none()
                        || (mark.line == aim.line && mark.removed == aim.removed))
            })
        })
    }
}

/// Something read for the evidence, and what it was read at.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Held<T> {
    pub(crate) here: Option<T>,
    /// Why the last read brought nothing.
    pub(crate) problem: Option<ProtocolError>,
    /// What names the state of the run it is of. Another one makes it old.
    at: String,
    asked: bool,
}

impl<T> Default for Held<T> {
    fn default() -> Self {
        Self {
            here: None,
            problem: None,
            at: String::new(),
            asked: false,
        }
    }
}

impl<T> Held<T> {
    /// Whether to read it now, at `at`. A read that failed is tried again when the run moves, or
    /// when somebody opens it again.
    fn ask(&mut self, at: &str) -> bool {
        let known = self.at == at && (self.here.is_some() || self.problem.is_some());
        if self.asked || known {
            return false;
        }
        self.at = at.to_string();
        self.asked = true;
        true
    }

    pub(crate) fn take(&mut self, answer: Result<T, ProtocolError>) {
        self.asked = false;
        match answer {
            Ok(here) => {
                self.here = Some(here);
                self.problem = None;
            }
            Err(error) => self.problem = Some(error),
        }
    }

    pub(crate) const fn is_reading(&self) -> bool {
        self.asked
    }

    /// The answer on its way never comes.
    fn forget_the_read(&mut self) {
        self.asked = false;
        self.problem = None;
    }
}

/// An event as the record shows it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Recorded {
    pub(crate) seq: u64,
    pub(crate) at: i64,
    pub(crate) actor: String,
    pub(crate) kind: String,
    /// The step, the decision and the session it names.
    pub(crate) node: Option<String>,
    pub(crate) decision: Option<String>,
    pub(crate) session: Option<String>,
    pub(crate) visit: Option<u64>,
    /// Its kind, with what tells one from another of the same kind.
    pub(crate) title: String,
    pub(crate) json: String,
}

impl Recorded {
    /// The event is shown as the daemon sent it, so a kind this terminal does not know shows too.
    fn of(event: &Value) -> Option<Self> {
        let body = event.get("body")?;
        let word = |name: &str| body.get(name).and_then(Value::as_str).map(str::to_string);
        let kind = word("kind")?;
        let visit = body.get("visit").and_then(Value::as_u64);
        let more = match kind.as_str() {
            "decision_resolved" => word("option"),
            "run_finished" => word("outcome"),
            "node_routed" => word("from")
                .zip(word("to"))
                .map(|(from, to)| format!("{from} → {to}")),
            _ => visit
                .filter(|visit| *visit > 1)
                .map(|visit| format!("visit {visit}")),
        };
        Some(Self {
            seq: event.get("seq")?.as_u64()?,
            at: event.get("at")?.as_i64()?,
            actor: (event.pointer("/actor/id").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string(),
            node: word("node"),
            decision: word("decision"),
            session: word("session"),
            visit,
            title: match more {
                Some(more) => format!("{kind} {more}"),
                None => kind.clone(),
            },
            kind,
            json: serde_json::to_string_pretty(event).unwrap_or_default(),
        })
    }
}

/// The events of the run that were read, the oldest first.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Events {
    pub(crate) held: Vec<Recorded>,
    asked: bool,
    /// The last event the read on its way was asked up to.
    asked_to: u64,
    /// Every event up to this one was read, those the daemon does not have included.
    through: u64,
    pub(crate) problem: Option<ProtocolError>,
}

impl Events {
    fn first(&self) -> Option<u64> {
        self.held.first().map(|event| event.seq)
    }

    fn last(&self) -> Option<u64> {
        self.held.last().map(|event| event.seq)
    }

    pub(crate) fn goes_further_back(&self) -> bool {
        self.first().is_some_and(|seq| seq > 1)
    }

    pub(crate) const fn is_reading(&self) -> bool {
        self.asked
    }

    pub(crate) fn take(&mut self, answer: Result<Vec<Value>, ProtocolError>) {
        self.asked = false;
        match answer {
            Ok(events) => {
                self.problem = None;
                // An answer that brings nothing is still an answer: asking again would bring
                // the same.
                self.through = self.through.max(self.asked_to);
                let mut read: Vec<Recorded> = events.iter().filter_map(Recorded::of).collect();
                let held: BTreeSet<u64> = self.held.iter().map(|event| event.seq).collect();
                read.retain(|event| !held.contains(&event.seq));
                self.held.append(&mut read);
                self.held.sort_by_key(|event| event.seq);
            }
            Err(error) => self.problem = Some(error),
        }
    }
}

/// Everything read for the evidence of a run.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reads {
    /// Each plan by its digest, read at how its proofs stand.
    pub(crate) plans: BTreeMap<Digest, Held<RunPlan>>,
    /// The lines of each file, read at the commit of the run.
    pub(crate) files: BTreeMap<String, Held<RunChanges>>,
    pub(crate) rounds: BTreeMap<DecisionId, Held<DecisionView>>,
    pub(crate) receipt: Held<Receipt>,
    /// Whether the receipt says what the history of the run says.
    pub(crate) check: Held<VerifyReport>,
    pub(crate) events: Events,
}

impl Reads {
    pub(crate) fn plan(&self, document: &Digest) -> Option<&RunPlan> {
        self.plans.get(document)?.here.as_ref()
    }

    /// Asks for the plan `document` unless it is here as `proofs` stand, or on its way.
    pub(crate) fn ask_plan(
        &mut self,
        run: &RunId,
        document: &Digest,
        proofs: &str,
    ) -> Option<RunCall> {
        let held = self.plans.entry(document.clone()).or_default();
        held.ask(proofs).then(|| {
            RunCall::Plan(RunPlanParams {
                run_id: run.clone(),
                document: document.clone(),
            })
        })
    }

    /// Asks for what `path` changed, for the run at `head`.
    pub(crate) fn ask_file(&mut self, run: &RunId, path: &str, head: &str) -> Option<RunCall> {
        let held = self.files.entry(path.to_string()).or_default();
        held.ask(head).then(|| {
            RunCall::Changes(RunChangesParams {
                run_id: run.clone(),
                path: Some(path.to_string()),
            })
        })
    }

    pub(crate) fn ask_round(&mut self, run: &RunId, decision: &DecisionId) -> Option<RunCall> {
        let held = self.rounds.entry(decision.clone()).or_default();
        // A round that is over stays as it was.
        held.ask("once").then(|| {
            RunCall::Round(DecisionGetParams {
                run_id: run.clone(),
                decision_id: decision.clone(),
                text: None,
                notes: Vec::new(),
            })
        })
    }

    /// Asks for the receipt of the run once it has one.
    pub(crate) fn ask_receipt(&mut self, run: &RunId, receipt: &Digest) -> Option<RunCall> {
        self.receipt.ask(receipt.as_str()).then(|| {
            RunCall::Receipt(RunIdParams {
                run_id: run.clone(),
            })
        })
    }

    /// Asks to compare the receipt with the history of the run, as often as a person wants it.
    pub(crate) fn ask_to_verify(&mut self, run: &RunId) -> Option<RunCall> {
        if self.check.asked {
            return None;
        }
        self.check = Held {
            asked: true,
            ..Held::default()
        };
        Some(RunCall::Verify(RunIdParams {
            run_id: run.clone(),
        }))
    }

    /// Asks for the events up to `last`, the ones a first read takes or the ones after them.
    pub(crate) fn ask_newer_events(&mut self, run: &RunId, last: u64) -> Option<RunCall> {
        let held = self.events.last();
        let stuck = self.events.asked || self.events.problem.is_some();
        if stuck || self.events.through >= last {
            return None;
        }
        self.events.asked = true;
        self.events.asked_to = last;
        let after = held.unwrap_or(last.saturating_sub(EVENTS_READ));
        Some(events_after(run, after, None))
    }

    pub(crate) fn ask_older_events(&mut self, run: &RunId) -> Option<RunCall> {
        let first = self.events.first().filter(|seq| *seq > 1)?;
        if self.events.asked {
            return None;
        }
        self.events.asked = true;
        let after = (first - 1).saturating_sub(EVENTS_READ);
        Some(events_after(run, after, Some(first - 1 - after)))
    }

    /// Somebody opens it again, which is worth another try of what failed.
    pub(crate) fn try_again(&mut self) {
        self.plans.values_mut().for_each(|held| held.problem = None);
        self.files.values_mut().for_each(|held| held.problem = None);
        self.rounds
            .values_mut()
            .for_each(|held| held.problem = None);
        self.receipt.problem = None;
        self.events.problem = None;
    }

    /// What was on its way never comes, and what failed is worth another try.
    pub(crate) fn forget_what_was_asked(&mut self) {
        self.plans.values_mut().for_each(Held::forget_the_read);
        self.files.values_mut().for_each(Held::forget_the_read);
        self.rounds.values_mut().for_each(Held::forget_the_read);
        self.receipt.forget_the_read();
        self.check.forget_the_read();
        self.events.asked = false;
        self.events.problem = None;
    }
}

fn events_after(run: &RunId, after: u64, limit: Option<u64>) -> RunCall {
    RunCall::Events(RunEventsParams {
        run_id: run.clone(),
        cursor: (after > 0).then(|| after.to_string()),
        limit: limit.and_then(|limit| usize::try_from(limit).ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run can stand past the last event the daemon gives, and the record asks for more only
    /// when the run moves again.
    #[test]
    fn an_answer_without_events_is_not_asked_for_again() {
        let run = RunId::parse("01J00000000000000000000001").expect("a run id");
        let mut reads = Reads::default();
        assert!(reads.ask_newer_events(&run, 9).is_some());
        assert!(
            reads.ask_newer_events(&run, 9).is_none(),
            "one is on its way"
        );
        reads.events.take(Ok(Vec::new()));
        assert!(
            reads.ask_newer_events(&run, 9).is_none(),
            "there is no more"
        );
        assert!(
            reads.ask_newer_events(&run, 10).is_some(),
            "the run moved on"
        );
    }
}
