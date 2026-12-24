//! GPU-accelerated 7-place Plan Review Desk, virtualized `tree-sitter` unified &
//! side-by-side split diff viewer, passage-keyed inline notes, structured question
//! controls, and syntax-highlighted file buffer renderer.
//!
//! All syntax spans map 1:1 to `surco_tokens::SyntaxPalette` via [`crate::syntax`].
//! On wide panes the questions and action strip sit beside the evidence. Smaller panes
//! put the strip below it. Both layouts arm the same [`ConfirmationSheet`].
//!
//! Words come from the view: an option's button reads the engine's label when the view gives
//! one, and the summary paints the drift a failure carries as the engine words it. A withheld
//! option's button reads the decision again when pressed, because what withholds it (the
//! configuration `rebind` applies) can change while the decision waits and no event says so.
//!
//! The text a decision's place says about the decision (question, drift, its message, buttons)
//! comes from one list, [`decision_place_lines`], and the paint draws that list with no second
//! source of text: GPUI's test context reads an element's bounds but not its text, so a test of
//! the list is how a test reads what the window says. The message (a withheld option's reason,
//! what an answer applied, a refusal) shows on the place, so it shows in the window that holds
//! the decision, the main one or a torn-off one, one row per line.

use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::Instant;

use gpui::{
    div, prelude::*, px, uniform_list, App, Context, Entity, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, Render, SharedString, UniformListScrollHandle, Window,
};
use yunta_domain::document::{
    FindingSeverity, Part, Passage, QuestionType, TaskCriterion, TaskItem,
};
use yunta_domain::id::{DecisionId, OptionId, RunId};
use yunta_protocol::methods::DecisionNoteParams;
use yunta_protocol::views::{DecisionMenuEntry, DecisionView, FindingView};
use yunta_render::plan::{option_label, runner_change_line};

use super::components::{heading, plural, run_identity, stage_name, stages, Icon};
use crate::actions::PRIMARY_MOD_LABEL;
use crate::connection::DaemonConnection;
use crate::next_model::StoppedPlace;
use crate::syntax::{
    build_diff_rows_from_decision_lines, highlight_lines, to_split_rows, DiffLineKind, DiffRow,
    LanguageId, SplitDiffCell, SplitDiffRow, SyntaxSpan,
};
use crate::theme::{mono_font_family, DesktopTheme};
use crate::views::confirmation::ConfirmationSheet;
use crate::views::going_on::GoingOnView;
use crate::views::render_operation_inputs_card;
use crate::views::text_input::{TextInput, TextInputEvent};
use crate::workspace::{
    short_decision_id, DecisionWords, DesktopStore, DiffViewMode, OperationalState, PlanPlace,
    WindowOrigin,
};

/// A 330px decision column leaves at least 550px for the file and line gutters.
const REVIEW_SPLIT_WIDTH: f32 = 880.0;

/// Line-number gutter width in logical pixels for unified diff rows (`42px`).
const DIFF_GUTTER_PX: f32 = 42.0;

/// Maximum scrollable height in logical pixels for read-only operation inputs on a decision (`240px`).
const DECISION_OPERATION_INPUTS_MAX_HEIGHT_PX: f32 = 240.0;

/// A private passage belongs to a single decision, even if the next round edits the same lines.
pub(super) struct DraftPassage<'a> {
    file: &'a str,
    start: usize,
    end: usize,
    text: &'a str,
}

pub(super) fn draft_passages<'a>(
    state: &'a DesktopStore,
    run: &RunId,
    decision: &DecisionId,
) -> impl Iterator<Item = DraftPassage<'a>> {
    let prefix = format!("{decision}:");
    state
        .sessions
        .get(run.as_str())
        .into_iter()
        .flat_map(|session| &session.note_drafts)
        .filter_map(move |(key, text)| {
            let (range, file) = key.strip_prefix(&prefix)?.split_once('@')?;
            let (start, end) = range.split_once('-').unwrap_or((range, range));
            let start = start.parse().ok()?;
            let end = end.parse().ok()?;
            (start > 0 && start <= end && !file.is_empty() && !text.trim().is_empty()).then_some(
                DraftPassage {
                    file,
                    start,
                    end,
                    text,
                },
            )
        })
}

/// Exact task/path prefix matcher pairing findings to plan tasks without naive substring collisions.
#[must_use]
pub fn finding_matches_task(finding: &FindingView, task: &TaskItem) -> bool {
    let Some(loc) = finding
        .location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let tid = task.id.as_str();
    if loc == tid
        || loc.strip_prefix(tid).is_some_and(|rest| {
            rest.starts_with(':') || rest.starts_with('/') || rest.starts_with(' ')
        })
    {
        return true;
    }
    if let Some(after_task) = loc.strip_prefix("task:") {
        if after_task == tid
            || after_task
                .strip_prefix(tid)
                .is_some_and(|rest| rest.starts_with(':') || rest.starts_with('/'))
        {
            return true;
        }
    }
    let loc_path = loc.split(':').next().unwrap_or(loc);
    let matches_change = task.changes.iter().any(|ch| {
        let target = ch.at.trim();
        !target.is_empty()
            && (loc_path == target
                || loc_path
                    .strip_prefix(target)
                    .is_some_and(|rest| rest.starts_with('/')))
    });
    if matches_change {
        return true;
    }
    task.criteria.iter().any(|crit| match crit {
        TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => {
            proof.iter().any(|pf| {
                let target = pf.trim();
                !target.is_empty()
                    && (loc_path == target
                        || loc_path
                            .strip_prefix(target)
                            .is_some_and(|rest| rest.starts_with('/')))
            })
        }
        TaskCriterion::Gone { .. } => false,
    })
}

/// Centers a bounded strip of workflow stages on the active node.
#[must_use]
pub fn windowed_rail_range(total: usize, active: usize, max_visible: usize) -> (usize, usize) {
    if total <= max_visible || max_visible == 0 {
        return (0, total);
    }
    let half = max_visible / 2;
    let start = active.saturating_sub(half).min(total - max_visible);
    (start, start + max_visible)
}

/// Stateful GPUI entity hosting the 7-place Plan Review Desk, virtualized `tree-sitter`
/// diff viewer, inline passage note composer, and structured question inputs.
pub struct PlanReviewView {
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
    confirmation: Option<Entity<ConfirmationSheet>>,
    origin: WindowOrigin,
    run_id: Option<RunId>,
    decision_id: Option<DecisionId>,
    focus: FocusHandle,
    diff_scroll: UniformListScrollHandle,
    note_input: Entity<TextInput>,
    /// Another model for the session a decision is about, once a decision shows one.
    going_on: Option<Entity<GoingOnView>>,
    question_inputs: BTreeMap<(RunId, DecisionId, String), Entity<TextInput>>,
    active_place: PlanPlace,
    last_store_place: PlanPlace,
    active_diff_file: Option<String>,
    selected_line_anchor: Option<usize>,
    selected_line_end: Option<usize>,
    note_composer_open: bool,
    note_composer_text: String,
    last_seen_committed_note_seq: u64,
    panel_collapsed: bool,
    last_diff_mode: DiffViewMode,
    cached_diff_sig: Option<(DecisionId, String, u64)>,
    cached_unified: Vec<DiffRow>,
    cached_split: Vec<SplitDiffRow>,
}

impl Focusable for PlanReviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PlanReviewView {
    /// Creates a new [`PlanReviewView`] scoped to `origin`.
    pub fn new(
        store: Entity<DesktopStore>,
        connection: Entity<DaemonConnection>,
        confirmation: Option<Entity<ConfirmationSheet>>,
        origin: WindowOrigin,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = store.read(cx).theme;
        let note_input = cx.new(|cx| {
            TextInput::new(
                "Add inline passage note (Enter to attach, Esc to close)...",
                false,
                theme,
                cx,
            )
        });

        let store_for_note = store.clone();
        cx.subscribe(&note_input, move |this, _, event, cx| match event {
            TextInputEvent::Changed(text) => {
                this.note_composer_text = text.clone();
                if let (Some(run_id), Some(key)) = (&this.run_id, this.current_passage_key()) {
                    let run_id = run_id.clone();
                    store_for_note.update(cx, |s, _| {
                        s.set_note_draft_for_run(&run_id, key, text.clone());
                    });
                }
            }
            TextInputEvent::Submitted(_) => {
                this.submit_inline_note(cx);
            }
            TextInputEvent::Left(_) => {}
            TextInputEvent::Cancelled => {
                this.note_composer_open = false;
                cx.notify();
            }
        })
        .detach();

        cx.observe(&store, |this, store, cx| {
            let (theme, committed) = {
                let s = store.read(cx);
                (s.theme, s.last_committed_note.clone())
            };
            if let Some((rid, did, committed_key, submitted_text, seq)) = committed {
                if seq > this.last_seen_committed_note_seq {
                    this.last_seen_committed_note_seq = seq;
                    let matches_target = this.run_id.as_ref() == Some(&rid)
                        && this.decision_id.as_ref() == Some(&did);
                    let matches_key = committed_key.is_empty()
                        || this.current_passage_key().as_deref() == Some(committed_key.as_str());
                    let matches_text = this.note_composer_text == submitted_text;
                    if matches_target && matches_key && matches_text {
                        this.note_composer_text.clear();
                        this.note_composer_open = false;
                        this.note_input.update(cx, |inp, cx| inp.clear(cx));
                    }
                }
            }
            let disabled = this
                .decision_id
                .as_ref()
                .is_none_or(|id| !store.read(cx).review_editable(id));
            this.note_input.update(cx, |inp, _| {
                inp.set_theme(theme);
                inp.set_disabled(disabled, None);
            });
            for ((_, id, _), inp) in &this.question_inputs {
                let disabled = !store.read(cx).review_editable(id);
                inp.update(cx, |i, _| {
                    i.set_theme(theme);
                    i.set_disabled(disabled, None);
                });
            }
            cx.notify();
        })
        .detach();

        let (initial_place, initial_mode, initial_committed_seq) = {
            let s = store.read(cx);
            (
                s.plan_review_ui.active_place,
                s.plan_review_ui.diff_mode,
                s.last_committed_note
                    .as_ref()
                    .map_or(0, |(_, _, _, _, seq)| *seq),
            )
        };

        Self {
            store,
            connection,
            confirmation,
            origin,
            run_id: None,
            decision_id: None,
            focus: cx.focus_handle(),
            diff_scroll: UniformListScrollHandle::new(),
            note_input,
            going_on: None,
            question_inputs: BTreeMap::new(),
            active_place: initial_place,
            last_store_place: initial_place,
            active_diff_file: None,
            selected_line_anchor: None,
            selected_line_end: None,
            note_composer_open: false,
            note_composer_text: String::new(),
            last_seen_committed_note_seq: initial_committed_seq,
            panel_collapsed: false,
            last_diff_mode: initial_mode,
            cached_diff_sig: None,
            cached_unified: Vec::new(),
            cached_split: Vec::new(),
        }
    }

    /// Binds this view to a specific `(run_id, decision_id)` before rendering.
    pub fn set_target(&mut self, run_id: RunId, decision_id: DecisionId) {
        if self.run_id.as_ref() != Some(&run_id) || self.decision_id.as_ref() != Some(&decision_id)
        {
            if self.decision_id.is_some() {
                self.active_place = PlanPlace::Summary;
            }
            self.run_id = Some(run_id);
            self.decision_id = Some(decision_id);
            self.active_diff_file = None;
            self.selected_line_anchor = None;
            self.selected_line_end = None;
            self.note_composer_open = false;
            self.note_composer_text.clear();
            self.cached_diff_sig = None;
        }
    }

