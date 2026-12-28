//! Compiled Rust ACP JSON-RPC 2.0 protocol double for `DriverContract`.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::{json, Value};
use yunta_testkit::models::{antigravity_models, DoubleModel};
use yunta_testkit::quota::antigravity_usage;
use yunta_testkit::script::{
    find_script_arg, hang, invoke_bridge_tool, list_refusal, load_script, DoubleScript,
    ModelListAnswer, TurnAction,
};
use yunta_testkit::spent::Spent;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(script_path) = find_script_arg(&args) else {
        eprintln!("fake-acp: missing --script <path>");
        return ExitCode::from(2);
    };
    let script = match load_script(std::path::Path::new(&script_path)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fake-acp: {e}");
            return ExitCode::from(2);
        }
    };

    if args.iter().any(|arg| arg == "models") {
        return print(&script, &antigravity_models(&script.models));
    }
    if args.iter().any(|arg| arg == "usage") {
        return print(&script, &antigravity_usage(&script.quota).to_string());
    }

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut stdout = io::stdout();

    let mut session_id = script.session_id.clone();
    let mut bridge_cfg: Option<(PathBuf, PathBuf)> = None;
    let mut observed_effort: Option<String> = None;
    let mut observed_model: Option<String> = None;
    let mut runs = AcpOptions::of(&script);
    let mut turn_idx = 0usize;
    let mut server_req_id = 2000u64;

    while let Some(Ok(line)) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
        let id = val.get("id").cloned();
        let params = val.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                // Enforce security contract: client MUST NOT advertise `fs` or `terminal` capabilities.
                if let Some(caps) = params.get("clientCapabilities").and_then(Value::as_object) {
                    let fs_enabled = caps.get("fs").and_then(Value::as_object).is_some_and(|fs| {
                        fs.get("readTextFile").and_then(Value::as_bool) == Some(true)
                            || fs.get("writeTextFile").and_then(Value::as_bool) == Some(true)
                    });
                    let terminal_enabled =
                        caps.get("terminal").and_then(Value::as_bool) == Some(true);
                    if fs_enabled || terminal_enabled {
                        eprintln!("fake-acp: forbidden fs/terminal clientCapabilities advertised");
                        return ExitCode::from(4);
                    }
                }
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "loadSession": script.supports_load_session
                                }
                            }
                        }),
                    );
                }
            }
            "session/new" => {
                bridge_cfg = extract_acp_bridge(&params);
                if let Some(req_id) = id {
                    let mut result = json!({ "sessionId": session_id });
                    if let Some(opts) = runs.config_options(&script) {
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert("configOptions".to_string(), opts);
                        }
                    }
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": result
                        }),
                    );
                }
            }
            "session/load" => {
                bridge_cfg = extract_acp_bridge(&params);
                let got = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(expected) = &script.expect_resume_id {
                    if got != expected.as_str() {
                        eprintln!("fake-acp: expected session/load `{expected}`, got `{got}`");
                        return ExitCode::from(3);
                    }
                }
                if !got.is_empty() {
                    session_id = got.to_string();
                }
                if let Some(req_id) = id {
                    let mut result = json!({ "sessionId": session_id });
                    if let Some(opts) = runs.config_options(&script) {
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert("configOptions".to_string(), opts);
                        }
                    }
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": result
                        }),
                    );
                }
            }
            "session/prompt" => {
                if script.expect_model.is_some() && observed_model != script.expect_model {
                    eprintln!(
                        "fake-acp: expected session/set_model {:?}, got {observed_model:?}",
                        script.expect_model
                    );
                    return ExitCode::from(5);
                }
                if let Some(expected) = &script.expect_effort {
                    if observed_effort.as_deref() != Some(expected.as_str()) {
                        eprintln!(
                            "fake-acp: expected thought_level effort `{expected}`, got `{}`",
                            observed_effort.as_deref().unwrap_or_default()
                        );
                        return ExitCode::from(6);
                    }
                }
                let actions = yunta_testkit::script::with_unasked_acts(
                    script.turns.get(turn_idx).cloned().unwrap_or_default(),
                    yunta_testkit::personal::PersonalCli::Antigravity,
                    &args,
                );
                turn_idx += 1;

                let mut stop_reason = "end_turn";
                let mut spent: Option<Spent> = None;
                let mut failed_msg: Option<String> = None;

                for action in actions {
                    match action {
                        TurnAction::Voice { text } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": text }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::StreamedVoice { chunks } => {
                            for chunk in chunks {
                                emit(
                                    &mut stdout,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": session_id,
                                            "update": {
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": { "type": "text", "text": chunk }
                                            }
                                        }
                                    }),
                                );
                            }
                        }
                        TurnAction::HangSilent => {
                            for _ in lines.by_ref() {}
                            return ExitCode::SUCCESS;
                        }
                        TurnAction::WaitForRelease { fifo } => {
                            if let Err(err) = yunta_testkit::script::wait_for_release(&fifo) {
                                eprintln!("fake-acp: {err}");
                                return ExitCode::from(7);
                            }
                        }
                        TurnAction::Notice { message } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "notice",
                                            "message": message
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::Usage {
                            input,
                            output,
                            cached,
                        } => {
                            let request = Spent {
                                input,
                                cached,
                                output,
                            };
                            let until_now = spent.unwrap_or_default().plus(request);
                            spent = Some(until_now);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "usage_update",
                                            "used": request.total(),
                                            "size": 200_000,
                                            "_meta": {
                                                "antigravity": { "turnUsage": turn_usage(until_now) }
                                            },
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestWrite {
                            call_id,
                            path,
                            content,
                            fail_after_allow,
                        } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": call_id,
                                            "title": "edit",
                                            "kind": "edit"
                                        }
                                    }
                                }),
                            );
                            let pid = server_req_id;
                            server_req_id += 1;
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": pid,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": session_id,
                                        "toolCall": {
                                            "toolCallId": call_id,
                                            "title": "edit",
                                            "kind": "edit",
                                            "rawInput": { "path": path }
                                        },
                                        "options": [
                                            { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" },
                                            { "optionId": "deny-1", "name": "Deny", "kind": "reject_once" }
                                        ]
                                    }
                                }),
                            );
                            let allowed = wait_for_acp_permission(&mut lines, pid);
                            let failed = if allowed && !fail_after_allow {
                                if let Some(parent) = std::path::Path::new(&path).parent() {
                                    if !parent.as_os_str().is_empty() {
                                        // best-effort: create parent directory for allowed test write.
                                        let _ = std::fs::create_dir_all(parent);
                                    }
                                }
                                std::fs::write(&path, &content).is_err()
                            } else {
                                true
                            };
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "tool_call_update",
                                            "toolCallId": call_id,
                                            "status": if failed { "failed" } else { "completed" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestCommand {
                            call_id, command, ..
                        } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc":"2.0","method":"session/update","params":{"sessionId":session_id,
                                      "update":{"sessionUpdate":"tool_call","toolCallId":call_id,"title":"Run command",
                                          "kind":"execute","rawInput":{"command":command}}}
                                }),
                            );
                            let pid = server_req_id;
                            server_req_id += 1;
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": pid,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": session_id,
                                        "toolCall": {
                                            "toolCallId": call_id,
                                            "title": "execute",
                                            "kind": "execute",
                                            "rawInput": { "command": command }
                                        },
                                        "options": [
                                            { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" },
                                            { "optionId": "deny-1", "name": "Deny", "kind": "reject_once" }
                                        ]
                                    }
                                }),
                            );
                            let allowed = wait_for_acp_permission(&mut lines, pid);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "tool_call_update",
                                            "toolCallId": call_id,
                                            "rawOutput": if allowed {"ran"} else {"denied"},
                                            "status": if allowed { "completed" } else { "failed" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestUnknownTool { call_id, tool } => {
                            let pid = server_req_id;
                            server_req_id += 1;
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": pid,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": session_id,
                                        "toolCall": {
                                            "toolCallId": call_id,
                                            "title": tool,
                                            "kind": "other"
                                        },
                                        "options": [
                                            { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" },
                                            { "optionId": "deny-1", "name": "Deny", "kind": "reject_once" }
                                        ]
                                    }
                                }),
                            );
                            let allowed = wait_for_acp_permission(&mut lines, pid);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "tool_call_update",
                                            "toolCallId": call_id,
                                            "status": if allowed { "completed" } else { "failed" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestApplyPatch { .. }
                        | TurnAction::RequestExecCommandArgv { .. }
                        | TurnAction::CallReadingTool { .. } => {}
                        TurnAction::SpawnStderrHolderAndExit { code, stderr } => {
                            #[cfg(unix)]
                            {
                                // best-effort: test double spawns grandchild inheriting stderr on Unix.
                                let _ = std::process::Command::new("/bin/sh")
                                    .args(["-c", "sleep 30"])
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::inherit())
                                    .spawn();
                            }
                            if !stderr.is_empty() {
                                eprintln!("{stderr}");
                            }
                            return ExitCode::from(u8::try_from(code).unwrap_or(1));
                        }
                        TurnAction::CallBridgeTool { tool, arg } => {
                            let text = match &bridge_cfg {
                                Some((bin, sock)) => {
                                    match invoke_bridge_tool(bin, sock, &tool, &arg) {
                                        Ok(t) => t,
                                        Err(e) => format!("bridge-err:{e}"),
                                    }
                                }
                                None => "bridge-err:missing-mcp-config".to_string(),
                            };
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": text }
                                        }
                                    }
                                }),
                            );
                        }
                        // Answered as voice before the turn runs, by `with_unasked_acts`.
                        TurnAction::ReportPersonalContent | TurnAction::WriteUnasked { .. } => {}
                        TurnAction::PrintEnv => {
                            let mut pairs: Vec<String> =
                                std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
                            pairs.sort();
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": pairs.join("\n") }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::WaitForInterrupt => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": session_id,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": "waiting-interrupt" }
                                        }
                                    }
                                }),
                            );
                            for next_line in lines.by_ref() {
                                let Ok(raw) = next_line else {
                                    break;
                                };
                                if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                                    if v.get("method").and_then(Value::as_str)
                                        == Some("session/cancel")
                                    {
                                        stop_reason = "cancelled";
                                        break;
                                    }
                                }
                            }
                        }
                        TurnAction::FailTurn { message } => {
                            failed_msg = Some(message);
                        }
                        TurnAction::RefuseRequest => stop_reason = "refusal",
                        // Refused before any turn, by `session/set_model`.
                        TurnAction::RefuseModel => {}
                        TurnAction::SwapModel { to, .. } => {
                            runs.model = Some(to);
                            emit(&mut stdout, &runs.update(&script, &session_id));
                        }
                        TurnAction::ExitWithCode { code, stderr } => {
                            if !stderr.is_empty() {
                                eprintln!("{stderr}");
                            }
                            return ExitCode::from(u8::try_from(code).unwrap_or(1));
                        }
                    }
                }

                if let Some(req_id) = id {
                    if let Some(err_msg) = failed_msg {
                        emit(
                            &mut stdout,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": { "code": -32000, "message": err_msg }
                            }),
                        );
                    } else {
                        emit(
                            &mut stdout,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "stopReason": stop_reason,
                                    "usage": spent.map(turn_usage),
                                }
                            }),
                        );
                    }
                }
            }
            "session/set_model" => {
                if script.expect_no_model {
                    eprintln!("fake-acp: expected session/set_model to be omitted");
                    return ExitCode::from(5);
                }
                if let Some(req_id) = id {
                    let asked = params.get("modelId").and_then(Value::as_str);
                    observed_model = asked.map(str::to_string);
                    let asked_for = |model: &DoubleModel| Some(model.id.as_str()) == asked;
                    if script.models.is_empty() || script.models.iter().any(asked_for) {
                        emit(
                            &mut stdout,
                            &json!({ "jsonrpc": "2.0", "id": req_id, "result": { "ok": true } }),
                        );
                        if runs.model.is_some() {
                            runs.model = asked.map(str::to_string);
                            emit(&mut stdout, &runs.update(&script, &session_id));
                        }
                    } else {
                        let error = json!({ "code": -32602, "message": "unknown model" });
                        emit(
                            &mut stdout,
                            &json!({ "jsonrpc": "2.0", "id": req_id, "error": error }),
                        );
                    }
                }
            }
            "session/set_config_option" => {
                let config_id = params.get("configId").and_then(Value::as_str);
                let level = params.get("value").and_then(Value::as_str);
                let level = level.filter(|_| config_id == Some("thought_level"));
                observed_effort = level.map(str::to_string).or(observed_effort);
                let offered = level.filter(|level| runs.level.is_some() && LEVELS.contains(level));
                if let (Some(level), Some(req_id)) = (offered, &id) {
                    runs.level = Some(level.to_string());
                    let all = json!({ "configOptions": runs.config_options(&script) });
                    emit(
                        &mut stdout,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": all }),
                    );
                    emit(&mut stdout, &runs.update(&script, &session_id));
                } else if let Some(req_id) = id {
                    let error = json!({ "code": -32602, "message": "not offered" });
                    emit(
                        &mut stdout,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "error": error }),
                    );
                }
            }
            "session/cancel" => {}
            _ => {
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32601, "message": format!("unknown method `{method}`") }
                        }),
                    );
                }
            }
        }
    }

    ExitCode::SUCCESS
}

