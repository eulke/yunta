//! End-to-end `yunta-engine` integration tests for `CodexAppServerDriver`:
//! `providers.codex` (`protocol: codex_app_server`), `EnginePolicyBroker`
//! enforcement (`WriteRefused` + `on_file_written` formatting + command denial),
//! `mid_session_token_cap` cutting off a live turn mid-session, symlink-free
//! skill delivery, and `yunta-run` bearer token redaction.

use std::path::{Path, PathBuf};

use serde_json::json;
use yunta_core::events::{EventPayload, Failure, SessionEvent};
use yunta_core::protected::{Protected, Protection};
use yunta_core::{Capability, ConfigLayer};
use yunta_engine::RunTerminal;
use yunta_testkit::{git, Bench};
use yunta_testkit_core::stubs;

fn write_codex_script(path: &Path, script: &serde_json::Value) {
    std::fs::write(path, serde_json::to_vec_pretty(script).unwrap()).unwrap();
}

fn codex_config_yaml(script: &Path, rpc_log: Option<&Path>, extra_sections: &str) -> String {
    let stub = stubs::codex();
    let log_line = rpc_log
        .map(|p| format!("      CODEX_STUB_RPC_LOG_FILE: {}\n", p.display()))
        .unwrap_or_default();
    format!(
        "defaults:\n  isolation: none\nproviders:\n  codex:\n    protocol: codex_app_server\n    command: {cmd}\n    env:\n      CODEX_STUB_SCRIPT_FILE: {script}\n{log_line}runners:\n  executor:\n    - {{ provider: codex }}\n{extra_sections}",
        cmd = stub.display(),
        script = script.display(),
    )
}

fn policy_file_item(id: &str, path: &str, kind: &str, ms: u64) -> serde_json::Value {
    json!({
        "method": "item/started",
        "params": {
            "threadId": "{THREAD_ID}",
            "turnId": "{TURN_ID}",
            "startedAtMs": ms,
            "item": {
                "id": id,
                "type": "fileChange",
                "changes": [{ "path": path, "kind": { "type": kind }, "diff": "" }],
                "status": "inProgress"
            }
        }
    })
}