    fn current_passage_key(&self) -> Option<String> {
        let dec_id = self.decision_id.as_ref()?;
        let file = self.active_diff_file.as_deref()?;
        let start = self.selected_line_anchor?;
        let end = self.selected_line_end.unwrap_or(start);
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        if lo == hi {
            Some(format!("{dec_id}:{lo}@{file}"))
        } else {
            Some(format!("{dec_id}:{lo}-{hi}@{file}"))
        }
    }

    fn select_diff_line(
        &mut self,
        file: Option<String>,
        line: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(f) = file {
            self.active_diff_file = Some(f);
        }
        if shift && self.selected_line_anchor.is_some() {
            self.selected_line_end = Some(line);
        } else {
            self.selected_line_anchor = Some(line);
            self.selected_line_end = Some(line);
        }
        self.note_composer_open = true;
        // Restore any previously typed draft for this decision and passage range.
        let saved = self.current_passage_key().and_then(|key| {
            let s = self.store.read(cx);
            self.run_id
                .as_ref()
                .and_then(|rid| s.sessions.get(rid.as_str()))
                .and_then(|sess| sess.note_drafts.get(&key).cloned())
        });
        let text = saved.unwrap_or_default();
        self.note_composer_text = text.clone();
        self.note_input
            .update(cx, |inp, cx| inp.reset_text(text, cx));
        let handle = self.note_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn draft_rows(
        &self,
        dec: &DecisionView,
        theme: &DesktopTheme,
        cx: &Context<Self>,
    ) -> Vec<gpui::Div> {
        let state = self.store.read(cx);
        let drafts = draft_passages(state, &dec.run, &dec.id);
        drafts
            .enumerate()
            .map(|(idx, draft)| {
                let file = draft.file.to_owned();
                let (start, end) = (draft.start, draft.end);
                let range = if start == end {
                    format!("L{start}")
                } else {
                    format!("L{start}-L{end}")
                };
                let can_edit = state.review_editable(&dec.id)
                    && (dec.diff_files.contains_key(&file) || dec.proof_files.contains_key(&file));
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap(theme.scaled(6.))
                    .p(theme.scaled(14.))
                    .rounded(theme.scaled(7.))
                    .bg(theme.surface_subtle())
                    .child(heading(
                        format!("Unsent draft · {file} · {range}"),
                        13.,
                        theme,
                    ))
                    .child(
                        div()
                            .text_size(theme.scaled(13.))
                            .child(draft.text.to_owned()),
                    )
                    .when(can_edit, |row| {
                        row.child(
                            div()
                                .id(("resume-draft", idx))
                                .debug_selector(|| format!("resume-draft-{idx}"))
                                .cursor_pointer()
                                .text_color(theme.tone_accent_fg())
                                .text_size(theme.scaled(12.))
                                .child("Continue writing")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let Some(id) = &this.decision_id else { return };
                                    let store = this.store.clone();
                                    let state = store.read(cx);
                                    if !state.review_editable(id) {
                                        return;
                                    }
                                    let Some(dec) = state.loaded_decisions.get(id) else {
                                        return;
                                    };
                                    this.ensure_diff_cache(&file, dec, state);
                                    this.active_place = PlanPlace::Diff;
                                    this.selected_line_anchor = Some(start);
                                    this.select_diff_line(
                                        Some(file.clone()),
                                        end,
                                        true,
                                        window,
                                        cx,
                                    );
                                    if let Some(ix) = this
                                        .cached_unified
                                        .iter()
                                        .position(|r| r.new_line == Some(start))
                                    {
                                        this.diff_scroll
                                            .scroll_to_item(ix, gpui::ScrollStrategy::Center);
                                    }
                                })),
                        )
                    })
            })
            .collect()
    }

    /// How to go on with another model from the session `decision` is about.
    fn going_on(
        &mut self,
        decision: &DecisionId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<GoingOnView>> {
        let loaded = self.store.read(cx).loaded_decisions.get(decision);
        loaded?.stopped_on.as_ref()?;
        let view = self.going_on.get_or_insert_with(|| {
            cx.new(|cx| {
                GoingOnView::new(
                    self.store.clone(),
                    self.connection.clone(),
                    self.confirmation.clone(),
                    self.origin,
                    window,
                    cx,
                )
            })
        });
        let place = StoppedPlace::Decision(decision.clone());
        view.update(cx, |view, cx| view.show(place, cx));
        view.read(cx).offers(cx).then(|| view.clone())
    }

    fn is_any_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        let going_on = self.going_on.as_ref();
        if going_on.is_some_and(|view| view.read(cx).is_picking(cx)) {
            return true;
        }
        if self.note_input.read(cx).focus_handle(cx).is_focused(window) {
            return true;
        }
        self.question_inputs
            .values()
            .any(|inp| inp.read(cx).focus_handle(cx).is_focused(window))
    }

    fn submit_inline_note(&mut self, cx: &mut Context<Self>) {
        let (Some(run_id), Some(decision_id)) = (self.run_id.clone(), self.decision_id.clone())
        else {
            return;
        };
        let s = self.store.read(cx);
        if !s.can_answer_decision(&decision_id)
            || !s.online()
            || s.stale_decisions.contains(&decision_id)
            || !s.loaded_decisions.get(&decision_id).is_some_and(|d| d.open)
        {
            return;
        }
        let raw_draft = self.note_composer_text.clone();
        let text = raw_draft.trim().to_string();
        if text.is_empty() {
            return;
        }
        let passage_opt = self.selected_line_anchor.map(|a| {
            let b = self.selected_line_end.unwrap_or(a);
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            Passage {
                start: lo as u32,
                end: hi as u32,
            }
        });
        let file_opt = self.active_diff_file.clone();
        let (part, effective_passage) = if let Some(ref f) = file_opt {
            let dec_opt = self
                .store
                .read(cx)
                .loaded_decisions
                .get(&decision_id)
                .cloned();
            if let Some(dec) = dec_opt {
                if dec.proof_files.contains_key(f) {
                    let matching_task = dec.plan.as_ref().and_then(|p| {
                        p.tasks
                            .iter()
                            .find(|t| {
                                t.criteria.iter().any(|c| match c {
                                    TaskCriterion::Cmd { proof, .. }
                                    | TaskCriterion::Run { proof, .. } => {
                                        proof.iter().any(|pf| pf == f)
                                    }
                                    TaskCriterion::Gone { .. } => false,
                                })
                            })
                            .or_else(|| p.tasks.first())
                            .map(|t| t.id.clone())
                    });
                    if let Some(task) = matching_task {
                        (
                            Part::ProofFile {
                                task,
                                path: f.clone(),
                            },
                            passage_opt,
                        )
                    } else {
                        (Part::Plan, None)
                    }
                } else if dec.diff_files.contains_key(f) {
                    (Part::ChangedFile { path: f.clone() }, passage_opt)
                } else {
                    (Part::Plan, None)
                }
            } else {
                (Part::Plan, None)
            }
        } else {
            (Part::Plan, None)
        };

        let params = DecisionNoteParams {
            run_id,
            decision_id,
            part,
            passage: effective_passage,
            text,
            delegated_actor: None,
        };
        let draft_key = self.current_passage_key();
        // Draft and inline composer stay intact until `decision.note` succeeds.
        self.connection.update(cx, |conn, cx| {
            conn.add_decision_note_with_raw_draft(params, draft_key, Some(raw_draft), cx);
        });
        cx.notify();
    }

    fn open_diff_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.active_diff_file = Some(path.clone());
        self.active_place = PlanPlace::Diff;
        self.selected_line_anchor = None;
        self.selected_line_end = None;
        self.note_composer_open = false;
        self.note_composer_text.clear();
        self.note_input.update(cx, |inp, cx| inp.clear(cx));
        self.diff_scroll
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
        self.mark_and_emit_place_opened(path, cx);
        cx.notify();
    }

    fn mark_and_emit_place_opened(&self, place: String, cx: &mut Context<Self>) {
        let (Some(run_id), Some(decision_id)) = (self.run_id.clone(), self.decision_id.clone())
        else {
            return;
        };
        let newly_opened = self.store.update(cx, |s, cx| {
            let added = s.mark_place_opened_for_decision(&run_id, &decision_id, place.clone());
            if added {
                cx.notify();
            }
            added
        });
        if newly_opened {
            self.connection.update(cx, |conn, cx| {
                conn.mark_decision_place_opened(run_id, decision_id, place, cx);
            });
        }
    }

    fn ensure_diff_cache(&mut self, file: &str, dec: &DecisionView, store: &DesktopStore) {
        let raw_entries: Vec<(usize, String)> = if let Some(entries) = dec.diff_files.get(file) {
            entries.clone()
        } else if let Some(proof) = dec.proof_files.get(file) {
            proof
                .lines()
                .enumerate()
                .map(|(i, l)| (i + 1, l.to_string()))
                .collect()
        } else if let Some(cached) = store.file_content_for_session(dec.run.as_str(), file) {
            cached
                .lines()
                .enumerate()
                .map(|(i, l)| (i + 1, l.to_string()))
                .collect()
        } else {
            Vec::new()
        };

        let mut hasher = DefaultHasher::new();
        raw_entries.hash(&mut hasher);
        let sig = (dec.id.clone(), file.to_string(), hasher.finish());
        if self.cached_diff_sig.as_ref() == Some(&sig) {
            return;
        }
        let unified = build_diff_rows_from_decision_lines(file, &raw_entries);
        let split = to_split_rows(&unified);
        self.cached_unified = unified;
        self.cached_split = split;
        self.cached_diff_sig = Some(sig);
        self.diff_scroll
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
    }

    fn ensure_question_inputs(&mut self, dec: &DecisionView, cx: &mut Context<Self>) {
        let Some(ref qdoc) = dec.questions else {
            return;
        };
        let Some(run_id) = self.run_id.clone() else {
            return;
        };
        let state = self.store.read(cx);
        let theme = state.theme;
        let disabled = !state.review_editable(&dec.id);

        for q in &qdoc.questions {
            if q.kind != QuestionType::Text {
                continue;
            }
            let qid = q.id.to_string();
            let map_key = (run_id.clone(), dec.id.clone(), qid.clone());
            if self.question_inputs.contains_key(&map_key) {
                continue;
            }
            let initial = self
                .store
                .read(cx)
                .question_answer(&run_id, &dec.id, &qid)
                .map(str::to_string)
                .unwrap_or_default();
            let inp = cx.new(|cx| {
                let mut t = TextInput::new("Type answer...", false, theme, cx);
                t.set_disabled(disabled, None);
                if !initial.is_empty() {
                    t.set_text(initial, cx);
                }
                t
            });
            let store_for_q = self.store.clone();
            let run_id_cb = run_id.clone();
            let dec_id_cb = dec.id.clone();
            let qid_for_cb = qid.clone();
            cx.subscribe(&inp, move |_, _, ev, cx| {
                if let TextInputEvent::Changed(val) = ev {
                    store_for_q.update(cx, |s, cx| {
                        s.set_question_answer_for_run_decision(
                            &run_id_cb,
                            &dec_id_cb,
                            &qid_for_cb,
                            val.clone(),
                        );
                        cx.notify();
                    });
                }
            })
            .detach();
            self.question_inputs.insert(map_key, inp);
        }
    }

    fn arm_option(&self, opt: OptionId, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(run_id), Some(decision_id)) = (self.run_id.clone(), self.decision_id.clone())
        else {
            return;
        };
        let armed = self.store.update(cx, |s, cx| {
            s.arm_confirmation(run_id, decision_id, opt, self.origin, Instant::now());
            cx.notify();
            s.armed_confirmation
                .as_ref()
                .is_some_and(|a| a.source_window == self.origin)
        });
        if armed {
            if let Some(ref sheet) = self.confirmation {
                sheet.update(cx, |sh, cx| sh.focus_dialog(window, cx));
            }
        }
    }

    /// What a press on an option's button does. An offered option opens its confirmation. A
    /// withheld one says why and reads the decision again once; the fresh decision opens the
    /// confirmation when it offers the option.
    pub fn press_option(&mut self, option: OptionId, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(run_id), Some(decision_id)) = (self.run_id.clone(), self.decision_id.clone())
        else {
            return;
        };
        let withheld = self
            .store
            .read(cx)
            .loaded_decisions
            .get(&decision_id)
            .and_then(|dec| dec.menu.iter().find(|entry| entry.option == option))
            .is_some_and(|entry| !entry.offered);
        if !withheld {
            self.arm_option(option, window, cx);
            return;
        }
        let origin = self.origin;
        let read_again = self.store.update(cx, |s, cx| {
            let read_again =
                s.ask_withheld_option(run_id.clone(), decision_id.clone(), option, origin);
            cx.notify();
            read_again
        });
        if read_again {
            self.connection
                .update(cx, |conn, cx| conn.load_decision(run_id, decision_id, cx));
        }
    }

    pub(crate) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        if ks.modifiers.modified() || self.is_any_text_input_focused(window, cx) {
            return;
        }
        let Some(id) = self.decision_id.clone() else {
            return;
        };
        let s = self.store.read(cx);
        let Some(dec) = s.loaded_decisions.get(&id) else {
            return;
        };
        match ks.key.as_str() {
            "left" | "right" => {
                let index = PlanPlace::ALL
                    .iter()
                    .position(|place| *place == self.active_place)
                    .unwrap_or_default();
                let next = if ks.key == "left" {
                    index.saturating_sub(1)
                } else {
                    index + 1
                };
                if let Some(place) = PlanPlace::ALL.get(next) {
                    self.active_place = *place;
                }
            }
            "d" => self.active_place = PlanPlace::Diff,
            "p" => self.store.update(cx, |s, cx| {
                s.plan_review_ui.show_proof = !s.plan_review_ui.show_proof;
                cx.notify();
            }),
            "q" => self.active_place = PlanPlace::Questions,
            "n" if self.active_place == PlanPlace::Diff && s.review_editable(&id) => {
                let Some((_, file, _)) = &self.cached_diff_sig else {
                    return;
                };
                if !dec.diff_files.contains_key(file) && !dec.proof_files.contains_key(file) {
                    return;
                }
                if let Some(line) = self
                    .selected_line_anchor
                    .or_else(|| self.cached_unified.iter().find_map(|row| row.new_line))
                {
                    self.select_diff_line(Some(file.clone()), line, false, window, cx);
                }
            }
            "up" | "down" if self.active_place == PlanPlace::Diff => {
                let current = self.selected_line_anchor.unwrap_or_default();
                let mut candidates = self
                    .cached_unified
                    .iter()
                    .enumerate()
                    .filter_map(|(i, row)| row.new_line.map(|line| (i, line)));
                let next = if ks.key == "down" {
                    candidates.find(|(_, line)| *line > current)
                } else {
                    candidates.rfind(|(_, line)| *line < current)
                };
                if let Some((ix, line)) = next {
                    self.selected_line_anchor = Some(line);
                    self.selected_line_end = Some(line);
                    self.diff_scroll
                        .scroll_to_item(ix, gpui::ScrollStrategy::Center);
                }
            }
            key if !event.is_held => {
                let Some(index) = key.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else {
                    return;
                };
                let Some(entry) = dec.menu.get(index).filter(|option| option.offered) else {
                    return;
                };
                self.arm_option(entry.option.clone(), window, cx);
            }
            _ => return,
        }
        cx.notify();
        cx.stop_propagation();
    }
}

