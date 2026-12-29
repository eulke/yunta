//! A decision and a plan as a page: the [`surco_core::Document`] the CLI, MCP and the bridges draw,
//! the line of each option, and what an answer brings with it before a person gives it.
//!
//! A line of code keeps the number a note names it by, whatever rests folded above it. A proof
//! shows its tests with the other functions folded, less the ones a note is on. A long change is
//! cut, and the cut moves past the last line that has a note.

use std::collections::{BTreeMap, BTreeSet};

use surco_core::{Block, CodeLine, CodeLineRole, Document, ListItem, RichText};
use surco_tokens::Tone;
use yunta_domain::breakdown::counted;
use yunta_domain::code_folds::{self, Fold};
use yunta_domain::document::{
    split_lines, FindingSeverity, Part, Passage, QuestionType, QuestionsDocument, TaskCriterion,
    TaskItem, TasksDocument,
};
use yunta_domain::mark::{Answerer, Mark, Marked};
use yunta_domain::model::ExactModel;
use yunta_domain::outline::BaseStatus;
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::DecisionResolveResult;
use yunta_protocol::thread::RunPlan;
use yunta_protocol::views::{
    BaseCriterionView, ConfigDriftView, DecisionMenuEntry, DecisionView, DocumentDelivererView,
    FindingView, GrantProposalView, LaunchIssueView, NoteDestination, NoteState, NoteView,
    PartDiffState, PreflightReport, RecommendationView, RoundComparisonView, RunnerChangeView,
    WrittenAmount,
};

use crate::blocks::{
    fix_line, kv, kv_block, list_block, note, prose, section, section_toned, subsection, titled_doc,
};
use crate::method_views::truncate_preview;
use crate::method_views::usage::{grant_choices, plan_fit_blocks};
use crate::model_picker::ModelChoice;
use crate::run_window::evidence::finding_is_about;
use crate::views::{decision_kind_label, error_code_label, present_error};

/// The lines of a change its task shows, less the ones a note needs past them.
const LINES_OF_A_CHANGE: usize = 20;

/// The tag a Markdown fence names the language of `path` with.
fn fence_tag(path: &str) -> Option<String> {
    let extension = path.rsplit('.').next()?.to_ascii_lowercase();
    let tag = match extension.as_str() {
        "rs" => "rust",
        "go" => "go",
        "py" => "python",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "yaml" | "yml" => "yaml",
        "json" => "json",
        "toml" => "toml",
        "sh" | "bash" => "bash",
        _ => return None,
    };
    Some(tag.to_string())
}

struct NotedLines<'a>(Vec<(Passage, &'a NoteView)>);

impl<'a> NotedLines<'a> {
    fn of(part: &Part, notes: &'a [NoteView]) -> Self {
        let notes = notes.iter().filter(|note| note.part == *part);
        Self(
            notes
                .filter_map(|note| Some((note.passage?, note)))
                .collect(),
        )
    }

    fn lines(&self) -> Vec<usize> {
        let passages = self.0.iter();
        passages
            .flat_map(|(at, _)| at.start as usize..=at.end as usize)
            .collect()
    }

    /// `line` marked when a note quotes it, with the notes that end there under it.
    fn on(&self, number: u32, line: CodeLine) -> CodeLine {
        let quoted = self.0.iter();
        let mut quoted = quoted.filter(|(at, _)| (at.start..=at.end).contains(&number));
        let line = if quoted.next().is_some() {
            line.marked()
        } else {
            line
        };
        let under = self.0.iter().filter(|(at, _)| at.end == number);
        let says: Vec<String> = under
            .map(|(_, note)| format!("[{}] {}", author_note_label(&note.author), note.text))
            .collect();
        if says.is_empty() {
            line
        } else {
            line.note(RichText::toned(Tone::Warning, says.join(" | ")))
        }
    }
}

/// The first `shown` lines of `source` with their numbers, and one row for each of `folds`.
fn code_block(
    path: &str,
    caption: String,
    source: &str,
    shown: usize,
    folds: &[Fold],
    notes: &NotedLines<'_>,
) -> Block {
    let shown = split_lines(source).into_iter().take(shown);
    let lines = (1_u32..).zip(shown).filter_map(|(number, text)| {
        let fold = folds
            .iter()
            .find(|fold| fold.lines().contains(&(number as usize)));
        match fold {
            Some(fold) if fold.first == number as usize => {
                Some(CodeLine::new(RichText::plain(&fold.says)).role(CodeLineRole::Folded))
            }
            Some(_) => None,
            None => Some(notes.on(number, CodeLine::new(RichText::plain(text)).number(number))),
        }
    });
    Block::CodeBlock {
        title: Some(path.to_string()),
        caption: Some(caption),
        language: fence_tag(path),
        lines: lines.collect(),
    }
}

fn proof_block(path: &str, source: &str, part: &Part, notes: &[NoteView]) -> Block {
    let notes = NotedLines::of(part, notes);
    let folds = code_folds::of_proof(path, source, &notes.lines());
    let caption = "proof file".to_string();
    code_block(path, caption, source, usize::MAX, &folds, &notes)
}

fn change_block(path: &str, what: &str, source: &str, part: &Part, notes: &[NoteView]) -> Block {
    let notes = NotedLines::of(part, notes);
    let total = split_lines(source).len();
    let noted = notes.lines().into_iter().max().unwrap_or(0);
    let shown = LINES_OF_A_CHANGE.max(noted).min(total);
    let caption = match total - shown {
        0 => what.to_string(),
        more => format!(
            "{what} (showing lines 1..{shown} of {total} ({}))",
            counted(more, "more line", "more lines")
        ),
    };
    code_block(path, caption, source, shown, &[], &notes)
}

/// Who wrote a note, as a page that has only their name can say it.
fn author_note_label(author: &str) -> String {
    if author.is_empty() || author == "person" || author == "local" {
        "your note".to_string()
    } else {
        format!("{author}'s note")
    }
}

fn is_unsafe_operation_input_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Safely quotes an untrusted published-operation input string as a single-line
/// literal so operators can inspect exact values including quotes, whitespace,
/// control characters, ANSI escapes, and bidi overrides without terminal spoofing.
#[must_use]
pub fn quote_operation_input(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().saturating_add(2));
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() || is_unsafe_operation_input_format_char(c) => {
                out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Formats an operation input key verbatim when it is a plain identifier token
/// or safely quoted when it is empty or contains whitespace or special characters.
#[must_use]
pub fn format_operation_input_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        key.to_string()
    } else {
        quote_operation_input(key)
    }
}

