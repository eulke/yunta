use super::*;
use crate::config::{parse_config, ConfigScope};
use crate::policy::OrgPolicy;

fn organization(id: &str, project: &str, revision: u64) -> Organization {
    Organization {
        id: id.into(),
        name: id.into(),
        owners: Vec::new(),
        projects: vec![project.into()],
        revision,
    }
}

/// The registered name is stable across workspaces. Reusing an old organization
/// name must never make its former profiles or grants current again.
/// Reached by: `crates/store/src/backend.rs`, `crates/server/src/dispatch/organizations.rs`
#[test]
fn names_only_reuse_defaults_within_one_ownership_generation() {
    let acme = organization("acme", "api", 2);
    let other = organization("team", "server", 5);
    let mut data = SharedSettings::default();
    data.register(&acme);
    data.register(&other);
    let original = [acme.clone(), other.clone()];
    let owner = SettingsOwner::for_project(&original, "api", true);
    let source = "forge: {poll: 30s}";
    data.set(owner.clone(), source.into());
    data.set(SettingsOwner::Personal {}, "forge: {poll: 45s}".into());
    assert!(data.validate_directory(&original).is_ok());
    assert_eq!(
        data.for_project(&original, "api", false),
        ProjectDefaults {
            owner: owner.clone(),
            source: source.to_owned(),
            generation: Some(2),
        }
    );
    assert_eq!(
        data.for_project(&original, "other", false).source,
        "forge: {poll: 45s}"
    );
    assert!(data.for_project(&original, "other", true).source.is_empty());
    assert!(data
        .for_project(&original, "server", true)
        .source
        .is_empty());
    assert!(data
        .validate_directory(&[acme.clone(), organization("team", "api", 6)])
        .is_err());
    assert!(data
        .validate_directory(std::slice::from_ref(&other))
        .is_err());
    data.forget("acme");
    let fresh = organization("acme", "api", 7);
    data.register(&fresh);
    let restarted: SharedSettings =
        serde_json::from_value(serde_json::to_value(data).unwrap()).unwrap();
    assert_eq!(
        restarted.for_project(&[fresh, other], "api", true),
        ProjectDefaults {
            owner,
            generation: Some(7),
            source: String::new(),
        }
    );
}

/// An organization can choose among trusted providers. It cannot define an
/// executable, route, credential, checkout or grant through a shared document.
/// Reached by: `crates/domain/src/config.rs`, `crates/server/src/dispatch/defaults.rs`
#[test]
fn a_shared_source_can_only_describe_work_across_repositories() {
    for bad in [
        "providers: {pilot: {cli: codex}}",
        "commands: {build: make}",
        "starter_agent_profiles: {builder: {provider: claude}}",
        "project: {base: trunk}",
        "forge: {remote: upstream}",
        "forge: {connector: example}",
        "side_chat: {tokens_per_day: 2M}",
        "secrets: {pilot: {env: PILOT_KEY}}",
        "permissions: {read: {mode: open}}",
        "assignments: {reviewer: missing}",
        "side_chat: {agent_profile: unknown}",
        "agent_profiles: {audit: {provider: missing}}",
        "agent_profiles: {audit: {provider: claude, fallback: [missing]}}",
    ] {
        assert!(validate_shared(bad, vec![], None).is_err(), "{bad}");
    }
    for invalid in [
        r#"{"kind":"personal","id":"acme"}"#,
        r#"{"kind":"organization"}"#,
        r#"{"kind":"server","project":"api"}"#,
        r#"{"kind":"project","id":"api"}"#,
    ] {
        assert!(
            serde_json::from_str::<SettingsOwner>(invalid).is_err(),
            "{invalid}"
        );
    }
}

/// A policy can exclude a branch of the fallback graph reached through a
/// role or the side chat. Visiting the same profile a second time terminates.
/// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/policy.rs`, `crates/domain/src/roles.rs`
#[test]
fn shared_roles_and_chat_check_the_entire_selected_chain() {
    let host = parse_config("agent_profiles: {lead: {provider: claude, fallback: [extra]}, extra: {provider: codex, fallback: [lead]}}", ConfigScope::Machine).unwrap();
    let policy = OrgPolicy {
        providers_allow: vec!["claude".into()],
        ..OrgPolicy::default()
    };
    for source in [
        "assignments: {reviewer: lead}",
        "side_chat: {agent_profile: lead}",
        "agent_profiles: {peer: {provider: claude, fallback: [codex/gpt-5.3-codex]}}",
    ] {
        validate_shared(source, vec![host.clone()], None).unwrap();
        let reason = validate_shared(source, vec![host.clone()], Some(&policy)).unwrap_err();
        assert!(reason.contains("codex"), "{source}: {reason}");
    }
    validate_shared("forge: {poll: 45s}", vec![host], Some(&policy)).unwrap();
}
