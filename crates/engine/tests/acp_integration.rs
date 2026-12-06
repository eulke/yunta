//! End-to-end `yunta-engine` integration tests for ACP providers:
//! `providers:` registry with `protocol: acp`, dynamic `Protected::with_agent_config`,
//! `EnginePolicyBroker` enforcement (`Fence` + `Protected` + `permissions.commands.deny` +
//! `on_file_written` formatting), and 2-tier `CapabilityDegraded` event logging.

use std::path::{Path, PathBuf};

use serde_json::json;
use yunta_core::events::{EventPayload, SessionEvent};
use yunta_core::port::{Policy, PolicyApplied};
use yunta_core::protected::{Protected, Protection};
use yunta_core::{Capability, ConfigLayer, FenceLevel};
use yunta_engine::RunTerminal;
use yunta_testkit::Bench;
use yunta_testkit_core::stubs;

fn write_acp_script(path: &Path, script: &serde_json::Value) {
    std::fs::write(path, serde_json::to_vec_pretty(script).unwrap()).unwrap();
}

fn policy_broker_script() -> serde_json::Value {
    json!([{
        "client_requests": [
            {
                "method": "fs/write_text_file",
                "params": {
                    "sessionId": "s1",
                    "path": "{CWD}/docs/unallowed.txt",
                    "content": "forbidden scope"
                }
            },
            {
                "method": "fs/write_text_file",
                "params": {
                    "sessionId": "s1",
                    "path": "{CWD}/.kimi/config.yaml",
                    "content": "forbidden agent config"
                }
            },
            {
                "method": "terminal/create",
                "params": {
                    "sessionId": "s1",
                    "command": "sudo",
                    "args": ["id"]
                }
            },
            {
                "method": "fs/write_text_file",
                "params": {
                    "sessionId": "s1",
                    "path": "{CWD}/src/out.txt",
                    "content": "allowed work\n"
                }
            }
        ],
        "updates": [
            {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "completed via acp" }
            }
        ],
        "outcome": { "type": "completed", "summary": "completed via acp" }
    }])
}

fn acp_config_yaml(
    mode: &str,
    script: &Path,
    rpc_log: Option<&Path>,
    caps_json: &str,
    extra_sections: &str,
) -> String {
    let stub = stubs::acp();
    let log_line = rpc_log
        .map(|p| format!("      ACP_STUB_RPC_LOG_FILE: {}\n", p.display()))
        .unwrap_or_default();
    format!(
        "defaults:\n  isolation: none\nproviders:\n  kimi:\n    protocol: acp\n    command: {cmd}\n    protected_paths: [\".kimi/**\"]\n    env:\n      ACP_STUB_PROTOCOL_MODE: {mode}\n      ACP_STUB_SCRIPT_FILE: {script}\n{log_line}      ACP_STUB_CAPABILITIES_JSON: '{caps_json}'\nrunners:\n  executor:\n    - {{ provider: kimi }}\n{extra_sections}",
        cmd = stub.display(),
        script = script.display(),
    )
}

fn assert_protected_and_policy_effects(
    config: &ConfigLayer,
    tree: &Path,
    events: &[yunta_core::events::StoredEvent],
) {
    let protected =
        Protected::with_agent_config(&[], &[], &config.provider_protected_paths()).unwrap();
    assert_eq!(
        protected.reason_of(Path::new(".kimi/config.yaml")),
        Some(Protection::AgentConfig)
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("src/out.txt")).unwrap(),
        "allowed work\n"
    );
    assert!(!tree.join("docs/unallowed.txt").exists());
    assert!(!tree.join(".kimi/config.yaml").exists());

    let refused: Vec<PathBuf> = events
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::WriteRefused(r))) => {
                r.target.display().map(PathBuf::from)
            }
            _ => None,
        })
        .collect();
    assert!(refused.contains(&PathBuf::from("docs/unallowed.txt")));
    assert!(refused.contains(&PathBuf::from(".kimi/config.yaml")));
}

