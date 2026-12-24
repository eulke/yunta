//! Pure state machine for the native Ratatui Plan Review Desk.
//!
//! Enforces passage-keyed unsent note drafts preserved across live push events,
//! exact task finding matching, per-criterion proof note targets, horizontal
//! diff panning, structured question validation, and a reflow-safe 2-step
//! `CONFIRM` footer with focus and non-repeat `Enter` guards.
//!
//! Words come from the view: an option reads as its engine label, a `grant` field starts with the
//! engine's proposal and is sent as the person left it, and the engine's refusal of a sent
//! confirmation comes back into that confirmation instead of a status line elsewhere. A withheld
//! option the person asks for reads the decision again, and so does a refusal, because what the
//! decision offers (the configuration `rebind` applies) can change while it waits and no event
//! says so.
//!
//! The screen's reads of its decision run one at a time. Two in flight could land in either order,
//! and the decision a person edited would read as it was before whenever the older reply landed
//! last: their revisions are equal, so nothing tells them apart. A read asked while another is in
//! flight, or while the stream is not live, is owed and runs once that read lands or the stream
//! catches up.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use yunta_domain::document::{
    parse_bool_answer, FindingSeverity, Part, Passage, QuestionType, TaskCriterion,
};
use yunta_domain::id::OptionId;
use yunta_protocol::views::{DecisionMenuEntry, DecisionView, NoteView};
use yunta_render::plan::{
    finding_relates_to_task, format_confirm_consequences_with_answers,
    format_missing_required_questions, format_plan_review_message, option_label, ChosenBy,
    PlanReviewMessage,
};

use crate::geometry::hard_wrap_tokens;
use crate::intent::{Effect, NoteAnchorKey, TextEditBuffer};

/// Minimum supported full-cockpit terminal width in columns.
pub const MIN_FULL_COLS: u16 = 60;

/// Minimum supported full-cockpit terminal height in rows.
pub const MIN_FULL_ROWS: u16 = 24;

/// Maximum selectable note targets per place so giant diffs stay responsive.
const MAX_NOTE_TARGETS: usize = 512;

/// Horizontal diff pan step in display cells for `h`/`l` panning.
const DIFF_PAN_STEP: usize = 8;

/// Number of enumerated choices displayed per page (`1`..=`9`).
pub const CHOICE_PAGE_SIZE: usize = 9;

/// Minimum terminal columns required to show the side Places rail (`>= 102`).
pub const PLAN_RAIL_MIN_COLS: u16 = 102;

/// Minimum width of the side Places rail when `cols >= 102`.
pub const PLAN_RAIL_MIN_WIDTH: u16 = 28;

/// Maximum width of the side Places rail when `cols >= 102`.
pub const PLAN_RAIL_MAX_WIDTH: u16 = 44;

/// Maximum consequence viewport rows inside the pinned `CONFIRM` footer.
const CONFIRM_FOOTER_MAX_ROWS: usize = 4;

/// Minimum inner width assumed when wrapping `CONFIRM` consequence disclosures.
const MIN_CONFIRM_INNER_WIDTH: usize = 20;

/// Place identity inside the Plan Review Desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanPlaceKind {
    TheChange,
    Questions,
    Task(usize),
    DecidedForYou,
    OutOfScope,
    Risks,
    Findings,
    YourNotes,
}

/// One entry in the Plan Review places rail or narrow horizontal places strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPlace {
    pub kind: PlanPlaceKind,
    pub label: String,
    pub caution: bool,
    pub note_count: usize,
}

/// One addressable note target inside the active Plan Review place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteTarget {
    pub label: String,
    pub part: Part,
    pub line: Option<u32>,
    pub max_line: Option<u32>,
}

/// Active inline note composer anchored stably by `(part, line, max_line)` plus
/// inclusive `span_len`, immune to live refreshes shifting `target_index`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveNoteDraft {
    pub target_index: usize,
    pub part: Part,
    pub line: Option<u32>,
    pub max_line: Option<u32>,
    pub span_len: u32,
    pub buffer: TextEditBuffer,
    pub replaces_existing: bool,
    /// True when a live refresh shrank or removed the original quoted passage,
    /// requiring explicit reselection rather than silently retargeting the note.
    pub anchor_invalidated: bool,
}

/// Reflow-safe 2-step confirmation state pinned at the bottom of Plan Review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmState {
    pub option_index: usize,
    /// The option as the menu showed it when armed: its id, its words and any proposal.
    pub entry: DecisionMenuEntry,
    /// The note, or a grant's amount, which starts with the engine's proposal.
    pub answer_text: TextEditBuffer,
    /// The engine's words refusing what this confirmation sent, shown at its field.
    pub refusal: Option<String>,
    pub consequences: Vec<String>,
    pub wrapped_lines: Vec<String>,
    pub footer_scroll: usize,
    pub visible_rows: usize,
    pub read_all: bool,
    pub armed_review_rev: u64,
    pub last_viewport: (u16, u16),
}

impl ConfirmState {
    /// Recomputes wrapped consequence lines for `(cols, rows)` and immediately
    /// resets scroll to top + `read_all = false` on resize whenever disclosures
    /// overflow so widening can never jump past unread lines.
    pub fn reflow(&mut self, cols: u16, rows: u16) {
        let inner_w = usize::from(cols.saturating_sub(4)).max(MIN_CONFIRM_INNER_WIDTH);
        let mut wrapped = Vec::new();
        for line in &self.consequences {
            wrapped.extend(hard_wrap_tokens(line, inner_w));
        }
        if wrapped.is_empty() {
            wrapped.push(String::new());
        }
        let visible_rows = if rows <= 24 {
            CONFIRM_FOOTER_MAX_ROWS.min(3)
        } else {
            CONFIRM_FOOTER_MAX_ROWS
        };
        let resized = self.last_viewport != (cols, rows);
        let max_scroll = wrapped.len().saturating_sub(visible_rows);
        if resized {
            self.footer_scroll = 0;
        } else if self.footer_scroll > max_scroll {
            self.footer_scroll = max_scroll;
        }
        self.wrapped_lines = wrapped;
        self.visible_rows = visible_rows;
        self.last_viewport = (cols, rows);
        if max_scroll == 0 {
            self.read_all = true;
        } else if resized {
            self.read_all = false;
        } else if self.footer_scroll + self.visible_rows >= self.wrapped_lines.len() {
            self.read_all = true;
        }
    }

    /// Scrolls the pinned consequence footer down by one row and marks `read_all`
    /// once the final consequence line enters the viewport.
    pub fn scroll_down(&mut self) {
        let max_scroll = self.wrapped_lines.len().saturating_sub(self.visible_rows);
        if self.footer_scroll < max_scroll {
            self.footer_scroll += 1;
        }
        if self.footer_scroll + self.visible_rows >= self.wrapped_lines.len() {
            self.read_all = true;
        }
    }

    /// Scrolls the pinned consequence footer up by one row.
    pub fn scroll_up(&mut self) {
        self.footer_scroll = self.footer_scroll.saturating_sub(1);
    }

    /// Number of wrapped consequence lines remaining below the current footer viewport.
    #[must_use]
    pub fn remaining_lines(&self) -> usize {
        self.wrapped_lines
            .len()
            .saturating_sub(self.footer_scroll + self.visible_rows)
    }

    /// Whether `j` and `k` scroll the consequences: only while the field is empty, because a field
    /// that holds text takes them as typed letters.
    #[must_use]
    pub fn letters_scroll(&self) -> bool {
        self.answer_text.is_empty()
    }

    /// The keys that scroll the consequences in the state the field is in.
    #[must_use]
    pub fn scroll_keys(&self) -> &'static str {
        if self.letters_scroll() {
            "j/k"
        } else {
            "Up/Down"
        }
    }
}

