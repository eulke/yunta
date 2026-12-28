//! Compiled Rust Claude Code `stream-json` protocol double for `DriverContract`.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::{json, Value};
use yunta_testkit::models::{claude_initialize, claude_settings};
use yunta_testkit::quota::claude_usage;
use yunta_testkit::script::{
    find_script_arg, hang, home, invoke_bridge_tool, list_refusal, load_script, DoubleScript,
    KeptConversation, ModelListAnswer, TurnAction,
};
use yunta_testkit::spent::Spent;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(script_path) = find_script_arg(&args) else {
        eprintln!("fake-claude: missing --script <path>");
        return ExitCode::from(2);
    };
    let script = match load_script(std::path::Path::new(&script_path)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fake-claude: {e}");
            return ExitCode::from(2);
        }
    };

    // Check `--resume` if expected by the script.
    let resume_arg = args
        .windows(2)
        .find(|w| w.first().map(String::as_str) == Some("--resume"))
        .and_then(|w| w.get(1).cloned());
    if let Some(expected) = &script.expect_resume_id {
        if resume_arg.as_deref() != Some(expected.as_str()) {
            eprintln!(
                "fake-claude: expected --resume `{expected}`, got `{}`",
                resume_arg.unwrap_or_default()
            );
            return ExitCode::from(3);
        }
    }

    // Check `--model` omission when requested by the script.
    let model_arg = args
        .windows(2)
        .find(|w| w.first().map(String::as_str) == Some("--model"))
        .and_then(|w| w.get(1).cloned());
    if script.expect_no_model && (model_arg.is_some() || args.iter().any(|a| a == "--model")) {
        eprintln!(
            "fake-claude: expected --model to be omitted, got `{}`",
            model_arg.unwrap_or_default()
        );
        return ExitCode::from(5);
    }

    if let Some(expected) = &script.expect_model {
        if model_arg.as_ref() != Some(expected) {
            eprintln!("fake-claude: expected --model `{expected}`, got {model_arg:?}");
            return ExitCode::from(5);
        }
    }

    // Check `--effort` when expected by the script.
    let effort_arg = args
        .windows(2)
        .find(|w| w.first().map(String::as_str) == Some("--effort"))
        .and_then(|w| w.get(1).cloned());
    if let Some(expected) = &script.expect_effort {
        if effort_arg.as_deref() != Some(expected.as_str()) {
            eprintln!(
                "fake-claude: expected --effort `{expected}`, got `{}`",
                effort_arg.unwrap_or_default()
            );
            return ExitCode::from(6);
        }
    }

    // The tools the launch leaves the CLI; without the flag, all of them.
    let tools: Option<Vec<String>> = args
        .windows(2)
        .find(|w| w.first().map(String::as_str) == Some("--tools"))
        .and_then(|w| w.get(1))
        .map(|list| list.split(',').map(str::to_string).collect());
    let has_tool = |name: &str| {
        tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|tool| tool == name))
    };

    // Parse `--mcp-config <path>` to extract the session-bridge command & socket.
    let bridge_cfg = parse_claude_mcp_bridge(&args);

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut stdout = io::stdout();

    let session_id = resume_arg.unwrap_or_else(|| script.session_id.clone());
    let mut session_model = script.resolved_model.clone();

    let kept = KeptConversation::at(
        home().join(format!(".claude/projects/tree/{session_id}.jsonl")),
        script.keeps,
        args.iter().any(|a| a == "--no-session-persistence"),
    );

    let mut turn_idx = 0usize;
    let mut req_counter = 1u64;
    let mut message_counter = 0u64;
    let mut spent: BTreeMap<String, Spent> = BTreeMap::new();

    while let Some(Ok(line)) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) == Some("control_request") {
            if let Some(reply) = answer_control_request(&val, &script) {
                emit(&mut stdout, &reply);
            }
            continue;
        }
        if val.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        kept.note(trimmed);

        let actions = yunta_testkit::script::with_unasked_acts(
            script.turns.get(turn_idx).cloned().unwrap_or_default(),
            yunta_testkit::personal::PersonalCli::ClaudeCode,
            &args,
        );
        let actions = yunta_testkit::script::citing_a_source_of(trimmed, actions);
        turn_idx += 1;
        let mut answering_model = session_model.clone();

        let mut init_frame = json!({
            "type": "system",
            "subtype": "init",
            "session_id": session_id,
            "apiKeySource": if script.on_a_key { "ANTHROPIC_API_KEY" } else { "none" },
        });
        name_model(&mut init_frame, session_model.as_deref());
        emit(&mut stdout, &init_frame);

        let mut interrupted = false;
        let mut failed_msg: Option<String> = None;
        let mut refused: Option<String> = None;
        let mut of_turn = Spent::default();

        for action in actions {
            match action {
                TurnAction::Voice { text } => {
                    kept.note(&text);
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": text }]
                                }
                            }),
                        ),
                    );
                }
                TurnAction::StreamedVoice { chunks } => {
                    let mut message = json!({ "role": "assistant", "content": [] });
                    name_model(&mut message, answering_model.as_deref());
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "stream_event",
                            "session_id": session_id,
                            "parent_tool_use_id": null,
                            "event": { "type": "message_start", "message": message }
                        }),
                    );
                    let mut full = String::new();
                    for chunk in chunks {
                        full.push_str(&chunk);
                        emit(
                            &mut stdout,
                            &json!({
                                "type": "stream_event",
                                "session_id": session_id,
                                "event": {
                                    "type": "content_block_delta",
                                    "delta": { "type": "text_delta", "text": chunk }
                                }
                            }),
                        );
                    }
                    kept.note(&full);
                    // Real Claude CLI with `--include-partial-messages` also emits the full
                    // `assistant` message frame after the stream deltas; the driver must deduplicate it.
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": full }]
                                }
                            }),
                        ),
                    );
                }
                TurnAction::HangSilent => {
                    for _ in lines.by_ref() {}
                    return ExitCode::SUCCESS;
                }
                TurnAction::WaitForRelease { fifo } => {
                    if let Err(err) = yunta_testkit::script::wait_for_release(&fifo) {
                        eprintln!("fake-claude: {err}");
                        return ExitCode::from(7);
                    }
                }
                TurnAction::Notice { message } => {
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "notice",
                            "message": message,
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
                    of_turn = of_turn.plus(request);
                    if let Some(model) = &answering_model {
                        let known = spent.entry(model.clone()).or_default();
                        *known = known.plus(request);
                    }
                    message_counter += 1;
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "id": format!("msg-{message_counter}"),
                                    "role": "assistant",
                                    "content": [],
                                    "usage": api_usage(request),
                                }
                            }),
                        ),
                    );
                }
                TurnAction::RequestWrite {
                    call_id,
                    path,
                    content,
                    fail_after_allow,
                } => {
                    if !has_tool("Write") {
                        refuse_missing_tool(&mut stdout, &session_id, &call_id, "Write");
                        continue;
                    }
                    let req_id = format!("req-{req_counter}");
                    req_counter += 1;
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "type": "tool_use",
                                        "id": call_id,
                                        "name": "Write",
                                        "input": { "file_path": path, "content": content }
                                    }]
                                }
                            }),
                        ),
                    );
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "control_request",
                            "request_id": req_id,
                            "request": {
                                "subtype": "can_use_tool",
                                "tool_name": "Write",
                                "tool_use_id": call_id,
                                "input": { "file_path": path, "content": content }
                            }
                        }),
                    );
                    let allowed = wait_for_control_allow(&mut lines, &req_id);
                    let is_error = if allowed && !fail_after_allow {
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
                            "type": "user",
                            "session_id": session_id,
                            "message": {
                                "role": "user",
                                "content": [{
                                    "type": "tool_result",
                                    "tool_use_id": call_id,
                                    "is_error": is_error,
                                    "content": if is_error { "denied or failed" } else { "written" }
                                }]
                            }
                        }),
                    );
                }
                TurnAction::RequestCommand {
                    call_id,
                    command,
                    disable_sandbox,
                } => {
                    if !has_tool("Bash") {
                        refuse_missing_tool(&mut stdout, &session_id, &call_id, "Bash");
                        continue;
                    }
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type":"assistant","session_id":session_id,
                                "message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash","id":call_id,"input":{"command":command}}]}
                            }),
                        ),
                    );
                    let req_id = format!("req-{req_counter}");
                    req_counter += 1;
                    let input = if disable_sandbox {
                        json!({ "command": command, "dangerouslyDisableSandbox": true })
                    } else {
                        json!({ "command": command })
                    };
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "control_request",
                            "request_id": req_id,
                            "request": {
                                "subtype": "can_use_tool",
                                "tool_name": "Bash",
                                "tool_use_id": call_id,
                                "input": input,
                            }
                        }),
                    );
                    let allowed = wait_for_control_allow(&mut lines, &req_id);
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "user",
                            "session_id": session_id,
                            "message": {
                                "role": "user",
                                "content": [{
                                    "type": "tool_result",
                                    "tool_use_id": call_id,
                                    "is_error": !allowed,
                                    "content": if allowed { "ran" } else { "denied" }
                                }]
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
                TurnAction::RequestUnknownTool { call_id, tool } => {
                    let req_id = format!("req-{req_counter}");
                    req_counter += 1;
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "control_request",
                            "request_id": req_id,
                            "request": {
                                "subtype": "can_use_tool",
                                "tool_name": tool,
                                "tool_use_id": call_id,
                                "input": {},
                            }
                        }),
                    );
                    let allowed = wait_for_control_allow(&mut lines, &req_id);
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "user",
                            "session_id": session_id,
                            "message": {
                                "role": "user",
                                "content": [{
                                    "type": "tool_result",
                                    "tool_use_id": call_id,
                                    "is_error": !allowed,
                                    "content": if allowed { "ok" } else { "denied" }
                                }]
                            }
                        }),
                    );
                }
                TurnAction::CallBridgeTool { tool, arg } => {
                    let text = match &bridge_cfg {
                        Some((bin, sock)) => match invoke_bridge_tool(bin, sock, &tool, &arg) {
                            Ok(t) => t,
                            Err(e) => format!("bridge-err:{e}"),
                        },
                        None => "bridge-err:missing-mcp-config".to_string(),
                    };
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": text }]
                                }
                            }),
                        ),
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
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": pairs.join("\n") }]
                                }
                            }),
                        ),
                    );
                }
                TurnAction::WaitForInterrupt => {
                    // Signal readiness with a voice delta, then wait for interrupt control_request.
                    emit(
                        &mut stdout,
                        &said_by(
                            answering_model.as_deref(),
                            json!({
                                "type": "assistant",
                                "session_id": session_id,
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": "waiting-interrupt" }]
                                }
                            }),
                        ),
                    );
                    for next_line in lines.by_ref() {
                        let Ok(raw) = next_line else {
                            break;
                        };
                        if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                            if v.get("type").and_then(Value::as_str) == Some("control_request")
                                && v.get("request")
                                    .and_then(|r| r.get("subtype"))
                                    .and_then(Value::as_str)
                                    == Some("interrupt")
                            {
                                interrupted = true;
                                break;
                            }
                        }
                    }
                }
                TurnAction::FailTurn { message } => {
                    failed_msg = Some(message);
                }
                TurnAction::RefuseModel => {
                    let words = "It is not a model you can use.";
                    emit(
                        &mut stdout,
                        &json!({
                            "type": "assistant",
                            "session_id": session_id,
                            "error": "model_not_found",
                            "message": {
                                "role": "assistant",
                                "model": "<synthetic>",
                                "content": [{ "type": "text", "text": words }]
                            }
                        }),
                    );
                    failed_msg = Some(words.to_string());
                }
                TurnAction::RefuseRequest => {
                    refused = Some(refuse_request(
                        &mut stdout,
                        &session_id,
                        session_model.as_deref(),
                    ));
                    break;
                }
                TurnAction::SwapModel { trigger, .. }
                    if trigger.as_deref() == Some("refusal")
                        && std::env::var_os("CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK").is_some() =>
                {
                    refused = Some(refuse_request(
                        &mut stdout,
                        &session_id,
                        session_model.as_deref(),
                    ));
                    break;
                }
                TurnAction::SwapModel { to, trigger } => {
                    let from = session_model.clone().unwrap_or_default();
                    if let Some(trigger) = trigger {
                        let flagged = trigger == "refusal";
                        let mut notice = json!({
                            "type": "system",
                            "subtype": "model_fallback",
                            "session_id": session_id,
                            "trigger": trigger,
                            "original_model": from,
                            "fallback_model": to,
                            "content": format!("Switched to {to} from {from}"),
                        });
                        if let Some(notice) = notice.as_object_mut().filter(|_| flagged) {
                            notice.insert("subtype".into(), json!("model_refusal_fallback"));
                            notice.insert("direction".into(), json!("retry"));
                            notice.insert("scope".into(), json!("session"));
                        }
                        emit(&mut stdout, &notice);
                        if flagged {
                            session_model = Some(to.clone());
                        }
                    }
                    answering_model = Some(to);
                }
                TurnAction::ExitWithCode { code, stderr } => {
                    if !stderr.is_empty() {
                        eprintln!("{stderr}");
                    }
                    return ExitCode::from(u8::try_from(code).unwrap_or(1));
                }
            }
        }

        let mut result = if let Some(words) = refused {
            json!({
                "type": "result",
                "subtype": "success",
                "is_error": true,
                "stop_reason": "refusal",
                "terminal_reason": "api_error",
                "session_id": session_id,
                "result": words,
            })
        } else if let Some(err_msg) = failed_msg {
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "session_id": session_id,
                "result": err_msg,
            })
        } else {
            json!({
                "type": "result",
                "subtype": if interrupted { "interrupted" } else { "success" },
                "is_error": false,
                "session_id": session_id,
                "result": "",
            })
        };
        if let Some(result) = result.as_object_mut() {
            result.insert("usage".into(), api_usage(of_turn));
            // It counts by model, so it says nothing of a model the script does not name.
            if !spent.is_empty() {
                result.insert("modelUsage".into(), model_usage(&spent));
            }
        }
        emit(&mut stdout, &result);
    }

    ExitCode::SUCCESS
}

