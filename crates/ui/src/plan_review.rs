//! Interactive Plan Review Desk state machine for [`crate::app::YuntaApp`].
//!
//! Manages place selection in canonical index order (`the change`, numbered
//! tasks, `decided for you`, `out of scope`, `risks`, `findings`, `your notes`),
//! tracks unopened places for 2-step confirmation, supports inline note mode
//! with `↑`/`↓` mark movement and `tab`/`shift+tab` passage stretching, and
//! emits [`DecisionNoteParams`] / [`DecisionResolveParams`] identical to CLI.

use std::collections::{BTreeMap, BTreeSet};

use surco_core::{Doc, Line, Stroke, Tone};
use yunta_domain::document::{Part, Passage};
use yunta_protocol::methods::{DecisionNoteParams, DecisionResolveParams};
use yunta_protocol::views::DecisionView;
use yunta_render::pieces::PlanDesk;
use yunta_render::plan::format_menu_entry;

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
    YourNotes,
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
    /// Initializes Plan Review state opening on `the change` (index 0).
    #[must_use]
    pub fn open(decision: DecisionView) -> Self {
        let places = build_places(&decision);
        let mut opened_places = BTreeSet::new();
        opened_places.insert(0);
        Self {
            decision,
            places,
            selected_place: 0,
            opened_places,
            show_proof: false,
            scroll: 0,
            note_draft: None,
            confirm: None,
        }
    }

    /// Replaces the hydrated [`DecisionView`] (for example after saving a note)
    /// while preserving the active place and unopened-places tracking.
    pub fn refresh(&mut self, decision: DecisionView) {
        self.places = build_places(&decision);
        self.decision = decision;
        if self.selected_place >= self.places.len() && !self.places.is_empty() {
            self.selected_place = self.places.len() - 1;
        }
        self.note_draft = None;
    }

    /// Collects addressable note targets inside the currently selected place.
    #[must_use]
    pub fn note_targets(&self) -> Vec<NoteTarget> {
        let mut out = Vec::new();
        let Some(place) = self.places.get(self.selected_place) else {
            return out;
        };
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
                            for (path, content) in &self.decision.proof_files {
                                let total =
                                    u32::try_from(content.lines().count()).unwrap_or(1).max(1);
                                for ln in
                                    1..=total.min(u32::try_from(MAX_NOTE_TARGETS).unwrap_or(512))
                                {
                                    out.push(NoteTarget {
                                        part: Part::ProofFile {
                                            task: task.id.clone(),
                                            path: path.clone(),
                                        },
                                        line: Some(ln),
                                        max_line: Some(total),
                                        label: format!("{ln}@proof:{}:{path}", task.id.as_str()),
                                    });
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
                                for ln in
                                    1..=total.min(u32::try_from(MAX_NOTE_TARGETS).unwrap_or(512))
                                {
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
                    line: (total > 0).then_some(1),
                    max_line: (total > 0).then_some(total),
                    label: "out_of_scope".into(),
                });
            }
            PlaceKind::Risks => {
                let total = self
                    .decision
                    .plan
                    .as_ref()
                    .map_or(0, |p| u32::try_from(p.risks.len()).unwrap_or(0));
                out.push(NoteTarget {
                    part: Part::Risks,
                    line: (total > 0).then_some(1),
                    max_line: (total > 0).then_some(total),
                    label: "risks".into(),
                });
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
            PlaceKind::YourNotes => {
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

    /// Handles one keyboard [`Stroke`] in Plan Review, note mode, or 2-step confirm.
    pub fn handle_key(&mut self, stroke: Stroke) -> PlanAction {
        if self.note_draft.is_some() {
            return self.handle_note_key(stroke);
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
                self.scroll = self.scroll.saturating_add(1);
                PlanAction::Handled
            }
            Stroke::Up | Stroke::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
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
                    self.note_draft = Some(NoteDraft {
                        target_index: 0,
                        span_len: 1,
                        text: String::new(),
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

    fn handle_note_key(&mut self, stroke: Stroke) -> PlanAction {
        let targets = self.note_targets();
        let Some(draft) = self.note_draft.as_mut() else {
            return PlanAction::Ignored;
        };
        match stroke {
            Stroke::Decline => {
                self.note_draft = None;
                PlanAction::Handled
            }
            Stroke::Up => {
                draft.target_index = draft.target_index.saturating_sub(1);
                PlanAction::Handled
            }
            Stroke::Down => {
                if draft.target_index + 1 < targets.len() {
                    draft.target_index += 1;
                }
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
                draft.text.pop();
                PlanAction::Handled
            }
            Stroke::Char(c) => {
                draft.text.push(c);
                PlanAction::Handled
            }
            Stroke::Enter => {
                let target_idx = draft.target_index;
                let span_len = draft.span_len;
                let text = draft.text.clone();
                if let Some(target) = targets.get(target_idx) {
                    let passage = target.line.and_then(|start| {
                        let end = start.saturating_add(span_len.saturating_sub(1));
                        let capped = target.max_line.map_or(end, |m| end.min(m));
                        Passage::new(start, capped).ok()
                    });
                    let params = DecisionNoteParams {
                        run_id: self.decision.run.clone(),
                        decision_id: self.decision.id.clone(),
                        part: target.part.clone(),
                        passage,
                        text,
                    };
                    self.note_draft = None;
                    return PlanAction::SaveNote(params);
                }
                self.note_draft = None;
                PlanAction::Handled
            }
            _ => PlanAction::Ignored,
        }
    }

    fn handle_confirm_key(&mut self, stroke: Stroke) -> PlanAction {
        let Some(confirm) = self.confirm.as_mut() else {
            return PlanAction::Ignored;
        };
        match stroke {
            Stroke::Decline => {
                self.confirm = None;
                PlanAction::Handled
            }
            Stroke::Backspace => {
                confirm.answer_text.pop();
                PlanAction::Handled
            }
            Stroke::Char(c) => {
                confirm.answer_text.push(c);
                PlanAction::Handled
            }
            Stroke::Enter => {
                let idx = confirm.option_index;
                let text =
                    (!confirm.answer_text.trim().is_empty()).then(|| confirm.answer_text.clone());
                self.confirm = None;
                if let Some(entry) = self.decision.menu.get(idx) {
                    return PlanAction::Resolve(DecisionResolveParams {
                        run_id: self.decision.run.clone(),
                        decision_id: self.decision.id.clone(),
                        option: entry.option.clone(),
                        text,
                        answers: BTreeMap::new(),
                        delegated_actor: None,
                    });
                }
                PlanAction::Handled
            }
            _ => PlanAction::Ignored,
        }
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

    /// Renders this Plan Review Desk as a [`Doc`] using [`PlanDesk`] + [`yunta_render`].
    #[must_use]
    pub fn render_doc(&self, beside: bool) -> Doc {
        let rail: Vec<(String, bool)> = self
            .places
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let mut text = p.label.clone();
                if p.caution {
                    text.push_str(" !");
                }
                if p.note_count > 0 {
                    text.push_str(&format!(" ({})", p.note_count));
                }
                (text, i == self.selected_place)
            })
            .collect();

        let mut body = Vec::new();
        if !beside {
            let strip: String = rail
                .iter()
                .map(|(label, active)| {
                    if *active {
                        format!("[{label}]")
                    } else {
                        label.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" | ");
            body.push(strip);
        }

        // Render the active place's content via `yunta-render` decision doc lines.
        let full_doc = yunta_render::plan::render_decision(&self.decision);
        let cells = surco_core::Cells::unicode(100);
        let rendered_lines: Vec<String> = full_doc
            .cells(&cells)
            .into_iter()
            .map(|l| l.text())
            .skip(self.scroll)
            .collect();
        body.extend(rendered_lines);

        let foot_prompt = if let Some(draft) = &self.note_draft {
            let targets = self.note_targets();
            let target_desc = targets
                .get(draft.target_index)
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
            format!(
                "Note on {target_desc}: {}_ [enter save, tab stretch, esc cancel]",
                draft.text
            )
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
            format!(
                "Confirm {opt_line} ({unopened_text}) | text: {} [enter confirm, esc back]",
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
        let desk_rail = if beside { rail } else { Vec::new() };
        let _header_line = Line::new().push(Tone::Strong, &title);
        Doc::new().with(PlanDesk {
            title,
            rail: desk_rail,
            body,
            foot_prompt,
        })
    }
}

fn build_places(decision: &DecisionView) -> Vec<PlaceEntry> {
    let mut places = vec![PlaceEntry {
        kind: PlaceKind::TheChange,
        label: "the change".into(),
        caution: !decision.findings.is_empty(),
        note_count: decision
            .notes
            .iter()
            .filter(|n| matches!(n.part, Part::Plan))
            .count(),
    }];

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
            places.push(PlaceEntry {
                kind: PlaceKind::Task(idx),
                label: format!("{}. {}", idx + 1, task.title),
                caution: task.unproven.is_some(),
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
            caution: decision.findings.iter().any(|f| !f.settled),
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
            note_count: decision.notes.len(),
        });
    }

    places
}
