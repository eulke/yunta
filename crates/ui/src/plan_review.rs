//! Interactive Plan Review Desk state machine for [`crate::app::YuntaApp`].
//!
//! Manages place selection in canonical index order (`the change`, numbered
//! tasks, `decided for you`, `out of scope`, `risks`, `findings`, `questions`,
//! `your notes`), tracks unopened places for 2-step confirmation, supports
//! inline note mode with `↑`/`↓` mark movement, existing-note prefill, and
//! `tab`/`shift+tab` passage stretching, supports structured question answers,
//! and emits [`DecisionNoteParams`] / [`DecisionResolveParams`] identical to CLI.

use std::collections::{BTreeMap, BTreeSet};

use surco_core::{Doc, Stroke};
use yunta_domain::document::{FindingSeverity, Part, Passage, QuestionType, TaskItem};
use yunta_protocol::methods::{DecisionNoteParams, DecisionResolveParams};
use yunta_protocol::views::{DecisionView, FindingView};
use yunta_render::pieces::PlanDesk;
use yunta_render::plan::{format_menu_entry, render_decision_place, NoteHighlight, PlanPlaceKind};

/// Maximum lines retained in the local note-mark cursor target table per place.
const MAX_NOTE_TARGETS: usize = 512;

/// One navigable place in the Plan Review index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceKind {
    TheChange,
    Task(usize),
    DecidedForYou,
    OutOfScope,
    Risks,
    Findings,
    Questions,
    YourNotes,
}

impl PlaceKind {
    const fn to_render_kind(&self) -> PlanPlaceKind {
        match self {
            Self::TheChange => PlanPlaceKind::TheChange,
            Self::Task(i) => PlanPlaceKind::Task(*i),
            Self::DecidedForYou => PlanPlaceKind::DecidedForYou,
            Self::OutOfScope => PlanPlaceKind::OutOfScope,
            Self::Risks => PlanPlaceKind::Risks,
            Self::Findings => PlanPlaceKind::Findings,
            Self::Questions => PlanPlaceKind::Questions,
            Self::YourNotes => PlanPlaceKind::YourNotes,
        }
    }
}

/// A place entry shown in the index rail (wide) or top strip (narrow).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceEntry {
    pub kind: PlaceKind,
    pub label: String,
    pub caution: bool,
    pub note_count: usize,
}

/// One addressable target the note mark can land on within the active place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteTarget {
    pub part: Part,
    pub line: Option<u32>,
    pub max_line: Option<u32>,
    pub label: String,
}

/// Active inline note editor state (`n` on a plan review place).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteDraft {
    pub target_index: usize,
    pub span_len: u32,
    pub text: String,
}

/// Pending 2-step confirmation state after picking a decision option (`1..=9`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmPick {
    pub option_index: usize,
    pub answer_text: String,
}

/// Interactive state for reviewing one [`DecisionView`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlanReviewState {
    pub decision: DecisionView,
    pub places: Vec<PlaceEntry>,
    pub selected_place: usize,
    pub opened_places: BTreeSet<usize>,
    pub show_proof: bool,
    pub scroll: usize,
    pub note_draft: Option<NoteDraft>,
    pub confirm: Option<ConfirmPick>,
    pub question_answers: BTreeMap<String, String>,
    pub active_question: usize,
    pub typing_question: bool,
    pub prior_question_answer: Option<Option<String>>,
    pub validation_error: Option<String>,
}

/// Result of handling one key stroke inside [`PlanReviewState`].
#[derive(Debug, Clone, PartialEq)]
pub enum PlanAction {
    Handled,
    Ignored,
    Back,
    SaveNote(DecisionNoteParams),
    Resolve(DecisionResolveParams),
}

