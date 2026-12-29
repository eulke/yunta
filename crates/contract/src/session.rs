//! What a session is told before it works: its tools, the rules it is refused by, and the shape of
//! each document it hands in.
//!
//! An agent learns a rule here or by breaking it, and each one it breaks costs a turn. So whatever
//! the engine refuses for is in [`RULES`], with the sentence an agent reads, and the shape of a
//! document is an example the engine takes.
//!
//! None of it changes between two visits to a step: it is the system prompt of the session, which
//! a CLI keeps in front of the conversation and a provider reads from its cache. What changes, such
//! as the request, the notes and the limits of a visit, is the prompt the engine writes for it.

use std::collections::BTreeMap;

use yunta_domain::document::{
    DocumentKind, FindingsDocument, QuestionsDocument, RecommendationDocument, SpecDocument,
};
use yunta_domain::id::OutputName;
use yunta_domain::plan::PlanDocument;
use yunta_domain::workflow::{OutputType, PermissionsMode};

use crate::planning::PLANNING;
use crate::rules::{RuleRow, RuleScope, RULES};
use crate::tools::{tools_for_session, SessionNodeKind, SessionToolContext};

/// The contract of a session that hands in `outputs`.
#[must_use]
pub fn contract(of: &SessionToolContext, outputs: &BTreeMap<OutputName, OutputType>) -> String {
    let mut told = String::from(
        "You are operating inside a confined Yunta workflow session. Follow this contract, \
         use the `yunta` MCP tools to submit structured outputs, check criteria, or answer notes, \
         and change no file that your visit does not let you change.\n\nOffered Yunta tools:\n",
    );
    for tool in tools_for_session(of) {
        told.push_str(&format!("- `{}`: {}\n", tool.name, tool.description));
    }
    told.push_str("\nRules, each with the name a refusal gives it:\n");
    for rule in rules_for_session(of) {
        told.push_str(&format!("- `{}`: {}\n", rule.id.as_str(), rule.sentence));
    }
    let mut documents: BTreeMap<&str, DocumentKind> = BTreeMap::new();
    for (name, output) in outputs {
        if let OutputType::Document(kind) = output {
            documents.insert(name.as_str(), *kind);
        }
    }
    // It declares no output: the plan it builds is its own.
    if of.plan_self {
        documents.insert("tasks", DocumentKind::Tasks);
    }
    for (name, kind) in documents {
        let Some(example) = example(kind) else {
            continue;
        };
        let example = line_by_field(&example);
        told.push_str(&format!(
            "\nThe `value` of `submit` for `{name}` has the shape of this example:\n```json\n{example}\n```\n"
        ));
        if kind == DocumentKind::Tasks {
            told.push_str(&format!("\n{PLANNING}"));
        }
    }
    told
}

/// The rules that a session can break.
fn rules_for_session(of: &SessionToolContext) -> impl Iterator<Item = &'static RuleRow> + '_ {
    let writes = of.permissions == PermissionsMode::Edit || of.node_kind == SessionNodeKind::Tasks;
    let reviews = of.node_kind == SessionNodeKind::Agent && of.permissions == PermissionsMode::Read;
    RULES.iter().filter(move |rule| match rule.scope {
        RuleScope::All => true,
        RuleScope::Writers => writes,
        RuleScope::Planners => of.is_planner || of.plan_self,
        RuleScope::PlannersOfTheirOwn => of.plan_self,
        RuleScope::PlannersForOneAgent => of.plans_for_one_agent,
        RuleScope::SpecWriters => of.is_spec_writer,
        RuleScope::Reviewers => reviews,
        RuleScope::Recommenders => of.is_recommender,
        RuleScope::CarryingNotes => of.carries_notes,
        RuleScope::AnsweringForTests => of.owes_tests,
    })
}