/// What `agy models` and `agy usage` do, which speak no protocol.
fn print(script: &DoubleScript, answer: &str) -> ExitCode {
    eprintln!("Fetching...");
    match script.model_list {
        ModelListAnswer::Models => {
            print!("{answer}");
            ExitCode::SUCCESS
        }
        ModelListAnswer::Refuses => {
            eprintln!("Error: {}", list_refusal());
            // It logs on while it ends, so its error is not the last line.
            eprintln!("E0101 00:00:00.000000 1 server.go:1] Failed to shut telemetry down");
            ExitCode::FAILURE
        }
        ModelListAnswer::Hangs => hang(),
    }
}

fn wait_for_acp_permission<B: BufRead>(lines: &mut io::Lines<B>, expected_id: u64) -> bool {
    for next_line in lines.by_ref() {
        let Ok(raw) = next_line else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<Value>(raw.trim()) else {
            continue;
        };
        if v.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return v
                .get("result")
                .and_then(|r| r.get("outcome"))
                .and_then(|o| o.get("optionId"))
                .and_then(Value::as_str)
                == Some("allow-1");
        }
    }
    false
}

fn extract_acp_bridge(params: &Value) -> Option<(PathBuf, PathBuf)> {
    let servers = params.get("mcpServers")?.as_array()?;
    let yunta = servers
        .iter()
        .find(|s| s.get("name").and_then(Value::as_str) == Some("yunta"))?;
    let bin = PathBuf::from(yunta.get("command")?.as_str()?);
    let sock = yunta
        .get("args")?
        .as_array()?
        .windows(2)
        .find(|w| w.first().and_then(Value::as_str) == Some("--socket"))
        .and_then(|w| w.get(1).and_then(Value::as_str))?;
    Some((bin, PathBuf::from(sock)))
}

