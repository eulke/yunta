//! `schemars`-derived JSON Schema definitions and descriptions for the run tools of a session.

use std::sync::Arc;

use rmcp::model::{JsonObject, Tool};
use schemars::{schema_for, JsonSchema};
use serde::Deserialize;
use serde_json::{json, Value};
use yunta_contract::tools::RunTool;
use yunta_domain::document::{FindingLocation, FindingSeverity, QuestionsDocument, TaskCriterion};
use yunta_domain::id::FindingId;

/// Task context lookup.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskToolParams {
    /// Request the assigned contract again if the initial prompt is unavailable.
    #[serde(default)]
    pub include_contract: bool,
}

/// Parameters for `check`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckToolParams {
    /// Optional single criterion identifier to run instead of all task criteria.
    #[serde(default)]
    pub criterion: Option<String>,
}

/// Parameters for `submit`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitToolParams {
    /// Declared output name on this node (or `tasks` when `plan: self`).
    pub output: String,
    /// The document, in the shape your contract shows for this output, or the plain value.
    /// Omit this field only when the last reply for `output` includes `running`.
    #[serde(default)]
    pub value: Option<Value>,
}

/// Parameters for `patch_submission`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchSubmissionToolParams {
    /// Required for the first edit of a completed visit, as printed in the prompt.
    #[serde(default)]
    pub base_digest: Option<String>,
    /// Optional output name; defaults to the last submitted output.
    #[serde(default)]
    pub output: Option<String>,
    /// Where in the previous submission, as a JSON Pointer: `/steps/0/criteria/0`. One that ends in
    /// `-`, as `/steps/0/criteria/-`, adds at the end of the list.
    #[serde(default)]
    pub path: Option<String>,
    /// Id of the step of a plan to replace.
    #[serde(default)]
    pub step_id: Option<String>,
    /// What goes there. `null` takes out the field, the item or the step.
    pub value: Value,
}

/// Parameters for `go_outside_plan`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoOutsidePlanToolParams {
    /// The files, by their names from the root of the repository. Name all of them in one call. A
    /// name that ends in `/` is a folder with everything in it.
    pub files: Vec<OutsideFileParam>,
    /// Why the work needs them, in a sentence a person reads.
    pub why: String,
}

/// One file of `go_outside_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OutsideFileParam {
    Path(String),
    Test(ExistingTestParam),
}

/// A test that was there before the run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExistingTestParam {
    pub path: String,
    /// What the test checked, in a sentence. Needed for a test that was there before the run.
    #[serde(default)]
    pub expected: Option<String>,
    /// What it checks once you change it. Leave it out only when you remove the test.
    #[serde(default)]
    pub expects: Option<String>,
}

/// Parameters for `contest`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContestToolParams {
    /// Criterion text or identifier being contested.
    pub criterion: String,
    /// Evidence explaining why the criterion is unreachable or incorrect.
    pub reason: String,
    /// Optional replacement criterion command.
    #[serde(default)]
    pub proposed_criterion: Option<String>,
}

/// Parameters for `request_reopen`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestReopenToolParams {
    /// Gate identifier to reopen.
    pub gate: String,
    /// Proposed option id at that gate.
    pub to: String,
    /// Why reopening the gate is required.
    pub reason: String,
}

/// Parameters for `post_finding`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PostFindingToolParams {
    /// Optional stable finding id.
    #[serde(default)]
    pub id: Option<FindingId>,
    pub title: String,
    pub detail: String,
    pub severity: FindingSeverity,
    pub location: FindingLocation,
    /// Optional criterion that must fail on the current commit.
    #[serde(default)]
    pub proposed_criterion: Option<TaskCriterion>,
}

/// Parameters for `update_finding`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateFindingToolParams {
    pub id: String,
    pub detail: String,
}

/// Parameters for `withdraw_finding`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WithdrawFindingToolParams {
    pub id: String,
    pub reason: String,
}

/// Parameters for `findings`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindingsToolParams {
    /// Include withdrawn and settled findings when true.
    #[serde(default)]
    pub include_closed: Option<bool>,
}

/// Parameters for `answer_finding`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerFindingToolParams {
    pub id: String,
    pub answer: String,
}

/// 1-based note index or note key accepted by `answer_note`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum NoteReferenceParam {
    Index(u64),
    Key(String),
}

/// Parameters for `answer_note`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerNoteToolParams {
    /// 1-based note index from your session contract or note key.
    pub note: NoteReferenceParam,
    /// Whether you adopted the note (defaults to true).
    #[serde(default)]
    pub followed: Option<bool>,
    /// What you changed or why you did not adopt the note.
    pub answer: String,
}

/// What is wrong with a test that did not have to change.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum TestFindingParam {
    /// The id of a finding you already posted about it.
    Posted(FindingId),
    New(NewTestFinding),
}