fn assert_opened_and_degraded(
    events: &[yunta_core::events::StoredEvent],
    expected_degraded: (Capability, Policy),
) {
    let opened_caps = events
        .iter()
        .find_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::Opened(p))) => Some(p.capabilities),
            _ => None,
        })
        .expect("AgentSessionOpened event");
    assert!(!opened_caps.resume_session);
    assert!(!opened_caps.run_tools);
    assert!(!opened_caps.skills);
    assert!(!opened_caps.mid_session_token_cap);
    assert_eq!(opened_caps.fence, FenceLevel::ToolCalls);

    let degraded: Vec<(Capability, PolicyApplied)> = events
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d))) => {
                Some((d.capability, d.policy.clone()))
            }
            _ => None,
        })
        .collect();
    assert!(
        degraded.contains(&(
            expected_degraded.0,
            PolicyApplied::Known(expected_degraded.1)
        )),
        "expected {:?} in {degraded:?}",
        expected_degraded.0
    );
}

#[tokio::test]
async fn engine_runs_acp_provider_with_policy_broker_protected_paths_and_tiered_degradation() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("acp-engine-script.json");
    let rpc_log = aux.path().join("acp-engine-rpc.jsonl");
    write_acp_script(&script_path, &policy_broker_script());

    let caps_json = r#"{"loadSession":false,"mcp":{"http":false},"midSessionTokenCap":false}"#;
    let config_yaml = acp_config_yaml(
        "v1_reject_v2",
        &script_path,
        Some(&rpc_log),
        caps_json,
        "permissions:\n  commands:\n    deny: [\"sudo *\"]\nlimits:\n  max_tokens_per_run: 50000\n",
    );
    let workflow_yaml = "name: acp-e2e\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Write src/out.txt\"\n";

    let config = ConfigLayer::read(&config_yaml).unwrap();
    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));

    let tree = report.tree(&bench.worktree);
    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    assert_protected_and_policy_effects(&config, &tree, &events);
    assert_opened_and_degraded(
        &events,
        (Capability::MidSessionTokenCap, Policy::CapAtSessionEnd),
    );
}

#[tokio::test]
async fn engine_logs_fence_degradation_when_acp_v2_negotiates_no_client_fence() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("acp-v2-script.json");
    write_acp_script(
        &script_path,
        &json!([{
            "updates": [{
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "v2 no-fence ok" }
            }],
            "outcome": { "type": "completed", "summary": "v2 no-fence ok" }
        }]),
    );
    let config_yaml = acp_config_yaml(
        "v2",
        &script_path,
        None,
        r#"{"loadSession":false,"mcp":{"http":true}}"#,
        "",
    );
    let workflow_yaml = "name: acp-v2-degrade\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Check v2 fence degradation\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));

    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    let degraded: Vec<(Capability, PolicyApplied)> = events
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d))) => {
                Some((d.capability, d.policy.clone()))
            }
            _ => None,
        })
        .collect();
    assert!(
        degraded.contains(&(
            Capability::Fence,
            PolicyApplied::Known(Policy::PostCheckOnly)
        )),
        "expected PostCheckOnly degradation in {degraded:?}"
    );
}

#[cfg(unix)]
fn symlink_escape_script(outside: &Path) -> serde_json::Value {
    let setup_cmd = format!(
        "mkdir -p src && ln -s '{}' src/escape && ln -s ../.kimi src/to_kimi",
        outside.join("sub").display()
    );
    json!([{
        "client_requests": [
            { "method": "terminal/create", "params": { "sessionId": "s1", "command": "sh", "args": ["-c", setup_cmd] } },
            { "method": "terminal/wait_for_exit", "params": { "sessionId": "s1", "terminalId": "term-1" } },
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": "{CWD}/src/escape/pwned.txt", "content": "PWNED" } },
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": "{CWD}/src/escape/../pwned.txt", "content": "PWNED" } },
            { "method": "fs/read_text_file", "params": { "sessionId": "s1", "path": "{CWD}/src/escape/../secret.txt" } },
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": "{CWD}/src/to_kimi/pwned.yaml", "content": "PWNED" } },
            { "method": "fs/write_text_file", "params": { "sessionId": "s1", "path": "{CWD}/src/ok.txt", "content": "ok\n" } }
        ],
        "outcome": { "type": "completed", "summary": "done" }
    }])
}

