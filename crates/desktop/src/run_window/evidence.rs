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
use yunta_protocol::error::ProtocolError;
use yunta_protocol::side_chat::ReferenceTarget;
use yunta_protocol::thread::{
    PlanStanding, RunChanges, RunPlan, ThreadEntry, ThreadEntryBody, ThreadTask,
};
use yunta_protocol::views::{DecisionView, FindingView, Page, RunView};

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

/// One thing that lies beside the thread, or over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    Task {
        document: Digest,
        task: TaskId,
    },
    Choice {
        document: Digest,
        choice: TaskId,
    },
    /// What the card of the plan leaves out: how it works, its risks, what it does not do.
    Plan {
        document: Digest,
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
            ReferenceTarget::Entry { .. } => None,
            ReferenceTarget::Task { document, task } => whole(Self::Task {
                document: document.clone(),
                task: task.clone(),
            }),
            ReferenceTarget::Choice { document, choice } => whole(Self::Choice {
                document: document.clone(),
                choice: choice.clone(),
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

    /// What `place` of `decision` is, by the names `decision.mark_opened` takes. `None` for what
    /// the thread itself shows.
    pub(crate) fn of_place(
        decision: &DecisionId,
        place: &str,
        entries: &[ThreadEntry],
    ) -> Option<Self> {
        let document = || {
            entries.iter().rev().find_map(|entry| match &entry.body {
                ThreadEntryBody::Plan {
                    decision: Some(at),
                    document,
                    ..
                } if at == decision => Some(document.clone()),
                _ => None,
            })
        };
        if let Some(path) = place.strip_prefix("file:") {
            return Some(Self::File {
                path: path.to_string(),
            });
        }
        if let Some(task) = place.strip_prefix("task:") {
            return Some(Self::Task {
                document: document()?,
                task: TaskId::parse(task).ok()?,
            });
        }
        if let Some(id) = place.strip_prefix("finding:") {
            return Some(Self::Finding { id: id.to_string() });
        }
        match place {
            "out_of_scope" | "risks" => Some(Self::Plan {
                document: document()?,
            }),
            "round" => Some(Self::RoundBefore {
                decision: decision.clone(),
            }),
            _ => None,
        }
    }

    /// The parts it opens, which a decision that shows them notes as opened.
    pub(super) fn parts(&self) -> Vec<Part> {
        match self {
            Self::Task { task, .. } => vec![Part::Task { task: task.clone() }],
            Self::Choice { choice, .. } => vec![Part::Choice { id: choice.clone() }],
            Self::Plan { .. } => vec![Part::OutOfScope, Part::Risks],
            Self::File { path } => vec![Part::ChangedFile { path: path.clone() }],
            Self::Finding { .. } => vec![Part::Findings],
            Self::RoundBefore { .. } | Self::Record(_) => Vec::new(),
        }
    }

    /// The task it is about, as the thread tells how it goes.
    pub(crate) fn task_in<'a>(&self, entries: &'a [ThreadEntry]) -> Option<&'a ThreadTask> {
        let Self::Task { document, task } = self else {
            return None;
        };
        entries.iter().rev().find_map(|entry| match &entry.body {
            ThreadEntryBody::Plan {
                document: at,
                tasks,
                ..
            } if at == document => tasks.iter().find(|held| held.id == *task),
            _ => None,
        })
    }

    /// The finding it is, of a step of the thread or of the run.
    pub(crate) fn finding_in<'a>(
        &self,
        entries: &'a [ThreadEntry],
        run: Option<&'a RunView>,
    ) -> Option<&'a FindingView> {
        let Self::Finding { id } = self else {
            return None;
        };
        let of_steps = entries.iter().rev().filter_map(|entry| match &entry.body {
            ThreadEntryBody::Step { findings, .. } => Some(findings),
            _ => None,
        });
        let of_run = run.map(|run| &run.findings);
        (of_steps.chain(of_run).flatten()).find(|finding| finding.id.as_str() == id)
    }
}