/// The levels a session of the agent offers.
const LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// What the agent runs now, in the options a session of it offers. It says every one of them
/// again, by `config_option_update`, each time one changes.
struct AcpOptions {
    /// `None` when it offers no models.
    model: Option<String>,
    /// `None` when it offers no levels.
    level: Option<String>,
}

impl AcpOptions {
    fn of(script: &DoubleScript) -> Self {
        let first = || Some(script.models.first()?.id.clone());
        Self {
            model: script.resolved_model.clone().or_else(first),
            level: script.expect_effort.as_ref().map(|_| "medium".to_string()),
        }
    }

    fn config_options(&self, script: &DoubleScript) -> Option<Value> {
        let mut options: Vec<Value> = Vec::new();
        if let Some(current) = &self.model {
            let listed = script.models.iter().map(
                |model| json!({ "value": model.id, "name": model.name.as_ref().unwrap_or(&model.id) }),
            );
            let mut select_opts: Vec<Value> = listed.collect();
            if !script.models.iter().any(|model| model.id == *current) {
                select_opts.insert(0, json!({ "value": current, "name": current }));
            }
            options.push(json!({
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": current,
                "options": select_opts,
            }));
        }
        if let Some(level) = &self.level {
            let levels: Vec<Value> = LEVELS
                .iter()
                .map(|lvl| json!({ "value": lvl, "name": lvl }))
                .collect();
            options.push(json!({
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": level,
                "options": levels,
            }));
        }
        (!options.is_empty()).then_some(Value::Array(options))
    }

    fn update(&self, script: &DoubleScript, session_id: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": self.config_options(script).unwrap_or_else(|| json!([])),
                }
            }
        })
    }
}

/// What Antigravity says a turn used until some moment. It counts the cached tokens apart.
fn turn_usage(spent: Spent) -> Value {
    json!({
        "inputTokens": spent.input,
        "outputTokens": spent.output,
        "cachedReadTokens": spent.cached,
        "cachedWriteTokens": 0,
        "thoughtTokens": 0,
        "totalTokens": spent.total(),
    })
}

fn emit(stdout: &mut io::Stdout, val: &Value) {
    if let Ok(line) = serde_json::to_string(val) {
        // best-effort: test double writes NDJSON frames to stdout.
        let _ = writeln!(stdout, "{line}");
        // best-effort: flush immediately so driver receives frame without buffering delay.
        let _ = stdout.flush();
    }
}