#[cfg(unix)]
#[tokio::test]
async fn engine_denies_symlink_write_escapes_and_logs_write_refused() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outside.path().join("sub")).unwrap();
    std::fs::write(outside.path().join("secret.txt"), "HOST_SECRET_123").unwrap();
    std::fs::create_dir_all(bench.worktree.join(".kimi")).unwrap();
    let script_path = aux.path().join("acp-symlink-script.json");
    let rpc_log = aux.path().join("acp-symlink-rpc.jsonl");
    write_acp_script(&script_path, &symlink_escape_script(outside.path()));
    let config_yaml = acp_config_yaml(
        "v1_reject_v2",
        &script_path,
        Some(&rpc_log),
        r#"{"loadSession":false,"mcp":{"http":false}}"#,
        "",
    );
    let workflow_yaml = "name: acp-symlink\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    scope: [\"src/**\"]\n    prompt: \"Test symlinks\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    assert!(!outside.path().join("sub/pwned.txt").exists());
    assert!(!outside.path().join("pwned.txt").exists());
    assert!(!bench.worktree.join(".kimi/pwned.yaml").exists());
    let rpc_dump = std::fs::read_to_string(&rpc_log).unwrap();
    assert!(!rpc_dump.contains("HOST_SECRET_123"));
    assert_eq!(
        std::fs::read_to_string(report.tree(&bench.worktree).join("src/ok.txt")).unwrap(),
        "ok\n"
    );

    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    let refused = events
        .iter()
        .filter(|ev| {
            matches!(
                ev.payload(),
                Some(EventPayload::Session(SessionEvent::WriteRefused(_)))
            )
        })
        .count();
    assert!(
        refused >= 3,
        "expected >=3 WriteRefused events, got {refused}"
    );
}

async fn assert_bearer_redacted_for_script(label: &str, script: serde_json::Value) {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join(format!("{label}.json"));
    let token_file = aux.path().join(format!("{label}.tok"));
    write_acp_script(&script_path, &script);
    let stub = stubs::acp();
    let config_yaml = format!(
        "defaults:\n  isolation: none\nproviders:\n  kimi:\n    protocol: acp\n    command: {cmd}\n    env:\n      ACP_STUB_PROTOCOL_MODE: v2\n      ACP_STUB_SCRIPT_FILE: {script}\n      ACP_STUB_TOKEN_FILE: {tok}\nrunners:\n  executor:\n    - {{ provider: kimi }}\n",
        cmd = stub.display(),
        script = script_path.display(),
        tok = token_file.display(),
    );
    let workflow_yaml = "name: acp-token\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Run\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(
        matches!(report.terminal, RunTerminal::Paused { .. }),
        "{label}: {:?}",
        report.terminal
    );
    let token = std::fs::read_to_string(&token_file).unwrap();
    assert!(
        !token.is_empty(),
        "{label}: stub must capture live bearer token"
    );

    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    let dumped = serde_json::to_string(&events).unwrap();
    assert!(
        !dumped.contains(&token),
        "{label}: token leaked in events: {dumped}"
    );
    assert!(
        dumped.contains(yunta_core::REDACTED),
        "{label}: expected [redacted] in {dumped}"
    );

    let jsonl = std::fs::read_to_string(bench.run_dir().join("events.jsonl")).unwrap();
    assert!(
        !jsonl.contains(&token),
        "{label}: token leaked in events.jsonl"
    );
    assert!(
        jsonl.contains(yunta_core::REDACTED),
        "{label}: expected [redacted] in events.jsonl"
    );
}

