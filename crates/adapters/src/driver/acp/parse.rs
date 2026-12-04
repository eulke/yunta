//! Translation of ACP `session/update` notifications and `session/prompt`
//! responses into [`AgentEvent`]s.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use yunta_core::events::{FailureCause, RefusalCause, ToolAction, ToolTarget};
use yunta_core::port::{AgentError, AgentEvent, AgentOutcome};
use yunta_core::process::stream::{StreamDecision, StreamGuard};
use yunta_core::{ProviderId, RunTool, ToolNaming};

use super::wire::{extract_locations, tool_call_input, RpcError};
use crate::action::{self, Checkout};
use crate::failure;

/// Outcome of processing one `session/update` notification during an active turn.
pub(super) struct UpdateOutcome {
    pub events: Vec<AgentEvent>,
    pub terminal: Option<AgentEvent>,
    pub written_paths: Vec<PathBuf>,
}

/// Per-turn state translating ACP `session/update` and prompt results into `AgentEvent`s.
pub(super) struct TurnParser {
    provider: ProviderId,
    checkout: Checkout,
    tool_naming: ToolNaming,
    guard: StreamGuard,
    seen_tools: HashSet<String>,
    run_tools: HashMap<String, RunTool>,
    tool_calls: HashMap<String, (Option<String>, Vec<PathBuf>)>,
    last_note: String,
    reported_used: Arc<AtomicU64>,
}

impl TurnParser {
    /// Creates a new turn parser starting with `guard`.
    pub(super) fn new(
        provider: ProviderId,
        checkout: Checkout,
        tool_naming: ToolNaming,
        guard: StreamGuard,
        reported_used: Arc<AtomicU64>,
    ) -> Self {
        Self {
            provider,
            checkout,
            tool_naming,
            guard,
            seen_tools: HashSet::new(),
            run_tools: HashMap::new(),
            tool_calls: HashMap::new(),
            last_note: String::new(),
            reported_used,
        }
    }

    /// Passes an event through [`StreamGuard`].
    pub(super) fn admit(&mut self, event: AgentEvent) -> Option<AgentEvent> {
        match self.guard.step(event, self.provider.as_str()) {
            StreamDecision::Admit(ev) => Some(ev),
            StreamDecision::Skip | StreamDecision::Closed => None,
        }
    }

