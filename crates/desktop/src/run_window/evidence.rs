//! What lies beside the thread of a run, and the documents it is painted from.
//!
//! [`Evidence`] names one thing, by what does not change while the run moves: the digest of a plan,
//! the path of a file, the id of a finding. [`Shelf`] keeps what was read for it. A plan never
//! changes under its digest. A file does with every commit, so its [`Paper`] is read again when the
//! run's head moves, and the one on screen stays until the other arrives.

use std::collections::BTreeMap;
use std::sync::Arc;

use yunta_domain::document::{Part, Passage, Receipt};
use yunta_domain::event::Event;
use yunta_domain::id::{DecisionId, Digest, TaskId};
use yunta_domain::plan::card::PlanCard;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::side_chat::ReferenceTarget;
use yunta_protocol::thread::{RunChanges, RunPlan, ThreadEntry, ThreadEntryBody};
use yunta_protocol::views::{DecisionView, FindingView, Page, RunView};

use super::plan::plans;
use super::RunScreen;

/// The events of the record come this many at a time: more than a screen shows, and little to
/// carry.
const EVENTS_PAGE: u64 = 200;

/// The sections of the record, in the order its tabs show them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordSection {
    Events,
    Receipt,
    Usage,
    Steps,
    Details,
}

impl RecordSection {
    pub const ALL: [Self; 5] = [
        Self::Events,
        Self::Receipt,
        Self::Usage,
        Self::Steps,
        Self::Details,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Events => "Events",
            Self::Receipt => "Receipt",
            Self::Usage => "Usage",
            Self::Steps => "Steps",
            Self::Details => "Details",
        }
    }

    /// The section whose tab comes after this one, or before it.
    #[must_use]
    pub fn beside(self, forward: bool) -> Option<Self> {
        let at = Self::ALL.iter().position(|section| *section == self)?;
        let next = if forward { at + 1 } else { at.checked_sub(1)? };
        Self::ALL.get(next).copied()
    }
}

/// What a plan says that is of no step alone, and more than its card has room for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanPage {
    Proofs,
    Touches,
    Cost,
    Sources,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    Step {
        document: Digest,
        step: TaskId,
    },
    Plan {
        document: Digest,
        page: PlanPage,
    },
    File {
        path: String,
    },
    Finding {
        id: String,
    },
    /// What was answered the round before, and what came of it.
    RoundBefore {
        decision: DecisionId,
    },
    Record(RecordSection),
}

/// A place of the evidence a person points at, to quote it or to ask about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointed {
    pub part: Part,
    pub passage: Option<Passage>,
    /// The line is one the run took out, numbered as the base has it.
    pub removed: bool,
}

impl Evidence {
    /// What a citation of the side chat opens. `None` for a row of the thread, which is no
    /// evidence: the thread goes there.
    #[must_use]
    pub fn of_reference(to: &ReferenceTarget) -> Option<(Self, Option<Pointed>)> {
        let whole = |evidence| Some((evidence, None));
        match to {
            ReferenceTarget::Entry { .. } | ReferenceTarget::Choice { .. } => None,
            ReferenceTarget::Task { document, task } => whole(Self::Step {
                document: document.clone(),
                step: task.clone(),
            }),
            ReferenceTarget::File { path } => whole(Self::File { path: path.clone() }),
            ReferenceTarget::Line {
                path,
                line,
                removed,
            } => {
                let line = u32::try_from(*line).unwrap_or(u32::MAX);
                Some((
                    Self::File { path: path.clone() },
                    Some(Pointed {
                        part: Part::ChangedFile { path: path.clone() },
                        passage: Some(Passage {
                            start: line,
                            end: line,
                        }),
                        removed: *removed,
                    }),
                ))
            }
            ReferenceTarget::Finding { id } => whole(Self::Finding { id: id.clone() }),
            ReferenceTarget::Record => whole(Self::Record(RecordSection::Events)),
        }
    }

    /// What `place` of `decision`, which is about the plan `of`, is by the names
    /// `decision.mark_opened` takes. `None` for what the thread itself shows, as a part of a
    /// plan's card.
    pub(crate) fn of_place(
        decision: &DecisionId,
        of: Option<&Digest>,
        place: &str,
    ) -> Option<Self> {
        if let Some(path) = place.strip_prefix("file:") {
            return Some(Self::File {
                path: path.to_string(),
            });
        }
        if let Some(step) = place.strip_prefix("step:") {
            return Some(Self::Step {
                document: of?.clone(),
                step: TaskId::parse(step).ok()?,
            });
        }
        if let Some(id) = place.strip_prefix("finding:") {
            return Some(Self::Finding { id: id.to_string() });
        }
        (place == "round").then(|| Self::RoundBefore {
            decision: decision.clone(),
        })
    }