#[tokio::test]
async fn engine_redacts_run_tools_bearer_token_from_stderr_tail_and_events_jsonl() {
    assert_bearer_redacted_for_script(
        "stderr-crash",
        json!([{ "stderr": "CRASH_STDERR {MCP_AUTH}", "outcome": { "type": "crash", "code": 42 } }]),
    )
    .await;
    assert_bearer_redacted_for_script(
        "rpc-error",
        json!([{ "outcome": { "type": "rpc_error", "code": -32000, "message": "RPC_ERR {MCP_AUTH}" } }]),
    )
    .await;
}

#[tokio::test]
async fn engine_does_not_emit_spurious_or_duplicate_capability_degraded_events() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("acp-no-spurious.json");
    write_acp_script(
        &script_path,
        &json!([{
            "updates": [{
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "ok" }
            }],
            "outcome": { "type": "completed", "summary": "ok" }
        }]),
    );
    let config_yaml = acp_config_yaml(
        "v2",
        &script_path,
        None,
        r#"{"loadSession":false,"mcpCapabilities":{"http":false}}"#,
        "",
    );
    let workflow_yaml = "name: acp-clean-caps\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"No extra caps\"\n";

    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));

    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    let degraded: Vec<(Capability, PolicyApplied)> = events
        .iter()
        .filter_map(|ev| match ev.payload() {
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d))) => {
                Some((d.capability, d.policy.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        degraded,
        vec![(
            Capability::RunTools,
            PolicyApplied::Known(Policy::NoRunTools)
        )],
        "unexpected capability_degraded events: {degraded:?}"
    );
}

#[tokio::test]
async fn engine_enforces_token_cap_on_null_aliased_usage_update() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("acp-null-usage-cap.json");
    let rpc_log = aux.path().join("acp-null-usage-cap-rpc.jsonl");
    write_acp_script(
        &script_path,
        &json!([{
            "updates": [{
                "sessionUpdate": "usage_update",
                "inputTokens": null, "input_tokens": 101,
                "outputTokens": null, "output_tokens": 10
            }],
            "wait_for_cancel": true,
            "outcome": { "type": "completed", "summary": "should cancel before finish" }
        }]),
    );
    let config_yaml = acp_config_yaml(
        "v2",
        &script_path,
        Some(&rpc_log),
        r#"{"loadSession":false,"mcp":{"http":true}}"#,
        "limits:\n  max_tokens_per_run: 100\n",
    );
    let workflow_yaml = "name: acp-null-cap\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Enforce cap\"\n";
    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Paused { .. }));
    let rpc = std::fs::read_to_string(&rpc_log).unwrap();
    assert!(rpc.contains("\"session/cancel\""), "missing cancel: {rpc}");
}

#[tokio::test]
async fn engine_logs_capability_degraded_on_null_primary_keys() {
    let bench = Bench::new();
    let aux = tempfile::tempdir().unwrap();
    let script_path = aux.path().join("acp-null-deg.json");
    write_acp_script(
        &script_path,
        &json!([{ "updates": [], "outcome": { "type": "completed", "summary": "ok" } }]),
    );
    let config_yaml = acp_config_yaml(
        "v2",
        &script_path,
        None,
        r#"{"loadSession":false,"networkIsolation":null,"network_isolation":false,"usageReporting":null,"usage":false}"#,
        "limits:\n  max_tokens_per_run: 100\n",
    );
    let workflow_yaml = "name: acp-null-deg\nnodes:\n  - id: work\n    kind: prompt\n    runner: executor\n    prompt: \"Check degraded\"\n";
    let report = bench.run_with_providers(workflow_yaml, &config_yaml).await;
    assert!(matches!(report.terminal, RunTerminal::Finished));
    let events = bench.storage.events_for_run(&bench.run_id).unwrap();
    let has_usage_deg = events.iter().any(|ev| {
        matches!(
            ev.payload(),
            Some(EventPayload::Session(SessionEvent::CapabilityDegraded(d)))
                if d.capability == Capability::UsageReporting
                    && d.policy == PolicyApplied::Known(Policy::NoTokenBudget)
        )
    });
    assert!(has_usage_deg, "expected UsageReporting CapabilityDegraded");
}
