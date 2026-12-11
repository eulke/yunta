//! Plan review and decision rendering on top of Surco [`Doc`] and Yunta's
//! [`NumberedCode`] / [`NumberedList`] pieces.
//!
//! Keeps 1-based line numbers and item numbers identical in cells and Markdown,
//! folds helper functions in proof files (Rust, Go, JS/TS, Python) while
//! preserving original file line numbers after every fold, opens any folded
//! helper covered by a note, and extends the code cut of a long task change
//! past any line referenced by a note.

use std::collections::{BTreeMap, BTreeSet};

use surco_core::code::Language;
use surco_core::components::{Fields, Heading, Note as SurcoNote, Prose, Section};
use surco_core::{Doc, Line, Tone};
use yunta_domain::document::{
    FindingSeverity, Part, Passage, QuestionType, QuestionsDocument, TaskCriterion, TaskItem,
    TasksDocument,
};
use yunta_protocol::views::{
    DecisionMenuEntry, DecisionView, NoteState, NoteView, PartDiffState, RoundComparisonView,
};

use crate::pieces::{CodeRow, InlineNote, NumberedCode, NumberedList};
use crate::views::decision_kind_label;

/// Place selector rendered individually on the interactive Plan Review Desk card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanPlaceKind {
    TheChange,
    Task(usize),
    DecidedForYou,
    OutOfScope,
    Risks,
    Findings,
    Questions,
    YourNotes,
}

/// Active note mark highlighted on the Plan Review Desk while composing a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoteHighlight<'a> {
    pub part: &'a Part,
    pub passage: Option<Passage>,
}

/// Default line cut for long change code snippets on a task card before note expansion.
pub const DEFAULT_CHANGE_CUT: usize = 20;

/// Minimum body lines required before folding a helper function in a proof file.
const MIN_FOLDED_HELPER_LINES: usize = 2;

/// Folds non-test helper functions in a proof file while preserving exact 1-based
/// original file line numbers on every shown line.
///
/// Any helper whose body overlaps `open_lines` stays unfolded so a note pointing
/// inside it remains visible. Files in languages not recognized by the helper
/// reader are returned whole with 1-based line numbers.
#[must_use]
pub fn fold_proof_file(path: &str, source: &str, open_lines: &BTreeSet<usize>) -> Vec<CodeRow> {
    let raw_lines: Vec<&str> = source.lines().collect();
    if raw_lines.is_empty() {
        return Vec::new();
    }
    let Some(lang) = Language::of(path) else {
        return whole_rows(&raw_lines, open_lines);
    };
    if !matches!(
        lang,
        Language::Rust | Language::Go | Language::Python | Language::Script
    ) {
        return whole_rows(&raw_lines, open_lines);
    }

    let mut rows = Vec::new();
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        if let Some((end_idx, hidden, summary)) =
            detect_foldable_helper(&raw_lines, idx, lang, open_lines)
        {
            if hidden >= MIN_FOLDED_HELPER_LINES {
                rows.push(CodeRow::Folded { summary });
                idx = end_idx + 1;
                continue;
            }
        }
        if let Some(text) = raw_lines.get(idx) {
            let number = idx + 1;
            rows.push(CodeRow::Source {
                number,
                text: (*text).to_string(),
                marked: open_lines.contains(&number),
            });
        }
        idx += 1;
    }
    rows
}

fn whole_rows(raw_lines: &[&str], open_lines: &BTreeSet<usize>) -> Vec<CodeRow> {
    raw_lines
        .iter()
        .enumerate()
        .map(|(i, text)| CodeRow::Source {
            number: i + 1,
            text: (*text).to_string(),
            marked: open_lines.contains(&(i + 1)),
        })
        .collect()
}

