//! Translation of Codex App Server notifications and RPC outcomes into [`AgentEvent`]s.
//!
//! Cumulative token counts reported by `thread/tokenUsage/updated` are
//! converted into strictly positive incremental deltas by [`TokenUsageTracker`]
//! so `yunta-engine`'s additive token-cap accounting never double-counts turns
//! or pre-resume history.

use std::path::PathBuf;

use serde_json::Value;
use yunta_core::events::{FailureCause, RefusalCause, ToolAction, ToolTarget};
use yunta_core::port::{AgentError, AgentEvent, AgentOutcome, RunToolsEndpoint};
use yunta_core::process::stream::{StreamDecision, StreamGuard};
use yunta_core::{ProviderId, RunTool, ToolNaming};

use super::wire::{FileUpdateChange, PatchChangeKind, RpcError};
use crate::action::{self, Checkout};
use crate::failure::{classify, has_word};

/// Codex's limit phrases recognized in error messages.
const LIMIT_MARKERS: &[&str] = &[
    "you\u{2019}ve hit your usage limit",
    "you've hit your usage limit",
    "exceeded retry limit, last status: 429",
];

/// Token breakdown in the shared `(input, output, cached)` representation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TokenCounts {
    input: Option<u64>,
    output: Option<u64>,
    cached: Option<u64>,
}

impl TokenCounts {
    fn from_breakdown(value: &Value) -> Self {
        let field = |camel: &str, snake: &str| {
            value
                .get(camel)
                .and_then(Value::as_u64)
                .or_else(|| value.get(snake).and_then(Value::as_u64))
        };
        Self {
            input: field("inputTokens", "input_tokens"),
            output: field("outputTokens", "output_tokens"),
            cached: field("cachedInputTokens", "cached_input_tokens"),
        }
    }

    fn saturating_sub(self, baseline: Self) -> Self {
        let sub = |a: Option<u64>, b: Option<u64>| a.map(|av| av.saturating_sub(b.unwrap_or(0)));
        Self {
            input: sub(self.input, baseline.input),
            output: sub(self.output, baseline.output),
            cached: sub(self.cached, baseline.cached),
        }
    }

    fn max_with(self, other: Self) -> Self {
        let max_opt = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        Self {
            input: max_opt(self.input, other.input),
            output: max_opt(self.output, other.output),
            cached: max_opt(self.cached, other.cached),
        }
    }

    fn has_positive(self) -> bool {
        [self.input, self.output, self.cached]
            .into_iter()
            .flatten()
            .any(|count| count > 0)
    }

    fn into_event(self) -> AgentEvent {
        AgentEvent::Usage {
            input_tokens: self.input,
            output_tokens: self.output,
            cached_input_tokens: self.cached,
        }
    }
}

/// Session-wide monotonic tracker turning cumulative `thread/tokenUsage/updated`
/// counters into incremental [`AgentEvent::Usage`] deltas.
#[derive(Debug)]
pub(super) struct TokenUsageTracker {
    resumed_unseeded: bool,
    reported: TokenCounts,
}

impl TokenUsageTracker {
    /// Creates a tracker for a fresh (`resumed = false`) or resumed (`resumed = true`) thread.
    pub(super) fn new(resumed: bool) -> Self {
        Self {
            resumed_unseeded: resumed,
            reported: TokenCounts::default(),
        }
    }

    /// Computes the incremental usage event from one `thread/tokenUsage/updated` payload.
    pub(super) fn record_notification(&mut self, params: &Value) -> Option<AgentEvent> {
        let usage = params
            .get("tokenUsage")
            .filter(|v| !v.is_null())
            .unwrap_or(params);
        let total_val = usage.get("total").filter(|v| !v.is_null()).unwrap_or(usage);
        let total = TokenCounts::from_breakdown(total_val);
        if self.resumed_unseeded {
            self.resumed_unseeded = false;
            if let Some(last_val) = usage.get("last").filter(|v| !v.is_null()) {
                let last = TokenCounts::from_breakdown(last_val);
                self.reported = total.saturating_sub(last);
            }
        }
        let delta = total.saturating_sub(self.reported);
        self.reported = self.reported.max_with(total);
        delta.has_positive().then(|| delta.into_event())
    }
}

/// Outcome of processing one server notification during an active turn.
pub(super) struct NotificationOutcome {
    pub events: Vec<AgentEvent>,
    pub terminal: Option<AgentEvent>,
    pub written_paths: Vec<PathBuf>,
}

/// Per-turn state translating Codex App Server notifications into [`AgentEvent`]s.
pub(super) struct TurnParser {
    provider: ProviderId,
    checkout: Checkout,
    guard: StreamGuard,
    last_note: String,
    last_error: Option<Value>,
}

impl TurnParser {
    /// Creates a new turn parser starting with `guard`.
    pub(super) fn new(provider: ProviderId, checkout: Checkout, guard: StreamGuard) -> Self {
        Self {
            provider,
            checkout,
            guard,
            last_note: String::new(),
            last_error: None,
        }
    }

