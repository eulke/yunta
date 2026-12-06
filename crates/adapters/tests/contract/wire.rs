//! The stream lines each CLI prints for a scripted session, written from that
//! CLI's own stream format. No adapter reads these lines back to produce them:
//! the stubs print them to the real adapters, so a parser that misreads its
//! CLI's format fails against lines written from the format itself.

use serde_json::{json, Value};
use yunta_core::port::RunToolsEndpoint;
use yunta_core::{RunTool, ToolNaming};

use super::subject::{claude_capabilities, Outcome, Script, Step};

/// The session id a Claude stream opens with.
const CLAUDE_SESSION: &str = "contract-session";

/// The thread id a Codex stream opens with.
const CODEX_THREAD: &str = "contract-thread";

/// The stream-json lines a Claude CLI prints for `script`: the lines it
/// prints before its session opens, its init line, one line per step, and the
/// terminal result.
pub fn claude_lines(script: &Script) -> Vec<String> {
    let (before_open, steps) = split_open(&script.steps);
    let mut init = json!({ "type": "system", "subtype": "init", "session_id": CLAUDE_SESSION });
    if let Some(model) = &script.model {
        init["model"] = json!(model);
    }
    let mut lines: Vec<Value> = before_open
        .into_iter()
        .flat_map(|step| claude_step(step, 0))
        .collect();
    lines.push(init);
    lines.extend(
        steps
            .into_iter()
            .enumerate()
            .flat_map(|(index, step)| claude_step(step, index + 1)),
    );
    lines.extend(claude_outcome(&script.outcome));
    lines.iter().map(Value::to_string).collect()
}

/// The steps a stream prints before its session opens, and the steps after.
fn split_open(steps: &[Step]) -> (Vec<&Step>, Vec<&Step>) {
    steps
        .iter()
        .partition(|step| matches!(step, Step::BeforeOpen(_)))
}

/// A tool call a Claude CLI prints, the `n`th of its session.
fn claude_call(n: usize, name: &str, input: Value) -> Value {
    claude_message(json!({
        "content": [{
            "type": "tool_use",
            "id": format!("toolu_{n}"),
            "name": name,
            "input": input,
        }],
    }))
}

/// The lines a Claude CLI prints for one step. `n` numbers the step so that
/// every tool call and message it prints has an id of its own.
fn claude_step(step: &Step, n: usize) -> Vec<Value> {
    match step {
        Step::Note(text) | Step::BeforeOpen(text) => {
            vec![claude_message(json!({ "content": [text_block(text)] }))]
        }
        Step::Reasoning(text) => vec![claude_message(json!({
            "content": [{ "type": "thinking", "thinking": text, "signature": "c2lnbmVk" }]
        }))],
        Step::RetryNotice => vec![json!({
            "type": "system",
            "subtype": "api_retry",
            "attempt": 1,
            "max_retries": 10,
            "retry_delay_ms": 600,
            "error_status": 529,
            "error": "overloaded",
            "session_id": CLAUDE_SESSION,
        })],
        Step::UnknownLine => claude_unread(),
        Step::ToolUse { name, target } => {
            vec![claude_call(n, name, json!({ "command": target }))]
        }
        Step::RunToolCalled(tool) => vec![claude_call(n, &claude_run_tool(*tool), json!({}))],
        Step::ReadFile(path) => vec![claude_call(n, "Read", json!({ "file_path": path }))],
        Step::EditFile(path) => vec![claude_call(n, "Edit", json!({ "file_path": path }))],
        Step::WriteFile(path) => vec![claude_call(n, "Write", json!({ "file_path": path }))],
        Step::OtherMcp { server, tool } => {
            vec![claude_call(n, &format!("mcp__{server}__{tool}"), json!({}))]
        }
        Step::Usage {
            input,
            output,
            cached,
        } => vec![claude_message(json!({
            "id": format!("msg_{n}"),
            "content": [],
            "usage": claude_usage(*input, *output, *cached),
        }))],
    }
}

