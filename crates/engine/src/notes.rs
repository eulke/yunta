//! Person notes on gate decisions: passage validation, line extraction,
//! routing to owed visits or tasks, round-over-round diffing, and answer enforcement.
//!
//! The text of an answer that sends work back is a note too, on the whole decision
//! ([`Part::Decision`]), and so is the one that goes with an answer about files outside the plan:
//! the step that asked goes on with it. It is read from the recorded answer by `DecisionNotes`,
//! never recorded a second time, so the answer and what the agent is told cannot differ.

use std::collections::{BTreeMap, BTreeSet};

use yunta_domain::breakdown::counted;
use yunta_domain::document::{split_lines, Part, Passage};
use yunta_domain::event::{DecisionKind, DecisionOption, Event, EventBody, NoteKey};
use yunta_domain::id::{DecisionId, Digest, NodePath, OptionId, SessionId, TaskId};
use yunta_domain::plan::PlanDocument;
use yunta_domain::workflow::{NodeKind, Workflow};
use yunta_protocol::error::ProtocolError;
use yunta_protocol::methods::PartNote;
use yunta_protocol::views::{NoteAnswerView, NoteDestination, NoteState, PartDiffState};

pub use yunta_workspace::diff::parse_unified_diff_lines;

/// What a person is about to answer a decision with, for the view to say where each piece goes.
#[derive(Debug, Clone, Default)]
pub struct AnswerDraft {
    pub text: Option<String>,
    pub notes: Vec<PartNote>,
}

impl AnswerDraft {
    /// The parts the draft speaks about, the whole decision first.
    pub(crate) fn parts(&self) -> impl Iterator<Item = (Part, Option<Passage>)> + '_ {
        let text = self.text.as_deref().is_some_and(|t| !t.trim().is_empty());
        text.then_some((Part::Decision, None)).into_iter().chain(
            self.notes
                .iter()
                .filter(|note| kept_text(note).is_some())
                .map(|note| (note.part.clone(), note.passage)),
        )
    }
}

/// The text a note keeps. A note with nothing written takes back the one on the same part.
pub(crate) fn kept_text(note: &PartNote) -> Option<&str> {
    (!note.text.trim().is_empty()).then_some(note.text.as_str())
}

struct OpenedDecision {
    kind: DecisionKind,
    node: NodePath,
    /// The step's last visit failed. A delivery judged again opens a failure decision on a step
    /// that finished, and an answer to that one visits no step.
    visit_failed: bool,
    menu: Vec<DecisionOption>,
}

impl OpenedDecision {
    fn sent_back(&self, option: &OptionId) -> Option<&NodePath> {
        let chosen = self.menu.iter().find(|entry| &entry.id == option);
        if let Some(target) = chosen.and_then(|entry| entry.to.as_ref()) {
            return Some(target);
        }
        // `rebind` swaps the agent profile of the failed step, then visits it as `retry` does.
        let visits_again = self.kind == DecisionKind::Failure
            && self.visit_failed
            && matches!(option.as_str(), "retry" | "rebind");
        visits_again.then_some(&self.node)
    }
}

/// What people wrote on the decisions of a run, read from its events: the notes on the parts a
/// decision shows, and the text of each answer that some step goes on with.
#[derive(Default)]
pub(crate) struct DecisionNotes {
    opened: BTreeMap<DecisionId, OpenedDecision>,
    notes: BTreeMap<DecisionId, BTreeMap<NoteKey, Digest>>,
}

impl DecisionNotes {
    pub(crate) fn read(events: &[Event]) -> Self {
        let mut read = Self::default();
        let mut failed: BTreeSet<&NodePath> = BTreeSet::new();
        for event in events {
            match &event.body {
                EventBody::NodeFailed { node, .. } => {
                    failed.insert(node);
                }
                EventBody::NodeStarted { node, .. } | EventBody::NodeFinished { node, .. } => {
                    failed.remove(node);
                }
                EventBody::DecisionOpened {
                    decision,
                    decision_kind,
                    node,
                    menu,
                    ..
                } => {
                    read.opened.insert(
                        decision.clone(),
                        OpenedDecision {
                            kind: *decision_kind,
                            node: node.clone(),
                            visit_failed: failed.contains(node),
                            menu: menu.clone(),
                        },
                    );
                }
                EventBody::DecisionNoted {
                    decision,
                    part,
                    passage,
                    text,
                } => {
                    let key = NoteKey {
                        decision: decision.clone(),
                        part: part.clone(),
                        passage: *passage,
                        author: event.actor.id.clone(),
                    };
                    let on_decision = read.notes.entry(decision.clone()).or_default();
                    match text {
                        Some(digest) => on_decision.insert(key, digest.clone()),
                        None => on_decision.remove(&key),
                    };
                }
                EventBody::DecisionResolved {
                    decision,
                    option,
                    text: Some(digest),
                    ..
                } if read.reaches_a_step(decision, option) => {
                    read.notes.entry(decision.clone()).or_default().insert(
                        NoteKey {
                            decision: decision.clone(),
                            part: Part::Decision,
                            passage: None,
                            author: event.actor.id.clone(),
                        },
                        digest.clone(),
                    );
                }
                _ => {}
            }
        }
        read
    }