impl Render for PlanReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (Some(run_id), Some(decision_id)) = (self.run_id.clone(), self.decision_id.clone())
        else {
            return div().into_any_element();
        };

        let pending_jump = self
            .store
            .read(cx)
            .pending_plan_jump
            .as_ref()
            .filter(|(orig, id, _, _)| *orig == self.origin && *id == decision_id)
            .cloned();
        if let Some((_, _, jump_place, jump_file)) = pending_jump {
            self.last_store_place = self.store.read(cx).plan_review_ui.active_place;
            self.active_place = jump_place;
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
            if let Some(f) = jump_file {
                self.active_diff_file = Some(f);
            }
            self.store.update(cx, |s, _| {
                s.pending_plan_jump = None;
            });
        }

        let (
            theme,
            dec_opt,
            store_place,
            diff_mode,
            show_proof,
            op_state,
            is_readonly,
            is_remote,
            worktree,
            opened_places,
            unanswered,
            words,
        ) = {
            let s = self.store.read(cx);
            let dec = s.loaded_decisions.get(&decision_id).cloned();
            let opened = s.opened_places_for_decision(&run_id, &decision_id);
            let unanswered = s.unanswered_required_questions(&run_id, &decision_id);
            (
                s.theme,
                dec,
                s.plan_review_ui.active_place,
                s.plan_review_ui.diff_mode,
                s.plan_review_ui.show_proof,
                s.operational_state.clone(),
                !s.can_answer_decision(&decision_id)
                    || !s.online()
                    || s.stale_decisions.contains(&decision_id),
                s.active_daemon.is_remote,
                s.local_worktree_for_run(&run_id),
                opened,
                unanswered,
                s.decision_words(&decision_id).cloned(),
            )
        };

        if store_place != self.last_store_place {
            self.last_store_place = store_place;
            self.active_place = store_place;
        }
        if diff_mode != self.last_diff_mode {
            self.last_diff_mode = diff_mode;
            self.diff_scroll
                .scroll_to_item(0, gpui::ScrollStrategy::Top);
        }

        let Some(dec) = dec_opt else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme.scaled(12.5))
                .text_color(theme.ink_muted())
                .child("Loading plan decision...")
                .into_any_element();
        };

        // A session switch can notify observers before this pane binds the new decision.
        self.note_input.update(cx, |input, _| {
            input.set_disabled(is_readonly || !dec.open, None)
        });
        self.ensure_question_inputs(&dec, cx);
        let lines = decision_place_lines(&dec, words.as_ref());

        let mut diff_file_names: Vec<String> = dec.diff_files.keys().cloned().collect();
        if diff_file_names.is_empty() {
            if let Some(ref plan) = dec.plan {
                for t in &plan.tasks {
                    for ch in &t.changes {
                        if !diff_file_names.contains(&ch.at) {
                            diff_file_names.push(ch.at.clone());
                        }
                    }
                }
            }
        }
        for pf in dec.proof_files.keys() {
            if !diff_file_names.contains(pf) {
                diff_file_names.push(pf.clone());
            }
        }
        let active_file = self
            .active_diff_file
            .clone()
            .filter(|f| diff_file_names.contains(f))
            .or_else(|| diff_file_names.first().cloned());

        // Automatically mark displayed places as opened without triggering redundant redraws.
        let mut to_mark: Vec<String> = Vec::new();
        let active_key = self.active_place.place_key().to_string();
        if !opened_places.contains(&active_key) {
            to_mark.push(active_key);
        }
        if self.active_place == PlanPlace::Diff {
            if let Some(ref f) = active_file {
                if !opened_places.contains(f) {
                    to_mark.push(f.clone());
                }
            }
        } else if self.active_place == PlanPlace::Proof && show_proof {
            for pf in dec.proof_files.keys() {
                if !opened_places.contains(pf) {
                    to_mark.push(pf.clone());
                }
            }
        }
        if !to_mark.is_empty()
            && self.store.read(cx).online()
            && !self.store.read(cx).stale_decisions.contains(&decision_id)
        {
            let newly_marked = self.store.update(cx, |s, _| {
                let mut added = Vec::new();
                for key in to_mark {
                    if s.mark_place_opened_for_decision(&run_id, &decision_id, key.clone()) {
                        added.push(key);
                    }
                }
                added
            });
            if !newly_marked.is_empty() {
                let rid_emit = run_id.clone();
                let did_emit = decision_id.clone();
                self.connection.update(cx, |conn, cx| {
                    for place in newly_marked {
                        conn.mark_decision_place_opened(
                            rid_emit.clone(),
                            did_emit.clone(),
                            place,
                            cx,
                        );
                    }
                });
            }
        }

        if let Some(ref f) = active_file {
            let store_ref = self.store.read(cx);
            self.ensure_diff_cache(f, &dec, store_ref);
        }

        let going_on = self.going_on(&decision_id, window, cx);
        let s = self.store.read(cx);
        let width = super::components::pane_width(s, self.origin, window) / theme.zoom;
        let compact = width < 680. || f32::from(window.viewport_size().height) / theme.zoom < 560.;
        let has_panel = width >= REVIEW_SPLIT_WIDTH
            && dec
                .questions
                .as_ref()
                .is_some_and(|q| !q.questions.is_empty());
        let side = has_panel && !self.panel_collapsed && self.active_place != PlanPlace::Questions;
        let run = s.runs.iter().find(|r| r.id == run_id);
        let mut header = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme.scaled(7.))
            .px(theme.scaled(if compact { 14. } else { 22. }))
            .py(theme.scaled(if compact { 8. } else { 15. }))
            .border_b_1()
            .border_color(theme.border_subtle())
            .text_size(theme.scaled(12.))
            .text_color(theme.ink_muted());
        if let Some(run) = run {
            let (key, title) = run_identity(run);
            let location = super::factory_views::run_destination(run);
            let store = self.store.clone();
            let connection = self.connection.clone();
            let target = crate::inbox::InboxTarget::Run(run.id.clone());
            let crumbs = div()
                .flex()
                .items_center()
                .gap(theme.scaled(7.))
                .child(Icon::Folder.draw(&theme, 15., theme.ink_muted()))
                .when_some(location, |row, name| {
                    row.child(div().min_w_0().truncate().child(name))
                        .child(Icon::Next.draw(&theme, 13., theme.ink_muted()))
                })
                .child(key)
                .child(Icon::Next.draw(&theme, 13., theme.ink_muted()))
                .child(div().min_w_0().truncate().child(run.workflow.clone()))
                .child(div().flex_1())
                .when(
                    has_panel && self.active_place != PlanPlace::Questions,
                    |row| {
                        row.child(
                            div()
                                .id("toggle-review-panel")
                                .cursor_pointer()
                                .text_color(theme.tone_accent_fg())
                                .child(if self.panel_collapsed {
                                    "Show decision"
                                } else {
                                    "Hide decision"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.panel_collapsed = !this.panel_collapsed;
                                    cx.notify();
                                })),
                        )
                    },
                )
                .child(
                    div()
                        .id("review-run-map")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(theme.scaled(5.))
                        .hover(|st| st.text_color(theme.tone_accent_fg()))
                        .child(Icon::Studio.draw(&theme, 14., theme.ink_body()))
                        .child("Run map")
                        .on_click(move |_, _, cx| {
                            store.update(cx, |s, cx| {
                                s.open_case(&target);
                                cx.notify();
                            });
                            connection.update(cx, |c, cx| c.sync_active_session_data(cx));
                        }),
                );
            header = header
                .child(crumbs)
                .child(heading(title, if compact { 17. } else { 22. }, &theme).truncate());
            if !compact {
                header = header.child(stages(run, &dec.node, &theme));
            }
        }

        let mut tabs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .flex_shrink_0()
            .gap(theme.scaled(4.))
            .px(theme.scaled(13.))
            .border_b_1()
            .border_color(theme.border_subtle());
        for place in PlanPlace::ALL {
            let is_active = place == self.active_place;
            let (text, count) = match place {
                PlanPlace::Summary => (
                    if dec.plan.is_some() {
                        "Plan"
                    } else {
                        "Summary"
                    },
                    dec.operation_inputs.len(),
                ),
                PlanPlace::Design => ("Design", 0),
                PlanPlace::Tasks => ("Tasks", dec.plan.as_ref().map_or(0, |p| p.tasks.len())),
                PlanPlace::Diff => ("Changes", dec.diff_files.len()),
                PlanPlace::Proof => ("Proof", dec.proof_files.len()),
                PlanPlace::Questions => ("Questions", unanswered.len()),
                PlanPlace::FindingsNotes => ("Notes", dec.notes.len()),
            };
            let label = if count > 0 && !compact {
                format!("{text}  {count}")
            } else {
                text.into()
            };
            let id = format!("plan-place-{}", place.place_key());
            tabs = tabs.child(
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(|| id)
                    .role(gpui::Role::Button)
                    .aria_label(place.label())
                    .cursor_pointer()
                    .px(theme.scaled(if compact { 6. } else { 9. }))
                    .py(theme.scaled(10.))
                    .text_size(theme.scaled(12.5))
                    .text_color(theme.ink_body())
                    .when(is_active, |tab| {
                        tab.text_color(theme.tone_accent_fg())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .border_b_2()
                            .border_color(theme.tone_accent_fg())
                    })
                    .hover(|st| st.bg(theme.control_highlight()))
                    .child(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.active_place = place;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            );
        }

        let place_body: gpui::AnyElement = match self.active_place {
            PlanPlace::Summary => render_summary_place(
                &dec,
                &lines,
                &theme,
                &op_state,
                self.store.read(cx),
                self.store.clone(),
                self.connection.clone(),
            ),
            PlanPlace::Design => render_design_place(&dec, &theme),
            PlanPlace::Tasks => {
                self.render_tasks_place(&dec, &theme, show_proof, is_remote, worktree.as_ref(), cx)
            }
            PlanPlace::Diff => self.render_diff_place(
                &dec,
                &diff_file_names,
                active_file.as_deref(),
                diff_mode,
                is_readonly,
                &theme,
                is_remote,
                worktree.as_ref(),
                cx,
            ),
            PlanPlace::Proof => self.render_proof_place(&dec, show_proof, &theme, cx),
            PlanPlace::Questions => {
                self.render_questions_place(&run_id, &dec, &unanswered, is_readonly, &theme, cx)
            }
            PlanPlace::FindingsNotes => {
                render_findings_notes_place(&dec, &theme, self.draft_rows(&dec, &theme, cx))
            }
        };

        let mut menu_buttons = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm));
        let store_ref = self.store.read(cx);
        for line in &lines {
            if line.kind == PlaceLineKind::Resolved {
                menu_buttons = menu_buttons.child(
                    div()
                        .px(theme.space(surco_tokens::Space::Md))
                        .py(theme.space(surco_tokens::Space::Xs))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .bg(theme.surface_base())
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.tone_success_fg())
                        .child(SharedString::from(line.text.clone())),
                );
            }
            if let PlaceLineKind::Option(option) = &line.kind {
                let Some((idx, entry)) = dec
                    .menu
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| &entry.option == option)
                else {
                    continue;
                };
                let req_blocked = store_ref.option_requires_questions(&dec.id, &entry.option)
                    && !unanswered.is_empty();
                let enabled = entry.offered && !is_readonly && !req_blocked;
                // A withheld option stays pressable: the press reads the decision again.
                let pressable = !is_readonly && !req_blocked;
                let is_primary = entry.recommended
                    || matches!(
                        entry.option.as_str(),
                        "approve" | "answer" | "ship" | "proceed"
                    );
                let opt_id = entry.option.clone();
                let label = line.text.clone();
                menu_buttons = menu_buttons.child(
                    div()
                        .id(SharedString::from(format!(
                            "review-strip-opt-{idx}-{}",
                            entry.option
                        )))
                        .debug_selector(|| format!("decision-option-{opt_id}"))
                        .role(gpui::Role::Button)
                        .min_h(theme.scaled(30.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(pressable, |el| el.cursor_pointer())
                        .px(theme.space(surco_tokens::Space::Md))
                        .py(theme.space(surco_tokens::Space::Xs))
                        .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                        .when(!is_primary, |el| {
                            el.border_1().border_color(theme.border_default())
                        })
                        .bg(if is_primary && enabled {
                            theme.control_primary_bg()
                        } else {
                            theme.surface_base()
                        })
                        .when(pressable, |el| {
                            el.hover(move |s| {
                                if is_primary && enabled {
                                    s.bg(theme.control_primary_highlight())
                                } else {
                                    s.bg(theme.control_highlight())
                                }
                            })
                        })
                        .text_size(theme.scaled(12.0))
                        .when(is_primary, |el| el.font_weight(gpui::FontWeight::MEDIUM))
                        .text_color(if !enabled {
                            theme.ink_disabled()
                        } else if is_primary {
                            theme.control_primary_ink()
                        } else {
                            theme.ink_primary()
                        })
                        .child(SharedString::from(format!("{}  {label}", idx + 1)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if pressable {
                                this.press_option(opt_id.clone(), window, cx);
                            }
                        })),
                );
            }
        }

        let mut actions = div()
            .id("review-actions")
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme.scaled(8.))
            .px(theme.scaled(16.))
            .py(theme.scaled(11.))
            .max_h(theme.scaled(if side { 240. } else { 132. }))
            .overflow_y_scroll()
            .border_t_1()
            .border_color(theme.border_subtle())
            .text_color(theme.ink_muted())
            .text_size(theme.scaled(12.));
        let mut status = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme.scaled(8.))
            .child(format!(
                "d/{} · {} · {}",
                short_decision_id(&dec.id),
                plural(dec.notes.len(), "note"),
                plural(dec.findings.len(), "finding")
            ));
        if is_readonly {
            let s = self.store.read(cx);
            let reason = if !s.online() {
                "Offline · Reconnect to answer"
            } else if s.stale_decisions.contains(&dec.id) {
                "This review changed · Refresh before answering"
            } else {
                "Read-only access"
            };
            status = status.child(div().text_color(theme.tone_warning_fg()).child(reason));
        } else if !unanswered.is_empty() {
            status = status.child(
                div()
                    .id("review-strip-jump-questions")
                    .cursor_pointer()
                    .text_color(theme.tone_warning_fg())
                    .child(format!("Answer required · {}", unanswered.join(", ")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_place = PlanPlace::Questions;
                        cx.notify();
                    })),
            );
        }
        if side {
            if let Some(entry) = dec.menu.iter().find(|entry| {
                entry.offered && entry.option.as_str() == "approve" && !entry.next_nodes.is_empty()
            }) {
                let next = entry
                    .next_nodes
                    .iter()
                    .map(stage_name)
                    .collect::<Vec<_>>()
                    .join(" → ");
                let tasks = entry
                    .next_task_count
                    .map(|n| format!(" · {}", plural(n, "task")))
                    .unwrap_or_default();
                actions = actions.child(
                    div()
                        .text_color(theme.ink_body())
                        .child(format!("On approval · {next}{tasks}")),
                );
            }
        }
        actions = actions.child(status).child(menu_buttons).children(going_on);
        let evidence = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(tabs)
            .child(place_body);
        let mut body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .overflow_hidden()
            .child(evidence);
        let mut bottom = None;
        if side {
            let questions =
                self.render_questions_place(&run_id, &dec, &unanswered, is_readonly, &theme, cx);
            let open = dec.findings.iter().filter(|f| !f.settled).count();
            let panel = div()
                .id("review-decision-panel")
                .debug_selector(|| "review-decision-panel".into())
                .flex_shrink_0()
                .w(theme.scaled(330.))
                .flex()
                .flex_col()
                .border_l_1()
                .border_color(theme.border_subtle())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme.scaled(8.))
                        .px(theme.scaled(16.))
                        .h(theme.scaled(42.))
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(theme.border_subtle())
                        .child(Icon::Waiting.draw(&theme, 16., theme.tone_warning_fg()))
                        .child(heading(
                            if dec.plan.is_some() {
                                "Plan review"
                            } else {
                                "Decision"
                            },
                            15.,
                            &theme,
                        )),
                )
                .when(open > 0, |col| {
                    col.child(
                        div()
                            .id("review-open-findings")
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .px(theme.scaled(16.))
                            .pt(theme.scaled(14.))
                            .gap(theme.scaled(7.))
                            .text_size(theme.scaled(12.))
                            .text_color(theme.tone_warning_fg())
                            .child(Icon::Flag.draw(&theme, 15., theme.tone_warning_fg()))
                            .child(plural(open, "open finding"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_place = PlanPlace::FindingsNotes;
                                cx.notify();
                            })),
                    )
                })
                .child(questions)
                .child(actions);
            body = body.child(panel);
        } else {
            bottom = Some(actions);
        }

        div()
            .id("plan-review-desk-root")
            .track_focus(&self.focus)
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme.surface_base())
            .on_key_down(cx.listener(Self::handle_key_down))
            .child(header)
            .child(body)
            .children(render_decision_message(&lines, &theme))
            .when_some(
                self.store
                    .read(cx)
                    .runs
                    .iter()
                    .find(|run| run.id == run_id && run.receipt.is_some()),
                |root, run| {
                    root.child(
                        super::inbox::receipt(
                            run,
                            self.store.read(cx),
                            &self.store,
                            &self.connection,
                        )
                        .px(theme.space(surco_tokens::Space::Md)),
                    )
                },
            )
            .children(bottom)
            .into_any_element()
    }
}