/// Complete state of the interactive Plan Review Desk.
#[derive(Debug, Clone)]
pub struct PlanReviewState {
    pub decision: DecisionView,
    pub review_rev: u64,
    /// Whether `review_rev` was explicitly verified against a daemon snapshot bracket.
    /// Confirming a decision stays fail-closed until `true`.
    pub review_rev_verified: bool,
    pub selected_place: usize,
    pub opened_places: BTreeSet<PlanPlaceKind>,
    pub scroll: usize,
    pub horizontal_pan: usize,
    pub show_proof: bool,
    pub target_cursor: usize,
    /// Cursor, vertical offset and pan in the other view of the same task.
    other_view: (usize, usize, usize),
    pub visual_anchor: Option<usize>,
    pub visual_end: Option<usize>,
    pub note_draft: Option<ActiveNoteDraft>,
    /// In-flight note submissions keyed by app-wide monotonic `submission_id -> (anchor, exact raw text)`.
    pub in_flight_notes: BTreeMap<u64, (NoteAnchorKey, String)>,
    /// Unsent note drafts keyed strictly by exact `<part>:<start>-<end>` anchor.
    pub saved_drafts: BTreeMap<NoteAnchorKey, String>,
    pub question_answers: BTreeMap<String, String>,
    pub selected_question: usize,
    pub choice_page: usize,
    pub typing_question: Option<TextEditBuffer>,
    pub prior_question_answer: Option<String>,
    pub confirm: Option<ConfirmState>,
    feedback: BTreeMap<OptionId, TextEditBuffer>,
    /// The confirmation sent to the daemon and not yet answered: it comes back with what the
    /// person typed when the engine refuses it.
    pub in_flight: Option<ConfirmState>,
    /// A withheld option the person asked for, armed when the decision read again offers it.
    pub asked_withheld: Option<OptionId>,
    /// A read of this decision is in flight.
    pub reading: bool,
    /// A read was asked while another was in flight or the stream was not live; it runs when that
    /// read lands or the stream catches up.
    pub read_owed: bool,
    pub validation_error: Option<String>,
    pub focus_decision_bar: bool,
    pub viewport: (u16, u16),
}

impl PlanReviewState {
    /// Initializes a Plan Review Desk for `decision` at verified `review_rev`.
    #[must_use]
    pub fn new(decision: DecisionView, review_rev: u64, viewport: (u16, u16)) -> Self {
        Self::new_with_verification(decision, review_rev, true, viewport)
    }

    /// Initializes a Plan Review Desk for `decision` with an unverified revision (fail-closed
    /// against confirmation until a verified snapshot arrives).
    #[must_use]
    pub fn new_unverified(decision: DecisionView, viewport: (u16, u16)) -> Self {
        let mut state = Self::new_with_verification(decision, 0, false, viewport);
        state.validation_error = Some(format_plan_review_message(
            PlanReviewMessage::ReviewUnverifiedRevision,
        ));
        state
    }

