//! An agent profile choice must mean the same thing wherever a workflow starts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::check::{check_local_workflow, CheckProfile};
use crate::config::{parse_config, resolve_layers};
use crate::settings::{layered_form, ConfigEdit};
use crate::workflow::parse_workflow;

const REVIEW: &str = r#"
version: 1
defaults:
  role: reviewer
  roles:
    reviewer: {cli: codex, model: gpt-5.3-codex, effort: high}
  on_failure: {"*": ask}
nodes:
  read: {kind: agent, prompt: Review, permissions: edit, scope: tree}
"#;

fn name(key: &str) -> AgentName {
    AgentName::parse(key).unwrap()
}

fn assignment(cfg: &Config) -> &RoleAssignment {
    cfg.run.assignments.get(&name("reviewer")).unwrap()
}

fn config(source: &str) -> Config {
    resolve_layers(&[parse_config(source, ConfigScope::Person).unwrap()])
}

/// Reached by: `crates/domain/src/workflow.rs`, `crates/domain/src/model.rs`
#[test]
fn a_role_contains_a_builtin_cli_one_fixed_model_and_an_optional_effort_only() {
    let recipe =
        |body: &str| REVIEW.replace("cli: codex, model: gpt-5.3-codex, effort: high", body);
    for bad in [
        "provider: codex, model: gpt-5.3-codex",
        "cli: codex",
        "model: gpt-5.3-codex",
        "cli: agy, model: gemini-3.1-pro",
        "cli: custom, model: gpt-5.3-codex",
        "cli: codex, model: auto",
        "cli: codex, model: gpt",
        "cli: codex, model: gpt-5-latest",
        "cli: codex, model: gpt-5.3-codex:high",
        "cli: codex, model: account/gpt-5.3-codex",
        "cli: codex, model: gpt-5.3-codex --config",
        "cli: codex, model: gpt-5.3-codex, effort: giant",
        "cli: claude, model: gpt-5.3-codex",
        "cli: claude, model: opus",
    ] {
        assert!(parse_workflow(&recipe(bad)).is_err(), "{bad}");
    }
    for field in [
        "provider",
        "command",
        "secrets",
        "hosts",
        "fallback",
        "permissions",
        "env",
        "gateway",
    ] {
        let src = recipe(&format!("cli: codex, model: gpt-5.3-codex, {field}: x"));
        assert!(parse_workflow(&src).is_err(), "{field}");
    }
    for good in [
        "cli: claude, model: claude-opus-5-6",
        "cli: codex, model: o3",
        "cli: antigravity, model: gemini-3.1-pro",
    ] {
        let result = parse_workflow(&recipe(good));
        assert!(result.is_ok(), "{good}: {result:?}");
    }
    for bad in [
        "Reviewer: auditor",
        "reviewer: Bad",
        "reviewer: [auditor]",
        "reviewer: {role: auditor}",
    ] {
        assert!(
            parse_config(&format!("assignments: {{{bad}}}"), ConfigScope::Project).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_workflow_supplies_a_role_and_an_assignment_can_replace_it() {
    let workflow = parse_workflow(REVIEW).unwrap();
    let layer = parse_config(
        "agent_profiles: {auditor: {provider: claude}}\nassignments: {reviewer: auditor}",
        ConfigScope::Person,
    )
    .unwrap();
    for cfg in [resolve_layers(&[]), resolve_layers(&[layer])] {
        check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).unwrap();
    }
}

/// A person and each project can override one role and leave the others inherited.
/// Reached by: `crates/domain/src/settings.rs`, `crates/domain/src/settings/controls.rs`
#[test]
fn assignments_inherit_per_role_and_removing_one_restores_the_previous_choice() {
    let parents = vec![
        parse_config(
            "agent_profiles: {team: {provider: codex}}\nassignments: {reviewer: team, builder: team}",
            ConfigScope::Machine,
        )
        .unwrap(),
        parse_config(
            "agent_profiles: {quality: {provider: claude}}\nassignments: {reviewer: quality}",
            ConfigScope::Organization,
        )
        .unwrap(),
        parse_config(
            "agent_profiles: {mine: {provider: claude}}\nassignments: {reviewer: mine}",
            ConfigScope::Person,
        )
        .unwrap(),
    ];
    for (depth, target) in [(1, "team"), (2, "quality"), (3, "mine")] {
        let cfg = resolve_layers(parents.get(..depth).unwrap());
        assert_eq!(assignment(&cfg).agent_profile, name(target));
        assert_eq!(assignment(&cfg).problem, None);
    }
    let form = |src, edit| {
        layered_form(
            src,
            ConfigScope::Project,
            &[edit],
            parents.clone(),
            None,
            |_| (),
        )
        .unwrap()
    };
    let path = vec!["assignments".to_owned(), "reviewer".to_owned()];
    let draft = form(
        "# keep\n",
        ConfigEdit::Set {
            path: path.clone(),
            value: "quality".into(),
        },
    );
    let catalog = draft.catalog.unwrap();
    let assigned = catalog.assignments.get(&name("reviewer")).unwrap();
    assert_eq!(assigned.agent_profile, name("quality"));
    assert_eq!(assigned.source, ConfigScope::Project);
    assert_eq!(
        catalog.assignments.get(&name("builder")).unwrap().source,
        ConfigScope::Machine
    );
    let reset = form(&draft.source, ConfigEdit::Unset { path });
    assert!(reset.source.contains("# keep"));
    assert!(!reset.source.contains("reviewer"));
    let restored = reset
        .catalog
        .unwrap()
        .assignments
        .remove(&name("reviewer"))
        .unwrap();
    assert_eq!(restored.agent_profile, name("mine"));
    assert_eq!(restored.source, ConfigScope::Person);
}

/// A nearer catalog cannot capture any part of an inherited agent profile, even by supplying
/// a name that is missing at the assigning layer.
/// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/check.rs`
#[test]
fn inherited_assignments_do_not_follow_agent_profile_fallback_or_provider_redefinitions() {
    let source = "agent_profiles:\n  auditor: {provider: codex, fallback: [backup]}\n  backup: {provider: claude}\nassignments: {reviewer: auditor}";
    let team = parse_config(source, ConfigScope::Organization).unwrap();
    let workflow = parse_workflow(REVIEW).unwrap();
    for nearer in [
        "agent_profiles: {auditor: {provider: codex, fallback: [backup]}}",
        "agent_profiles: {backup: {provider: codex}}",
        "providers: {codex: {cli: claude}}",
        "providers: {claude: {cli: codex}}",
    ] {
        let inner = parse_config(nearer, ConfigScope::Person).unwrap();
        let cfg = resolve_layers(&[team.clone(), inner]);
        let failure = assignment(&cfg).problem.as_deref().unwrap();
        assert!(
            failure.contains("reviewer") && failure.contains("auditor"),
            "{failure}"
        );
        assert!(check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).is_err());
        let reassign = format!("{nearer}\nassignments: {{reviewer: auditor}}");
        let inner = parse_config(&reassign, ConfigScope::Person).unwrap();
        let cfg = resolve_layers(&[team.clone(), inner]);
        assert_eq!(assignment(&cfg).problem, None, "{nearer}");
        check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).unwrap();
    }
    let assignment_only =
        parse_config("assignments: {reviewer: auditor}", ConfigScope::Person).unwrap();
    let supply = parse_config(
        "agent_profiles: {auditor: {provider: codex}}",
        ConfigScope::Project,
    )
    .unwrap();
    let cfg = resolve_layers(&[assignment_only, supply]);
    assert!(assignment(&cfg).problem.is_some());
    assert!(check_local_workflow(workflow, &cfg, CheckProfile::Standard).is_err());
}

/// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/check.rs`
#[test]
fn portable_defaults_follow_the_cli_gateway_and_reject_hidden_or_ambiguous_clis() {
    let workflow = parse_workflow(REVIEW).unwrap();
    for bad in [
        "providers: {codex: {cli: claude}}",
        "providers: {codex: {cli: codex, command: [other]}}",
        "providers:\n  east: {cli: codex, gateway: 'https://east.example.org'}\n  west: {cli: codex, gateway: 'https://west.example.org'}",
    ] {
        let cfg = config(bad);
        assert!(check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).is_err(), "{bad}");
    }
    let mut cfg = config("providers: {east: {cli: codex, gateway: 'https://east.example.org'}}");
    check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).unwrap();
    let mut choices = RoleChoices::default();
    let at = NodePath::parse("review").unwrap();
    choices
        .observe(
            &name("reviewer"),
            &workflow.defaults,
            &at,
            &cfg.run,
            Some(&cfg.host),
        )
        .unwrap();
    choices.prepare(&mut cfg).unwrap();
    let serialized = serde_json::to_string(&cfg.run).unwrap();
    assert!(!serialized.contains("https://"), "{serialized}");
    let frozen: RunConfig = serde_json::from_str(&serialized).unwrap();
    frozen.role_plan.check_host(&cfg.host).unwrap();
    assert!(frozen.role_plan.check_host(&HostConfig::default()).is_err());
}

