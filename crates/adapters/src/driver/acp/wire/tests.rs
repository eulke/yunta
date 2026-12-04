use super::*;

#[test]
fn parse_incoming_ignores_banners_and_rejects_malformed_json_frames() {
    assert!(matches!(parse_incoming(""), ParsedLine::Ignore));
    assert!(matches!(
        parse_incoming("ACP server listening"),
        ParsedLine::Ignore
    ));
    assert!(matches!(
        parse_incoming("{not-valid-json"),
        ParsedLine::Invalid(_)
    ));
    assert!(matches!(
        parse_incoming("[1, 2, 3]"),
        ParsedLine::Invalid(_)
    ));
    assert!(matches!(
        parse_incoming(r#"{"jsonrpc":"2.0"}"#),
        ParsedLine::Invalid(_)
    ));
    assert!(matches!(
        parse_incoming(r#"{"jsonrpc":"2.0","id":1}"#),
        ParsedLine::Invalid(_)
    ));
    assert!(matches!(
        parse_incoming(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
        ParsedLine::Frame(Incoming::Response { id: 1, .. })
    ));
}

#[test]
fn parse_init_result_honors_permission_profiles_custom_agents_and_network_isolation() {
    let minimum = Capabilities {
        network_isolation: true,
        permission_profiles: true,
        custom_agents: true,
        ..Capabilities::default()
    };
    let off = parse_init_result(
        &json!({
            "protocolVersion": 2,
            "capabilities": {
                "permission_profiles": false,
                "custom_agents": false,
                "network_isolation": false,
            }
        }),
        minimum,
    )
    .unwrap();
    assert!(!off.capabilities.permission_profiles);
    assert!(!off.capabilities.custom_agents);
    assert!(!off.capabilities.network_isolation);

    let camel_off = parse_init_result(
        &json!({
            "protocolVersion": 2,
            "capabilities": {
                "permissionProfiles": false,
                "customAgents": false,
                "networkIsolation": false,
            }
        }),
        minimum,
    )
    .unwrap();
    assert!(!camel_off.capabilities.permission_profiles);
    assert!(!camel_off.capabilities.custom_agents);
    assert!(!camel_off.capabilities.network_isolation);
}

#[test]
fn extract_locations_merges_locations_and_raw_input_without_shadowing() {
    let val = json!({
        "locations": [
            { "path": " src/ok.txt " },
            { "path": "   " }
        ],
        "rawInput": {
            "path": "src/ok.txt",
            "target_path": ".claude/settings.json",
            "destination": "src/dest.txt",
            "new_path": "src/new.txt"
        }
    });
    assert_eq!(
        extract_locations(&val),
        vec![
            PathBuf::from("src/ok.txt"),
            PathBuf::from(".claude/settings.json"),
            PathBuf::from("src/dest.txt"),
            PathBuf::from("src/new.txt"),
        ]
    );
}

#[test]
fn null_primary_fields_do_not_shadow_fallback_keys() {
    let val = json!({
        "locations": [{ "path": "src/ok.txt" }],
        "rawInput": null,
        "input": { "target_path": ".claude/settings.json" }
    });
    assert_eq!(
        extract_locations(&val),
        vec![
            PathBuf::from("src/ok.txt"),
            PathBuf::from(".claude/settings.json"),
        ]
    );
    let init = parse_init_result(
        &json!({
            "protocolVersion": 2,
            "agentCapabilities": null,
            "capabilities": { "loadSession": true }
        }),
        Capabilities::default(),
    )
    .unwrap();
    assert!(init.load_session);
}

#[test]
fn null_primary_capability_keys_do_not_shadow_false_fallbacks() {
    use yunta_core::{Capability, TieredCapabilities};

    let minimum = Capabilities {
        network_isolation: true,
        permission_profiles: true,
        custom_agents: true,
        usage_reporting: true,
        mid_session_token_cap: true,
        skills: true,
        run_tools: true,
        ..Capabilities::default()
    };
    let init = parse_init_result(
        &json!({
            "protocolVersion": 2,
            "agentCapabilities": {
                "networkIsolation": null, "network_isolation": false,
                "usageReporting": null, "usage": false,
                "permissionProfiles": null, "permission_profiles": false,
                "customAgents": null, "custom_agents": false,
                "midSessionTokenCap": null, "mid_session_token_cap": false,
                "mcpCapabilities": { "http": null }, "mcp": { "http": false },
                "permissions": true
            }
        }),
        minimum,
    )
    .unwrap();
    let degraded = TieredCapabilities {
        minimum,
        negotiated: Some(init.capabilities),
    }
    .degraded();
    for cap in [
        Capability::NetworkIsolation,
        Capability::UsageReporting,
        Capability::PermissionProfiles,
        Capability::CustomAgents,
        Capability::MidSessionTokenCap,
        Capability::RunTools,
        Capability::Skills,
    ] {
        assert!(degraded.contains(&cap), "expected {cap:?} in {degraded:?}");
    }
}