    /// The notes on `decision`, the one on the whole decision first.
    pub(crate) fn on(&self, decision: &DecisionId) -> Option<&BTreeMap<NoteKey, Digest>> {
        self.notes.get(decision)
    }

    /// Whether `author` left on `decision` what `notes` say, the last one on a part counting.
    pub(crate) fn holds(&self, decision: &DecisionId, notes: &[PartNote], author: &str) -> bool {
        let said: BTreeMap<NoteKey, Option<Digest>> = notes
            .iter()
            .map(|note| {
                let key = NoteKey {
                    decision: decision.clone(),
                    part: note.part.clone(),
                    passage: note.passage,
                    author: author.to_string(),
                };
                (key, kept_text(note).map(|t| Digest::of_bytes(t.as_bytes())))
            })
            .collect();
        said.iter().all(|(key, digest)| {
            self.on(decision).and_then(|kept| kept.get(key)) == digest.as_ref()
        })
    }

    /// Whether what a person writes with `option` is a note that a step answers.
    fn reaches_a_step(&self, decision: &DecisionId, option: &OptionId) -> bool {
        let Some(opened) = self.opened.get(decision) else {
            return false;
        };
        opened.kind == DecisionKind::OutsidePlan || opened.sent_back(option).is_some()
    }

    /// The step `option` of `decision` sends back to work, if any.
    pub(crate) fn sent_back(&self, decision: &DecisionId, option: &OptionId) -> Option<&NodePath> {
        self.opened.get(decision)?.sent_back(option)
    }
}

/// Resolves the numbered lines or items of `part` from `plan`, `proof_files`, and `diff_files`.
pub fn part_lines(
    part: &Part,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
) -> Result<Vec<(usize, String)>, ProtocolError> {
    part_lines_with_task_proofs(part, plan, proof_files, None, diff_files)
}

/// Resolves the numbered lines or items of `part`, enforcing exact `(TaskId, path)` ownership for
/// `Part::ProofFile` whenever `task_proof_files` is provided so cross-task path collisions and
/// mismatched `(task, path)` pairs are never conflated.
pub(crate) fn part_lines_with_task_proofs(
    part: &Part,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    task_proof_files: Option<&BTreeMap<(TaskId, String), String>>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
) -> Result<Vec<(usize, String)>, ProtocolError> {
    match part {
        Part::Change { step: task, path } => {
            let p = plan.ok_or_else(|| {
                ProtocolError::invalid("missing_plan", "this decision does not show a plan")
            })?;
            let item = p
                .steps
                .iter()
                .find(|t| &t.id == task)
                .ok_or_else(|| ProtocolError::not_found("step", task.as_str()))?;
            let file = item
                .by_file()
                .into_iter()
                .find(|file| &file.path == path)
                .ok_or_else(|| ProtocolError::not_found("change", path))?;
            Ok(file
                .lines()
                .map(|(number, line)| (number as usize, line.to_string()))
                .collect())
        }
        Part::Shape { name } => {
            let p = plan.ok_or_else(|| {
                ProtocolError::invalid("missing_plan", "this decision does not show a plan")
            })?;
            let sh = p
                .shapes
                .iter()
                .find(|s| &s.name == name)
                .ok_or_else(|| ProtocolError::not_found("shape", name))?;
            let code = sh.code.as_deref().unwrap_or("");
            Ok(split_lines(code)
                .into_iter()
                .enumerate()
                .map(|(i, s)| (i + 1, s.to_string()))
                .collect())
        }
        Part::Proof { step: task } => {
            let p = plan.ok_or_else(|| {
                ProtocolError::invalid("missing_plan", "this decision does not show a plan")
            })?;
            let item = p
                .steps
                .iter()
                .find(|t| &t.id == task)
                .ok_or_else(|| ProtocolError::not_found("step", task.as_str()))?;
            Ok(item
                .criteria
                .iter()
                .enumerate()
                .map(|(i, c)| (i + 1, serde_json::to_string(c).unwrap_or_default()))
                .collect())
        }
        Part::ProofFile { step: task, path } => {
            let content = match task_proof_files {
                Some(owned) => owned.get(&(task.clone(), path.clone())).ok_or_else(|| {
                    ProtocolError::not_found("proof_file", &format!("{task}:{path}"))
                })?,
                None => proof_files
                    .get(path)
                    .ok_or_else(|| ProtocolError::not_found("proof_file", path))?,
            };
            Ok(split_lines(content)
                .into_iter()
                .enumerate()
                .map(|(i, s)| (i + 1, s.to_string()))
                .collect())
        }
        Part::LookFirst
        | Part::Outcomes
        | Part::Risks
        | Part::Same
        | Part::LeftOut
        | Part::Unchecked => {
            let p = plan.ok_or_else(|| {
                ProtocolError::invalid("missing_plan", "this decision does not show a plan")
            })?;
            Ok(rows_of(p, part)
                .into_iter()
                .enumerate()
                .map(|(i, s)| (i + 1, s.to_string()))
                .collect())
        }
        Part::ChangedFile { path } => diff_files
            .get(path)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("changed_file", path)),
        Part::QualifiedShown { inner, .. } => {
            part_lines_with_task_proofs(inner, plan, proof_files, task_proof_files, diff_files)
        }
        _ => Ok(Vec::new()),
    }
}