impl PlanReviewView {
    #[allow(clippy::too_many_arguments)]
    fn render_diff_place(
        &self,
        dec: &DecisionView,
        diff_files: &[String],
        active_file: Option<&str>,
        diff_mode: DiffViewMode,
        is_readonly: bool,
        theme: &DesktopTheme,
        is_remote: bool,
        worktree: Option<&PathBuf>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(theme.space(surco_tokens::Space::Md))
            .py(theme.space(surco_tokens::Space::Sm))
            .bg(theme.surface_subtle())
            .border_b_1()
            .border_color(theme.border_subtle());

        let mut file_pills = div()
            .id("review-diff-files")
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Xs))
            .overflow_x_scroll();
        for (idx, f) in diff_files.iter().enumerate() {
            let is_sel = active_file == Some(f.as_str());
            let f_click = f.clone();
            file_pills = file_pills.child(
                div()
                    .id(SharedString::from(format!("diff-file-tab-{idx}-{f}")))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .bg(if is_sel {
                        theme.control_selected()
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|st| st.bg(theme.control_highlight()))
                    .font_family(mono_font_family())
                    .text_size(theme.mono_compact_px())
                    .text_color(if is_sel {
                        theme.ink_primary()
                    } else {
                        theme.ink_muted()
                    })
                    .child(SharedString::from(f.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_diff_file(f_click.clone(), cx);
                    })),
            );
        }

        let lang_label = active_file
            .map(|f| LanguageId::from_path(f).label())
            .unwrap_or("Text");
        let store_mode = self.store.clone();
        let conn_ed = self.connection.clone();
        let editor_target = if is_remote {
            None
        } else {
            active_file.and_then(|f| worktree.map(|wt| (wt.join(f), wt.to_path_buf())))
        };
        let can_open_editor = editor_target.is_some();
        let anchor_line = self.selected_line_anchor.map(|n| n as u32);
        let file_can_anchor = dec.open
            && !is_readonly
            && active_file
                .is_some_and(|f| dec.diff_files.contains_key(f) || dec.proof_files.contains_key(f));

        let right_tools = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(theme.space(surco_tokens::Space::Sm))
            .child(
                div()
                    .font_family(mono_font_family())
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.ink_muted())
                    .child(lang_label),
            )
            .child(
                div()
                    .id("diff-mode-toggle")
                    .cursor_pointer()
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .border_1()
                    .border_color(theme.border_default())
                    .bg(theme.surface_base())
                    .hover(|st| st.bg(theme.control_highlight()))
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(theme.ink_primary())
                    .aria_label(format!("Toggle layout · {PRIMARY_MOD_LABEL}+Shift+D"))
                    .child(diff_mode.label())
                    .on_click(move |_, _, cx| {
                        store_mode.update(cx, |s, cx| {
                            s.plan_review_ui.diff_mode = s.plan_review_ui.diff_mode.toggle();
                            cx.notify();
                        });
                    }),
            )
            .child(
                div()
                    .id("diff-open-editor-btn")
                    .when(can_open_editor, |el| {
                        el.cursor_pointer()
                            .hover(|st| st.bg(theme.control_highlight()))
                    })
                    .px(theme.space(surco_tokens::Space::Sm))
                    .py(theme.space(surco_tokens::Space::Xs))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                    .border_1()
                    .border_color(theme.border_default())
                    .bg(theme.surface_base())
                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                    .text_color(if can_open_editor {
                        theme.tone_accent_fg()
                    } else {
                        theme.ink_disabled()
                    })
                    .child(if is_remote {
                        "Remote Read-Only"
                    } else if can_open_editor {
                        "Open in $EDITOR"
                    } else {
                        "No local worktree"
                    })
                    .on_click(move |_, _, cx| {
                        if let Some((ref path, ref wt)) = editor_target {
                            conn_ed.update(cx, |c, cx| {
                                c.open_local_file_in_worktree(
                                    path.clone(),
                                    anchor_line,
                                    Some(wt.clone()),
                                    cx,
                                );
                            });
                        }
                    }),
            );

        toolbar = toolbar.child(file_pills).child(right_tools);

        let note_bar = (self.note_composer_open && active_file.is_some()).then(|| {
            let range_label = match (self.selected_line_anchor, self.selected_line_end) {
                (Some(a), Some(b)) if a != b => {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    format!("Note on lines {lo}-{hi}@{}", active_file.unwrap_or("plan"))
                }
                (Some(a), _) => format!("Note on line {a}@{}", active_file.unwrap_or("plan")),
                _ => "Inline plan note".to_string(),
            };
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme.space(surco_tokens::Space::Sm))
                .px(theme.space(surco_tokens::Space::Md))
                .py(theme.space(surco_tokens::Space::Sm))
                .bg(theme.surface_raised())
                .border_b_1()
                .border_color(theme.border_default())
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.tone_accent_fg())
                        .child(SharedString::from(range_label)),
                )
                .child(div().flex_1().child(self.note_input.clone()))
                .when(!is_readonly && dec.open, |bar| {
                    bar.child(
                        div()
                            .id("diff-note-attach-btn")
                            .debug_selector(|| "diff-note-attach".into())
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .bg(theme.control_primary_bg())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.control_primary_ink())
                            .child("Attach")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_inline_note(cx);
                            })),
                    )
                })
        });

        let selected_lo_hi = self.selected_line_anchor.map(|a| {
            let b = self.selected_line_end.unwrap_or(a);
            if a <= b {
                (a, b)
            } else {
                (b, a)
            }
        });

        let view_entity = cx.entity().clone();
        let diff_viewport: gpui::AnyElement = match diff_mode {
            DiffViewMode::Unified => {
                let count = self.cached_unified.len();
                if count == 0 {
                    empty_diff_notice(theme)
                } else {
                    let rows = self.cached_unified.clone();
                    let list_theme = *theme;
                    let file_for_sel = active_file.map(str::to_string);
                    uniform_list("plan-unified-diff-list", count, move |range, _, _| {
                        range
                            .map(|idx| {
                                let Some(row) = rows.get(idx) else {
                                    return div().into_any_element();
                                };
                                render_unified_diff_row(
                                    idx,
                                    row,
                                    selected_lo_hi,
                                    file_can_anchor,
                                    &list_theme,
                                    file_for_sel.clone(),
                                    view_entity.clone(),
                                )
                            })
                            .collect()
                    })
                    .track_scroll(&self.diff_scroll)
                    .flex_1()
                    .w_full()
                    .into_any_element()
                }
            }
            DiffViewMode::Split => {
                let count = self.cached_split.len();
                if count == 0 {
                    empty_diff_notice(theme)
                } else {
                    let rows = self.cached_split.clone();
                    let list_theme = *theme;
                    let file_for_sel = active_file.map(str::to_string);
                    uniform_list("plan-split-diff-list", count, move |range, _, _| {
                        range
                            .map(|idx| {
                                let Some(row) = rows.get(idx) else {
                                    return div().into_any_element();
                                };
                                render_split_diff_row(
                                    idx,
                                    row,
                                    selected_lo_hi,
                                    file_can_anchor,
                                    &list_theme,
                                    file_for_sel.clone(),
                                    view_entity.clone(),
                                )
                            })
                            .collect()
                    })
                    .track_scroll(&self.diff_scroll)
                    .flex_1()
                    .w_full()
                    .into_any_element()
                }
            }
        };

        div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(toolbar)
            .children(note_bar)
            .child(diff_viewport)
            .into_any_element()
    }

    fn render_proof_place(
        &self,
        dec: &DecisionView,
        show_proof: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store_fold = self.store.clone();
        let mut col = div()
            .id("plan-proof-scroll")
            .flex_1()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .gap(theme.space(surco_tokens::Space::Md))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(theme.scaled(13.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_primary())
                            .child("Verification Criteria & Proof Files"),
                    )
                    .child(
                        div()
                            .id("proof-fold-toggle-btn")
                            .cursor_pointer()
                            .px(theme.space(surco_tokens::Space::Sm))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                            .border_1()
                            .border_color(theme.border_default())
                            .bg(theme.surface_subtle())
                            .hover(|st| st.bg(theme.control_highlight()))
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_primary())
                            .child(if show_proof {
                                "Fold proof bodies (p)"
                            } else {
                                "Expand proof bodies (p)"
                            })
                            .on_click(move |_, _, cx| {
                                store_fold.update(cx, |s, cx| {
                                    s.plan_review_ui.show_proof = !s.plan_review_ui.show_proof;
                                    cx.notify();
                                });
                            }),
                    ),
            );

        for bc in &dec.base_criteria {
            col = col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Md))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .border_1()
                    .border_color(theme.border_subtle())
                    .bg(theme.surface_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(theme.scaled(12.5))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(bc.proves.clone())),
                            )
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.tone_info_fg())
                                    .child(SharedString::from(bc.base_status.clone())),
                            ),
                    )
                    .child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.mono_compact_px())
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(bc.command.clone())),
                    ),
            );
        }

        if show_proof {
            for (path, body) in &dec.proof_files {
                let highlighted = highlight_lines(path, body);
                let path_open = path.clone();
                let mut block = div()
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .border_1()
                    .border_color(theme.border_subtle())
                    .overflow_hidden()
                    .child(
                        div()
                            .id(SharedString::from(format!("proof-file-hdr-{path}")))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(theme.space(surco_tokens::Space::Md))
                            .py(theme.space(surco_tokens::Space::Xs))
                            .bg(theme.surface_subtle())
                            .border_b_1()
                            .border_color(theme.border_subtle())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_diff_file(path_open.clone(), cx);
                            }))
                            .child(
                                div()
                                    .font_family(mono_font_family())
                                    .text_size(theme.mono_compact_px())
                                    .text_color(theme.ink_primary())
                                    .child(SharedString::from(path.clone())),
                            )
                            .child(
                                div()
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.tone_accent_fg())
                                    .child("Annotate in Diff ->"),
                            ),
                    );
                for (ln, spans) in highlighted.iter().enumerate() {
                    block = block.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .h(theme.code_line_px())
                            .px(theme.space(surco_tokens::Space::Sm))
                            .font_family(mono_font_family())
                            .text_size(theme.code_px())
                            .child(
                                div()
                                    .w(px(32.0))
                                    .text_color(theme.ink_disabled())
                                    .child(SharedString::from((ln + 1).to_string())),
                            )
                            .child(render_syntax_spans(spans, theme)),
                    );
                }
                col = col.child(block);
            }
        } else {
            col = col.child(
                div()
                    .text_size(theme.scaled(12.0))
                    .text_color(theme.ink_muted())
                    .child(SharedString::from(format!(
                        "{} proof files folded. Press `p` to expand.",
                        dec.proof_files.len()
                    ))),
            );
        }

        col.into_any_element()
    }

    fn render_questions_place(
        &self,
        run_id: &RunId,
        dec: &DecisionView,
        unanswered: &[String],
        is_readonly: bool,
        theme: &DesktopTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let can_edit = dec.open && !is_readonly;
        let mut col = div()
            .id("plan-questions-scroll")
            .min_h_0()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .gap(theme.space(surco_tokens::Space::Md))
            .child(
                div()
                    .text_size(theme.scaled(13.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.ink_primary())
                    .child("Questions"),
            );

        let Some(ref qdoc) = dec.questions else {
            return col
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("No structured questions were attached to this decision."),
                )
                .into_any_element();
        };

        let store_ref = self.store.read(cx);
        for q in &qdoc.questions {
            let qid = q.id.to_string();
            let current = store_ref
                .question_answer(run_id, &dec.id, &qid)
                .map(str::to_string);
            let missing = unanswered.contains(&qid);
            let mut card = div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(theme.scaled(8.))
                .border_t_1()
                .border_color(theme.border_subtle())
                .pt(theme.scaled(12.))
                .child(
                    div()
                        .text_size(theme.scaled(12.))
                        .text_color(if missing {
                            theme.tone_warning_fg()
                        } else {
                            theme.ink_muted()
                        })
                        .child(if q.required {
                            "Required answer"
                        } else {
                            "Optional"
                        }),
                )
                .child(heading(q.text.clone(), 13., theme));
            match q.kind {
                QuestionType::Choice => {
                    let mut pills = div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(theme.space(surco_tokens::Space::Sm));
                    for (v_idx, val) in q.values.iter().enumerate() {
                        let selected =
                            current.as_deref().or(q.assumes.as_deref()) == Some(val.as_str());
                        let qid_c = qid.clone();
                        let run_id_c = run_id.clone();
                        let dec_id_c = dec.id.clone();
                        let val_c = val.clone();
                        let store_c = self.store.clone();
                        pills = pills.child(
                            div()
                                .id(SharedString::from(format!("q-choice-{qid}-{v_idx}")))
                                .debug_selector(|| format!("q-choice-{qid}-{v_idx}"))
                                .when(can_edit, |el| el.cursor_pointer())
                                .px(theme.space(surco_tokens::Space::Md))
                                .py(theme.space(surco_tokens::Space::Xs))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                .border_1()
                                .border_color(if selected {
                                    theme.control_selected_border()
                                } else {
                                    theme.border_default()
                                })
                                .bg(if selected {
                                    theme.control_selected()
                                } else {
                                    theme.surface_base()
                                })
                                .text_size(theme.scaled(12.0))
                                .text_color(if can_edit {
                                    theme.ink_primary()
                                } else {
                                    theme.ink_disabled()
                                })
                                .child(SharedString::from(val.clone()))
                                .on_click(move |_, _, cx| {
                                    if !can_edit {
                                        return;
                                    }
                                    store_c.update(cx, |s, cx| {
                                        s.set_question_answer_for_run_decision(
                                            &run_id_c,
                                            &dec_id_c,
                                            &qid_c,
                                            val_c.clone(),
                                        );
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    card = card.child(pills);
                }
                QuestionType::Bool => {
                    let effective = current.as_deref().or(q.assumes.as_deref());
                    let mut row = div()
                        .flex()
                        .flex_row()
                        .gap(theme.space(surco_tokens::Space::Sm));
                    for (label, raw) in [("Yes", "true"), ("No", "false")] {
                        let active = effective.is_some_and(|v| v.eq_ignore_ascii_case(raw));
                        let qid_c = qid.clone();
                        let run_id_c = run_id.clone();
                        let dec_id_c = dec.id.clone();
                        let store_c = self.store.clone();
                        row = row.child(
                            div()
                                .id(SharedString::from(format!("q-bool-{qid}-{raw}")))
                                .when(can_edit, |el| el.cursor_pointer())
                                .px(theme.space(surco_tokens::Space::Md))
                                .py(theme.space(surco_tokens::Space::Xs))
                                .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                .border_1()
                                .border_color(if active {
                                    theme.control_selected_border()
                                } else {
                                    theme.border_default()
                                })
                                .bg(if active {
                                    theme.control_selected()
                                } else {
                                    theme.surface_base()
                                })
                                .text_size(theme.scaled(12.0))
                                .text_color(if can_edit {
                                    theme.ink_primary()
                                } else {
                                    theme.ink_disabled()
                                })
                                .child(label)
                                .on_click(move |_, _, cx| {
                                    if !can_edit {
                                        return;
                                    }
                                    store_c.update(cx, |s, cx| {
                                        s.set_question_answer_for_run_decision(
                                            &run_id_c,
                                            &dec_id_c,
                                            &qid_c,
                                            raw.to_string(),
                                        );
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    card = card.child(row);
                }
                QuestionType::Text => {
                    if let Some(inp) =
                        self.question_inputs
                            .get(&(run_id.clone(), dec.id.clone(), qid.clone()))
                    {
                        card = card.child(inp.clone());
                    }
                }
            }

            if let Some(assumed) = &q.assumes {
                card = card.child(
                    div()
                        .text_size(theme.scaled(12.))
                        .text_color(theme.ink_muted())
                        .child(format!("Assumes {assumed}")),
                );
            }
            col = col.child(card);
        }

        col.into_any_element()
    }

    fn render_tasks_place(
        &self,
        dec: &DecisionView,
        theme: &DesktopTheme,
        show_proof: bool,
        is_remote: bool,
        worktree: Option<&PathBuf>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut col = div()
            .id("plan-tasks-scroll")
            .flex_1()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .p(theme.space(surco_tokens::Space::Lg))
            .gap(theme.space(surco_tokens::Space::Md));

        let Some(ref plan) = dec.plan else {
            return col
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_muted())
                        .child("No tasks declared in this decision."),
                )
                .into_any_element();
        };

        for task in &plan.tasks {
            let matched_findings: Vec<&FindingView> = dec
                .findings
                .iter()
                .filter(|f| finding_matches_task(f, task))
                .collect();
            let mut card = div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .border_1()
                .border_color(theme.border_subtle())
                .bg(theme.surface_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Sm))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(theme.scaled(13.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_primary())
                                .child(SharedString::from(format!("{}: {}", task.id, task.title))),
                        )
                        .when(!matched_findings.is_empty(), |row| {
                            row.child(
                                div()
                                    .px(theme.space(surco_tokens::Space::Sm))
                                    .py(theme.space(surco_tokens::Space::Xxs))
                                    .rounded(theme.radius(surco_tokens::RadiusStep::Xs))
                                    .bg(theme.tone_warning_bg())
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.tone_warning_fg())
                                    .child(SharedString::from(format!(
                                        "{} findings",
                                        matched_findings.len()
                                    ))),
                            )
                        }),
                );

            for (ch_idx, ch) in task.changes.iter().enumerate() {
                let file_path = ch.at.clone();
                let conn_ed = self.connection.clone();
                let local_target = worktree.map(|wt| (wt.join(&ch.at), wt.to_path_buf()));
                card = card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme.space(surco_tokens::Space::Sm))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(theme.space(surco_tokens::Space::Sm))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "task-open-{}-{ch_idx}",
                                            task.id
                                        )))
                                        .cursor_pointer()
                                        .font_family(mono_font_family())
                                        .text_size(theme.mono_compact_px())
                                        .text_color(theme.tone_accent_fg())
                                        .child(SharedString::from(ch.at.clone()))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_diff_file(file_path.clone(), cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .text_size(theme.scaled(12.0))
                                        .text_color(theme.ink_body())
                                        .child(SharedString::from(ch.what.clone())),
                                ),
                        )
                        .when(!is_remote && local_target.is_some(), |row| {
                            let target = local_target.clone();
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "task-editor-{}-{ch_idx}",
                                        task.id
                                    )))
                                    .cursor_pointer()
                                    .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                    .text_color(theme.ink_muted())
                                    .hover(|st| st.text_color(theme.ink_primary()))
                                    .child("$EDITOR")
                                    .on_click(move |_, _, cx| {
                                        if let Some((ref p, ref wt)) = target {
                                            conn_ed.update(cx, |c, cx| {
                                                c.open_local_file_in_worktree(
                                                    p.clone(),
                                                    Some(1),
                                                    Some(wt.clone()),
                                                    cx,
                                                );
                                            });
                                        }
                                    }),
                            )
                        }),
                );
            }

            if show_proof {
                for c in &task.criteria {
                    let line = match c {
                        TaskCriterion::Cmd { cmd, proves, .. } => format!("✓ {proves} ({cmd})"),
                        TaskCriterion::Run { run, proves, .. } => format!("✓ {proves} ({run})"),
                        TaskCriterion::Gone { gone, proves, .. } => {
                            format!("✓ {proves} (gone: {gone})")
                        }
                    };
                    card = card.child(
                        div()
                            .font_family(mono_font_family())
                            .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                            .text_color(theme.ink_muted())
                            .child(SharedString::from(line)),
                    );
                }
            }

            col = col.child(card);
        }

        col.into_any_element()
    }
}

