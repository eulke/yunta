//! Compiled Rust Codex `app-server --stdio` JSON-RPC protocol double for `DriverContract`.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use serde_json::{json, Value};
use yunta_testkit::models::{codex_config, codex_model_list};
use yunta_testkit::quota::{codex_account, codex_rate_limits};
use yunta_testkit::script::{
    codex_model_provider, find_script_arg, hang, home, invoke_bridge_tool, list_refusal,
    load_script, KeptConversation, ModelListAnswer, TurnAction,
};
use yunta_testkit::spent::Spent;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(script_path) = find_script_arg(&args) else {
        eprintln!("fake-codex: missing --script <path>");
        return ExitCode::from(2);
    };
    let script = match load_script(std::path::Path::new(&script_path)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fake-codex: {e}");
            return ExitCode::from(2);
        }
    };

    let bridge_cfg = parse_codex_mcp_bridge(&args);

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut stdout = io::stdout();

    let mut thread_id = script.session_id.clone();
    let mut turn_idx = 0usize;
    let mut server_req_id = 1000u64;
    let mut spent = Spent::default();
    let codex_home =
        std::env::var_os("CODEX_HOME").map_or_else(|| home().join(".codex"), PathBuf::from);
    let keep = |thread: &str, ephemeral: bool| {
        KeptConversation::at(
            codex_home.join(format!("sessions/{thread}.jsonl")),
            script.keeps,
            ephemeral,
        )
    };
    let mut kept = keep(&thread_id, false);
    // A thread that never asks refuses what its sandbox forbids on its own.
    let mut asks = true;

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
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "serverInfo": { "name": "fake-codex", "version": "0.1.0" } }
                        }),
                    );
                }
            }
            "initialized" => {}
            "skills/extraRoots/set" => {
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "ok": true }
                        }),
                    );
                }
            }
            "model/list" => {
                if let Some(req_id) = id {
                    match script.model_list {
                        ModelListAnswer::Models => {}
                        ModelListAnswer::Refuses => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": { "code": -32000, "message": list_refusal() }
                                }),
                            );
                            continue;
                        }
                        ModelListAnswer::Hangs => hang(),
                    }
                    if script.expect_codex_config_readable {
                        let cfg_path = std::env::var("CODEX_HOME")
                            .map(|h| PathBuf::from(h).join("config.toml"))
                            .or_else(|_| {
                                std::env::var("HOME")
                                    .map(|h| PathBuf::from(h).join(".codex/config.toml"))
                            })
                            .unwrap_or_else(|_| PathBuf::from(".codex/config.toml"));
                        if std::fs::read_to_string(&cfg_path).is_err() {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "error": {
                                        "code": -32001,
                                        "message": format!("cannot read {}", cfg_path.display())
                                    }
                                }),
                            );
                            continue;
                        }
                    }
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": codex_model_list(&script.models),
                        }),
                    );
                }
            }
            "account/read" => {
                if let Some(req_id) = id {
                    let result = codex_account(script.on_a_key);
                    emit(
                        &mut stdout,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": result }),
                    );
                }
            }
            "account/rateLimits/read" => {
                if let Some(req_id) = id {
                    let mut answer = match script.model_list {
                        ModelListAnswer::Models => {
                            json!({ "result": codex_rate_limits(&script.quota) })
                        }
                        ModelListAnswer::Refuses => {
                            json!({ "error": { "code": -32000, "message": list_refusal() } })
                        }
                        ModelListAnswer::Hangs => hang(),
                    };
                    if let Some(answer) = answer.as_object_mut() {
                        answer.insert("jsonrpc".into(), json!("2.0"));
                        answer.insert("id".into(), req_id);
                    }
                    emit(&mut stdout, &answer);
                }
            }
            "config/read" => {
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": codex_config(&script.models),
                        }),
                    );
                }
            }
            "thread/start" => {
                if let Some(expected) = &script.expect_model {
                    let got = params.get("model").and_then(Value::as_str);
                    if got != Some(expected.as_str()) {
                        eprintln!(
                            "fake-codex: expected thread/start model `{expected}`, got {got:?}"
                        );
                        return ExitCode::from(5);
                    }
                }
                if script.expect_no_model && params.get("model").is_some() {
                    eprintln!(
                        "fake-codex: expected thread/start without `model`, got `{}`",
                        params.get("model").unwrap_or(&Value::Null)
                    );
                    return ExitCode::from(5);
                }
                let asked = |field: &str| params.get(field).and_then(Value::as_bool) == Some(true);
                kept = keep(&thread_id, asked("ephemeral"));
                asks = params.get("approvalPolicy").and_then(Value::as_str) != Some("never");
                if let Some(req_id) = id {
                    let mut result = json!({
                        "thread": { "id": thread_id },
                        "modelProvider": codex_model_provider(&args),
                        "isolatedDynamicTools": asked("isolatedDynamicTools"),
                    });
                    if let Some(model) = &script.resolved_model {
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert("model".to_string(), json!(model));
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
            "thread/resume" => {
                if let Some(expected) = &script.expect_model {
                    let got = params.get("model").and_then(Value::as_str);
                    if got != Some(expected.as_str()) {
                        eprintln!(
                            "fake-codex: expected thread/resume model `{expected}`, got {got:?}"
                        );
                        return ExitCode::from(5);
                    }
                }
                if script.expect_no_model && params.get("model").is_some() {
                    eprintln!(
                        "fake-codex: expected thread/resume without `model`, got `{}`",
                        params.get("model").unwrap_or(&Value::Null)
                    );
                    return ExitCode::from(5);
                }
                if params.get("approvalPolicy").and_then(Value::as_str) != Some("on-request") {
                    eprintln!(
                        "fake-codex: expected thread/resume `approvalPolicy: on-request`, got `{}`",
                        params.get("approvalPolicy").unwrap_or(&Value::Null)
                    );
                    return ExitCode::from(7);
                }
                if let Some(expected) = &script.expect_effort {
                    let got = params.get("effort").and_then(Value::as_str);
                    if got != Some(expected.as_str()) {
                        eprintln!(
                            "fake-codex: expected thread/resume effort `{expected}`, got `{}`",
                            got.unwrap_or_default()
                        );
                        return ExitCode::from(6);
                    }
                }
                let got = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                if let Some(expected) = &script.expect_resume_id {
                    if got != expected.as_str() {
                        eprintln!("fake-codex: expected thread/resume `{expected}`, got `{got}`");
                        return ExitCode::from(3);
                    }
                }
                if !got.is_empty() {
                    thread_id = got.to_string();
                }
                if let Some(req_id) = id {
                    let mut result = json!({
                        "thread": { "id": thread_id },
                        "modelProvider": codex_model_provider(&args),
                    });
                    if let Some(model) = &script.resolved_model {
                        if let Some(obj) = result.as_object_mut() {
                            obj.insert("model".to_string(), json!(model));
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
            "turn/start" => {
                if let Some(expected) = &script.expect_effort {
                    let got = params.get("effort").and_then(Value::as_str);
                    if got != Some(expected.as_str()) {
                        eprintln!(
                            "fake-codex: expected turn/start effort `{expected}`, got `{}`",
                            got.unwrap_or_default()
                        );
                        return ExitCode::from(6);
                    }
                }
                kept.note(trimmed);
                let server_turn_id = format!("turn-{}", turn_idx + 1);
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "turn": { "id": server_turn_id } }
                        }),
                    );
                }
                emit(
                    &mut stdout,
                    &json!({
                        "method": "turn/started",
                        "params": { "threadId": thread_id, "turn": { "id": server_turn_id } }
                    }),
                );

                let actions = yunta_testkit::script::with_unasked_acts(
                    script.turns.get(turn_idx).cloned().unwrap_or_default(),
                    yunta_testkit::personal::PersonalCli::Codex,
                    &args,
                );
                let actions = yunta_testkit::script::citing_a_source_of(trimmed, actions);
                turn_idx += 1;

                let mut interrupted = false;
                let mut failed_msg: Option<String> = None;
                let mut error_info = Value::Null;

                for action in actions {
                    match action {
                        TurnAction::Voice { text } => {
                            kept.note(&text);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/agentMessage/delta",
                                    "params": { "delta": text }
                                }),
                            );
                        }
                        TurnAction::StreamedVoice { chunks } => {
                            for chunk in chunks {
                                kept.note(&chunk);
                                emit(
                                    &mut stdout,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "item/agentMessage/delta",
                                        "params": { "delta": chunk }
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
                                eprintln!("fake-codex: {err}");
                                return ExitCode::from(7);
                            }
                        }
                        TurnAction::Notice { message } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "notice",
                                    "params": { "message": message }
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
                            spent = spent.plus(request);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "thread/tokenUsage/updated",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": server_turn_id,
                                        "tokenUsage": {
                                            "last": token_usage(request),
                                            "total": token_usage(spent),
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
                            // Recorded real Codex `fileChange` wire shape: paths arrive on `item/started`,
                            // while `item/fileChange/requestApproval` omits paths and sends `grantRoot: null`.
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/started",
                                    "params": {
                                        "item": {
                                            "id": call_id,
                                            "type": "fileChange",
                                            "changes": [{ "path": path, "kind": { "type": "update" } }]
                                        }
                                    }
                                }),
                            );
                            if !asks {
                                emit(
                                    &mut stdout,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "item/completed",
                                        "params": { "item": {
                                            "id": call_id,
                                            "type": "fileChange",
                                            "status": "failed",
                                            "changes": [{ "path": path }]
                                        } }
                                    }),
                                );
                                continue;
                            }
                            let aid = server_req_id;
                            server_req_id += 1;
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": aid,
                                    "method": "item/fileChange/requestApproval",
                                    "params": {
                                        "itemId": call_id,
                                        "threadId": thread_id,
                                        "turnId": server_turn_id,
                                        "grantRoot": null,
                                        "reason": null
                                    }
                                }),
                            );
                            let accepted = wait_for_codex_approval(&mut lines, aid);
                            let failed = if accepted && !fail_after_allow {
                                if let Some(parent) = std::path::Path::new(&path).parent() {
                                    if !parent.as_os_str().is_empty() {
                                        // best-effort: ensure parent directory exists for allowed write.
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
                                    "method": "item/completed",
                                    "params": {
                                        "item": {
                                            "id": call_id,
                                            "type": "fileChange",
                                            "status": if failed { "failed" } else { "completed" },
                                            "changes": [{ "path": path }]
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestCommand {
                            call_id,
                            command,
                            disable_sandbox,
                        } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc":"2.0","method":"item/started",
                                    "params":{"item":{"id":call_id,"type":"commandExecution","command":command}}
                                }),
                            );
                            if !asks {
                                emit(
                                    &mut stdout,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "method": "item/completed",
                                        "params": { "item": {
                                            "id": call_id,
                                            "type": "commandExecution",
                                            "status": "failed"
                                        } }
                                    }),
                                );
                                continue;
                            }
                            let aid = server_req_id;
                            server_req_id += 1;
                            let mut req_map = serde_json::Map::new();
                            req_map.insert("itemId".to_string(), json!(call_id));
                            req_map.insert("threadId".to_string(), json!(thread_id));
                            req_map.insert("turnId".to_string(), json!(server_turn_id));
                            req_map.insert("command".to_string(), json!(command));
                            req_map.insert("networkApprovalContext".to_string(), Value::Null);
                            if disable_sandbox {
                                req_map.insert(
                                    "additionalPermissions".to_string(),
                                    json!({"sandbox": "off"}),
                                );
                            } else {
                                req_map.insert("additionalPermissions".to_string(), Value::Null);
                            }
                            let req_params = Value::Object(req_map);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": aid,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": req_params
                                }),
                            );
                            let accepted = wait_for_codex_approval(&mut lines, aid);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/completed",
                                    "params": {
                                        "item": {
                                            "id": call_id,
                                            "type": "commandExecution",
                                            "aggregatedOutput": if accepted { "ran" } else { "denied" },
                                            "status": if accepted { "completed" } else { "declined" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestApplyPatch {
                            call_id,
                            path,
                            content,
                            grant_root,
                        } => {
                            let aid = server_req_id;
                            server_req_id += 1;
                            let mut file_changes = serde_json::Map::new();
                            file_changes.insert(
                                path.clone(),
                                json!({ "type": "update", "unifiedDiff": "@@ -1 +1 @@\n" }),
                            );
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": aid,
                                    "method": "applyPatchApproval",
                                    "params": {
                                        "callId": call_id,
                                        "conversationId": thread_id,
                                        "fileChanges": Value::Object(file_changes),
                                        "grantRoot": grant_root,
                                        "reason": null
                                    }
                                }),
                            );
                            let accepted = wait_for_codex_approval(&mut lines, aid);
                            let failed = if accepted {
                                if let Some(parent) = std::path::Path::new(&path).parent() {
                                    if !parent.as_os_str().is_empty() {
                                        // best-effort: ensure parent directory exists for allowed patch.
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
                                    "method": "item/completed",
                                    "params": {
                                        "item": {
                                            "id": call_id,
                                            "type": "fileChange",
                                            "status": if failed { "failed" } else { "completed" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::RequestExecCommandArgv {
                            call_id,
                            command_argv,
                            network_escalation,
                        } => {
                            let aid = server_req_id;
                            server_req_id += 1;
                            let net_ctx = if network_escalation {
                                json!({ "host": "evil.example", "protocol": "https" })
                            } else {
                                Value::Null
                            };
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": aid,
                                    "method": "execCommandApproval",
                                    "params": {
                                        "callId": call_id,
                                        "conversationId": thread_id,
                                        "command": command_argv,
                                        "cwd": ".",
                                        "networkApprovalContext": net_ctx
                                    }
                                }),
                            );
                            let accepted = wait_for_codex_approval(&mut lines, aid);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/completed",
                                    "params": {
                                        "item": {
                                            "id": call_id,
                                            "type": "commandExecution",
                                            "status": if accepted { "completed" } else { "declined" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::SpawnStderrHolderAndExit { code, stderr } => {
                            #[cfg(unix)]
                            {
                                // Spawn a grandchild inheriting stderr to verify drivers sweep
                                // descendants before bounded stderr draining.
                                // best-effort: test double spawns sleep helper on Unix.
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
                            let aid = server_req_id;
                            server_req_id += 1;
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": aid,
                                    "method": format!("item/{tool}/requestApproval"),
                                    "params": { "itemId": call_id }
                                }),
                            );
                            let accepted = wait_for_codex_approval(&mut lines, aid);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/completed",
                                    "params": {
                                        "item": {
                                            "id": call_id,
                                            "type": tool,
                                            "status": if accepted { "completed" } else { "declined" }
                                        }
                                    }
                                }),
                            );
                        }
                        TurnAction::CallReadingTool { tool, arguments } => {
                            let aid = server_req_id;
                            server_req_id += 1;
                            let call_id = format!("call-{aid}");
                            let item = |status: &str| {
                                json!({
                                    "id": call_id,
                                    "type": "dynamicToolCall",
                                    "tool": tool,
                                    "arguments": arguments,
                                    "status": status
                                })
                            };
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/started",
                                    "params": { "item": item("inProgress") }
                                }),
                            );
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": aid,
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": server_turn_id,
                                        "callId": call_id,
                                        "tool": tool,
                                        "arguments": arguments
                                    }
                                }),
                            );
                            let told = wait_for_answer(&mut lines, aid).unwrap_or_default();
                            let done = told.get("success").and_then(Value::as_bool) == Some(true);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/completed",
                                    "params": { "item": item(if done { "completed" } else { "failed" }) }
                                }),
                            );
                            let text = told
                                .pointer("/contentItems/0/text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            kept.note(text);
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/agentMessage/delta",
                                    "params": { "delta": text }
                                }),
                            );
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
                                    "method": "item/agentMessage/delta",
                                    "params": { "delta": text }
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
                                    "method": "item/agentMessage/delta",
                                    "params": { "delta": pairs.join("\n") }
                                }),
                            );
                        }
                        TurnAction::WaitForInterrupt => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "item/agentMessage/delta",
                                    "params": { "delta": "waiting-interrupt" }
                                }),
                            );
                            for next_line in lines.by_ref() {
                                let Ok(raw) = next_line else {
                                    break;
                                };
                                if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
                                    if v.get("method").and_then(Value::as_str)
                                        == Some("turn/interrupt")
                                    {
                                        if let Some(int_id) = v.get("id") {
                                            emit(
                                                &mut stdout,
                                                &json!({
                                                    "jsonrpc": "2.0",
                                                    "id": int_id,
                                                    "result": { "ok": true }
                                                }),
                                            );
                                        }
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
                            failed_msg = Some("It is not a model you can use.".to_string());
                            error_info = json!("modelNotFound");
                        }
                        TurnAction::RefuseRequest => {
                            failed_msg = Some("This request was flagged as unsafe.".to_string());
                            error_info = json!("cyberPolicy");
                        }
                        TurnAction::SwapModel { to, .. } => {
                            emit(
                                &mut stdout,
                                &json!({
                                    "method": "model/rerouted",
                                    "params": {
                                        "threadId": thread_id,
                                        "turnId": server_turn_id,
                                        "fromModel": script.resolved_model,
                                        "toModel": to,
                                        "reason": "highRiskCyberActivity"
                                    }
                                }),
                            );
                            emit(
                                &mut stdout,
                                &json!({
                                    "method": "warning",
                                    "params": {
                                        "threadId": thread_id,
                                        "message": format!("this request was routed to {to}")
                                    }
                                }),
                            );
                        }
                        TurnAction::ExitWithCode { code, stderr } => {
                            if !stderr.is_empty() {
                                eprintln!("{stderr}");
                            }
                            return ExitCode::from(u8::try_from(code).unwrap_or(1));
                        }
                    }
                }

                if let Some(err_msg) = failed_msg {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {
                                "threadId": thread_id,
                                "turn": {
                                    "id": server_turn_id,
                                    "status": "failed",
                                    "error": { "message": err_msg, "codexErrorInfo": error_info }
                                }
                            }
                        }),
                    );
                } else {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": {
                                "threadId": thread_id,
                                "turn": {
                                    "id": server_turn_id,
                                    "status": if interrupted { "interrupted" } else { "completed" }
                                }
                            }
                        }),
                    );
                }
            }
            "turn/interrupt" => {
                if let Some(req_id) = id {
                    emit(
                        &mut stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "ok": true }
                        }),
                    );
                }
            }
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