/// Formats one exact operation input key/value pair (`key = "value"`).
#[must_use]
pub fn format_operation_input_entry(key: &str, value: &str) -> String {
    format!(
        "{} = {}",
        format_operation_input_key(key),
        quote_operation_input(value)
    )
}

#[must_use]
pub(crate) fn build_operation_inputs_block(inputs: &BTreeMap<String, String>) -> Block {
    let items = inputs
        .iter()
        .map(|(key, value)| {
            ListItem::new(
                RichText::new()
                    .push_code(format_operation_input_key(key))
                    .push_plain(" = ")
                    .push_code(quote_operation_input(value)),
            )
        })
        .collect();
    section(
        "Operation inputs",
        vec![
            note("Untrusted inputs supplied by the caller; review exact values before approving."),
            Block::List {
                ordered: false,
                items,
            },
        ],
    )
}

/// Facts a person needs before opening the full review. The summary omits note text,
/// operation inputs, command output, diff contents and answers from the linked account.
pub struct ReviewBrief {
    pub question: String,
    pub attention: Vec<String>,
    pub choices: Vec<String>,
    /// At a limit, the amounts a person can grant and where each one leaves it.
    pub amounts: Vec<String>,
    pub needs_answers: bool,
}

impl ReviewBrief {
    /// A compact review keeps the choices next to the evidence in a conversation.
    pub fn document(&self, decision: &DecisionView) -> Document {
        let mut doc = titled_doc(format!("{} · {}", decision.node, decision.run.short_id()))
            .with(prose(&self.question));
        for line in self.attention.iter().chain(&self.choices) {
            doc = doc.with(prose(line));
        }
        if !self.amounts.is_empty() {
            let amounts = list_block(false, self.amounts.clone());
            doc = doc.with(section("You can grant", vec![amounts]));
        }
        doc
    }
}

/// Limits a preview to a few lines while leaving room for choices in narrow clients.
const BRIEF_LINE_CHARS: usize = 240;

pub(crate) fn brief_line(raw: &str) -> String {
    let mut text: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = text.char_indices().nth(BRIEF_LINE_CHARS) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// What the decision offers to grant, when a limit is what the run stopped at.
#[must_use]
pub fn limit_to_raise(view: &DecisionView) -> Option<&GrantProposalView> {
    let mut offered = view.menu.iter().filter(|entry| entry.offered);
    offered.find_map(|entry| entry.grant.as_ref())
}

/// Summarizes the risk before the choices. An approval and an observed check are
/// independent facts, even when the reviewer asks for the same outcome as a check.
#[must_use]
pub fn review_brief(view: &DecisionView) -> ReviewBrief {
    let failure = view.kind == yunta_domain::event::DecisionKind::Failure;
    let question = if !view.operation_inputs.is_empty() && !failure {
        "Review the submitted operation inputs privately in Yunta.".into()
    } else if failure {
        "Check the failed step in Yunta before choosing how to recover.".into()
    } else if view.question.trim().is_empty() {
        format!("Review {} in Yunta.", view.node)
    } else {
        brief_line(&view.question)
    };
    let mut attention = Vec::new();
    let open = view.findings.iter().filter(|f| !f.settled);
    let total = open.clone().count();
    if total > 0 || !view.notes.is_empty() {
        attention.push(format!(
            "Open findings: {total} · Notes recorded: {}",
            view.notes.len()
        ));
    }
    if !failure && view.operation_inputs.is_empty() {
        if let Some(finding) = open.max_by_key(|f| f.severity) {
            attention.push(format!("Check first · {}", brief_line(&finding.summary)));
            attention.push("Review the open findings and the candidate before approving.".into());
        }
    }
    if let Some(fit) = &view.may_not_fit {
        attention.push(fit.line.clone());
    }
    let required = view
        .questions
        .iter()
        .flat_map(|q| &q.questions)
        .filter(|q| q.required)
        .count();
    if required > 0 {
        attention.push(format!(
            "Required answers: {required}. Open this decision in Yunta to answer."
        ));
    }
    if !failure
        && (view.plan.is_some()
            || required > 0
            || !view.diff_files.is_empty()
            || !view.proof_files.is_empty())
    {
        attention.push(
            "Compare the requested change with its proof. Approval alone does not verify it."
                .into(),
        );
    }
    let choices = view
        .menu
        .iter()
        .filter(|e| view.open && e.offered)
        .enumerate()
        .map(|(index, entry)| {
            let mut choice = entry.clone();
            if total > 0 {
                choice.recommended = false;
            }
            let mut line = format_menu_entry(index + 1, &choice, view);
            if let Some(leads) = where_a_grant_leads(&choice) {
                line.push_str(&format!(" · {leads}"));
            }
            if failure {
                match entry.option.as_str() {
                    "retry" => line.push_str(" · Retry on the same base"),
                    "stop" => line.push_str(" · Stop the run"),
                    _ => {}
                }
            }
            line
        })
        .collect();
    let amounts = limit_to_raise(view)
        .filter(|_| view.open)
        .iter()
        .flat_map(|grant| &grant.choices)
        .map(|choice| format!("{}: {}", choice.amount, choice.line))
        .collect();
    ReviewBrief {
        question,
        attention,
        choices,
        amounts,
        needs_answers: required > 0,
    }
}

/// Renders a [`DecisionView`] as a complete semantic [`Document`] following the
/// Plan Review order (`the change`, numbered tasks, `decided for you`, `out of
/// scope`, `risks`, `findings`, `your notes`, and `options`).
#[must_use]
pub fn render_decision(view: &DecisionView) -> Document {
    // Whoever has the page may not be who answers it, and the view does not say.
    let state_label = match view.open {
        true => Answerer::Unknown.word(Mark::NeedsYou),
        false => "resolved",
    };
    let mut doc = titled_doc(format!(
        "Decision {} ({}, {}, node {})",
        view.id.as_str(),
        decision_kind_label(view.kind),
        state_label,
        view.node.as_str()
    ))
    .with(prose(&view.question));

    if !view.operation_inputs.is_empty() {
        doc = doc.with(build_operation_inputs_block(&view.operation_inputs));
    }

    if !view.launch_issues.is_empty() {
        doc = doc.with(build_launch_issues_block(&view.launch_issues));
    }

    if let Some(drift) = &view.config_drift {
        doc = doc.with(build_config_drift_block(drift));
    }

    for proposed in view
        .base_criteria
        .iter()
        .filter(|c| c.base_status == BaseStatus::Pending)
    {
        doc = doc.with(section(
            format!("Proposed check {}", proposed.criterion_id),
            vec![
                prose(&proposed.proves),
                kv_block(vec![kv("command", &proposed.command)]),
            ],
        ));
    }

    if let Some(prior) = &view.previous_round {
        doc = doc.with(build_prior_round_block(prior));
    }

    if let Some(plan) = &view.plan {
        doc = append_plan_places(doc, &BesidePlan::of_decision(view), plan);
    }

    if let Some(qdoc) = &view.questions {
        doc = doc.with(build_questions_block(qdoc, &BTreeMap::new()));
    }

    if !view.findings.is_empty() {
        doc = doc.with(build_findings_block(view));
    }

    if !view.notes.is_empty() {
        doc = doc.with(build_notes_block(&view.notes));
    }

    if let Some(fit) = &view.may_not_fit {
        doc = doc.with(section_toned(
            Tone::Warning,
            "the plan may not fit",
            plan_fit_blocks(fit),
        ));
    }

    doc.with(build_decision_foot_block(view))
}

/// What the configuration says now that differs from what the run froze, in the engine's words:
/// its heading, each runner `rebind` would apply, `from -> to`, and what a live run keeps.
fn build_config_drift_block(drift: &ConfigDriftView) -> Block {
    let mut lines: Vec<Block> = drift
        .runners
        .iter()
        .map(|change| note(runner_change_line(change)))
        .collect();
    if let Some(kept) = &drift.kept {
        lines.push(prose(kept));
    }
    section(drift.heading.clone(), lines)
}

/// One runner `rebind` applies, as the decision shows it:
/// `runners.builder  Latest Opus on Claude Code -> Gemini Neon on Antigravity`.
#[must_use]
pub fn runner_change_line(change: &RunnerChangeView) -> String {
    format!(
        "runners.{}  {} -> {}",
        change.runner,
        change.from.as_deref().unwrap_or("(not in this run)"),
        change.to
    )
}

/// The lines every surface says after a resolution, in order: `Applied runners.builder  Latest
/// Opus on Claude Code -> Gemini Neon on Antigravity` for each runner `rebind` applied, then the
/// sentence of what `grant` raised, then the [`goes_on_lines`] of a `retry` or a `rebind`. They
/// are the result's rows, never the rows the decision showed, because `rebind` applies the
/// configuration as it stands when the answer is recorded. Empty when the answer applied none of
/// them.
#[must_use]
pub fn applied_lines(resolved: &DecisionResolveResult) -> Vec<String> {
    let DecisionResolveResult {
        rebound,
        granted,
        picked,
        warnings,
        ..
    } = resolved;
    lines_of_applied(rebound, granted.as_deref(), picked.as_ref(), warnings)
}

/// What a command that a person wrote in another tool applied to its run. Empty when there is nothing
/// to tell, as after a note or a stop. Not whether the command ran: one that did not is an error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// The runner definitions `rebind` applied, each beside the one the run had.
    pub rebound: Vec<RunnerChangeView>,
    /// What a grant raised, in the words the engine wrote for it.
    pub granted: Option<String>,
    /// The model the run goes on with, when the person gave it one or a runner.
    pub model: Option<ExactModel>,
    /// What the person should know of what they gave the run.
    pub warnings: Vec<String>,
}

