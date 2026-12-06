//! End-to-end `yunta-engine` integration tests for `ClaudeControlDriver`:
//! `providers.claude-code` (`protocol: claude_control`), `EnginePolicyBroker`
//! enforcement (`WriteRefused` + `on_file_written` formatting + command denial),
//! `mid_session_token_cap` cutting off a live turn mid-session, and
//! symlink-free skill delivery via an isolated skill bundle and `yunta-run` MCP.

use std::path::{Path, PathBuf};

use serde_json::json;
use yunta_core::events::{EventPayload, Failure, SessionEvent};
use yunta_core::protected::{Protected, Protection};
use yunta_core::{Capability, ConfigLayer};
use yunta_engine::RunTerminal;
use yunta_testkit::{git, Bench};
use yunta_testkit_core::stubs;

fn write_claude_script(path: &Path, script: &serde_json::Value) {
    std::fs::write(path, serde_json::to_vec_pretty(script).unwrap()).unwrap();
}

fn claude_config_yaml(
    script: &Path,
    rpc_log: Option<&Path>,
    args_file: Option<&Path>,
    extra_sections: &str,
) -> String {
    let stub = stubs::claude_code();
    let log_line = rpc_log
        .map(|p| format!("      CLAUDE_STUB_RPC_LOG_FILE: {}\n", p.display()))
        .unwrap_or_default();
    let args_line = args_file
        .map(|p| format!("      CLAUDE_STUB_ARGS_FILE: {}\n", p.display()))
        .unwrap_or_default();
    format!(
        "defaults:\n  isolation: none\nproviders:\n  claude-code:\n    protocol: claude_control\n    command: {cmd}\n    env:\n      CLAUDE_STUB_SCRIPT_FILE: {script}\n{log_line}{args_line}runners:\n  executor:\n    - {{ provider: claude-code }}\n{extra_sections}",
        cmd = stub.display(),
        script = script.display(),
    )
}

fn policy_tool_uses() -> serde_json::Value {
    json!({
        "type": "assistant",
        "message": {
            "id": "msg-policy",
            "content": [
                { "type": "tool_use", "id": "tu-unallowed", "name": "Write", "input": { "file_path": "docs/unallowed.txt", "content": "no" } },
                { "type": "tool_use", "id": "tu-protected", "name": "Edit", "input": { "file_path": ".claude/settings.json" } },
                { "type": "tool_use", "id": "tu-symlink", "name": "Write", "input": { "file_path": "src/escape/pwned.txt", "content": "no" } },
                { "type": "tool_use", "id": "tu-cmd", "name": "Bash", "input": { "command": "sudo id" } },
                { "type": "tool_use", "id": "tu-failed", "name": "Edit", "input": { "file_path": "src/failed.txt" } },
                { "type": "tool_use", "id": "tu-ok", "name": "Edit", "input": { "file_path": "src/out.txt" } }
            ]
        }
    })
}

fn policy_control_requests() -> Vec<serde_json::Value> {
    vec![
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Write", "tool_use_id": "tu-unallowed", "input": { "file_path": "docs/unallowed.txt" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": "tu-protected", "input": { "file_path": ".claude/settings.json" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Write", "tool_use_id": "tu-symlink", "input": { "file_path": "src/escape/pwned.txt" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu-cmd", "input": { "command": "sudo id" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": "tu-failed", "input": { "file_path": "src/failed.txt" } } }),
        json!({ "request": { "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": "tu-ok", "input": { "file_path": "src/out.txt" } } }),
    ]
}

fn policy_script_json() -> serde_json::Value {
    let lines = [
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tu-unallowed", "is_error": true, "content": "denied" },
                    { "type": "tool_result", "tool_use_id": "tu-protected", "is_error": true, "content": "denied" },
                    { "type": "tool_result", "tool_use_id": "tu-symlink", "is_error": true, "content": "denied" },
                    { "type": "tool_result", "tool_use_id": "tu-cmd", "is_error": true, "content": "denied" },
                    { "type": "tool_result", "tool_use_id": "tu-failed", "is_error": true, "content": "tool failed" },
                    { "type": "tool_result", "tool_use_id": "tu-ok", "is_error": false, "content": "ok" }
                ]
            }
        }),
        json!({
            "type": "assistant",
            "message": { "id": "msg-done", "content": [{ "type": "text", "text": "completed" }] }
        }),
    ];
    json!([{
        "pre_lines": [policy_tool_uses()],
        "control_requests": policy_control_requests(),
        "lines": lines,
        "outcome": { "type": "completed", "summary": "completed via claude control" }
    }])
}