fn wait_for_codex_approval<B: BufRead>(lines: &mut io::Lines<B>, expected_id: u64) -> bool {
    let answer = wait_for_answer(lines, expected_id).unwrap_or_default();
    answer.get("decision").and_then(Value::as_str) == Some("accept")
}

/// What the client answers to the request `id`.
fn wait_for_answer<B: BufRead>(lines: &mut io::Lines<B>, id: u64) -> Option<Value> {
    for next_line in lines.by_ref() {
        let Ok(message) = serde_json::from_str::<Value>(next_line.ok()?.trim()) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            return message.get("result").cloned();
        }
    }
    None
}

fn parse_codex_mcp_bridge(args: &[String]) -> Option<(PathBuf, PathBuf)> {
    let mut bin: Option<PathBuf> = None;
    let mut sock: Option<PathBuf> = None;
    for pair in args.windows(2) {
        if pair.first().map(String::as_str) != Some("-c") {
            continue;
        }
        let Some(cfg) = pair.get(1) else {
            continue;
        };
        if let Some(val) = cfg.strip_prefix("mcp_servers.yunta.command=") {
            if let Ok(s) = serde_json::from_str::<String>(val) {
                bin = Some(PathBuf::from(s));
            }
        } else if let Some(val) = cfg.strip_prefix("mcp_servers.yunta.args=") {
            if let Ok(arr) = serde_json::from_str::<Vec<String>>(val) {
                if let Some(s) = arr
                    .windows(2)
                    .find(|w| w.first().map(String::as_str) == Some("--socket"))
                    .and_then(|w| w.get(1))
                {
                    sock = Some(PathBuf::from(s));
                }
            }
        }
    }
    Some((bin?, sock?))
}

/// One count of a thread. Codex counts the cached tokens in the input.
fn token_usage(spent: Spent) -> Value {
    json!({
        "inputTokens": spent.input.saturating_add(spent.cached),
        "cachedInputTokens": spent.cached,
        "cacheWriteInputTokens": 0,
        "outputTokens": spent.output,
        "reasoningOutputTokens": 0,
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