/// A login can supply credentials without redirecting the CLI chosen by a workflow.
/// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/check.rs`
#[test]
fn portable_defaults_accept_the_same_trusted_cli_and_refuse_a_changed_executable() {
    let workflow = parse_workflow(REVIEW).unwrap();
    let login = "providers: {codex: {cli: codex, secrets: [{OPENAI_API_KEY: KEY}]}}";
    for scope in [
        ConfigScope::Machine,
        ConfigScope::Organization,
        ConfigScope::Person,
    ] {
        let mut cfg = resolve_layers(&[parse_config(login, scope).unwrap()]);
        check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).unwrap();
        let mut choices = RoleChoices::default();
        choices
            .observe(
                &name("reviewer"),
                &workflow.defaults,
                &NodePath::parse("review").unwrap(),
                &cfg.run,
                Some(&cfg.host),
            )
            .unwrap();
        choices.prepare(&mut cfg).unwrap();
        cfg.run.role_plan.check_host(&cfg.host).unwrap();
        assert!(!serde_json::to_string(&cfg.run)
            .unwrap()
            .contains("OPENAI_API_KEY"));
        cfg.host.providers.values_mut().next().unwrap().command = vec!["other".into()];
        assert!(cfg.run.role_plan.check_host(&cfg.host).is_err());
    }
    for scope in [
        Some(ConfigScope::Project),
        Some(ConfigScope::RunFlags),
        None,
    ] {
        let mut cfg = config(login);
        cfg.host.providers.values_mut().next().unwrap().source_scope = scope;
        assert!(check_local_workflow(workflow.clone(), &cfg, CheckProfile::Standard).is_err());
    }
}

/// Workflow authors request roles. Only configuration layers can name installed profiles.
/// Reached by: `crates/domain/src/workflow.rs`, `crates/domain/src/config.rs`
#[test]
fn role_and_profile_keys_are_not_interchangeable() {
    let workflow = "version: 1\ndefaults: {role: builder}\nnodes:\n  review: {kind: agent, roles: [reviewer, auditor]}\n";
    parse_workflow(workflow).unwrap();
    parse_config(
        "agent_profiles: {builder: {provider: codex}}",
        ConfigScope::Person,
    )
    .unwrap();
    for (key, source) in [
        ("runner", workflow.replace("role:", "runner:")),
        (
            "runner",
            workflow.replace("roles: [reviewer, auditor]", "runner: reviewer"),
        ),
        ("runners", workflow.replace("roles:", "runners:")),
        ("agent_profile", workflow.replace("role:", "agent_profile:")),
    ] {
        let error = parse_workflow(&source).unwrap_err();
        assert!(error.message.contains(key), "{error:?}");
    }
    for key in ["runners", "roles"] {
        let source = format!("{key}: {{builder: {{provider: codex}}}}");
        let error = parse_config(&source, ConfigScope::Person).unwrap_err();
        assert!(error.message.contains(key), "{error:?}");
    }
}