/// What each row of a list of `plan` says first, which is the line a note on that row quotes.
fn rows_of<'a>(plan: &'a PlanDocument, list: &Part) -> Vec<&'a str> {
    let limits = &plan.limits;
    match list {
        Part::LookFirst => plan.look_first.iter().map(|one| &*one.what).collect(),
        Part::Outcomes => plan.outcomes.iter().map(|one| &*one.what).collect(),
        Part::Risks => plan.risks.iter().map(|one| &*one.what).collect(),
        Part::Same => limits.same.iter().map(|one| &**one).collect(),
        Part::LeftOut => limits.left_out.iter().map(|one| &*one.what).collect(),
        Part::Unchecked => limits.unchecked.iter().map(|one| &*one.what).collect(),
        _ => Vec::new(),
    }
}

/// Whether `plan` has the section `part` names. `None` when `part` is no section a plan may leave
/// out.
pub(crate) fn has_section(plan: &PlanDocument, part: &Part) -> Option<bool> {
    match part {
        Part::Picture => Some(plan.picture.is_some()),
        Part::How => Some(plan.how.is_some()),
        Part::Money => Some(plan.money.is_some()),
        Part::LookFirst | Part::Outcomes | Part::Same | Part::Unchecked => {
            Some(!rows_of(plan, part).is_empty())
        }
        _ => None,
    }
}

/// Validates that `part` references an actual artifact present in the decision
/// snapshot (even when `passage` is `None`).
pub fn validate_part_exists(
    part: &Part,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
) -> Result<(), ProtocolError> {
    validate_part_exists_in_decision(part, plan, proof_files, diff_files, None, None)
}

/// Validates that `part` references an actual artifact present in the decision
/// snapshot, including validating `Part::Finding` IDs against `finding_ids` and
/// 1-based `Part::Shown` / `Part::QualifiedShown` indices against `shown_count`.
pub fn validate_part_exists_in_decision(
    part: &Part,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
    finding_ids: Option<&[&str]>,
    shown_count: Option<usize>,
) -> Result<(), ProtocolError> {
    validate_part_exists_with_task_proofs(
        part,
        plan,
        proof_files,
        None,
        diff_files,
        finding_ids,
        shown_count,
    )
}

/// Validates `part` existence while enforcing exact `(TaskId, path)` proof-file ownership.
pub(crate) fn validate_part_exists_with_task_proofs(
    part: &Part,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    task_proof_files: Option<&BTreeMap<(TaskId, String), String>>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
    finding_ids: Option<&[&str]>,
    shown_count: Option<usize>,
) -> Result<(), ProtocolError> {
    match part {
        Part::Decision => Err(ProtocolError::invalid(
            "note_on_whole_decision",
            "write what you say about the whole decision as the text of your answer; a note is on one part of what it shows",
        )),
        Part::Plan
        | Part::Claim
        | Part::Why
        | Part::LeftOut
        | Part::Risks
        | Part::Choices
        | Part::Findings => Ok(()),
        Part::Picture
        | Part::LookFirst
        | Part::Outcomes
        | Part::How
        | Part::Money
        | Part::Same
        | Part::Unchecked => {
            let Some(doc) = plan else {
                return Err(ProtocolError::not_found("plan", "plan"));
            };
            if has_section(doc, part) == Some(true) {
                Ok(())
            } else {
                Err(ProtocolError::not_found("plan_section", &part.to_string()))
            }
        }
        Part::Finding { id } => {
            if let Some(ids) = finding_ids {
                if !ids.contains(&id.as_str()) {
                    return Err(ProtocolError::not_found("finding", id.as_str()));
                }
            }
            Ok(())
        }
        Part::Shown { index } => {
            if let Some(count) = shown_count {
                let idx = usize::try_from(*index).unwrap_or(usize::MAX);
                if *index == 0 || idx > count {
                    return Err(ProtocolError::not_found("shown", &index.to_string()));
                }
            }
            Ok(())
        }
        Part::Step { step: task } => {
            let Some(doc) = plan else {
                return Err(ProtocolError::not_found("plan", "plan"));
            };
            if doc.steps.iter().any(|t| &t.id == task) {
                Ok(())
            } else {
                Err(ProtocolError::not_found("step", task.as_str()))
            }
        }
        Part::Choice { id } => {
            let Some(doc) = plan else {
                return Err(ProtocolError::not_found("plan", "plan"));
            };
            if doc.choices.iter().any(|c| &c.id == id) {
                Ok(())
            } else {
                Err(ProtocolError::not_found("choice", id.as_str()))
            }
        }
        Part::Change { .. }
        | Part::Shape { .. }
        | Part::Proof { .. }
        | Part::ProofFile { .. }
        | Part::ChangedFile { .. } => {
            part_lines_with_task_proofs(part, plan, proof_files, task_proof_files, diff_files)
                .map(|_| ())
        }
        Part::QualifiedShown { index, inner } => {
            if let Some(count) = shown_count {
                let idx = usize::try_from(*index).unwrap_or(usize::MAX);
                if *index == 0 || idx > count {
                    return Err(ProtocolError::not_found("shown", &index.to_string()));
                }
            }
            if is_plan_part(inner) && plan.is_none() {
                return Err(ProtocolError::not_found("plan", "plan"));
            }
            validate_part_exists_with_task_proofs(
                inner,
                plan,
                proof_files,
                task_proof_files,
                diff_files,
                finding_ids,
                shown_count,
            )
        }
    }
}