/// The most characters of a command that its refusal repeats: room for every option of one, and
/// not for a message somebody pasted after it.
const NAMED_COMMAND_CHARS: usize = 120;

/// What a bridge says to the person who wrote `command`, one line each: what it applied, as
/// [`applied_lines`] says it, or that it is refused and why. Empty when it applied nothing there
/// is to tell.
///
/// Only a refusal names the command. What a command applied says by itself which one it answers,
/// and a refusal says what is wrong, which can be true of several.
#[must_use]
pub fn lines_after_command(
    command: &str,
    outcome: Result<&Applied, &ProtocolError>,
) -> Vec<String> {
    match outcome {
        Ok(applied) => lines_of_applied(
            &applied.rebound,
            applied.granted.as_deref(),
            applied.model.as_ref(),
            &applied.warnings,
        ),
        Err(refused) => refused_lines(command, refused),
    }
}

/// `refused: /yunta resume`, then the problem and optional fix from [`present_error`], or each
/// preflight issue with its fix when a start is refused. Never shows raw `[rule]` tags or prefixes
/// symptoms with `fix:`.
fn refused_lines(command: &str, refused: &ProtocolError) -> Vec<String> {
    let named = truncate_preview(command, NAMED_COMMAND_CHARS);
    let kind = error_code_label(refused.code);
    let title = if named.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}: {named}")
    };
    let presented = present_error(refused);
    let mut why: Vec<String> = match PreflightReport::of_refusal(refused) {
        Some(report) if !report.issues.is_empty() => report
            .issues
            .into_iter()
            .flat_map(|issue| [Some(issue.message), fix_line(&issue.fix)])
            .flatten()
            .collect(),
        _ => {
            let mut body = vec![presented.problem];
            if let Some(fix) = presented.fix.as_deref().and_then(fix_line) {
                body.push(fix);
            }
            body
        }
    };
    if let Some(fault_id) = &presented.technical.fault_id {
        why.push(format!("Fault ID: {fault_id}"));
    }
    let lines = why.iter().flat_map(|said| said.lines()).map(str::trim);
    let lines = lines.filter(|line| !line.is_empty()).map(str::to_owned);
    std::iter::once(title).chain(lines).collect()
}

fn lines_of_applied(
    rebound: &[RunnerChangeView],
    granted: Option<&str>,
    model: Option<&ExactModel>,
    warnings: &[String],
) -> Vec<String> {
    let changes = rebound.iter().map(runner_change_line);
    changes
        .map(|change| format!("Applied {change}"))
        .chain(granted.map(str::to_owned))
        .chain(goes_on_lines(model, warnings))
        .collect()
}

/// The lines every surface says of a run that goes on: `Goes on with GPT 6.3 Astra · Low` for the
/// model a person gave it, by itself or through a runner, then each warning of what they gave.
/// Empty when it goes on as it was.
#[must_use]
pub fn goes_on_lines(model: Option<&ExactModel>, warnings: &[String]) -> Vec<String> {
    let model = model.map(ModelChoice::from);
    let goes_on = model.map(|model| format!("Goes on with {model}"));
    let warnings = warnings.iter().map(|warning| warning_line(warning));
    goes_on.into_iter().chain(warnings).collect()
}

/// `warning: Claude Code does not list ...`, as every surface that speaks in lines says one.
#[must_use]
pub fn warning_line(warning: &str) -> String {
    format!("warning: {warning}")
}