    /// The plan it shows.
    pub(crate) const fn document(&self) -> Option<&Digest> {
        match self {
            Self::Step { document, .. } | Self::Plan { document, .. } => Some(document),
            Self::File { .. }
            | Self::Finding { .. }
            | Self::RoundBefore { .. }
            | Self::Record(_) => None,
        }
    }

    /// The part it opens, which a decision that shows it notes as opened.
    pub(super) fn part(&self) -> Option<Part> {
        match self {
            Self::Step { step, .. } => Some(Part::Step { step: step.clone() }),
            Self::File { path } => Some(Part::ChangedFile { path: path.clone() }),
            Self::Finding { .. } => Some(Part::Findings),
            Self::Plan { .. } | Self::RoundBefore { .. } | Self::Record(_) => None,
        }
    }

    pub(crate) fn finding_in<'a>(
        &self,
        entries: &'a [ThreadEntry],
        run: Option<&'a RunView>,
    ) -> Option<&'a FindingView> {
        let Self::Finding { id } = self else {
            return None;
        };
        let rows = (entries.iter().rev()).flat_map(|entry| entry.with_inside().rev());
        let of_steps = rows.filter_map(|row| match &row.body {
            ThreadEntryBody::Step { findings, .. } => Some(findings),
            _ => None,
        });
        let of_run = run.map(|run| &run.findings);
        (of_steps.chain(of_run).flatten()).find(|finding| finding.id.as_str() == id)
    }
}

/// A document the daemon holds, as this screen has it.
#[derive(Debug, Clone)]
pub struct Paper<T, V = String> {
    pub here: Option<Arc<T>>,
    pub unread: Option<ProtocolError>,
    /// The version last asked for: the commit of a file, the card of a plan.
    asked: Option<V>,
    on_its_way: bool,
}

impl<T, V> Default for Paper<T, V> {
    fn default() -> Self {
        Self {
            here: None,
            unread: None,
            asked: None,
            on_its_way: false,
        }
    }
}

impl<T, V: PartialEq> Paper<T, V> {
    /// Whether to read `version` now: once each, and one at a time.
    fn asks(&mut self, version: V) -> bool {
        if self.on_its_way || self.asked.as_ref() == Some(&version) {
            return false;
        }
        self.asked = Some(version);
        self.on_its_way = true;
        true
    }

    pub(crate) fn arrived(&mut self, answer: Result<T, ProtocolError>) {
        self.on_its_way = false;
        match answer {
            Ok(document) => {
                self.here = Some(Arc::new(document));
                self.unread = None;
            }
            Err(error) => self.unread = Some(error),
        }
    }

    fn retry(&mut self) {
        if self.unread.is_some() {
            self.asked = None;
        }
    }
}

/// The events of a run, a stretch of its log without holes.
#[derive(Debug, Clone, Default)]
pub struct Events {
    pub held: Arc<Vec<Event>>,
    pub unread: Option<ProtocolError>,
    on_their_way: bool,
    /// The revision last asked for, so an answer that brings nothing asks for nothing more.
    asked_through: u64,
}

impl Events {
    fn first(&self) -> Option<u64> {
        self.held.first().map(|event| event.seq.get())
    }

    fn last(&self) -> Option<u64> {
        self.held.last().map(|event| event.seq.get())
    }

    /// Whether the log has events before the first one held.
    #[must_use]
    pub fn goes_further_back(&self) -> bool {
        self.first().is_some_and(|first| first > 1)
    }

    /// The events since the last one held, or the last ones of the log.
    fn latest(&mut self, revision: u64) -> Option<EvidenceRead> {
        let after = (self.last()).unwrap_or_else(|| revision.saturating_sub(EVENTS_PAGE));
        if self.on_their_way || after >= revision || self.asked_through >= revision {
            return None;
        }
        self.on_their_way = true;
        self.asked_through = revision;
        Some(EvidenceRead::Events { after, limit: None })
    }