/// Returns `true` when `part` (after unwrapping any `QualifiedShown`) targets a `PlanDocument`
/// or any of its sections and items. A proof file belongs to the spec.
pub(crate) fn is_plan_part(part: &Part) -> bool {
    matches!(
        unwrap_qualified_shown(part),
        Part::Plan
            | Part::Claim
            | Part::Why
            | Part::Picture
            | Part::LookFirst
            | Part::Outcomes
            | Part::How
            | Part::Money
            | Part::Step { .. }
            | Part::Change { .. }
            | Part::Shape { .. }
            | Part::Proof { .. }
            | Part::Choices
            | Part::Choice { .. }
            | Part::Risks
            | Part::Same
            | Part::LeftOut
            | Part::Unchecked
    )
}

fn unwrap_qualified_shown(mut part: &Part) -> &Part {
    while let Part::QualifiedShown { inner, .. } = part {
        part = inner;
    }
    part
}

/// Extracts the exact lines addressed by `passage` within `part`, refusing unknown
/// parts, passages on non-passage parts, passages beyond the end of the part
/// (reporting line count), or lines absent from a diff view.
pub fn extract_passage(
    part: &Part,
    passage: Option<Passage>,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
) -> Result<Vec<(usize, String)>, ProtocolError> {
    extract_passage_with_task_proofs(part, passage, plan, proof_files, None, diff_files)
}

/// Extracts exact lines addressed by `passage` while enforcing `(TaskId, path)` ownership for
/// `Part::ProofFile`.
pub(crate) fn extract_passage_with_task_proofs(
    part: &Part,
    passage: Option<Passage>,
    plan: Option<&PlanDocument>,
    proof_files: &BTreeMap<String, String>,
    task_proof_files: Option<&BTreeMap<(TaskId, String), String>>,
    diff_files: &BTreeMap<String, Vec<(usize, String)>>,
) -> Result<Vec<(usize, String)>, ProtocolError> {
    validate_part_exists_with_task_proofs(
        part,
        plan,
        proof_files,
        task_proof_files,
        diff_files,
        None,
        None,
    )?;
    let Some(pass) = passage else {
        return Ok(Vec::new());
    };
    if !part.accepts_passage() {
        return Err(ProtocolError::invalid(
            "passage_not_accepted",
            format!("part `{part}` does not take a line or item passage"),
        ));
    }

    let lines = part_lines_with_task_proofs(part, plan, proof_files, task_proof_files, diff_files)?;
    let start = usize::try_from(pass.start).unwrap_or(1);
    let end = usize::try_from(pass.end).unwrap_or(start);

    if matches!(unwrap_qualified_shown(part), Part::ChangedFile { .. }) {
        // Diff hunks carry non-contiguous original line numbers; every line in [start..=end] must exist.
        let mut selected = Vec::new();
        for target_no in start..=end {
            let Some(found) = lines.iter().find(|(n, _)| *n == target_no) else {
                return Err(ProtocolError::invalid(
                    "passage_outside_diff",
                    format!(
                        "line {target_no} is not shown in the diff for `{part}`; choose lines inside a displayed hunk"
                    ),
                ));
            };
            selected.push(found.clone());
        }
        return Ok(selected);
    }

    let total = lines.len();
    if end > total {
        return Err(ProtocolError::invalid(
            "passage_out_of_bounds",
            format!(
                "passage `{pass}` exceeds `{part}`, which holds {}",
                counted(total, "line", "lines")
            ),
        )
        .with_data(serde_json::json!({ "total_lines": total, "requested_end": end })));
    }
    Ok(lines
        .into_iter()
        .filter(|(n, _)| *n >= start && *n <= end)
        .collect())
}

/// Compares a previously quoted passage against the new round's text for the same part.
///
/// If the exact contiguous lines still appear anywhere in the new part (even shifted down
/// by N rows), returns [`PartDiffState::Stands`]. If modified, returns [`PartDiffState::Changed`].
/// If the part no longer exists, returns [`PartDiffState::Gone`].
pub fn compare_passage_across_rounds(
    old_lines: &[(usize, String)],
    new_part_lines: Option<&[(usize, String)]>,
) -> PartDiffState {
    let Some(new_lines) = new_part_lines else {
        return PartDiffState::Gone;
    };
    if old_lines.is_empty() {
        return PartDiffState::Stands;
    }
    let needle: Vec<&str> = old_lines.iter().map(|(_, s)| s.as_str()).collect();
    let haystack: Vec<&str> = new_lines.iter().map(|(_, s)| s.as_str()).collect();
    if haystack
        .windows(needle.len())
        .any(|win| win == needle.as_slice())
    {
        PartDiffState::Stands
    } else {
        PartDiffState::Changed
    }
}

