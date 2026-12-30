//! Closed run-tool catalog exposed through the session bridge (`yunta.*`).
//!
//! A session never sees a tool that a rule always refuses.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yunta_domain::workflow::PermissionsMode;

use crate::rules::{refusal, RuleId, ToolRefusal};

/// Closed set of run tools available through the session bridge.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RunTool {
    Task,
    Check,
    Submit,
    PatchSubmission,
    Ask,
    GoOutsidePlan,
    Contest,
    RequestReopen,
    PostFinding,
    UpdateFinding,
    WithdrawFinding,
    Findings,
    AnswerFinding,
    AnswerNote,
    AnswerTest,
    Read,
    SearchKnowledge,
    ReadKnowledge,
}

impl RunTool {
    /// Returns the flat `snake_case` tool name exposed on the `yunta` MCP server.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Check => "check",
            Self::Submit => "submit",
            Self::PatchSubmission => "patch_submission",
            Self::Ask => "ask",
            Self::GoOutsidePlan => "go_outside_plan",
            Self::Contest => "contest",
            Self::RequestReopen => "request_reopen",
            Self::PostFinding => "post_finding",
            Self::UpdateFinding => "update_finding",
            Self::WithdrawFinding => "withdraw_finding",
            Self::Findings => "findings",
            Self::AnswerFinding => "answer_finding",
            Self::AnswerNote => "answer_note",
            Self::AnswerTest => "answer_test",
            Self::Read => "read",
            Self::SearchKnowledge => "search_knowledge",
            Self::ReadKnowledge => "read_knowledge",
        }
    }
}

/// Kind of session node used to determine offered tools and applicable rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionNodeKind {
    Agent,
    Tasks,
}

/// Capabilities and state of a single session deciding its offered tool list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionToolContext {
    pub node_kind: SessionNodeKind,
    pub permissions: PermissionsMode,
    pub has_outputs: bool,
    pub plan_self: bool,
    pub has_criteria: bool,
    pub carries_notes: bool,
    /// It reviews a change to tests that were there before the run.
    pub owes_tests: bool,
    pub has_on_demand_knowledge: bool,
    pub is_planner: bool,
    /// One agent builds the whole plan it writes, with no stop in the middle.
    pub plans_for_one_agent: bool,
    pub is_spec_writer: bool,
    pub is_recommender: bool,
}

/// Metadata describing one offered tool for prompt compilation and MCP schema export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolSpec {
    pub tool: RunTool,
    pub name: String,
    pub description: String,
}

/// Computes the exact list of run tools offered to a session described by `ctx`.
pub fn tools_for_session(ctx: &SessionToolContext) -> Vec<ToolSpec> {
    let mut tools = Vec::new();
    let mut add = |tool: RunTool, desc: &str| {
        tools.push(ToolSpec {
            tool,
            name: tool.as_str().to_string(),
            description: desc.to_string(),
        });
    };

    let writes =
        ctx.permissions == PermissionsMode::Edit || ctx.node_kind == SessionNodeKind::Tasks;

    if ctx.node_kind == SessionNodeKind::Tasks {
        add(
            RunTool::Task,
            "Read the current task: scope, criteria, planner notes, and carried person notes.",
        );
    }
    if writes {
        add(
            RunTool::Check,
            "Run closing checks. For `incomplete`, check one criterion or end the turn. For `no_result`, end the turn for infrastructure review.",
        );
        add(
            RunTool::GoOutsidePlan,
            "Take files your plan does not name, and say why.",
        );
    }
    if ctx.has_outputs || (ctx.node_kind == SessionNodeKind::Tasks && ctx.plan_self) {
        add(
            RunTool::Submit,
            "Submit a typed output. If `submit` or `patch_submission` returns `running`, call `submit` again with only the same `output`.",
        );
        add(
            RunTool::PatchSubmission,
            "Patch a step, criterion, or field of the prior submission and validate the full document.",
        );
    }
    if ctx.node_kind == SessionNodeKind::Agent {
        add(RunTool::Ask, "Ask a person structured questions.");
        add(
            RunTool::RequestReopen,
            "Request reopening a standing gate when scope exceeds current fit.",
        );
    }
    if ctx.node_kind == SessionNodeKind::Tasks || ctx.has_criteria {
        add(
            RunTool::Contest,
            "Declare a criterion unreachable or a deviation from the plan.",
        );
    }
    if ctx.node_kind == SessionNodeKind::Agent && ctx.permissions == PermissionsMode::Read {
        add(
            RunTool::PostFinding,
            "Post a review finding with severity, tagged location, and optional proposed criterion.",
        );
        add(
            RunTool::UpdateFinding,
            "Update detail on a finding you posted.",
        );
        add(
            RunTool::WithdrawFinding,
            "Withdraw a finding you posted with a reason.",
        );
    }
    add(RunTool::Findings, "List open review findings on this run.");
    add(
        RunTool::AnswerFinding,
        "Record what you did for a review finding or why it does not apply.",
    );
    if ctx.carries_notes {
        add(
            RunTool::AnswerNote,
            "Answer a numbered person note carried by this session.",
        );
    }
    if ctx.owes_tests {
        add(
            RunTool::AnswerTest,
            "Say whether a test from before the run had to change.",
        );
    }
    add(
        RunTool::Read,
        "Read a stored object or command output by digest with bounded line slicing.",
    );
    if ctx.has_on_demand_knowledge {
        add(
            RunTool::SearchKnowledge,
            "Search authorized on-demand knowledge sources.",
        );
        add(
            RunTool::ReadKnowledge,
            "Read line-sliced sections of an authorized knowledge document.",
        );
    }

    tools
}

/// Checks whether `tool` is allowed under `ctx`, returning a structured [`ToolRefusal`] if not.
pub fn authorize_tool(ctx: &SessionToolContext, tool: RunTool) -> Result<(), ToolRefusal> {
    let offered = tools_for_session(ctx);
    if offered.iter().any(|spec| spec.tool == tool) {
        Ok(())
    } else {
        Err(refusal(
            RuleId::ToolNotOffered,
            Some(&format!(
                "tool `{}` is not offered for this session",
                tool.as_str()
            )),
        ))
    }
}