/// A finding about a test, posted with the answer. The test is where it points.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewTestFinding {
    pub title: String,
    pub detail: String,
    pub severity: FindingSeverity,
    #[serde(default)]
    pub line: Option<u32>,
    /// Optional criterion that must fail on the current commit.
    #[serde(default)]
    pub proposed_criterion: Option<TaskCriterion>,
}

/// Parameters for `answer_test`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerTestToolParams {
    /// The test, by its path in the list of your visit.
    pub path: String,
    /// Whether the plan asks for this change, so the test had to change with it.
    pub agrees: bool,
    /// Why, in one sentence a person reads.
    pub says: String,
    /// What is wrong, when you do not agree. Leave it out when you do.
    #[serde(default)]
    pub finding: Option<TestFindingParam>,
}

/// Parameters for `read`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadToolParams {
    /// `sha256:...` object digest.
    pub digest: String,
    #[serde(default)]
    pub start_line: Option<u64>,
    #[serde(default)]
    pub max_lines: Option<u64>,
    #[serde(default)]
    pub grep: Option<String>,
}

/// Parameters for `search_knowledge`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchKnowledgeToolParams {
    pub query: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub limit: Option<u64>,
}

/// Parameters for `read_knowledge`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadKnowledgeToolParams {
    pub source_id: String,
    pub path: String,
    #[serde(default)]
    pub start_line: Option<u64>,
    #[serde(default)]
    pub max_lines: Option<u64>,
}

pub(crate) fn schema_object<T: JsonSchema>() -> JsonObject {
    match serde_json::to_value(schema_for!(T)) {
        Ok(Value::Object(mut obj)) => {
            obj.entry("type".to_string())
                .or_insert_with(|| Value::String("object".to_string()));
            obj.entry("properties".to_string())
                .or_insert_with(|| json!({}));
            obj
        }
        _ => {
            let mut fallback = JsonObject::new();
            fallback.insert("type".to_string(), Value::String("object".to_string()));
            fallback.insert("properties".to_string(), json!({}));
            fallback
        }
    }
}

/// Returns `(description, inputSchema)` for `tool` advertised via MCP `tools/list`.
pub fn tool_descriptor(tool: RunTool) -> (&'static str, Value) {
    let (desc, schema) = tool_descriptor_object(tool);
    (desc, Value::Object(schema))
}

/// Builds a typed `rmcp` [`Tool`] descriptor backed by `schemars` for `tool`.
pub fn rmcp_tool(tool: RunTool) -> Tool {
    let (desc, schema) = tool_descriptor_object(tool);
    Tool::new(tool.as_str(), desc, Arc::new(schema))
}