/// Returns the task id that `part` is about, if any (task, change, owned shape, proof, proof file).
pub fn task_of_part(part: &Part, plan: Option<&PlanDocument>) -> Option<TaskId> {
    match part {
        Part::Step { step: task }
        | Part::Change { step: task, .. }
        | Part::Proof { step: task }
        | Part::ProofFile { step: task, .. } => Some(task.clone()),
        Part::Shape { name } => plan.and_then(|p| {
            p.shapes
                .iter()
                .find(|s| &s.name == name)
                .map(|s| s.owner.clone())
        }),
        Part::QualifiedShown { inner, .. } => task_of_part(inner, plan),
        _ => None,
    }
}

/// Resolves the canonical explicit-revision destination node for a note under a `to: X` option:
/// `ProofFile` notes route to their owning `spec_writer_node` when present (never an unrelated
/// sibling), and fall back to `option_to` when no local spec writer owns the slot (for example,
/// a forwarded `inputs.*` spec or a non-`ProofFile` note).
pub(crate) fn explicit_revision_target<'a>(
    part: &Part,
    option_to: &'a NodePath,
    spec_writer_node: Option<&'a NodePath>,
) -> &'a NodePath {
    if matches!(unwrap_qualified_shown(part), Part::ProofFile { .. }) {
        if let Some(writer) = spec_writer_node {
            return writer;
        }
    }
    option_to
}

/// Result of tracing an exported call document output (`call_path.output_name`) through
/// decision-time recorded `CallEntered` workflow `outputs` and enclosing `CallNode.inputs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExportProducerTrace {
    /// Resolved to a concrete session-bearing leaf producer (`Agent` or `Tasks`) inside `call_path`.
    InsideLeaf(NodePath),
    /// Export originates outside `call_path` (such as a forwarded ancestor `inputs.<name>`),
    /// resolves to a non-session leaf (`Command` / `Gate` / `PullRequest`), or cannot be traced.
    ExternalOrUnresolved,
}