    /// Passes an event through [`StreamGuard`].
    pub(super) fn admit(&mut self, event: AgentEvent) -> Option<AgentEvent> {
        match self.guard.step(event, self.provider.as_str()) {
            StreamDecision::Admit(ev) => Some(ev),
            StreamDecision::Skip | StreamDecision::Closed => None,
        }
    }

    /// Translates one notification (`method`, `params`) during an active turn.
    pub(super) fn parse_notification(
        &mut self,
        method: &str,
        params: &Value,
        usage_tracker: &mut TokenUsageTracker,
        fallback_file_changes: Option<Vec<FileUpdateChange>>,
    ) -> NotificationOutcome {
        let mut outcome = NotificationOutcome {
            events: Vec::new(),
            terminal: None,
            written_paths: Vec::new(),
        };
        match method {
            "item/completed" => {
                self.handle_item_completed(
                    params,
                    fallback_file_changes,
                    &mut outcome.events,
                    &mut outcome.written_paths,
                );
            }
            "thread/tokenUsage/updated" => {
                if let Some(ev) = usage_tracker.record_notification(params) {
                    self.push_admitted(ev, &mut outcome.events);
                }
            }
            "error" => {
                let will_retry = params
                    .get("willRetry")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !will_retry {
                    if let Some(err) = params.get("error").filter(|v| !v.is_null()) {
                        self.last_error = Some(err.clone());
                    }
                }
            }
            "turn/completed" => {
                if let Some(ev) = self.parse_turn_completed(params) {
                    outcome.terminal = self.admit(ev);
                }
            }
            _ => {}
        }
        outcome
    }

    /// Converts a failed `turn/start` RPC error into a terminal `Failed` event.
    pub(super) fn fail_from_rpc_error(&mut self, err: &RpcError) -> Option<AgentEvent> {
        let cause = failure_cause(&err.message, None);
        self.admit(AgentEvent::Failed {
            error: AgentError::message(err.message.clone()),
            cause,
        })
    }

    fn push_admitted(&mut self, ev: AgentEvent, events: &mut Vec<AgentEvent>) {
        if let Some(admitted) = self.admit(ev) {
            events.push(admitted);
        }
    }

    fn handle_item_completed(
        &mut self,
        params: &Value,
        fallback_file_changes: Option<Vec<FileUpdateChange>>,
        events: &mut Vec<AgentEvent>,
        written_paths: &mut Vec<PathBuf>,
    ) {
        let Some(item) = params.get("item") else {
            return;
        };
        let Some(item_type) = item.get("type").and_then(Value::as_str) else {
            return;
        };
        match item_type {
            "agentMessage" => self.handle_agent_message(item, events),
            "commandExecution" => {
                if item.get("status").and_then(Value::as_str) != Some("declined") {
                    let (action, target) = command_call(item, &self.checkout);
                    self.push_admitted(
                        AgentEvent::ToolUse {
                            name: "command_execution".to_string(),
                            action,
                            target,
                        },
                        events,
                    );
                }
            }
            "fileChange" => {
                self.handle_file_change(item, fallback_file_changes, events, written_paths)
            }
            "mcpToolCall" => self.handle_mcp_tool_call(item, events),
            "webSearch" => {
                self.push_admitted(
                    AgentEvent::ToolUse {
                        name: "web_search".to_string(),
                        action: ToolAction::Search,
                        target: opaque_field(item, "query"),
                    },
                    events,
                );
            }
            _ => {}
        }
    }

    fn handle_agent_message(&mut self, item: &Value, events: &mut Vec<AgentEvent>) {
        if let Some(text) = item
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            self.last_note = text.to_string();
            self.push_admitted(
                AgentEvent::Note {
                    text: text.to_string(),
                },
                events,
            );
        }
    }

    fn handle_file_change(
        &mut self,
        item: &Value,
        fallback_file_changes: Option<Vec<FileUpdateChange>>,
        events: &mut Vec<AgentEvent>,
        written_paths: &mut Vec<PathBuf>,
    ) {
        if item.get("status").and_then(Value::as_str) != Some("completed") {
            return;
        }
        let effective =
            match super::wire::parse_file_changes(item.get("changes").unwrap_or(&Value::Null)) {
                Ok(changes) if !changes.is_empty() => changes,
                Ok(_) => fallback_file_changes.unwrap_or_default(),
                Err(reason) => {
                    tracing::warn!(
                        %reason,
                        "ignoring malformed fileChange changes on item/completed"
                    );
                    return;
                }
            };
        let (action, target) = file_change_call(item, &effective, &self.checkout);
        self.push_admitted(
            AgentEvent::ToolUse {
                name: "file_change".to_string(),
                action,
                target,
            },
            events,
        );
        for change in effective {
            written_paths.extend(change.target_paths());
        }
    }

    fn handle_mcp_tool_call(&mut self, item: &Value, events: &mut Vec<AgentEvent>) {
        let name = mcp_tool_name(item);
        let (action, target) = mcp_tool_call(item);
        self.push_admitted(
            AgentEvent::ToolUse {
                name,
                action,
                target,
            },
            events,
        );
        if let Some(rejected) = run_tool_rejection(item) {
            self.push_admitted(rejected, events);
        }
    }

    fn parse_turn_completed(&self, params: &Value) -> Option<AgentEvent> {
        let turn = params.get("turn")?;
        let status = turn.get("status").and_then(Value::as_str)?;
        match status {
            "completed" => Some(AgentEvent::Completed {
                result: AgentOutcome {
                    summary: self.last_note.clone(),
                },
            }),
            "interrupted" => Some(AgentEvent::Failed {
                error: AgentError::message("turn interrupted"),
                cause: FailureCause::Refused(RefusalCause::Final),
            }),
            "failed" => {
                let carrier = turn
                    .get("error")
                    .filter(|v| !v.is_null())
                    .or(self.last_error.as_ref());
                let message = carrier
                    .and_then(|c| c.get("message"))
                    .and_then(Value::as_str)
                    .map_or_else(
                        || "turn failed with no error message".to_string(),
                        str::to_string,
                    );
                let info = carrier.and_then(|c| c.get("codexErrorInfo"));
                let cause = failure_cause(&message, info);
                Some(AgentEvent::Failed {
                    error: AgentError::message(message),
                    cause,
                })
            }
            _ => None,
        }
    }
}