/// A document of `kind` the engine takes. A text has no shape to show.
fn example(kind: DocumentKind) -> Option<serde_json::Value> {
    let example = match kind {
        DocumentKind::Tasks => serde_json::to_value(PlanDocument::example()),
        DocumentKind::Spec => serde_json::to_value(SpecDocument::example()),
        DocumentKind::Findings => serde_json::to_value(FindingsDocument::example()),
        DocumentKind::Questions => serde_json::to_value(QuestionsDocument::example()),
        DocumentKind::Recommendation => serde_json::to_value(RecommendationDocument::example()),
        DocumentKind::Text => return None,
    };
    example.ok()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::refusal;
    use crate::tools::{authorize_tool, RunTool};

    /// A session that only reads, hands in nothing and owes nothing.
    const READER: SessionToolContext = SessionToolContext {
        node_kind: SessionNodeKind::Agent,
        permissions: PermissionsMode::Read,
        has_outputs: false,
        plan_self: false,
        has_criteria: false,
        carries_notes: false,
        owes_tests: false,
        has_on_demand_knowledge: false,
        is_planner: false,
        plans_for_one_agent: false,
        is_spec_writer: false,
        is_recommender: false,
    };

    fn documents(named: &[(&str, DocumentKind)]) -> BTreeMap<OutputName, OutputType> {
        let named = named.iter();
        named
            .map(|(name, kind)| {
                let name = OutputName::parse(name).unwrap();
                (name, OutputType::Document(*kind))
            })
            .collect()
    }

    /// The first example of `told`, as an agent reads it.
    fn shown(told: &str) -> serde_json::Value {
        let example = told.split("```json\n").nth(1).unwrap();
        serde_json::from_str(example.split("\n```").next().unwrap()).unwrap()
    }

    #[test]
    fn every_rule_a_session_is_refused_by_is_one_it_was_told() {
        let sessions = [
            SessionToolContext {
                has_outputs: true,
                carries_notes: true,
                owes_tests: true,
                is_planner: true,
                plans_for_one_agent: true,
                is_spec_writer: true,
                is_recommender: true,
                ..READER
            },
            SessionToolContext {
                node_kind: SessionNodeKind::Tasks,
                permissions: PermissionsMode::Edit,
                plan_self: true,
                has_criteria: true,
                ..READER
            },
        ];
        let told = sessions.map(|session| contract(&session, &BTreeMap::new()));
        for rule in RULES {
            let line = format!("- `{}`: {}\n", rule.id.as_str(), rule.sentence);
            assert!(told.iter().any(|told| told.contains(&line)), "{line}");
            let refused = refusal(rule.id, None);
            assert_eq!(refused.rule, rule.id);
            assert!(!refused.why.is_empty() && !refused.remedy.is_empty());
        }
    }

    #[test]
    fn whoever_hands_in_a_document_sees_one_the_engine_takes() {
        let plan = contract(&READER, &documents(&[("plan", DocumentKind::Tasks)]));
        assert!(
            plan.contains("The `value` of `submit` for `plan` has"),
            "{plan}"
        );
        let read = serde_json::from_value::<PlanDocument>(shown(&plan));
        assert_eq!(read.unwrap(), PlanDocument::example());
        assert!(plan.contains(PLANNING));

        let findings = contract(&READER, &documents(&[("found", DocumentKind::Findings)]));
        let read = serde_json::from_value::<FindingsDocument>(shown(&findings));
        assert_eq!(read.unwrap(), FindingsDocument::example());
        assert!(!findings.contains(PLANNING));

        let words = contract(&READER, &documents(&[("words", DocumentKind::Text)]));
        assert_eq!(words, contract(&READER, &BTreeMap::new()));
    }

    #[test]
    fn whoever_builds_a_plan_of_its_own_sees_how_to_write_one() {
        let builder = SessionToolContext {
            node_kind: SessionNodeKind::Tasks,
            permissions: PermissionsMode::Edit,
            plan_self: true,
            ..READER
        };
        let told = contract(&builder, &BTreeMap::new());
        assert!(
            told.contains("The `value` of `submit` for `tasks` has"),
            "{told}"
        );
        assert!(told.contains(PLANNING));
    }

    #[test]
    fn offered_tools_match_authorization_and_omit_unusable_tools() {
        let no_notes_writer = SessionToolContext {
            node_kind: SessionNodeKind::Tasks,
            permissions: PermissionsMode::Edit,
            has_criteria: true,
            ..READER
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
