use std::collections::HashMap;

use serde_json::json;
use yunta_adapters::{build_runtime, AcpDriver};
use yunta_core::port::{AgentEvent, ProbeReport, ProviderRuntime};
use yunta_core::process::SearchPath;
use yunta_core::{
    AdapterError, Capability, FenceLevel, ProviderConfig, ProviderId, ProviderProtocol, SessionId,
    TieredCapabilities,
};
use yunta_testkit_core::adapter::{allow_all_broker, request, run_turn};
use yunta_testkit_core::stubs;

use super::{acp_driver, base_request, close_session, endpoint, read_rpc_log, write_script};

#[tokio::test]
async fn v2_initialize_and_session_new_passes_cwd_and_mcp_headers_without_leaking_token() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "updates": [{ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "hello v2" } }],
            "outcome": { "type": "completed", "summary": "done v2" }
        }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v2".into(),
    )]));
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.run_tools_endpoint = Some(endpoint("bearer-secret-token-xyz"));

    let mut session = driver.open_session(req, allow_all_broker()).await.unwrap();
    let events = run_turn(&mut *session, "run task").await.unwrap();
    close_session(session).await;

    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Note { text } if text == "hello v2")));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Completed { result }) if result.summary == "done v2"
    ));

    let log = read_rpc_log(&rpc_log);
    let new_req = log
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("session/new"))
        .expect("session/new logged");
    assert_eq!(
        new_req.pointer("/msg/params/cwd").and_then(|v| v.as_str()),
        Some(dir.path().to_string_lossy().as_ref())
    );
    let mcp = new_req
        .pointer("/msg/params/mcpServers/0")
        .expect("mcpServers[0]");
    assert_eq!(mcp["type"], "http");
    assert_eq!(mcp["name"], "yunta-run");
    assert_eq!(mcp["url"], "http://127.0.0.1:43210/mcp");
    assert_eq!(
        mcp["headers"],
        json!([{ "name": "Authorization", "value": "Bearer bearer-secret-token-xyz" }])
    );
}

async fn assert_v1_negotiation(mode: &str) {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "updates": [{ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": mode } }],
            "outcome": { "type": "completed", "summary": "v1 ok" }
        }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        mode.into(),
    )]));
    let mut session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    assert_eq!(
        session.capabilities().expect("caps").fence,
        FenceLevel::ToolCalls
    );
    let events = run_turn(&mut *session, "hello").await.unwrap();
    close_session(session).await;
    assert!(
        matches!(events.last(), Some(AgentEvent::Completed { result }) if result.summary == "v1 ok")
    );
    assert_v1_init_log(&read_rpc_log(&rpc_log), mode);
}

fn assert_v1_init_log(log: &[serde_json::Value], mode: &str) {
    let inits: Vec<_> = log
        .iter()
        .filter(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("initialize"))
        .collect();
    if mode == "v1_reject_v2" {
        assert_eq!(inits.len(), 2, "expected v2 then v1 retry");
        assert_eq!(
            inits[0].pointer("/msg/params/protocolVersion"),
            Some(&json!(2))
        );
        assert_eq!(
            inits[1].pointer("/msg/params/protocolVersion"),
            Some(&json!(1))
        );
        assert_eq!(
            inits[1].pointer("/msg/params/clientCapabilities/fs/writeTextFile"),
            Some(&json!(true))
        );
        assert_eq!(
            inits[1].pointer("/msg/params/clientCapabilities/terminal"),
            Some(&json!(true))
        );
    } else {
        assert_eq!(inits.len(), 1);
        assert_eq!(
            inits[0].pointer("/msg/params/protocolVersion"),
            Some(&json!(2))
        );
    }
}

#[tokio::test]
async fn v2_to_v1_fallback_on_32022_and_direct_v1_response() {
    assert_v1_negotiation("v1_reject_v2").await;
    assert_v1_negotiation("v1_direct").await;
}