/// A document the daemon holds, as this screen has it.
#[derive(Debug, Clone)]
pub struct Paper<T> {
    pub here: Option<Arc<T>>,
    pub unread: Option<ProtocolError>,
    /// The version last asked for: the commit of a file, the revision of a decision.
    asked: Option<String>,
    on_its_way: bool,
}

impl<T> Default for Paper<T> {
    fn default() -> Self {
        Self {
            here: None,
            unread: None,
            asked: None,
            on_its_way: false,
        }
    }
}

impl<T> Paper<T> {
    /// Whether to read `version` now: once each, and one at a time.
    fn asks(&mut self, version: &str) -> bool {
        if self.on_its_way || self.asked.as_deref() == Some(version) {
            return false;
        }
        self.asked = Some(version.to_string());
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

    /// The events before the first one held.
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

/// Everything read for the evidence of one run.
#[derive(Debug, Clone, Default)]
pub struct Shelf {
    pub plans: BTreeMap<Digest, Paper<RunPlan>>,
    pub files: BTreeMap<String, Paper<RunChanges>>,
    pub decisions: BTreeMap<DecisionId, Paper<DecisionView>>,
    pub events: Events,
    pub receipt: Paper<Receipt>,
}

impl Shelf {
    /// What failed is read again: the person asked, or the daemon is back.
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

/// A document to read for the evidence that is open.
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
    /// What the window lacks, or has of an earlier commit: the plans of its cards, and the
    /// evidence on show.
    pub(super) fn evidence_to_read(&mut self) -> Vec<EvidenceRead> {
        let Some(run) = self.window.run() else {
            return Vec::new();
        };
        if self.link != yunta_render::run_window::Link::Online {
            return Vec::new();
        }
        let shelf = &mut self.shelf;
        let entries = self.window.thread().map(|thread| &thread.entries);
        let plans = (entries.into_iter().flatten()).filter_map(|entry| match &entry.body {
            ThreadEntryBody::Plan {
                document, standing, ..
            } if *standing != PlanStanding::Replaced => Some(document),
            _ => None,
        });
        let mut reads = Vec::new();
        // A card says one line of the plan's own words, and they stand under its digest: once
        // read, they are.
        for document in plans {
            let paper = shelf.plans.entry(document.clone()).or_default();
            if paper.here.is_none() && paper.asks(&run.head_commit) {
                reads.push(EvidenceRead::Plan(document.clone()));
            }
        }
        reads.extend(match &self.evidence {
            Some(Evidence::Task { document, .. } | Evidence::Plan { document }) => {
                let paper = shelf.plans.entry(document.clone()).or_default();
                // What the base says of its proofs comes as the tasks end, with the run's head.
                paper
                    .asks(&run.head_commit)
                    .then(|| EvidenceRead::Plan(document.clone()))
            }
            Some(Evidence::File { path }) => {
                let paper = shelf.files.entry(path.clone()).or_default();
                paper
                    .asks(&run.head_commit)
                    .then(|| EvidenceRead::File(path.clone()))
            }
            Some(Evidence::RoundBefore { decision }) => {
                let paper = shelf.decisions.entry(decision.clone()).or_default();
                paper
                    .asks("")
                    .then(|| EvidenceRead::Decision(decision.clone()))
            }
            Some(Evidence::Record(RecordSection::Events | RecordSection::Steps)) => {
                shelf.events.latest(run.revision)
            }
            Some(Evidence::Record(RecordSection::Receipt)) => {
                let digest = run.receipt.as_ref().map(ToString::to_string);
                (digest.is_some_and(|digest| shelf.receipt.asks(&digest)))
                    .then_some(EvidenceRead::Receipt)
            }
            Some(Evidence::Choice { .. } | Evidence::Finding { .. } | Evidence::Record(_))
            | None => None,
        });
        reads
    }

    /// Reads what came before the first event held.
    pub(crate) fn earlier_events(&mut self) -> Option<EvidenceRead> {
        self.shelf.events.earlier()
    }
}