    #[must_use]
    fn new_with_verification(
        decision: DecisionView,
        review_rev: u64,
        review_rev_verified: bool,
        viewport: (u16, u16),
    ) -> Self {
        let mut question_answers = BTreeMap::new();
        if let Some(qdoc) = &decision.questions {
            for q in &qdoc.questions {
                if let Some(assumes) = q
                    .assumes
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let normalized = match q.kind {
                        QuestionType::Bool => match parse_bool_answer(assumes) {
                            Some(true) => "true".to_string(),
                            Some(false) => "false".to_string(),
                            None => assumes.to_string(),
                        },
                        _ => assumes.to_string(),
                    };
                    question_answers.insert(q.id.as_str().to_string(), normalized);
                }
            }
        }
        let mut state = Self {
            decision,
            review_rev,
            review_rev_verified,
            selected_place: 0,
            opened_places: BTreeSet::new(),
            scroll: 0,
            horizontal_pan: 0,
            show_proof: false,
            target_cursor: 0,
            other_view: (0, 0, 0),
            visual_anchor: None,
            visual_end: None,
            note_draft: None,
            in_flight_notes: BTreeMap::new(),
            saved_drafts: BTreeMap::new(),
            question_answers,
            selected_question: 0,
            choice_page: 0,
            typing_question: None,
            prior_question_answer: None,
            confirm: None,
            feedback: BTreeMap::new(),
            in_flight: None,
            asked_withheld: None,
            reading: false,
            read_owed: false,
            validation_error: None,
            focus_decision_bar: false,
            viewport,
        };
        if let Some(first) = state.places().first() {
            state.opened_places.insert(first.kind);
        }
        state
    }

    /// Computes the canonical ordered list of review places with caution markers and note counts.
    #[must_use]
    pub fn places(&self) -> Vec<PlanPlace> {
        let mut out = Vec::new();
        let has_major_finding = self.decision.findings.iter().any(|f| {
            !f.settled
                && matches!(
                    f.severity,
                    FindingSeverity::Major | FindingSeverity::Blocking
                )
        });

        if self.decision.plan.is_some()
            || self.decision.questions.is_none()
            || !self.decision.operation_inputs.is_empty()
        {
            let plan_notes = self
                .decision
                .notes
                .iter()
                .filter(|n| matches!(n.part, Part::Plan))
                .count();
            let has_operation_inputs = !self.decision.operation_inputs.is_empty();
            out.push(PlanPlace {
                kind: PlanPlaceKind::TheChange,
                label: if self.decision.kind == yunta_domain::event::DecisionKind::Failure {
                    "failed step"
                } else if self.decision.plan.is_none() && has_operation_inputs {
                    "operation inputs"
                } else if self.decision.plan.is_none() {
                    "decision"
                } else {
                    "the change"
                }
                .to_string(),
                caution: has_major_finding || has_operation_inputs,
                note_count: plan_notes,
            });
        }

        if let Some(qdoc) = &self.decision.questions {
            if !qdoc.questions.is_empty() {
                out.push(PlanPlace {
                    kind: PlanPlaceKind::Questions,
                    label: format!("questions ({})", qdoc.questions.len()),
                    caution: true,
                    note_count: 0,
                });
            }
        }

        if let Some(plan) = &self.decision.plan {
            for (idx, task) in plan.tasks.iter().enumerate() {
                let task_major = self.decision.findings.iter().any(|f| {
                    !f.settled
                        && matches!(
                            f.severity,
                            FindingSeverity::Major | FindingSeverity::Blocking
                        )
                        && finding_relates_to_task(f, task)
                });
                let task_notes = self
                    .decision
                    .notes
                    .iter()
                    .filter(|n| note_belongs_to_task(n, task.id.as_str()))
                    .count();
                out.push(PlanPlace {
                    kind: PlanPlaceKind::Task(idx),
                    label: format!("{}. {}", idx + 1, task.title),
                    caution: task.unproven.is_some() || task_major,
                    note_count: task_notes,
                });
            }

            if !plan.choices.is_empty() {
                let n = self
                    .decision
                    .notes
                    .iter()
                    .filter(|n| matches!(n.part, Part::Choice { .. }))
                    .count();
                out.push(PlanPlace {
                    kind: PlanPlaceKind::DecidedForYou,
                    label: format!("decided for you ({})", plan.choices.len()),
                    caution: false,
                    note_count: n,
                });
            }
            if !plan.out_of_scope.is_empty() {
                let n = self
                    .decision
                    .notes
                    .iter()
                    .filter(|n| matches!(n.part, Part::OutOfScope))
                    .count();
                out.push(PlanPlace {
                    kind: PlanPlaceKind::OutOfScope,
                    label: format!("out of scope ({})", plan.out_of_scope.len()),
                    caution: false,
                    note_count: n,
                });
            }
            if !plan.risks.is_empty() {
                let n = self
                    .decision
                    .notes
                    .iter()
                    .filter(|n| matches!(n.part, Part::Risks))
                    .count();
                out.push(PlanPlace {
                    kind: PlanPlaceKind::Risks,
                    label: format!("risks ({})", plan.risks.len()),
                    caution: false,
                    note_count: n,
                });
            }
        }

        if !self.decision.findings.is_empty() {
            let n = self
                .decision
                .notes
                .iter()
                .filter(|n| matches!(n.part, Part::Finding { .. }))
                .count();
            out.push(PlanPlace {
                kind: PlanPlaceKind::Findings,
                label: format!("findings ({})", self.decision.findings.len()),
                caution: has_major_finding,
                note_count: n,
            });
        }

        if !self.decision.notes.is_empty() {
            out.push(PlanPlace {
                kind: PlanPlaceKind::YourNotes,
                label: format!("your notes ({})", self.decision.notes.len()),
                caution: false,
                note_count: 0,
            });
        }

        out
    }

    /// Returns the active [`PlanPlaceKind`].
    #[must_use]
    pub fn active_place_kind(&self) -> PlanPlaceKind {
        let places = self.places();
        places
            .get(self.selected_place)
            .or_else(|| places.first())
            .map_or(PlanPlaceKind::TheChange, |p| p.kind)
    }

    /// Maps `kind` to the canonical cross-surface `opened_places` identifier
    /// (`overview`, `questions`, `task:<id>`, `choices`, `out_of_scope`, `risks`, `findings`, `notes`).
    #[must_use]
    pub fn canonical_place_id(&self, kind: PlanPlaceKind) -> String {
        match kind {
            PlanPlaceKind::TheChange => "overview".to_string(),
            PlanPlaceKind::Questions => "questions".to_string(),
            PlanPlaceKind::Task(idx) => self
                .decision
                .plan
                .as_ref()
                .and_then(|p| p.tasks.get(idx))
                .map_or_else(
                    || format!("task:{idx}"),
                    |t| format!("task:{}", t.id.as_str()),
                ),
            PlanPlaceKind::DecidedForYou => "choices".to_string(),
            PlanPlaceKind::OutOfScope => "out_of_scope".to_string(),
            PlanPlaceKind::Risks => "risks".to_string(),
            PlanPlaceKind::Findings => "findings".to_string(),
            PlanPlaceKind::YourNotes => "notes".to_string(),
        }
    }

    /// Emits a [`Effect::MarkDecisionOpened`] recording the currently active place on the daemon.
    #[must_use]
    pub fn mark_active_place_effect(&self) -> Effect {
        let kind = self.active_place_kind();
        Effect::MarkDecisionOpened {
            run_id: self.decision.run.clone(),
            decision_id: self.decision.id.clone(),
            place: self.canonical_place_id(kind),
        }
    }

    /// Selects a place by index, marking it opened and resetting local view offsets.
    pub fn select_place(&mut self, index: usize) {
        let places = self.places();
        if places.is_empty() {
            return;
        }
        let clamped = index.min(places.len().saturating_sub(1));
        self.selected_place = clamped;
        if let Some(place) = places.get(clamped) {
            self.opened_places.insert(place.kind);
        }
        self.scroll = 0;
        self.horizontal_pan = 0;
        self.show_proof = false;
        self.other_view = (0, 0, 0);
        self.target_cursor = 0;
        self.clear_visual_selection();
        self.validation_error = None;
    }

    /// Moves to the next place (`]`, `Tab`).
    pub fn next_place(&mut self) {
        let len = self.places().len();
        if len > 0 {
            self.select_place((self.selected_place + 1) % len);
        }
    }

    /// Moves to the previous place (`[`, `BackTab`).
    pub fn prev_place(&mut self) {
        let len = self.places().len();
        if len > 0 {
            self.select_place(if self.selected_place == 0 {
                len - 1
            } else {
                self.selected_place - 1
            });
        }
    }

    /// Jumps directly to a place matching `kind` if present.
    pub fn jump_to_place(&mut self, kind: PlanPlaceKind) -> bool {
        if let Some(idx) = self.places().iter().position(|p| p.kind == kind) {
            self.select_place(idx);
            true
        } else {
            false
        }
    }

    /// Clears visual range selection cleanly (`Esc`).
    pub fn clear_visual_selection(&mut self) {
        self.visual_anchor = None;
        self.visual_end = None;
    }

    /// Starts or extends visual line/passage selection (`v`, then `j`/`k`).
    pub fn toggle_visual_selection(&mut self) {
        let targets = self.note_targets();
        if targets.is_empty() {
            return;
        }
        let cur = self.target_cursor.min(targets.len().saturating_sub(1));
        if self.visual_anchor.is_some() {
            self.clear_visual_selection();
        } else {
            self.visual_anchor = Some(cur);
            self.visual_end = Some(cur);
        }
    }

    /// Moves the target cursor inside the current place and extends visual selection if active.
    pub fn move_target_cursor(&mut self, delta: isize) {
        let targets = self.note_targets();
        if targets.is_empty() {
            if delta > 0 {
                self.scroll = self.scroll.saturating_add(1);
            } else {
                self.scroll = self.scroll.saturating_sub(1);
            }
            return;
        }
        let next = if delta >= 0 {
            self.target_cursor
                .saturating_add(usize::try_from(delta).unwrap_or(0))
                .min(targets.len().saturating_sub(1))
        } else {
            self.target_cursor
                .saturating_sub(usize::try_from(-delta).unwrap_or(0))
        };
        self.target_cursor = next;
        if self.visual_anchor.is_some() {
            self.visual_end = Some(next);
        }
        if delta > 0 {
            self.scroll = self.scroll.saturating_add(1);
        } else if delta < 0 {
            self.scroll = self.scroll.saturating_sub(1);
        }
    }

    /// Pans long diff code lines horizontally (`h` left, `l` right).
    pub fn pan_left(&mut self) {
        self.horizontal_pan = self.horizontal_pan.saturating_sub(DIFF_PAN_STEP);
    }

    /// Pans long diff code lines horizontally to the right.
    pub fn pan_right(&mut self) {
        self.horizontal_pan = self.horizontal_pan.saturating_add(DIFF_PAN_STEP);
    }

    /// Toggles proof visibility on a task place (`p`).
    pub fn toggle_proof(&mut self) {
        if matches!(self.active_place_kind(), PlanPlaceKind::Task(_)) {
            self.show_proof = !self.show_proof;
            std::mem::swap(&mut self.other_view.0, &mut self.target_cursor);
            std::mem::swap(&mut self.other_view.1, &mut self.scroll);
            std::mem::swap(&mut self.other_view.2, &mut self.horizontal_pan);
            self.clear_visual_selection();
        }
    }

    /// Move to the first line of the next file, wrapping inside the selected task.
    pub(crate) fn next_file(&mut self) {
        let targets = self.note_targets();
        let mut first = None;
        for (idx, target) in targets.iter().enumerate() {
            if target.line != Some(1)
                || !matches!(target.part, Part::Change { .. } | Part::ProofFile { .. })
            {
                continue;
            }
            first.get_or_insert(idx);
            if idx > self.target_cursor {
                first = Some(idx);
                break;
            }
        }
        if let Some(idx) = first {
            self.target_cursor = idx;
            self.scroll = idx;
            self.horizontal_pan = 0;
            self.clear_visual_selection();
        }
    }

    /// Named shortcuts only arm an unambiguous option in the engine's menu.
    pub(crate) fn option_shortcut(&self, key: char) -> Option<usize> {
        let mut offered = self.decision.menu.iter().enumerate().filter(|(_, entry)| {
            entry.offered
                && matches!(
                    (key, entry.option.as_str()),
                    ('a', "approve" | "accept") | ('x', "adjust")
                )
        });
        let (index, _) = offered.next()?;
        offered.next().is_none().then_some(index + 1)
    }

    /// Computes addressable note targets for the currently selected place,
    /// including per-criterion `Part::Proof` targets before proof file lines.
    #[must_use]
    pub fn note_targets(&self) -> Vec<NoteTarget> {
        let mut out = Vec::new();
        match self.active_place_kind() {
            PlanPlaceKind::TheChange | PlanPlaceKind::Questions | PlanPlaceKind::YourNotes => {
                out.push(NoteTarget {
                    label: "plan (whole change)".to_string(),
                    part: Part::Plan,
                    line: None,
                    max_line: None,
                });
            }
            PlanPlaceKind::Task(idx) => {
                if let Some(task) = self.decision.plan.as_ref().and_then(|p| p.tasks.get(idx)) {
                    out.push(NoteTarget {
                        label: format!("task:{}", task.id.as_str()),
                        part: Part::Task {
                            task: task.id.clone(),
                        },
                        line: None,
                        max_line: None,
                    });
                    if self.show_proof {
                        out.push(NoteTarget {
                            label: format!("proof:{} (whole proof)", task.id.as_str()),
                            part: Part::Proof {
                                task: task.id.clone(),
                            },
                            line: None,
                            max_line: None,
                        });
                        let crit_total = u32::try_from(task.criteria.len()).unwrap_or(0);
                        for (ci, _) in task.criteria.iter().enumerate() {
                            if out.len() >= MAX_NOTE_TARGETS {
                                break;
                            }
                            let num = u32::try_from(ci + 1).unwrap_or(1);
                            out.push(NoteTarget {
                                label: format!("{num}@proof:{}", task.id.as_str()),
                                part: Part::Proof {
                                    task: task.id.clone(),
                                },
                                line: Some(num),
                                max_line: Some(crit_total),
                            });
                        }
                        let mut paths = BTreeSet::new();
                        for c in &task.criteria {
                            let proofs: &[String] = match c {
                                TaskCriterion::Cmd { proof, .. }
                                | TaskCriterion::Run { proof, .. } => proof,
                                TaskCriterion::Gone { .. } => &[],
                            };
                            for p in proofs {
                                paths.insert(p.clone());
                            }
                        }
                        if paths.is_empty() {
                            for p in self.decision.proof_files.keys() {
                                paths.insert(p.clone());
                            }
                        }
                        for path in paths {
                            if let Some(src) = self.decision.proof_files.get(&path) {
                                let total = u32::try_from(src.lines().count()).unwrap_or(0);
                                for ln in 1..=total {
                                    if out.len() >= MAX_NOTE_TARGETS {
                                        break;
                                    }
                                    out.push(NoteTarget {
                                        label: format!(
                                            "{ln}@proof_file:{}:{path}",
                                            task.id.as_str()
                                        ),
                                        part: Part::ProofFile {
                                            task: task.id.clone(),
                                            path: path.clone(),
                                        },
                                        line: Some(ln),
                                        max_line: Some(total),
                                    });
                                }
                            }
                        }
                    } else {
                        for change in &task.changes {
                            let part = Part::Change {
                                task: task.id.clone(),
                                path: change.at.clone(),
                            };
                            if out.len() >= MAX_NOTE_TARGETS {
                                break;
                            }
                            out.push(NoteTarget {
                                label: format!("change:{}:{}", task.id.as_str(), change.at),
                                part: part.clone(),
                                line: None,
                                max_line: None,
                            });
                            if let Some(code) = &change.code {
                                let total = u32::try_from(code.lines().count()).unwrap_or(0);
                                for ln in 1..=total {
                                    if out.len() >= MAX_NOTE_TARGETS {
                                        break;
                                    }
                                    out.push(NoteTarget {
                                        label: format!(
                                            "{ln}@task:{}:{}",
                                            task.id.as_str(),
                                            change.at
                                        ),
                                        part: part.clone(),
                                        line: Some(ln),
                                        max_line: Some(total),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            PlanPlaceKind::DecidedForYou => {
                if let Some(plan) = &self.decision.plan {
                    for c in &plan.choices {
                        out.push(NoteTarget {
                            label: format!("choice:{}", c.id.as_str()),
                            part: Part::Choice { id: c.id.clone() },
                            line: None,
                            max_line: None,
                        });
                    }
                }
            }
            PlanPlaceKind::OutOfScope => {
                if let Some(plan) = &self.decision.plan {
                    let total = u32::try_from(plan.out_of_scope.len()).unwrap_or(0);
                    out.push(NoteTarget {
                        label: "out_of_scope".to_string(),
                        part: Part::OutOfScope,
                        line: None,
                        max_line: None,
                    });
                    for ln in 1..=total {
                        out.push(NoteTarget {
                            label: format!("{ln}@out_of_scope"),
                            part: Part::OutOfScope,
                            line: Some(ln),
                            max_line: Some(total),
                        });
                    }
                }
            }
            PlanPlaceKind::Risks => {
                if let Some(plan) = &self.decision.plan {
                    let total = u32::try_from(plan.risks.len()).unwrap_or(0);
                    out.push(NoteTarget {
                        label: "risks".to_string(),
                        part: Part::Risks,
                        line: None,
                        max_line: None,
                    });
                    for ln in 1..=total {
                        out.push(NoteTarget {
                            label: format!("{ln}@risks"),
                            part: Part::Risks,
                            line: Some(ln),
                            max_line: Some(total),
                        });
                    }
                }
            }
            PlanPlaceKind::Findings => {
                for f in &self.decision.findings {
                    if let Ok(id) = yunta_domain::id::FindingId::parse(&f.id) {
                        out.push(NoteTarget {
                            label: format!("finding:{}", f.id),
                            part: Part::Finding { id },
                            line: None,
                            max_line: None,
                        });
                    }
                }
            }
        }
        out
    }

    /// Computes `(Part, Option<Passage>)` directly from the immutable anchor stored
    /// on `draft`, never silently truncating the user's selected line span on refresh.
    #[must_use]
    pub fn draft_anchor(
        _targets: &[NoteTarget],
        draft: &ActiveNoteDraft,
    ) -> Option<(Part, Option<Passage>)> {
        let passage = draft.line.and_then(|start| {
            let end = start.saturating_add(draft.span_len.saturating_sub(1));
            Passage::new(start, end).ok()
        });
        Some((draft.part.clone(), passage))
    }

    /// Opens the inline note composer (`n`) anchored to the active visual range
    /// or current target cursor, loading any passage-keyed unsent draft cleanly.
    pub fn begin_note(&mut self) {
        let targets = self.note_targets();
        if targets.is_empty() {
            return;
        }
        self.confirm = None;
        self.validation_error = None;

        let (target_index, span_len) =
            if let (Some(a), Some(b)) = (self.visual_anchor, self.visual_end) {
                let lo = a.min(b).min(targets.len().saturating_sub(1));
                let hi = a.max(b).min(targets.len().saturating_sub(1));
                let span = match (targets.get(lo), targets.get(hi)) {
                    (Some(t0), Some(t1)) if t0.part == t1.part => match (t0.line, t1.line) {
                        (Some(l0), Some(l1)) if l1 >= l0 => l1 - l0 + 1,
                        _ => 1,
                    },
                    _ => 1,
                };
                (lo, span)
            } else {
                let cur = self.target_cursor.min(targets.len().saturating_sub(1));
                (cur, 1)
            };

        self.open_draft_at(&targets, target_index, span_len);
    }

    fn open_draft_at(&mut self, targets: &[NoteTarget], target_index: usize, span_len: u32) {
        let Some(target) = targets.get(target_index) else {
            return;
        };
        let mut draft = ActiveNoteDraft {
            target_index,
            part: target.part.clone(),
            line: target.line,
            max_line: target.max_line,
            span_len: span_len.max(1),
            buffer: TextEditBuffer::new(),
            replaces_existing: false,
            anchor_invalidated: false,
        };
        if let Some((part, passage)) = Self::draft_anchor(targets, &draft) {
            let key = NoteAnchorKey::from_part(&part, passage);
            if let Some(unsent) = self.saved_drafts.get(&key) {
                draft.buffer.set(unsent.clone());
            } else if let Some(existing) = self.find_existing_note_exact(&part, passage) {
                draft.buffer.set(existing.text.clone());
                draft.replaces_existing = true;
            }
            draft.replaces_existing = self.find_existing_note_exact(&part, passage).is_some();
        }
        self.note_draft = Some(draft);
    }

    /// Saves the active unsent draft under its exact `<part>:<start>-<end>` key
    /// and switches anchor when stepping targets or stretching range.
    pub fn persist_active_draft_text(&mut self) {
        let targets = self.note_targets();
        if let Some(draft) = &self.note_draft {
            if let Some((part, passage)) = Self::draft_anchor(&targets, draft) {
                let key = NoteAnchorKey::from_part(&part, passage);
                let text = draft.buffer.as_str();
                if text.is_empty() {
                    self.saved_drafts.remove(&key);
                } else {
                    self.saved_drafts.insert(key, text.to_string());
                }
            }
        }
    }

    /// Moves the active note draft anchor up/down without leaking drafts across anchors.
    pub fn step_note_target(&mut self, delta: isize) {
        let targets = self.note_targets();
        if targets.is_empty() {
            return;
        }
        self.persist_active_draft_text();
        let Some(cur) = self.note_draft.as_ref().map(|d| d.target_index) else {
            return;
        };
        let next = if delta >= 0 {
            cur.saturating_add(usize::try_from(delta).unwrap_or(0))
                .min(targets.len().saturating_sub(1))
        } else {
            cur.saturating_sub(usize::try_from(-delta).unwrap_or(0))
        };
        self.target_cursor = next;
        self.open_draft_at(&targets, next, 1);
    }

    /// Stretches or shrinks the active note passage span (`Tab` / `BackTab`),
    /// re-evaluating exact duplicate replacement and passage-keyed drafts.
    pub fn stretch_note_span(&mut self, delta: i32) {
        let targets = self.note_targets();
        self.persist_active_draft_text();
        let Some(draft) = self.note_draft.as_ref() else {
            return;
        };
        let Some(target) = targets.get(draft.target_index) else {
            return;
        };
        let (Some(start), Some(max_ln)) = (target.line, target.max_line) else {
            return;
        };
        let max_span = max_ln.saturating_sub(start).saturating_add(1).max(1);
        let next_span = if delta >= 0 {
            draft
                .span_len
                .saturating_add(u32::try_from(delta).unwrap_or(0))
                .min(max_span)
        } else {
            draft
                .span_len
                .saturating_sub(u32::try_from(-delta).unwrap_or(0))
                .max(1)
        };
        let idx = draft.target_index;
        self.open_draft_at(&targets, idx, next_span);
    }

    /// Closes the note composer while preserving unsent draft text under its anchor.
    pub fn cancel_note_keep_draft(&mut self) {
        self.persist_active_draft_text();
        self.note_draft = None;
        self.clear_visual_selection();
    }

    /// Submits the active note draft as `Effect::AddNote`, allocating a monotonic ID from
    /// `next_submission_id` and recording the exact untrimmed draft buffer so whitespace-only
    /// post-submission edits are never discarded when the reply arrives.
    #[must_use]
    pub fn submit_note(&mut self, next_submission_id: &mut u64) -> Option<Effect> {
        let targets = self.note_targets();
        let draft = self.note_draft.as_ref()?;
        if draft.anchor_invalidated {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::AnchorChangedOnRefresh,
            ));
            return None;
        }
        let raw_text = draft.buffer.as_str().to_string();
        let text = raw_text.trim().to_string();
        if text.is_empty() {
            self.validation_error =
                Some(format_plan_review_message(PlanReviewMessage::EmptyNoteText));
            return None;
        }
        let (part, passage) = Self::draft_anchor(&targets, draft)?;
        *next_submission_id = next_submission_id.saturating_add(1);
        let submission_id = *next_submission_id;
        self.in_flight_notes.insert(
            submission_id,
            (NoteAnchorKey::from_part(&part, passage), raw_text),
        );
        self.validation_error = None;
        Some(Effect::AddNote {
            run_id: self.decision.run.clone(),
            decision_id: self.decision.id.clone(),
            part,
            passage,
            text,
            submission_id,
        })
    }

    /// Returns an exact existing [`NoteView`] matching `(part, passage)`.
    #[must_use]
    pub fn find_existing_note_exact(
        &self,
        part: &Part,
        passage: Option<Passage>,
    ) -> Option<&NoteView> {
        self.decision
            .notes
            .iter()
            .find(|n| &n.part == part && n.passage == passage)
    }

    /// Refreshes the decision view from a verified live daemon update while preserving
    /// passage-keyed drafts, active place, scroll, and horizontal pan, and
    /// immediately disarming any armed confirmation on revision or content change.
    pub fn refresh_preserving_draft(&mut self, fresh: DecisionView, new_review_rev: u64) {
        let active_kind = self.active_place_kind();
        let armed_another = self
            .confirm
            .as_ref()
            .zip(self.asked_withheld.as_ref())
            .is_some_and(|(confirm, asked)| &confirm.entry.option != asked);
        let changed = !self.review_rev_verified
            || self.review_rev != new_review_rev
            || self.decision.notes != fresh.notes
            || self.decision.findings != fresh.findings
            || self.decision.open != fresh.open
            || self.decision.menu != fresh.menu
            || self.decision.operation_inputs != fresh.operation_inputs
            || self.decision.config_drift != fresh.config_drift;
        if self.decision.plan != fresh.plan || self.decision.proof_files != fresh.proof_files {
            self.other_view = (0, 0, 0);
            self.target_cursor = 0;
            self.scroll = 0;
            self.horizontal_pan = 0;
            self.clear_visual_selection();
        }
        self.decision = fresh;
        self.review_rev = new_review_rev;
        self.review_rev_verified = true;
        if changed && self.confirm.is_some() {
            let reason = self
                .confirm
                .as_ref()
                .and_then(|confirm| confirm.refusal.clone())
                .unwrap_or_else(|| {
                    format_plan_review_message(PlanReviewMessage::ReviewChangedDisarmed)
                });
            self.disarm_confirm(Some(reason));
        }
        if matches!(
            self.validation_error.as_deref(),
            Some(msg)
                if msg == format_plan_review_message(PlanReviewMessage::ReviewUnverifiedRevision)
                    || msg == format_plan_review_message(PlanReviewMessage::ReviewUnverifiedPressRefresh)
        ) {
            self.validation_error = None;
        }
        let places = self.places();
        if let Some(idx) = places.iter().position(|p| p.kind == active_kind) {
            self.selected_place = idx;
        } else if !places.is_empty() {
            self.selected_place = self.selected_place.min(places.len() - 1);
        } else {
            self.selected_place = 0;
        }
        // Re-resolve active note draft target_index by immutable (part, line) anchor after target shifts,
        // flagging invalidation when a live refresh shrinks or removes the quoted lines instead of silently retargeting.
        if let Some((part, line_opt, span_len)) = self
            .note_draft
            .as_ref()
            .map(|d| (d.part.clone(), d.line, d.span_len))
        {
            let targets = self.note_targets();
            if let Some(new_idx) = targets
                .iter()
                .position(|t| t.part == part && t.line == line_opt)
            {
                let refreshed_max = targets.get(new_idx).and_then(|t| t.max_line);
                if let Some(draft) = &mut self.note_draft {
                    draft.target_index = new_idx;
                    let selected_end =
                        line_opt.map(|s| s.saturating_add(span_len.saturating_sub(1)));
                    let out_of_bounds = match (selected_end, refreshed_max) {
                        (Some(end), Some(max_ln)) => end > max_ln,
                        _ => false,
                    };
                    if out_of_bounds {
                        draft.anchor_invalidated = true;
                        self.validation_error = Some(format_plan_review_message(
                            PlanReviewMessage::AnchorShrankOnRefresh,
                        ));
                    }
                }
            } else if let Some(draft) = &mut self.note_draft {
                draft.anchor_invalidated = true;
                self.validation_error = Some(format_plan_review_message(
                    PlanReviewMessage::TargetChangedOnRefresh,
                ));
            }
        }
        if let Some(asked) = self.asked_withheld.take() {
            let idx = self.decision.menu.iter().position(|e| e.option == asked);
            if let Some(idx) = idx.filter(|_| !armed_another) {
                self.arm_option(idx + 1);
            }
        }
    }

    /// Asks to read this decision again: now when no read is in flight and the stream is
    /// `live`, else owed until that read lands or the stream catches up.
    pub fn ask_read(&mut self, live: bool) -> Option<Effect> {
        if self.reading || !live {
            self.read_owed = true;
            return None;
        }
        self.reading = true;
        self.read_owed = false;
        Some(Effect::GetDecision {
            run_id: self.decision.run.clone(),
            decision_id: self.decision.id.clone(),
        })
    }

    /// A read of this decision landed or failed: the owed read runs now.
    pub fn read_landed(&mut self, live: bool) -> Option<Effect> {
        self.reading = false;
        self.caught_up(live)
    }

    /// The owed read, when the stream is `live` and no read is in flight.
    pub fn caught_up(&mut self, live: bool) -> Option<Effect> {
        if self.read_owed {
            self.ask_read(live)
        } else {
            None
        }
    }

    /// Pressing an option's digit: arms the option when offered. A withheld option says why,
    /// and the decision is read again, because what withholds it can change while the decision
    /// waits (a person edits the configuration `rebind` applies); the fresh view arms it if it
    /// offers it.
    pub fn press_option(&mut self, ordinal: usize, live: bool) -> Option<Effect> {
        if self.arm_option(ordinal) {
            return None;
        }
        let entry = self.decision.menu.get(ordinal.checked_sub(1)?)?;
        if !self.decision.open || !self.review_rev_verified || entry.offered {
            return None;
        }
        self.asked_withheld = Some(entry.option.clone());
        self.ask_read(live)
    }

    /// A read of this decision failed: the withheld option it was asked for is forgotten, so it
    /// never arms later unasked.
    pub fn read_failed(&mut self, live: bool) -> Option<Effect> {
        self.asked_withheld = None;
        self.read_landed(live)
    }

    /// The engine refused the confirmation in flight: it comes back as the person left it, with
    /// the engine's words at its field, and the decision stays open. A person who armed another
    /// option meanwhile keeps it and reads the words on the message line.
    pub fn refuse_in_flight(&mut self, words: String) {
        match self.in_flight.take() {
            Some(mut confirm) if self.confirm.is_none() => {
                confirm.refusal = Some(words);
                confirm.reflow(self.viewport.0, self.viewport.1);
                self.confirm = Some(confirm);
            }
            Some(_) | None => self.validation_error = Some(words),
        }
    }

    /// Reconciles an acknowledged note submission against local drafts using exact
    /// non-trimmed string equality so even whitespace-only post-submission edits stay intact.
    pub fn reconcile_note_submission(&mut self, submission_id: u64) {
        let targets = self.note_targets();
        let submitted = self.in_flight_notes.remove(&submission_id);
        if let Some((ref sub_key, ref sub_text)) = submitted {
            if self
                .saved_drafts
                .get(sub_key)
                .is_some_and(|saved| saved == sub_text)
            {
                self.saved_drafts.remove(sub_key);
            }
        }
        let active_matches = match (&self.note_draft, &submitted) {
            (Some(draft), Some((sub_key, sub_text))) => Self::draft_anchor(&targets, draft)
                .map(|(part, passage)| {
                    NoteAnchorKey::from_part(&part, passage) == *sub_key
                        && draft.buffer.as_str() == sub_text.as_str()
                })
                .unwrap_or(false),
            (Some(_), None) if submission_id == 0 => true,
            _ => false,
        };
        if active_matches {
            if let Some(draft) = self.note_draft.take() {
                if let Some((part, passage)) = Self::draft_anchor(&targets, &draft) {
                    let key = NoteAnchorKey::from_part(&part, passage);
                    self.saved_drafts.remove(&key);
                }
            }
            self.clear_visual_selection();
        }
    }

    /// Applies a confirmed `News::NoteSaved` with a verified non-decreasing `new_review_rev`,
    /// clearing ONLY the draft matching the exact `submission_id` anchor AND untrimmed submitted text.
    pub fn apply_note_saved(
        &mut self,
        fresh: DecisionView,
        new_review_rev: u64,
        submission_id: u64,
    ) {
        self.reconcile_note_submission(submission_id);
        self.confirm = None;
        self.refresh_preserving_draft(fresh, new_review_rev);
    }

    /// Handles terminal resize/reflow, resetting `confirm.read_all` whenever
    /// wrapped consequence lines overflow the resized footer viewport.
    pub fn on_resize(&mut self, cols: u16, rows: u16) {
        self.viewport = (cols, rows);
        if let Some(confirm) = &mut self.confirm {
            confirm.reflow(cols, rows);
        }
    }

    pub(crate) fn has_unsent_work(&self) -> bool {
        !self.saved_drafts.is_empty()
            || !self.feedback.is_empty()
            || !self.question_answers.is_empty()
            || self.typing_question.is_some()
            || !self.in_flight_notes.is_empty()
    }

    /// Disarms any active confirmation (for example on disconnect or `Ctrl+Z` suspend).
    pub fn disarm_confirm(&mut self, reason: Option<String>) {
        if let Some(confirm) = self.confirm.take() {
            if !confirm.answer_text.is_empty() {
                self.feedback
                    .insert(confirm.entry.option, confirm.answer_text);
            }
        }
        if let Some(msg) = reason {
            self.validation_error = Some(msg);
        }
    }

    /// Returns missing required question IDs (those with `required == true`, no answer, and no `assumes`).
    #[must_use]
    pub fn missing_required_questions(&self) -> Vec<(usize, String)> {
        let Some(qdoc) = &self.decision.questions else {
            return Vec::new();
        };
        qdoc.questions
            .iter()
            .enumerate()
            .filter_map(|(idx, q)| {
                if !q.required {
                    return None;
                }
                let has_answer = self
                    .question_answers
                    .get(q.id.as_str())
                    .is_some_and(|v| !v.trim().is_empty());
                let has_assumes = q.assumes.as_deref().is_some_and(|a| !a.trim().is_empty());
                if !has_answer && !has_assumes {
                    Some((idx, q.id.as_str().to_string()))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Stages 2-step confirmation for 1-based menu option `ordinal` (`1..=9`),
    /// validating verified revision and required questions first and populating full
    /// consequence disclosures via `yunta-render`.
    pub fn arm_option(&mut self, ordinal: usize) -> bool {
        if !self.decision.open {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::DecisionAlreadyResolved,
            ));
            return false;
        }
        if !self.review_rev_verified {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::ReviewUnverifiedRevision,
            ));
            return false;
        }
        let Some(idx) = ordinal.checked_sub(1) else {
            return false;
        };
        let Some(entry) = self.decision.menu.get(idx) else {
            return false;
        };
        if !entry.offered {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::OptionUnavailable {
                    option: option_label(entry),
                    reason: entry.not_offered_reason.as_deref(),
                },
            ));
            return false;
        }

        let missing = self.missing_required_questions();
        if !missing.is_empty() {
            let ids: Vec<String> = missing.iter().map(|(_, id)| id.clone()).collect();
            if let Some((first_idx, _)) = missing.first() {
                self.selected_question = *first_idx;
                self.choice_page = 0;
                self.jump_to_place(PlanPlaceKind::Questions);
            }
            self.validation_error = Some(format_missing_required_questions(&ids));
            return false;
        }

        let unopened: Vec<String> = self
            .places()
            .into_iter()
            .filter(|p| p.kind != PlanPlaceKind::YourNotes && !self.opened_places.contains(&p.kind))
            .map(|p| p.label)
            .collect();
        let answered_questions = self.decision.questions.as_ref().and_then(|qdoc| {
            if qdoc.questions.is_empty() {
                return None;
            }
            let answered = qdoc
                .questions
                .iter()
                .filter(|q| {
                    self.question_answers
                        .get(q.id.as_str())
                        .is_some_and(|v| !v.trim().is_empty())
                        || q.assumes.as_deref().is_some_and(|a| !a.trim().is_empty())
                })
                .count();
            Some((answered, qdoc.questions.len()))
        });
        let mut consequences = format_confirm_consequences_with_answers(
            ordinal,
            entry,
            &self.decision,
            &unopened,
            answered_questions,
            ChosenBy::Digit,
        );
        let answer_text = entry
            .grant
            .as_ref()
            .map_or_else(TextEditBuffer::new, |grant| {
                TextEditBuffer::from_text(grant.amount.clone())
            });

        if !self.saved_drafts.is_empty() {
            let count = self.saved_drafts.len();
            let label = if count == 1 {
                "private draft stays"
            } else {
                "private drafts stay"
            };
            consequences.push(format!("{count} {label} unsent."));
        }
        if let Some(questions) = &self.decision.questions {
            for question in &questions.questions {
                if let Some(answer) = self.question_answers.get(question.id.as_str()) {
                    let assumption = question.assumes.as_deref().filter(|v| *v != answer);
                    let change =
                        assumption.map_or_else(String::new, |was| format!(" (assumption: {was})"));
                    consequences.push(format!("{} = {answer}{change}", question.id));
                }
            }
        }
        let mut confirm = ConfirmState {
            option_index: idx,
            entry: entry.clone(),
            answer_text: self.feedback.remove(&entry.option).unwrap_or(answer_text),
            refusal: None,
            consequences,
            wrapped_lines: Vec::new(),
            footer_scroll: 0,
            visible_rows: CONFIRM_FOOTER_MAX_ROWS,
            read_all: false,
            armed_review_rev: self.review_rev,
            last_viewport: self.viewport,
        };
        confirm.reflow(self.viewport.0, self.viewport.1);
        self.confirm = Some(confirm);
        self.validation_error = None;
        true
    }

    /// Commits an armed 2-step confirmation ONLY when terminal is focused,
    /// `Enter` is non-repeat, all wrapped consequences have been read, daemon is
    /// connected, and verified `review_rev` has not advanced since arming.
    pub fn commit_confirm(
        &mut self,
        is_repeat: bool,
        terminal_focused: bool,
        connected: bool,
    ) -> Option<Effect> {
        if is_repeat {
            return None;
        }
        if !terminal_focused {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::TerminalUnfocused,
            ));
            return None;
        }
        if self.viewport.0 < MIN_FULL_COLS || self.viewport.1 < MIN_FULL_ROWS {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::TerminalTooSmall {
                    min_cols: MIN_FULL_COLS,
                    min_rows: MIN_FULL_ROWS,
                },
            ));
            return None;
        }
        if !connected {
            self.disarm_confirm(Some(format_plan_review_message(
                PlanReviewMessage::DaemonOfflineDisarmed,
            )));
            return None;
        }
        if !self.review_rev_verified {
            self.disarm_confirm(Some(format_plan_review_message(
                PlanReviewMessage::ReviewUnverifiedRevision,
            )));
            return None;
        }
        let confirm = self.confirm.as_ref()?;
        if confirm.armed_review_rev != self.review_rev {
            self.disarm_confirm(Some(format_plan_review_message(
                PlanReviewMessage::ReviewChangedDisarmed,
            )));
            return None;
        }
        if !confirm.read_all {
            self.validation_error = Some(format_plan_review_message(
                PlanReviewMessage::ReadRemainingConsequences {
                    keys: confirm.scroll_keys(),
                },
            ));
            return None;
        }

        let answers = self.encode_question_answers();
        let trimmed_text = confirm.answer_text.as_str().trim().to_string();
        let text = (!trimmed_text.is_empty()).then_some(trimmed_text);
        let option = confirm.entry.option.clone();
        self.in_flight = self.confirm.take();
        self.validation_error = None;
        Some(Effect::ResolveDecision {
            run_id: self.decision.run.clone(),
            decision_id: self.decision.id.clone(),
            option,
            text,
            answers,
            model: None,
            expected_revision: Some(self.review_rev),
        })
    }

    fn encode_question_answers(&self) -> Option<BTreeMap<String, Value>> {
        let qdoc = self.decision.questions.as_ref()?;
        if qdoc.questions.is_empty() {
            return None;
        }
        let mut out = BTreeMap::new();
        for q in &qdoc.questions {
            let raw = self
                .question_answers
                .get(q.id.as_str())
                .map(String::as_str)
                .or(q.assumes.as_deref())
                .unwrap_or("")
                .trim();
            if raw.is_empty() {
                continue;
            }
            let val = match q.kind {
                QuestionType::Bool => match parse_bool_answer(raw) {
                    Some(b) => Value::Bool(b),
                    None => Value::String(raw.to_string()),
                },
                QuestionType::Choice | QuestionType::Text => Value::String(raw.to_string()),
            };
            out.insert(q.id.as_str().to_string(), val);
        }
        (!out.is_empty()).then_some(out)
    }

    /// Sets or toggles the active structured question answer (disarming any armed confirm).
    pub fn toggle_or_edit_active_question(&mut self) {
        let Some(qdoc) = &self.decision.questions else {
            return;
        };
        let Some(q) = qdoc.questions.get(self.selected_question) else {
            return;
        };
        let qid = q.id.as_str().to_string();
        self.confirm = None;
        self.validation_error = None;
        match q.kind {
            QuestionType::Bool => {
                let current = self
                    .question_answers
                    .get(&qid)
                    .and_then(|v| parse_bool_answer(v))
                    .unwrap_or(false);
                self.question_answers
                    .insert(qid, if current { "false" } else { "true" }.to_string());
            }
            QuestionType::Choice => {
                if q.values.is_empty() {
                    return;
                }
                let next_idx = self
                    .question_answers
                    .get(&qid)
                    .and_then(|cur| q.values.iter().position(|v| v == cur))
                    .map_or(0, |i| (i + 1) % q.values.len());
                if let Some(val) = q.values.get(next_idx) {
                    self.question_answers.insert(qid, val.clone());
                }
            }
            QuestionType::Text => {
                let current = self.question_answers.get(&qid).cloned().unwrap_or_default();
                self.prior_question_answer = Some(current.clone());
                self.typing_question = Some(TextEditBuffer::from_text(current));
            }
        }
    }

    /// Sets an explicit boolean answer (`y` / `n`) on the focused bool question.
    pub fn set_bool_question(&mut self, value: bool) -> bool {
        let Some(qdoc) = &self.decision.questions else {
            return false;
        };
        let Some(q) = qdoc.questions.get(self.selected_question) else {
            return false;
        };
        if q.kind != QuestionType::Bool {
            return false;
        }
        self.confirm = None;
        self.validation_error = None;
        self.question_answers.insert(
            q.id.as_str().to_string(),
            if value { "true" } else { "false" }.to_string(),
        );
        true
    }

    /// Selects enumerated choice `digit` (`1..=9`) on the current choice page.
    pub fn select_choice_digit(&mut self, digit: usize) -> bool {
        let Some(qdoc) = &self.decision.questions else {
            return false;
        };
        let Some(q) = qdoc.questions.get(self.selected_question) else {
            return false;
        };
        if q.kind != QuestionType::Choice || digit == 0 || digit > CHOICE_PAGE_SIZE {
            return false;
        }
        let pages = q.values.len().div_ceil(CHOICE_PAGE_SIZE).max(1);
        let page = self.choice_page.min(pages.saturating_sub(1));
        self.choice_page = page;
        let idx = page * CHOICE_PAGE_SIZE + (digit - 1);
        let Some(val) = q.values.get(idx) else {
            return false;
        };
        self.confirm = None;
        self.validation_error = None;
        self.question_answers
            .insert(q.id.as_str().to_string(), val.clone());
        true
    }

    /// Advances or rewinds the enumerated choice page (`<` / `>`) when a Choice question has > 9 values.
    pub fn step_choice_page(&mut self, delta: isize) -> bool {
        let Some(q) = self
            .decision
            .questions
            .as_ref()
            .and_then(|qd| qd.questions.get(self.selected_question))
        else {
            return false;
        };
        if q.kind != QuestionType::Choice || q.values.len() <= CHOICE_PAGE_SIZE {
            return false;
        }
        let pages = q.values.len().div_ceil(CHOICE_PAGE_SIZE);
        let next = if delta >= 0 {
            (self.choice_page + 1) % pages
        } else if self.choice_page == 0 {
            pages - 1
        } else {
            self.choice_page - 1
        };
        self.choice_page = next;
        true
    }

    /// Returns `true` when the currently focused question is an enumerated `Choice`.
    #[must_use]
    pub fn active_question_is_choice(&self) -> bool {
        self.decision
            .questions
            .as_ref()
            .and_then(|qd| qd.questions.get(self.selected_question))
            .is_some_and(|q| q.kind == QuestionType::Choice)
    }

    /// Commits typed inline text question answer locally (`Enter` inside question text mode).
    pub fn commit_typed_question(&mut self) {
        let Some(buf) = self.typing_question.take() else {
            return;
        };
        self.prior_question_answer = None;
        if let Some(q) = self
            .decision
            .questions
            .as_ref()
            .and_then(|qd| qd.questions.get(self.selected_question))
        {
            self.confirm = None;
            self.validation_error = None;
            self.question_answers
                .insert(q.id.as_str().to_string(), buf.as_str().trim().to_string());
        }
    }

    /// Reverts typed inline text question answer (`Esc` inside question text mode).
    pub fn revert_typed_question(&mut self) {
        self.typing_question = None;
        if let Some(prior) = self.prior_question_answer.take() {
            if let Some(q) = self
                .decision
                .questions
                .as_ref()
                .and_then(|qd| qd.questions.get(self.selected_question))
            {
                if prior.is_empty() {
                    self.question_answers.remove(q.id.as_str());
                } else {
                    self.question_answers
                        .insert(q.id.as_str().to_string(), prior);
                }
            }
        }
    }
}