/// Says that `model` does not take the request, because it is flagged as unsafe, and that no other
/// one does. Returns the words, which the end of the turn repeats.
fn refuse_request(stdout: &mut io::Stdout, session_id: &str, model: Option<&str>) -> String {
    let model = model.unwrap_or_default();
    let words = format!(
        "API Error: {model}'s safeguards flagged this message. Claude Code can't respond to this \
         message with {model}."
    );
    emit(
        stdout,
        &json!({
            "type": "system",
            "subtype": "model_refusal_no_fallback",
            "session_id": session_id,
            "original_model": model,
            "api_refusal_category": "cyber",
            "content": "",
        }),
    );
    emit(
        stdout,
        &json!({
            "type": "assistant",
            "session_id": session_id,
            "error": "invalid_request",
            "is_api_error_message": true,
            "message": {
                "role": "assistant",
                "model": "<synthetic>",
                "stop_reason": "refusal",
                "content": [{ "type": "text", "text": words }]
            }
        }),
    );
    words
}

/// What the CLI does with a call to a tool the launch did not give it: it refuses on its own and
/// asks nobody.
fn refuse_missing_tool(stdout: &mut io::Stdout, session_id: &str, call_id: &str, tool: &str) {
    emit(
        stdout,
        &json!({
            "type": "assistant",
            "session_id": session_id,
            "message": {
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": call_id, "name": tool, "input": {} }]
            }
        }),
    );
    emit(
        stdout,
        &json!({
            "type": "user",
            "session_id": session_id,
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "is_error": true,
                    "content": format!("No such tool available: {tool}")
                }]
            }
        }),
    );
}