/// Traces an exported call output (`call_path.output_name`) recursively through recorded
/// `CallEntered` workflow `outputs` (`nodes.<child>.<out>` and forwarded `inputs.<name>`)
/// and enclosing `CallNode.inputs` bindings using ONLY events up to `cutoff_seq` (the
/// decision-time prefix) down to the exact session-bearing leaf producer inside `call_path`.
/// Shared by `projection.rs` (note destination preview + derived note state) and `prompt.rs`
/// (actual carried-note delivery) so advertised routing and runtime delivery never diverge.
pub(crate) fn trace_exported_output_producer(
    blobs: &dyn yunta_store::traits::BlobStore,
    full_events: &[yunta_domain::event::Event],
    cutoff_seq: u64,
    call_path: &NodePath,
    output_name: &yunta_domain::id::OutputName,
) -> ExportProducerTrace {
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    enum TraceTarget {
        Output(NodePath, yunta_domain::id::OutputName),
        Input(NodePath, yunta_domain::id::InputName),
    }
    enum RefTarget {
        NodeOut(yunta_domain::id::NodeId, yunta_domain::id::OutputName),
        Input(yunta_domain::id::InputName),
    }
    let parse_plain_ref = |raw: &str| -> Option<RefTarget> {
        let s = raw.trim().trim_end_matches('?').trim();
        if let Some(rest) = s.strip_prefix("nodes.") {
            let (nid_s, out_s) = rest.split_once('.')?;
            let nid = yunta_domain::id::NodeId::parse(nid_s).ok()?;
            let out = yunta_domain::id::OutputName::parse(out_s).ok()?;
            return Some(RefTarget::NodeOut(nid, out));
        }
        if let Some(in_s) = s.strip_prefix("inputs.") {
            let in_name = yunta_domain::id::InputName::parse(in_s).ok()?;
            return Some(RefTarget::Input(in_name));
        }
        None
    };
    let parse_output_ref = |raw: &str| -> Option<RefTarget> {
        let s = raw.trim();
        let inner = s
            .strip_prefix("${")
            .and_then(|v| v.strip_suffix('}'))
            .unwrap_or(s);
        parse_plain_ref(inner)
    };
    // Call inputs only interpolate `${...}` template expressions; unbraced text such as
    // `nodes.writer.summary` is a literal string value and must not be treated as a reference.
    let parse_call_input_ref = |raw: &str| -> Option<RefTarget> {
        let inner = raw
            .trim()
            .strip_prefix("${")
            .and_then(|v| v.strip_suffix('}'))?;
        parse_plain_ref(inner)
    };
    let load_call_wf = |cp: &NodePath| -> Option<Workflow> {
        let wf_digest = full_events.iter().rev().find_map(|ev| {
            if ev.seq.get() > cutoff_seq {
                return None;
            }
            match &ev.body {
                yunta_domain::event::EventBody::CallEntered {
                    node,
                    workflow_digest,
                    ..
                } if node == cp => Some(workflow_digest),
                _ => None,
            }
        })?;
        let bytes = blobs.get(wf_digest).ok()?;
        let src = String::from_utf8(bytes).ok()?;
        yunta_domain::workflow::parse_workflow(&src).ok()
    };

    let mut target = TraceTarget::Output(call_path.clone(), output_name.clone());
    let mut visited: BTreeSet<TraceTarget> = BTreeSet::new();

    while visited.insert(target.clone()) {
        match target {
            TraceTarget::Output(cp, out) => {
                let Some(wf) = load_call_wf(&cp) else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                let Some((_, raw_ref)) = wf.outputs.get(&out) else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                let Some(parsed) = parse_output_ref(raw_ref) else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                match parsed {
                    RefTarget::NodeOut(nid, child_out) => {
                        let child_path = cp.join(&nid);
                        match wf.nodes.get(&nid).map(|n| &n.kind) {
                            Some(NodeKind::Call(_)) => {
                                target = TraceTarget::Output(child_path, child_out);
                            }
                            Some(NodeKind::Agent(_) | NodeKind::Tasks(_)) => {
                                return if child_path.strip_prefix(call_path).is_some() {
                                    ExportProducerTrace::InsideLeaf(child_path)
                                } else {
                                    ExportProducerTrace::ExternalOrUnresolved
                                };
                            }
                            _ => return ExportProducerTrace::ExternalOrUnresolved,
                        }
                    }
                    RefTarget::Input(in_name) => {
                        target = TraceTarget::Input(cp, in_name);
                    }
                }
            }
            TraceTarget::Input(cp, in_name) => {
                let Some(parent_cp) = cp.parent() else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                if &parent_cp != call_path && parent_cp.strip_prefix(call_path).is_none() {
                    return ExportProducerTrace::ExternalOrUnresolved;
                }
                let Some(parent_wf) = load_call_wf(&parent_cp) else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                let Some(NodeKind::Call(cnode)) = parent_wf.nodes.get(&cp.leaf()).map(|n| &n.kind)
                else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                let Some(raw_ref) = cnode.inputs.get(&in_name) else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                let Some(parsed) = parse_call_input_ref(raw_ref) else {
                    return ExportProducerTrace::ExternalOrUnresolved;
                };
                match parsed {
                    RefTarget::NodeOut(sib_nid, sib_out) => {
                        let sib_path = parent_cp.join(&sib_nid);
                        match parent_wf.nodes.get(&sib_nid).map(|n| &n.kind) {
                            Some(NodeKind::Call(_)) => {
                                target = TraceTarget::Output(sib_path, sib_out);
                            }
                            Some(NodeKind::Agent(_) | NodeKind::Tasks(_)) => {
                                return if sib_path.strip_prefix(call_path).is_some() {
                                    ExportProducerTrace::InsideLeaf(sib_path)
                                } else {
                                    ExportProducerTrace::ExternalOrUnresolved
                                };
                            }
                            _ => return ExportProducerTrace::ExternalOrUnresolved,
                        }
                    }
                    RefTarget::Input(parent_in) => {
                        target = TraceTarget::Input(parent_cp, parent_in);
                    }
                }
            }
        }
    }
    ExportProducerTrace::ExternalOrUnresolved
}

/// Computes where one note goes under a decision option (`option_to` is the step that option
/// sends back to work, `None` for one that continues), matching the four-row routing table.
pub fn route_note_for_option(
    part: &Part,
    passage: Option<Passage>,
    option_to: Option<&NodePath>,
    workflow: &Workflow,
    plan: Option<&PlanDocument>,
    spec_writer_node: Option<&NodePath>,
    unstarted_tasks: &BTreeSet<TaskId>,
) -> NoteDestination {
    let is_proof_file = matches!(unwrap_qualified_shown(part), Part::ProofFile { .. });

    if let Some(target_path) = option_to {
        // Rows 1 & 2: Explicit revision route shared with `collect_carried_notes`.
        let effective_target = explicit_revision_target(part, target_path, spec_writer_node);
        let reaches_no_agent = workflow
            .nodes
            .get(&effective_target.leaf())
            .is_some_and(|n| !n.runs_session() && !matches!(n.kind, NodeKind::Call(_)));
        return NoteDestination {
            part: part.clone(),
            passage,
            target_kind: if reaches_no_agent {
                "no_session".to_string()
            } else {
                "node".to_string()
            },
            target_name: (!reaches_no_agent).then(|| effective_target.to_string()),
            builder_cannot_edit_proof: false,
        };
    }

    // Rows 3 & 4: Option without `to`.
    if let Some(task_id) = task_of_part(part, plan) {
        if unstarted_tasks.contains(&task_id) {
            return NoteDestination {
                part: part.clone(),
                passage,
                target_kind: "task".to_string(),
                target_name: Some(task_id.to_string()),
                builder_cannot_edit_proof: is_proof_file,
            };
        }
    }

    NoteDestination {
        part: part.clone(),
        passage,
        target_kind: "no_session".to_string(),
        target_name: None,
        builder_cannot_edit_proof: false,
    }
}