#[tokio::test]
async fn unsupported_protocol_version_is_rejected_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "bad_version".into(),
    )]));
    let req = base_request(dir.path(), &script_path, &rpc_log);

    let err = match driver.open_session(req, allow_all_broker()).await {
        Ok(_) => panic!("bad_version must fail"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("protocolVersion"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn tiered_capabilities_reflect_negotiated_degradations() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([
        ("ACP_STUB_PROTOCOL_MODE".into(), "v2".into()),
        (
            "ACP_STUB_CAPABILITIES_JSON".into(),
            json!({
                "loadSession": false,
                "mcp": { "http": false },
            })
            .to_string(),
        ),
    ]));
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.run_tools_endpoint = Some(endpoint("tok"));

    let session = driver.open_session(req, allow_all_broker()).await.unwrap();
    let minimum = driver.tiered_capabilities().minimum;
    let negotiated = session.capabilities().expect("negotiated");
    close_session(session).await;

    let tiered = TieredCapabilities {
        minimum,
        negotiated: Some(negotiated),
    };
    let degraded = tiered.degraded();
    assert!(degraded.contains(&Capability::ResumeSession));
    assert!(degraded.contains(&Capability::Fence));
    assert!(degraded.contains(&Capability::RunTools));
    assert!(degraded.contains(&Capability::Skills));

    let log = read_rpc_log(&rpc_log);
    let new_req = log
        .iter()
        .find(|e| e.pointer("/msg/method").and_then(|v| v.as_str()) == Some("session/new"))
        .unwrap();
    assert_eq!(new_req.pointer("/msg/params/mcpServers"), Some(&json!([])));
}

#[tokio::test]
async fn session_load_drains_history_and_resume_falls_back_to_load() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(
        dir.path(),
        &json!([{
            "updates": [{ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "fresh turn" } }],
            "outcome": { "type": "completed", "summary": "resumed ok" }
        }]),
    );
    let rpc_log = dir.path().join("rpc.jsonl");
    let history = json!([
        { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "old history" } }
    ]);
    let driver = acp_driver(HashMap::from([
        ("ACP_STUB_RESUME_MODE".into(), "load_only".into()),
        ("ACP_STUB_HISTORY_UPDATES_JSON".into(), history.to_string()),
    ]));
    let req = base_request(dir.path(), &script_path, &rpc_log);
    let sid = SessionId::from("prev-session-9");

    let mut session = driver
        .resume_session(&sid, req, allow_all_broker())
        .await
        .unwrap();
    let events = run_turn(&mut *session, "continue").await.unwrap();
    close_session(session).await;

    let notes: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Note { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes, vec!["fresh turn"], "history leaked: {notes:?}");

    let log = read_rpc_log(&rpc_log);
    let methods: Vec<_> = log
        .iter()
        .filter_map(|e| e.pointer("/msg/method").and_then(|v| v.as_str()))
        .collect();
    assert!(methods.contains(&"session/resume"));
    assert!(methods.contains(&"session/load"));
}

#[tokio::test]
async fn session_resume_returns_unsupported_when_unadvertised() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_CAPABILITIES_JSON".into(),
        json!({ "loadSession": false }).to_string(),
    )]));
    let req = base_request(dir.path(), &script_path, &rpc_log);
    let sid = SessionId::from("prev-session-10");

    let err = match driver.resume_session(&sid, req, allow_all_broker()).await {
        Ok(_) => panic!("must fail with Unsupported"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        AdapterError::Unsupported {
            what: Capability::ResumeSession,
            ..
        }
    ));
}

#[tokio::test]
async fn build_runtime_constructs_acp_with_protected_paths_and_probes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = ProviderConfig {
        protocol: Some(ProviderProtocol::Acp),
        command: Some(stubs::acp()),
        protected_paths: vec![".kimi/**".parse().unwrap()],
        settings: Some(serde_json::from_str(r#"{"tool_naming":"bare"}"#).unwrap()),
        ..Default::default()
    };
    let runtime = build_runtime(ProviderId::from("kimi"), &cfg).unwrap();
    assert_eq!(runtime.id().as_str(), "kimi");
    assert_eq!(runtime.own_config().len(), 1);
    assert_eq!(
        runtime.capabilities().tool_naming,
        yunta_core::ToolNaming::Bare
    );
    let report = runtime.probe(&SearchPath::default()).await.unwrap();
    assert!(matches!(report, ProbeReport::Healthy { .. }));

    let no_cmd = AcpDriver::new(ProviderId::from("missing"), &ProviderConfig::default());
    let unhealthy = no_cmd.probe(&SearchPath::default()).await.unwrap();
    assert!(matches!(unhealthy, ProbeReport::Unhealthy { .. }));
    let err = no_cmd
        .open_session(request(dir.path().to_path_buf()), allow_all_broker())
        .await;
    assert!(err.is_err());
}

#[tokio::test]
async fn v2_object_valued_fs_and_permissions_capabilities_preserve_tool_fence() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([
        ("ACP_STUB_PROTOCOL_MODE".into(), "v2".into()),
        (
            "ACP_STUB_CAPABILITIES_JSON".into(),
            json!({
                "loadSession": true,
                "fs": { "writeTextFile": true },
                "permissions": {},
                "mcp": { "http": true }
            })
            .to_string(),
        ),
    ]));

    let session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let caps = session.capabilities().expect("negotiated");
    close_session(session).await;
    assert_eq!(caps.fence, FenceLevel::ToolCalls);
}