/// The lines of the kinds a Claude CLI prints that its stream reader does not
/// read: a context compaction, a user line and a status line, each as the CLI
/// writes it.
fn claude_unread() -> Vec<Value> {
    vec![
        json!({ "type": "compact_boundary", "reason": "context" }),
        json!({ "type": "user", "message": { "content": [] } }),
        json!({ "type": "system", "subtype": "status", "note": "still here" }),
    ]
}

/// An assistant line carrying one message.
fn claude_message(message: Value) -> Value {
    json!({ "type": "assistant", "message": message })
}

/// A text block of an assistant message.
fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// The name a Claude CLI prints for a call to a run tool: the server's name
/// after `mcp__`, then the tool's own name.
fn claude_run_tool(tool: RunTool) -> String {
    format!("mcp__{}__{}", RunToolsEndpoint::SERVER_NAME, tool.name())
}

/// A message's usage in the shape Claude reports it: the input it read
/// outside the cache, then the cache reads, which are the cached part of the
/// input. Absent cached tokens stay absent.
fn claude_usage(input: u64, output: u64, cached: Option<u64>) -> Value {
    let mut usage = json!({ "input_tokens": input, "output_tokens": output });
    if let Some(cached) = cached {
        usage["input_tokens"] = json!(input.saturating_sub(cached));
        usage["cache_read_input_tokens"] = json!(cached);
    }
    usage
}

/// The terminal line a Claude CLI prints for an outcome; a crash prints none.
fn claude_outcome(outcome: &Outcome) -> Option<Value> {
    match outcome {
        Outcome::Completed(summary) => {
            Some(json!({ "type": "result", "is_error": false, "result": summary }))
        }
        Outcome::Failed(message) => {
            Some(json!({ "type": "result", "is_error": true, "result": message }))
        }
        Outcome::Crash => None,
    }
}

/// The JSON-RPC notification lines a Codex App Server prints for `script`.
pub fn codex_lines(script: &Script) -> Vec<String> {
    let (_before_open, steps) = split_open(&script.steps);
    let mut lines: Vec<Value> = Vec::new();
    if let Some(model) = &script.model {
        lines.push(json!({ "kind": "meta", "model": model }));
    }
    let mut total_in = 0u64;
    let mut total_out = 0u64;
    let mut total_cached: Option<u64> = None;
    for (idx, step) in steps.into_iter().enumerate() {
        lines.extend(codex_step(
            step,
            idx + 1,
            &mut total_in,
            &mut total_out,
            &mut total_cached,
        ));
    }
    codex_outcome_lines(&script.outcome, &mut lines);
    lines.iter().map(Value::to_string).collect()
}

fn codex_outcome_lines(outcome: &Outcome, lines: &mut Vec<Value>) {
    match outcome {
        Outcome::Completed(summary) => {
            if !summary.is_empty() {
                lines.push(agent_message("item_summary", summary));
            }
            lines.push(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": CODEX_THREAD,
                    "turn": { "id": "turn-1", "items": [], "status": "completed" }
                }
            }));
        }
        Outcome::Failed(message) => {
            lines.push(json!({
                "method": "turn/completed",
                "params": {
                    "threadId": CODEX_THREAD,
                    "turn": {
                        "id": "turn-1",
                        "items": [],
                        "status": "failed",
                        "error": { "message": message }
                    }
                }
            }));
        }
        Outcome::Crash => {
            lines.push(json!({ "kind": "outcome", "type": "crash", "code": 1 }));
        }
    }
}

fn codex_step(
    step: &Step,
    n: usize,
    total_in: &mut u64,
    total_out: &mut u64,
    total_cached: &mut Option<u64>,
) -> Vec<Value> {
    let item_id = format!("item_{n}");
    match step {
        Step::Note(text) | Step::BeforeOpen(text) => vec![agent_message(&item_id, text)],
        Step::Reasoning(text) => vec![completed_item(
            json!({ "id": item_id, "type": "reasoning", "summary": [text], "content": [text] }),
        )],
        Step::RetryNotice => vec![json!({
            "method": "error",
            "params": {
                "threadId": CODEX_THREAD,
                "turnId": "turn-1",
                "willRetry": true,
                "error": { "message": "Reconnecting... 2/5 (stream disconnected before completion)" }
            }
        })],
        Step::UnknownLine => vec![
            json!({ "method": "thread/name/updated", "params": { "threadId": CODEX_THREAD, "threadName": "something new" } }),
            json!({ "method": "skills/changed", "params": {} }),
        ],
        Step::Usage {
            input,
            output,
            cached,
        } => codex_usage_lines(*input, *output, *cached, total_in, total_out, total_cached),
        _ => codex_tool_step(step, &item_id),
    }
}

