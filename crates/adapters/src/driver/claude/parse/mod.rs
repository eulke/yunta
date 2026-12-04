//! Parses Claude `stream-json` lines into [`AgentEvent`]s with per-turn usage
//! tracking and `tool_result`-gated tool/write reporting.

mod usage;

use std::path::PathBuf;

use serde_json::Value;
use yunta_core::events::{FailureCause, RefusalCause, ToolAction, ToolTarget};
use yunta_core::fence::Coverage;
use yunta_core::port::{AgentError, AgentEvent};
use yunta_core::process::stream::{StreamDecision, StreamGuard};
use yunta_core::{InvalidId, ModelName, ProviderId, RunTool, SessionId, ToolNaming};

use super::handlers::HandlerCtx;
use crate::action::{self, Checkout};
use usage::{message_usage, result_events, LimitReading, Reported};

/// Tagged subset of Claude `stream-json` non-control lines.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClaudeLine {
    System(SystemLine),
    Assistant(Value),
    User(Value),
    RateLimitEvent(Value),
    Result(Value),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, serde::Deserialize)]
struct SystemLine {
    #[serde(default)]
    subtype: Option<String>,
    #[serde(flatten)]
    rest: Value,
}

#[derive(Debug)]
struct PendingTool {
    id: Option<String>,
    called: String,
    action: ToolAction,
    target: ToolTarget,
    run_tool: Option<RunTool>,
    write_path: Option<PathBuf>,
}

impl PendingTool {
    fn event_name(&self) -> String {
        self.run_tool
            .map_or_else(|| self.called.clone(), |tool| tool.name().to_string())
    }
}

/// Outcome of parsing one stream-json line during an active turn.
pub(super) struct LineOutcome {
    pub events: Vec<AgentEvent>,
    pub terminal: Option<AgentEvent>,
    pub written_paths: Vec<PathBuf>,
    pub opened_session_id: Option<SessionId>,
}

/// Per-turn parser translating Claude `stream-json` frames into [`AgentEvent`]s.
pub(super) struct TurnParser {
    provider: ProviderId,
    fence: Coverage,
    checkout: Checkout,
    guard: StreamGuard,
    reported: Reported,
    limit: LimitReading,
    pending_tools: Vec<PendingTool>,
}

impl TurnParser {
    pub(super) fn new(
        provider: ProviderId,
        fence: Coverage,
        checkout: Checkout,
        guard: StreamGuard,
    ) -> Self {
        Self {
            provider,
            fence,
            checkout,
            guard,
            reported: Reported::default(),
            limit: LimitReading::default(),
            pending_tools: Vec::new(),
        }
    }

    pub(super) fn parse_value(
        &mut self,
        value: &Value,
        handler_ctx: Option<&HandlerCtx>,
    ) -> LineOutcome {
        let mut outcome = LineOutcome {
            events: Vec::new(),
            terminal: None,
            written_paths: Vec::new(),
            opened_session_id: None,
        };
        let Ok(parsed) = serde_json::from_value::<ClaudeLine>(value.clone()) else {
            return outcome;
        };
        match parsed {
            ClaudeLine::System(system) if system.subtype.as_deref() == Some("init") => {
                let ev = session_opened(&system.rest, Some(&self.fence));
                self.push_admitted(ev, &mut outcome);
            }
            ClaudeLine::Assistant(val) => {
                self.limit.assistant(&val);
                let notes = self.collect_assistant_content(&val);
                for ev in notes {
                    self.push_admitted(ev, &mut outcome);
                }
                if let Some(usage_ev) = message_usage(&val, &mut self.reported) {
                    self.push_admitted(usage_ev, &mut outcome);
                }
            }
            ClaudeLine::User(val) => self.resolve_tool_results(&val, handler_ctx, &mut outcome),
            ClaudeLine::RateLimitEvent(val) => self.limit.rate_limit_event(&val),
            ClaudeLine::Result(val) => {
                self.flush_pending_at_result(handler_ctx, &mut outcome);
                for ev in result_events(&val, &mut self.reported, &mut self.limit) {
                    self.push_admitted(ev, &mut outcome);
                }
            }
            ClaudeLine::System(_) | ClaudeLine::Unknown => {}
        }
        outcome
    }

    fn push_admitted(&mut self, event: AgentEvent, outcome: &mut LineOutcome) {
        match self.guard.step(event, self.provider.as_str()) {
            StreamDecision::Admit(ev) => {
                if let AgentEvent::SessionOpened { session_id, .. } = &ev {
                    outcome.opened_session_id = Some(session_id.clone());
                }
                if matches!(ev, AgentEvent::Completed { .. } | AgentEvent::Failed { .. }) {
                    if outcome.terminal.is_none() {
                        outcome.terminal = Some(ev);
                    }
                } else {
                    outcome.events.push(ev);
                }
            }
            StreamDecision::Skip | StreamDecision::Closed => {}
        }
    }