    /// Translates one `session/update` notification `params`.
    pub(super) fn parse_update(&mut self, params: &Value) -> UpdateOutcome {
        let mut outcome = UpdateOutcome {
            events: Vec::new(),
            terminal: None,
            written_paths: Vec::new(),
        };
        let update = params.get("update").unwrap_or(params);
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return outcome;
        };
        match kind {
            "agent_message_chunk" => self.push_note_chunk(update, &mut outcome.events),
            "tool_call" => {
                let ev = self.handle_tool_call(update);
                self.push_admitted(ev, &mut outcome.events);
            }
            "tool_call_update" => {
                self.handle_tool_call_update(
                    update,
                    &mut outcome.events,
                    &mut outcome.written_paths,
                );
            }
            "usage_update" => self.push_admitted(self.parse_usage(update), &mut outcome.events),
            "state_update" => {
                if let Some(ev) = self.parse_state_update(update) {
                    outcome.terminal = self.admit(ev);
                }
            }
            _ => {}
        }
        outcome
    }

    fn push_admitted(&mut self, ev: Option<AgentEvent>, events: &mut Vec<AgentEvent>) {
        if let Some(admitted) = ev.and_then(|event| self.admit(event)) {
            events.push(admitted);
        }
    }

    fn push_note_chunk(&mut self, update: &Value, events: &mut Vec<AgentEvent>) {
        if let Some(text) = extract_chunk_text(update).filter(|s| !s.is_empty()) {
            self.last_note = text.clone();
            self.push_admitted(Some(AgentEvent::Note { text }), events);
        }
    }

    /// Converts a `session/prompt` response `result` into a terminal event when
    /// it completes synchronously (`stopReason` present or non-v2 empty result).
    pub(super) fn finish_from_prompt_result(&mut self, result: &Value) -> Option<AgentEvent> {
        let has_stop = result.get("stopReason").and_then(Value::as_str);
        let has_msg_id = result.get("messageId").is_some_and(|v| !v.is_null());
        if has_stop.is_none() && has_msg_id {
            return None;
        }
        let summary = result
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| result.get("text").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| self.last_note.clone());
        let ev = match has_stop {
            Some("refusal") => AgentEvent::Failed {
                error: AgentError::message(if summary.is_empty() {
                    "session turn refused".to_string()
                } else {
                    summary
                }),
                cause: FailureCause::Refused(RefusalCause::Final),
            },
            Some("cancelled") => AgentEvent::Failed {
                error: AgentError::message("session turn cancelled"),
                cause: FailureCause::Refused(RefusalCause::Final),
            },
            _ => AgentEvent::Completed {
                result: AgentOutcome { summary },
            },
        };
        self.admit(ev)
    }

    /// Converts a `session/prompt` JSON-RPC error into a terminal `Failed` event.
    pub(super) fn fail_from_rpc_error(&mut self, err: &RpcError) -> Option<AgentEvent> {
        let cause = failure::classify(&err.message);
        self.admit(AgentEvent::Failed {
            error: AgentError::message(err.message.clone()),
            cause,
        })
    }

    /// Converts a framing or transport protocol error into a terminal `Failed` event.
    pub(super) fn fail_from_protocol_error(&mut self, message: &str) -> Option<AgentEvent> {
        let cause = failure::classify(message);
        self.admit(AgentEvent::Failed {
            error: AgentError::message(message.to_string()),
            cause,
        })
    }

    fn handle_tool_call(&mut self, update: &Value) -> Option<AgentEvent> {
        let call_id = update.get("toolCallId").and_then(Value::as_str);
        if let Some(id) = call_id {
            if !self.seen_tools.insert(id.to_string()) {
                return None;
            }
        }
        let called = update
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| update.get("toolName").and_then(Value::as_str))
            .or_else(|| update.get("title").and_then(Value::as_str))
            .unwrap_or("tool");
        if let Some(run_tool) = self.resolve_run_tool(called) {
            if let Some(id) = call_id {
                self.run_tools.insert(id.to_string(), run_tool);
            }
            return Some(AgentEvent::ToolUse {
                name: run_tool.name().to_string(),
                action: run_tool.action(),
                target: run_tool.target(),
            });
        }
        let input = tool_call_input(update);
        let kind_str = update.get("kind").and_then(Value::as_str);
        if let Some(id) = call_id {
            let locs = extract_locations(update);
            self.tool_calls
                .insert(id.to_string(), (kind_str.map(str::to_string), locs));
        }
        let (action, target) = self.classify_tool_call(called, kind_str, input, update);
        Some(AgentEvent::ToolUse {
            name: called.to_string(),
            action,
            target,
        })
    }

    fn handle_tool_call_update(
        &mut self,
        update: &Value,
        events: &mut Vec<AgentEvent>,
        written_paths: &mut Vec<PathBuf>,
    ) {
        let status = update.get("status").and_then(Value::as_str);
        let call_id = update.get("toolCallId").and_then(Value::as_str);
        if status == Some("failed") {
            if let Some(id) = call_id {
                self.tool_calls.remove(id);
                if let Some(tool) = self.run_tools.remove(id) {
                    if let Some(ev) = self.admit(AgentEvent::RunToolRejected { tool }) {
                        events.push(ev);
                    }
                }
            }
            return;
        }
        let update_kind = update.get("kind").and_then(Value::as_str);
        let update_locs = extract_locations(update);
        if status == Some("completed") {
            let prior = call_id.and_then(|id| self.tool_calls.remove(id));
            let kind = update_kind.or_else(|| prior.as_ref().and_then(|(k, _)| k.as_deref()));
            if matches!(kind, Some("edit" | "delete" | "move" | "write")) {
                if !update_locs.is_empty() {
                    written_paths.extend(update_locs);
                } else if let Some((_, prior_locs)) = prior {
                    written_paths.extend(prior_locs);
                }
            }
        } else if let Some(id) = call_id {
            if let Some((prior_kind, prior_locs)) = self.tool_calls.get_mut(id) {
                if let Some(k) = update_kind {
                    *prior_kind = Some(k.to_string());
                }
                if !update_locs.is_empty() {
                    *prior_locs = update_locs;
                }
            }
        }
    }

    fn parse_state_update(&self, update: &Value) -> Option<AgentEvent> {
        let state = update.get("state").and_then(Value::as_str);
        let stop_reason = update.get("stopReason").and_then(Value::as_str);
        let summary = update
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| update.get("text").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| self.last_note.clone());
        match (state, stop_reason) {
            (Some("failed" | "error"), _) | (_, Some("refusal" | "cancelled")) => {
                let msg = update
                    .get("error")
                    .and_then(Value::as_str)
                    .or_else(|| update.get("message").and_then(Value::as_str))
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if summary.is_empty() {
                            "ACP session failed".to_string()
                        } else {
                            summary
                        }
                    });
                let cause = failure::classify(&msg);
                Some(AgentEvent::Failed {
                    error: AgentError::message(msg),
                    cause,
                })
            }
            (Some("idle" | "completed" | "done"), _) | (_, Some(_)) => {
                Some(AgentEvent::Completed {
                    result: AgentOutcome { summary },
                })
            }
            _ => None,
        }
    }

    fn resolve_run_tool(&self, called: &str) -> Option<RunTool> {
        [
            self.tool_naming,
            ToolNaming::McpPrefixed,
            ToolNaming::McpPrefixedUnderscored,
            ToolNaming::Bare,
        ]
        .into_iter()
        .find_map(|naming| RunTool::from_called(called, naming))
    }

    fn classify_tool_call(
        &self,
        called: &str,
        kind: Option<&str>,
        input: &Value,
        update: &Value,
    ) -> (ToolAction, ToolTarget) {
        if let Some((server, tool)) = split_other_mcp(called) {
            return action::of_other_server(server, tool);
        }
        if let Some(command) = input.get("command").and_then(Value::as_str) {
            return action::of_command(command, &self.checkout);
        }
        let action = match kind {
            Some("read") => ToolAction::Read,
            Some("write") => ToolAction::Write,
            Some("edit" | "delete" | "move") => ToolAction::Edit,
            Some("execute") => ToolAction::Run,
            Some("search") => ToolAction::Search,
            Some("fetch") => ToolAction::Fetch,
            _ => ToolAction::of_tool(called),
        };
        if let Some(path) = first_location_str(update) {
            return action::of_path(action, path, &self.checkout);
        }
        for key in ["file_path", "notebook_path", "path"] {
            if let Some(path) = input.get(key).and_then(Value::as_str) {
                return action::of_path(action, path, &self.checkout);
            }
        }
        for key in ["pattern", "url", "query"] {
            if let Some(text) = input.get(key).and_then(Value::as_str) {
                return (action, ToolTarget::opaque(text.as_bytes()));
            }
        }
        (action, ToolTarget::opaque(input.to_string().as_bytes()))
    }

    fn parse_usage(&self, update: &Value) -> Option<AgentEvent> {
        let obj = update
            .get("usage")
            .filter(|v| !v.is_null())
            .unwrap_or(update);
        let input_tokens = ["inputTokens", "input_tokens"]
            .iter()
            .find_map(|key| obj.get(*key).and_then(Value::as_u64));
        let output_tokens = ["outputTokens", "output_tokens"]
            .iter()
            .find_map(|key| obj.get(*key).and_then(Value::as_u64));
        let cached_input_tokens = [
            "cachedInputTokens",
            "cached_input_tokens",
            "cachedReadTokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_u64));
        if input_tokens.is_some() || output_tokens.is_some() || cached_input_tokens.is_some() {
            return Some(AgentEvent::Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
            });
        }
        let used = obj.get("used").and_then(Value::as_u64)?;
        let prev = self.reported_used.load(Ordering::Relaxed);
        let delta = used.saturating_sub(prev);
        if delta == 0 {
            return None;
        }
        self.reported_used.store(prev.max(used), Ordering::Relaxed);
        Some(AgentEvent::Usage {
            input_tokens: Some(delta),
            output_tokens: None,
            cached_input_tokens: None,
        })
    }
}

fn split_other_mcp(called: &str) -> Option<(&str, &str)> {
    if let Some((server, tool)) = called
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        return Some((server, tool));
    }
    if let Some((server, tool)) = called.split_once(':') {
        if !server.is_empty() && !tool.is_empty() {
            return Some((server, tool));
        }
    }
    None
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    if let Some(text) = update
        .get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
    {
        return Some(text.to_string());
    }
    if let Some(arr) = update.get("content").and_then(Value::as_array) {
        let joined: String = arr
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn first_location_str(update: &Value) -> Option<&str> {
    update
        .get("locations")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|loc| loc.get("path").or(Some(loc)))
        .and_then(Value::as_str)
}

#[cfg(test)]
mod tests;