    pub(crate) fn earlier(&mut self) -> Option<EvidenceRead> {
        let before = self.first()?.saturating_sub(1);
        if self.on_their_way || before == 0 {
            return None;
        }
        self.on_their_way = true;
        let limit = before.min(EVENTS_PAGE);
        Some(EvidenceRead::Events {
            after: before - limit,
            limit: usize::try_from(limit).ok(),
        })
    }

    pub(crate) fn arrived(&mut self, answer: Result<Page<Event>, ProtocolError>) {
        self.on_their_way = false;
        let page = match answer {
            Ok(page) => page.items,
            Err(error) => {
                self.unread = Some(error);
                return;
            }
        };
        self.unread = None;
        let mut held: Vec<Event> = self.held.to_vec();
        let before = (page.last().map(|event| event.seq)).zip(held.first().map(|event| event.seq));
        if before.is_some_and(|(last, first)| last < first) {
            held.splice(0..0, page);
        } else {
            let last = held.last().map(|event| event.seq);
            held.extend(page.into_iter().filter(|event| Some(event.seq) > last));
        }
        self.held = Arc::new(held);
    }
}

/// What moves together with what the daemon says beside the card of a plan: as steps end, their
/// proofs are judged over another commit.
#[derive(Debug, Clone, PartialEq)]
pub struct WithItsCard {
    head: String,
    card: Option<PlanCard>,
}

#[derive(Debug, Clone, Default)]
pub struct Shelf {
    pub plans: BTreeMap<Digest, Paper<RunPlan, WithItsCard>>,
    pub files: BTreeMap<String, Paper<RunChanges>>,
    pub decisions: BTreeMap<DecisionId, Paper<DecisionView>>,
    pub events: Events,
    pub receipt: Paper<Receipt>,
}

impl Shelf {
    pub(crate) fn retry(&mut self) {
        self.plans.values_mut().for_each(Paper::retry);
        self.files.values_mut().for_each(Paper::retry);
        self.decisions.values_mut().for_each(Paper::retry);
        self.receipt.retry();
        if self.events.unread.take().is_some() {
            self.events.asked_through = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EvidenceRead {
    /// `run.plan`.
    Plan(Digest),
    /// `run.changes`, with the lines of one file.
    File(String),
    /// `decision.get`, for the round before the one it asks about.
    Decision(DecisionId),
    /// `run.events` after a place of the log.
    Events { after: u64, limit: Option<usize> },
    /// `run.receipt`.
    Receipt,
}

impl RunScreen {
    /// What the evidence on show lacks, or has of an earlier commit.
    pub(super) fn evidence_to_read(&mut self) -> Option<EvidenceRead> {
        let run = self.window.run()?;
        if self.link != yunta_render::run_window::Link::Online {
            return None;
        }
        let shelf = &mut self.shelf;
        let entries = (self.window.thread()).map_or(&[][..], |thread| thread.entries.as_slice());
        match self.evidence.as_ref()? {
            Evidence::Step { document, .. } | Evidence::Plan { document, .. } => {
                let paper = shelf.plans.entry(document.clone()).or_default();
                let of_document = plans(entries).rfind(|plan| plan.document == document);
                let now = WithItsCard {
                    head: run.head_commit.clone(),
                    card: of_document.map(|plan| plan.card.clone()),
                };
                (paper.asks(now)).then(|| EvidenceRead::Plan(document.clone()))
            }
            Evidence::File { path } => {
                let paper = shelf.files.entry(path.clone()).or_default();
                (paper.asks(run.head_commit.clone())).then(|| EvidenceRead::File(path.clone()))
            }
            Evidence::RoundBefore { decision } => {
                let paper = shelf.decisions.entry(decision.clone()).or_default();
                (paper.asks(String::new())).then(|| EvidenceRead::Decision(decision.clone()))
            }
            Evidence::Record(RecordSection::Events | RecordSection::Steps) => {
                shelf.events.latest(run.revision)
            }
            Evidence::Record(RecordSection::Receipt) => {
                let digest = run.receipt.as_ref().map(ToString::to_string);
                (digest.is_some_and(|digest| shelf.receipt.asks(digest)))
                    .then_some(EvidenceRead::Receipt)
            }
            Evidence::Finding { .. } | Evidence::Record(_) => None,
        }
    }

    pub(crate) fn earlier_events(&mut self) -> Option<EvidenceRead> {
        self.shelf.events.earlier()
    }
}