fn detect_foldable_helper(
    lines: &[&str],
    idx: usize,
    lang: Language,
    open_lines: &BTreeSet<usize>,
) -> Option<(usize, usize, String)> {
    let line = lines.get(idx)?;
    let trimmed = line.trim_start();
    if is_test_fn(lines, idx, lang) {
        return None;
    }

    match lang {
        Language::Python => {
            if !(trimmed.starts_with("def ") || trimmed.starts_with("async def "))
                || !trimmed.trim_end().ends_with(':')
            {
                return None;
            }
            let base_indent = line.len().saturating_sub(trimmed.len());
            let mut end = idx;
            for (j, next) in lines.iter().enumerate().skip(idx + 1) {
                let next_trimmed = next.trim();
                if next_trimmed.is_empty() {
                    continue;
                }
                let next_indent = next.len().saturating_sub(next.trim_start().len());
                if next_indent <= base_indent {
                    break;
                }
                end = j;
            }
            let hidden = end.saturating_sub(idx);
            let note_inside = ((idx + 1)..=(end + 1)).any(|ln| open_lines.contains(&ln));
            if note_inside || hidden < MIN_FOLDED_HELPER_LINES {
                return None;
            }
            Some((
                end,
                hidden,
                format!("{} ... {hidden} lines", line.trim_end()),
            ))
        }
        Language::Rust | Language::Go | Language::Script => {
            let is_fn_start = match lang {
                Language::Rust => {
                    trimmed.starts_with("fn ")
                        || trimmed.starts_with("pub fn ")
                        || trimmed.starts_with("pub(crate) fn ")
                        || trimmed.starts_with("async fn ")
                        || trimmed.starts_with("pub async fn ")
                }
                Language::Go => trimmed.starts_with("func "),
                Language::Script => {
                    trimmed.starts_with("function ")
                        || trimmed.starts_with("async function ")
                        || trimmed.starts_with("export function ")
                }
                _ => false,
            };
            if !is_fn_start || !line.contains('{') {
                return None;
            }
            let mut depth = 0i32;
            let mut end = None;
            for (j, cur) in lines.iter().enumerate().skip(idx) {
                for ch in cur.chars() {
                    if ch == '{' {
                        depth += 1;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
                if depth == 0 {
                    end = Some(j);
                    break;
                }
            }
            let end_idx = end?;
            let hidden = end_idx.saturating_sub(idx);
            let note_inside = ((idx + 1)..=(end_idx + 1)).any(|ln| open_lines.contains(&ln));
            if note_inside || hidden < MIN_FOLDED_HELPER_LINES {
                return None;
            }
            let head = line.trim_end().trim_end_matches('{').trim_end();
            Some((end_idx, hidden, format!("{head} {{ ... {hidden} lines }}")))
        }
        _ => None,
    }
}

fn is_test_fn(lines: &[&str], idx: usize, lang: Language) -> bool {
    let cur = lines.get(idx).copied().unwrap_or_default().trim_start();
    match lang {
        Language::Rust => {
            if cur.starts_with("#[test]") || cur.contains("::test]") {
                return true;
            }
            let start = idx.saturating_sub(3);
            (start..idx).any(|i| {
                lines
                    .get(i)
                    .is_some_and(|l| l.contains("#[test]") || l.contains("::test]"))
            })
        }
        Language::Python => cur.starts_with("def test_") || cur.starts_with("async def test_"),
        Language::Go => cur.starts_with("func Test") || cur.starts_with("func Benchmark"),
        Language::Script => cur.contains("test(") || cur.contains("it("),
        _ => false,
    }
}

/// Builds a [`NumberedCode`] block for a task change snippet, extending the
/// cut past the highest line referenced by any note on that part.
#[must_use]
pub fn build_change_code(
    path: &str,
    caption: Option<String>,
    source: &str,
    part: &Part,
    notes: &[NoteView],
) -> NumberedCode {
    build_change_code_highlighted(path, caption, source, part, notes, None)
}

/// Builds a [`NumberedCode`] block for a task change snippet, also marking and
/// expanding past any active interactive [`NoteHighlight`].
#[must_use]
pub fn build_change_code_highlighted(
    path: &str,
    caption: Option<String>,
    source: &str,
    part: &Part,
    notes: &[NoteView],
    highlight: Option<NoteHighlight<'_>>,
) -> NumberedCode {
    let all_lines: Vec<&str> = source.lines().collect();
    let total_lines = all_lines.len();
    let (mut marked_lines, inline_notes, mut max_noted_line) = collect_code_notes(part, notes);
    if let Some(hl) = highlight.filter(|h| h.part == part) {
        if let Some(passage) = hl.passage {
            let start = usize::try_from(passage.start).unwrap_or(1);
            let end = usize::try_from(passage.end).unwrap_or(start);
            for ln in start..=end {
                marked_lines.insert(ln);
            }
            max_noted_line = max_noted_line.max(end);
        }
    }
    let shown = if total_lines <= DEFAULT_CHANGE_CUT {
        total_lines
    } else {
        DEFAULT_CHANGE_CUT.max(max_noted_line).min(total_lines)
    };
    let rows = all_lines
        .iter()
        .take(shown)
        .enumerate()
        .map(|(i, text)| CodeRow::Source {
            number: i + 1,
            text: (*text).to_string(),
            marked: marked_lines.contains(&(i + 1)),
        })
        .collect();
    let cut_note = (shown < total_lines).then(|| {
        format!(
            "showing lines 1..{shown} of {total_lines} ({} more lines)",
            total_lines.saturating_sub(shown)
        )
    });
    NumberedCode {
        path: path.to_string(),
        caption,
        rows,
        total_lines,
        cut_note,
        inline_notes,
    }
}

/// Builds a [`NumberedCode`] block for a proof file, folding helper functions
/// unless a saved note or active [`NoteHighlight`] points inside them, and
/// keeping exact original line numbers.
#[must_use]
pub fn build_proof_code_highlighted(
    path: &str,
    source: &str,
    part: &Part,
    notes: &[NoteView],
    highlight: Option<NoteHighlight<'_>>,
) -> NumberedCode {
    let (mut marked_lines, inline_notes, _max_noted_line) = collect_code_notes(part, notes);
    if let Some(hl) = highlight.filter(|h| h.part == part) {
        if let Some(passage) = hl.passage {
            let start = usize::try_from(passage.start).unwrap_or(1);
            let end = usize::try_from(passage.end).unwrap_or(start);
            for ln in start..=end {
                marked_lines.insert(ln);
            }
        }
    }
    let total_lines = source.lines().count();
    let rows = fold_proof_file(path, source, &marked_lines);
    NumberedCode {
        path: path.to_string(),
        caption: Some("proof file".to_string()),
        rows,
        total_lines,
        cut_note: None,
        inline_notes,
    }
}

fn collect_code_notes(
    part: &Part,
    notes: &[NoteView],
) -> (BTreeSet<usize>, Vec<InlineNote>, usize) {
    let mut marked = BTreeSet::new();
    let mut inline = Vec::new();
    let mut max_line = 0usize;
    for note in notes.iter().filter(|n| &n.part == part) {
        if let Some(passage) = &note.passage {
            let start = usize::try_from(passage.start).unwrap_or(1);
            let end = usize::try_from(passage.end).unwrap_or(start);
            for ln in start..=end {
                marked.insert(ln);
            }
            max_line = max_line.max(end);
            inline.push(InlineNote {
                after_line: end,
                author_label: author_note_label(&note.author),
                text: note.text.clone(),
            });
        }
    }
    (marked, inline, max_line)
}

fn author_note_label(author: &str) -> String {
    if author.is_empty() || author == "person" || author == "local" {
        "your note".to_string()
    } else {
        format!("{author}'s note")
    }
}

/// Renders one selected place of [`DecisionView`] as a styled [`Doc`] for the
/// interactive Plan Review Desk card.
#[must_use]
pub fn render_decision_place(
    view: &DecisionView,
    place: PlanPlaceKind,
    show_proof: bool,
    highlight: Option<NoteHighlight<'_>>,
    question_answers: &BTreeMap<String, String>,
    active_question: Option<usize>,
) -> Doc {
    let mut doc = Doc::new();
    match place {
        PlanPlaceKind::TheChange => {
            if let Some(prior) = &view.previous_round {
                doc = append_prior_round(doc, prior);
            }
            if let Some(plan) = &view.plan {
                doc = append_the_change_place(doc, view, plan, highlight);
            } else {
                doc = doc.with(Prose::new(&view.question));
            }
            if let Some(qdoc) = &view.questions {
                doc = append_questions_place(doc, qdoc, question_answers, active_question);
            }
        }
        PlanPlaceKind::Task(idx) => {
            if let Some(plan) = &view.plan {
                if let Some(task) = plan.tasks.get(idx) {
                    doc = append_task_place(doc, view, idx, task, show_proof, highlight);
                }
            }
        }
        PlanPlaceKind::DecidedForYou => {
            if let Some(plan) = &view.plan {
                doc = append_choices_place(doc, view, plan, highlight);
            }
        }
        PlanPlaceKind::OutOfScope => {
            if let Some(plan) = &view.plan {
                doc = append_out_of_scope_place(doc, view, plan, highlight);
            }
        }
        PlanPlaceKind::Risks => {
            if let Some(plan) = &view.plan {
                doc = append_risks_place(doc, view, plan, highlight);
            }
        }
        PlanPlaceKind::Findings => {
            doc = append_findings_place(doc, view, highlight);
        }
        PlanPlaceKind::Questions => {
            if let Some(qdoc) = &view.questions {
                doc = append_questions_place(doc, qdoc, question_answers, active_question);
            }
        }
        PlanPlaceKind::YourNotes => {
            doc = append_notes_place(doc, &view.notes);
        }
    }
    doc
}

/// Renders a [`DecisionView`] as a complete semantic [`Doc`] following the
/// Plan Review order (`the change`, numbered tasks, `what it says`, `findings`,
/// `what you say`, and the question with every menu option).
#[must_use]
pub fn render_decision(view: &DecisionView) -> Doc {
    let state_label = if view.open { "open" } else { "resolved" };
    let mut doc = Doc::new()
        .with(Heading::new(format!(
            "Decision {} ({}, {}, node {})",
            view.id.as_str(),
            decision_kind_label(view.kind),
            state_label,
            view.node.as_str()
        )))
        .with(Prose::new(&view.question));

    if let Some(prior) = &view.previous_round {
        doc = append_prior_round(doc, prior);
    }

    if let Some(plan) = &view.plan {
        doc = append_plan_places(doc, view, plan);
    }

    if let Some(qdoc) = &view.questions {
        doc = append_questions_place(doc, qdoc, &BTreeMap::new(), None);
    }

    if !view.findings.is_empty() {
        doc = append_findings_place(doc, view, None);
    }

    if !view.notes.is_empty() {
        doc = append_notes_place(doc, &view.notes);
    }

    append_decision_foot(doc, view)
}

fn append_prior_round(doc: Doc, prior: &RoundComparisonView) -> Doc {
    let mut sec = Section::new(Line::new().push(Tone::Strong, "Since previous round"));
    let mut fields = Fields::new().push_if("previous option", prior.option_taken.as_str());
    if let Some(text) = &prior.answer_text {
        fields = fields.push_if("previous answer", text);
    }
    sec = sec.with(fields);
    for note in &prior.notes {
        let caution = matches!(note.state, NoteState::ReachedNoSession)
            || note.answers.iter().any(|a| !a.followed || a.work_not_kept);
        let prefix = if caution { "caution:" } else { "ok:" };
        let summary = format!(
            "{} -> {}: {}",
            note.part,
            note_state_label(note.state),
            note.text
        );
        sec = sec.with(SurcoNote::new(format!("{prefix} {summary}")));
    }
    for (part_key, state) in &prior.part_changes {
        let label = match state {
            PartDiffState::New => "new",
            PartDiffState::Changed => "changed",
            PartDiffState::Gone => "gone",
            PartDiffState::Stands => "stands",
            PartDiffState::Settled => "settled",
        };
        sec = sec.with(SurcoNote::new(format!("part {part_key}: {label}")));
    }
    doc.with(sec)
}

fn append_plan_places(mut doc: Doc, view: &DecisionView, plan: &TasksDocument) -> Doc {
    doc = append_the_change_place(doc, view, plan, None);

    // One place per task, numbered in the plan's order (whole page includes both proof and changes).
    for (idx, task) in plan.tasks.iter().enumerate() {
        doc = append_task_full_page(doc, view, idx, task);
    }

    // what it says: decided for you, out of scope, risks.
    if !plan.choices.is_empty() {
        doc = append_choices_place(doc, view, plan, None);
    }
    if !plan.out_of_scope.is_empty() {
        doc = append_out_of_scope_place(doc, view, plan, None);
    }
    if !plan.risks.is_empty() {
        doc = append_risks_place(doc, view, plan, None);
    }

    doc
}

fn append_the_change_place(
    doc: Doc,
    view: &DecisionView,
    plan: &TasksDocument,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let plan_marked = highlight.is_some_and(|h| matches!(h.part, Part::Plan));
    let heading_line = if plan_marked {
        Line::new()
            .push(Tone::Caution, "[note target] ")
            .push(Tone::Strong, "the change")
    } else {
        Line::new().push(Tone::Strong, "the change")
    };
    let mut change_sec = Section::new(heading_line);
    let overview = plan.description.as_deref().unwrap_or(&plan.summary);
    change_sec = change_sec.with(Prose::new(overview));

    // look at these first.
    let mut look_first = Vec::new();
    for f in &view.findings {
        if matches!(
            f.severity,
            FindingSeverity::Major | FindingSeverity::Blocking
        ) {
            let loc = f.location.as_deref().unwrap_or("plan");
            let status = if f.settled { " (settled)" } else { "" };
            look_first.push(format!(
                "[{}] {loc}: {}{status}",
                finding_severity_label(f.severity),
                f.summary
            ));
        }
    }
    for t in &plan.tasks {
        if let Some(reason) = &t.unproven {
            look_first.push(format!("task {} without proof: {reason}", t.id.as_str()));
        }
    }
    if !plan.choices.is_empty() {
        look_first.push(format!("{} choices decided for you", plan.choices.len()));
    }
    if !look_first.is_empty() {
        let mut first_sec = Section::new(Line::new().push(Tone::Caution, "look at these first"));
        for row in look_first {
            first_sec = first_sec.with(SurcoNote::new(row));
        }
        change_sec = change_sec.with(first_sec);
    }

    if let Some(rec) = &view.recommendation {
        change_sec = change_sec.with(SurcoNote::new(format!(
            "recommended by {}: {} ({})",
            rec.by,
            rec.option.as_str(),
            rec.reason
        )));
    }

    if let Some(design) = plan.design.as_deref().filter(|d| !d.trim().is_empty()) {
        change_sec = change_sec.with(Prose::new(design));
    }

    if !plan.tasks.is_empty() {
        let mut order_fields = Fields::new();
        for (i, t) in plan.tasks.iter().enumerate() {
            let deps = if t.depends_on.is_empty() {
                "independent".to_string()
            } else {
                let ids: Vec<&str> = t.depends_on.iter().map(|d| d.as_str()).collect();
                format!("after {}", ids.join(", "))
            };
            order_fields = order_fields.push_if(format!("{}. {}", i + 1, t.id.as_str()), deps);
        }
        change_sec = change_sec
            .with(Section::new(Line::new().push(Tone::Strong, "order of work")).with(order_fields));
    }

    let red_base = view
        .base_criteria
        .iter()
        .filter(|c| !c.is_guard && c.base_status == "red")
        .count();
    let green_guards = view
        .base_criteria
        .iter()
        .filter(|c| c.is_guard && c.base_status == "green")
        .count();
    let mut meta = Fields::new()
        .push_if(
            "base judgment",
            format!("{red_base} criteria red on base, {green_guards} guards green"),
        )
        .push_if("tasks", plan.tasks.len().to_string());
    for (doc_name, deliverer) in &view.document_deliverers {
        let who = match (&deliverer.runner, &deliverer.model) {
            (Some(r), Some(m)) => format!("{r} ({m})"),
            (Some(r), None) => r.clone(),
            _ => deliverer.node.as_str().to_string(),
        };
        meta = meta.push_if(format!("delivered {doc_name}"), who);
    }
    change_sec = change_sec.with(meta);

    for note in view.notes.iter().filter(|n| matches!(n.part, Part::Plan)) {
        change_sec = change_sec.with(SurcoNote::new(format!(
            "[{}] {}",
            author_note_label(&note.author),
            note.text
        )));
    }
    doc.with(change_sec)
}

fn task_proof_summary_line(view: &DecisionView, task: &TaskItem) -> Line {
    if let Some(reason) = &task.unproven {
        return Line::new()
            .push(Tone::Caution, "unproven: ")
            .push(Tone::Plain, reason);
    }
    let task_base: Vec<_> = view
        .base_criteria
        .iter()
        .filter(|c| c.task_id == task.id.as_str())
        .collect();
    let red = task_base
        .iter()
        .filter(|c| !c.is_guard && c.base_status == "red")
        .count();
    let guards = task_base
        .iter()
        .filter(|c| c.is_guard && c.base_status == "green")
        .count();
    if task_base.is_empty() {
        Line::new()
            .push(Tone::Strong, "proof: ")
            .plain(format!("{} criteria", task.criteria.len()))
    } else {
        Line::new()
            .push(Tone::Strong, "proof: ")
            .push(Tone::Failed, format!("{red} red on base"))
            .plain(", ")
            .push(Tone::Done, format!("{guards} guards green"))
    }
}

fn append_task_place(
    doc: Doc,
    view: &DecisionView,
    idx: usize,
    task: &TaskItem,
    show_proof: bool,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let mut doc = append_task_header(doc, view, idx, task, show_proof, show_proof, highlight);
    if show_proof {
        doc = append_task_proof_contents(doc, view, task, highlight);
    } else {
        doc = append_task_change_contents(doc, view, idx, task, highlight);
    }
    doc
}

fn append_task_header(
    doc: Doc,
    view: &DecisionView,
    idx: usize,
    task: &TaskItem,
    proof_view_badge: bool,
    omit_uses: bool,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let task_marked =
        highlight.is_some_and(|h| matches!(h.part, Part::Task { task: t } if t == &task.id));
    let heading_text = format!(
        "{}. {} ({}){}",
        idx + 1,
        task.title,
        task.id.as_str(),
        if proof_view_badge { " - proof" } else { "" }
    );
    let heading_line = if task_marked {
        Line::new()
            .push(Tone::Caution, "[note target] ")
            .push(Tone::Strong, heading_text)
    } else {
        Line::new().push(Tone::Strong, heading_text)
    };
    let mut header_sec = Section::new(heading_line);

    let task_findings: Vec<_> = view
        .findings
        .iter()
        .filter(|f| {
            f.location
                .as_deref()
                .is_some_and(|loc| loc.contains(task.id.as_str()))
        })
        .collect();
    for f in task_findings {
        header_sec = header_sec.with(SurcoNote::new(format!(
            "[{}] {}: {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        )));
    }

    let proof_line = task_proof_summary_line(view, task);
    let mut meta = Fields::new().push_if("proof", proof_line.text());
    if !task.depends_on.is_empty() {
        let deps: Vec<&str> = task.depends_on.iter().map(|d| d.as_str()).collect();
        meta = meta.push_if("depends on", deps.join(", "));
    }
    if !task.uses.is_empty() && !omit_uses {
        meta = meta.push_if("uses", task.uses.join(", "));
    }
    header_sec = header_sec.with(meta);
    for note in view
        .notes
        .iter()
        .filter(|n| matches!(&n.part, Part::Task { task: t } if t == &task.id))
    {
        header_sec = header_sec.with(SurcoNote::new(format!(
            "[{}] {}",
            author_note_label(&note.author),
            note.text
        )));
    }
    doc.with(header_sec)
}

fn append_task_proof_contents(
    mut doc: Doc,
    view: &DecisionView,
    task: &TaskItem,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let proof_hl = highlight.filter(|h| matches!(h.part, Part::Proof { task: t } if t == &task.id));
    if proof_hl.is_some_and(|h| h.passage.is_none()) {
        doc = doc.with(SurcoNote::new(format!(
            "[note target] proof for `{}`",
            task.id.as_str()
        )));
    }
    let crit_hl_range = proof_hl.and_then(|h| h.passage);
    if !task.criteria.is_empty() {
        let criteria_items: Vec<String> = task
            .criteria
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let text = match c {
                    TaskCriterion::Cmd { cmd, proves, .. } => format!("{proves} [{cmd}]"),
                    TaskCriterion::Run { run, proves, .. } => {
                        format!("{proves} [{}]", run.as_str())
                    }
                    TaskCriterion::Gone { gone, proves, .. } => {
                        format!("{proves} [gone: {gone}]")
                    }
                };
                let num = u32::try_from(i + 1).unwrap_or(1);
                if crit_hl_range.is_some_and(|p| num >= p.start && num <= p.end) {
                    format!("[marked] {text}")
                } else {
                    text
                }
            })
            .collect();
        doc = doc
            .with(Section::new(Line::new().push(Tone::Strong, "criteria")))
            .with(NumberedList {
                items: criteria_items,
            });
    } else if let Some(reason) = &task.unproven {
        doc = doc.with(SurcoNote::new(format!("unproven: {reason}")));
    }

    let mut task_proof_paths = BTreeSet::new();
    for c in &task.criteria {
        let proofs: &[String] = match c {
            TaskCriterion::Cmd { proof, .. } | TaskCriterion::Run { proof, .. } => proof,
            TaskCriterion::Gone { .. } => &[],
        };
        for p in proofs {
            task_proof_paths.insert(p.clone());
        }
    }
    if task_proof_paths.is_empty() {
        for p in view.proof_files.keys() {
            task_proof_paths.insert(p.clone());
        }
    }
    for proof_path in task_proof_paths {
        if let Some(content) = view.proof_files.get(&proof_path) {
            let part = Part::ProofFile {
                task: task.id.clone(),
                path: proof_path.clone(),
            };
            let code =
                build_proof_code_highlighted(&proof_path, content, &part, &view.notes, highlight);
            doc = doc.with(code);
        }
    }
    doc
}

fn append_task_change_contents(
    mut doc: Doc,
    view: &DecisionView,
    idx: usize,
    task: &TaskItem,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    for change in &task.changes {
        let part = Part::Change {
            task: task.id.clone(),
            path: change.at.clone(),
        };
        let change_heading_marked =
            highlight.is_some_and(|h| h.part == &part && h.passage.is_none());
        if change_heading_marked {
            doc = doc.with(SurcoNote::new(format!(
                "[note target] change `{}`",
                change.at
            )));
        }
        let code_str = change.code.as_deref().unwrap_or_default();
        let code = build_change_code_highlighted(
            &change.at,
            Some(change.what.clone()),
            code_str,
            &part,
            &view.notes,
            highlight,
        );
        doc = doc.with(code);
    }

    let mut details =
        Section::new(Line::new().push(Tone::Muted, format!("task {} notes", idx + 1)));
    let mut has_details = false;
    if let Some(planner_notes) = &task.notes {
        details = details.with(Fields::new().push_if("planner says", planner_notes));
        has_details = true;
    }
    if !task.invariants.is_empty() {
        details = details.with(Fields::new().push_if("invariants", task.invariants.join("; ")));
        has_details = true;
    }
    if !task.scope.is_empty() {
        details = details.with(Fields::new().push_if("scope", task.scope.join(", ")));
        has_details = true;
    }
    if has_details {
        doc = doc.with(details);
    }
    doc
}

fn append_task_full_page(mut doc: Doc, view: &DecisionView, idx: usize, task: &TaskItem) -> Doc {
    doc = append_task_header(doc, view, idx, task, false, false, None);
    doc = append_task_proof_contents(doc, view, task, None);
    doc = append_task_change_contents(doc, view, idx, task, None);
    doc
}

fn append_choices_place(
    doc: Doc,
    view: &DecisionView,
    plan: &TasksDocument,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let mut csec = Section::new(Line::new().push(Tone::Strong, "decided for you"));
    for c in &plan.choices {
        let part = Part::Choice { id: c.id.clone() };
        let marked = highlight.is_some_and(|h| h.part == &part);
        let mut fields = Fields::new();
        if marked {
            fields = fields.push_if("note target", c.id.as_str());
        }
        fields = fields
            .push_if("question", &c.question)
            .push_if("picked", &c.choice);
        if !c.alternatives.is_empty() {
            fields = fields.push_if("alternatives", c.alternatives.join(", "));
        }
        fields = fields.push_if("why", &c.why);
        if !c.answers.is_empty() {
            fields = fields.push_if("answers", c.answers.join("; "));
        }
        csec = csec.with(fields);
        for note in view.notes.iter().filter(|n| n.part == part) {
            csec = csec.with(SurcoNote::new(format!(
                "[{}] {}",
                author_note_label(&note.author),
                note.text
            )));
        }
    }
    doc.with(csec)
}

fn append_out_of_scope_place(
    mut doc: Doc,
    view: &DecisionView,
    plan: &TasksDocument,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let oos_hl = highlight.filter(|h| matches!(h.part, Part::OutOfScope));
    let hl_range = oos_hl.and_then(|h| h.passage);
    let items: Vec<String> = plan
        .out_of_scope
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let num = u32::try_from(i + 1).unwrap_or(1);
            if hl_range.is_some_and(|p| num >= p.start && num <= p.end) {
                format!("[marked] {item}")
            } else {
                item.clone()
            }
        })
        .collect();
    doc = doc.with(Heading::new("out of scope"));
    if oos_hl.is_some_and(|h| h.passage.is_none()) {
        doc = doc.with(SurcoNote::new("[note target] out of scope"));
    }
    doc = doc.with(NumberedList { items });
    for note in view
        .notes
        .iter()
        .filter(|n| matches!(n.part, Part::OutOfScope))
    {
        doc = doc.with(SurcoNote::new(format!(
            "[{}] {}",
            author_note_label(&note.author),
            note.text
        )));
    }
    doc
}

fn append_risks_place(
    mut doc: Doc,
    view: &DecisionView,
    plan: &TasksDocument,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let risks_hl = highlight.filter(|h| matches!(h.part, Part::Risks));
    let hl_range = risks_hl.and_then(|h| h.passage);
    let items: Vec<String> = plan
        .risks
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let num = u32::try_from(i + 1).unwrap_or(1);
            if hl_range.is_some_and(|p| num >= p.start && num <= p.end) {
                format!("[marked] {item}")
            } else {
                item.clone()
            }
        })
        .collect();
    doc = doc.with(Heading::new("risks"));
    if risks_hl.is_some_and(|h| h.passage.is_none()) {
        doc = doc.with(SurcoNote::new("[note target] risks"));
    }
    doc = doc.with(NumberedList { items });
    for note in view.notes.iter().filter(|n| matches!(n.part, Part::Risks)) {
        doc = doc.with(SurcoNote::new(format!(
            "[{}] {}",
            author_note_label(&note.author),
            note.text
        )));
    }
    doc
}

