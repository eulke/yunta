//! Immutable-to-volatile session contract compiler and document schema publisher.
//!
//! Compiles prompt sections in strictly immutable-to-volatile prefix order so
//! provider KV prompt caches stay warm across retries and parallel tasks:
//! 1. Stable tool catalog and applicable contract rules
//! 2. Organization required knowledge (`900..1000`)
//! 3. Repository instructions and pinned knowledge
//! 4. Shared plan / spec and expected document shapes
//! 5. Volatile per-visit limits, carried notes, route/failure reason, and `StepId`

use serde::{Deserialize, Serialize};
use yunta_domain::document::{
    DocumentKind, FindingsDocument, QuestionsDocument, RecommendationDocument, SpecDocument,
    TextDocument,
};
use yunta_domain::id::{Digest, StepId};
use yunta_domain::plan::PlanDocument;
use yunta_domain::workflow::PermissionsMode;

use crate::planning::PLANNING;
use crate::rules::{RuleId, RuleScope, RULES};
use crate::tools::{tools_for_session, SessionNodeKind, SessionToolContext, ToolSpec};

/// One numbered person note carried into a session contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedNote {
    pub number: usize,
    pub part: String,
    pub passage: Option<String>,
    pub author: String,
    pub text: String,
    pub target_digest: Digest,
}

/// Inputs used to compile a deterministic session [`Contract`].
#[derive(Debug, Clone)]
pub struct ContractInput {
    pub step: StepId,
    pub tool_ctx: SessionToolContext,
    pub org_knowledge: Vec<String>,
    pub repo_instructions: Vec<String>,
    pub shared_plan_or_spec: Vec<String>,
    pub expected_outputs: Vec<(String, DocumentKind)>,
    pub scope: Vec<String>,
    pub protected_paths: Vec<String>,
    pub judges: Vec<String>,
    pub guards: Vec<String>,
    pub criteria: Vec<String>,
    pub project_commands: Vec<String>,
    pub carried_notes: Vec<CarriedNote>,
    pub route_reason: Option<String>,
    pub handover_digest: Option<String>,
}

/// Compiled session contract ready for driver delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contract {
    pub tools: Vec<ToolSpec>,
    pub rule_ids: Vec<RuleId>,
    /// Ordered immutable-to-volatile sections concatenated for the session prompt.
    pub sections: Vec<(&'static str, String)>,
}