    fn collect_assistant_content(&mut self, value: &Value) -> Vec<AgentEvent> {
        let Some(content) = value
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let mut notes = Vec::new();
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        notes.push(AgentEvent::Note {
                            text: text.to_string(),
                        });
                    }
                }
                Some("tool_use") => self.buffer_tool_use(item),
                _ => {}
            }
        }
        notes
    }

    fn buffer_tool_use(&mut self, item: &Value) {
        let Some(called) = item.get("name").and_then(Value::as_str) else {
            return;
        };
        let id = item.get("id").and_then(Value::as_str).map(str::to_string);
        let input = item.get("input").unwrap_or(&Value::Null);
        let (action, target) = tool_call(called, input, &self.checkout);
        let run_tool = RunTool::from_called(called, ToolNaming::McpPrefixed);
        let write_path = write_tool_path(called, input);
        self.pending_tools.push(PendingTool {
            id,
            called: called.to_string(),
            action,
            target,
            run_tool,
            write_path,
        });
    }

    fn resolve_tool_results(
        &mut self,
        value: &Value,
        handler_ctx: Option<&HandlerCtx>,
        outcome: &mut LineOutcome,
    ) {
        let Some(content) = value
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for part in content {
            self.apply_tool_result(part, handler_ctx, outcome);
        }
    }

    fn apply_tool_result(
        &mut self,
        part: &Value,
        handler_ctx: Option<&HandlerCtx>,
        outcome: &mut LineOutcome,
    ) {
        if part.get("type").and_then(Value::as_str) != Some("tool_result") {
            return;
        }
        let Some(id) = part.get("tool_use_id").and_then(Value::as_str) else {
            return;
        };
        let is_error = part.get("is_error").and_then(Value::as_bool) == Some(true);
        let denied = handler_ctx.is_some_and(|ctx| ctx.is_tool_denied(id));
        let Some(pos) = self
            .pending_tools
            .iter()
            .position(|entry| entry.id.as_deref() == Some(id))
        else {
            return;
        };
        let pending = self.pending_tools.remove(pos);
        if is_error || denied {
            if is_error {
                if let Some(tool) = pending.run_tool {
                    self.push_admitted(AgentEvent::RunToolRejected { tool }, outcome);
                }
            }
            return;
        }
        let name = pending.event_name();
        if let Some(path) = pending.write_path {
            outcome.written_paths.push(path);
        }
        self.push_admitted(
            AgentEvent::ToolUse {
                name,
                action: pending.action,
                target: pending.target,
            },
            outcome,
        );
    }

    fn flush_pending_at_result(
        &mut self,
        handler_ctx: Option<&HandlerCtx>,
        outcome: &mut LineOutcome,
    ) {
        let pending = std::mem::take(&mut self.pending_tools);
        for item in pending {
            let denied = item
                .id
                .as_deref()
                .is_some_and(|id| handler_ctx.is_some_and(|ctx| ctx.is_tool_denied(id)));
            if denied {
                continue;
            }
            let name = item.event_name();
            self.push_admitted(
                AgentEvent::ToolUse {
                    name,
                    action: item.action,
                    target: item.target,
                },
                outcome,
            );
        }
    }
}

fn write_tool_path(called: &str, input: &Value) -> Option<PathBuf> {
    let raw = match called {
        "NotebookEdit" => input
            .get("notebook_path")
            .and_then(Value::as_str)
            .or_else(|| input.get("file_path").and_then(Value::as_str))
            .or_else(|| input.get("path").and_then(Value::as_str)),
        "Edit" | "Write" | "MultiEdit" => input
            .get("file_path")
            .and_then(Value::as_str)
            .or_else(|| input.get("path").and_then(Value::as_str)),
        _ => return None,
    };
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn session_opened(value: &Value, fence: Option<&Coverage>) -> AgentEvent {
    let Some(session_id) = value.get("session_id").and_then(Value::as_str) else {
        return malformed("init line has no `session_id`");
    };
    let session_id = match session_id.parse::<SessionId>() {
        Ok(session_id) => session_id,
        Err(error) => return unreadable("init line's `session_id`", error),
    };
    let model = match value.get("model").and_then(Value::as_str) {
        None => None,
        Some(model) => match model.parse::<ModelName>() {
            Ok(model) => Some(model),
            Err(error) => return unreadable("init line's `model`", error),
        },
    };
    AgentEvent::SessionOpened {
        session_id,
        model,
        fence: fence.cloned(),
    }
}

fn malformed(what: &str) -> AgentEvent {
    failed(AgentError::message(format!("the CLI's {what}")))
}

fn unreadable(what: &str, cause: InvalidId) -> AgentEvent {
    failed(AgentError::caused_by(format!("the CLI's {what}"), cause))
}

fn failed(error: AgentError) -> AgentEvent {
    AgentEvent::Failed {
        error,
        cause: FailureCause::Refused(RefusalCause::Final),
    }
}

fn tool_call(called: &str, input: &Value, checkout: &Checkout) -> (ToolAction, ToolTarget) {
    if let Some(tool) = RunTool::from_called(called, ToolNaming::McpPrefixed) {
        return (tool.action(), tool.target());
    }
    if let Some((server, tool)) = called
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        return action::of_other_server(server, tool);
    }
    if let Some(command) = input.get("command").and_then(Value::as_str) {
        return action::of_command(command, checkout);
    }
    let action = ToolAction::of_tool(called);
    for key in ["file_path", "notebook_path", "path"] {
        if let Some(path) = input.get(key).and_then(Value::as_str) {
            return action::of_path(action, path, checkout);
        }
    }
    for key in ["pattern", "url", "query"] {
        if let Some(text) = input.get(key).and_then(Value::as_str) {
            return (action, ToolTarget::opaque(text.as_bytes()));
        }
    }
    (action, ToolTarget::opaque(input.to_string().as_bytes()))
}