fn policy_script_json() -> serde_json::Value {
    let pre = [
        policy_file_item("fc-unallowed", "docs/unallowed.txt", "add", 1),
        policy_file_item("fc-codex", ".codex/config.toml", "add", 2),
        policy_file_item("fc-symlink", "src/escape/pwned.txt", "add", 3),
        policy_file_item("fc-ok", "src/out.txt", "update", 4),
    ];
    let reqs = [
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-unallowed", "startedAtMs": 10 } }),
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-codex", "startedAtMs": 11 } }),
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-symlink", "startedAtMs": 12 } }),
        json!({ "method": "item/commandExecution/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "cmd-deny", "startedAtMs": 13, "command": "sudo id", "cwd": "{CWD}" } }),
        json!({ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-ok", "startedAtMs": 14 } }),
        json!({ "method": "item/permissions/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "perm-1", "startedAtMs": 15, "cwd": "{CWD}", "permissions": { "network": { "enabled": true } } } }),
    ];
    json!([{
        "pre_notifications": pre,
        "client_requests": reqs,
        "notifications": [
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "completedAtMs": 20, "item": { "id": "fc-ok", "type": "fileChange", "changes": [{ "path": "src/out.txt", "kind": { "type": "update" }, "diff": "" }], "status": "completed" } } },
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "completedAtMs": 21, "item": { "id": "m1", "type": "agentMessage", "text": "completed via codex app-server" } } }
        ],
        "outcome": { "type": "completed" }
    }])
}

fn assert_policy_events_and_replies(events: &[yunta_core::events::StoredEvent], rpc_log: &Path) {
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
        refused.contains(&PathBuf::from(".codex/config.toml")),
        "{refused:?}"
    );
    assert!(
        refused.len() >= 3,
        "expected symlink refusal too: {refused:?}"
    );

    let replies: Vec<serde_json::Value> = std::fs::read_to_string(rpc_log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect();
    assert_eq!(replies.len(), 6);
    for reply in replies.iter().take(4) {
        assert_eq!(
            reply.pointer("/reply/result/decision"),
            Some(&json!("decline"))
        );
    }
    assert_eq!(
        replies[4].pointer("/reply/result/decision"),
        Some(&json!("accept"))
    );
    assert_eq!(
        replies[5].pointer("/reply/result/permissions"),
        Some(&json!({}))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn engine_enforces_policy_broker_writes_commands_symlinks_and_formatters_for_codex() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("sub")).unwrap();
    std::fs::create_dir_all(bench.worktree.join("src")).unwrap();
    std::fs::create_dir_all(bench.worktree.join(".codex")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("sub"),
        bench.worktree.join("src/escape"),
    )
    .unwrap();
    std::fs::write(bench.worktree.join("src/out.txt"), "ok\n").unwrap();

    let script_path = aux.path().join("codex-policy-script.json");
    let rpc_log = aux.path().join("codex-policy-rpc.jsonl");
    write_codex_script(&script_path, &policy_script_json());
    let config_yaml = codex_config_yaml(
        &script_path,
        Some(&rpc_log),
        "permissions:\n  commands:\n    deny: [\"sudo *\"]\n",
    );
    let workflow_yaml = "name: codex-policy\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Edit src/out.txt\"\n";

    let config = ConfigLayer::read(&config_yaml).unwrap();
    let protected =
        Protected::with_agent_config(&[], &[], &config.provider_protected_paths()).unwrap();
    assert_eq!(
        protected.reason_of(Path::new(".codex/config.toml")),
        Some(Protection::AgentConfig)
    );

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    assert_policy_events_and_replies(
        &bench.storage.events_for_run(&bench.run_id).unwrap(),
        &rpc_log,
    );
}

fn token_cap_script_json() -> serde_json::Value {
    json!([{
        "notifications": [
            {
                "method": "thread/tokenUsage/updated",
                "params": {
                    "threadId": "{THREAD_ID}",
                    "turnId": "{TURN_ID}",
                    "tokenUsage": {
                        "total": { "inputTokens": 200, "cachedInputTokens": 0, "outputTokens": 50 },
                        "last": { "inputTokens": 200, "cachedInputTokens": 0, "outputTokens": 50 }
                    }
                }
            },
            {
                "method": "thread/tokenUsage/updated",
                "params": {
                    "threadId": "{THREAD_ID}",
                    "turnId": "{TURN_ID}",
                    "tokenUsage": {
                        "total": { "inputTokens": 450, "cachedInputTokens": 0, "outputTokens": 150 },
                        "last": { "inputTokens": 250, "cachedInputTokens": 0, "outputTokens": 100 }
                    }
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
    let usages: Vec<(Option<u64>, Option<u64>)> = events
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::Message(m)))
                if m.message_type == yunta_core::events::AgentMessageType::Usage =>
            {
                Some((m.input_tokens, m.output_tokens))
            }
            _ => None,
        })
        .collect();
    assert_eq!(usages, vec![(Some(200), Some(50)), (Some(250), Some(100))]);
}

#[tokio::test]
async fn engine_cuts_off_live_codex_turn_mid_session_when_token_cap_exceeded() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("codex-token-cap.json");
    let rpc_log = aux.path().join("codex-token-cap-rpc.jsonl");
    write_codex_script(&script_path, &token_cap_script_json());
    let config_yaml = codex_config_yaml(
        &script_path,
        Some(&rpc_log),
        "limits:\n  max_tokens_per_run: 500\n",
    );
    let workflow_yaml = "name: codex-cap\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Run past token cap\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert_token_cap_events(&bench.storage.events_for_run(&bench.run_id).unwrap());
}

fn assert_codex_skills_rpc(rpc_log: &Path) {
    let rpc_lines: Vec<serde_json::Value> = std::fs::read_to_string(rpc_log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert!(rpc_lines.iter().any(|e| {
        e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("skills/extraRoots/set")
    }));
    let turn_start = rpc_lines
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("turn/start"))
        .expect("turn/start logged");
    let inputs = turn_start
        .pointer("/msg/params/input")
        .and_then(|v| v.as_array())
        .expect("turn/start input");
    assert!(inputs.iter().any(|item| {
        item["type"] == "skill"
            && item["name"] == "grill"
            && item["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("SKILL.md"))
    }));
}

#[tokio::test]
async fn engine_delivers_codex_skills_without_worktree_symlinks() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let skill_dir = bench.worktree.join(".yunta/skills/grill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# Grill Skill\nCheck work.\n").unwrap();

    let script_path = aux.path().join("codex-skills.json");
    let rpc_log = aux.path().join("codex-skills-rpc.jsonl");
    write_codex_script(
        &script_path,
        &json!([{
            "notifications": [{
                "method": "item/completed",
                "params": {
                    "threadId": "{THREAD_ID}",
                    "turnId": "{TURN_ID}",
                    "completedAtMs": 1,
                    "item": { "id": "m1", "type": "agentMessage", "text": "used skill" }
                }
            }],
            "outcome": { "type": "completed" }
        }]),
    );
    let config_yaml = codex_config_yaml(&script_path, Some(&rpc_log), "");
    let workflow_yaml = "name: codex-skills\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    skills: [grill]\n    prompt: \"Review using grill\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    assert!(!bench.worktree.join(".agents/skills").exists());
    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    assert!(!events.iter().any(|ev| matches!(
        ev.payload(),
        Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d)))
            if d.capability == Capability::Skills
    )));
    assert_codex_skills_rpc(&rpc_log);
}