impl PlanReviewState {
    /// Initializes Plan Review state opening on `the change` (or `questions` when
    /// the decision carries structured questions without a plan).
    #[must_use]
    pub fn open(decision: DecisionView) -> Self {
        let places = build_places(&decision);
        let mut opened_places = BTreeSet::new();
        opened_places.insert(0);
        let mut question_answers = BTreeMap::new();
        if let Some(qdoc) = &decision.questions {
            for q in &qdoc.questions {
                if let Some(assumed) = q
                    .assumes
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let normalized = match q.kind {
                        QuestionType::Bool => {
                            match yunta_domain::document::parse_bool_answer(assumed) {
                                Some(true) => "true".to_string(),
                                Some(false) => "false".to_string(),
                                None => assumed.to_string(),
                            }
                        }
                        QuestionType::Choice | QuestionType::Text => assumed.to_string(),
                    };
                    question_answers.insert(q.id.to_string(), normalized);
                }
            }
        }
        Self {
            decision,
            places,
            selected_place: 0,
            opened_places,
            show_proof: false,
            scroll: 0,
            note_draft: None,
            confirm: None,
            question_answers,
            active_question: 0,
            typing_question: false,
            prior_question_answer: None,
            validation_error: None,
        }
    }

    /// Replaces the hydrated [`DecisionView`] during background refreshes while
    /// preserving any active note draft, confirmation prompt, question typing,
    /// active place, and unopened-places tracking.
    pub fn refresh_preserving_draft(&mut self, decision: DecisionView) {
        self.places = build_places(&decision);
        self.decision = decision;
        if self.selected_place >= self.places.len() && !self.places.is_empty() {
            self.selected_place = self.places.len() - 1;
        }
    }

    /// Replaces the hydrated [`DecisionView`] after saving a note and clears
    /// the submitted note draft.
    pub fn apply_note_saved(&mut self, decision: DecisionView) {
        self.refresh_preserving_draft(decision);
        self.note_draft = None;
    }

    /// Collects addressable note targets inside the currently selected place.
    #[must_use]
    pub fn note_targets(&self) -> Vec<NoteTarget> {
        let mut out = Vec::new();
        let Some(place) = self.places.get(self.selected_place) else {
            return out;
        };
        let max_lines = u32::try_from(MAX_NOTE_TARGETS).unwrap_or(512);
        match place.kind {
            PlaceKind::TheChange => {
                out.push(NoteTarget {
                    part: Part::Plan,
                    line: None,
                    max_line: None,
                    label: "plan".into(),
                });
            }
            PlaceKind::Task(idx) => {
                if let Some(plan) = &self.decision.plan {
                    if let Some(task) = plan.tasks.get(idx) {
                        out.push(NoteTarget {
                            part: Part::Task {
                                task: task.id.clone(),
                            },
                            line: None,
                            max_line: None,
                            label: format!("task:{}", task.id.as_str()),
                        });
                        if self.show_proof {
                            out.push(NoteTarget {
                                part: Part::Proof {
                                    task: task.id.clone(),
                                },
                                line: None,
                                max_line: None,
                                label: format!("proof:{}", task.id.as_str()),
                            });
                            let mut proof_paths = BTreeSet::new();
                            for c in &task.criteria {
                                let paths: &[String] = match c {
                                    yunta_domain::document::TaskCriterion::Cmd {
                                        proof, ..
                                    }
                                    | yunta_domain::document::TaskCriterion::Run {
                                        proof, ..
                                    } => proof,
                                    yunta_domain::document::TaskCriterion::Gone { .. } => &[],
                                };
                                for p in paths {
                                    proof_paths.insert(p.clone());
                                }
                            }
                            if proof_paths.is_empty() {
                                for p in self.decision.proof_files.keys() {
                                    proof_paths.insert(p.clone());
                                }
                            }
                            for path in proof_paths {
                                if let Some(content) = self.decision.proof_files.get(&path) {
                                    let total =
                                        u32::try_from(content.lines().count()).unwrap_or(1).max(1);
                                    for ln in 1..=total.min(max_lines) {
                                        out.push(NoteTarget {
                                            part: Part::ProofFile {
                                                task: task.id.clone(),
                                                path: path.clone(),
                                            },
                                            line: Some(ln),
                                            max_line: Some(total),
                                            label: format!(
                                                "{ln}@proof:{}:{path}",
                                                task.id.as_str()
                                            ),
                                        });
                                    }
                                }
                            }
                        } else {
                            for ch in &task.changes {
                                let code = ch.code.as_deref().unwrap_or_default();
                                let total = u32::try_from(code.lines().count()).unwrap_or(0);
                                let part = Part::Change {
                                    task: task.id.clone(),
                                    path: ch.at.clone(),
                                };
                                out.push(NoteTarget {
                                    part: part.clone(),
                                    line: None,
                                    max_line: (total > 0).then_some(total),
                                    label: format!("task:{}:{}", task.id.as_str(), ch.at),
                                });
                                for ln in 1..=total.min(max_lines) {
                                    out.push(NoteTarget {
                                        part: part.clone(),
                                        line: Some(ln),
                                        max_line: Some(total),
                                        label: format!("{ln}@task:{}:{}", task.id.as_str(), ch.at),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            PlaceKind::DecidedForYou => {
                if let Some(plan) = &self.decision.plan {
                    for ch in &plan.choices {
                        out.push(NoteTarget {
                            part: Part::Choice { id: ch.id.clone() },
                            line: None,
                            max_line: None,
                            label: format!("choice:{}", ch.id.as_str()),
                        });
                    }
                }
            }
            PlaceKind::OutOfScope => {
                let total = self
                    .decision
                    .plan
                    .as_ref()
                    .map_or(0, |p| u32::try_from(p.out_of_scope.len()).unwrap_or(0));
                out.push(NoteTarget {
                    part: Part::OutOfScope,
                    line: None,
                    max_line: (total > 0).then_some(total),
                    label: "out_of_scope".into(),
                });
                for ln in 1..=total.min(max_lines) {
                    out.push(NoteTarget {
                        part: Part::OutOfScope,
                        line: Some(ln),
                        max_line: Some(total),
                        label: format!("{ln}@out_of_scope"),
                    });
                }
            }
            PlaceKind::Risks => {
                let total = self
                    .decision
                    .plan
                    .as_ref()
                    .map_or(0, |p| u32::try_from(p.risks.len()).unwrap_or(0));
                out.push(NoteTarget {
                    part: Part::Risks,
                    line: None,
                    max_line: (total > 0).then_some(total),
                    label: "risks".into(),
                });
                for ln in 1..=total.min(max_lines) {
                    out.push(NoteTarget {
                        part: Part::Risks,
                        line: Some(ln),
                        max_line: Some(total),
                        label: format!("{ln}@risks"),
                    });
                }
            }
            PlaceKind::Findings => {
                for f in &self.decision.findings {
                    if let Ok(fid) = yunta_domain::id::FindingId::parse(&f.id) {
                        out.push(NoteTarget {
                            part: Part::Finding { id: fid },
                            line: None,
                            max_line: None,
                            label: format!("finding:{}", f.id),
                        });
                    }
                }
            }
            PlaceKind::Questions | PlaceKind::YourNotes => {
                out.push(NoteTarget {
                    part: Part::Plan,
                    line: None,
                    max_line: None,
                    label: "plan".into(),
                });
            }
        }
        out
    }

    fn target_passage(target: &NoteTarget, span_len: u32) -> Option<Passage> {
        target.line.and_then(|start| {
            let end = start.saturating_add(span_len.saturating_sub(1));
            let capped = target.max_line.map_or(end, |m| end.min(m));
            Passage::new(start, capped).ok()
        })
    }

    fn find_existing_note_starting_at(
        &self,
        target: &NoteTarget,
    ) -> Option<&yunta_protocol::views::NoteView> {
        self.decision.notes.iter().find(|n| {
            n.part == target.part
                && match (target.line, n.passage) {
                    (None, None) => true,
                    (Some(ln), Some(p)) => p.start == ln,
                    _ => false,
                }
        })
    }

    fn find_existing_note_exact(
        &self,
        target: &NoteTarget,
        span_len: u32,
    ) -> Option<&yunta_protocol::views::NoteView> {
        let passage = Self::target_passage(target, span_len);
        self.decision
            .notes
            .iter()
            .find(|n| n.part == target.part && n.passage == passage)
    }

    /// Returns IDs of required questions (without `assumes` defaults) that are still unanswered.
    #[must_use]
    pub fn missing_required_questions(&self) -> Vec<String> {
        let Some(qdoc) = &self.decision.questions else {
            return Vec::new();
        };
        qdoc.questions
            .iter()
            .filter(|q| {
                q.required
                    && q.assumes
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
            })
            .filter(|q| {
                self.question_answers
                    .get(q.id.as_str())
                    .map(|s| s.trim())
                    .unwrap_or("")
                    .is_empty()
            })
            .map(|q| q.id.to_string())
            .collect()
    }

    /// Returns `true` when the active place displays structured questions.
    #[must_use]
    pub fn is_on_questions_place(&self) -> bool {
        self.decision.questions.is_some()
            && self.places.get(self.selected_place).is_some_and(|p| {
                p.kind == PlaceKind::Questions
                    || (p.kind == PlaceKind::TheChange && self.decision.plan.is_none())
            })
    }

    /// Handles one keyboard [`Stroke`] in Plan Review, note mode, question editing,
    /// or 2-step confirmation.
    pub fn handle_key(&mut self, stroke: Stroke) -> PlanAction {
        if self.note_draft.is_some() {
            return self.handle_note_key(stroke);
        }
        if self.typing_question {
            return self.handle_question_typing_key(stroke);
        }
        if self.confirm.is_some() {
            return self.handle_confirm_key(stroke);
        }

        match stroke {
            Stroke::Tab => {
                if !self.places.is_empty() {
                    self.selected_place = (self.selected_place + 1) % self.places.len();
                    self.opened_places.insert(self.selected_place);
                    self.scroll = 0;
                    self.show_proof = false;
                }
                PlanAction::Handled
            }
            Stroke::BackTab => {
                if !self.places.is_empty() {
                    self.selected_place = if self.selected_place == 0 {
                        self.places.len() - 1
                    } else {
                        self.selected_place - 1
                    };
                    self.opened_places.insert(self.selected_place);
                    self.scroll = 0;
                    self.show_proof = false;
                }
                PlanAction::Handled
            }
            Stroke::Down | Stroke::Char('j') => {
                if self.is_on_questions_place() {
                    if let Some(qdoc) = &self.decision.questions {
                        if self.active_question + 1 < qdoc.questions.len() {
                            self.active_question += 1;
                        }
                    }
                } else {
                    self.scroll = self.scroll.saturating_add(1);
                }
                PlanAction::Handled
            }
            Stroke::Up | Stroke::Char('k') => {
                if self.is_on_questions_place() {
                    self.active_question = self.active_question.saturating_sub(1);
                } else {
                    self.scroll = self.scroll.saturating_sub(1);
                }
                PlanAction::Handled
            }
            Stroke::Char('a') | Stroke::Char(' ') if self.is_on_questions_place() => {
                self.activate_current_question();
                PlanAction::Handled
            }
            Stroke::Char('p') => {
                self.show_proof = !self.show_proof;
                self.scroll = 0;
                PlanAction::Handled
            }
            Stroke::Char('d') => {
                if let Some(pos) = self
                    .places
                    .iter()
                    .position(|p| p.kind == PlaceKind::DecidedForYou)
                {
                    self.selected_place = pos;
                    self.opened_places.insert(pos);
                    self.scroll = 0;
                }
                PlanAction::Handled
            }
            Stroke::Char('f') => {
                if let Some(pos) = self
                    .places
                    .iter()
                    .position(|p| p.kind == PlaceKind::Findings)
                {
                    self.selected_place = pos;
                    self.opened_places.insert(pos);
                    self.scroll = 0;
                }
                PlanAction::Handled
            }
            Stroke::Char('n') => {
                let targets = self.note_targets();
                if !targets.is_empty() {
                    // Start on the first existing note in this place (with its text pre-filled)
                    // if one exists; otherwise start on the place heading itself.
                    let existing = targets.iter().enumerate().find_map(|(idx, t)| {
                        self.find_existing_note_starting_at(t)
                            .map(|note| (idx, note))
                    });
                    let (target_index, span_len, text) = if let Some((idx, note)) = existing {
                        let span = note
                            .passage
                            .map_or(1, |p| p.end.saturating_sub(p.start).saturating_add(1));
                        (idx, span.max(1), note.text.clone())
                    } else {
                        (0, 1, String::new())
                    };
                    self.note_draft = Some(NoteDraft {
                        target_index,
                        span_len,
                        text,
                    });
                }
                PlanAction::Handled
            }
            Stroke::Char(ch) if ch.is_ascii_digit() && ch != '0' => {
                let idx =
                    usize::try_from(ch.to_digit(10).unwrap_or(1).saturating_sub(1)).unwrap_or(0);
                if let Some(entry) = self.decision.menu.get(idx) {
                    if entry.offered {
                        self.confirm = Some(ConfirmPick {
                            option_index: idx,
                            answer_text: String::new(),
                        });
                    }
                }
                PlanAction::Handled
            }
            Stroke::Decline => PlanAction::Back,
            _ => PlanAction::Ignored,
        }
    }

    fn activate_current_question(&mut self) {
        let Some(qdoc) = &self.decision.questions else {
            return;
        };
        let Some(q) = qdoc.questions.get(self.active_question) else {
            return;
        };
        let key = q.id.to_string();
        match q.kind {
            QuestionType::Bool => {
                let next = match self
                    .question_answers
                    .get(&key)
                    .and_then(|v| yunta_domain::document::parse_bool_answer(v))
                {
                    Some(true) => "false",
                    _ => "true",
                };
                self.question_answers.insert(key, next.to_string());
                self.validation_error = None;
            }
            QuestionType::Choice => {
                if !q.values.is_empty() {
                    let cur_idx = self
                        .question_answers
                        .get(&key)
                        .and_then(|cur| q.values.iter().position(|v| v == cur));
                    let next_idx = cur_idx.map_or(0, |i| (i + 1) % q.values.len());
                    if let Some(val) = q.values.get(next_idx) {
                        self.question_answers.insert(key, val.clone());
                        self.validation_error = None;
                    }
                } else {
                    self.prior_question_answer = Some(self.question_answers.get(&key).cloned());
                    self.typing_question = true;
                    self.validation_error = None;
                }
            }
            QuestionType::Text => {
                self.prior_question_answer = Some(self.question_answers.get(&key).cloned());
                self.typing_question = true;
                self.validation_error = None;
            }
        }
    }

    fn handle_question_typing_key(&mut self, stroke: Stroke) -> PlanAction {
        let Some(key) = self
            .decision
            .questions
            .as_ref()
            .and_then(|q| q.questions.get(self.active_question))
            .map(|q| q.id.to_string())
        else {
            self.typing_question = false;
            self.prior_question_answer = None;
            return PlanAction::Handled;
        };
        match stroke {
            Stroke::Decline => {
                self.typing_question = false;
                if let Some(prev) = self.prior_question_answer.take() {
                    match prev {
                        Some(val) => {
                            self.question_answers.insert(key, val);
                        }
                        None => {
                            self.question_answers.remove(&key);
                        }
                    }
                }
                PlanAction::Handled
            }
            Stroke::Enter => {
                self.typing_question = false;
                self.prior_question_answer = None;
                PlanAction::Handled
            }
            Stroke::Backspace => {
                if let Some(entry) = self.question_answers.get_mut(&key) {
                    crate::text_edit::pop_last_grapheme(entry);
                }
                PlanAction::Handled
            }
            Stroke::Char(c) => {
                self.question_answers.entry(key).or_default().push(c);
                PlanAction::Handled
            }
            _ => PlanAction::Ignored,
        }
    }

    fn handle_note_key(&mut self, stroke: Stroke) -> PlanAction {
        let targets = self.note_targets();
        let Some(mut draft) = self.note_draft.take() else {
            return PlanAction::Ignored;
        };
        let action = match stroke {
            Stroke::Decline => {
                return PlanAction::Handled;
            }
            Stroke::Up => {
                draft.target_index = draft.target_index.saturating_sub(1);
                self.sync_note_draft_on_move(&mut draft, &targets);
                PlanAction::Handled
            }
            Stroke::Down => {
                if draft.target_index + 1 < targets.len() {
                    draft.target_index += 1;
                }
                self.sync_note_draft_on_move(&mut draft, &targets);
                PlanAction::Handled
            }
            Stroke::Tab => {
                if let Some(target) = targets.get(draft.target_index) {
                    if let (Some(line), Some(max_line)) = (target.line, target.max_line) {
                        if line.saturating_add(draft.span_len) <= max_line {
                            draft.span_len = draft.span_len.saturating_add(1);
                        }
                    }
                }
                PlanAction::Handled
            }
            Stroke::BackTab => {
                if draft.span_len > 1 {
                    draft.span_len -= 1;
                }
                PlanAction::Handled
            }
            Stroke::Backspace => {
                crate::text_edit::pop_last_grapheme(&mut draft.text);
                PlanAction::Handled
            }
            Stroke::Char(c) => {
                draft.text.push(c);
                PlanAction::Handled
            }
            Stroke::Enter => {
                if let Some(target) = targets.get(draft.target_index) {
                    let passage = target.line.and_then(|start| {
                        let end = start.saturating_add(draft.span_len.saturating_sub(1));
                        let capped = target.max_line.map_or(end, |m| end.min(m));
                        Passage::new(start, capped).ok()
                    });
                    let params = DecisionNoteParams {
                        run_id: self.decision.run.clone(),
                        decision_id: self.decision.id.clone(),
                        part: target.part.clone(),
                        passage,
                        text: draft.text,
                        delegated_actor: None,
                    };
                    return PlanAction::SaveNote(params);
                }
                return PlanAction::Handled;
            }
            _ => PlanAction::Ignored,
        };
        self.note_draft = Some(draft);
        action
    }

    fn sync_note_draft_on_move(&self, draft: &mut NoteDraft, targets: &[NoteTarget]) {
        if let Some(target) = targets.get(draft.target_index) {
            if let (Some(line), Some(max_line)) = (target.line, target.max_line) {
                let max_span = max_line.saturating_sub(line).saturating_add(1).max(1);
                if draft.span_len > max_span {
                    draft.span_len = max_span;
                }
            } else {
                draft.span_len = 1;
            }
            if draft.text.is_empty() {
                if let Some(note) = self.find_existing_note_starting_at(target) {
                    draft.text = note.text.clone();
                    if let Some(p) = note.passage {
                        draft.span_len = p.end.saturating_sub(p.start).saturating_add(1).max(1);
                    }
                }
            }
        }
    }

    /// Pastes sanitized text into whichever interactive input (note draft, active
    /// question answer, or confirm answer) is currently open on the Plan Review Desk,
    /// matching the focus precedence of [`Self::handle_key`] and [`Self::render_doc`].
    pub fn paste_active_input(&mut self, text: &str) -> bool {
        if let Some(draft) = self.note_draft.as_mut() {
            crate::text_edit::push_pasted_line(&mut draft.text, text);
            return true;
        }
        if self.typing_question {
            if let Some(q) = self
                .decision
                .questions
                .as_ref()
                .and_then(|qd| qd.questions.get(self.active_question))
            {
                let key = q.id.to_string();
                crate::text_edit::push_pasted_line(
                    self.question_answers.entry(key).or_default(),
                    text,
                );
                return true;
            }
        }
        if let Some(confirm) = self.confirm.as_mut() {
            crate::text_edit::push_pasted_line(&mut confirm.answer_text, text);
            self.validation_error = None;
            return true;
        }
        false
    }

    fn encoded_question_answers(&self) -> BTreeMap<String, serde_json::Value> {
        let mut out = BTreeMap::new();
        let Some(qdoc) = &self.decision.questions else {
            return out;
        };
        for q in &qdoc.questions {
            if let Some(raw) = self.question_answers.get(q.id.as_str()) {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let val = match q.kind {
                    QuestionType::Bool => {
                        match yunta_domain::document::parse_bool_answer(trimmed) {
                            Some(b) => serde_json::Value::Bool(b),
                            None => serde_json::Value::String(trimmed.to_string()),
                        }
                    }
                    QuestionType::Choice | QuestionType::Text => {
                        serde_json::Value::String(trimmed.to_string())
                    }
                };
                out.insert(q.id.to_string(), val);
            }
        }
        out
    }

    fn handle_confirm_key(&mut self, stroke: Stroke) -> PlanAction {
        if self.confirm.is_none() {
            return PlanAction::Ignored;
        }
        match stroke {
            Stroke::Decline => {
                self.confirm = None;
                self.validation_error = None;
                PlanAction::Handled
            }
            Stroke::Backspace => {
                if let Some(confirm) = self.confirm.as_mut() {
                    crate::text_edit::pop_last_grapheme(&mut confirm.answer_text);
                }
                self.validation_error = None;
                PlanAction::Handled
            }
            Stroke::Char(c) => {
                if let Some(confirm) = self.confirm.as_mut() {
                    confirm.answer_text.push(c);
                }
                self.validation_error = None;
                PlanAction::Handled
            }
            Stroke::Enter => {
                if self.decision.kind == yunta_domain::event::DecisionKind::Questions {
                    let missing = self.missing_required_questions();
                    if !missing.is_empty() {
                        let noun = if missing.len() == 1 {
                            "required question"
                        } else {
                            "required questions"
                        };
                        self.validation_error = Some(format!(
                            "Answer {noun} before confirming: {}",
                            missing.join(", ")
                        ));
                        return PlanAction::Handled;
                    }
                }
                let Some(confirm) = self.confirm.take() else {
                    return PlanAction::Handled;
                };
                self.validation_error = None;
                let idx = confirm.option_index;
                let text =
                    (!confirm.answer_text.trim().is_empty()).then(|| confirm.answer_text.clone());
                let answers = self.encoded_question_answers();
                if let Some(entry) = self.decision.menu.get(idx) {
                    return PlanAction::Resolve(DecisionResolveParams {
                        run_id: self.decision.run.clone(),
                        decision_id: self.decision.id.clone(),
                        option: entry.option.clone(),
                        text,
                        answers,
                        delegated_actor: None,
                    });
                }
                PlanAction::Handled
            }
            _ => PlanAction::Ignored,
        }
    }

    /// Selects place `index` directly (for pointer clicks on the `PlanDesk` rail/strip).
    pub fn select_place(&mut self, index: usize) {
        if index < self.places.len() {
            self.selected_place = index;
            self.opened_places.insert(index);
            self.scroll = 0;
            self.validation_error = None;
        }
    }

    /// Initiates 2-step confirmation for decision menu entry `option_index` (step 1 of 2;
    /// never resolves in a single click).
    pub fn pick_decision_option(&mut self, option_index: usize) {
        if let Some(entry) = self.decision.menu.get(option_index) {
            if entry.offered {
                self.confirm = Some(ConfirmPick {
                    option_index,
                    answer_text: String::new(),
                });
                self.validation_error = None;
            }
        }
    }

    /// Confirms the staged decision pick (step 2 of 2), enforcing required question answers.
    pub fn confirm_decision(&mut self) -> PlanAction {
        if self.confirm.is_none() {
            return PlanAction::Handled;
        }
        self.handle_confirm_key(Stroke::Enter)
    }

    /// Cancels any staged decision confirmation without resolving.
    pub fn cancel_confirm(&mut self) {
        self.confirm = None;
        self.validation_error = None;
    }

    /// Names places not yet opened during this visit for the 2-step confirmation summary.
    #[must_use]
    pub fn unopened_place_labels(&self) -> Vec<String> {
        self.places
            .iter()
            .enumerate()
            .filter(|(idx, _)| !self.opened_places.contains(idx))
            .map(|(_, p)| p.label.clone())
            .collect()
    }

    /// Renders this Plan Review Desk as a [`Doc`] using [`PlanDesk`] + [`yunta_render`],
    /// displaying only the selected place with preserved [`surco_core::Tone`] styling, side rail
    /// on wide viewports, proof toggle, active note highlight, and 2-step confirmation.
    #[must_use]
    pub fn render_doc(&self, beside: bool) -> Doc {
        let rail: Vec<(String, bool)> = self
            .places
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let mut text = p.label.clone();
                if p.kind == PlaceKind::DecidedForYou {
                    text.push_str(" [d]");
                } else if p.kind == PlaceKind::Findings {
                    text.push_str(" [f]");
                }
                if p.caution {
                    text.push_str(" !");
                }
                if p.note_count > 0 {
                    text.push_str(&format!(" ({})", p.note_count));
                }
                (text, i == self.selected_place)
            })
            .collect();

        let targets = self.note_targets();
        let active_passage = self.note_draft.as_ref().and_then(|draft| {
            targets
                .get(draft.target_index)
                .map(|t| (t.part.clone(), Self::target_passage(t, draft.span_len)))
        });
        let highlight = active_passage
            .as_ref()
            .map(|(part, passage)| NoteHighlight {
                part,
                passage: *passage,
            });

        let place_kind = self
            .places
            .get(self.selected_place)
            .map_or(PlanPlaceKind::TheChange, |p| p.kind.to_render_kind());
        let active_q = self.is_on_questions_place().then_some(self.active_question);
        let place_doc = render_decision_place(
            &self.decision,
            place_kind,
            self.show_proof,
            highlight,
            &self.question_answers,
            active_q,
        );

        let foot_prompt = if let Some(draft) = &self.note_draft {
            let target_opt = targets.get(draft.target_index);
            let target_desc = target_opt
                .map(|t| {
                    if let Some(ln) = t.line {
                        let end = ln.saturating_add(draft.span_len.saturating_sub(1));
                        if end > ln {
                            format!("{ln}-{end}@{}", t.part)
                        } else {
                            format!("{ln}@{}", t.part)
                        }
                    } else {
                        t.label.clone()
                    }
                })
                .unwrap_or_else(|| "plan".to_string());
            let replace_hint = target_opt
                .and_then(|t| self.find_existing_note_exact(t, draft.span_len))
                .map(|_| " (replaces existing note)")
                .unwrap_or("");
            format!(
                "Note on {target_desc}{replace_hint}: {}_ [enter save, tab stretch, esc cancel]",
                draft.text
            )
        } else if self.typing_question {
            let qid = self
                .decision
                .questions
                .as_ref()
                .and_then(|q| q.questions.get(self.active_question))
                .map(|q| q.id.as_str())
                .unwrap_or("question");
            let current = self
                .question_answers
                .get(qid)
                .map(String::as_str)
                .unwrap_or("");
            format!("Answer {qid}: {current}_ [enter done, esc cancel]")
        } else if let Some(confirm) = &self.confirm {
            let opt_line = self
                .decision
                .menu
                .get(confirm.option_index)
                .map(|e| format_menu_entry(confirm.option_index + 1, e, &self.decision))
                .unwrap_or_default();
            let unopened = self.unopened_place_labels();
            let unopened_text = if unopened.is_empty() {
                "all places opened".to_string()
            } else {
                format!("not opened: {}", unopened.join(", "))
            };
            let q_summary = self
                .decision
                .questions
                .as_ref()
                .map(|qdoc| {
                    let answered = self.encoded_question_answers().len();
                    format!(" | answers: {answered}/{}", qdoc.questions.len())
                })
                .unwrap_or_default();
            let err_suffix = self
                .validation_error
                .as_deref()
                .map(|msg| format!(" | {msg}"))
                .unwrap_or_default();
            format!(
                "Confirm {opt_line} ({unopened_text}{q_summary}){err_suffix} | text: {} [enter confirm, esc back]",
                confirm.answer_text
            )
        } else {
            let opts: Vec<String> = self
                .decision
                .menu
                .iter()
                .enumerate()
                .map(|(i, e)| format_menu_entry(i + 1, e, &self.decision))
                .collect();
            format!("{} | {}", self.decision.question, opts.join(" ; "))
        };

        let title = format!(
            "Plan review {} ({})",
            self.decision.id.as_str(),
            self.decision.node.as_str()
        );
        Doc::new().with(PlanDesk {
            title,
            beside,
            rail,
            body: place_doc,
            scroll: self.scroll,
            foot_prompt,
        })
    }
}

fn finding_relates_to_task(finding: &FindingView, task: &TaskItem) -> bool {
    let Some(loc) = finding.location.as_deref() else {
        return false;
    };
    let task_prefix = format!("task:{}", task.id.as_str());
    let proof_prefix = format!("proof:{}", task.id.as_str());
    if loc == task_prefix
        || loc.starts_with(&format!("{task_prefix}:"))
        || loc == proof_prefix
        || loc.starts_with(&format!("{proof_prefix}:"))
    {
        return true;
    }
    task.changes
        .iter()
        .any(|ch| loc == ch.at || loc.starts_with(&format!("{}:", ch.at)))
}

fn build_places(decision: &DecisionView) -> Vec<PlaceEntry> {
    let open_major_findings: Vec<&FindingView> = decision
        .findings
        .iter()
        .filter(|f| !f.settled && f.severity >= FindingSeverity::Major)
        .collect();
    let has_open_major = !open_major_findings.is_empty();

    let mut places = Vec::new();
    if decision.plan.is_some() || decision.questions.is_none() {
        places.push(PlaceEntry {
            kind: PlaceKind::TheChange,
            label: "the change".into(),
            caution: has_open_major,
            note_count: decision
                .notes
                .iter()
                .filter(|n| matches!(n.part, Part::Plan))
                .count(),
        });
    }

    if let Some(qdoc) = &decision.questions {
        if !qdoc.questions.is_empty() {
            places.push(PlaceEntry {
                kind: PlaceKind::Questions,
                label: format!("questions ({})", qdoc.questions.len()),
                caution: true,
                note_count: 0,
            });
        }
    }

    if let Some(plan) = &decision.plan {
        for (idx, task) in plan.tasks.iter().enumerate() {
            let note_count = decision
                .notes
                .iter()
                .filter(|n| match &n.part {
                    Part::Task { task: t }
                    | Part::Change { task: t, .. }
                    | Part::Proof { task: t }
                    | Part::ProofFile { task: t, .. } => t == &task.id,
                    _ => false,
                })
                .count();
            let task_has_major = open_major_findings
                .iter()
                .any(|f| finding_relates_to_task(f, task));
            places.push(PlaceEntry {
                kind: PlaceKind::Task(idx),
                label: format!("{}. {}", idx + 1, task.title),
                caution: task.unproven.is_some() || task_has_major,
                note_count,
            });
        }
        if !plan.choices.is_empty() {
            places.push(PlaceEntry {
                kind: PlaceKind::DecidedForYou,
                label: format!("decided for you ({})", plan.choices.len()),
                caution: false,
                note_count: decision
                    .notes
                    .iter()
                    .filter(|n| matches!(n.part, Part::Choice { .. }))
                    .count(),
            });
        }
        if !plan.out_of_scope.is_empty() {
            places.push(PlaceEntry {
                kind: PlaceKind::OutOfScope,
                label: format!("out of scope ({})", plan.out_of_scope.len()),
                caution: false,
                note_count: decision
                    .notes
                    .iter()
                    .filter(|n| matches!(n.part, Part::OutOfScope))
                    .count(),
            });
        }
        if !plan.risks.is_empty() {
            places.push(PlaceEntry {
                kind: PlaceKind::Risks,
                label: format!("risks ({})", plan.risks.len()),
                caution: false,
                note_count: decision
                    .notes
                    .iter()
                    .filter(|n| matches!(n.part, Part::Risks))
                    .count(),
            });
        }
    }

    if !decision.findings.is_empty() {
        places.push(PlaceEntry {
            kind: PlaceKind::Findings,
            label: format!("findings ({})", decision.findings.len()),
            caution: has_open_major,
            note_count: decision
                .notes
                .iter()
                .filter(|n| matches!(n.part, Part::Finding { .. }))
                .count(),
        });
    }

    if !decision.notes.is_empty() {
        places.push(PlaceEntry {
            kind: PlaceKind::YourNotes,
            label: format!("your notes ({})", decision.notes.len()),
            caution: false,
            note_count: 0,
        });
    }

    places
}