async fn open_v2_caps(caps_json: serde_json::Value, log_name: &str) -> yunta_core::Capabilities {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([]));
    let rpc_log = dir.path().join(log_name);
    let driver = acp_driver(HashMap::from([
        ("ACP_STUB_PROTOCOL_MODE".into(), "v2".into()),
        ("ACP_STUB_CAPABILITIES_JSON".into(), caps_json.to_string()),
    ]));
    let session = driver
        .open_session(
            base_request(dir.path(), &script_path, &rpc_log),
            allow_all_broker(),
        )
        .await
        .unwrap();
    let caps = session.capabilities().expect("negotiated");
    close_session(session).await;
    caps
}

#[tokio::test]
async fn v2_snake_case_capabilities_and_skills_false_are_honored() {
    let caps = open_v2_caps(
        json!({
            "skills": false,
            "usage_reporting": false,
            "mid_session_token_cap": false
        }),
        "rpc1.jsonl",
    )
    .await;
    assert!(!caps.skills);
    assert!(!caps.usage_reporting);
    assert!(!caps.mid_session_token_cap);

    let caps2 = open_v2_caps(
        json!({
            "usage_reporting": true,
            "mid_session_token_cap": false
        }),
        "rpc2.jsonl",
    )
    .await;
    assert!(caps2.skills);
    assert!(caps2.usage_reporting);
    assert!(!caps2.mid_session_token_cap);
}

#[tokio::test]
async fn v2_false_permission_profiles_custom_agents_and_network_isolation_are_honored() {
    let caps = open_v2_caps(
        json!({
            "permission_profiles": false,
            "custom_agents": false,
            "network_isolation": false
        }),
        "rpc_caps_off_snake.jsonl",
    )
    .await;
    assert!(!caps.permission_profiles);
    assert!(!caps.custom_agents);
    assert!(!caps.network_isolation);

    let camel = open_v2_caps(
        json!({
            "permissionProfiles": false,
            "customAgents": false,
            "networkIsolation": false
        }),
        "rpc_caps_off_camel.jsonl",
    )
    .await;
    assert!(!camel.permission_profiles);
    assert!(!camel.custom_agents);
    assert!(!camel.network_isolation);
}

#[tokio::test]
async fn closed_network_with_run_tools_degrades_network_isolation_on_linux_and_keeps_it_on_macos() {
    let dir = tempfile::tempdir().unwrap();
    let script_path = write_script(dir.path(), &json!([]));
    let rpc_log = dir.path().join("rpc.jsonl");
    let driver = acp_driver(HashMap::from([(
        "ACP_STUB_PROTOCOL_MODE".into(),
        "v2".into(),
    )]));
    let mut req = base_request(dir.path(), &script_path, &rpc_log);
    req.run_tools_endpoint = Some(endpoint("tok"));
    req.confinement.network = false;

    let session = driver.open_session(req, allow_all_broker()).await.unwrap();
    let negotiated = session.capabilities().expect("negotiated");
    let minimum = driver.tiered_capabilities().minimum;
    close_session(session).await;

    let tiered = TieredCapabilities {
        minimum,
        negotiated: Some(negotiated),
    };
    if cfg!(target_os = "macos") {
        assert!(negotiated.network_isolation);
        assert!(!tiered.degraded().contains(&Capability::NetworkIsolation));
    } else {
        assert!(!negotiated.network_isolation);
        if yunta_sandbox::probe(&SearchPath::default()).network_isolation {
            assert!(tiered.degraded().contains(&Capability::NetworkIsolation));
        }
    }
}