#[tokio::test]
async fn engine_isolated_codex_session_copies_auth_json_into_scratch_codex_home() {
    let aux = tempfile::tempdir().unwrap();
    let fake_home = aux.path().join("fake-home");
    std::fs::create_dir_all(fake_home.join(".codex")).unwrap();
    std::fs::write(fake_home.join(".codex/auth.json"), "{\"tok\":\"ok\"}").unwrap();
    let env_file = aux.path().join("env.txt");
    let script_path = aux.path().join("codex-isolated.json");
    write_codex_script(
        &script_path,
        &json!([{ "outcome": { "type": "completed" } }]),
    );

    let config_yaml = format!(
        "defaults:\n  isolation: none\nproviders:\n  codex:\n    protocol: codex_app_server\n    command: {}\n    env:\n      CODEX_STUB_SCRIPT_FILE: {}\n      CODEX_STUB_ENV_FILE: {}\nrunners:\n  executor:\n    - {{ provider: codex }}\n",
        stubs::codex().display(),
        script_path.display(),
        env_file.display(),
    );
    let workflow_yaml = "name: codex-iso\nnode_defaults:\n  cli_config: isolated\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Run isolated\"\n";

    let bench = Bench::new().with_home(&fake_home);
    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));

    let env_txt = std::fs::read_to_string(&env_file).unwrap();
    let codex_home = env_txt
        .lines()
        .find_map(|line| line.strip_prefix("CODEX_HOME="))
        .expect("CODEX_HOME exported");
    assert!(Path::new(codex_home).starts_with(&bench.runs_root));
    assert_eq!(
        std::fs::read_to_string(Path::new(codex_home).join("auth.json")).unwrap(),
        "{\"tok\":\"ok\"}"
    );
}

#[tokio::test]
async fn engine_declines_mixed_malformed_file_change_batch() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("codex-mixed.json");
    let rpc_log = aux.path().join("codex-mixed-rpc.jsonl");
    write_codex_script(
        &script_path,
        &json!([{
            "pre_notifications": [{
                "method": "item/started",
                "params": {
                    "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}",
                    "item": {
                        "id": "fc-mixed", "type": "fileChange", "status": "inProgress",
                        "changes": [
                            { "path": "src/ok.txt", "kind": { "type": "add" }, "diff": "" },
                            { "path": "../escape.txt", "kind": "add", "diff": "" }
                        ]
                    }
                }
            }],
            "client_requests": [{ "method": "item/fileChange/requestApproval", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "itemId": "fc-mixed" } }],
            "outcome": { "type": "completed" }
        }]),
    );
    let config_yaml = codex_config_yaml(&script_path, Some(&rpc_log), "");
    let workflow_yaml = "name: codex-mixed\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Try mixed batch\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    let replies: Vec<serde_json::Value> = std::fs::read_to_string(&rpc_log)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e.get("direction").and_then(|v| v.as_str()) == Some("reverse_rpc_reply"))
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].pointer("/reply/result/decision"),
        Some(&json!("decline"))
    );
}