fn note_belongs_to_task(note: &NoteView, task_id: &str) -> bool {
    match &note.part {
        Part::Task { task }
        | Part::Proof { task }
        | Part::ProofFile { task, .. }
        | Part::Change { task, .. } => task.as_str() == task_id,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_render::stories::sample_plan_review_decision;

    #[test]
    fn confirm_resets_read_all_on_narrow_reflow_and_blocks_repeat_or_unfocused_enter() {
        let mut dec = sample_plan_review_decision();
        // Guarantee consequence disclosure wraps past 3 rows at 60x24 so reflow check is never vacuous.
        if let Some(plan) = dec.plan.as_mut() {
            for i in 1..=6 {
                plan.risks.push(format!("Unreviewed operational risk disclosure item number {i} requiring explicit scroll review"));
            }
        }
        let mut pr = PlanReviewState::new(dec, 7, (120, 35));
        assert!(pr.arm_option(1));
        if let Some(confirm) = pr.confirm.as_mut() {
            confirm.consequences.push(
                "Consequence disclosure line 1: approves all tasks and executes every declared step across the worktree.".to_string(),
            );
            confirm.consequences.push(
                "Consequence disclosure line 2: opens a tracked pull request and records all pending review notes.".to_string(),
            );
            confirm.reflow(120, 35);
        }

        // Shrink viewport to narrow 60x24 so wrapped consequence lines unconditionally exceed visible rows.
        pr.on_resize(60, 24);
        let confirm = pr.confirm.as_ref().unwrap();
        assert!(
            confirm.wrapped_lines.len() > confirm.visible_rows,
            "test fixture must overflow 60x24 footer"
        );
        assert!(!confirm.read_all, "reflow must reset read_all=false");
        assert!(pr.commit_confirm(false, true, true).is_none());
        while !pr.confirm.as_ref().unwrap().read_all {
            pr.confirm.as_mut().unwrap().scroll_down();
        }

        // Undersized viewport (< 60x24) blocks Enter even if read_all was reached.
        pr.on_resize(59, 24);
        assert!(pr.commit_confirm(false, true, true).is_none());
        pr.on_resize(60, 24);
        while !pr.confirm.as_ref().unwrap().read_all {
            pr.confirm.as_mut().unwrap().scroll_down();
        }

        // Auto-repeat Enter is rejected.
        assert!(pr.commit_confirm(true, true, true).is_none());
        assert!(pr.confirm.is_some());

        // Unfocused terminal Enter is rejected.
        assert!(pr.commit_confirm(false, false, true).is_none());
        assert!(pr.confirm.is_some());

        // Focused, non-repeat, read-all Enter submits once.
        let eff = pr.commit_confirm(false, true, true);
        assert!(matches!(eff, Some(Effect::ResolveDecision { .. })));
        assert!(pr.confirm.is_none());
    }

    #[test]
    fn passage_keyed_drafts_do_not_leak_and_survive_live_push_updates() {
        let dec = sample_plan_review_decision();
        let mut pr = PlanReviewState::new(dec.clone(), 1, (120, 35));
        assert!(pr.jump_to_place(PlanPlaceKind::Task(0)));
        pr.target_cursor = 2; // first code line target
        pr.begin_note();
        pr.note_draft
            .as_mut()
            .unwrap()
            .buffer
            .set("Draft on line 1");
        pr.step_note_target(1); // move to line 2
        assert_eq!(pr.note_draft.as_ref().unwrap().buffer.as_str(), "");
        pr.note_draft
            .as_mut()
            .unwrap()
            .buffer
            .set("Draft on line 2");

        // Live push updates decision revision -> drafts preserved!
        pr.refresh_preserving_draft(dec, 2);
        pr.step_note_target(-1); // back to line 1
        assert_eq!(
            pr.note_draft.as_ref().unwrap().buffer.as_str(),
            "Draft on line 1"
        );
    }

    #[test]
    fn visual_selection_clears_cleanly_on_esc() {
        let dec = sample_plan_review_decision();
        let mut pr = PlanReviewState::new(dec, 1, (120, 35));
        assert!(pr.jump_to_place(PlanPlaceKind::Task(0)));
        pr.target_cursor = 2;
        pr.toggle_visual_selection();
        pr.move_target_cursor(2);
        assert_eq!(pr.visual_anchor, Some(2));
        assert_eq!(pr.visual_end, Some(4));
        pr.clear_visual_selection();
        assert_eq!(pr.visual_anchor, None);
        assert_eq!(pr.visual_end, None);
    }
}