fn codex_tool_step(step: &Step, item_id: &str) -> Vec<Value> {
    match step {
        Step::ToolUse { target, .. } => vec![completed_item(json!({
            "id": item_id,
            "type": "commandExecution",
            "command": target,
            "commandActions": [],
            "cwd": "/",
            "status": "completed",
        }))],
        Step::ReadFile(path) => vec![completed_item(json!({
            "id": item_id,
            "type": "commandExecution",
            "command": format!("/bin/zsh -lc 'cat {path}'"),
            "commandActions": [],
            "cwd": "/",
            "status": "completed",
        }))],
        Step::EditFile(path) => vec![completed_item(json!({
            "id": item_id,
            "type": "fileChange",
            "changes": [{ "path": path, "kind": { "type": "update" }, "diff": "" }],
            "status": "completed",
        }))],
        Step::WriteFile(path) => vec![completed_item(json!({
            "id": item_id,
            "type": "fileChange",
            "changes": [{ "path": path, "kind": { "type": "add" }, "diff": "" }],
            "status": "completed",
        }))],
        Step::OtherMcp { server, tool } => vec![completed_item(json!({
            "id": item_id,
            "type": "mcpToolCall",
            "server": server,
            "tool": tool,
            "arguments": {},
            "status": "completed",
        }))],
        Step::RunToolCalled(tool) => vec![completed_item(json!({
            "id": item_id,
            "type": "mcpToolCall",
            "server": RunToolsEndpoint::SERVER_NAME,
            "tool": tool.name(),
            "arguments": {},
            "status": "completed",
        }))],
        _ => Vec::new(),
    }
}

fn codex_usage_lines(
    input: u64,
    output: u64,
    cached: Option<u64>,
    total_in: &mut u64,
    total_out: &mut u64,
    total_cached: &mut Option<u64>,
) -> Vec<Value> {
    *total_in += input;
    *total_out += output;
    if let Some(c) = cached {
        *total_cached = Some(total_cached.unwrap_or(0) + c);
    }
    let mut total = json!({
        "inputTokens": *total_in,
        "outputTokens": *total_out,
        "reasoningOutputTokens": 0,
        "totalTokens": *total_in + *total_out,
    });
    let mut last = json!({
        "inputTokens": input,
        "outputTokens": output,
        "reasoningOutputTokens": 0,
        "totalTokens": input + output,
    });
    if let Some(c) = total_cached {
        total["cachedInputTokens"] = json!(*c);
    }
    if let Some(c) = cached {
        last["cachedInputTokens"] = json!(c);
    }
    vec![json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": CODEX_THREAD,
            "turnId": "turn-1",
            "tokenUsage": { "total": total, "last": last }
        }
    })]
}

fn completed_item(item: Value) -> Value {
    json!({
        "method": "item/completed",
        "params": {
            "threadId": CODEX_THREAD,
            "turnId": "turn-1",
            "completedAtMs": 1000,
            "item": item,
        }
    })
}

fn agent_message(id: &str, text: &str) -> Value {
    completed_item(json!({ "id": id, "type": "agentMessage", "text": text }))
}