fn empty_diff_notice(theme: &DesktopTheme) -> gpui::AnyElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .text_size(theme.scaled(12.5))
        .text_color(theme.ink_muted())
        .child("No diff hunks recorded for this file.")
        .into_any_element()
}

/// What one line on a decision's place is, which says where the paint draws it and in which
/// tone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceLineKind {
    /// The question the decision asks, at the top of the summary.
    Question,
    /// The heading over the configuration a person changed since the run started.
    DriftHeading,
    /// One runner `rebind` would apply.
    DriftRunner,
    /// What a live run keeps whatever the answer.
    DriftKept,
    /// A line of what the engine did with an answer.
    Said,
    /// Why what the person asked for did not happen.
    Refused,
    /// The button of one option, in the menu's order.
    Option(OptionId),
    /// The option a closed decision recorded, where its buttons stood.
    Resolved,
}

/// One line of text on a decision's place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceLine {
    pub kind: PlaceLineKind,
    pub text: String,
}

impl PlaceLine {
    fn new(kind: PlaceLineKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

/// Every line a decision's place says about the decision, in the order a person reads them:
/// the question; the configuration change a failure carries (its heading, one row per runner
/// `rebind` would apply, what a live run keeps); what the place says about the decision; then
/// one button per option, or the option a closed decision recorded. The paint draws these lines
/// and no other text of theirs, so a test of this list reads what the window says. The question
/// and the change show on the summary place; the place's words and the buttons show on every
/// place.
#[must_use]
pub fn decision_place_lines(dec: &DecisionView, words: Option<&DecisionWords>) -> Vec<PlaceLine> {
    let mut lines = vec![PlaceLine::new(
        PlaceLineKind::Question,
        dec.question.clone(),
    )];
    if let Some(drift) = &dec.config_drift {
        lines.push(PlaceLine::new(
            PlaceLineKind::DriftHeading,
            drift.heading.clone(),
        ));
        lines.extend(drift.runners.iter().map(|change| {
            PlaceLine::new(
                PlaceLineKind::DriftRunner,
                format!("  {}", runner_change_line(change)),
            )
        }));
        lines.extend(
            drift
                .kept
                .iter()
                .map(|kept| PlaceLine::new(PlaceLineKind::DriftKept, kept.clone())),
        );
    }
    match words {
        Some(DecisionWords::Said(said)) => lines.extend(
            said.iter()
                .map(|line| PlaceLine::new(PlaceLineKind::Said, line.clone())),
        ),
        Some(DecisionWords::Refused(why)) => {
            lines.push(PlaceLine::new(PlaceLineKind::Refused, why.clone()));
        }
        None => {}
    }
    if dec.open {
        lines.extend(dec.menu.iter().map(|entry| {
            PlaceLine::new(
                PlaceLineKind::Option(entry.option.clone()),
                option_button_label(entry),
            )
        }));
    } else {
        let resolved = dec.resolved_option.as_ref().map_or_else(
            || "✓ Resolved".to_string(),
            |option| {
                let words = dec
                    .menu
                    .iter()
                    .find(|entry| &entry.option == option)
                    .map_or(option.as_str(), option_label);
                format!("✓ Resolved: {words}")
            },
        );
        lines.push(PlaceLine::new(PlaceLineKind::Resolved, resolved));
    }
    lines
}

/// The words on an option's button. An option the engine labels reads as its label; one it
/// names by id reads as this screen names it. A withheld option says why beside its words.
fn option_button_label(entry: &DecisionMenuEntry) -> String {
    if !entry.offered {
        let reason = entry.not_offered_reason.as_deref().unwrap_or("unavailable");
        return format!("{} ({reason})", option_label(entry));
    }
    if let Some(label) = &entry.label {
        return format!("{label}...");
    }
    match entry.option.as_str() {
        "approve" => "Approve...".to_string(),
        "adjust" => "Request changes...".to_string(),
        "answer" => "Submit Answers...".to_string(),
        other => format!("{other}..."),
    }
}

/// What the place says about the decision, one row per line so a chain of runners reads whole,
/// in the danger tone when it says why something did not happen. `None` when it says nothing.
fn render_decision_message(lines: &[PlaceLine], theme: &DesktopTheme) -> Option<gpui::AnyElement> {
    let rows: Vec<&PlaceLine> = lines
        .iter()
        .filter(|line| matches!(line.kind, PlaceLineKind::Said | PlaceLineKind::Refused))
        .collect();
    if rows.is_empty() {
        return None;
    }
    Some(
        div()
            .id("decision-message")
            .debug_selector(|| "decision-message".to_string())
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Xxs))
            .px(theme.space(surco_tokens::Space::Md))
            .py(theme.space(surco_tokens::Space::Xs))
            .bg(theme.surface_subtle())
            .border_t_1()
            .border_color(theme.border_subtle())
            .text_size(theme.scaled(12.0))
            .children(rows.into_iter().map(|line| {
                div()
                    .text_color(if line.kind == PlaceLineKind::Refused {
                        theme.tone_danger_fg()
                    } else {
                        theme.ink_body()
                    })
                    .child(SharedString::from(line.text.clone()))
            }))
            .into_any_element(),
    )
}