/// What stopped a launch, each issue with its fix, as the server wrote them for this reader.
fn build_launch_issues_block(issues: &[LaunchIssueView]) -> Block {
    let children = issues
        .iter()
        .map(|issue| {
            kv_block(vec![
                kv("issue", format!("{} ({})", issue.message, issue.code)),
                kv("fix", &issue.fix),
            ])
        })
        .collect();
    section_toned(Tone::Warning, "launch refused", children)
}

fn build_prior_round_block(prior: &RoundComparisonView) -> Block {
    let mut children = Vec::new();
    let mut rows = vec![kv("previous option", prior.option_taken.as_str())];
    if let Some(text) = &prior.answer_text {
        rows.push(kv("previous answer", text));
    }
    children.push(kv_block(rows));
    for n in &prior.notes {
        let caution = matches!(n.state, NoteState::ReachedNoSession)
            || n.answers.iter().any(|a| !a.followed || a.work_not_kept);
        let prefix = if caution { "caution:" } else { "ok:" };
        children.push(note(format!(
            "{prefix} {} -> {}: {}",
            n.part,
            n.state.word(),
            n.text
        )));
    }
    for (part_key, state) in &prior.part_changes {
        let label = match state {
            PartDiffState::New => "new",
            PartDiffState::Changed => "changed",
            PartDiffState::Gone => "gone",
            PartDiffState::Stands => "stands",
        };
        children.push(note(format!("part {part_key}: {label}")));
    }
    section("Since previous round", children)
}

/// What a page about a plan shows beside the plan itself. A gate has notes, findings and a
/// recommendation; a plan read on its own has only what its proofs said.
pub(crate) struct BesidePlan<'a> {
    base_criteria: &'a [BaseCriterionView],
    proof_files: &'a BTreeMap<String, String>,
    findings: &'a [FindingView],
    notes: &'a [NoteView],
    recommendation: Option<&'a RecommendationView>,
    document_deliverers: Option<&'a BTreeMap<String, DocumentDelivererView>>,
}

impl<'a> BesidePlan<'a> {
    fn of_decision(view: &'a DecisionView) -> Self {
        Self {
            base_criteria: &view.base_criteria,
            proof_files: &view.proof_files,
            findings: &view.findings,
            notes: &view.notes,
            recommendation: view.recommendation.as_ref(),
            document_deliverers: Some(&view.document_deliverers),
        }
    }

    pub(crate) fn of_plan(plan: &'a RunPlan) -> Self {
        Self {
            base_criteria: &plan.base_criteria,
            proof_files: &plan.proof_files,
            findings: &[],
            notes: &[],
            recommendation: None,
            document_deliverers: None,
        }
    }
}

pub(crate) fn append_plan_places(
    mut doc: Document,
    beside: &BesidePlan<'_>,
    plan: &TasksDocument,
) -> Document {
    doc = doc.with(build_the_change_block(beside, plan));

    for (idx, task) in plan.tasks.iter().enumerate() {
        doc = doc.with(build_task_full_block(beside, idx, task));
    }

    if !plan.choices.is_empty() {
        doc = doc.with(build_choices_block(beside, plan));
    }
    if !plan.out_of_scope.is_empty() {
        doc = doc.with(build_out_of_scope_block(beside, plan));
    }
    if !plan.risks.is_empty() {
        doc = doc.with(build_risks_block(beside, plan));
    }

    doc
}

fn build_the_change_block(beside: &BesidePlan<'_>, plan: &TasksDocument) -> Block {
    let mut children = Vec::new();
    let overview = plan.description.as_deref().unwrap_or(&plan.summary);
    children.push(prose(overview));

    let mut look_first = Vec::new();
    for f in beside.findings {
        if matches!(
            f.severity,
            FindingSeverity::Major | FindingSeverity::Blocking
        ) {
            let loc = f.location.as_deref().unwrap_or("plan");
            let status = if f.settled { " (settled)" } else { "" };
            look_first.push(note(format!(
                "[{}] {loc}: {}{status}",
                finding_severity_label(f.severity),
                f.summary
            )));
        }
    }
    for t in &plan.tasks {
        if let Some(reason) = &t.unproven {
            look_first.push(note(format!(
                "task {} without proof: {reason}",
                t.id.as_str()
            )));
        }
    }
    if !plan.choices.is_empty() {
        look_first.push(note(counted(
            plan.choices.len(),
            "choice decided for you",
            "choices decided for you",
        )));
    }
    if !look_first.is_empty() {
        children.push(subsection(Tone::Warning, "look at these first", look_first));
    }

    if let Some(rec) = beside.recommendation {
        children.push(note(format!(
            "recommended by {}: {} ({})",
            rec.by,
            rec.option.as_str(),
            rec.reason
        )));
    }

    if let Some(design) = plan.design.as_deref().filter(|d| !d.trim().is_empty()) {
        children.push(prose(design));
    }

    if !plan.tasks.is_empty() {
        let order_rows = plan
            .tasks
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let deps = if t.depends_on.is_empty() {
                    "independent".to_string()
                } else {
                    let ids: Vec<&str> = t.depends_on.iter().map(|d| d.as_str()).collect();
                    format!("after {}", ids.join(", "))
                };
                kv(format!("{}. {}", i + 1, t.id.as_str()), deps)
            })
            .collect();
        children.push(subsection(
            Tone::Strong,
            "order of work",
            vec![kv_block(order_rows)],
        ));
    }

    let mut meta = vec![
        kv("base judgment", base_judgment_text(beside.base_criteria)),
        kv("tasks", plan.tasks.len().to_string()),
    ];
    for (doc_name, deliverer) in beside.document_deliverers.into_iter().flatten() {
        let who = match (&deliverer.runner, &deliverer.model) {
            (Some(r), Some(m)) => format!("{r} ({m})"),
            (Some(r), None) => r.clone(),
            _ => deliverer.node.as_str().to_string(),
        };
        meta.push(kv(format!("delivered {doc_name}"), who));
    }
    children.push(kv_block(meta));

    for n in beside.notes.iter().filter(|n| matches!(n.part, Part::Plan)) {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }

    section("the change", children)
}

/// Summarizes a task's base proof state as plain prose.
fn task_proof_summary_text(beside: &BesidePlan<'_>, task: &TaskItem) -> String {
    if let Some(reason) = &task.unproven {
        return format!("unproven: {reason}");
    }
    let checks: Vec<_> = beside
        .base_criteria
        .iter()
        .filter(|c| c.task_id == task.id.as_str())
        .collect();
    if checks.is_empty() {
        counted(task.criteria.len(), "criterion", "criteria")
    } else {
        base_judgment_text(checks)
    }
}