fn tool_descriptor_object(tool: RunTool) -> (&'static str, JsonObject) {
    match tool {
        RunTool::Task => (
            "Read proof files, contestable criteria and notes. Set include_contract to repeat the assigned task from the prompt.",
            schema_object::<TaskToolParams>(),
        ),
        RunTool::Check => (
            "Run closing checks now. If the reply says `incomplete`, check one `criterion` or end the turn for full judgment.",
            schema_object::<CheckToolParams>(),
        ),
        RunTool::Submit => (
            "Submit a typed output. If the reply includes `running`, call `submit` again with only the same `output`.",
            schema_object::<SubmitToolParams>(),
        ),
        RunTool::PatchSubmission => (
            "Edit one field or step of the last submission. If the reply includes `running`, call `submit` with only the same `output`.",
            schema_object::<PatchSubmissionToolParams>(),
        ),
        RunTool::Ask => (
            "Ask a person structured questions; parks the session until resolved and returns `{ waiting: <decision_id> }`.",
            schema_object::<QuestionsDocument>(),
        ),
        RunTool::GoOutsidePlan => (
            "Take files that your plan does not name, and say why. For a test that was there before the run, say what it expected and what it expects now.",
            schema_object::<GoOutsidePlanToolParams>(),
        ),
        RunTool::Contest => (
            "Contest an unreachable criterion or declare a necessary deviation from the plan.",
            schema_object::<ContestToolParams>(),
        ),
        RunTool::RequestReopen => (
            "Request reopening a standing workflow gate when the work exceeds the current option's fit.",
            schema_object::<RequestReopenToolParams>(),
        ),
        RunTool::PostFinding => (
            "Post a review finding with severity, tagged location (`tree` or `document`), and optional proposed criterion.",
            schema_object::<PostFindingToolParams>(),
        ),
        RunTool::UpdateFinding => (
            "Update detail on an open finding previously posted in this run.",
            schema_object::<UpdateFindingToolParams>(),
        ),
        RunTool::WithdrawFinding => (
            "Withdraw an open finding previously posted in this run with a reason.",
            schema_object::<WithdrawFindingToolParams>(),
        ),
        RunTool::Findings => (
            "List open (or all) review findings currently recorded on this run.",
            schema_object::<FindingsToolParams>(),
        ),
        RunTool::AnswerFinding => (
            "Record what you changed for an open review finding or why it does not apply.",
            schema_object::<AnswerFindingToolParams>(),
        ),
        RunTool::AnswerNote => (
            "Answer a numbered person note carried by this session before closing.",
            schema_object::<AnswerNoteToolParams>(),
        ),
        RunTool::AnswerTest => (
            "Say of a test from before the run whether it had to change. When it did not, give the finding too: a new one, or the id of one you posted about it.",
            schema_object::<AnswerTestToolParams>(),
        ),
        RunTool::Read => (
            "Read a stored object or command output by sha256 digest with bounded 1-based line slicing.",
            schema_object::<ReadToolParams>(),
        ),
        RunTool::SearchKnowledge => (
            "Search authorized on-demand knowledge sources for this project and actor.",
            schema_object::<SearchKnowledgeToolParams>(),
        ),
        RunTool::ReadKnowledge => (
            "Read 1-based line ranges of a document from an authorized knowledge source.",
            schema_object::<ReadKnowledgeToolParams>(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_run_tool_has_typed_object_schema() {
        let all = [
            RunTool::Task,
            RunTool::Check,
            RunTool::Submit,
            RunTool::PatchSubmission,
            RunTool::Ask,
            RunTool::GoOutsidePlan,
            RunTool::Contest,
            RunTool::RequestReopen,
            RunTool::PostFinding,
            RunTool::UpdateFinding,
            RunTool::WithdrawFinding,
            RunTool::Findings,
            RunTool::AnswerFinding,
            RunTool::AnswerNote,
            RunTool::Read,
            RunTool::SearchKnowledge,
            RunTool::ReadKnowledge,
        ];
        for tool in all {
            let (desc, schema) = tool_descriptor(tool);
            assert!(
                !desc.is_empty(),
                "tool {} missing description",
                tool.as_str()
            );
            assert_eq!(
                schema.get("type").and_then(Value::as_str),
                Some("object"),
                "tool {} schema must be object",
                tool.as_str()
            );
            assert!(
                schema
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some(),
                "tool {} schema must declare properties",
                tool.as_str()
            );
            assert_eq!(
                schema.get("additionalProperties").and_then(Value::as_bool),
                Some(false),
                "tool {} schema must disallow unknown fields",
                tool.as_str()
            );
        }
    }

    #[test]
    fn a_submit_poll_requires_only_the_output_name() {
        let (_, schema) = tool_descriptor(RunTool::Submit);
        assert_eq!(schema["required"], json!(["output"]));
        assert!(schema["properties"].get("value").is_some());
    }

    #[test]
    fn post_finding_and_ask_schemas_match_domain_deserializers() {
        let (_, ask_schema) = tool_descriptor(RunTool::Ask);
        let ask_json = serde_json::to_string(&ask_schema).unwrap();
        assert!(
            ask_json.contains("QuestionItem"),
            "ask schema must derive directly from QuestionsDocument: {ask_json}"
        );
        let ask_payload = json!({
            "questions": [{
                "id": "q1",
                "text": "Proceed?",
                "type": "choice",
                "values": ["yes", "no"],
                "required": true
            }]
        });
        let doc: QuestionsDocument =
            serde_json::from_value(ask_payload).expect("ask payload matches QuestionsDocument");
        assert_eq!(doc.questions.len(), 1);

        let (_, finding_schema) = tool_descriptor(RunTool::PostFinding);
        let finding_json = serde_json::to_string(&finding_schema).unwrap();
        assert!(
            finding_json.contains("FindingLocation") && finding_json.contains("Part"),
            "post_finding schema must expose structured FindingLocation/Part: {finding_json}"
        );
        let doc_finding = json!({
            "title": "Plan gap",
            "detail": "Missing step",
            "severity": "major",
            "location": {
                "kind": "document",
                "read": "plan",
                "part": { "kind": "plan" },
                "passage": { "start": 1, "end": 2 }
            }
        });
        let parsed: PostFindingToolParams =
            serde_json::from_value(doc_finding.clone()).expect("schema struct accepts doc finding");
        assert!(matches!(parsed.location, FindingLocation::Document { .. }));
        let mut with_id = doc_finding;
        with_id
            .as_object_mut()
            .unwrap()
            .insert("id".to_string(), json!(FindingId::example().as_str()));
        let item: yunta_domain::document::FindingItem =
            serde_json::from_value(with_id).expect("runtime FindingItem accepts doc finding");
        assert_eq!(item.title, "Plan gap");
    }
}
