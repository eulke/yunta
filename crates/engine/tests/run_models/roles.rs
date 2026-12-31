//! A workflow, the destination's choices, and the actual sessions and evidence of a run.

use super::*;
use yunta_domain::config::ConfigScope;
use yunta_domain::ingestion::{
    ContentTrust, Destination, WorkItemEnvelope, WorkItemPayload, WorkItemPriority, WorkItemTarget,
};
use yunta_domain::roles::RoleSource;
use yunta_domain::settings::{ConfigEdit, SettingsOwner};
use yunta_engine::engine::WorkToAdmit;

fn portable(src: &str) -> String {
    src.replace(
        "role: builder,",
        "role: builder, roles: {builder: {cli: codex, model: gpt-6.2-sol, effort: high}},",
    )
}

fn use_agent_profile(workflow: &str, at: &str, name: &str) -> RunRequest {
    let mut req = request(workflow, &[]);
    req.agent_profiles
        .insert(at.into(), AgentName::parse(name).unwrap());
    req
}

fn shared_choice(name: &str, provider: &str, model: &str) -> String {
    format!("agent_profiles: {{{name}: {{provider: {provider}, model: {model}}}}}\nassignments: {{builder: {name}}}\n")
}

fn publish_defaults(engine: &Engine, projects: &[&str], shared: &str) {
    publish_generation(engine, projects, shared, 1);
}

fn publish_generation(engine: &Engine, projects: &[&str], shared: &str, generation: u64) {
    let store = engine.store_arc();
    let next = store
        .workspace_head("catalog")
        .unwrap()
        .map_or(1, |(seq, _)| seq + 1);
    let body = serde_json::json!({
        "actor": "admin", "revision": next, "items": [],
        "organizations": [{"id": "acme", "name": "Acme", "owners": ["admin"], "projects": projects}],
        "defaults": {
            "personal": shared_choice("personal", "claude", "haiku"),
            "server": shared_choice("server", "claude", "opus"),
            "organizations": {"acme": shared},
            "generations": {"acme": generation}
        }
    });
    assert!(store
        .append_workspace_event("catalog", next, &body.to_string())
        .unwrap());
}

/// The first checkout runs with detected providers without writing personal settings.
/// Reached by: `crates/engine/src/workflows.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/config.rs`
#[tokio::test]
async fn project_init_leaves_the_owner_untouched_and_runs_the_starter_pack() {
    let project = Project::new(&[]);
    let path = project.dir("repo/.yunta/config.yaml");
    std::fs::remove_file(&path).unwrap();
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let catalog = || engine.store_arc().workspace_head("catalog").unwrap();
    let original = catalog();
    let preview = engine.init_project(false, true).unwrap();
    assert!(!path.exists());
    assert!(!project.dir("repo/.yunta/packs").exists());
    assert!(!preview.wrote_config);
    assert_eq!(catalog(), original);
    let applied = engine.init_project(false, false).unwrap();
    assert!(applied.wrote_config);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), preview.config_yaml);
    assert!(!project.dir("person/config.yaml").exists());
    assert_eq!(catalog(), original);
    for workflow in ["review", "fix", "workflow-builder"] {
        let mut req = request(workflow, &[]);
        req.request = Some("Review the change".to_owned());
        let report = preflight(&engine, &req);
        assert!(report.ok(), "{workflow}: {:#?}", report.issues);
        if workflow == "review" {
            let run = engine.start_run(&req, alice()).await.unwrap();
            assert_eq!(run.status, RunStatus::Waiting);
        }
    }
}

/// A generated profile cannot mask a shared assignment to the same name.
/// Reached by: `crates/engine/src/workflows.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/domain/src/config.rs`, `crates/domain/src/roles.rs`
#[tokio::test]
async fn project_init_inherits_a_builder_assigned_before_or_after_registration() {
    for before in [true, false] {
        let project = Project::new(&[("bare", BUILD)]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let assign = || {
            publish_defaults(
                &engine,
                &["default"],
                &shared_choice("builder", "codex", "gpt-astra"),
            )
        };
        if before {
            assign();
        }
        let init = engine.init_project(true, false).unwrap();
        if !before {
            assign();
        }
        let req = request("bare", &[]);
        let report = preflight(&engine, &req);
        assert!(report.ok(), "before = {before}: {:#?}", report.issues);
        let binding = report.execution.steps[0].seats[0].binding.as_ref().unwrap();
        assert_eq!(binding.source, RoleSource::Assignment(ConfigScope::Shared));
        let run = engine.start_run(&req, alice()).await.unwrap();
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            [format!("build: {ASTRA}")]
        );

        let preview = |edits: &[ConfigEdit]| {
            engine
                .preview_config(ConfigScope::Project, &init.config_yaml, edits, true)
                .unwrap()
        };
        let form = preview(&[]);
        assert!(form.values.get("agent_profiles").is_none());
        let catalog = form.catalog.unwrap();
        let profiles = &catalog.agent_profiles;
        let builder = profiles.iter().find(|a| a.name == "builder").unwrap();
        assert_eq!(builder.model.as_deref(), Some("gpt-astra"));
        assert!(profiles.iter().any(|a| a.name == "reviewer"));
        let assigned = &catalog.assignments[&AgentName::parse("builder").unwrap()];
        assert_eq!(assigned.source, ConfigScope::Shared);
        assert!(assigned.problem.is_none());

        let local = preview(&[
            ConfigEdit::Set {
                path: vec!["agent_profiles".into(), "local".into()],
                value: serde_json::json!({"provider": "claude", "model": "opus"}),
            },
            ConfigEdit::Set {
                path: vec!["assignments".into(), "builder".into()],
                value: serde_json::json!("local"),
            },
        ]);
        assert_eq!(
            form.values["starter_agent_profiles"],
            local.values["starter_agent_profiles"]
        );
        project.configure(&local.source);
        assert!(!engine.init_project(false, false).unwrap().wrote_config);
        let report = preflight(&engine, &req);
        assert!(report.ok(), "{:#?}", report.issues);
        let seat = &report.execution.steps[0].seats[0];
        assert_eq!(seat.agent_profile.as_str(), "local");
        assert_eq!(
            seat.binding.as_ref().unwrap().source,
            RoleSource::Assignment(ConfigScope::Project)
        );
    }
}