/// Checks whether every note carried by `session_id` has an answer recorded in `answers`.
/// Returns the unanswered [`NoteKey`]s (empty when closing judgment may proceed).
pub fn unanswered_notes_for_session(
    carried: &[NoteKey],
    answers: &BTreeMap<NoteKey, Vec<NoteAnswerView>>,
    session_id: &SessionId,
) -> Vec<NoteKey> {
    carried
        .iter()
        .filter(|key| {
            !answers.get(*key).is_some_and(|list| {
                list.iter()
                    .any(|ans| &ans.session_id == session_id && !ans.work_not_kept)
            })
        })
        .cloned()
        .collect()
}

/// Computes derived [`NoteState`] for a note given its destination, answers, and run completion.
pub fn derive_note_state(
    destination: Option<&NoteDestination>,
    answers: &[NoteAnswerView],
    run_finished: bool,
) -> NoteState {
    if !answers.is_empty() {
        return NoteState::Carried;
    }
    let Some(dest) = destination else {
        return NoteState::Pending;
    };
    match dest.target_kind.as_str() {
        "no_session" => NoteState::ReachedNoSession,
        "task" => {
            if run_finished {
                NoteState::ReachedNoSession
            } else {
                NoteState::WaitingForTask
            }
        }
        "node" => {
            if run_finished {
                NoteState::ReachedNoSession
            } else {
                NoteState::Carried
            }
        }
        _ => NoteState::Pending,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunta_domain::plan::PlannedChange;
    use yunta_testkit::plans;

    #[test]
    fn a_note_on_the_second_piece_of_a_file_quotes_that_piece() {
        let mut plan = plans::parser();
        let piece = |what: &str, code: &str| PlannedChange {
            at: "src/parse.rs".into(),
            what: what.into(),
            code: Some(code.into()),
        };
        plan.steps[0].changes = vec![
            piece("Read the head", "head1\nhead2\n"),
            piece("Read the tail", "tail1\ntail2\n"),
        ];
        let part = Part::Change {
            step: plan.steps[0].id.clone(),
            path: "src/parse.rs".into(),
        };
        let quoted = |line: u32| {
            let at = Passage::new(line, line).unwrap();
            let none = BTreeMap::new();
            extract_passage(&part, Some(at), Some(&plan), &none, &BTreeMap::new())
        };
        assert_eq!(quoted(3).unwrap(), vec![(3, "tail1".to_string())]);
        assert!(quoted(5).unwrap_err().problem.contains("4 lines"));
    }

    #[test]
    fn extracts_lines_rejects_out_of_bounds_and_tracks_shifted_lines_across_rounds() {
        let mut plan = plans::parser();
        plan.steps[0].changes = vec![PlannedChange {
            at: "src/parse.rs".into(),
            what: "fix".into(),
            code: Some("line1\nline2\nline3\nline4\nline5\nline6\nline7\n".into()),
        }];

        let part = Part::Change {
            step: plan.steps[0].id.clone(),
            path: "src/parse.rs".into(),
        };
        let p46 = Passage::new(4, 6).unwrap();
        let extracted = extract_passage(
            &part,
            Some(p46),
            Some(&plan),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            extracted,
            vec![
                (4, "line4".to_string()),
                (5, "line5".to_string()),
                (6, "line6".to_string()),
            ]
        );

        // Out of bounds names how many lines the part holds (7).
        let err = extract_passage(
            &part,
            Some(Passage::new(5, 9).unwrap()),
            Some(&plan),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(err.problem.contains("7 lines"), "got {}", err.problem);

        // Non-passage part refuses passage.
        assert!(extract_passage(
            &Part::Plan,
            Some(Passage::new(1, 1).unwrap()),
            Some(&plan),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .is_err());

        // Shifted down by 1 row stands; modified text is changed.
        let shifted: Vec<(usize, String)> =
            split_lines("inserted\nline1\nline2\nline3\nline4\nline5\nline6\nline7\n")
                .into_iter()
                .enumerate()
                .map(|(i, s)| (i + 1, s.to_string()))
                .collect();
        assert_eq!(
            compare_passage_across_rounds(&extracted, Some(&shifted)),
            PartDiffState::Stands
        );

        let edited: Vec<(usize, String)> =
            split_lines("line1\nline2\nline3\nline4\nMODIFIED\nline6\n")
                .into_iter()
                .enumerate()
                .map(|(i, s)| (i + 1, s.to_string()))
                .collect();
        assert_eq!(
            compare_passage_across_rounds(&extracted, Some(&edited)),
            PartDiffState::Changed
        );
        assert_eq!(
            compare_passage_across_rounds(&extracted, None),
            PartDiffState::Gone
        );

        // Diff line outside displayed hunk is refused.
        let mut diffs = BTreeMap::new();
        diffs.insert(
            "src/a.rs".to_string(),
            vec![(10, "ctx".into()), (11, "add".into())],
        );
        let diff_part = Part::ChangedFile {
            path: "src/a.rs".into(),
        };
        assert!(extract_passage(
            &diff_part,
            Some(Passage::new(1, 2).unwrap()),
            None,
            &BTreeMap::new(),
            &diffs,
        )
        .is_err());
        assert_eq!(
            extract_passage(
                &diff_part,
                Some(Passage::new(10, 11).unwrap()),
                None,
                &BTreeMap::new(),
                &diffs,
            )
            .unwrap()
            .len(),
            2
        );
    }

    #[test]
    fn parse_unified_diff_lines_supports_spaces_and_c_quoted_utf8_paths() {
        let diff = concat!(
            "diff --git a/my dir/file name.rs b/my dir/file name.rs\n",
            "--- a/my dir/file name.rs\n",
            "+++ b/my dir/file name.rs\n",
            "@@ -10,1 +10,2 @@\n",
            " ctx\n",
            "+added\n",
            "diff --git \"a/src/caf\\303\\251.rs\" \"b/src/caf\\303\\251.rs\"\n",
            "--- /dev/null\n",
            "+++ \"b/src/caf\\303\\251.rs\"\n",
            "@@ -0,0 +1,1 @@\n",
            "+pub fn ok() {}\n",
        );
        let parsed = parse_unified_diff_lines(diff);
        assert_eq!(
            parsed.get("my dir/file name.rs"),
            Some(&vec![(10, "ctx".to_string()), (11, "added".to_string())])
        );
        assert_eq!(
            parsed.get("src/café.rs"),
            Some(&vec![(1, "pub fn ok() {}".to_string())])
        );
    }

    #[test]
    fn export_tracer_ignores_unbraced_literal_call_inputs() {
        use yunta_domain::event::{Actor, Event, EventBody};
        use yunta_domain::id::{OutputName, RunId, Seq, Timestamp, WorkflowName};
        use yunta_store::blobs::LocalBlobStore;
        use yunta_store::traits::BlobStore;

        let tmp = tempfile::tempdir().unwrap();
        let blobs = LocalBlobStore::open(tmp.path().join("objects")).unwrap();

        let fwd_src = r#"version: 1
description: Text passthrough call
defaults:
  on_failure: { "*": ask }
inputs:
  msg:
    type: text
outputs:
  out: inputs.msg
nodes:
  noop:
    kind: command
    run: ok
"#;
        let outer_literal_src = r#"version: 1
description: Outer call passing an unbraced literal string that resembles a node ref
defaults:
  on_failure: { "*": ask }
outputs:
  literal-out: nodes.fwd-lit.out
  ref-out: nodes.fwd-ref.out
nodes:
  writer:
    kind: agent
    prompt: "write"
    outputs:
      summary: text
  fwd-lit:
    kind: call
    after: [writer]
    workflow: fwd-wf
    inputs:
      msg: "nodes.writer.summary"
  fwd-ref:
    kind: call
    after: [writer]
    workflow: fwd-wf
    inputs:
      msg: "${nodes.writer.summary}"
"#;
        let fwd_digest = blobs.put(fwd_src.as_bytes(), 65_536).unwrap();
        let outer_digest = blobs.put(outer_literal_src.as_bytes(), 65_536).unwrap();
        let run_id = RunId::from_parts(300, 1);
        let mk_enter = |seq: u64, node: &str, wf: &str, digest: yunta_domain::id::Digest| Event {
            seq: Seq::new(seq).unwrap(),
            at: Timestamp::example(),
            run: run_id.clone(),
            actor: Actor::engine(),
            body: EventBody::CallEntered {
                node: NodePath::parse(node).unwrap(),
                visit: 1,
                workflow: WorkflowName::parse(wf).unwrap(),
                workflow_digest: digest,
                call_depth: 1,
                inputs: BTreeMap::new(),
                given_gates: BTreeMap::new(),
                workflow_pack: None,
                workflow_pack_digest: None,
                input_documents: BTreeMap::new(),
                prompt_files: BTreeMap::new(),
            },
        };
        let events = vec![
            mk_enter(1, "outer", "outer-wf", outer_digest),
            mk_enter(2, "outer/fwd-lit", "fwd-wf", fwd_digest.clone()),
            mk_enter(3, "outer/fwd-ref", "fwd-wf", fwd_digest),
        ];
        let outer_path = NodePath::parse("outer").unwrap();
        assert_eq!(
            trace_exported_output_producer(
                &blobs,
                &events,
                3,
                &outer_path,
                &OutputName::parse("literal-out").unwrap(),
            ),
            ExportProducerTrace::ExternalOrUnresolved,
            "unbraced literal call input must not invent a producer"
        );
        assert_eq!(
            trace_exported_output_producer(
                &blobs,
                &events,
                3,
                &outer_path,
                &OutputName::parse("ref-out").unwrap(),
            ),
            ExportProducerTrace::InsideLeaf(NodePath::parse("outer/writer").unwrap()),
            "interpolated call input must trace to exact leaf writer"
        );
    }
}