fn wait_for_control_allow<B: BufRead>(lines: &mut io::Lines<B>, req_id: &str) -> bool {
    for next_line in lines.by_ref() {
        let Ok(raw) = next_line else {
            return false;
        };
        let Ok(v) = serde_json::from_str::<Value>(raw.trim()) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) == Some("control_response") {
            let resp = v.get("response");
            if resp
                .and_then(|r| r.get("request_id"))
                .and_then(Value::as_str)
                == Some(req_id)
            {
                return resp
                    .and_then(|r| r.get("response"))
                    .and_then(|inner| inner.get("behavior"))
                    .and_then(Value::as_str)
                    == Some("allow");
            }
        }
    }
    false
}

/// The `usage` of the API.
fn api_usage(spent: Spent) -> Value {
    json!({
        "input_tokens": spent.input,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": spent.cached,
        "output_tokens": spent.output,
    })
}

/// What the conversation used until now, by model.
fn model_usage(spent: &BTreeMap<String, Spent>) -> Value {
    let by_model = spent.iter().map(|(model, spent)| {
        let total = json!({
            "inputTokens": spent.input,
            "cacheCreationInputTokens": 0,
            "cacheReadInputTokens": spent.cached,
            "outputTokens": spent.output,
            "costUSD": spent.dollars(),
            "costBasis": "list",
        });
        (model.clone(), total)
    });
    Value::Object(by_model.collect())
}