/// A rebind names whichever layer supplies the profile after the edit.
/// Reached by: `crates/engine/src/engine/config_layers.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/drift.rs`
#[tokio::test]
async fn project_init_tracks_the_winning_profile_for_rebind() {
    let project = Project::new(&[("bare", BUILD)]);
    let engine = project.engine(quota_spent(1));
    engine.init_project(true, false).unwrap();
    let publish = |source: &str| publish_defaults(&engine, &["default"], source);
    publish("agent_profiles: {builder: {provider: claude, model: opus}}");
    let run = start(&engine, "bare", &[]).await;
    let heading = || failure(&engine, &run).config_drift.unwrap().heading;
    publish("");
    assert_eq!(
        heading(),
        yunta_domain::drift::heading(Some(ConfigScope::Project))
    );
    publish("agent_profiles: {builder: {provider: claude, model: haiku}}");
    assert_eq!(
        heading(),
        yunta_domain::drift::heading(Some(ConfigScope::Shared))
    );
    let rebound = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(
        ran(&rebound),
        [
            "build builder: Opus 5.6 medium",
            "build builder: Haiku 5.5 medium"
        ]
    );
}

/// Bare roles consult the owner's profiles. A portable default yields only to an assignment.
/// Reached by: `crates/engine/src/workflows.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/domain/src/config.rs`, `crates/domain/src/roles.rs`
#[tokio::test]
async fn project_init_preserves_portable_defaults_and_refuses_missing_profiles() {
    let project = Project::new(&[("bare", BUILD), ("portable", &portable(BUILD))]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    engine.init_project(true, false).unwrap();
    let publish = |source: &str| publish_defaults(&engine, &["default"], source);
    publish("agent_profiles: {builder: {provider: claude, model: opus}}");
    for (workflow, model) in [("bare", OPUS), ("portable", SOL)] {
        let run = start(&engine, workflow, &[]).await;
        assert_eq!(
            asked_of_the_clis(&engine, &run),
            [format!("build: {model}")]
        );
    }
    publish(&shared_choice("builder", "codex", "gpt-astra"));
    let run = start(&engine, "portable", &[]).await;
    assert_eq!(
        asked_of_the_clis(&engine, &run),
        [format!("build: {ASTRA}")]
    );
    let explicit = use_agent_profile("bare", "build", "missing");
    assert!(!preflight(&engine, &explicit).ok());
    assert!(engine.start_run(&explicit, alice()).await.is_err());

    publish("assignments: {builder: builder}");
    for workflow in ["bare", "portable"] {
        let req = request(workflow, &[]);
        assert!(!preflight(&engine, &req).ok());
        let refusal = engine.start_run(&req, alice()).await.unwrap_err();
        assert!(refusal.problem.contains("builder"), "{refusal:?}");
    }
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/store/src/backend.rs`, `crates/domain/src/roles.rs`
#[tokio::test]
async fn shared_defaults_follow_the_registration_and_a_running_agent_keeps_its_model() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let other = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(quota_spent(1));
    let alias = engine.for_project_root("api", project.dir("repo")).unwrap();
    let peer = engine.for_project_root("web", other.dir("repo")).unwrap();
    let chosen = |engine: &Engine| {
        let report = preflight(engine, &request("portable", &[]));
        assert!(report.ok(), "{report:#?}");
        report.execution.steps[0].seats[0].agent_profile.to_string()
    };
    let projects = ["api", "web"];
    publish_defaults(
        &engine,
        &projects,
        &shared_choice("team", "codex", "gpt-astra"),
    );
    assert_eq!(chosen(&engine), "personal");
    assert_eq!(chosen(&alias), "team");
    assert_eq!(chosen(&peer), "team");
    let run = alias
        .start_run_for_project(&request("portable", &[]), Some("api"), alice())
        .await
        .unwrap();
    let stopped = answer(&alias, &run, "stop", None).await.unwrap();
    publish_defaults(&engine, &projects, &shared_choice("team", "claude", "opus"));
    project.configure(&format!(
        "{AGENT_PROFILES}assignments: {{builder: spare}}\n"
    ));
    assert_eq!(chosen(&alias), "spare");
    assert_eq!(chosen(&peer), "team");
    project.configure("version: 1\n");
    assert_eq!(chosen(&alias), "team");
    for project in [&alias, &peer] {
        assert_eq!(
            ran(&start(project, "portable", &[]).await),
            ["build team: Opus 5.6 medium"]
        );
    }
    drop((alias, peer, engine));
    let reopened = project.engine(ProtocolTestMode::AutoFulfill);
    let alias = reopened
        .for_project_root("api", project.dir("repo"))
        .unwrap();
    let resumed = resume(&alias, &stopped, None, None).await.unwrap();
    assert_eq!(ran(&resumed), ["build team: GPT 6.3 Astra medium"; 2]);
    let replayed = alias.get_run(&run.id).unwrap();
    assert_eq!(ran(&replayed), ran(&resumed));
}

/// Reached by: `crates/engine/src/engine/config_layers.rs`, `crates/domain/src/settings.rs`, `crates/domain/src/config.rs`
#[test]
fn shared_defaults_preview_inherits_only_the_layers_above_the_one_being_edited() {
    let project = Project::new(&[]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let rule = shared_choice("team", "codex", "gpt-astra");
    let source = format!("{rule}forge: {{title: Shared}}\nmerge_queue: {{max_repairs: 5}}\nside_chat: {{agent_profile: team}}\n");
    publish_defaults(&engine, &["default"], &source);
    std::fs::write(
        project.dir("data/org-config.yaml"),
        "forge: {title: Operator}\n",
    )
    .unwrap();
    std::fs::create_dir_all(project.dir("person")).unwrap();
    std::fs::write(project.dir("person/config.yaml"), "invalid: person\n").unwrap();
    project.configure("invalid: project\n");
    let shared = engine.preview_shared_defaults(&source, &[]).unwrap();
    let catalog = shared.catalog.unwrap();
    assert_eq!(catalog.agent_profiles.len(), 1);
    assert_eq!(catalog.agent_profiles[0].name, "team");
    let title = shared
        .fields
        .iter()
        .find(|field| field.path == ["forge", "title"])
        .unwrap();
    assert_eq!(
        title.rules.as_ref().unwrap().inherited.as_deref(),
        Some("Operator")
    );

    let reset = ConfigEdit::Unset {
        path: vec!["forge".into(), "title".into()],
    };
    let draft = engine
        .preview_config(
            ConfigScope::Project,
            "forge: {title: Local}\n",
            &[reset],
            true,
        )
        .unwrap();
    let title = draft
        .fields
        .iter()
        .find(|field| field.path == ["forge", "title"])
        .unwrap();
    assert_eq!(title.effective.as_deref(), Some("Shared"));
    assert_eq!(
        title.rules.as_ref().unwrap().origin.as_deref(),
        Some("Shared defaults")
    );
    assert!(!draft.source.contains("team"));
    let assignment = &draft.catalog.unwrap().assignments[&AgentName::parse("builder").unwrap()];
    assert_eq!(assignment.source, ConfigScope::Shared);
    project.configure("version: 1\n");
    let effective = engine
        .validate_config_for_start(true, false)
        .unwrap()
        .effective;
    assert_eq!(
        effective
            .host
            .side_chat
            .agent_profile
            .as_ref()
            .unwrap()
            .as_str(),
        "team"
    );
    assert_eq!(
        engine.effective_merge_queue_config().unwrap().max_repairs,
        5
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn shared_defaults_use_installation_mode_and_keep_private_settings_out_of_other_owners() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = Arc::new(project.engine(ProtocolTestMode::AutoFulfill));
    let team = shared_choice("team", "codex", "gpt-astra");
    publish_defaults(&engine, &[], &team);
    std::fs::create_dir_all(project.dir("person")).unwrap();
    std::fs::write(
        project.dir("person/config.yaml"),
        shared_choice("private", "claude", "opus"),
    )
    .unwrap();
    let role = |allow_person| {
        let report = engine
            .preflight_scoped(&request("portable", &[]), allow_person)
            .unwrap();
        assert!(report.ok(), "{report:#?}");
        report.execution.steps[0].seats[0].agent_profile.to_string()
    };
    assert_eq!(role(true), "private");
    assert_eq!(role(false), "personal");
    let preloaded = engine.validate_config_for_start(false, true).unwrap();
    publish_defaults(&engine, &["default"], &team);
    let stale = engine
        .admit_work_item(
            &incoming("stale"),
            None,
            &alice(),
            Some(preloaded),
            None,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(stale.rule.as_deref(), Some("project_defaults_changed"));
    assert!(engine.list_runs().unwrap().is_empty());
    assert_eq!(role(true), "team");
    assert_eq!(role(false), "team");
    let admitted = engine
        .admit_work_item(&incoming("org"), None, &alice(), None, None, false)
        .await
        .unwrap();
    let run = engine.get_run(&admitted.run.run_id).unwrap();
    assert_eq!(seats(&run, "build"), ["builder: GPT 6.3 Astra · Medium"]);
    let logged = events(&engine, &run);
    let EventBody::RunCreated { config, .. } = &logged[0].body else {
        panic!("run creation")
    };
    assert_eq!(
        config.settings_owner,
        Some(SettingsOwner::Organization { id: "acme".into() })
    );
    assert!(!config
        .agent_profiles
        .contains_key(&AgentName::parse("private").unwrap()));
    engine.set_remote_mode(true);
    assert_eq!(role(true), "team");
    publish_defaults(&engine, &[], &team);
    assert_eq!(role(true), "server");
    assert_eq!(role(false), "server");
}

/// A locally hosted bridge keeps the personal owner's defaults and skips private files.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/server/src/dispatch/ingestion.rs`
#[tokio::test]
async fn shared_defaults_apply_to_bridge_work_without_private_overrides() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = Arc::new(project.engine(ProtocolTestMode::AutoFulfill));
    publish_defaults(&engine, &[], "");
    std::fs::create_dir_all(project.dir("person")).unwrap();
    std::fs::write(
        project.dir("person/config.yaml"),
        shared_choice("private", "claude", "opus"),
    )
    .unwrap();
    let run = engine
        .start_run(
            &request("portable", &[]),
            Actor::person("alice", Surface::Bridge),
        )
        .await
        .unwrap();
    assert_eq!(ran(&run), ["build personal: Haiku 5.5 medium"]);
    let mut relayed = alice();
    relayed.relayed_by = Some("chat".into());
    let item = engine
        .ingest_work_item(&incoming("relayed"), None, relayed)
        .await
        .unwrap();
    let run = engine.get_run(&item.run_id).unwrap();
    assert_eq!(ran(&run), ["build personal: Haiku 5.5 medium"]);
    let logged = events(&engine, &run);
    let EventBody::RunCreated { config, .. } = &logged[0].body else {
        panic!("run creation")
    };
    assert_eq!(config.settings_owner, Some(SettingsOwner::Personal {}));
    assert!(!config
        .agent_profiles
        .contains_key(&AgentName::parse("private").unwrap()));
}

/// Private workflows and pack checks stay with the personal registration on the same checkout.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/engine/src/workflows.rs`, `crates/engine/src/packs.rs`
#[tokio::test]
async fn shared_defaults_keep_private_workflows_and_packs_in_the_personal_project() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let team = engine.for_project_root("api", project.dir("repo")).unwrap();
    publish_defaults(
        &engine,
        &["api"],
        &shared_choice("team", "codex", "gpt-astra"),
    );
    std::fs::create_dir_all(project.dir("person/workflows")).unwrap();
    std::fs::write(
        project.dir("person/workflows/private.yaml"),
        portable(BUILD),
    )
    .unwrap();
    let operation = yunta_engine::engine::OperationContractDefinition {
        operation_name: "build",
        workflow: "private",
        allowed_inputs: &[],
        declared_outputs: &[],
        allow_person: true,
    };
    assert!(engine.allows_person(true));
    assert!(!engine.allows_person(false));
    assert!(!team.allows_person(true));
    assert!(engine
        .validate_operation_contract_definition(operation)
        .is_ok());
    assert!(team
        .validate_operation_contract_definition(operation)
        .is_err());
    assert_eq!(
        ran(&start(&engine, "private", &[]).await),
        ["build personal: Haiku 5.5 medium"]
    );
    assert!(team
        .start_run(&request("private", &[]), alice())
        .await
        .is_err());
    std::fs::create_dir_all(project.dir("person/packs/incomplete")).unwrap();
    engine.set_active_policy(Some(OrgPolicy {
        packs_require_signature: true,
        ..Default::default()
    }));
    assert!(!preflight(&engine, &request("portable", &[])).ok());
    assert!(preflight(&team, &request("portable", &[])).ok());
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/domain/src/config.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn shared_defaults_never_fall_back_to_a_workflow_when_authority_or_policy_refuses_them() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let req = request("portable", &[]);
    let accepted = shared_choice("team", "codex", "gpt-astra");
    publish_defaults(&engine, &["default"], &accepted);
    assert!(preflight(&engine, &req).ok());
    only(&engine, &[OPUS, SOL]);
    let refused = engine.start_run(&req, alice()).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("policy_model_denied"));
    engine.set_active_policy(None);
    publish_defaults(&engine, &["default"], "providers: {codex: {cli: claude}}\n");
    assert!(!preflight(&engine, &req).ok());
    let refused = engine.start_run(&req, alice()).await.unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("config_invalid"));
    let store = engine.store_arc();
    assert!(store.append_workspace_event("catalog", 3, "{").unwrap());
    let broken = engine.load_config_report();
    assert!(matches!(
        broken.invalid_layers().as_slice(),
        [(ConfigScope::Shared, _)]
    ));
    assert_eq!(
        broken.check_for_start(true).unwrap_err().rule.as_deref(),
        Some("config_invalid")
    );
    assert!(engine.list_runs().unwrap().is_empty());
    publish_defaults(&engine, &["default"], &accepted);
    assert!(preflight(&engine, &req).ok());
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/domain/src/drift.rs`
#[tokio::test]
async fn shared_defaults_rebind_only_within_the_owner_the_run_started_with() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(quota_spent(1));
    publish_defaults(
        &engine,
        &["default"],
        &shared_choice("personal", "claude", "opus"),
    );
    let run = start(&engine, "portable", &[]).await;
    publish_defaults(&engine, &[], "");
    let changed = answer(&engine, &run, "rebind", None).await.unwrap_err();
    assert_eq!(changed.rule.as_deref(), Some("agent_profile_binding"));
    publish_defaults(
        &engine,
        &["default"],
        &shared_choice("personal", "claude", "haiku"),
    );
    let drift = failure(&engine, &run).config_drift.unwrap();
    assert!(drift.heading.contains("shared"), "{drift:?}");
    let finished = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(
        ran(&finished),
        [
            "build personal: Opus 5.6 medium",
            "build personal: Haiku 5.5 medium"
        ]
    );
}

/// The same organization name with a different creation revision owns a different document.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`, `crates/domain/src/settings/shared.rs`, `crates/store/src/backend.rs`
#[tokio::test]
async fn shared_defaults_do_not_rebind_after_an_organization_id_is_reused() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(quota_spent(1));
    let choice = shared_choice("team", "claude", "opus");
    publish_generation(&engine, &["default"], &choice, 1);
    let run = start(&engine, "portable", &[]).await;
    let first = engine.load_config_report();
    publish_generation(&engine, &["default"], &choice, 2);
    let replaced = engine.load_config_report();
    assert_eq!(first.effective.run.settings_generation, Some(1));
    assert_eq!(replaced.effective.run.settings_generation, Some(2));
    assert_ne!(first.revision, replaced.revision);
    let denied = answer(&engine, &run, "rebind", None).await.unwrap_err();
    assert_eq!(denied.rule.as_deref(), Some("agent_profile_binding"));
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/engine/config_layers.rs`
#[tokio::test]
async fn shared_defaults_changed_during_preflight_require_a_new_check() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    publish_defaults(
        &engine,
        &["default"],
        &shared_choice("team", "codex", "gpt-astra"),
    );
    let start = yunta_protocol::methods::RunStartParams {
        run: request("portable", &[]),
        ..Default::default()
    };
    let refused = engine
        .admit_run_for_project_scoped(&start, None, alice(), true, None, |_| {
            assert!(preflight(&engine, &start.run).ok());
            publish_defaults(
                &engine,
                &["default"],
                &shared_choice("team", "claude", "opus"),
            );
            std::future::ready(Ok(()))
        })
        .await
        .unwrap_err();
    assert_eq!(refused.rule.as_deref(), Some("project_defaults_changed"));
    assert!(engine.list_runs().unwrap().is_empty());
}

/// A starter's same-name agent profile stays available for explicit choices. Only assignments
/// outrank the workflow's tested choice.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/reach.rs`, `crates/engine/src/execution.rs`, `crates/engine/src/projection.rs`
#[tokio::test]
async fn a_workflow_default_runs_beside_the_configured_agent_profile_of_the_same_name() {
    let project = Project::new(&[("portable", &portable(BUILD)), ("bare", BUILD)]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let report = preflight(&engine, &request("portable", &[]));
    assert!(report.ok(), "{report:#?}");
    let seat = &report.execution.steps[0].seats[0];
    let origin = seat.binding.as_ref().unwrap();
    assert_eq!(origin.role.as_str(), "builder");
    assert_eq!(origin.source, RoleSource::Workflow);
    let used = report
        .execution
        .agent_profiles
        .iter()
        .find(|entry| entry.name == seat.agent_profile)
        .unwrap();
    assert_eq!(used.workflow_role.as_ref(), Some(&origin.role));
    assert_eq!(used.model.as_ref().unwrap().id, SOL);
    let run = start(&engine, "portable", &[]).await;
    assert_eq!(asked_of_the_clis(&engine, &run), [format!("build: {SOL}")]);
    assert_eq!(ran(&run), ["build builder: GPT 6.2 Sol high"]);
    assert_eq!(seats(&run, "build"), ["builder: GPT 6.2 Sol · High"]);
    assert_eq!(
        ran(&start(&engine, "bare", &[]).await),
        ["build builder: Opus 5.6 high"]
    );
    for at in ["*", "build"] {
        let req = use_agent_profile("portable", at, "builder");
        let report = preflight(&engine, &req);
        assert!(report.ok(), "{report:#?}");
        assert!(report.execution.steps[0].seats[0].binding.is_none());
        let run = engine.start_run(&req, alice()).await.unwrap();
        assert_eq!(ran(&run), ["build builder: Opus 5.6 high"]);
    }
    let picked = start(&engine, "portable", &["@builder=claude-haiku-5-5"]).await;
    assert_eq!(ran(&picked), ["build builder: Haiku 5.5 high"]);
    let key = seat.agent_profile.as_str();
    for invalid in [
        use_agent_profile("portable", "build", key),
        request("portable", &[&format!("@{key}=claude-haiku-5-5")]),
    ] {
        assert!(!preflight(&engine, &invalid).ok());
        assert!(engine.start_run(&invalid, alice()).await.is_err());
    }
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/live_models.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn an_assignment_binds_once_and_persists_across_edits_and_replay() {
    let project = Project::new(&[("portable", &portable(GATED)), ("bare", BUILD)]);
    project.configure(&format!(
        "{AGENT_PROFILES}assignments: {{builder: spare, spare: plain}}\n"
    ));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    for workflow in ["portable", "bare"] {
        let req = request(workflow, &[]);
        let report = preflight(&engine, &req);
        assert!(report.ok(), "{report:#?}");
        let seat = &report.execution.steps[0].seats[0];
        assert_eq!(seat.agent_profile.as_str(), "spare");
        assert_eq!(seat.role.as_str(), "builder");
        assert_eq!(
            seat.binding.as_ref().unwrap().source,
            RoleSource::Assignment(ConfigScope::Project)
        );
    }
    let run = start(&engine, "bare", &[]).await;
    assert_eq!(ran(&run), ["build spare: GPT 6.3 Astra medium"]);
    let direct = use_agent_profile("bare", "build", "builder");
    assert_eq!(
        ran(&engine.start_run(&direct, alice()).await.unwrap()),
        ["build builder: Opus 5.6 high"]
    );
    let run = start(&engine, "portable", &[]).await;
    project.configure(AGENT_PROFILES);
    let finished = passes_its_gate(&engine, &run).await;
    assert_eq!(ran(&finished), ["build spare: GPT 6.3 Astra medium"]);
    assert_eq!(
        seats(&finished, "build"),
        ["builder: GPT 6.3 Astra · Medium"]
    );
    let replayed = engine.get_run(&finished.id).unwrap();
    assert_eq!(ran(&replayed), ran(&finished));
    assert_eq!(seats(&replayed, "build"), seats(&finished, "build"));
    let next = start(&engine, "portable", &[]).await;
    assert_eq!(
        ran(&passes_its_gate(&engine, &next).await),
        ["build builder: GPT 6.2 Sol high"]
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/reach.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn a_dangling_assignment_or_forbidden_model_stops_before_run_creation() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    project.configure(&format!(
        "{AGENT_PROFILES}assignments: {{builder: deleted}}\n"
    ));
    for picks in [&[][..], &["@builder=claude-haiku-5-5"]] {
        let req = request("portable", picks);
        let report = preflight(&engine, &req);
        assert!(
            !report.ok() && report.execution.steps.is_empty(),
            "{report:#?}"
        );
        let refusal = engine.start_run(&req, alice()).await.unwrap_err();
        assert!(refusal.problem.contains("deleted"), "{refusal:?}");
    }
    project.configure(AGENT_PROFILES);
    only(&engine, &[ASTRA, OPUS]);
    let req = request("portable", &[]);
    let report = preflight(&engine, &req);
    assert!(!report.ok(), "{report:#?}");
    assert_eq!(
        engine
            .start_run(&req, alice())
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("policy_model_denied")
    );
    assert!(engine.list_runs().unwrap().is_empty());
}

/// Reached by: `crates/engine/src/reach.rs`, `crates/engine/src/workflows.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/check.rs`
#[tokio::test]
async fn called_workflows_need_one_binding_and_literal_path_overrides_remain_literal() {
    let calls = "version: 1\nnodes:\n  first: {kind: call, workflow: one}\n  second: {kind: call, workflow: two, after: [first]}\n";
    let first = portable(BUILD);
    for other in [first.replace(SOL, ASTRA), BUILD.to_owned(), first.clone()] {
        let project = Project::new(&[("one", &first), ("two", &other), ("both", calls)]);
        let engine = project.engine(ProtocolTestMode::AutoFulfill);
        let req = request("both", &[]);
        let report = preflight(&engine, &req);
        let run = engine.start_run(&req, alice()).await;
        if first == other {
            assert!(report.ok(), "{report:#?}");
            assert_eq!(
                ran(&run.unwrap()),
                [
                    "first/build builder: GPT 6.2 Sol high",
                    "second/build builder: GPT 6.2 Sol high"
                ]
            );
        } else {
            assert!(!report.ok(), "{report:#?}");
            let refusal = run.unwrap_err();
            for word in ["builder", "first/build", "second/build", "Assign"] {
                assert!(refusal.problem.contains(word), "{refusal:?}");
            }
            assert!(engine.list_runs().unwrap().is_empty());
        }
        let literal = use_agent_profile("both", "second/build", "builder");
        let report = preflight(&engine, &literal);
        assert!(report.ok(), "{report:#?}");
        assert_eq!(
            ran(&engine.start_run(&literal, alice()).await.unwrap()),
            [
                "first/build builder: GPT 6.2 Sol high",
                "second/build builder: Opus 5.6 high"
            ]
        );
        project.configure(&format!(
            "{AGENT_PROFILES}assignments: {{builder: spare}}\n"
        ));
        let assigned = start(&engine, "both", &[]).await;
        assert_eq!(
            ran(&assigned),
            [
                "first/build spare: GPT 6.3 Astra medium",
                "second/build spare: GPT 6.3 Astra medium"
            ]
        );
    }
}

/// Reached by: `crates/engine/src/model_picks.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn two_roles_assigned_to_one_agent_profile_keep_separate_reviews_and_selectors() {
    let project = Project::new(&[("reviewed", REVIEWED)]);
    project.configure(&format!(
        "{AGENT_PROFILES}assignments: {{reviewer: spare, reviewer-alt: spare}}\n"
    ));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let same = request("reviewed", &[]);
    assert!(!preflight(&engine, &same).ok());
    assert_eq!(
        engine
            .start_run(&same, alice())
            .await
            .unwrap_err()
            .rule
            .as_deref(),
        Some("reviewers_share_model")
    );
    apart(
        &engine,
        saying("claude", vec![answers(HAIKU)]),
        saying("codex", vec![answers(ASTRA)]),
    );
    for pick in [
        "@reviewer=claude-haiku-5-5",
        "review@reviewer=claude-haiku-5-5",
    ] {
        let req = request("reviewed", &[pick]);
        let report = preflight(&engine, &req);
        assert!(report.ok(), "{report:#?}");
        let run = engine.start_run(&req, alice()).await.unwrap();
        assert_eq!(run.status, RunStatus::Finished, "{run:#?}");
        let mut reviewers: Vec<_> = run
            .sessions
            .iter()
            .filter_map(|session| {
                let role = session.accounting.as_ref()?.review_role.as_deref()?;
                Some((
                    role,
                    session.agent_profile.as_str(),
                    session.model_name.as_str(),
                ))
            })
            .collect();
        reviewers.sort();
        assert_eq!(
            reviewers,
            [
                ("reviewer", "spare", "Haiku 5.5"),
                ("reviewer-alt", "spare", "GPT 6.3 Astra")
            ]
        );
    }
}

/// The target and its fallback are literal names. An implicit pick on retry follows the role,
/// and cannot change the later step on a different role that has the same assignment.
/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/model_views.rs`, `crates/engine/src/model_picks.rs`
#[tokio::test]
async fn assigned_fallbacks_remain_literal_and_a_retry_names_only_its_role() {
    let both = format!("{}  second: {{kind: agent, after: [build], role: other, prompt: Check, outputs: {{summary: text}}}}\n", portable(BUILD));
    let project = Project::new(&[("both", &both)]);
    project.configure(&format!(
        "{AGENT_PROFILES}assignments: {{builder: backed, other: backed, backed: plain, spare: plain}}\n"
    ));
    let engine = project.engine(quota_spent(2));
    let run = start(&engine, "both", &[]).await;
    assert_eq!(
        ran(&run),
        [
            "build backed: Opus 5.6 medium",
            "build spare: GPT 6.3 Astra medium"
        ]
    );
    let stopped = failure(&engine, &run).stopped_on.unwrap();
    assert_eq!(stopped.role.as_str(), "builder");
    assert_eq!(stopped.review_role, None);
    let finished = answer(&engine, &run, "retry", Some(HAIKU)).await.unwrap();
    assert_eq!(finished.status, RunStatus::Finished);
    assert_eq!(
        &ran(&finished)[2..],
        [
            "build backed: Haiku 5.5 medium",
            "second backed: Opus 5.6 medium"
        ]
    );
}

/// Reached by: `crates/domain/src/workflow.rs`, `crates/engine/src/model_picks.rs`, `crates/engine/src/exec_loop/session.rs`
#[tokio::test]
async fn a_repeated_role_keeps_position_as_its_evidence_key() {
    let review = REVIEWED
        .replace("reviewer-alt", "reviewer")
        .replace("independence: model", "independence: provider");
    let project = Project::new(&[("review", &review)]);
    project.configure(&format!(
        "{AGENT_PROFILES}assignments: {{reviewer: spare}}\n"
    ));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let none = request("review", &[]);
    assert!(!preflight(&engine, &none).ok());
    assert!(engine.start_run(&none, alice()).await.is_err());
    let run = start(&engine, "review", &["review@review-2=claude-haiku-5-5"]).await;
    assert_eq!(run.status, RunStatus::Finished, "{:?}", run.failures);
    let mut reviews = events(&engine, &run)
        .into_iter()
        .filter_map(|event| match event.body {
            EventBody::ReviewCompleted { role, .. } => Some(role.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    reviews.sort();
    assert_eq!(reviews, ["review-1", "review-2"]);
}

fn incoming(id: &str) -> WorkToAdmit {
    let envelope = WorkItemEnvelope {
        source: "chat".parse().unwrap(),
        external_id: id.to_owned(),
        fingerprint: format!("chat:{id}"),
        idempotency_key: format!("request-{id}"),
        target: WorkItemTarget {
            project_id: "default".into(),
            workflow: "portable".into(),
            workspace: None,
            work_item: None,
            priority: WorkItemPriority::Normal,
        },
        trigger_actor: Default::default(),
        content_trust: ContentTrust::Internal,
        payload: WorkItemPayload {
            title: "Review".into(),
            ..Default::default()
        },
        asked: None,
        before: None,
    };
    let destination = Destination::of_target(&envelope.target);
    WorkToAdmit::new(envelope, destination)
}

/// A rejected chat item leaves no incident behind, so the same request can be retried after
/// the assignment is repaired. The remote server never uses the daemon owner's private role.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/reach.rs`, `crates/engine/src/launches.rs`
#[tokio::test]
async fn work_intake_and_preflight_use_the_callers_layers_and_freeze_the_same_model() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = Arc::new(project.engine(ProtocolTestMode::AutoFulfill));
    let personal = project.dir("person/config.yaml");
    std::fs::create_dir_all(personal.parent().unwrap()).unwrap();
    std::fs::write(&personal, "assignments: {builder: auditor}\n").unwrap();
    let req = request("portable", &[]);
    let work = incoming("local");
    assert!(!preflight(&engine, &req).ok());
    let err = engine
        .ingest_work_item(&work, None, alice())
        .await
        .unwrap_err();
    assert!(err.problem.contains("auditor"), "{err:?}");
    assert!(engine.list_runs().unwrap().is_empty());
    std::fs::write(
        &personal,
        "agent_profiles: {auditor: {provider: claude, model: haiku}}\nassignments: {builder: auditor}\n",
    )
    .unwrap();
    let personal = preflight(&engine, &req);
    assert!(personal.ok(), "{personal:#?}");
    assert_eq!(
        personal.execution.steps[0].seats[0].agent_profile.as_str(),
        "auditor"
    );
    let local = engine.ingest_work_item(&work, None, alice()).await.unwrap();
    let run = engine.get_run(&local.run_id).unwrap();
    assert_eq!(ran(&run), ["build auditor: Haiku 5.5 medium"]);
    let remote = engine
        .preflight_for_caller_with_mode(&req, PreflightMode::Launch, false, true)
        .unwrap();
    assert!(remote.ok(), "{remote:#?}");
    assert_eq!(
        remote.execution.steps[0].seats[0]
            .binding
            .as_ref()
            .unwrap()
            .source,
        RoleSource::Workflow
    );
    let submitted = engine
        .admit_work_item(&incoming("remote"), None, &alice(), None, None, false)
        .await
        .unwrap();
    let run = engine.get_run(&submitted.run.run_id).unwrap();
    assert_eq!(seats(&run, "build"), ["builder: GPT 6.2 Sol · High"]);
    assert!(!serde_json::to_string(&events(&engine, &run))
        .unwrap()
        .contains("auditor"));
    let denied = OrgPolicy {
        models_allow: vec![OPUS.into()],
        ..OrgPolicy::default()
    };
    let denied = engine
        .admit_work_item(
            &incoming("denied"),
            Some(&denied),
            &alice(),
            None,
            None,
            false,
        )
        .await
        .unwrap_err();
    assert_eq!(denied.rule.as_deref(), Some("policy_model_denied"));
}

/// Reached by: `crates/engine/src/reach.rs`, `crates/engine/src/engine.rs`, `crates/engine/src/workflows.rs`
#[tokio::test]
async fn an_unentered_call_cannot_switch_the_frozen_role_after_a_gate() {
    let root = "version: 1\nnodes:\n  approve: {kind: gate, options: [{id: go}]}\n  child: {kind: call, workflow: portable, after: [approve]}\n";
    let source = portable(BUILD);
    let project = Project::new(&[("portable", &source), ("gated", root)]);
    project.configure("version: 1\n");
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let report = preflight(&engine, &request("gated", &[]));
    assert!(report.ok(), "{report:#?}");
    let run = start(&engine, "gated", &[]).await;
    let answer = gate_answer(&engine, &run);
    let before = events(&engine, &run);
    let child = project.dir("repo/.yunta/workflows/portable.yaml");
    std::fs::write(&child, source.replace(SOL, ASTRA)).unwrap();
    let changed = engine.resolve_decision(&answer, alice()).await.unwrap_err();
    assert_eq!(changed.rule.as_deref(), Some("role_workflow_changed"));
    assert_eq!(events(&engine, &run).len(), before.len());
    std::fs::write(&child, &source).unwrap();
    let finished = engine.resolve_decision(&answer, alice()).await.unwrap();
    assert_eq!(ran(&finished), ["child/build builder: GPT 6.2 Sol high"]);
    std::fs::write(&child, source.replace(SOL, ASTRA)).unwrap();
    let replay = engine.get_run(&run.id).unwrap();
    assert_eq!(ran(&replay), ran(&finished));
    assert_eq!(
        asked_of_the_clis(&engine, &replay),
        [format!("child/build: {SOL}")]
    );
}

/// Reached by: `crates/engine/src/live_models.rs`, `crates/engine/src/engine.rs`, `crates/domain/src/roles.rs`
#[tokio::test]
async fn a_resume_refuses_a_different_login_and_still_accepts_a_literal_agent_profile() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(quota_spent(1));
    let report = preflight(&engine, &request("portable", &[]));
    let private = report.execution.steps[0].seats[0].agent_profile.as_str();
    let run = start(&engine, "portable", &[]).await;
    let stopped = answer(&engine, &run, "stop", None).await.unwrap();
    assert_eq!(
        stopped.stopped_on.as_ref().unwrap().role.as_str(),
        "builder"
    );
    assert!(!serde_json::to_string(&stopped).unwrap().contains(private));
    let before = events(&engine, &stopped).len();
    let denied = resume(&engine, &stopped, Some(private), None)
        .await
        .unwrap_err();
    assert_eq!(denied.rule.as_deref(), Some("unknown_agent_profile"));
    let personal = project.dir("person/config.yaml");
    std::fs::create_dir_all(personal.parent().unwrap()).unwrap();
    std::fs::write(&personal, "providers: {codex: {cli: claude}}\n").unwrap();
    let changed = resume(&engine, &stopped, None, None).await.unwrap_err();
    assert_eq!(changed.rule.as_deref(), Some("role_provider_changed"));
    assert_eq!(events(&engine, &stopped).len(), before);
    std::fs::remove_file(personal).unwrap();
    let finished = resume(&engine, &stopped, Some("builder"), None)
        .await
        .unwrap();
    assert_eq!(
        ran(&finished),
        [
            "build builder: GPT 6.2 Sol high",
            "build builder: Opus 5.6 high"
        ]
    );
}