fn render_summary_place(
    dec: &DecisionView,
    lines: &[PlaceLine],
    theme: &DesktopTheme,
    op_state: &OperationalState,
    workspace: &DesktopStore,
    store: Entity<DesktopStore>,
    connection: Entity<DaemonConnection>,
) -> gpui::AnyElement {
    let run = workspace.runs.iter().find(|r| r.id == dec.run);
    let mut col = div()
        .id("plan-summary-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .p(theme.space(surco_tokens::Space::Lg))
        .gap(theme.space(surco_tokens::Space::Md))
        .children(
            lines
                .iter()
                .filter(|line| line.kind == PlaceLineKind::Question)
                .map(|line| {
                    div()
                        .debug_selector(|| "decision-question".to_string())
                        .text_size(theme.scaled(15.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(line.text.clone()))
                }),
        );

    if let Some(destination) = run.and_then(crate::views::factory_views::run_destination) {
        col = col.child(div().text_color(theme.ink_muted()).child(destination));
    }

    if dec.kind == yunta_domain::event::DecisionKind::Failure {
        let history = run
            .into_iter()
            .flat_map(|run| run.failures.iter())
            .filter(|f| f.node == dec.node);
        let mut details = div()
            .flex()
            .flex_col()
            .gap(theme.space(surco_tokens::Space::Sm))
            .text_size(theme.scaled(13.0))
            .text_color(theme.tone_warning_fg());
        for attempt in history.rev() {
            details = details.child(crate::inbox::attempt_summary(attempt));
        }
        details = details.child("Command output is unavailable. Inspect the step before retrying.");
        if let Some(run) = run {
            let local = run.project.as_deref().is_none_or(|p| p == "default");
            let personal = local
                && workspace.workflows.iter().any(|workflow| {
                    workflow.name == run.workflow
                        && matches!(workflow.place, yunta_protocol::views::WorkflowPlace::Person)
                });
            let scope = if personal {
                "Personal"
            } else {
                run.project.as_deref().unwrap_or("Project")
            };
            details = details
                .child(format!("{scope} · .yunta/workflows/{}.yaml", run.workflow))
                .child(format!("Step {} · Base commit {}", dec.node, run.base_sha));
            if local {
                let name = run.workflow.clone();
                let id = run.id.clone();
                let open = super::factory_views::small_btn(
                    "inspect-workflow",
                    "Open current workflow",
                    true,
                    theme,
                    move |_, _, cx| {
                        let load = store.update(cx, |s, cx| {
                            s.switch_session(id.as_str());
                            s.open_workflow_tab(name.clone());
                            cx.notify();
                            !s.workflow_editors.contains_key(&name)
                        });
                        if load {
                            connection.update(cx, |c, cx| c.load_workflow_source(name.clone(), cx));
                        }
                    },
                );
                details = details
                    .child(open)
                    .child("The editor shows the current definition. Return via the Review tab.");
            }
        }
        col = col.child(details);
    }
    for choice in dec.menu.iter().filter(|choice| choice.offered && dec.open) {
        if let Some(effect) = crate::inbox::consequence(dec, choice.option.as_str()) {
            col = col.child(
                div()
                    .text_size(theme.scaled(13.0))
                    .text_color(theme.ink_body())
                    .child(effect),
            );
        }
    }
    for issue in &dec.launch_issues {
        col = col.child(
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .bg(theme.tone_warning_bg())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xs))
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.tone_warning_fg())
                        .child(SharedString::from(format!(
                            "{} ({})",
                            issue.message, issue.code
                        ))),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.0))
                        .text_color(theme.ink_body())
                        .child(SharedString::from(format!("fix: {}", issue.fix))),
                ),
        );
    }

    let drift_rows: Vec<&PlaceLine> = lines
        .iter()
        .filter(|line| {
            matches!(
                line.kind,
                PlaceLineKind::DriftHeading | PlaceLineKind::DriftRunner | PlaceLineKind::DriftKept
            )
        })
        .collect();
    if !drift_rows.is_empty() {
        col = col.child(
            div()
                .id("decision-config-drift")
                .debug_selector(|| "decision-config-drift".to_string())
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .border_1()
                .border_color(theme.border_subtle())
                .bg(theme.surface_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xs))
                .children(drift_rows.into_iter().map(|line| {
                    div()
                        .when(line.kind == PlaceLineKind::DriftRunner, |row| {
                            row.font_family(mono_font_family())
                        })
                        .text_size(theme.scaled(12.5))
                        .text_color(match line.kind {
                            PlaceLineKind::DriftHeading => theme.tone_warning_fg(),
                            PlaceLineKind::DriftKept => theme.ink_muted(),
                            _ => theme.ink_body(),
                        })
                        .child(SharedString::from(line.text.clone()))
                })),
        );
    }

    if let OperationalState::Round3(msg) = op_state {
        col = col.child(
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .bg(theme.tone_warning_bg())
                .text_size(theme.scaled(12.0))
                .text_color(theme.tone_warning_fg())
                .child(SharedString::from(msg.clone())),
        );
    }

    if let Some(ref rec) = dec.recommendation {
        col = col.child(
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .bg(theme.tone_info_bg())
                .border_1()
                .border_color(theme.border_subtle())
                .text_size(theme.scaled(12.5))
                .text_color(theme.tone_info_fg())
                .child(SharedString::from(format!(
                    "Recommendation ({}): {} - {}",
                    rec.by, rec.option, rec.reason
                ))),
        );
    }

    if let Some(op_inputs_card) = render_operation_inputs_card(
        &format!("dec-summary-op-inputs-{}", dec.id),
        "OPERATION INPUTS",
        Some("Authoritative external operation inputs awaiting approval."),
        &dec.operation_inputs,
        DECISION_OPERATION_INPUTS_MAX_HEIGHT_PX,
        theme,
    ) {
        col = col.child(op_inputs_card);
    }

    if let Some(ref plan) = dec.plan {
        col = col.child(
            div()
                .text_size(theme.scaled(13.0))
                .line_height(theme.code_line_px())
                .text_color(theme.ink_body())
                .child(SharedString::from(plan.summary.clone())),
        );
    }

    if let Some(ref prev) = dec.previous_round {
        col = col.child(
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .border_1()
                .border_color(theme.border_subtle())
                .bg(theme.surface_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xs))
                .child(
                    div()
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "Previous round ({})",
                            prev.option_taken
                        ))),
                )
                .children(prev.part_changes.iter().map(|(part, state)| {
                    use yunta_protocol::views::PartDiffState;
                    let status = match state {
                        PartDiffState::New => "New",
                        PartDiffState::Stands => "Unchanged",
                        PartDiffState::Changed => "Changed",
                        PartDiffState::Gone => "Removed",
                        PartDiffState::Settled => "Settled",
                    };
                    div()
                        .text_size(theme.scaled(12.5))
                        .child(format!("{part} · {status}"))
                }))
                .when_some(prev.answer_text.clone(), |c, txt| {
                    c.child(
                        div()
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_body())
                            .child(SharedString::from(txt)),
                    )
                }),
        );
    }

    col.into_any_element()
}

