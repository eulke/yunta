//! Plan review and decision rendering on top of Surco [`Doc`] and Yunta's
//! [`NumberedCode`] / [`NumberedList`] pieces.
//!
//! Keeps 1-based line numbers and item numbers identical in cells and Markdown,
//! folds helper functions in proof files (Rust, Go, JS/TS, Python) while
//! preserving original file line numbers after every fold, opens any folded
//! helper covered by a note, and extends the code cut of a long task change
//! past any line referenced by a note.

use std::collections::BTreeSet;

use surco_core::code::Language;
use surco_core::components::{Fields, Heading, Note as SurcoNote, Prose, Section};
use surco_core::{Doc, Line, Tone};
use yunta_domain::document::{FindingSeverity, Part, TaskCriterion, TasksDocument};
use yunta_protocol::views::{
    DecisionMenuEntry, DecisionView, NoteState, NoteView, PartDiffState, RoundComparisonView,
};

use crate::pieces::{CodeRow, InlineNote, NumberedCode, NumberedList};
use crate::views::decision_kind_label;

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
    let all_lines: Vec<&str> = source.lines().collect();
    let total_lines = all_lines.len();
    let (marked_lines, inline_notes, max_noted_line) = collect_code_notes(part, notes);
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
/// unless a note points inside them, and keeping exact original line numbers.
#[must_use]
pub fn build_proof_code(path: &str, source: &str, part: &Part, notes: &[NoteView]) -> NumberedCode {
    let (marked_lines, inline_notes, _max_noted_line) = collect_code_notes(part, notes);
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

    if !view.findings.is_empty() {
        doc = append_findings_place(doc, view);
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
    // Place 1: the change.
    let mut change_sec = Section::new(Line::new().push(Tone::Strong, "the change"));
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
    doc = doc.with(change_sec);

    // One place per task, numbered in the plan's order.
    for (idx, task) in plan.tasks.iter().enumerate() {
        let heading = format!("{}. {} ({})", idx + 1, task.title, task.id.as_str());
        let mut tsec = Section::new(Line::new().push(Tone::Strong, heading));

        let proof_summary = match &task.unproven {
            Some(reason) => format!("unproven: {reason}"),
            None => format!("{} criteria", task.criteria.len()),
        };
        tsec = tsec.with(Fields::new().push_if("proof", proof_summary));

        if !task.criteria.is_empty() {
            let criteria_items: Vec<String> = task
                .criteria
                .iter()
                .map(|c| match c {
                    TaskCriterion::Cmd { cmd, proves, .. } => format!("{proves} [{cmd}]"),
                    TaskCriterion::Run { run, proves, .. } => {
                        format!("{proves} [{}]", run.as_str())
                    }
                    TaskCriterion::Gone { gone, proves, .. } => {
                        format!("{proves} [gone: {gone}]")
                    }
                })
                .collect();
            tsec = tsec.with(SurcoNote::new("criteria"));
            doc = doc.with(tsec);
            doc = doc.with(NumberedList {
                items: criteria_items,
            });
            tsec = Section::new(Line::new().push(Tone::Muted, format!("task {} details", idx + 1)));
        }

        // Proof files owned by this task's criteria.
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
        for proof_path in task_proof_paths {
            if let Some(content) = view.proof_files.get(&proof_path) {
                let part = Part::ProofFile {
                    task: task.id.clone(),
                    path: proof_path.clone(),
                };
                let code = build_proof_code(&proof_path, content, &part, &view.notes);
                doc = doc.with(tsec);
                doc = doc.with(code);
                tsec = Section::new(
                    Line::new().push(Tone::Muted, format!("task {} changes", idx + 1)),
                );
            }
        }

        for change in &task.changes {
            let part = Part::Change {
                task: task.id.clone(),
                path: change.at.clone(),
            };
            let code_str = change.code.as_deref().unwrap_or_default();
            let code = build_change_code(
                &change.at,
                Some(change.what.clone()),
                code_str,
                &part,
                &view.notes,
            );
            doc = doc.with(tsec);
            doc = doc.with(code);
            tsec = Section::new(Line::new().push(Tone::Muted, format!("task {} notes", idx + 1)));
        }

        if let Some(planner_notes) = &task.notes {
            tsec = tsec.with(Fields::new().push_if("planner says", planner_notes));
        }
        if !task.invariants.is_empty() {
            tsec = tsec.with(Fields::new().push_if("invariants", task.invariants.join("; ")));
        }
        if !task.scope.is_empty() {
            tsec = tsec.with(Fields::new().push_if("scope", task.scope.join(", ")));
        }
        doc = doc.with(tsec);
    }

    // what it says: decided for you, out of scope, risks.
    if !plan.choices.is_empty() {
        let mut csec = Section::new(Line::new().push(Tone::Strong, "decided for you"));
        for c in &plan.choices {
            csec = csec.with(
                Fields::new()
                    .push_if("question", &c.question)
                    .push_if("picked", &c.choice)
                    .push_if("why", &c.why),
            );
        }
        doc = doc.with(csec);
    }

    if !plan.out_of_scope.is_empty() {
        doc = doc.with(Heading::new("out of scope")).with(NumberedList {
            items: plan.out_of_scope.clone(),
        });
    }

    if !plan.risks.is_empty() {
        doc = doc.with(Heading::new("risks")).with(NumberedList {
            items: plan.risks.clone(),
        });
    }

    doc
}

fn append_findings_place(doc: Doc, view: &DecisionView) -> Doc {
    let mut sec = Section::new(Line::new().push(Tone::Strong, "findings"));
    for f in &view.findings {
        let loc = f.location.as_deref().unwrap_or("plan");
        let mut line = format!(
            "[{}] {} ({loc}): {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        );
        if let Some(ans) = &f.answer {
            line.push_str(&format!(" -> {ans}"));
        }
        sec = sec.with(SurcoNote::new(line));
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