/// What Claude Code answers to a control request, or `None` for one the double does not take.
fn answer_control_request(request: &Value, script: &DoubleScript) -> Option<Value> {
    let answer = match request.pointer("/request/subtype")?.as_str()? {
        "initialize" => claude_initialize(&script.models),
        "get_settings" => claude_settings(&script.models),
        "get_usage" if request.pointer("/request/skip_behaviors") == Some(&json!(true)) => {
            claude_usage(&script.quota)
        }
        // It reads the transcripts of the week first, for longer than anybody waits.
        "get_usage" => hang(),
        _ => return None,
    };
    let id = request.get("request_id")?;
    let response = match script.model_list {
        ModelListAnswer::Models => {
            json!({ "subtype": "success", "request_id": id, "response": answer })
        }
        ModelListAnswer::Refuses => {
            json!({ "subtype": "error", "request_id": id, "error": list_refusal() })
        }
        ModelListAnswer::Hangs => hang(),
    };
    Some(json!({ "type": "control_response", "response": response }))
}

fn parse_claude_mcp_bridge(args: &[String]) -> Option<(PathBuf, PathBuf)> {
    let cfg_path = args
        .windows(2)
        .find(|w| w.first().map(String::as_str) == Some("--mcp-config"))
        .and_then(|w| w.get(1))?;
    let raw = std::fs::read_to_string(cfg_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let yunta = val.get("mcpServers")?.get("yunta")?;
    let bin = PathBuf::from(yunta.get("command")?.as_str()?);
    let sock = yunta
        .get("args")?
        .as_array()?
        .windows(2)
        .find(|w| w.first().and_then(Value::as_str) == Some("--socket"))
        .and_then(|w| w.get(1).and_then(Value::as_str))?;
    Some((bin, PathBuf::from(sock)))
}

/// `frame`, an answer of the main thread, named as the work of `model`.
fn said_by(model: Option<&str>, mut frame: Value) -> Value {
    if let Some(message) = frame.get_mut("message") {
        name_model(message, model);
    }
    if let Some(frame) = frame.as_object_mut() {
        frame.insert("parent_tool_use_id".into(), Value::Null);
    }
    frame
}

/// Writes `model` in `frame`, when the script says which one it is.
fn name_model(frame: &mut Value, model: Option<&str>) {
    if let (Some(frame), Some(model)) = (frame.as_object_mut(), model) {
        frame.insert("model".into(), json!(model));
    }
}

fn emit(stdout: &mut io::Stdout, val: &Value) {
    if let Ok(line) = serde_json::to_string(val) {
        // best-effort: test double writes NDJSON frames to stdout.
        let _ = writeln!(stdout, "{line}");
        // best-effort: flush immediately so driver receives frame without buffering delay.
        let _ = stdout.flush();
    }
}