fn render_design_place(dec: &DecisionView, theme: &DesktopTheme) -> gpui::AnyElement {
    let mut col = div()
        .id("plan-design-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .p(theme.space(surco_tokens::Space::Lg))
        .gap(theme.space(surco_tokens::Space::Md))
        .child(
            div()
                .text_size(theme.scaled(14.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_primary())
                .child("Design & Architectural Choices"),
        );

    if let Some(ref plan) = dec.plan {
        if let Some(ref design) = plan.design {
            col = col.child(
                div()
                    .text_size(theme.scaled(13.0))
                    .line_height(theme.code_line_px())
                    .text_color(theme.ink_body())
                    .child(SharedString::from(design.clone())),
            );
        }
        for choice in &plan.choices {
            col = col.child(
                div()
                    .p(theme.space(surco_tokens::Space::Md))
                    .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                    .border_1()
                    .border_color(theme.border_subtle())
                    .bg(theme.surface_subtle())
                    .flex()
                    .flex_col()
                    .gap(theme.space(surco_tokens::Space::Xs))
                    .child(
                        div()
                            .text_size(theme.scaled(12.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.ink_primary())
                            .child(SharedString::from(format!("Picked: {}", choice.choice))),
                    )
                    .when(!choice.alternatives.is_empty(), |c| {
                        c.child(
                            div()
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.ink_muted())
                                .child(SharedString::from(format!(
                                    "Over: {}",
                                    choice.alternatives.join(", ")
                                ))),
                        )
                    })
                    .child(
                        div()
                            .text_size(theme.scaled(12.0))
                            .text_color(theme.ink_body())
                            .child(SharedString::from(choice.why.clone())),
                    ),
            );
        }
    }

    col.into_any_element()
}

fn render_findings_notes_place(
    dec: &DecisionView,
    theme: &DesktopTheme,
    drafts: Vec<gpui::Div>,
) -> gpui::AnyElement {
    let mut col = div()
        .id("plan-findings-notes-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .overflow_y_scroll()
        .p(theme.space(surco_tokens::Space::Lg))
        .gap(theme.space(surco_tokens::Space::Md))
        .child(
            div()
                .text_size(theme.scaled(13.5))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.ink_primary())
                .child(SharedString::from(format!(
                    "Findings ({}) & Operator Notes ({})",
                    dec.findings.len(),
                    dec.notes.len()
                ))),
        );

    col = col.children(drafts);
    if dec.findings.is_empty() && dec.notes.is_empty() {
        col = col.child(
            div()
                .text_color(theme.ink_muted())
                .text_size(theme.scaled(13.))
                .child("No recorded findings or notes on this review."),
        );
    }
    for f in &dec.findings {
        let sev_col = match f.severity {
            FindingSeverity::Blocking => theme.tone_danger_fg(),
            FindingSeverity::Major => theme.tone_warning_fg(),
            FindingSeverity::Minor => theme.tone_info_fg(),
            FindingSeverity::Note => theme.ink_muted(),
        };
        let loc_display = f.location.as_deref().unwrap_or("plan");
        let status_label = if f.settled { "settled" } else { "open" };
        col = col.child(
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .border_1()
                .border_color(theme.border_subtle())
                .bg(theme.surface_subtle())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xs))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.mono_compact_px())
                                .text_color(sev_col)
                                .child(SharedString::from(format!("{} | {loc_display}", f.id))),
                        )
                        .child(
                            div()
                                .font_family(mono_font_family())
                                .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                                .text_color(theme.ink_muted())
                                .child(status_label),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(f.summary.clone())),
                ),
        );
    }

    for n in &dec.notes {
        let range = n
            .passage
            .map(|p| format!("L{}-{}", p.start, p.end))
            .unwrap_or_else(|| "general".to_string());
        col = col.child(
            div()
                .p(theme.space(surco_tokens::Space::Md))
                .rounded(theme.radius(surco_tokens::RadiusStep::Sm))
                .border_1()
                .border_color(theme.border_subtle())
                .bg(theme.surface_raised())
                .flex()
                .flex_col()
                .gap(theme.space(surco_tokens::Space::Xs))
                .child(
                    div()
                        .font_family(mono_font_family())
                        .text_size(theme.type_px(surco_tokens::TypeRole::Caption))
                        .text_color(theme.ink_muted())
                        .child(SharedString::from(format!(
                            "#{} {} ({range})",
                            n.index, n.author
                        ))),
                )
                .child(
                    div()
                        .text_size(theme.scaled(12.5))
                        .text_color(theme.ink_primary())
                        .child(SharedString::from(n.text.clone())),
                ),
        );
    }

    col.into_any_element()
}

fn render_unified_diff_row(
    idx: usize,
    row: &DiffRow,
    selected_lo_hi: Option<(usize, usize)>,
    file_can_anchor: bool,
    theme: &DesktopTheme,
    file_path: Option<String>,
    view: Entity<PlanReviewView>,
) -> gpui::AnyElement {
    let anchorable_line = (file_can_anchor && row.kind != DiffLineKind::HunkHeader)
        .then_some(row.new_line)
        .flatten();
    let is_selected = anchorable_line
        .is_some_and(|ln| selected_lo_hi.is_some_and(|(lo, hi)| ln >= lo && ln <= hi));
    let bg = if is_selected {
        theme.control_selected()
    } else {
        match row.kind {
            DiffLineKind::Added => theme.diff_added_bg(),
            DiffLineKind::Removed => theme.diff_removed_bg(),
            DiffLineKind::HunkHeader => theme.surface_subtle(),
            DiffLineKind::Context => gpui::transparent_black(),
        }
    };
    let sign = match row.kind {
        DiffLineKind::Added => "+",
        DiffLineKind::Removed => "-",
        DiffLineKind::HunkHeader => "@",
        DiffLineKind::Context => " ",
    };
    let sign_col = match row.kind {
        DiffLineKind::Added => theme.diff_added_fg(),
        DiffLineKind::Removed => theme.diff_removed_fg(),
        _ => theme.ink_disabled(),
    };

    let mut el = div()
        .id(("unified-diff-row", idx))
        .when(anchorable_line.is_some(), |d| d.cursor_pointer())
        .flex()
        .flex_row()
        .items_center()
        .h(theme.code_line_px())
        .w_full()
        .bg(bg)
        .font_family(mono_font_family())
        .text_size(theme.code_px());

    if let Some(ln) = anchorable_line {
        el = el.on_mouse_down(MouseButton::Left, move |ev, window, cx| {
            let shift = ev.modifiers.shift;
            view.update(cx, |v, cx| {
                v.select_diff_line(file_path.clone(), ln, shift, window, cx);
            });
        });
    }

    el.child(
        div()
            .w(px(DIFF_GUTTER_PX))
            .pr(theme.space(surco_tokens::Space::Sm))
            .flex()
            .justify_end()
            .text_color(theme.ink_disabled())
            .child(SharedString::from(
                row.old_line.map_or_else(String::new, |n| n.to_string()),
            )),
    )
    .child(
        div()
            .w(px(DIFF_GUTTER_PX))
            .pr(theme.space(surco_tokens::Space::Sm))
            .flex()
            .justify_end()
            .text_color(theme.ink_disabled())
            .child(SharedString::from(
                row.new_line.map_or_else(String::new, |n| n.to_string()),
            )),
    )
    .child(div().w(px(16.0)).text_color(sign_col).child(sign))
    .child(render_syntax_spans(&row.spans, theme))
    .into_any_element()
}