/// What checks said of the base commit. One that has not run on it is counted as such: a plan
/// whose checks are all ahead would otherwise read as one whose proofs pass without the change.
fn base_judgment_text<'a>(checks: impl IntoIterator<Item = &'a BaseCriterionView>) -> String {
    let (mut red, mut guards, mut judged, mut ahead) = (0_usize, 0_usize, 0_usize, 0_usize);
    for check in checks {
        match (check.is_guard, check.base_status) {
            (_, BaseStatus::Pending) => {
                ahead += 1;
                continue;
            }
            (false, BaseStatus::Red) => red += 1,
            (true, BaseStatus::Green) => guards += 1,
            (_, BaseStatus::Red | BaseStatus::Green)
            | (_, BaseStatus::Skipped | BaseStatus::NoResult) => {}
        }
        judged += 1;
    }
    let guards = counted(guards, "guard", "guards");
    let said = format!("{red} red on base, {guards} green");
    match (judged, ahead) {
        (_, 0) => said,
        (0, _) => format!("{ahead} not run on the base"),
        _ => format!("{said}, {ahead} not run on the base"),
    }
}

fn build_task_full_block(beside: &BesidePlan<'_>, idx: usize, task: &TaskItem) -> Block {
    let mut children = Vec::new();
    for f in beside
        .findings
        .iter()
        .filter(|finding| finding_is_about(finding, task))
    {
        children.push(note(format!(
            "[{}] {}: {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        )));
    }

    let mut meta = vec![kv("proof", task_proof_summary_text(beside, task))];
    if !task.depends_on.is_empty() {
        let deps: Vec<&str> = task.depends_on.iter().map(|d| d.as_str()).collect();
        meta.push(kv("depends on", deps.join(", ")));
    }
    if !task.uses.is_empty() {
        meta.push(kv("uses", task.uses.join(", ")));
    }
    children.push(kv_block(meta));

    for n in beside
        .notes
        .iter()
        .filter(|n| matches!(&n.part, Part::Task { task: t } if t == &task.id))
    {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }

    if !task.criteria.is_empty() {
        let items: Vec<String> = task
            .criteria
            .iter()
            .map(|c| match c {
                TaskCriterion::Cmd { cmd, proves, .. } => format!("{proves} [{cmd}]"),
                TaskCriterion::Run { run, proves, .. } => format!("{proves} [{}]", run.as_str()),
                TaskCriterion::Gone { gone, proves, .. } => format!("{proves} [gone: {gone}]"),
            })
            .collect();
        children.push(subsection(
            Tone::Strong,
            "criteria",
            vec![list_block(true, items)],
        ));
    } else if let Some(reason) = &task.unproven {
        children.push(note(format!("unproven: {reason}")));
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
        for p in beside.proof_files.keys() {
            task_proof_paths.insert(p.clone());
        }
    }
    for proof_path in task_proof_paths {
        if let Some(content) = beside.proof_files.get(&proof_path) {
            let part = Part::ProofFile {
                task: task.id.clone(),
                path: proof_path.clone(),
            };
            children.push(proof_block(&proof_path, content, &part, beside.notes));
        }
    }

    for change in &task.changes {
        let part = Part::Change {
            task: task.id.clone(),
            path: change.at.clone(),
        };
        let code = change.code.as_deref().unwrap_or_default();
        children.push(change_block(
            &change.at,
            &change.what,
            code,
            &part,
            beside.notes,
        ));
    }

    let mut detail_rows = Vec::new();
    if let Some(planner_notes) = &task.notes {
        detail_rows.push(kv("planner says", planner_notes));
    }
    if !task.invariants.is_empty() {
        detail_rows.push(kv("invariants", task.invariants.join("; ")));
    }
    if !task.scope.is_empty() {
        detail_rows.push(kv("scope", task.scope.join(", ")));
    }
    if !detail_rows.is_empty() {
        children.push(subsection(
            Tone::Muted,
            format!("notes on task {}", idx + 1),
            vec![kv_block(detail_rows)],
        ));
    }

    section(
        format!("{}. {} ({})", idx + 1, task.title, task.id.as_str()),
        children,
    )
}

fn build_choices_block(beside: &BesidePlan<'_>, plan: &TasksDocument) -> Block {
    let mut children = Vec::new();
    for c in &plan.choices {
        let part = Part::Choice { id: c.id.clone() };
        let mut rows = vec![kv("question", &c.question), kv("picked", &c.choice)];
        if !c.alternatives.is_empty() {
            rows.push(kv("alternatives", c.alternatives.join(", ")));
        }
        rows.push(kv("why", &c.why));
        if !c.answers.is_empty() {
            rows.push(kv("answers", c.answers.join("; ")));
        }
        children.push(kv_block(rows));
        for n in beside.notes.iter().filter(|n| n.part == part) {
            children.push(note(format!(
                "[{}] {}",
                author_note_label(&n.author),
                n.text
            )));
        }
    }
    section("decided for you", children)
}

fn build_out_of_scope_block(beside: &BesidePlan<'_>, plan: &TasksDocument) -> Block {
    let mut children = vec![list_block(true, plan.out_of_scope.clone())];
    for n in beside
        .notes
        .iter()
        .filter(|n| matches!(n.part, Part::OutOfScope))
    {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }
    section("out of scope", children)
}

fn build_risks_block(beside: &BesidePlan<'_>, plan: &TasksDocument) -> Block {
    let mut children = vec![list_block(true, plan.risks.clone())];
    for n in beside
        .notes
        .iter()
        .filter(|n| matches!(n.part, Part::Risks))
    {
        children.push(note(format!(
            "[{}] {}",
            author_note_label(&n.author),
            n.text
        )));
    }
    section("risks", children)
}

fn build_questions_block(qdoc: &QuestionsDocument, answers: &BTreeMap<String, String>) -> Block {
    let mut children = Vec::new();
    for (idx, q) in qdoc.questions.iter().enumerate() {
        let kind_label = match q.kind {
            QuestionType::Text => "text",
            QuestionType::Choice => "choice",
            QuestionType::Bool => "bool",
        };
        let current = answers
            .get(q.id.as_str())
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .unwrap_or("(unanswered)");
        let mut rows = vec![
            kv(
                format!("{}. {} ({kind_label})", idx + 1, q.id.as_str()),
                &q.text,
            ),
            kv("answer", current),
        ];
        if !q.values.is_empty() {
            rows.push(kv("choices", q.values.join(" | ")));
        }
        if let Some(assumes) = &q.assumes {
            rows.push(kv("assumes", assumes));
        }
        children.push(kv_block(rows));
    }
    section("questions", children)
}

fn build_findings_block(view: &DecisionView) -> Block {
    let mut children = Vec::new();
    for f in &view.findings {
        let loc = f.location.as_deref().unwrap_or("plan");
        let mut text = format!(
            "[{}] {} ({loc}): {}",
            finding_severity_label(f.severity),
            f.id,
            f.summary
        );
        if let Some(crit) = &f.proposed_criterion {
            text.push_str(&format!(" | proposed criterion: {crit}"));
        }
        if let Some(ans) = &f.answer {
            text.push_str(&format!(" -> {ans}"));
        }
        children.push(note(text));
        for n in view
            .notes
            .iter()
            .filter(|n| matches!(&n.part, Part::Finding { id } if id.as_str() == f.id))
        {
            children.push(note(format!(
                "  [{}] {}",
                author_note_label(&n.author),
                n.text
            )));
        }
    }
    section("findings", children)
}

fn build_notes_block(notes: &[NoteView]) -> Block {
    let mut children = Vec::new();
    for n in notes {
        let header = match &n.passage {
            Some(p) => format!("{} (lines {}..{}): {}", n.part, p.start, p.end, n.text),
            None => format!("{}: {}", n.part, n.text),
        };
        children.push(kv_block(vec![
            kv(author_note_label(&n.author), header),
            kv("state", n.state.word()),
        ]));
        for (ln, text) in &n.quoted_lines {
            children.push(note(format!("  {ln}: {text}")));
        }
        for ans in &n.answers {
            let status = if ans.work_not_kept {
                "work not kept"
            } else if ans.followed {
                "followed"
            } else {
                "not followed"
            };
            children.push(note(format!(
                "answer ({status}, {}): {}",
                ans.session_id.as_str(),
                ans.text
            )));
        }
    }
    section("your notes", children)
}

fn build_decision_foot_block(view: &DecisionView) -> Block {
    let mut children = Vec::new();
    for (idx, entry) in view.menu.iter().enumerate() {
        children.push(note(format_menu_entry(idx + 1, entry, view)));
        children.extend(entry.grant.as_ref().and_then(grant_choices));
    }
    if let Some(resolved) = &view.resolved_option {
        let mut rows = vec![kv("chosen", resolved.as_str())];
        if let Some(text) = &view.resolved_text {
            rows.push(kv("answer", text));
        }
        children.push(kv_block(rows));
    }
    section_toned(Tone::Strong, "options", children)
}

/// One option of a decision for whoever types its id, as in `yunta decide <run> rebind`: its
/// name, its id, and where it leads, where notes go and which findings it settles, or why it is
/// not offered.
#[must_use]
pub fn format_menu_entry(ordinal: usize, entry: &DecisionMenuEntry, view: &DecisionView) -> String {
    let mut parts = vec![format!("{ordinal}. {} ({})", entry.label, entry.option)];
    if !entry.offered {
        if let Some(reason) = &entry.not_offered_reason {
            parts.push(format!("[unavailable: {reason}]"));
        } else {
            parts.push("[unavailable]".to_string());
        }
        return parts.join(" ");
    }

    if let Some(target) = &entry.to_node {
        let left = match entry.returns_left() {
            None => String::new(),
            Some(0) => " (the last time)".to_string(),
            Some(left) => {
                let times = counted(left as usize, "more time", "more times");
                format!(" ({times} after this)")
            }
        };
        parts.push(format!("sends to `{target}`{left}"));
    } else if !entry.next_nodes.is_empty() {
        let nexts: Vec<&str> = entry.next_nodes.iter().map(|n| n.as_str()).collect();
        let mut detail = format!("runs next: {}", nexts.join(", "));
        if let Some(count) = entry.next_task_count {
            let unit = if count == 1 { "task" } else { "tasks" };
            detail.push_str(&format!(" ({count} {unit})"));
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
        if carried > 0 {
            parts.push(format!("forwards {}", counted(carried, "note", "notes")));
        }
        if unreached > 0 {
            let (one, many) = ("note stays", "notes stay");
            parts.push(format!("{} in this review", counted(unreached, one, many)));
        }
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

/// Where the amount `entry` proposes leaves its limit: `New limit $32, $5.55 left`. `None` for an
/// option that grants nothing, or whose amount a person has to write.
fn where_a_grant_leads(entry: &DecisionMenuEntry) -> Option<&str> {
    let grant = entry.grant.as_ref()?;
    let mut choices = grant.choices.iter();
    let proposed = choices.find(|choice| choice.amount == grant.amount)?;
    Some(&proposed.line)
}

/// What a note is on, with the lines it quotes.
#[must_use]
pub fn note_anchor(part: &Part, passage: Option<Passage>) -> String {
    match passage {
        Some(p) => format!("{part} (lines {}..{})", p.start, p.end),
        None => part.to_string(),
    }
}

/// Where one note goes, or the text of an answer that sends work back, and what the agent there
/// cannot do about it.
#[must_use]
pub fn note_destination_lines(dest: &NoteDestination) -> Vec<String> {
    let anchor = note_anchor(&dest.part, dest.passage);
    let target = match (&dest.target_kind[..], dest.target_name.as_deref()) {
        ("no_session" | "none", _) => "reaches no session".to_string(),
        (kind, Some(name)) => format!("{kind} `{name}`"),
        (kind, None) => kind.to_string(),
    };
    let mut lines = vec![match dest.part {
        Part::Decision => format!("Your text -> {target}."),
        _ => format!("Note {anchor} -> {target}."),
    }];
    if dest.builder_cannot_edit_proof {
        lines.push(format!(
            "Warning: builder cannot edit proof files for {anchor}; adjust the plan to change proofs."
        ));
    }
    lines
}

/// What answering a failure with `retry` does: the step again, or the checks that failed before it
/// started.
pub(crate) fn what_a_retry_repeats(view: &DecisionView) -> String {
    if view.about_the_checks {
        "Repeats the checks on the same commit. They can fail again.".to_owned()
    } else {
        format!(
            "Repeats {} on the same commit. It can fail again.",
            view.node
        )
    }
}

/// What giving `entry` as the answer brings, for whoever confirms it from its id: the option, the
/// amount it grants, what it repeats, where each note goes, the findings it accepts and what of the
/// plan stayed unread.
#[must_use]
pub fn format_confirm_consequences(
    ordinal: usize,
    entry: &DecisionMenuEntry,
    view: &DecisionView,
    unopened_places: &[String],
) -> Vec<String> {
    let written = entry
        .grant
        .as_ref()
        .and_then(|grant| grant.written.as_ref());
    let mut lines = match written {
        Some(WrittenAmount::Grants { label, line, .. }) => {
            let chosen = DecisionMenuEntry {
                label: label.clone(),
                ..entry.clone()
            };
            vec![format_menu_entry(ordinal, &chosen, view), line.clone()]
        }
        Some(WrittenAmount::Refused { reason }) => vec![format!("Grants nothing: {reason}")],
        None => {
            let leads = where_a_grant_leads(entry).map(str::to_owned);
            let option = format_menu_entry(ordinal, entry, view);
            [option].into_iter().chain(leads).collect()
        }
    };
    if view.kind == yunta_domain::event::DecisionKind::Failure {
        match entry.option.as_str() {
            "retry" => lines.push(what_a_retry_repeats(view)),
            "stop" => lines.push("Stop this run and keep the failure in its history.".into()),
            _ => {}
        }
    }
    lines.extend(entry.note_routing.iter().flat_map(note_destination_lines));
    let open_majors: Vec<&FindingView> = view
        .findings
        .iter()
        .filter(|f| {
            !f.settled
                && matches!(
                    f.severity,
                    FindingSeverity::Major | FindingSeverity::Blocking
                )
        })
        .collect();
    if entry.to_node.is_none() && !open_majors.is_empty() {
        for f in open_majors {
            lines.push(format!(
                "Accepts {}: {} ({}).",
                finding_severity_label(f.severity),
                f.summary,
                f.id
            ));
        }
    }
    if !view.operation_inputs.is_empty() {
        for (key, value) in &view.operation_inputs {
            lines.push(format!(
                "Operation input: {}",
                format_operation_input_entry(key, value)
            ));
        }
    }
    if !unopened_places.is_empty() {
        let label = if unopened_places.len() == 1 {
            "Unopened place"
        } else {
            "Unopened places"
        };
        lines.push(format!("{label}: {}.", unopened_places.join(", ")));
    }
    lines
}

/// Human-facing label for [`FindingSeverity`].
#[must_use]
pub const fn finding_severity_label(sev: FindingSeverity) -> &'static str {
    match sev {
        FindingSeverity::Note => "note",
        FindingSeverity::Minor => "minor",
        FindingSeverity::Major => "major",
        FindingSeverity::Blocking => "blocking",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_protocol::error::ErrorCode;
    use yunta_protocol::methods::PreflightMode;
    use yunta_protocol::views::{ExecutionPlan, PreflightIssue, PreflightIssueKind, RunOutline};

    fn told(command: &str, refused: &ProtocolError) -> Vec<String> {
        lines_after_command(command, Err(refused))
    }

    #[test]
    fn a_refusal_names_its_command_and_says_each_line_of_its_problem_and_fix() {
        let busy = ProtocolError::refused("parallel_runs", "All parallel run slots are busy.")
            .with_fix("Wait for an active run to finish.");
        assert_eq!(
            told("/yunta resume", &busy),
            [
                "refused: /yunta resume",
                "All parallel run slots are busy.",
                "fix: Wait for an active run to finish.",
            ]
        );

        let without_fix = ProtocolError::new(
            ErrorCode::Invalid,
            Some("command_parse"),
            "Unexpected argument `--now` for `/yunta stop`.",
        )
        .with_fix("Usage: /yunta stop [--run <id>]\nExample: /yunta stop");
        assert_eq!(
            told("/yunta stop --now", &without_fix),
            [
                "invalid: /yunta stop --now",
                "Unexpected argument `--now` for `/yunta stop`.",
                "fix: Usage: /yunta stop [--run <id>]",
                "Example: /yunta stop",
            ]
        );

        let symptom_only = ProtocolError::new(
            ErrorCode::NotFound,
            Some("run_not_found"),
            "No Yunta run belongs to `acme/app#42`.",
        );
        let lines = told("/yunta stop", &symptom_only);
        assert_eq!(
            lines,
            [
                "not found: /yunta stop",
                "No Yunta run belongs to `acme/app#42`.",
            ]
        );
        assert!(!lines.iter().any(|l| l.contains("run_not_found")));
        assert!(!lines.iter().any(|l| l.starts_with("fix:")));

        let bare = ProtocolError::new(ErrorCode::Conflict, None, "");
        assert_eq!(
            told("/yunta stop", &bare),
            [
                "conflict: /yunta stop",
                "The state changed before this action finished.",
            ]
        );

        let internal =
            ProtocolError::internal("An internal daemon error occurred.").with_fault_id("flt_42");
        assert_eq!(
            told("/yunta stop", &internal),
            [
                "internal: /yunta stop",
                "An internal daemon error occurred.",
                "fix: Inspect daemon logs or run `yunta doctor`.",
                "Fault ID: flt_42",
            ]
        );
    }

    #[test]
    fn a_refusal_repeats_the_start_of_a_long_command() {
        let refused = ProtocolError::refused("parallel_runs", "");
        let fits = format!("/yunta say {}", "a".repeat(109));
        assert_eq!(
            told(&fits, &refused),
            [
                format!("refused: {fits}"),
                "Yunta refused this action.".to_owned(),
            ]
        );
        assert_eq!(
            told(&format!("{fits}b"), &refused),
            [
                format!("refused: {fits}..."),
                "Yunta refused this action.".to_owned(),
            ]
        );
    }

    #[test]
    fn a_refused_start_says_every_issue_with_its_fix() {
        let issue = |message: &str, fix: &str| PreflightIssue {
            kind: PreflightIssueKind::BaseRefInvalid,
            message: message.into(),
            fix: fix.into(),
            remediation: None,
        };
        let report = PreflightReport {
            outline: RunOutline::default(),
            execution: ExecutionPlan::default(),
            mode: PreflightMode::Launch,
            target: None,
            workflow: "fix".into(),
            base_sha: None,
            follows: None,
            warnings: Vec::new(),
            issues: vec![
                issue("no commit is named `nope`", "name a branch"),
                issue("the workflow asks for `request`", ""),
            ],
            project_initialized: true,
            inputs: Vec::new(),
        };
        assert_eq!(
            told("/yunta run fix", &report.refusal().unwrap()),
            [
                "refused: /yunta run fix",
                "no commit is named `nope`",
                "fix: name a branch",
                "the workflow asks for `request`",
            ]
        );
    }

    #[test]
    fn a_command_that_applied_nothing_to_tell_says_nothing() {
        let nothing = Applied::default();
        assert!(lines_after_command("/yunta stop", Ok(&nothing)).is_empty());
    }

    #[test]
    fn brief_distinguishes_forwarded_notes_and_skips_withheld_choices() {
        let mut view = crate::stories::sample_plan_review_decision();
        let brief = review_brief(&view);
        assert!(brief.choices[0].contains("1 task)"));
        assert!(brief.choices[0].contains("forwards 1 note"));
        assert!(!brief.choices[0].contains("no session"));

        view.menu[0].note_routing[0].target_kind = "no_session".into();
        view.menu[1].offered = false;
        let restricted = review_brief(&view);
        assert_eq!(restricted.choices.len(), 1);
        assert!(restricted.choices[0].contains("1 note stays in this review"));
        view.open = false;
        assert!(review_brief(&view).choices.is_empty());
    }

    #[test]
    fn quote_operation_input_escapes_control_ansi_bidi_and_preserves_boundaries() {
        assert_eq!(quote_operation_input("42"), "\"42\"");
        assert_eq!(quote_operation_input(""), "\"\"");
        assert_eq!(quote_operation_input(" 42 "), "\" 42 \"");
        assert_eq!(quote_operation_input("a\"b\\c"), "\"a\\\"b\\\\c\"");

        let untrusted = "ok\n\r\t\0\x08\x1b[31mFAKE\x1b[0m\u{202e}spoof\u{2066}";
        let quoted = quote_operation_input(untrusted);
        assert_eq!(
            quoted,
            "\"ok\\n\\r\\t\\0\\u{8}\\u{1b}[31mFAKE\\u{1b}[0m\\u{202e}spoof\\u{2066}\""
        );
        assert!(!quoted.chars().any(|c| c.is_control()));
        assert!(!quoted.contains('\x1b'));
        assert!(!quoted.contains('\u{202e}'));

        assert_eq!(format_operation_input_key("order-id"), "order-id");
        assert_eq!(format_operation_input_key("bad\nkey"), "\"bad\\nkey\"");
        assert_eq!(format_operation_input_key(""), "\"\"");
    }

    #[test]
    fn render_decision_shows_unclipped_quoted_operation_inputs_when_present_and_omits_when_absent()
    {
        use surco_cli::{ColorDepth, GlyphSet, Terminal};
        use surco_tokens::Theme;
        use yunta_domain::event::DecisionKind;
        use yunta_domain::id::{DecisionId, NodePath, OptionId, RunId};

        let long_tail = "END_SENTINEL_987654321";
        let long_value = format!("START_{}_{long_tail}", "x".repeat(180));
        let mut inputs = BTreeMap::new();
        inputs.insert("order-id".to_string(), "42".to_string());
        inputs.insert(
            "note".to_string(),
            "check\n\x1b[31mFAKE\x1b[0m\u{202e}tail".to_string(),
        );
        inputs.insert("payload".to_string(), long_value.clone());

        let view = DecisionView {
            id: DecisionId::example(),
            run: RunId::example(),
            revision: 1,
            kind: DecisionKind::Gate,
            node: NodePath::parse("untrusted-entry").unwrap(),
            open: true,
            question: "Approve untrusted external input before opening any agent session?".into(),
            menu: vec![DecisionMenuEntry {
                option: OptionId::parse("approve").unwrap(),
                offered: true,
                not_offered_reason: None,
                to_node: None,
                next_round: None,
                max_rounds: None,
                next_nodes: Vec::new(),
                next_task_count: None,
                settles_findings: BTreeMap::new(),
                note_routing: Vec::new(),
                recommended: false,
                label: "Approve".into(),
                grant: None,
            }],
            recommendation: None,
            plan: None,
            questions: None,
            document_deliverers: BTreeMap::new(),
            base_criteria: Vec::new(),
            proof_files: BTreeMap::new(),
            diff_files: BTreeMap::new(),
            findings: Vec::new(),
            notes: Vec::new(),
            opened_places: Vec::new(),
            previous_round: None,
            resolved_option: None,
            resolved_text: None,
            operation_inputs: inputs,
            about_the_checks: false,
            launch_issues: Vec::new(),
            config_drift: None,
            stopped_on: None,
            may_not_fit: None,
        };

        let doc = render_decision(&view);
        let term =
            Terminal::new(80, Theme::dark(), ColorDepth::Plain, GlyphSet::Ascii, false).draw(&doc);
        let md = surco_markdown::page(&doc);

        let inputs_pos = term
            .find("Operation inputs")
            .expect("Operation inputs heading must render");
        let options_pos = term.find("options").expect("options heading must render");
        assert!(
            inputs_pos < options_pos,
            "Operation inputs must appear before approval options:\n{term}"
        );
        assert!(!term.contains('\x1b'), "raw ESC must not appear:\n{term}");
        assert!(
            !term.contains('\u{202e}'),
            "raw bidi RLO must not appear:\n{term}"
        );
        assert!(!md.contains('\x1b'), "raw ESC must not appear in md:\n{md}");

        let term_joined: String = term.lines().map(str::trim).collect();
        for needle in [
            "order-id = \"42\"",
            "note = \"check\\n\\u{1b}[31mFAKE\\u{1b}[0m\\u{202e}tail\"",
            long_tail,
            &format!("\"{long_value}\""),
        ] {
            assert!(
                term_joined.contains(needle),
                "missing `{needle}` in wrapped terminal output:\n{term}"
            );
        }
        for md_needle in [
            "`order-id` = `\"42\"`",
            "`note` = `\"check\\n\\u{1b}[31mFAKE\\u{1b}[0m\\u{202e}tail\"`",
            &format!("`payload` = `\"{long_value}\"`"),
        ] {
            assert!(
                md.contains(md_needle),
                "missing `{md_needle}` in markdown output:\n{md}"
            );
        }

        let consequences = format_confirm_consequences(1, &view.menu[0], &view, &[]);
        assert!(consequences
            .iter()
            .any(|line| line.contains("order-id = \"42\"")));
        assert!(consequences
            .iter()
            .any(|line| line.contains("\\u{1b}[31mFAKE\\u{1b}[0m")));
        assert!(consequences.iter().any(|line| line.contains(long_tail)));

        let mut empty_view = view;
        empty_view.operation_inputs.clear();
        let empty_doc = render_decision(&empty_view);
        let empty_term =
            Terminal::new(80, Theme::dark(), ColorDepth::Plain, GlyphSet::Ascii, false)
                .draw(&empty_doc);
        let empty_md = surco_markdown::page(&empty_doc);
        assert!(
            !empty_term.contains("Operation inputs"),
            "empty operation_inputs must not render section:\n{empty_term}"
        );
        assert!(!empty_md.contains("Operation inputs"), "{empty_md}");
        let empty_consequences =
            format_confirm_consequences(1, &empty_view.menu[0], &empty_view, &[]);
        assert!(
            !empty_consequences
                .iter()
                .any(|line| line.contains("Operation input:")),
            "{empty_consequences:?}"
        );
    }
}