/// Reached by: `crates/engine/src/engine.rs`, `crates/domain/src/drift.rs`
#[tokio::test]
async fn rebind_refuses_a_project_capture_of_a_personal_assignment() {
    let project = Project::new(&[("portable", &portable(BUILD))]);
    let engine = project.engine(quota_spent(1));
    std::fs::create_dir_all(project.dir("person")).unwrap();
    std::fs::write(
        project.dir("person/config.yaml"),
        "agent_profiles: {auditor: {provider: claude, model: opus}}\nassignments: {builder: auditor}\n",
    )
    .unwrap();
    let run = start(&engine, "portable", &[]).await;
    let before = events(&engine, &run).len();
    project.configure(&format!(
        "{AGENT_PROFILES}  auditor: {{provider: codex, model: gpt-astra}}\n"
    ));
    let denied = answer(&engine, &run, "rebind", None).await.unwrap_err();
    assert_eq!(denied.rule.as_deref(), Some("agent_profile_binding"));
    assert_eq!(events(&engine, &run).len(), before);
    let finished = answer(&engine, &run, "retry", None).await.unwrap();
    assert_eq!(ran(&finished), ["build auditor: Opus 5.6 medium"; 2]);
}

/// A request supplies the step's default profile. A fallback that sorts first must stay a
/// fallback when the run reopens without the source of a call it has yet to enter.
/// Reached by: `crates/engine/src/engine.rs`, `crates/engine/src/reach.rs`, `crates/engine/src/live_models.rs`, `crates/domain/src/drift.rs`
#[tokio::test]
async fn a_rebound_fallback_cannot_take_the_default_seat_on_replay() {
    let root = format!(
        "{}  next: {{kind: call, workflow: later, after: [build]}}\n",
        BUILD.replace("role: builder, ", "")
    );
    let project = Project::new(&[("root", &root), ("later", BUILD)]);
    project.configure("agent_profiles: {builder: {provider: claude, model: opus}}\n");
    let engine = project.engine(quota_spent(3));
    let req = use_agent_profile("root", "*", "builder");
    let report = preflight(&engine, &req);
    assert!(report.ok(), "{report:#?}");
    let run = engine.start_run(&req, alice()).await.unwrap();
    let profiles = "agent_profiles:
  builder: {provider: claude, model: opus, fallback: [alternate]}
  alternate: {provider: codex, model: gpt-astra}
";
    project.configure(profiles);
    let run = answer(&engine, &run, "rebind", None).await.unwrap();
    assert_eq!(
        ran(&run),
        [
            "build builder: Opus 5.6 medium",
            "build builder: Opus 5.6 medium",
            "build alternate: GPT 6.3 Astra medium",
        ]
    );
    assert_eq!(seats(&run, "build"), ["builder: Opus 5.6 · Medium"]);
    drop(engine);
    let later = project.dir("repo/.yunta/workflows/later.yaml");
    std::fs::remove_file(&later).unwrap();
    project.configure(&profiles.replace("opus", "haiku"));
    let engine = project.engine(ProtocolTestMode::AutoFulfill);
    let replayed = engine.get_run(&run.id).unwrap();
    assert_eq!(seats(&replayed, "build"), seats(&run, "build"));
    let decision = failure(&engine, &replayed);
    assert_eq!(decision.stopped_on.unwrap().role.as_str(), "builder");
    let drift = decision.config_drift.unwrap();
    assert_eq!(drift.agent_profiles.len(), 1);
    assert_eq!(drift.agent_profiles[0].agent_profile.as_str(), "builder");

    std::fs::write(later, BUILD).unwrap();
    let finished = answer(&engine, &replayed, "retry", None).await.unwrap();
    assert_eq!(finished.status, RunStatus::Finished);
    assert_eq!(ran(&finished)[3], "build builder: Opus 5.6 medium");
}