fn render_split_diff_row(
    idx: usize,
    row: &SplitDiffRow,
    selected_lo_hi: Option<(usize, usize)>,
    file_can_anchor: bool,
    theme: &DesktopTheme,
    file_path: Option<String>,
    view: Entity<PlanReviewView>,
) -> gpui::AnyElement {
    if let Some(ref hdr) = row.header {
        return div()
            .flex()
            .items_center()
            .h(theme.code_line_px())
            .w_full()
            .px(theme.space(surco_tokens::Space::Md))
            .bg(theme.surface_subtle())
            .font_family(mono_font_family())
            .text_size(theme.code_px())
            .text_color(theme.ink_muted())
            .child(SharedString::from(hdr.clone()))
            .into_any_element();
    }

    // Only right-hand (new-file) cells carry valid target line numbers for passage notes.
    let left_el = render_split_cell(
        row.left.as_ref(),
        selected_lo_hi,
        false,
        theme,
        file_path.clone(),
        view.clone(),
    );
    let right_el = render_split_cell(
        row.right.as_ref(),
        selected_lo_hi,
        file_can_anchor,
        theme,
        file_path,
        view,
    );

    div()
        .id(("split-diff-row", idx))
        .flex()
        .flex_row()
        .h(theme.code_line_px())
        .w_full()
        .child(div().w_1_2().overflow_hidden().child(left_el))
        .child(
            div()
                .w_1_2()
                .overflow_hidden()
                .border_l_1()
                .border_color(theme.border_subtle())
                .child(right_el),
        )
        .into_any_element()
}

fn render_split_cell(
    cell: Option<&SplitDiffCell>,
    selected_lo_hi: Option<(usize, usize)>,
    anchorable: bool,
    theme: &DesktopTheme,
    file_path: Option<String>,
    view: Entity<PlanReviewView>,
) -> gpui::AnyElement {
    let Some(c) = cell else {
        return div()
            .size_full()
            .bg(theme.surface_subtle())
            .into_any_element();
    };
    let ln = c.line_no.unwrap_or(0);
    let can_select = anchorable && ln > 0;
    let is_selected = can_select && selected_lo_hi.is_some_and(|(lo, hi)| ln >= lo && ln <= hi);
    let bg = if is_selected {
        theme.control_selected()
    } else {
        match c.kind {
            DiffLineKind::Added => theme.diff_added_bg(),
            DiffLineKind::Removed => theme.diff_removed_bg(),
            _ => gpui::transparent_black(),
        }
    };
    let mut el = div()
        .when(can_select, |d| d.cursor_pointer())
        .flex()
        .flex_row()
        .items_center()
        .size_full()
        .bg(bg)
        .font_family(mono_font_family())
        .text_size(theme.code_px());

    if can_select {
        el = el.on_mouse_down(MouseButton::Left, move |ev, window, cx| {
            let shift = ev.modifiers.shift;
            view.update(cx, |v, cx| {
                v.select_diff_line(file_path.clone(), ln, shift, window, cx);
            });
        });
    }

    el.child(
        div()
            .w(px(36.0))
            .pr(theme.space(surco_tokens::Space::Sm))
            .flex()
            .justify_end()
            .text_color(theme.ink_disabled())
            .child(SharedString::from(
                c.line_no.map_or_else(String::new, |n| n.to_string()),
            )),
    )
    .child(render_syntax_spans(&c.spans, theme))
    .into_any_element()
}

/// Renders one syntax-highlighted line using `surco_tokens::SyntaxPalette` colors.
pub fn render_syntax_spans(spans: &[SyntaxSpan], theme: &DesktopTheme) -> gpui::Div {
    let mut row = div().flex().flex_row().items_center().overflow_hidden();
    if spans.is_empty() {
        return row.child(" ");
    }
    for sp in spans {
        let color = sp
            .role
            .map_or_else(|| theme.ink_body(), |role| theme.syntax_color(role));
        row = row.child(
            div()
                .text_color(color)
                .child(SharedString::from(sp.text.clone())),
        );
    }
    row
}

/// Stateful virtualized `tree-sitter`-highlighted file inspector view that caches syntax
/// highlighting, scrolls to requested `focus_line` anchors, and tracks cursor continuity
/// strictly against its bound `session_id` (safe across torn-off windows).
pub struct FileInspectorView {
    store: Entity<DesktopStore>,
    session_id: String,
    path: String,
    bound_focus_line: Option<u32>,
    selected_line: Option<usize>,
    scroll: UniformListScrollHandle,
    cached_sig: Option<(String, u64)>,
    cached_lines: Vec<Vec<SyntaxSpan>>,
    last_scrolled_target: Option<(String, usize)>,
}

impl FileInspectorView {
    /// Creates a new [`FileInspectorView`] observing `store`.
    pub fn new(store: Entity<DesktopStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&store, |_, _, cx| cx.notify()).detach();
        Self {
            store,
            session_id: String::new(),
            path: String::new(),
            bound_focus_line: None,
            selected_line: None,
            scroll: UniformListScrollHandle::new(),
            cached_sig: None,
            cached_lines: Vec::new(),
            last_scrolled_target: None,
        }
    }

    /// Binds this inspector to `(session_id, path, focus_line)` before rendering.
    pub fn bind(&mut self, session_id: String, path: String, focus_line: Option<u32>) {
        if self.session_id != session_id || self.path != path || self.bound_focus_line != focus_line
        {
            self.session_id = session_id;
            self.path = path;
            self.bound_focus_line = focus_line;
            self.selected_line = None;
            self.last_scrolled_target = None;
        }
    }

    fn ensure_highlight_cache(&mut self, path: &str, content: &str) {
        let mut hasher = DefaultHasher::new();
        content.hash(&mut hasher);
        let sig = (path.to_string(), hasher.finish());
        if self.cached_sig.as_ref() == Some(&sig) {
            return;
        }
        self.cached_lines = highlight_lines(path, content);
        self.cached_sig = Some(sig);
    }
}

impl Render for FileInspectorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.path.is_empty() {
            return div().into_any_element();
        }
        let (theme, content, persisted_cursor) = {
            let s = self.store.read(cx);
            let content = s
                .file_content_for_session(&self.session_id, &self.path)
                .map(str::to_string)
                .unwrap_or_else(|| format!("// File preview unavailable for {}\n", self.path));
            let cursor = s
                .sessions
                .get(&self.session_id)
                .filter(|sess| sess.open_file.as_deref() == Some(self.path.as_str()))
                .map(|sess| sess.cursor_line);
            (s.theme, content, cursor)
        };

        let path = self.path.clone();
        self.ensure_highlight_cache(&path, &content);
        let active_line = self
            .selected_line
            .or(persisted_cursor)
            .or_else(|| self.bound_focus_line.map(|n| n.max(1) as usize))
            .unwrap_or(1);

        let count = self.cached_lines.len();
        if count > 0 {
            let target_sig = (path.clone(), active_line);
            if self.last_scrolled_target.as_ref() != Some(&target_sig) {
                let target_idx = active_line.saturating_sub(1).min(count - 1);
                self.scroll
                    .scroll_to_item(target_idx, gpui::ScrollStrategy::Center);
                self.last_scrolled_target = Some(target_sig);
            }
        }

        let highlighted = self.cached_lines.clone();
        let store_click = self.store.clone();
        let session_click = self.session_id.clone();
        let path_click = path;
        let view_entity = cx.entity().clone();

        uniform_list("file-buffer-uniform-list", count, move |range, _, _| {
            range
                .map(|idx| {
                    let ln = idx + 1;
                    let is_cur = ln == active_line;
                    let spans = highlighted.get(idx).cloned().unwrap_or_default();
                    let st_c = store_click.clone();
                    let sid_c = session_click.clone();
                    let path_c = path_click.clone();
                    let view_c = view_entity.clone();
                    div()
                        .id(("file-buf-line", idx))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(theme.code_line_px())
                        .font_family(mono_font_family())
                        .text_size(theme.code_px())
                        .bg(if is_cur {
                            theme.control_highlight()
                        } else {
                            gpui::transparent_black()
                        })
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            view_c.update(cx, |v, cx| {
                                v.selected_line = Some(ln);
                                v.last_scrolled_target = Some((path_c.clone(), ln));
                                cx.notify();
                            });
                            st_c.update(cx, |st, cx| {
                                st.set_scroll_and_cursor_for_session(
                                    &sid_c,
                                    Some(path_c.clone()),
                                    ln.saturating_sub(1),
                                    ln,
                                    1,
                                );
                                cx.notify();
                            });
                        })
                        .child(
                            div()
                                .w(theme.scaled(44.0))
                                .pr(theme.space(surco_tokens::Space::Md))
                                .flex()
                                .justify_end()
                                .text_color(if is_cur {
                                    theme.ink_muted()
                                } else {
                                    theme.ink_disabled()
                                })
                                .child(SharedString::from(ln.to_string())),
                        )
                        .child(render_syntax_spans(&spans, &theme))
                        .into_any_element()
                })
                .collect()
        })
        .track_scroll(&self.scroll)
        .flex_1()
        .w_full()
        .bg(theme.surface_base())
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::document::TaskChange;
    use yunta_domain::id::TaskId;

    #[test]
    fn finding_matcher_uses_exact_task_and_path_prefix_not_loose_substrings() {
        let task = TaskItem {
            id: TaskId::parse("retry").unwrap_or_else(|_| TaskId::example()),
            title: "Retry".to_string(),
            scope: Vec::new(),
            depends_on: Vec::new(),
            changes: vec![TaskChange {
                at: "src/retry.rs".to_string(),
                what: "cap backoff".to_string(),
                code: None,
            }],
            criteria: Vec::new(),
            uses: Vec::new(),
            invariants: Vec::new(),
            notes: None,
            unproven: None,
        };
        let exact_path = FindingView {
            id: "f1".to_string(),
            severity: FindingSeverity::Major,
            location: Some("src/retry.rs:12".to_string()),
            summary: "ok".to_string(),
            settled: false,
            proposed_criterion: None,
            answer: None,
        };
        let loose_substring = FindingView {
            id: "f2".to_string(),
            severity: FindingSeverity::Major,
            location: Some("src/retry_policy_other.rs:4".to_string()),
            summary: "other".to_string(),
            settled: false,
            proposed_criterion: None,
            answer: None,
        };
        assert!(finding_matches_task(&exact_path, &task));
        assert!(!finding_matches_task(&loose_substring, &task));
    }

    #[test]
    fn rail_windowing_tracks_active_place_without_overflow() {
        assert_eq!(windowed_rail_range(7, 0, 5), (0, 5));
        assert_eq!(windowed_rail_range(7, 3, 5), (1, 6));
        assert_eq!(windowed_rail_range(7, 6, 5), (2, 7));
        assert_eq!(windowed_rail_range(4, 2, 5), (0, 4));
    }
}