fn formatter_skip_script() -> serde_json::Value {
    json!([{
        "notifications": [
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "item": { "id": "fc-dec", "type": "fileChange", "status": "declined", "changes": [{ "path": "src/declined.txt", "kind": { "type": "update" }, "diff": "" }] } } },
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "item": { "id": "fc-fail", "type": "fileChange", "status": "failed", "changes": [{ "path": "src/failed.txt", "kind": { "type": "update" }, "diff": "" }] } } },
            { "method": "item/completed", "params": { "threadId": "{THREAD_ID}", "turnId": "{TURN_ID}", "item": { "id": "fc-ok", "type": "fileChange", "status": "completed", "changes": [{ "path": "src/ok.txt", "kind": { "type": "update" }, "diff": "" }] } } }
        ],
        "outcome": { "type": "completed" }
    }])
}

fn assert_only_ok_formatted(bench: &Bench, fmt_log: &Path) {
    assert_eq!(std::fs::read_to_string(fmt_log).unwrap(), "src/ok.txt\n");
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("src/declined.txt")).unwrap(),
        "declined"
    );
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("src/failed.txt")).unwrap(),
        "failed"
    );
    assert_eq!(
        std::fs::read_to_string(bench.worktree.join("src/ok.txt")).unwrap(),
        "OK"
    );
    let tool_targets: Vec<String> = bench
        .storage
        .events_for_run(&bench.run_id)
        .unwrap()
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::Message(m)))
                if m.message_type == yunta_core::events::AgentMessageType::ToolUse =>
            {
                m.target
                    .as_ref()
                    .and_then(|t| t.display())
                    .map(str::to_string)
            }
            _ => None,
        })
        .collect();
    assert_eq!(tool_targets, vec!["src/ok.txt".to_string()]);
}

#[tokio::test]
async fn engine_skips_between_turn_formatter_for_declined_and_failed_file_changes() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(bench.worktree.join("src")).unwrap();
    for (name, body) in [
        ("src/declined.txt", "declined"),
        ("src/failed.txt", "failed"),
        ("src/ok.txt", "ok"),
    ] {
        std::fs::write(bench.worktree.join(name), body).unwrap();
    }
    let fmt_log = aux.path().join("fmt.log");
    let fmt_sh = format!(
        "for f in \"$@\"; do\n  printf '%s\\n' \"$f\" >> \"{}\"\n  tr a-z A-Z < \"$f\" > \"$f.up\" && mv \"$f.up\" \"$f\"\ndone\n",
        fmt_log.display()
    );
    std::fs::write(bench.worktree.join("fmt.sh"), fmt_sh).unwrap();
    git(&bench.worktree, &["add", "-A"]);
    git(&bench.worktree, &["commit", "-q", "-m", "seed"]);

    let script_path = aux.path().join("codex-fmt.json");
    write_codex_script(&script_path, &formatter_skip_script());
    let config_yaml = codex_config_yaml(
        &script_path,
        None,
        "commands:\n  fmt: \"sh fmt.sh\"\nformat:\n  - { paths: [\"src/**\"], run: fmt }\n",
    );
    let workflow_yaml = "name: codex-fmt\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Edit files\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    assert_only_ok_formatted(&bench, &fmt_log);
}

#[tokio::test]
async fn engine_enforces_codex_token_cap_when_camel_case_usage_is_null() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("codex-null-cap.json");
    let rpc_log = aux.path().join("codex-null-cap-rpc.jsonl");
    let script = r#"[{"notifications":[{"method":"thread/tokenUsage/updated","params":{"threadId":"{THREAD_ID}","turnId":"{TURN_ID}","tokenUsage":{"total":{"inputTokens":null,"input_tokens":101,"outputTokens":null,"output_tokens":10}}}}],"wait_for_cancel":true}]"#;
    std::fs::write(&script_path, script).unwrap();
    let config_yaml = codex_config_yaml(
        &script_path,
        Some(&rpc_log),
        "limits:\n  max_tokens_per_run: 100\n",
    );
    let workflow_yaml = "name: codex-null-cap\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Enforce cap\"\n";
    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    assert!(std::fs::read_to_string(&rpc_log)
        .unwrap()
        .contains("\"turn/interrupt\""));
}