fn append_questions_place(
    doc: Doc,
    qdoc: &QuestionsDocument,
    answers: &BTreeMap<String, String>,
    active_question: Option<usize>,
) -> Doc {
    let mut sec = Section::new(Line::new().push(Tone::Strong, "questions"));
    for (idx, q) in qdoc.questions.iter().enumerate() {
        let kind_label = match q.kind {
            QuestionType::Text => "text",
            QuestionType::Choice => "choice",
            QuestionType::Bool => "bool",
        };
        let marker = if active_question == Some(idx) {
            "> "
        } else {
            ""
        };
        let current = answers
            .get(q.id.as_str())
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .unwrap_or("(unanswered)");
        let mut fields = Fields::new()
            .push_if(
                format!("{marker}{}. {} ({kind_label})", idx + 1, q.id.as_str()),
                &q.text,
            )
            .push_if("answer", current);
        if !q.values.is_empty() {
            fields = fields.push_if("choices", q.values.join(" | "));
        }
        if let Some(assumes) = &q.assumes {
            fields = fields.push_if("assumes", assumes);
        }
        sec = sec.with(fields);
    }
    doc.with(sec)
}

fn append_findings_place(
    doc: Doc,
    view: &DecisionView,
    highlight: Option<NoteHighlight<'_>>,
) -> Doc {
    let mut sec = Section::new(Line::new().push(Tone::Strong, "findings"));
    for f in &view.findings {
        let loc = f.location.as_deref().unwrap_or("plan");
        let marked = highlight
            .is_some_and(|h| matches!(h.part, Part::Finding { id } if id.as_str() == f.id));
        let prefix = if marked { "[note target] " } else { "" };
        let mut line = format!(
            "{prefix}[{}] {} ({loc}): {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        );
        if let Some(crit) = &f.proposed_criterion {
            line.push_str(&format!(" | proposed criterion: {crit}"));
        }
        if let Some(ans) = &f.answer {
            line.push_str(&format!(" -> {ans}"));
        }
        sec = sec.with(SurcoNote::new(line));
        for note in view
            .notes
            .iter()
            .filter(|n| matches!(&n.part, Part::Finding { id } if id.as_str() == f.id))
        {
            sec = sec.with(SurcoNote::new(format!(
                "  [{}] {}",
                author_note_label(&note.author),
                note.text
            )));
        }
    }
    doc.with(sec)
}

fn append_notes_place(doc: Doc, notes: &[NoteView]) -> Doc {
    let mut sec = Section::new(Line::new().push(Tone::Strong, "your notes"));
    for n in notes {
        let header = match &n.passage {
            Some(p) => format!("{} (lines {}..{}): {}", n.part, p.start, p.end, n.text),
            None => format!("{}: {}", n.part, n.text),
        };
        sec = sec.with(
            Fields::new()
                .push_if(author_note_label(&n.author), header)
                .push_if("state", note_state_label(n.state)),
        );
        for (ln, text) in &n.quoted_lines {
            sec = sec.with(SurcoNote::new(format!("  {ln}: {text}")));
        }
        for ans in &n.answers {
            let status = if ans.work_not_kept {
                "work not kept"
            } else if ans.followed {
                "followed"
            } else {
                "not followed"
            };
            sec = sec.with(SurcoNote::new(format!(
                "answer ({status}, {}): {}",
                ans.session_id.as_str(),
                ans.text
            )));
        }
    }
    doc.with(sec)
}

fn append_decision_foot(doc: Doc, view: &DecisionView) -> Doc {
    let mut sec = Section::new(Line::new().push(Tone::Strong, "options"));
    for (idx, entry) in view.menu.iter().enumerate() {
        sec = sec.with(SurcoNote::new(format_menu_entry(idx + 1, entry, view)));
    }
    if let Some(resolved) = &view.resolved_option {
        let mut fields = Fields::new().push_if("chosen", resolved.as_str());
        if let Some(text) = &view.resolved_text {
            fields = fields.push_if("answer", text);
        }
        sec = sec.with(fields);
    }
    doc.with(sec)
}

/// Formats one option line from [`DecisionMenuEntry`] stating where it leads,
/// where notes go, which findings it settles, or why it is unavailable.
#[must_use]
pub fn format_menu_entry(ordinal: usize, entry: &DecisionMenuEntry, view: &DecisionView) -> String {
    let mut parts = vec![format!("{ordinal}. {}", entry.option.as_str())];
    if !entry.offered {
        if let Some(reason) = &entry.not_offered_reason {
            parts.push(format!("[unavailable: {reason}]"));
        } else {
            parts.push("[unavailable]".to_string());
        }
        return parts.join(" ");
    }

    if let Some(target) = &entry.to_node {
        let round_text = match (entry.next_round, entry.max_rounds) {
            (Some(r), Some(m)) => format!("round {r} of {m}"),
            (Some(r), None) => format!("round {r}"),
            _ => "next round".to_string(),
        };
        parts.push(format!("sends to `{}` ({round_text})", target.as_str()));
    } else if !entry.next_nodes.is_empty() {
        let nexts: Vec<&str> = entry.next_nodes.iter().map(|n| n.as_str()).collect();
        let mut detail = format!("runs next: {}", nexts.join(", "));
        if let Some(count) = entry.next_task_count {
            detail.push_str(&format!(" ({count} tasks)"));
        }
        parts.push(detail);
    }

    if !entry.note_routing.is_empty() {
        let carried = entry
            .note_routing
            .iter()
            .filter(|r| r.target_kind != "no_session" && r.target_kind != "none")
            .count();
        let unreached = entry.note_routing.len().saturating_sub(carried);
        parts.push(format!(
            "notes: {carried} carried, {unreached} reach no session"
        ));
    }

    if !entry.settles_findings.is_empty() {
        let settled: Vec<String> = entry
            .settles_findings
            .iter()
            .map(|(sev, n)| format!("{n} {sev}"))
            .collect();
        parts.push(format!("settles: {}", settled.join(", ")));
    }

    if entry.recommended {
        if let Some(rec) = &view.recommendation {
            parts.push(format!("(recommended by {})", rec.by));
        } else {
            parts.push("(recommended)".to_string());
        }
    }

    parts.join(" - ")
}

fn note_state_label(state: NoteState) -> &'static str {
    match state {
        NoteState::Pending => "pending",
        NoteState::WaitingForTask => "waiting for task",
        NoteState::Carried => "carried",
        NoteState::ReachedNoSession => "reached no session",
    }
}

fn finding_severity_label(sev: FindingSeverity) -> &'static str {
    match sev {
        FindingSeverity::Note => "note",
        FindingSeverity::Minor => "minor",
        FindingSeverity::Major => "major",
        FindingSeverity::Blocking => "blocking",
    }
}