/// Classifies a Codex failure message and optional structured `codexErrorInfo`.
pub(crate) fn failure_cause(message: &str, codex_error_info: Option<&Value>) -> FailureCause {
    let lower = message.to_lowercase();
    if LIMIT_MARKERS.iter().any(|marker| has_word(&lower, marker)) {
        return FailureCause::Limit { resets_at: None };
    }
    if let Some(kind) = codex_error_info.and_then(|v| {
        v.as_str().or_else(|| {
            v.as_object()
                .and_then(|m| m.keys().next().map(String::as_str))
        })
    }) {
        match kind {
            "usageLimitExceeded" => return FailureCause::Limit { resets_at: None },
            "contextWindowExceeded" => {
                return FailureCause::Refused(RefusalCause::ContextExhausted);
            }
            "unauthorized" => return FailureCause::Refused(RefusalCause::Authentication),
            "httpConnectionFailed" | "responseStreamFailed" | "serverOverloaded" => {
                return FailureCause::Refused(RefusalCause::Unreachable);
            }
            _ => {}
        }
    }
    classify(message)
}

fn run_tool_rejection(item: &Value) -> Option<AgentEvent> {
    if item.get("server").and_then(Value::as_str) != Some(RunToolsEndpoint::SERVER_NAME) {
        return None;
    }
    let tool = RunTool::parse(item.get("tool")?.as_str()?)?;
    let status = item.get("status")?.as_str()?;
    matches!(
        status,
        "failed" | "approval_denied" | "approval_blocked" | "declined"
    )
    .then_some(AgentEvent::RunToolRejected { tool })
}

fn opaque_field(item: &Value, key: &str) -> ToolTarget {
    match item.get(key).and_then(Value::as_str) {
        Some(found) => ToolTarget::opaque(found.as_bytes()),
        None => ToolTarget::opaque(item.to_string().as_bytes()),
    }
}

fn command_call(item: &Value, checkout: &Checkout) -> (ToolAction, ToolTarget) {
    match item.get("command").and_then(Value::as_str) {
        Some(command) => action::of_command(command, checkout),
        None => (
            ToolAction::Run,
            ToolTarget::opaque(item.to_string().as_bytes()),
        ),
    }
}

fn file_change_call(
    item: &Value,
    effective: &[FileUpdateChange],
    checkout: &Checkout,
) -> (ToolAction, ToolTarget) {
    let Some(first) = effective.first() else {
        return (
            ToolAction::Edit,
            ToolTarget::opaque(item.to_string().as_bytes()),
        );
    };
    let action = match first.kind {
        PatchChangeKind::Add => ToolAction::Write,
        PatchChangeKind::Delete | PatchChangeKind::Update { .. } => ToolAction::Edit,
    };
    action::of_path(action, &first.path, checkout)
}

fn mcp_tool_call(item: &Value) -> (ToolAction, ToolTarget) {
    let server = item.get("server").and_then(Value::as_str);
    let tool = item.get("tool").and_then(Value::as_str);
    if server == Some(RunToolsEndpoint::SERVER_NAME) {
        if let Some(known) = tool.and_then(RunTool::parse) {
            return (known.action(), known.target());
        }
    }
    match (server, tool) {
        (Some(server), Some(tool)) => action::of_other_server(server, tool),
        _ => (
            ToolAction::Call,
            ToolTarget::opaque(item.to_string().as_bytes()),
        ),
    }
}

fn mcp_tool_name(item: &Value) -> String {
    let ours = item.get("server").and_then(Value::as_str) == Some(RunToolsEndpoint::SERVER_NAME);
    let run_tool = ours
        .then(|| {
            item.get("tool").and_then(Value::as_str).and_then(|called| {
                RunTool::parse(called)
                    .or_else(|| RunTool::from_called(called, ToolNaming::McpPrefixedUnderscored))
            })
        })
        .flatten();
    run_tool.map_or_else(
        || "mcp_tool_call".to_string(),
        |tool| tool.name().to_string(),
    )
}

#[cfg(test)]
mod tests;