fn assert_refused_writes(events: &[yunta_core::events::StoredEvent]) {
    let refused: Vec<PathBuf> = events
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::WriteRefused(r))) => {
                r.target.display().map(PathBuf::from)
            }
            _ => None,
        })
        .collect();
    assert!(
        refused.contains(&PathBuf::from("docs/unallowed.txt")),
        "{refused:?}"
    );
    assert!(
        refused.contains(&PathBuf::from(".claude/settings.json")),
        "{refused:?}"
    );
    assert!(
        refused.len() >= 3,
        "expected symlink refusal too: {refused:?}"
    );
}

fn assert_control_replies(rpc_log: &Path) {
    let replies: Vec<serde_json::Value> = std::fs::read_to_string(rpc_log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect();
    assert_eq!(replies.len(), 6);
    for reply in replies.iter().take(4) {
        assert_eq!(
            reply.pointer("/reply/response/response/behavior"),
            Some(&json!("deny"))
        );
    }
    for reply in replies.iter().skip(4) {
        assert_eq!(
            reply.pointer("/reply/response/response/behavior"),
            Some(&json!("allow"))
        );
    }
}

fn assert_formatted_outputs(bench: &Bench, fmt_log: &Path) {
    assert_eq!(std::fs::read_to_string(fmt_log).unwrap(), "src/out.txt\n");
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("src/out.txt")).unwrap(),
        "OK"
    );
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("src/failed.txt")).unwrap(),
        "failed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn engine_enforces_policy_broker_writes_commands_symlinks_and_formatters_for_claude() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("sub")).unwrap();
    std::fs::create_dir_all(bench.worktree.join("src")).unwrap();
    std::fs::create_dir_all(bench.worktree.join(".claude")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("sub"),
        bench.worktree.join("src/escape"),
    )
    .unwrap();
    std::fs::write(bench.worktree.join("src/out.txt"), "ok").unwrap();
    std::fs::write(bench.worktree.join("src/failed.txt"), "failed").unwrap();

    let fmt_log = aux.path().join("fmt.log");
    let fmt_sh = format!(
        "for f in \"$@\"; do\n  printf '%s\\n' \"$f\" >> \"{}\"\n  tr a-z A-Z < \"$f\" > \"$f.up\" && mv \"$f.up\" \"$f\"\ndone\n",
        fmt_log.display()
    );
    std::fs::write(bench.worktree.join("fmt.sh"), fmt_sh).unwrap();
    git(&bench.worktree, &["add", "-A"]);
    git(&bench.worktree, &["commit", "-q", "-m", "seed"]);

    let script_path = aux.path().join("claude-policy-script.json");
    let rpc_log = aux.path().join("claude-policy-rpc.jsonl");
    write_claude_script(&script_path, &policy_script_json());
    let config_yaml = claude_config_yaml(
        &script_path,
        Some(&rpc_log),
        None,
        "commands:\n  fmt: \"sh fmt.sh\"\nformat:\n  - { paths: [\"src/**\"], run: fmt }\npermissions:\n  commands:\n    deny: [\"sudo *\"]\n",
    );
    let workflow_yaml = "name: claude-policy\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Edit src/out.txt\"\n";

    let config = ConfigLayer::read(&config_yaml).unwrap();
    let protected =
        Protected::with_agent_config(&[], &[], &config.provider_protected_paths()).unwrap();
    assert_eq!(
        protected.reason_of(Path::new(".claude/settings.json")),
        Some(Protection::AgentConfig)
    );

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    assert_refused_writes(&bench.storage.events_for_run(&bench.run_id).unwrap());
    assert_control_replies(&rpc_log);
    assert_formatted_outputs(&bench, &fmt_log);
}

