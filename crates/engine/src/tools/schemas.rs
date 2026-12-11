//! Typed JSON Schema definitions and descriptions for all 17 Yunta session run tools.

use serde_json::{json, Value};
use yunta_contract::tools::RunTool;

/// Returns `(description, inputSchema)` for `tool` advertised via MCP `tools/list`.
pub fn tool_descriptor(tool: RunTool) -> (&'static str, Value) {
    match tool {
        RunTool::Task => (
            "Read the current task contract: scope, criteria, planned changes, spec proofs, and carried person notes.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        RunTool::Check => (
            "Run closing judgment now (tree audit, scope, silencers, criteria, and guards) and return distilled verdicts.",
            json!({
                "type": "object",
                "properties": {
                    "criterion": {
                        "type": "string",
                        "description": "Optional single criterion identifier to run instead of all task criteria."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::Submit => (
            "Submit a typed node output or document (`tasks`, `spec`, `findings`, `questions`, `recommendation`, `text`, or scalar).",
            json!({
                "type": "object",
                "required": ["output", "value"],
                "properties": {
                    "output": {
                        "type": "string",
                        "description": "Declared output name on this node (or `tasks` when `plan: self`)."
                    },
                    "value": {
                        "description": "Typed JSON document or scalar value matching the declared output schema."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::PatchSubmission => (
            "Patch a single rejected field, task, or JSON Pointer path on the previous `submit` payload and re-validate.",
            json!({
                "type": "object",
                "required": ["value"],
                "properties": {
                    "output": {
                        "type": "string",
                        "description": "Optional output name; defaults to the last submitted output."
                    },
                    "path": {
                        "type": "string",
                        "description": "JSON Pointer path inside the previous submission (for example `/tasks/0/criteria/0`)."
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Task id inside a `tasks` submission to replace or update."
                    },
                    "value": {
                        "description": "Replacement JSON value for the targeted field or task."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::Ask => (
            "Ask a person structured questions; parks the session until resolved and returns `{ waiting: <decision_id> }`.",
            json!({
                "type": "object",
                "required": ["questions"],
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "required": ["id", "text", "type"],
                            "properties": {
                                "id": { "type": "string" },
                                "text": { "type": "string" },
                                "type": { "type": "string", "enum": ["text", "choice", "bool"] },
                                "values": { "type": "array", "items": { "type": "string" } },
                                "required": { "type": "boolean" },
                                "assumes": { "type": "string" }
                            }
                        }
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::RequestScope => (
            "Request permission to edit paths outside your declared writable scope.",
            json!({
                "type": "object",
                "required": ["paths", "reason"],
                "properties": {
                    "paths": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" },
                        "description": "Relative repository paths or globs needed for this change."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Why edits to these paths are necessary."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::Contest => (
            "Contest an unreachable criterion or declare a necessary deviation from the plan.",
            json!({
                "type": "object",
                "required": ["criterion", "reason"],
                "properties": {
                    "criterion": {
                        "type": "string",
                        "description": "Criterion text or identifier being contested."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Evidence explaining why the criterion is unreachable or incorrect."
                    },
                    "proposed_criterion": {
                        "type": "string",
                        "description": "Optional replacement criterion command."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::RequestReopen => (
            "Request reopening a standing workflow gate when the work exceeds the current option's fit.",
            json!({
                "type": "object",
                "required": ["gate", "to", "reason"],
                "properties": {
                    "gate": { "type": "string", "description": "Gate identifier to reopen." },
                    "to": { "type": "string", "description": "Proposed option id at that gate." },
                    "reason": { "type": "string", "description": "Why reopening the gate is required." }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::PostFinding => (
            "Post a review finding with severity, tagged location (`tree` or `document`), and optional proposed criterion.",
            json!({
                "type": "object",
                "required": ["title", "detail", "severity", "location"],
                "properties": {
                    "id": { "type": "string", "description": "Optional stable finding id." },
                    "title": { "type": "string" },
                    "detail": { "type": "string" },
                    "severity": { "type": "string", "enum": ["blocking", "major", "minor", "note"] },
                    "location": {
                        "type": "object",
                        "required": ["kind"],
                        "properties": {
                            "kind": { "type": "string", "enum": ["tree", "document"] },
                            "path": { "type": "string" },
                            "line": { "type": "integer", "minimum": 1 },
                            "read": { "type": "string" },
                            "part": { "type": "string" },
                            "passage": { "type": "string" }
                        }
                    },
                    "proposed_criterion": {
                        "type": "object",
                        "description": "Optional criterion that must fail on the current commit."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::UpdateFinding => (
            "Update detail on an open finding previously posted in this run.",
            json!({
                "type": "object",
                "required": ["id", "detail"],
                "properties": {
                    "id": { "type": "string" },
                    "detail": { "type": "string" }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::WithdrawFinding => (
            "Withdraw an open finding previously posted in this run with a reason.",
            json!({
                "type": "object",
                "required": ["id", "reason"],
                "properties": {
                    "id": { "type": "string" },
                    "reason": { "type": "string" }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::Findings => (
            "List open (or all) review findings currently recorded on this run.",
            json!({
                "type": "object",
                "properties": {
                    "include_closed": {
                        "type": "boolean",
                        "description": "Include withdrawn and settled findings when true."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::AnswerFinding => (
            "Record what you changed for an open review finding or why it does not apply.",
            json!({
                "type": "object",
                "required": ["id", "answer"],
                "properties": {
                    "id": { "type": "string" },
                    "answer": { "type": "string" }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::AnswerNote => (
            "Answer a numbered person note carried by this session before closing.",
            json!({
                "type": "object",
                "required": ["note", "answer"],
                "properties": {
                    "note": {
                        "type": ["integer", "string"],
                        "description": "1-based note index from your session contract or note key."
                    },
                    "followed": {
                        "type": "boolean",
                        "description": "Whether you adopted the note (defaults to true)."
                    },
                    "answer": {
                        "type": "string",
                        "description": "What you changed or why you did not adopt the note."
                    }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::Read => (
            "Read a stored object or command output by sha256 digest with bounded 1-based line slicing.",
            json!({
                "type": "object",
                "required": ["digest"],
                "properties": {
                    "digest": { "type": "string", "description": "`sha256:...` object digest." },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 500 },
                    "grep": { "type": "string" }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::SearchKnowledge => (
            "Search authorized on-demand knowledge sources for this project and actor.",
            json!({
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "source_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                },
                "additionalProperties": false
            }),
        ),
        RunTool::ReadKnowledge => (
            "Read 1-based line ranges of a document from an authorized knowledge source.",
            json!({
                "type": "object",
                "required": ["source_id", "path"],
                "properties": {
                    "source_id": { "type": "string" },
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 500 }
                },
                "additionalProperties": false
            }),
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
            RunTool::RequestScope,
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
            assert!(!desc.is_empty());
            assert_eq!(schema.get("type").and_then(Value::as_str), Some("object"));
            assert!(
                schema.get("properties").is_some(),
                "tool `{}` schema must define explicit properties",
                tool.as_str()
            );
        }
    }
}