impl Contract {
    /// Renders the full prompt text preserving immutable-to-volatile prefix ordering.
    pub fn render_prompt(&self) -> String {
        self.sections
            .iter()
            .filter(|(_, body)| !body.is_empty())
            .map(|(heading, body)| format!("## {heading}\n\n{body}"))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Returns the applicable [`RuleId`]s and sentences for `ctx`.
pub fn rules_for_session(ctx: &SessionToolContext) -> Vec<&'static crate::rules::RuleRow> {
    let writes =
        ctx.permissions == PermissionsMode::Edit || ctx.node_kind == SessionNodeKind::Tasks;
    let is_reviewer =
        ctx.node_kind == SessionNodeKind::Agent && ctx.permissions == PermissionsMode::Read;
    RULES
        .iter()
        .filter(|row| match row.scope {
            RuleScope::All => true,
            RuleScope::Writers => writes,
            RuleScope::Planners => ctx.is_planner || ctx.plan_self,
            RuleScope::SpecWriters => ctx.is_spec_writer,
            RuleScope::Reviewers => is_reviewer,
            RuleScope::Recommenders => ctx.is_recommender,
            RuleScope::CarryingNotes => ctx.carries_notes,
        })
        .collect()
}

/// Publishes the example JSON shape for a [`DocumentKind`].
pub fn document_shape_example(kind: DocumentKind) -> serde_json::Value {
    match kind {
        DocumentKind::Tasks => serde_json::to_value(PlanDocument::example()).unwrap_or_default(),
        DocumentKind::Spec => serde_json::to_value(SpecDocument::example()).unwrap_or_default(),
        DocumentKind::Findings => {
            serde_json::to_value(FindingsDocument::example()).unwrap_or_default()
        }
        DocumentKind::Questions => {
            serde_json::to_value(QuestionsDocument::example()).unwrap_or_default()
        }
        DocumentKind::Recommendation => {
            serde_json::to_value(RecommendationDocument::example()).unwrap_or_default()
        }
        DocumentKind::Text => serde_json::to_value(TextDocument::example()).unwrap_or_default(),
    }
}

/// A document as JSON with each of its fields on a line of its own, and each item of a list of
/// objects: a list of forty numbers takes one line and not forty.
fn line_by_field(document: &serde_json::Value) -> String {
    use serde_json::Value;
    let Value::Object(fields) = document else {
        return document.to_string();
    };
    let fields = fields.iter().map(|(name, value)| {
        let value = match value {
            Value::Array(items) if items.iter().any(Value::is_object) => {
                let items = items.iter().map(|item| format!("    {item}"));
                format!("[\n{}\n  ]", items.collect::<Vec<_>>().join(",\n"))
            }
            value => value.to_string(),
        };
        format!("  \"{name}\": {value}")
    });
    format!("{{\n{}\n}}", fields.collect::<Vec<_>>().join(",\n"))
}

/// Builds a [`Contract`] in strict immutable-to-volatile prefix order.
pub fn build_contract(input: &ContractInput) -> Contract {
    let tools = tools_for_session(&input.tool_ctx);
    let applicable_rules = rules_for_session(&input.tool_ctx);
    let rule_ids: Vec<RuleId> = applicable_rules.iter().map(|r| r.id).collect();

    let mut sections: Vec<(&'static str, String)> = Vec::new();

    // 1. Stable tool catalog & contract rules.
    let mut stable = String::new();
    stable.push_str("Available `yunta` tools:\n");
    for t in &tools {
        stable.push_str(&format!("- `{}`: {}\n", t.name, t.description));
    }
    stable.push_str("\nContract rules:\n");
    for row in &applicable_rules {
        stable.push_str(&format!("- [{}] {}\n", row.id.as_str(), row.sentence));
    }
    sections.push(("Contract and tools", stable));

    // 2. Organization required knowledge.
    if !input.org_knowledge.is_empty() {
        sections.push(("Organization standards", input.org_knowledge.join("\n\n")));
    }

    // 3. Repository instructions and pinned knowledge.
    if !input.repo_instructions.is_empty() {
        sections.push(("Repository context", input.repo_instructions.join("\n\n")));
    }

    // 4. Shared plan / spec and document shapes.
    let mut shared = input.shared_plan_or_spec.join("\n\n");
    if !input.expected_outputs.is_empty() {
        if !shared.is_empty() {
            shared.push_str("\n\n");
        }
        for (name, kind) in &input.expected_outputs {
            shared.push_str(&format!(
                "Expected output `{name}` shape:\n```json\n{}\n```\n",
                line_by_field(&document_shape_example(*kind)),
            ));
            if *kind == DocumentKind::Tasks {
                shared.push_str(&format!("\n{PLANNING}"));
            }
        }
    }
    if !shared.is_empty() {
        sections.push(("Shared plan and schemas", shared));
    }

    // 5. Volatile per-visit / per-task limits, notes, failure reason, handover, and StepId.
    let mut volatile = format!("Step: `{}`\n", input.step);
    if !input.scope.is_empty() {
        volatile.push_str(&format!("Writable scope: {}\n", input.scope.join(", ")));
    }
    if !input.protected_paths.is_empty() {
        volatile.push_str(&format!(
            "Protected paths (read-only): {}\n",
            input.protected_paths.join(", ")
        ));
    }
    if !input.judges.is_empty() {
        volatile.push_str(&format!("Project judges: {}\n", input.judges.join(", ")));
    }
    if !input.guards.is_empty() {
        volatile.push_str(&format!("Project guards: {}\n", input.guards.join(", ")));
    }
    if !input.criteria.is_empty() {
        volatile.push_str(&format!("Criteria:\n- {}\n", input.criteria.join("\n- ")));
    }
    if !input.project_commands.is_empty() {
        volatile.push_str(&format!(
            "Project commands: {}\n",
            input.project_commands.join(", ")
        ));
    }
    if !input.carried_notes.is_empty() {
        volatile.push_str("\nCarried person notes (answer each via `answer_note`):\n");
        for note in &input.carried_notes {
            let loc = match &note.passage {
                Some(p) => format!("{p}@{}", note.part),
                None => note.part.clone(),
            };
            volatile.push_str(&format!(
                "{}. [{loc}] (by {}, target {}): {}\n",
                note.number, note.author, note.target_digest, note.text
            ));
        }
    }
    if let Some(reason) = &input.route_reason {
        volatile.push_str(&format!("\nRoute reason: {reason}\n"));
    }
    if let Some(digest) = &input.handover_digest {
        volatile.push_str(&format!("\nHandover digest:\n{digest}\n"));
    }
    sections.push(("Visit contract", volatile));

    Contract {
        tools,
        rule_ids,
        sections,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::refusal;
    use crate::tools::{authorize_tool, RunTool};

    #[test]
    fn every_rule_in_table_appears_in_matching_built_contract_and_produces_refusal() {
        let all_contexts = [
            SessionToolContext {
                node_kind: SessionNodeKind::Agent,
                permissions: PermissionsMode::Read,
                has_outputs: true,
                plan_self: false,
                has_criteria: true,
                carries_notes: true,
                has_on_demand_knowledge: true,
                is_planner: true,
                is_spec_writer: true,
                is_recommender: true,
            },
            SessionToolContext {
                node_kind: SessionNodeKind::Tasks,
                permissions: PermissionsMode::Edit,
                has_outputs: false,
                plan_self: true,
                has_criteria: true,
                carries_notes: false,
                has_on_demand_knowledge: false,
                is_planner: false,
                is_spec_writer: false,
                is_recommender: false,
            },
        ];

        for row in RULES {
            let mut matched = false;
            for ctx in &all_contexts {
                let contract = build_contract(&ContractInput {
                    step: StepId::example(),
                    tool_ctx: ctx.clone(),
                    org_knowledge: vec!["Org rule".to_string()],
                    repo_instructions: vec!["Repo rule".to_string()],
                    shared_plan_or_spec: vec![],
                    expected_outputs: vec![("tasks".to_string(), DocumentKind::Tasks)],
                    scope: vec!["src/**".to_string()],
                    protected_paths: vec![".git/**".to_string()],
                    judges: vec!["clippy.toml".to_string()],
                    guards: vec!["test".to_string()],
                    criteria: vec!["cargo test".to_string()],
                    project_commands: vec!["test".to_string()],
                    carried_notes: vec![],
                    route_reason: None,
                    handover_digest: None,
                });
                if contract.rule_ids.contains(&row.id) {
                    let rendered = contract.render_prompt();
                    assert!(
                        rendered.contains(row.sentence),
                        "rule {} missing sentence in rendered contract",
                        row.id.as_str()
                    );
                    matched = true;
                }
            }
            assert!(
                matched,
                "rule {} never appeared in any session contract",
                row.id.as_str()
            );
            let ref_obj = refusal(row.id, None);
            assert_eq!(ref_obj.rule, row.id);
            assert!(!ref_obj.why.is_empty());
            assert!(!ref_obj.remedy.is_empty());
        }
    }

    #[test]
    fn offered_tools_match_authorization_and_omit_unusable_tools() {
        let no_notes_writer = SessionToolContext {
            node_kind: SessionNodeKind::Tasks,
            permissions: PermissionsMode::Edit,
            has_outputs: false,
            plan_self: false,
            has_criteria: true,
            carries_notes: false,
            has_on_demand_knowledge: false,
            is_planner: false,
            is_spec_writer: false,
            is_recommender: false,
        };
        let offered = tools_for_session(&no_notes_writer);
        for spec in &offered {
            assert!(authorize_tool(&no_notes_writer, spec.tool).is_ok());
        }
        // `answer_note`, `post_finding`, `submit`, and `search_knowledge` must NOT be offered.
        assert!(authorize_tool(&no_notes_writer, RunTool::AnswerNote).is_err());
        assert!(authorize_tool(&no_notes_writer, RunTool::PostFinding).is_err());
        assert!(authorize_tool(&no_notes_writer, RunTool::Submit).is_err());
        assert!(authorize_tool(&no_notes_writer, RunTool::SearchKnowledge).is_err());
    }
}