fn token_cap_script_json() -> serde_json::Value {
    json!([{
        "lines": [
            {
                "type": "assistant",
                "message": {
                    "id": "m1",
                    "content": [{ "type": "text", "text": "step 1" }],
                    "usage": { "input_tokens": 200, "output_tokens": 50 }
                }
            },
            {
                "type": "assistant",
                "message": {
                    "id": "m2",
                    "content": [{ "type": "text", "text": "step 2" }],
                    "usage": { "input_tokens": 250, "output_tokens": 100 }
                }
            }
        ],
        "wait_for_cancel": true
    }])
}

fn assert_token_cap_events(events: &[yunta_core::events::StoredEvent]) {
    let opened = events
        .iter()
        .find_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::Opened(p))) => Some(p),
            _ => None,
        })
        .expect("SessionOpened event");
    assert!(opened.capabilities.mid_session_token_cap);
    assert!(!events.iter().any(|ev| matches!(
        ev.payload(),
        Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d)))
            if d.capability == Capability::MidSessionTokenCap
    )));
    assert!(events.iter().any(|ev| matches!(
        ev.payload(),
        Some(EventPayload::Node(yunta_core::events::NodeEvent::Failed(f)))
            if matches!(f.failure, Failure::TokenBudget { used: 600, max: 500 })
    )));
}

#[tokio::test]
async fn engine_cuts_off_live_claude_turn_mid_session_when_token_cap_exceeded() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("claude-token-cap.json");
    let rpc_log = aux.path().join("claude-token-cap-rpc.jsonl");
    write_claude_script(&script_path, &token_cap_script_json());
    let config_yaml = claude_config_yaml(
        &script_path,
        Some(&rpc_log),
        None,
        "limits:\n  max_tokens_per_run: 500\n",
    );
    let workflow_yaml = "name: claude-cap\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Run past token cap\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_token_cap_events(&bench.storage.events_for_run(&bench.run_id).unwrap());
}

fn assert_claude_skills_args(args_file: &Path) {
    let argv: Vec<String> = std::fs::read_to_string(args_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let bundle_pos = argv
        .iter()
        .position(|a| a == concat!("--plug", "in-dir"))
        .expect("skill bundle dir flag passed");
    let bundle_dir = PathBuf::from(&argv[bundle_pos + 1]);
    assert!(bundle_dir.join("skills/grill/SKILL.md").is_file());
    let prompt_pos = argv
        .iter()
        .position(|a| a == "--append-system-prompt-file")
        .expect("--append-system-prompt-file passed");
    let prompt_text = std::fs::read_to_string(&argv[prompt_pos + 1]).unwrap();
    assert!(
        prompt_text.contains("skill://grill/SKILL.md"),
        "{prompt_text}"
    );
}

#[tokio::test]
async fn engine_delivers_claude_skills_without_worktree_symlinks() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let skill_dir = bench.worktree.join(".yunta/skills/grill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# Grill Skill\nCheck work.\n").unwrap();

    let script_path = aux.path().join("claude-skills.json");
    let args_file = aux.path().join("claude-skills-args.txt");
    write_claude_script(
        &script_path,
        &json!([{
            "lines": [{
                "type": "assistant",
                "message": { "id": "m1", "content": [{ "type": "text", "text": "used skill" }] }
            }],
            "outcome": { "type": "completed", "summary": "used skill" }
        }]),
    );
    let config_yaml = claude_config_yaml(&script_path, None, Some(&args_file), "");
    let workflow_yaml = "name: claude-skills\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    skills: [grill]\n    prompt: \"Review using grill\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    assert!(!bench.worktree.join(".claude/skills").exists());

    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    assert!(!events.iter().any(|ev| matches!(
        ev.payload(),
        Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d)))
            if d.capability == Capability::Skills
    )));
    assert_claude_skills_args(&args_file);
}