/// One step of a script as the mock's fixture spells it: a run tool named the
/// way the claude-code dialect names it, and a stop refusal as the CLI's text.
pub(super) fn mock_step(step: &Step) -> Value {
    match step {
        Step::Note(text) => json!({ "type": "note", "text": text }),
        Step::Reasoning(text) => json!({ "type": "reasoning", "text": text }),
        Step::RetryNotice => json!({ "type": "retry_notice" }),
        Step::ToolUse { name, target } => {
            json!({ "type": "tool_use", "name": name, "target": target })
        }
        Step::RunToolCalled(tool) => json!({
            "type": "tool_use",
            "name": tool.called(claude_capabilities().tool_naming),
            "target": "",
        }),
        Step::ReadFile(path) => json!({ "type": "file_call", "action": "read", "path": path }),
        Step::EditFile(path) => json!({ "type": "file_call", "action": "edit", "path": path }),
        Step::WriteFile(path) => json!({ "type": "file_call", "action": "write", "path": path }),
        Step::OtherMcp { server, tool } => json!({
            "type": "tool_use",
            "name": format!("mcp__{server}__{tool}"),
            "target": "",
        }),
        Step::Usage {
            input,
            output,
            cached,
        } => json!({
            "type": "usage",
            "input_tokens": input,
            "output_tokens": output,
            "cached_input_tokens": cached,
        }),
        Step::UnknownLine => json!({ "type": "unknown_line" }),
        Step::BeforeOpen(text) => json!({ "type": "before_open", "text": text }),
    }
}

/// A script's outcome as the mock's fixture spells it.
pub(super) fn mock_outcome(outcome: &Outcome) -> Value {
    match outcome {
        Outcome::Completed(summary) => json!({ "type": "completed", "summary": summary }),
        Outcome::Failed(message) => json!({ "type": "failed", "message": message }),
        Outcome::Crash => json!({ "type": "crash" }),
    }
}

/// JSONL script lines consumed by `acp_stub.py` via `ACP_STUB_LINES_FILE`.
pub fn acp_lines(script: &Script) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(model) = &script.model {
        lines.push(json!({ "kind": "meta", "model": model }).to_string());
    }
    for (idx, step) in script.steps.iter().enumerate() {
        if let Some(upd) = acp_update(step, idx + 1) {
            lines.push(json!({ "kind": "update", "update": upd }).to_string());
        }
    }
    let outcome = match &script.outcome {
        Outcome::Completed(summary) => {
            json!({ "kind": "outcome", "type": "completed", "summary": summary })
        }
        Outcome::Failed(message) => {
            json!({ "kind": "outcome", "type": "rpc_error", "message": message })
        }
        Outcome::Crash => json!({ "kind": "outcome", "type": "crash" }),
    };
    lines.push(outcome.to_string());
    lines
}

fn acp_update(step: &Step, n: usize) -> Option<Value> {
    match step {
        Step::Note(text) | Step::BeforeOpen(text) => Some(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text },
        })),
        Step::Reasoning(text) => Some(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text },
        })),
        Step::RetryNotice => Some(json!({
            "sessionUpdate": "state_update",
            "state": "retrying",
            "message": "Reconnecting...",
        })),
        Step::UnknownLine => Some(json!({ "sessionUpdate": "plan", "entries": [] })),
        Step::Usage {
            input,
            output,
            cached,
        } => {
            let mut upd = json!({
                "sessionUpdate": "usage_update",
                "inputTokens": input,
                "outputTokens": output,
            });
            if let Some(cached) = cached {
                upd["cachedInputTokens"] = json!(cached);
            }
            Some(upd)
        }
        _ => acp_tool_update(step, n),
    }
}

fn acp_tool_update(step: &Step, n: usize) -> Option<Value> {
    let id = format!("acp_call_{n}");
    match step {
        Step::ToolUse { name, target } => Some(json!({
            "sessionUpdate": "tool_call", "toolCallId": id,
            "title": name, "rawInput": { "command": target },
        })),
        Step::RunToolCalled(tool) => Some(json!({
            "sessionUpdate": "tool_call", "toolCallId": id,
            "title": tool.called(ToolNaming::McpPrefixed), "rawInput": {},
        })),
        Step::ReadFile(path) => Some(acp_file_call(&id, "read", "Read", path)),
        Step::EditFile(path) => Some(acp_file_call(&id, "edit", "Edit", path)),
        Step::WriteFile(path) => Some(acp_file_call(&id, "write", "Write", path)),
        Step::OtherMcp { server, tool } => Some(json!({
            "sessionUpdate": "tool_call", "toolCallId": id,
            "title": format!("mcp__{server}__{tool}"), "rawInput": {},
        })),
        _ => None,
    }
}

fn acp_file_call(id: &str, kind: &str, title: &str, path: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "kind": kind,
        "title": title,
        "locations": [{ "path": path }],
    })
}
