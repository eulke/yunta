//! Deterministic GPUI contract tests for native Desktop workspace,
//! organization, and team administration, server permission projections,
//! Work Items with published operation inputs, and multi-repository initiatives.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Focusable as _, TestAppContext, VisualTestContext};
use serde_json::{json, Value};
use tokio::sync::Notify;
use yunta_desktop::workspace::{StartField, WorkspaceCreationNotice};
use yunta_desktop::workspaces_model::{
    effective_project_access, format_operation_inputs_for_display, runnable_projects,
    AdminEditorMode, AutomationRule, InitiativeEditorDraft, Operation, OperationContract,
    Organization, OrganizationEditorDraft, Team, TeamEditorDraft, WorkDiagnosisSuggestion,
    WorkHistoryEntry, WorkInboxState, WorkItem, WorkRunSummary, Workspace, WorkspaceAdminTab,
    WorkspaceEditorDraft, WorkspaceWorkflowEntry,
};
use yunta_desktop::{
    DaemonConnection, DaemonOption, DesktopStore, DesktopTransport, FactorySection, MainWindow,
    PersistedWorkspaceGeometry, WindowOrigin, WorkSubtab,
};
use yunta_domain::event::{DecisionKind, RunOutcome, RunStatus, RunTarget};
use yunta_domain::id::{DecisionId, NodePath, OptionId, ProjectId, RunId};
use yunta_domain::initiative::{
    check_initiative_spec, initial_initiative_view, InitiativeSpec, InitiativeStageSpec,
    InitiativeStageStatus, InitiativeState, InitiativeView, StageWaitFor, UpstreamNoChangesPolicy,
};
use yunta_domain::routing::{AutomationConditions, AutomationSource, DiagnosisMode};
use yunta_domain::workspaces::{Access, Channel, Member, WorkAction, WorkExplanation, WorkStatus};
use yunta_protocol::error::{ErrorCode, ProtocolError};
use yunta_protocol::methods::{InitiativeCheckResult, Method, Role};
use yunta_protocol::views::{
    DaemonStatusView, DecisionMenuEntry, DecisionSummaryView, DecisionView, MigrationPlanView,
    Page, PreflightReport, RouteView, RunTargetView, RunView, UsageView,
};

/// Switching projects or workspaces must never send another destination's request or inputs.
/// Reached by: `crates/desktop/src/workspace.rs`, `crates/desktop/src/connection.rs`
#[test]
fn start_drafts_follow_the_workspace_and_project_even_for_the_same_workflow() {
    let daemon = DaemonOption {
        id: "local:/tmp/yunta-drafts.sock".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let mut store = DesktopStore::new(
        daemon.clone(),
        vec![daemon],
        PersistedWorkspaceGeometry::default(),
        None,
    );
    for id in ["payments", "support"] {
        store.workspace_picker.items.push(Workspace {
            id: id.into(),
            projects: vec!["api".into(), "docs".into()],
            project_access: Some(BTreeMap::from([
                ("api".into(), Access::Run),
                ("docs".into(), Access::Run),
            ])),
            ..Default::default()
        });
    }
    for (workspace, project, ticket) in [
        ("payments", "api", "PAY-1"),
        ("payments", "docs", "PAY-2"),
        ("support", "api", "SUP-1"),
    ] {
        assert!(store.select_workspace(Some(workspace.into()), Some(project.into())));
        assert!(store.start_draft().request.is_empty());
        assert!(store.start_draft().inputs.is_empty());
        assert!(store.start_draft().runners.is_empty());
        store
            .start_draft_mut()
            .runners
            .entry("ship".into())
            .or_default()
            .insert(
                "review".into(),
                yunta_domain::id::RunnerName::parse("backup").unwrap(),
            );
        store.start_draft_mut().workflow = "ship".into();
        store.type_start_text("ship", &StartField::Request, format!("Ship {ticket}"));
        store.type_start_text("ship", &StartField::Input("ticket".into()), ticket.into());
    }
    assert!(store.select_workspace(Some("payments".into()), Some("api".into())));
    assert!(store.start_preflight.is_none());
    assert_eq!(store.effective_start_workflow(), "ship");
    let run = store.start_run_request_for("ship");
    assert_eq!(run.workspace.as_deref(), Some("payments"));
    assert_eq!(run.project.as_deref(), Some("api"));
    assert_eq!(run.request.as_deref(), Some("Ship PAY-1"));
    assert_eq!(run.inputs["ticket"], "PAY-1");
    assert_eq!(run.runners["review"].as_str(), "backup");
    assert!(store.start_run_request_for("another").runners.is_empty());
}

/// Changing project preserves a dirty layer and prevents an old read from
/// overwriting the editor, even if the user returns to the same project.
/// Reached by: `crates/desktop/src/workspace.rs`, `crates/desktop/src/connection.rs`
#[test]
fn settings_follow_the_selected_project_and_keep_its_unsaved_source() {
    use yunta_desktop::workspace::{ConfigScope, ConfigScopeEditorState};
    use yunta_protocol::views::ConfigSourceView;
    let daemon = DaemonOption {
        id: "local:settings".into(),
        label: "settings".into(),
        is_remote: false,
        is_preview: false,
    };
    let mut s = DesktopStore::new(daemon.clone(), vec![daemon], Default::default(), None);
    s.workspace_picker.items.push(Workspace {
        id: "team".into(),
        projects: vec!["api".into(), "docs".into()],
        ..Default::default()
    });
    let scope = ConfigScope::Project;
    assert!(s.select_workspace(Some("team".into()), Some("api".into())));
    s.config_editors.insert(
        scope,
        ConfigScopeEditorState::from_source_view(
            scope,
            ConfigSourceView {
                scope: "project".into(),
                source: "version: 1\n".into(),
                revision: Some("revision".into()),
            },
        ),
    );
    let text = "version: 1\n# api draft\n".to_owned();
    assert!(s.edit_config_draft(scope, text.clone()));
    let seq = s.config_scope_seq(scope);
    assert!(s.select_workspace(Some("team".into()), Some("docs".into())));
    assert!(!s.config_editors.contains_key(&scope));
    assert!(s.select_workspace(Some("team".into()), Some("api".into())));
    assert!(s.config_scope_seq(scope) > seq);
    assert_eq!(s.config_editors[&scope].draft_source, text);
    assert_eq!(
        s.config_editors[&scope].revision.as_deref(),
        Some("revision")
    );
}

fn test_daemon_status() -> Value {
    serde_json::to_value(DaemonStatusView {
        version: "0.1.1-test".into(),
        uptime_secs: 42,
        sandbox_backend: "seatbelt".into(),
        live_runs: 0,
        waiting_runs: 0,
        socket_path: "/tmp/yunta-ws-test.sock".into(),
        build_id: None,
        exe_path: None,
        exe_fingerprint: None,
        instance_id: None,
        active_clients: 1,
        failed_deliveries: 0,
        maintenance_reason: None,
        warnings: Vec::new(),
        trust: Default::default(),
        notices: Vec::new(),
    })
    .unwrap()
}

fn test_migration_plan() -> Value {
    serde_json::to_value(MigrationPlanView {
        ready: true,
        maintenance_mode: false,
        schema_version: 9,
        supported_schema_version: 9,
        projection_version: 1,
        supported_projection_version: 1,
        items: Vec::new(),
    })
    .unwrap()
}

fn wait_until(
    rt: &tokio::runtime::Runtime,
    main_cx: &mut VisualTestContext,
    store: &gpui::Entity<DesktopStore>,
    notify: &Arc<Notify>,
    cond: &dyn Fn(&DesktopStore) -> bool,
    label: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        main_cx.run_until_parked();
        if store.read_with(main_cx, |s, _| cond(s)) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        let n = Arc::clone(notify);
        let _ = rt.block_on(async move {
            tokio::time::timeout(Duration::from_millis(25), n.notified()).await
        });
    }
}

#[gpui::test]
fn workspace_admin_crud_first_org_warning_and_json_mode_hold(cx: &mut TestAppContext) {
    struct AdminMockTransport {
        orgs: Arc<Mutex<Vec<Organization>>>,
        teams: Arc<Mutex<Vec<Team>>>,
        workspaces: Arc<Mutex<Vec<Workspace>>>,
        enabled: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<(Method, Value)>>>,
        notify: Arc<Notify>,
    }

    impl DesktopTransport for AdminMockTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Admin)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let orgs = Arc::clone(&self.orgs);
            let teams = Arc::clone(&self.teams);
            let workspaces = Arc::clone(&self.workspaces);
            let enabled = Arc::clone(&self.enabled);
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(test_daemon_status()),
                    Method::MigrationPlan => Ok(test_migration_plan()),
                    Method::ProjectList => {
                        Ok(json!({ "items": ["shop=/srv/shop", "mobile=/srv/mobile"] }))
                    }
                    Method::WorkflowList | Method::RunList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::KnowledgeSources => Ok(json!({ "sources": [] })),
                    Method::WorkspaceEnabled => Ok(json!(enabled.load(Ordering::Acquire))),
                    Method::WorkspaceList => {
                        let items = workspaces.lock().unwrap().clone();
                        Ok(json!({ "items": items, "can_manage": true }))
                    }
                    Method::WorkspaceSave => {
                        let mut ws: Workspace =
                            serde_json::from_value(params["workspace"].clone()).unwrap();
                        ws.revision += 1;
                        ws.can_manage = Some(true);
                        ws.can_configure = Some(true);
                        ws.project_access = Some(
                            ws.projects
                                .iter()
                                .map(|p| (p.clone(), Access::Approve))
                                .collect(),
                        );
                        enabled.store(true, Ordering::Release);
                        let mut g = workspaces.lock().unwrap();
                        g.retain(|item| item.id != ws.id);
                        g.push(ws.clone());
                        Ok(serde_json::to_value(ws).unwrap())
                    }
                    Method::WorkspaceRemove => {
                        let id = params["id"].as_str().unwrap().to_string();
                        workspaces.lock().unwrap().retain(|w| w.id != id);
                        Ok(json!({ "ok": true }))
                    }
                    Method::OrganizationList => {
                        let items = orgs.lock().unwrap().clone();
                        let managed_ids: Vec<String> = items.iter().map(|o| o.id.clone()).collect();
                        Ok(json!({
                            "items": items,
                            "can_manage": true,
                            "can_create": true,
                            "managed_ids": managed_ids,
                        }))
                    }
                    Method::OrganizationSave => {
                        let mut org: Organization =
                            serde_json::from_value(params["organization"].clone()).unwrap();
                        org.revision += 1;
                        enabled.store(true, Ordering::Release);
                        let mut g = orgs.lock().unwrap();
                        g.retain(|item| item.id != org.id);
                        g.push(org.clone());
                        Ok(serde_json::to_value(org).unwrap())
                    }
                    Method::OrganizationRemove => {
                        let id = params["id"].as_str().unwrap().to_string();
                        orgs.lock().unwrap().retain(|o| o.id != id);
                        Ok(json!({ "ok": true }))
                    }
                    Method::TeamList => {
                        let items = teams.lock().unwrap().clone();
                        Ok(json!({ "items": items, "can_manage": true }))
                    }
                    Method::TeamSave => {
                        let mut team: Team =
                            serde_json::from_value(params["team"].clone()).unwrap();
                        team.revision += 1;
                        let mut g = teams.lock().unwrap();
                        g.retain(|item| item.id != team.id);
                        g.push(team.clone());
                        Ok(serde_json::to_value(team).unwrap())
                    }
                    Method::TeamRemove => {
                        let id = params["id"].as_str().unwrap().to_string();
                        teams.lock().unwrap().retain(|t| t.id != id);
                        Ok(json!({ "ok": true }))
                    }
                    Method::WorkspaceWorkflows => Ok(json!({
                        "workspace": params["workspace"],
                        "items": [
                            WorkspaceWorkflowEntry {
                                project: "shop".into(),
                                workflow: "review".into(),
                                description: "Review shop PRs".into(),
                                access: Access::Approve,
                                can_run: true,
                            }
                        ]
                    })),
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let notify = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(AdminMockTransport {
        orgs: Arc::new(Mutex::new(Vec::new())),
        teams: Arc::new(Mutex::new(Vec::new())),
        workspaces: Arc::new(Mutex::new(Vec::new())),
        enabled: Arc::new(AtomicBool::new(false)),
        calls: Arc::clone(&calls),
        notify: Arc::clone(&notify),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-admin-crud.sock".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.connected_role == Some(Role::Admin) && s.workspace_admin.can_manage_workspaces,
        "initial admin connection",
    );

    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Workspaces);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Workspaces, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.workspace_admin.organizations_loaded && s.workspace_admin.teams_supported,
        "admin catalogs hydrated",
    );

    // 1. Before creating the first organization, warning banner is active for first org OR workspace.
    store.update(&mut main_cx, |s, cx| {
        s.workspace_admin.active_tab = WorkspaceAdminTab::Organizations;
        let notice = s.catalog_creation_notice();
        assert_eq!(notice, WorkspaceCreationNotice::FirstWorkspace);
        let warning = notice
            .warning_banner()
            .expect("first organization must display activation warning");
        assert!(warning.contains("first organization or workspace"));
        assert!(warning.contains("unassigned projects"));
        assert!(warning.contains("Removing the last record keeps these checks active"));

        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut draft = OrganizationEditorDraft::new_draft(ep);
        draft.record.name = "Acme Retail".into();
        draft.record.owners = vec!["alice".into(), "group:org-owners".into()];
        draft.record.projects = vec!["shop".into(), "mobile".into()];
        s.workspace_admin.org_draft = Some(draft);
        cx.notify();
    });
    main_cx.run_until_parked();
    connection.update(&mut main_cx, |c, cx| c.save_organization_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.workspace_admin
                .organizations
                .iter()
                .any(|o| o.id == "acme-retail" && o.revision == 1)
                && s.workspace_picker.access_checks_enabled == Some(true)
        },
        "first organization saved and checks activated",
    );
    // Once the first org exists, checks are active (notice is Managed).
    store.read_with(&main_cx, |s, _| {
        assert_eq!(
            s.catalog_creation_notice(),
            WorkspaceCreationNotice::Managed
        );
    });

    // 2. Create a team with its own projects inside that organization.
    store.update(&mut main_cx, |s, cx| {
        s.workspace_admin.active_tab = WorkspaceAdminTab::Teams;
        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut draft = TeamEditorDraft::new_draft(Some("acme-retail".into()), ep);
        draft.record.name = "Checkout Team".into();
        draft.record.members = vec!["alice".into(), "bob".into()];
        draft.record.projects = vec!["shop".into()];
        s.workspace_admin.team_draft = Some(draft);
        cx.notify();
    });
    main_cx.run_until_parked();
    connection.update(&mut main_cx, |c, cx| c.save_team_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.workspace_admin
                .teams
                .iter()
                .any(|t| t.id == "checkout-team" && t.projects == vec!["shop"])
        },
        "team saved",
    );

    // 3. Create a workspace with organization, delegated admins, team/group members, channel,
    //    knowledge, and automation.
    store.update(&mut main_cx, |s, cx| {
        s.workspace_admin.active_tab = WorkspaceAdminTab::Workspaces;
        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut draft = WorkspaceEditorDraft::new_draft(Some("acme-retail".into()), ep);
        draft.record.name = "Checkout".into();
        draft.record.administrators = vec!["alice".into(), "team:checkout-team".into()];
        draft.record.projects = vec!["shop".into(), "mobile".into()];
        draft.record.members = vec![
            Member {
                subject: "team:checkout-team".into(),
                slack_user_id: None,
                project: "shop".into(),
                access: Access::Approve,
            },
            Member {
                subject: "group:mobile-eng".into(),
                slack_user_id: None,
                project: "mobile".into(),
                access: Access::Run,
            },
        ];
        draft.record.channels = vec![Channel {
            team_id: "T1".into(),
            channel_id: "C1".into(),
            project: Some("shop".into()),
        }];
        draft.record.knowledge = vec!["shop-handbook".into()];
        draft.record.automations = vec![AutomationRule {
            id: "gh-bugs".into(),
            source: AutomationSource::Github,
            pattern: "label:bug".into(),
            project: "shop".into(),
            workflow: "review".into(),
            enabled: true,
            conditions: AutomationConditions::default(),
        }];
        s.workspace_admin.workspace_draft = Some(draft);
        cx.notify();
    });
    main_cx.run_until_parked();
    connection.update(&mut main_cx, |c, cx| c.save_workspace_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.workspace_admin
                .workspaces
                .iter()
                .any(|w| w.id == "checkout" && w.automations.len() == 1)
        },
        "workspace saved with full rules",
    );

    // 4. Create a second workspace ("billing") so we can publish an operation with kebab-case
    //    inputs/outputs via Advanced JSON mode and verify invalid JSON is rejected locally.
    store.update(&mut main_cx, |s, cx| {
        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut draft = WorkspaceEditorDraft::new_draft(Some("acme-retail".into()), ep);
        draft.record.name = "Billing".into();
        draft.record.projects = vec!["mobile".into()];
        s.workspace_admin.workspace_draft = Some(draft);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.save_workspace_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.workspace_admin
                .workspaces
                .iter()
                .any(|w| w.id == "billing")
        },
        "second workspace saved",
    );

    let saves_before = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| *m == Method::WorkspaceSave)
        .count();
    store.update(&mut main_cx, |s, cx| {
        let checkout = s
            .workspace_admin
            .workspaces
            .iter()
            .find(|w| w.id == "checkout")
            .unwrap()
            .clone();
        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut draft = WorkspaceEditorDraft::edit_existing(checkout, true, ep);
        draft.mode = AdminEditorMode::Json;
        draft.json_source = "{ invalid json".into();
        s.workspace_admin.workspace_draft = Some(draft);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.save_workspace_draft(cx));
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(s.workspace_admin.error.is_some());
    });
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| *m == Method::WorkspaceSave)
            .count(),
        saves_before,
        "invalid JSON must never send workspace.save"
    );

    // Valid JSON adds a published operation with kebab-case inputs and outputs and saves cleanly.
    store.update(&mut main_cx, |s, cx| {
        let d = s.workspace_admin.workspace_draft.as_mut().unwrap();
        let mut next = yunta_desktop::workspaces_model::normalize_workspace_for_save(&d.record);
        next.operations.push(Operation {
            name: "reconcile".into(),
            project: "shop".into(),
            workflow: "review".into(),
            consumers: vec!["billing".into()],
            inputs: vec!["order-id".into()],
            outputs: vec!["status".into()],
        });
        d.json_source = serde_json::to_string_pretty(&next).unwrap();
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.save_workspace_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.workspace_admin
                .workspaces
                .iter()
                .find(|w| w.id == "checkout")
                .is_some_and(|w| {
                    w.operations.len() == 1
                        && w.operations[0].inputs == vec!["order-id"]
                        && w.operations[0].outputs == vec!["status"]
                })
        },
        "workspace JSON save with operation I/O",
    );

    // 5. Remove billing workspace, checkout-team, and acme-retail org cleanly.
    let (billing_rev, team_rev, org_rev) = store.read_with(&main_cx, |s, _| {
        (
            s.workspace_admin
                .workspaces
                .iter()
                .find(|w| w.id == "billing")
                .unwrap()
                .revision,
            s.workspace_admin
                .teams
                .iter()
                .find(|t| t.id == "checkout-team")
                .unwrap()
                .revision,
            s.workspace_admin
                .organizations
                .iter()
                .find(|o| o.id == "acme-retail")
                .unwrap()
                .revision,
        )
    });
    connection.update(&mut main_cx, |c, cx| {
        c.remove_workspace("billing".into(), billing_rev, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.workspace_admin
                .workspaces
                .iter()
                .any(|w| w.id == "billing")
        },
        "workspace removed",
    );
    connection.update(&mut main_cx, |c, cx| {
        c.remove_team("checkout-team".into(), team_rev, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.workspace_admin
                .teams
                .iter()
                .any(|t| t.id == "checkout-team")
        },
        "team removed",
    );
    connection.update(&mut main_cx, |c, cx| {
        c.remove_organization("acme-retail".into(), org_rev, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.workspace_admin
                .organizations
                .iter()
                .any(|o| o.id == "acme-retail")
        },
        "organization removed",
    );
}

#[gpui::test]
fn server_projections_enforce_delegated_admin_org_owner_and_empty_project_access(
    cx: &mut TestAppContext,
) {
    struct ProjectionTransport {
        role: Arc<Mutex<Role>>,
        persona: Arc<Mutex<&'static str>>,
        calls: Arc<Mutex<Vec<(Method, Value)>>>,
        diag_calls: Arc<AtomicUsize>,
        first_diag_gate: Arc<Notify>,
        first_diag_done: Arc<Notify>,
        notify: Arc<Notify>,
    }

    impl DesktopTransport for ProjectionTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(*self.role.lock().unwrap())
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let role = *self.role.lock().unwrap();
            let persona = *self.persona.lock().unwrap();
            let calls = Arc::clone(&self.calls);
            let diag_calls = Arc::clone(&self.diag_calls);
            let first_diag_gate = Arc::clone(&self.first_diag_gate);
            let first_diag_done = Arc::clone(&self.first_diag_done);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(test_daemon_status()),
                    Method::MigrationPlan => Ok(test_migration_plan()),
                    Method::ProjectList => Ok(json!({ "items": ["api=/srv/api", "web=/srv/web"] })),
                    Method::WorkflowList | Method::RunList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::KnowledgeSources => Ok(json!({ "sources": [] })),
                    Method::OrganizationList => {
                        if persona == "org_owner" {
                            Ok(json!({
                                "can_manage": true,
                                "can_create": false,
                                "managed_ids": ["acme"],
                                "items": [
                                    Organization {
                                        id: "acme".into(),
                                        name: "Acme".into(),
                                        revision: 1,
                                        owners: vec!["olivia".into()],
                                        projects: vec!["api".into()],
                                    },
                                    Organization {
                                        id: "beta".into(),
                                        name: "Beta".into(),
                                        revision: 1,
                                        owners: Vec::new(),
                                        projects: vec!["web".into()],
                                    },
                                ]
                            }))
                        } else {
                            Ok(json!({
                                "items": [],
                                "can_manage": false,
                                "can_create": false,
                                "managed_ids": [],
                            }))
                        }
                    }
                    Method::TeamList => {
                        if persona == "org_owner" {
                            Ok(json!({
                                "can_manage": true,
                                "items": [
                                    Team {
                                        id: "acme-core".into(),
                                        name: "Acme Core".into(),
                                        revision: 1,
                                        organization: "acme".into(),
                                        members: vec!["olivia".into()],
                                        projects: vec!["api".into()],
                                    },
                                    Team {
                                        id: "beta-core".into(),
                                        name: "Beta Core".into(),
                                        revision: 1,
                                        organization: "beta".into(),
                                        members: vec!["olivia".into()],
                                        projects: vec!["web".into()],
                                    },
                                ]
                            }))
                        } else {
                            Ok(json!({ "items": [], "can_manage": false }))
                        }
                    }
                    Method::WorkspaceList => {
                        if persona == "org_owner" {
                            Ok(json!({
                                "can_manage": true,
                                "items": [
                                    Workspace {
                                        id: "acme-ws".into(),
                                        name: "Acme WS".into(),
                                        revision: 1,
                                        organization: Some("acme".into()),
                                        projects: vec!["api".into()],
                                        members: vec![Member {
                                            subject: "someone-else".into(),
                                            slack_user_id: None,
                                            project: "api".into(),
                                            access: Access::Approve,
                                        }],
                                        can_manage: Some(true),
                                        can_configure: Some(true),
                                        // Present empty map => org owner has NO run grant!
                                        project_access: Some(BTreeMap::new()),
                                        ..Default::default()
                                    },
                                    Workspace {
                                        id: "beta-ws".into(),
                                        name: "Beta WS".into(),
                                        revision: 1,
                                        organization: Some("beta".into()),
                                        projects: vec!["web".into()],
                                        can_manage: Some(false),
                                        can_configure: Some(false),
                                        project_access: Some(BTreeMap::from([(
                                            "web".into(),
                                            Access::Read,
                                        )])),
                                        ..Default::default()
                                    },
                                ]
                            }))
                        } else {
                            Ok(json!({
                                "can_manage": false,
                                "items": [
                                    Workspace {
                                        id: "delegated".into(),
                                        name: "Delegated".into(),
                                        revision: 1,
                                        administrators: vec!["runner-user".into()],
                                        can_manage: Some(role != Role::Viewer),
                                        can_configure: Some(false),
                                        // Present empty map: delegated admin has NO run grant even
                                        // though `members` lists someone else's Approve grant!
                                        project_access: Some(BTreeMap::new()),
                                        projects: vec!["api".into()],
                                        members: vec![Member {
                                            subject: "other-approver".into(),
                                            slack_user_id: None,
                                            project: "api".into(),
                                            access: Access::Approve,
                                        }],
                                        ..Default::default()
                                    },
                                    Workspace {
                                        id: "other".into(),
                                        name: "Other".into(),
                                        revision: 1,
                                        can_manage: Some(false),
                                        can_configure: Some(false),
                                        project_access: Some(BTreeMap::from([(
                                            "web".into(),
                                            Access::Read,
                                        )])),
                                        projects: vec!["web".into()],
                                        ..Default::default()
                                    },
                                ]
                            }))
                        }
                    }
                    Method::WorkDiagnose => {
                        let call_num = diag_calls.fetch_add(1, Ordering::AcqRel) + 1;
                        if call_num == 1 {
                            first_diag_gate.notified().await;
                            first_diag_done.notify_waiters();
                            Ok(json!({
                                "workspace": "delegated",
                                "mode": DiagnosisMode::Deterministic,
                                "read_only": true,
                                "requires_confirmation": true,
                                "suggestions": [{
                                    "project": "stale-project",
                                    "workflow": "stale-wf",
                                    "reason": "Stale reply must be discarded",
                                    "score": 10
                                }]
                            }))
                        } else {
                            Ok(json!({
                                "workspace": "delegated",
                                "mode": DiagnosisMode::Deterministic,
                                "read_only": true,
                                "requires_confirmation": true,
                                "suggestions": [{
                                    "project": "api",
                                    "workflow": "fragua",
                                    "reason": "Fresh reply wins",
                                    "score": 95
                                }]
                            }))
                        }
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let role = Arc::new(Mutex::new(Role::Runner));
    let persona = Arc::new(Mutex::new("delegated_admin"));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let diag_calls = Arc::new(AtomicUsize::new(0));
    let first_diag_gate = Arc::new(Notify::new());
    let first_diag_done = Arc::new(Notify::new());
    let notify = Arc::new(Notify::new());
    let transport = Arc::new(ProjectionTransport {
        role: Arc::clone(&role),
        persona: Arc::clone(&persona),
        calls: Arc::clone(&calls),
        diag_calls: Arc::clone(&diag_calls),
        first_diag_gate: Arc::clone(&first_diag_gate),
        first_diag_done: Arc::clone(&first_diag_done),
        notify: Arc::clone(&notify),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-delegated.sock".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.workspace_admin.workspaces.len() == 2,
        "delegated workspace catalog loaded",
    );

    // 1. Delegated workspace admin:
    //    - `project_access: Some({})` -> ZERO run authority despite `can_manage: Some(true)` and
    //      another member's `Approve` grant!
    //    - Can edit `delegated` members & channels ONLY (`can_configure == false`).
    //    - Cannot delete `delegated`, cannot edit `other`, cannot create workspaces.
    store.update(&mut main_cx, |s, cx| {
        s.open_factory_tab(FactorySection::Workspaces);
        assert!(!s
            .workspace_admin
            .can_create_workspace(s.connected_role, false));
        let delegated = s
            .workspace_admin
            .workspaces
            .iter()
            .find(|w| w.id == "delegated")
            .unwrap()
            .clone();
        let other = s
            .workspace_admin
            .workspaces
            .iter()
            .find(|w| w.id == "other")
            .unwrap()
            .clone();
        assert_eq!(effective_project_access(&delegated, "api"), None);
        assert!(runnable_projects(&delegated).is_empty());
        assert!(s
            .workspace_admin
            .can_manage_workspace(&delegated, s.connected_role, false));
        assert!(!s
            .workspace_admin
            .can_configure_workspace(&delegated, s.connected_role, false));
        assert!(!s
            .workspace_admin
            .can_remove_workspace(&delegated, s.connected_role, false));
        assert!(!s
            .workspace_admin
            .can_manage_workspace(&other, s.connected_role, false));

        // Selecting `delegated` / `api` in Start Run picker MUST NOT allow starting a run!
        assert!(s.select_workspace(Some("delegated".into()), Some("api".into())));
        assert!(!s.workspace_picker.allows_run());
        assert!(!s.can_start_run());

        // Attempting to tamper with `name` in JSON mode is blocked locally before RPC.
        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut draft = WorkspaceEditorDraft::edit_existing(delegated, false, ep);
        assert!(draft.members_and_channels_only);
        draft.mode = AdminEditorMode::Json;
        let mut tampered =
            yunta_desktop::workspaces_model::normalize_workspace_for_save(&draft.record);
        tampered.name = "Renamed by delegated admin".into();
        draft.json_source = serde_json::to_string_pretty(&tampered).unwrap();
        s.workspace_admin.workspace_draft = Some(draft);
        cx.notify();
    });
    main_cx.run_until_parked();
    connection.update(&mut main_cx, |c, cx| {
        c.save_workspace_draft(cx);
        c.remove_workspace("delegated".into(), 1, cx);
    });
    main_cx.run_until_parked();
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| matches!(m, Method::WorkspaceSave | Method::WorkspaceRemove)),
        "delegated admin scope violation and remove must be blocked before RPC"
    );

    // 2. Switch to Org Owner persona:
    //    - Cannot create or remove orgs; can edit `acme` name/owners ONLY (not projects).
    //    - Can manage teams & workspaces ONLY in `acme`, never `beta` or unbound.
    //    - Still has ZERO run authority on `acme-ws` because `project_access` is empty!
    *persona.lock().unwrap() = "org_owner";
    connection.update(&mut main_cx, |c, cx| c.load_workspace_admin_data(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.workspace_admin.managed_organization_ids == vec!["acme"],
        "org owner projections loaded",
    );
    store.update(&mut main_cx, |s, cx| {
        let role = s.connected_role;
        assert!(!s.workspace_admin.can_create_organization(role, false));
        assert!(!s.workspace_admin.can_remove_organization(role, false));
        assert!(!s
            .workspace_admin
            .can_edit_organization_projects(role, false));
        assert!(!s.workspace_admin.can_create_unbound_workspace(role, false));
        assert!(s
            .workspace_admin
            .can_create_workspace_in_org(Some("acme"), role, false));
        assert!(!s
            .workspace_admin
            .can_create_workspace_in_org(Some("beta"), role, false));
        let acme = s
            .workspace_admin
            .organizations
            .iter()
            .find(|o| o.id == "acme")
            .unwrap()
            .clone();
        let beta = s
            .workspace_admin
            .organizations
            .iter()
            .find(|o| o.id == "beta")
            .unwrap()
            .clone();
        assert!(s
            .workspace_admin
            .can_manage_organization(&acme, role, false));
        assert!(!s
            .workspace_admin
            .can_manage_organization(&beta, role, false));

        let acme_ws = s
            .workspace_admin
            .workspaces
            .iter()
            .find(|w| w.id == "acme-ws")
            .unwrap()
            .clone();
        assert!(s
            .workspace_admin
            .can_configure_workspace(&acme_ws, role, false));
        assert!(
            runnable_projects(&acme_ws).is_empty(),
            "org owner with empty project_access must not infer run authority"
        );
        assert!(s.select_workspace(Some("acme-ws".into()), Some("api".into())));
        assert!(!s.workspace_picker.allows_run());

        // Attempting to alter `acme` projects is blocked locally before RPC.
        let ep = s.workspace_admin.allocate_draft_epoch();
        let mut org_draft = OrganizationEditorDraft::edit_existing(acme.clone(), false, ep);
        assert!(org_draft.projects_locked);
        org_draft.mode = AdminEditorMode::Json;
        let mut changed = acme;
        changed.projects.push("web".into());
        org_draft.json_source = serde_json::to_string_pretty(&changed).unwrap();
        s.workspace_admin.org_draft = Some(org_draft);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.save_organization_draft(cx);
        c.remove_organization("acme".into(), 1, cx);
    });
    main_cx.run_until_parked();
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| matches!(m, Method::OrganizationSave | Method::OrganizationRemove)),
        "org owner project mutation and org removal must be blocked before RPC"
    );

    // 3. Stale `work.diagnose` reply arriving AFTER a newer `work.diagnose` reply is discarded.
    connection.update(&mut main_cx, |c, cx| {
        c.diagnose_work_target("acme-ws".into(), "old request".into(), None, None, None, cx);
    });
    connection.update(&mut main_cx, |c, cx| {
        c.diagnose_work_target(
            "acme-ws".into(),
            "fresh request".into(),
            None,
            None,
            None,
            cx,
        );
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.work_inbox
                .diagnose_suggestions
                .first()
                .is_some_and(|sug| sug.project == "api")
        },
        "fresh diagnosis applied",
    );
    let done = Arc::clone(&first_diag_done);
    first_diag_gate.notify_waiters();
    let _ = rt.block_on(async move {
        tokio::time::timeout(Duration::from_millis(250), done.notified()).await
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.work_inbox.diagnose_suggestions.len(), 1);
        assert_eq!(s.work_inbox.diagnose_suggestions[0].project, "api");
    });

    // 4. Role downgrade to Viewer revokes active drafts; daemon switch clears state cleanly.
    *persona.lock().unwrap() = "delegated_admin";
    *role.lock().unwrap() = Role::Viewer;
    connection.update(&mut main_cx, |c, cx| c.load_workspace_admin_data(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.connected_role == Some(Role::Viewer) && s.workspace_admin.org_draft.is_none(),
        "viewer role revokes active edit draft",
    );

    store.update(&mut main_cx, |s, cx| {
        let _ = s.apply_daemon_switched(DaemonOption {
            id: "local:/tmp/other-daemon.sock".into(),
            label: "other".into(),
            is_remote: false,
            is_preview: false,
        });
        cx.notify();
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(s.workspace_admin.workspaces.is_empty());
        assert!(s.work_inbox.items.is_empty());
        assert!(s.work_inbox.diagnose_suggestions.is_empty());
        assert!(s.initiative_panel.draft.is_none());
    });
}

#[gpui::test]
fn operation_inputs_work_item_detail_and_initiative_operation_lifecycle_hold(
    cx: &mut TestAppContext,
) {
    let linked_run_id =
        RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FB9").unwrap_or_else(|_| RunId::example());
    let linked_run = RunView {
        id: linked_run_id.clone(),
        corrects: None,
        failures: Vec::new(),
        target: None,
        revision: 1,
        workflow: "review".into(),
        status: RunStatus::Running,
        stop_reason: None,
        outcome: None,
        request: Some("Started from work item".into()),
        base_sha: "abc1234".into(),
        head_commit: "abc1234".into(),
        branch: Some("feature/work-item".into()),
        route: RouteView::default(),
        tasks: Vec::new(),
        decisions: Vec::new(),
        findings: Vec::new(),
        sessions: Vec::new(),
        usage: UsageView {
            tokens: Default::default(),
            weighted_tokens: 0,
            cap: 100_000,
            cache_hit_rate: 0.0,
        },
        trees: Vec::new(),
        delivery: Vec::new(),
        pull_request: None,
        receipt: None,
        worker_recovery: None,
        work_item_fingerprint: None,
        project: Some("shop".into()),
    };

    struct EnterpriseFlowTransport {
        items: Arc<Mutex<Vec<WorkItem>>>,
        initiatives: Arc<Mutex<Vec<InitiativeView>>>,
        linked_run: RunView,
        calls: Arc<Mutex<Vec<(Method, Value)>>>,
        notify: Arc<Notify>,
    }

    impl DesktopTransport for EnterpriseFlowTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(Role::Approver)
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let items = Arc::clone(&self.items);
            let initiatives = Arc::clone(&self.initiatives);
            let linked_run = self.linked_run.clone();
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(test_daemon_status()),
                    Method::MigrationPlan => Ok(test_migration_plan()),
                    Method::ProjectList => {
                        Ok(json!({ "items": ["shop=/srv/shop", "mobile=/srv/mobile"] }))
                    }
                    Method::WorkflowList | Method::RunList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::MergeQueueStatus => Ok(json!({
                        "mode": "pr_api_strict",
                        "paused": false,
                        "items": []
                    })),
                    Method::WorkspaceList => Ok(json!({
                        "can_manage": false,
                        "items": [
                            Workspace {
                                id: "checkout".into(),
                                name: "Checkout".into(),
                                revision: 2,
                                can_manage: Some(false),
                                can_configure: Some(false),
                                project_access: Some(BTreeMap::from([
                                    ("shop".into(), Access::Run),
                                    ("mobile".into(), Access::Read),
                                ])),
                                projects: vec!["shop".into(), "mobile".into()],
                                available_operations: vec![
                                    "rotate-keys".into(),
                                    "health-check".into(),
                                ],
                                available_contracts: vec![
                                    OperationContract {
                                        name: "rotate-keys".into(),
                                        inputs: vec!["service".into(), "env".into()],
                                        outputs: vec!["receipt-id".into()],
                                    },
                                    OperationContract {
                                        name: "health-check".into(),
                                        inputs: Vec::new(),
                                        outputs: Vec::new(),
                                    },
                                ],
                                ..Default::default()
                            },
                            Workspace {
                                id: "security".into(),
                                name: "Security".into(),
                                revision: 2,
                                can_manage: Some(false),
                                can_configure: Some(false),
                                project_access: Some(BTreeMap::from([(
                                    "vault".into(),
                                    Access::Approve,
                                )])),
                                projects: vec!["vault".into()],
                                ..Default::default()
                            },
                        ]
                    })),
                    Method::WorkspaceWorkflows => Ok(json!({
                        "workspace": "checkout",
                        "items": [WorkspaceWorkflowEntry {
                            project: "shop".into(),
                            workflow: "review".into(),
                            description: "Review shop changes".into(),
                            access: Access::Run,
                            can_run: true,
                        }]
                    })),
                    Method::WorkDiagnose => Ok(json!({
                        "workspace": "checkout",
                        "mode": DiagnosisMode::Deterministic,
                        "read_only": true,
                        "requires_confirmation": true,
                        "suggestions": [WorkDiagnosisSuggestion {
                            project: "shop".into(),
                            workflow: "review".into(),
                            reason: "Matched shop project token".into(),
                            score: 90,
                            matched_rule: None,
                        }]
                    })),
                    Method::InitiativeList => {
                        let list = initiatives.lock().unwrap().clone();
                        Ok(json!({ "initiatives": list }))
                    }
                    Method::InitiativeCheck => {
                        let spec: InitiativeSpec =
                            serde_json::from_value(params["spec"].clone()).unwrap();
                        let res = match check_initiative_spec(&spec) {
                            Ok(()) => InitiativeCheckResult {
                                ok: true,
                                errors: Vec::new(),
                            },
                            Err(errors) => InitiativeCheckResult { ok: false, errors },
                        };
                        Ok(serde_json::to_value(res).unwrap())
                    }
                    Method::InitiativeDefine => {
                        let spec: InitiativeSpec =
                            serde_json::from_value(params["spec"].clone()).unwrap();
                        let view = initial_initiative_view(&spec, 1_734_000_000_000);
                        let mut g = initiatives.lock().unwrap();
                        g.retain(|it| it.id != view.id);
                        g.push(view.clone());
                        Ok(serde_json::to_value(view).unwrap())
                    }
                    Method::InitiativeStart => {
                        let id = params["id"].as_str().unwrap().to_string();
                        let work_item_id = params["work_item"].as_str().map(str::to_string);
                        let mut g = initiatives.lock().unwrap();
                        let view = g.iter_mut().find(|it| it.id == id).unwrap();
                        view.state = InitiativeState::Running;
                        if let Some(op_stage) = view.stages.first_mut() {
                            op_stage.status = InitiativeStageStatus::Running;
                            op_stage.work_item_id = Some("wi-init-op-handoff".into());
                            op_stage.operation_status = Some(WorkStatus::Requested);
                        }
                        let view_out = view.clone();
                        drop(g);

                        let mut wi_guard = items.lock().unwrap();
                        if let Some(ref wid) = work_item_id {
                            if let Some(existing) = wi_guard.iter_mut().find(|i| &i.id == wid) {
                                existing.initiative_id = Some(id.clone());
                                existing.status = WorkStatus::Running;
                                existing.can_respond = false;
                                existing.history.push(WorkHistoryEntry {
                                    revision: 2,
                                    status: WorkStatus::Running,
                                    kind: "initiative_started".into(),
                                    at_ms: Some(1_734_000_001_000),
                                    actor: Some("alice".into()),
                                    summary: Some(format!(
                                        "Continued work item into initiative `{id}`."
                                    )),
                                    project: existing.project.clone(),
                                    workflow: None,
                                    operation: None,
                                    stage_id: None,
                                    run_id: None,
                                    initiative_id: Some(id.clone()),
                                    catalog_revision: Some(2),
                                });
                            }
                        }
                        // Server creates private pending request for the owner approver
                        // (`initiative_id: None` so consumer initiative details stay private).
                        wi_guard.insert(
                            0,
                            WorkItem {
                                id: "wi-init-op-handoff".into(),
                                suggested_project: None,
                                preview: None,
                                initiative_id: None,
                                source: None,
                                workspace: "security".into(),
                                request: "Published operation `rotate-keys` for stage `rotate`"
                                    .into(),
                                workflow: "vault-rotate".into(),
                                project: Some("vault".into()),
                                operation: Some("rotate-keys".into()),
                                choices: Vec::new(),
                                actor: "alice".into(),
                                status: WorkStatus::Requested,
                                run_id: None,
                                can_respond: true,
                                operation_inputs: BTreeMap::from([
                                    ("service".into(), "payments".into()),
                                    ("env".into(), "prod".into()),
                                ]),
                                outputs: BTreeMap::new(),
                                history: vec![WorkHistoryEntry {
                                    revision: 1,
                                    status: WorkStatus::Requested,
                                    kind: "operation_requested".into(),
                                    at_ms: Some(1_734_000_001_000),
                                    actor: Some("alice".into()),
                                    summary: Some(
                                        "Published operation `rotate-keys` requested from workspace `checkout`."
                                            .into(),
                                    ),
                                    project: Some("vault".into()),
                                    workflow: Some("vault-rotate".into()),
                                    operation: Some("rotate-keys".into()),
                                    stage_id: None,
                                    run_id: None,
                                    initiative_id: None,
                                    catalog_revision: Some(2),
                                }],
                                runs: Vec::new(),
                                explanation: None,
                            },
                        );
                        Ok(serde_json::to_value(view_out).unwrap())
                    }
                    Method::WorkList => {
                        let list = items.lock().unwrap().clone();
                        if let Some(target) = params["target"].as_str() {
                            let found: Vec<_> =
                                list.into_iter().filter(|i| i.id == target).collect();
                            Ok(json!({ "items": found, "next_cursor": null }))
                        } else {
                            Ok(json!({ "items": list, "next_cursor": null }))
                        }
                    }
                    Method::WorkSubmit => {
                        let op = params["operation"].as_str().map(str::to_string);
                        let wf = params["workflow"].as_str().unwrap_or("").to_string();
                        let id = if op.as_deref() == Some("rotate-keys") {
                            "wi-op-typed".to_string()
                        } else if op.as_deref() == Some("health-check") {
                            "wi-op-empty".to_string()
                        } else {
                            "wi-local".to_string()
                        };
                        let item = WorkItem {
                            id: id.clone(),
                            suggested_project: None,
                            preview: if wf.is_empty() {
                                None
                            } else {
                                Some(RunTarget {
                                    project_id: "shop".into(),
                                    repository_id: ProjectId::example(),
                                    repository: Some("shop".into()),
                                    workspace: Some("checkout".into()),
                                    work_item: Some(id.clone()),
                                    read_mode: None,
                                    read_paths: Vec::new(),
                                    knowledge_sources: Vec::new(),
                                    writable_paths: vec!["src/".into()],
                                    changed_paths: Vec::new(),
                                    dynamic_scope: false,
                                    protected_paths: Vec::new(),
                                    delivery_conditions: Vec::new(),
                                    rejected_paths: Vec::new(),
                                })
                            },
                            initiative_id: None,
                            source: None,
                            workspace: params["workspace"]
                                .as_str()
                                .unwrap_or("checkout")
                                .to_string(),
                            request: params["request"].as_str().unwrap_or("").to_string(),
                            workflow: wf,
                            project: params["project"].as_str().map(str::to_string),
                            operation: op.clone(),
                            choices: Vec::new(),
                            actor: "alice".into(),
                            status: if op.is_some() {
                                WorkStatus::Requested
                            } else {
                                WorkStatus::Ready
                            },
                            run_id: None,
                            can_respond: op.is_none(),
                            operation_inputs: BTreeMap::new(),
                            outputs: BTreeMap::new(),
                            history: vec![WorkHistoryEntry {
                                revision: 1,
                                status: if op.is_some() {
                                    WorkStatus::Requested
                                } else {
                                    WorkStatus::Ready
                                },
                                kind: "submitted".into(),
                                at_ms: Some(1_734_000_000_000),
                                actor: Some("alice".into()),
                                summary: Some("Submitted work item.".into()),
                                project: params["project"].as_str().map(str::to_string),
                                workflow: None,
                                operation: op,
                                stage_id: None,
                                run_id: None,
                                initiative_id: None,
                                catalog_revision: Some(2),
                            }],
                            runs: vec![WorkRunSummary {
                                run_id: linked_run.id.clone(),
                                project: "shop".into(),
                                workflow: "review".into(),
                                status: RunStatus::Finished,
                                outcome: Some(RunOutcome::Delivered),
                                relation: Some("primary".into()),
                                stage_id: None,
                                attempt: Some(1),
                                pr_url: Some("https://github.com/acme/shop/pull/42".into()),
                                pr_number: Some(42),
                                merge_sha: Some("deadbeef1234".into()),
                                receipt: None,
                                verified: Some(true),
                            }],
                            explanation: Some(WorkExplanation {
                                audience: "requester".into(),
                                origin: "workspace".into(),
                                decision: "operation_requested".into(),
                                current_access: Some(Access::Run),
                                catalog_revision: Some(2),
                                revision: Some(1),
                                granted_projects: vec!["shop".into()],
                            }),
                        };
                        items.lock().unwrap().insert(0, item.clone());
                        Ok(serde_json::to_value(item).unwrap())
                    }
                    Method::RunPreflight => Ok(serde_json::to_value(PreflightReport {
                        outline: Default::default(),
                        execution: Default::default(),
                        mode: yunta_protocol::methods::PreflightMode::Readiness,
                        target: Some(RunTargetView {
                            project_id: params["run"]["project"]
                                .as_str()
                                .unwrap_or("vault")
                                .to_string(),
                            repository_id: ProjectId::example(),
                            repository: Some("vault".into()),
                            workspace: params["run"]["workspace"].as_str().map(str::to_string),
                            work_item: None,
                            read_mode: None,
                            read_paths: Vec::new(),
                            knowledge_sources: Vec::new(),
                            writable_paths: vec!["keys/".into()],
                            dynamic_scope: false,
                            protected_paths: Vec::new(),
                            delivery_conditions: Vec::new(),
                            changed_paths: Vec::new(),
                            rejected_paths: Vec::new(),
                        }),
                        workflow: params["run"]["workflow"]
                            .as_str()
                            .unwrap_or("vault-rotate")
                            .to_string(),
                        base_sha: "abc1234".into(),
                        warnings: Vec::new(),
                        issues: Vec::new(),
                        project_initialized: true,
                        inputs: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkRespond => {
                        let id = params["id"].as_str().unwrap().to_string();
                        let action = params["action"].as_str().unwrap();
                        let mut g = items.lock().unwrap();
                        let target = g.iter_mut().find(|i| i.id == id).unwrap();
                        match action {
                            "accept" => {
                                target.status = WorkStatus::Finished;
                                target.can_respond = false;
                                target.run_id = Some(linked_run.id.clone());
                                target.outputs =
                                    BTreeMap::from([("receipt-id".into(), "rcpt-9876".into())]);
                                // Advance the initiative operation stage with public outputs ONLY!
                                if id == "wi-init-op-handoff" {
                                    let mut inits = initiatives.lock().unwrap();
                                    if let Some(init) = inits
                                        .iter_mut()
                                        .find(|it| it.id == "checkout-rotate-rollout")
                                    {
                                        if let Some(st) = init.stages.first_mut() {
                                            st.status = InitiativeStageStatus::Succeeded;
                                            st.operation_status = Some(WorkStatus::Finished);
                                            st.outputs = BTreeMap::from([(
                                                "receipt-id".into(),
                                                "rcpt-9876".into(),
                                            )]);
                                        }
                                        if let Some(st2) = init.stages.get_mut(1) {
                                            st2.status = InitiativeStageStatus::Running;
                                            st2.run_id = Some(linked_run.id.as_str().to_string());
                                        }
                                    }
                                }
                            }
                            "decline" => {
                                target.status = WorkStatus::Declined;
                                target.can_respond = false;
                            }
                            _ => {}
                        }
                        Ok(serde_json::to_value(target.clone()).unwrap())
                    }
                    Method::RunGet => Ok(serde_json::to_value(linked_run).unwrap()),
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let initial_items = vec![
        WorkItem {
            id: "wi-existing".into(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: None,
            workspace: "checkout".into(),
            request: "Rotate keys before shipping shop rollout".into(),
            workflow: "review".into(),
            project: Some("shop".into()),
            operation: None,
            choices: Vec::new(),
            actor: "alice".into(),
            status: WorkStatus::Ready,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: Vec::new(),
            runs: Vec::new(),
            explanation: None,
        },
        WorkItem {
            id: "wi-op-decline".into(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: None,
            workspace: "security".into(),
            request: "Unscheduled key rotation".into(),
            workflow: "vault-rotate".into(),
            project: Some("vault".into()),
            operation: Some("rotate-keys".into()),
            choices: Vec::new(),
            actor: "carol".into(),
            status: WorkStatus::Requested,
            run_id: None,
            can_respond: true,
            operation_inputs: BTreeMap::from([("service".into(), "billing".into())]),
            outputs: BTreeMap::new(),
            history: Vec::new(),
            runs: Vec::new(),
            explanation: None,
        },
    ];
    let notify = Arc::new(Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let transport = Arc::new(EnterpriseFlowTransport {
        items: Arc::new(Mutex::new(initial_items)),
        initiatives: Arc::new(Mutex::new(Vec::new())),
        linked_run,
        calls: Arc::clone(&calls),
        notify: Arc::clone(&notify),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-enterprise.sock".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.workspace_admin.workspaces.len() == 2,
        "workspaces hydrated",
    );

    store.update(&mut main_cx, |s, cx| {
        s.work_subtab = WorkSubtab::WorkItems;
        s.open_factory_tab(FactorySection::Delivery);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Delivery, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.work_inbox.items.len() == 2,
        "work items loaded",
    );

    // 1. Submit a standalone published operation with real typed inputs via managed GPUI inputs
    //    (empty local workflow + project: null).
    store.update(&mut main_cx, |s, cx| {
        s.work_inbox.submit_open = true;
        s.work_inbox.submit_draft.set_workspace("checkout".into());
        s.work_inbox
            .submit_draft
            .set_operation(Some("rotate-keys".into()));
        s.work_inbox.submit_draft.request = "Rotate checkout signing keys".into();
        cx.notify();
    });
    main_cx.run_until_parked();

    let factory_view = main_handle
        .read_with(&main_cx, |win, _| win.factory_view.clone())
        .unwrap();
    let (svc_entity, env_entity) = factory_view.read_with(&main_cx, |fv, _| {
        (
            fv.work_op_input_entity("service")
                .expect("service operation input must be mounted from available_contracts")
                .clone(),
            fv.work_op_input_entity("env")
                .expect("env operation input must be mounted from available_contracts")
                .clone(),
        )
    });
    main_cx
        .update_window(main_handle.into(), |_, window, cx| {
            window.focus(&svc_entity.read(cx).focus_handle(cx), cx);
        })
        .unwrap();
    main_cx.simulate_input("  payments  ");
    main_cx.run_until_parked();
    main_cx
        .update_window(main_handle.into(), |_, window, cx| {
            window.focus(&env_entity.read(cx).focus_handle(cx), cx);
        })
        .unwrap();
    main_cx.simulate_input("prod");
    main_cx.run_until_parked();

    connection.update(&mut main_cx, |c, cx| c.submit_work_item(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.work_inbox.items.iter().any(|i| i.id == "wi-op-typed"),
        "typed operation work item submitted",
    );
    {
        let last_submit = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| *m == Method::WorkSubmit)
            .map(|(_, p)| p.clone())
            .unwrap();
        assert_eq!(last_submit["workspace"], json!("checkout"));
        assert_eq!(last_submit["operation"], json!("rotate-keys"));
        assert_eq!(last_submit["workflow"], json!(""));
        assert!(last_submit.get("project").is_none() || last_submit["project"].is_null());
        assert_eq!(
            last_submit["inputs"],
            json!({ "service": "payments", "env": "prod" })
        );
    }
    // Detail deserialization of real WorkItem history (`WorkStatus`) and runs (`WorkRunSummary`).
    store.read_with(&main_cx, |s, _| {
        assert!(
            s.work_inbox.submit_draft.inputs.is_empty(),
            "post-submit must clear stale operation inputs"
        );
        let detail = s.work_inbox.selected_detail.as_ref().unwrap();
        assert_eq!(detail.id, "wi-op-typed");
        assert_eq!(detail.history[0].status, WorkStatus::Requested);
        assert_eq!(detail.runs[0].status, RunStatus::Finished);
        assert_eq!(detail.runs[0].outcome, Some(RunOutcome::Delivered));
        assert_eq!(detail.runs[0].pr_number, Some(42));
    });

    // 2. Switching to a historical empty-input operation clears stale inputs and submits cleanly
    //    with no `inputs` entries.
    store.update(&mut main_cx, |s, cx| {
        s.work_inbox.submit_open = true;
        s.work_inbox.submit_draft.set_workspace("checkout".into());
        s.work_inbox
            .submit_draft
            .set_operation(Some("rotate-keys".into()));
        s.work_inbox
            .submit_draft
            .inputs
            .insert("service".into(), "stale".into());
        s.work_inbox
            .submit_draft
            .set_operation(Some("health-check".into()));
        assert!(s.work_inbox.submit_draft.inputs.is_empty());
        s.work_inbox.submit_draft.request = "Check service health".into();
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| c.submit_work_item(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.work_inbox.items.iter().any(|i| i.id == "wi-op-empty"),
        "historical empty-input operation submitted",
    );
    {
        let last_submit = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| *m == Method::WorkSubmit)
            .map(|(_, p)| p.clone())
            .unwrap();
        assert_eq!(last_submit["operation"], json!("health-check"));
        assert!(
            last_submit.get("inputs").is_none() || last_submit["inputs"] == json!({}),
            "historical empty-input operations must send empty inputs"
        );
    }

    // 3. Define & validate an initiative combining an operation stage + downstream workflow stage
    //    referencing `${stages.rotate.outputs.receipt-id}` via `initiative.check` and `initiative.define`.
    store.update(&mut main_cx, |s, cx| {
        s.work_subtab = WorkSubtab::Initiatives;
        let ep = s.initiative_panel.allocate_draft_epoch();
        let mut draft =
            InitiativeEditorDraft::new_draft(Some("checkout".into()), Some("shop".into()), ep);
        draft.spec = InitiativeSpec {
            id: "checkout-rotate-rollout".into(),
            description: "Rotate keys then review shop rollout".into(),
            stages: vec![
                InitiativeStageSpec {
                    id: "rotate".into(),
                    project_id: "shop".into(),
                    workflow: String::new(),
                    operation: Some("rotate-keys".into()),
                    wait_for: StageWaitFor::Merged,
                    after: Vec::new(),
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::from([
                        ("service".into(), "payments".into()),
                        ("env".into(), "prod".into()),
                    ]),
                },
                InitiativeStageSpec {
                    id: "rollout".into(),
                    project_id: "shop".into(),
                    workflow: "review".into(),
                    operation: None,
                    wait_for: StageWaitFor::Merged,
                    after: vec!["rotate".into()],
                    on_upstream_no_changes: UpstreamNoChangesPolicy::Skip,
                    inputs: BTreeMap::from([(
                        "receipt-id".into(),
                        "${stages.rotate.outputs.receipt-id}".into(),
                    )]),
                },
            ],
        };
        s.initiative_panel.draft = Some(draft);
        cx.notify();
    });
    main_cx.run_until_parked();

    connection.update(&mut main_cx, |c, cx| c.check_initiative_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.initiative_panel
                .draft
                .as_ref()
                .and_then(|d| d.check_result.as_ref())
                .is_some_and(|r| r.ok)
        },
        "initiative.check passed",
    );

    connection.update(&mut main_cx, |c, cx| c.define_initiative_draft(cx));
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.initiative_panel.draft.is_none()
                && s.initiatives.iter().any(|it| {
                    it.id == "checkout-rotate-rollout" && it.state == InitiativeState::Defined
                })
        },
        "initiative defined",
    );

    // 4. Wire existing work item (`wi-existing`) through the defined initiative via
    //    `initiative.start { id, workspace, work_item }`.
    connection.update(&mut main_cx, |c, cx| {
        c.start_initiative(
            "checkout-rotate-rollout".into(),
            Some("checkout".into()),
            Some("wi-existing".into()),
            cx,
        );
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.initiatives.iter().any(|it| {
                it.id == "checkout-rotate-rollout"
                    && it.state == InitiativeState::Running
                    && it.stages[0].work_item_id.as_deref() == Some("wi-init-op-handoff")
                    && it.stages[0].operation_status == Some(WorkStatus::Requested)
            }) && s.work_inbox.items.iter().any(|i| {
                i.id == "wi-existing"
                    && i.initiative_id.as_deref() == Some("checkout-rotate-rollout")
            })
        },
        "initiative started with linked work item and pending owner request",
    );
    {
        let start_call = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| *m == Method::InitiativeStart)
            .map(|(_, p)| p.clone())
            .unwrap();
        assert_eq!(start_call["id"], json!("checkout-rotate-rollout"));
        assert_eq!(start_call["workspace"], json!("checkout"));
        assert_eq!(start_call["work_item"], json!("wi-existing"));
    }

    // 5. Owner sees private pending request (`wi-init-op-handoff`), runs preflight, accepts it,
    //    and declines `wi-op-decline`; consumer follows exported public outputs on stage results.
    connection.update(&mut main_cx, |c, cx| {
        c.begin_review_work_item("wi-init-op-handoff".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.work_inbox.review_item_id.as_deref() == Some("wi-init-op-handoff")
                && s.work_inbox
                    .review_preflight
                    .as_ref()
                    .is_some_and(PreflightReport::ok)
        },
        "owner preflight passed for initiative operation handoff",
    );
    connection.update(&mut main_cx, |c, cx| {
        c.respond_work_item("wi-init-op-handoff".into(), WorkAction::Accept, None, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.initiatives.iter().any(|it| {
                it.id == "checkout-rotate-rollout"
                    && it.stages[0].status == InitiativeStageStatus::Succeeded
                    && it.stages[0].outputs.get("receipt-id").map(String::as_str)
                        == Some("rcpt-9876")
                    && it.stages[1].status == InitiativeStageStatus::Running
            })
        },
        "initiative stage succeeded with exported public outputs after owner accept",
    );
    {
        let accept_call = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| *m == Method::WorkRespond)
            .map(|(_, p)| p.clone())
            .unwrap();
        assert_eq!(accept_call["id"], json!("wi-init-op-handoff"));
        assert_eq!(accept_call["action"], json!("accept"));
        assert!(
            accept_call.get("operation_inputs").is_none() && accept_call.get("inputs").is_none(),
            "approver work.respond must never send operation_inputs back to the server"
        );
    }

    connection.update(&mut main_cx, |c, cx| {
        c.respond_work_item("wi-op-decline".into(), WorkAction::Decline, None, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.work_inbox
                .items
                .iter()
                .any(|i| i.id == "wi-op-decline" && i.status == WorkStatus::Declined)
        },
        "owner declined unrelated operation request",
    );
}

#[gpui::test]
fn preview_mode_exercises_workspace_admin_work_inbox_and_initiatives(cx: &mut TestAppContext) {
    struct NoopTransport;
    impl DesktopTransport for NoopTransport {
        fn invoke<'a>(
            &'a self,
            _method: Method,
            _params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let preview_opt = DaemonOption {
        id: "preview".into(),
        label: "preview".into(),
        is_remote: false,
        is_preview: true,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                preview_opt.clone(),
                vec![preview_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(NoopTransport),
                rt.handle().clone(),
                store.clone(),
                cx,
            )
        });
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);
    main_cx.run_until_parked();

    store.read_with(&main_cx, |s, _| {
        assert!(!s.workspace_admin.organizations.is_empty());
        assert!(!s.workspace_admin.teams.is_empty());
        assert!(!s.workspace_admin.workspaces.is_empty());
        assert!(!s.work_inbox.items.is_empty());
        assert!(WorkInboxState::role_can_mutate(s.connected_role, false));
        assert!(s
            .initiatives
            .iter()
            .any(|it| it.state == InitiativeState::Defined));
    });

    for tab in WorkspaceAdminTab::ALL {
        store.update(&mut main_cx, |s, cx| {
            s.open_factory_tab(FactorySection::Workspaces);
            s.workspace_admin.active_tab = tab;
            cx.notify();
        });
        main_cx.run_until_parked();
    }

    store.update(&mut main_cx, |s, cx| {
        s.work_subtab = WorkSubtab::Initiatives;
        s.open_factory_tab(FactorySection::Delivery);
        cx.notify();
    });
    main_cx.run_until_parked();

    connection.update(&mut main_cx, |c, cx| {
        c.start_initiative(
            "checkout-audit-rollout".into(),
            Some("checkout".into()),
            Some("wi-102".into()),
            cx,
        );
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(s.initiatives.iter().any(|it| {
            it.id == "checkout-audit-rollout" && it.state == InitiativeState::Running
        }));
        assert!(s.work_inbox.items.iter().any(|i| {
            i.id == "wi-102"
                && i.initiative_id.as_deref() == Some("checkout-audit-rollout")
                && i.status == WorkStatus::Running
        }));
    });
}

#[gpui::test]
fn work_item_detail_matches_page_by_exact_id_clears_stale_and_enforces_freshness_and_permissions(
    cx: &mut TestAppContext,
) {
    #[derive(Clone, Copy)]
    enum DetailMode {
        MultiRowExact,
        MismatchedOnly,
        EmptyPage,
        BareWorkItem,
        Forbidden,
        Unavailable,
        RacedFreshness,
    }

    fn make_work_item(id: &str, request: &str, can_respond: bool, with_history: bool) -> WorkItem {
        WorkItem {
            id: id.into(),
            suggested_project: None,
            preview: None,
            initiative_id: None,
            source: None,
            workspace: "checkout".into(),
            request: request.into(),
            workflow: "review".into(),
            project: Some("shop".into()),
            operation: None,
            choices: Vec::new(),
            actor: "alice".into(),
            status: WorkStatus::Ready,
            run_id: None,
            can_respond,
            operation_inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
            history: if with_history {
                vec![WorkHistoryEntry {
                    revision: 1,
                    status: WorkStatus::Ready,
                    kind: "submitted".into(),
                    at_ms: Some(1_734_000_000_000),
                    actor: Some("alice".into()),
                    summary: Some(format!("History for {id}")),
                    project: Some("shop".into()),
                    workflow: Some("review".into()),
                    operation: None,
                    stage_id: None,
                    run_id: None,
                    initiative_id: None,
                    catalog_revision: Some(1),
                }]
            } else {
                Vec::new()
            },
            runs: Vec::new(),
            explanation: with_history.then(|| WorkExplanation {
                audience: "requester".into(),
                origin: "workspace".into(),
                decision: "ready".into(),
                current_access: Some(Access::Run),
                catalog_revision: Some(1),
                revision: Some(1),
                granted_projects: vec!["shop".into()],
            }),
        }
    }

    struct DetailWireTransport {
        role: Arc<Mutex<Role>>,
        mode: Arc<Mutex<DetailMode>>,
        raced_calls: Arc<AtomicUsize>,
        slow_detail_gate: Arc<Notify>,
        slow_detail_done: Arc<Notify>,
        notify: Arc<Notify>,
    }

    impl DesktopTransport for DetailWireTransport {
        fn connected_role(&self) -> Option<Role> {
            Some(*self.role.lock().unwrap())
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let mode = *self.mode.lock().unwrap();
            let raced_calls = Arc::clone(&self.raced_calls);
            let slow_detail_gate = Arc::clone(&self.slow_detail_gate);
            let slow_detail_done = Arc::clone(&self.slow_detail_done);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                notify.notify_waiters();
                match method {
                    Method::DaemonStatus => Ok(test_daemon_status()),
                    Method::MigrationPlan => Ok(test_migration_plan()),
                    Method::ProjectList => Ok(json!({ "items": ["shop=/srv/shop"] })),
                    Method::WorkflowList | Method::RunList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::MergeQueueStatus => Ok(json!({
                        "mode": "pr_api_strict",
                        "paused": false,
                        "items": []
                    })),
                    Method::InitiativeList => Ok(json!({ "initiatives": [] })),
                    Method::WorkspaceList => Ok(json!({
                        "can_manage": false,
                        "items": [Workspace {
                            id: "checkout".into(),
                            name: "Checkout".into(),
                            revision: 1,
                            projects: vec!["shop".into()],
                            project_access: Some(BTreeMap::from([("shop".into(), Access::Run)])),
                            ..Default::default()
                        }]
                    })),
                    Method::WorkList => {
                        let target = params["target"].as_str().map(str::to_string);
                        let Some(target_id) = target else {
                            let page = Page {
                                items: vec![
                                    make_work_item("wi-alpha", "Alpha request", true, false),
                                    make_work_item("wi-beta", "Beta request", true, false),
                                ],
                                next_cursor: None,
                            };
                            return Ok(serde_json::to_value(page).unwrap());
                        };
                        match mode {
                            DetailMode::MultiRowExact => {
                                // Server returns unrelated row first and exact target second.
                                let page = Page {
                                    items: vec![
                                        make_work_item(
                                            "wi-unrelated",
                                            "Unrelated item",
                                            false,
                                            true,
                                        ),
                                        make_work_item(
                                            &target_id,
                                            &format!("Detailed {target_id}"),
                                            true,
                                            true,
                                        ),
                                    ],
                                    next_cursor: None,
                                };
                                Ok(serde_json::to_value(page).unwrap())
                            }
                            DetailMode::MismatchedOnly => {
                                let page = Page {
                                    items: vec![make_work_item(
                                        "wi-other",
                                        "Different work item",
                                        false,
                                        true,
                                    )],
                                    next_cursor: None,
                                };
                                Ok(serde_json::to_value(page).unwrap())
                            }
                            DetailMode::EmptyPage => {
                                let page: Page<WorkItem> = Page {
                                    items: Vec::new(),
                                    next_cursor: None,
                                };
                                Ok(serde_json::to_value(page).unwrap())
                            }
                            DetailMode::BareWorkItem => Ok(serde_json::to_value(make_work_item(
                                &target_id,
                                "Incompatible bare work item",
                                true,
                                true,
                            ))
                            .unwrap()),
                            DetailMode::Forbidden => Err(ProtocolError::new(
                                ErrorCode::Forbidden,
                                Some("access_denied"),
                                "access revoked for this work item",
                            )),
                            DetailMode::Unavailable => Err(ProtocolError::new(
                                ErrorCode::Unavailable,
                                Some("backend_unavailable"),
                                "temporary work item store outage",
                            )),
                            DetailMode::RacedFreshness => {
                                let call_num = raced_calls.fetch_add(1, Ordering::AcqRel) + 1;
                                if call_num == 1 {
                                    slow_detail_gate.notified().await;
                                    slow_detail_done.notify_waiters();
                                    let stale = make_work_item(
                                        &target_id,
                                        "Stale pre-revocation detail",
                                        true,
                                        true,
                                    );
                                    Ok(serde_json::to_value(Page {
                                        items: vec![stale],
                                        next_cursor: None,
                                    })
                                    .unwrap())
                                } else {
                                    let fresh = make_work_item(
                                        &target_id,
                                        "Fresh redacted detail",
                                        false,
                                        false,
                                    );
                                    Ok(serde_json::to_value(Page {
                                        items: vec![fresh],
                                        next_cursor: None,
                                    })
                                    .unwrap())
                                }
                            }
                        }
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let role = Arc::new(Mutex::new(Role::Runner));
    let mode = Arc::new(Mutex::new(DetailMode::MultiRowExact));
    let raced_calls = Arc::new(AtomicUsize::new(0));
    let slow_detail_gate = Arc::new(Notify::new());
    let slow_detail_done = Arc::new(Notify::new());
    let notify = Arc::new(Notify::new());
    let transport = Arc::new(DetailWireTransport {
        role: Arc::clone(&role),
        mode: Arc::clone(&mode),
        raced_calls: Arc::clone(&raced_calls),
        slow_detail_gate: Arc::clone(&slow_detail_gate),
        slow_detail_done: Arc::clone(&slow_detail_done),
        notify: Arc::clone(&notify),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-work-detail.sock".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.workspace_admin.workspaces.len() == 1,
        "workspace catalog loaded",
    );

    store.update(&mut main_cx, |s, cx| {
        s.work_subtab = WorkSubtab::WorkItems;
        s.open_factory_tab(FactorySection::Delivery);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Delivery, cx);
    });

    // 1. Multi-row Page<WorkItem> selects by exact id (never the unrelated first row).
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-alpha" && !d.history.is_empty())
        },
        "exact id detail loaded from multi-row page",
    );
    store.read_with(&main_cx, |s, _| {
        let detail = s.work_inbox.selected_detail.as_ref().unwrap();
        assert_eq!(detail.id, "wi-alpha");
        assert_eq!(detail.request, "Detailed wi-alpha");
        assert!(s.work_inbox.detail_error.is_none());
    });

    // 2. Switching selection to wi-beta clears stale wi-alpha selected_detail immediately,
    //    and a mismatched Page<WorkItem> (only unrelated rows) never binds the wrong row.
    *mode.lock().unwrap() = DetailMode::MismatchedOnly;
    store.update(&mut main_cx, |s, cx| {
        s.work_inbox.review_item_id = Some("wi-beta".into());
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-beta".into(), cx);
    });
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.work_inbox.selected_id.as_deref(), Some("wi-beta"));
        assert!(
            s.work_inbox.selected_detail.is_none(),
            "changing selection must clear prior selected_detail immediately"
        );
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| !s.work_inbox.detail_loading && s.work_inbox.detail_error.is_some(),
        "mismatched page handled gracefully",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.work_inbox.selected_detail.is_none());
        assert!(s.work_inbox.active_item().is_none());
        assert!(s.work_inbox.review_item_id.is_none());
        assert!(
            !s.work_inbox.items.iter().any(|i| i.id == "wi-other"),
            "unrelated row from mismatched page must never be inserted"
        );
        assert!(s
            .work_inbox
            .detail_error
            .as_deref()
            .is_some_and(|m| m.contains("wi-beta")));
    });

    // 3. Reload valid detail for wi-alpha, then simulate empty Page<WorkItem> (revocation/missing).
    *mode.lock().unwrap() = DetailMode::MultiRowExact;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-alpha")
        },
        "wi-alpha detail restored",
    );
    *mode.lock().unwrap() = DetailMode::EmptyPage;
    store.update(&mut main_cx, |s, cx| {
        s.work_inbox.review_item_id = Some("wi-alpha".into());
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| !s.work_inbox.detail_loading && s.work_inbox.detail_error.is_some(),
        "empty page cleared revoked detail",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.work_inbox.selected_detail.is_none());
        assert!(s.work_inbox.active_item().is_none());
        assert!(s.work_inbox.review_item_id.is_none());
        assert!(!s.work_inbox.items.iter().any(|i| i.id == "wi-alpha"));
    });

    // 4. Bare WorkItem (incompatible non-Page wire shape) is rejected and clears stale detail.
    *mode.lock().unwrap() = DetailMode::MultiRowExact;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-alpha")
        },
        "wi-alpha loaded before bare payload test",
    );
    *mode.lock().unwrap() = DetailMode::BareWorkItem;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| !s.work_inbox.detail_loading && s.work_inbox.detail_error.is_some(),
        "bare WorkItem payload rejected",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(
            s.work_inbox.selected_detail.is_none(),
            "decode failure on incompatible wire shape must clear stale selected_detail"
        );
        assert!(s
            .work_inbox
            .detail_error
            .as_deref()
            .is_some_and(|m| m.contains("decode")));
    });

    // 5. Transient Unavailable error clears stale detail; Forbidden error revokes cached item & review.
    *mode.lock().unwrap() = DetailMode::MultiRowExact;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-alpha")
        },
        "wi-alpha loaded before error tests",
    );
    *mode.lock().unwrap() = DetailMode::Unavailable;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| !s.work_inbox.detail_loading && s.work_inbox.detail_error.is_some(),
        "transient error cleared stale detail",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.work_inbox.selected_detail.is_none());
        assert!(s
            .work_inbox
            .detail_error
            .as_deref()
            .is_some_and(|m| m.contains("outage")));
    });

    store.update(&mut main_cx, |s, cx| {
        s.work_inbox.review_item_id = Some("wi-alpha".into());
        cx.notify();
    });
    *mode.lock().unwrap() = DetailMode::Forbidden;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .detail_error
                    .as_deref()
                    .is_some_and(|m| m.contains("revoked"))
        },
        "forbidden error cleared detail and revoked cached item",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.work_inbox.selected_detail.is_none());
        assert!(s.work_inbox.active_item().is_none());
        assert!(s.work_inbox.review_item_id.is_none());
    });

    // 6. Raced freshness + permission downgrade: fresh redacted detail with Role::Viewer wins,
    //    drops prior history/explanation, closes submit/review flows, and discards stale slow reply.
    *mode.lock().unwrap() = DetailMode::MultiRowExact;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-alpha" && !d.history.is_empty())
        },
        "wi-alpha loaded before freshness race",
    );
    *mode.lock().unwrap() = DetailMode::RacedFreshness;
    store.update(&mut main_cx, |s, cx| {
        s.work_inbox.submit_open = true;
        s.work_inbox.review_item_id = Some("wi-alpha".into());
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    *role.lock().unwrap() = Role::Viewer;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.request == "Fresh redacted detail")
        },
        "fresh detail with viewer downgrade applied",
    );
    let done = Arc::clone(&slow_detail_done);
    slow_detail_gate.notify_waiters();
    let _ = rt.block_on(async move {
        tokio::time::timeout(Duration::from_millis(250), done.notified()).await
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        let detail = s.work_inbox.selected_detail.as_ref().unwrap();
        assert_eq!(detail.request, "Fresh redacted detail");
        assert!(!detail.can_respond);
        assert!(
            detail.history.is_empty(),
            "fresh detail must replace prior history instead of preserving redacted rows"
        );
        assert!(
            detail.explanation.is_none(),
            "fresh detail must replace prior explanation instead of preserving redacted fields"
        );
        assert_eq!(s.connected_role, Some(Role::Viewer));
        assert!(!s.work_inbox.submit_open);
        assert!(s.work_inbox.review_item_id.is_none());
    });

    // 7. Unavailable daemon states (maintenance mode / unconfigured) never leave detail_loading
    //    stuck true and clear stale selected_detail.
    store.update(&mut main_cx, |s, cx| {
        s.maintenance_reason = Some("database migration required".into());
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(
            !s.work_inbox.detail_loading,
            "maintenance mode must not leave detail_loading stuck true"
        );
        assert!(s.work_inbox.selected_detail.is_none());
    });

    store.update(&mut main_cx, |s, cx| {
        s.maintenance_reason = None;
        let _ = s.apply_daemon_switched(DaemonOption {
            id: DaemonOption::UNCONFIGURED_ID.into(),
            label: "not connected".into(),
            is_remote: false,
            is_preview: false,
        });
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-alpha".into(), cx);
    });
    main_cx.run_until_parked();
    store.read_with(&main_cx, |s, _| {
        assert!(
            !s.work_inbox.detail_loading,
            "unconfigured daemon must not leave detail_loading stuck true"
        );
        assert!(s.work_inbox.selected_detail.is_none());
    });
}

#[gpui::test]
fn owner_approval_operation_inputs_work_review_and_decision_contract_holds(
    cx: &mut TestAppContext,
) {
    let owner_run_id =
        RunId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBE").unwrap_or_else(|_| RunId::example());
    let ext_dec_id =
        DecisionId::parse("01ARZ3NDEKTSV4RRFFQ69G5FBF").unwrap_or_else(|_| DecisionId::example());
    let long_value = "chunk=value-".repeat(64);
    let rich_inputs = BTreeMap::from([
        (
            "config".into(),
            "mode=\"strict\" fallback='allow=all' a=b=c".into(),
        ),
        ("payload".into(), long_value.clone()),
        (
            "untrusted\nkey".into(),
            "first line\nsecond line\r\t\x1b[31mANSI\x1b[0m\0\u{202e}rlo".into(),
        ),
    ]);

    #[derive(Clone, Copy)]
    enum AccessPhase {
        OwnerFull,
        RedactedViewer,
        DecisionForbidden,
    }

    struct ApprovalInputsTransport {
        phase: Arc<Mutex<AccessPhase>>,
        rich_inputs: BTreeMap<String, String>,
        owner_run_id: RunId,
        ext_dec_id: DecisionId,
        calls: Arc<Mutex<Vec<(Method, Value)>>>,
        notify: Arc<Notify>,
    }

    impl DesktopTransport for ApprovalInputsTransport {
        fn connected_role(&self) -> Option<Role> {
            match *self.phase.lock().unwrap() {
                AccessPhase::OwnerFull => Some(Role::Approver),
                AccessPhase::RedactedViewer | AccessPhase::DecisionForbidden => Some(Role::Viewer),
            }
        }

        fn invoke<'a>(
            &'a self,
            method: Method,
            params: Value,
        ) -> futures_util::future::BoxFuture<'a, Result<Value, ProtocolError>> {
            let phase = *self.phase.lock().unwrap();
            let rich_inputs = self.rich_inputs.clone();
            let owner_run_id = self.owner_run_id.clone();
            let ext_dec_id = self.ext_dec_id.clone();
            let calls = Arc::clone(&self.calls);
            let notify = Arc::clone(&self.notify);
            Box::pin(async move {
                calls.lock().unwrap().push((method, params.clone()));
                notify.notify_waiters();
                let make_owner_item = |with_inputs: bool, can_respond: bool| WorkItem {
                    id: "wi-owner-op".into(),
                    suggested_project: None,
                    preview: None,
                    initiative_id: None,
                    source: None,
                    workspace: "security".into(),
                    request: "Execute published operation `rotate-keys`".into(),
                    workflow: "vault-rotate".into(),
                    project: Some("vault".into()),
                    operation: Some("rotate-keys".into()),
                    choices: Vec::new(),
                    actor: "consumer-bob".into(),
                    status: WorkStatus::Requested,
                    run_id: Some(owner_run_id.clone()),
                    can_respond,
                    operation_inputs: if with_inputs {
                        rich_inputs.clone()
                    } else {
                        BTreeMap::new()
                    },
                    outputs: BTreeMap::new(),
                    history: Vec::new(),
                    runs: Vec::new(),
                    explanation: None,
                };
                let make_plain_item = || WorkItem {
                    id: "wi-local-plain".into(),
                    suggested_project: None,
                    preview: None,
                    initiative_id: None,
                    source: None,
                    workspace: "security".into(),
                    request: "Local vault audit without operation inputs".into(),
                    workflow: "vault-audit".into(),
                    project: Some("vault".into()),
                    operation: None,
                    choices: Vec::new(),
                    actor: "alice".into(),
                    status: WorkStatus::Ready,
                    run_id: None,
                    can_respond: matches!(phase, AccessPhase::OwnerFull),
                    operation_inputs: BTreeMap::new(),
                    outputs: BTreeMap::new(),
                    history: Vec::new(),
                    runs: Vec::new(),
                    explanation: None,
                };
                let owner_run_view = RunView {
                    id: owner_run_id.clone(),
                    corrects: None,
                    failures: Vec::new(),
                    target: None,
                    revision: 4,
                    workflow: "vault-rotate".into(),
                    status: RunStatus::Waiting,
                    stop_reason: None,
                    outcome: None,
                    request: Some("Rotate vault keys for external operation".into()),
                    base_sha: "abc1234".into(),
                    head_commit: "abc1234".into(),
                    branch: Some("yunta/vault-rotate".into()),
                    route: RouteView::default(),
                    tasks: Vec::new(),
                    decisions: vec![DecisionSummaryView {
                        id: ext_dec_id.clone(),
                        can_resolve: Some(true),
                        kind: DecisionKind::Gate,
                        node: NodePath::parse("external-data-gate").unwrap(),
                        open: true,
                        note_count: 0,
                        resolved_option: None,
                        expires_at: None,
                    }],
                    findings: Vec::new(),
                    sessions: Vec::new(),
                    usage: UsageView {
                        tokens: Default::default(),
                        weighted_tokens: 0,
                        cap: 100_000,
                        cache_hit_rate: 0.0,
                    },
                    trees: Vec::new(),
                    delivery: Vec::new(),
                    pull_request: None,
                    receipt: None,
                    worker_recovery: None,
                    work_item_fingerprint: None,
                    project: Some("vault".into()),
                };

                match method {
                    Method::DaemonStatus => Ok(test_daemon_status()),
                    Method::MigrationPlan => Ok(test_migration_plan()),
                    Method::ProjectList => Ok(json!({ "items": ["vault=/srv/vault"] })),
                    Method::WorkflowList | Method::DecisionList => {
                        Ok(json!({ "items": [], "next_cursor": null }))
                    }
                    Method::RunList => Ok(json!({
                        "items": [owner_run_view],
                        "next_cursor": null
                    })),
                    Method::RunGet => Ok(serde_json::to_value(owner_run_view).unwrap()),
                    Method::MergeQueueStatus => Ok(json!({
                        "mode": "pr_api_strict",
                        "paused": false,
                        "items": []
                    })),
                    Method::InitiativeList => Ok(json!({ "initiatives": [] })),
                    Method::WorkspaceList => Ok(json!({
                        "can_manage": false,
                        "items": [Workspace {
                            id: "security".into(),
                            name: "Security".into(),
                            revision: 1,
                            projects: vec!["vault".into()],
                            project_access: Some(BTreeMap::from([(
                                "vault".into(),
                                if matches!(phase, AccessPhase::OwnerFull) {
                                    Access::Approve
                                } else {
                                    Access::Read
                                },
                            )])),
                            ..Default::default()
                        }]
                    })),
                    Method::WorkList => {
                        let with_inputs = matches!(phase, AccessPhase::OwnerFull);
                        let all =
                            vec![make_owner_item(with_inputs, with_inputs), make_plain_item()];
                        if let Some(target) = params["target"].as_str() {
                            let filtered: Vec<_> =
                                all.into_iter().filter(|i| i.id == target).collect();
                            Ok(json!({ "items": filtered, "next_cursor": null }))
                        } else {
                            Ok(json!({ "items": all, "next_cursor": null }))
                        }
                    }
                    Method::RunPreflight => Ok(serde_json::to_value(PreflightReport {
                        outline: Default::default(),
                        execution: Default::default(),
                        mode: yunta_protocol::methods::PreflightMode::Readiness,
                        target: Some(RunTargetView {
                            project_id: "vault".into(),
                            repository_id: ProjectId::example(),
                            repository: Some("vault".into()),
                            workspace: Some("security".into()),
                            work_item: None,
                            read_mode: None,
                            read_paths: Vec::new(),
                            knowledge_sources: Vec::new(),
                            writable_paths: vec!["keys/".into()],
                            dynamic_scope: false,
                            protected_paths: Vec::new(),
                            delivery_conditions: Vec::new(),
                            changed_paths: Vec::new(),
                            rejected_paths: Vec::new(),
                        }),
                        workflow: "vault-rotate".into(),
                        base_sha: "abc1234".into(),
                        warnings: Vec::new(),
                        issues: Vec::new(),
                        project_initialized: true,
                        inputs: Vec::new(),
                    })
                    .unwrap()),
                    Method::WorkRespond => {
                        let mut accepted = make_owner_item(true, false);
                        accepted.status = WorkStatus::Running;
                        Ok(serde_json::to_value(accepted).unwrap())
                    }
                    Method::DecisionGet => match phase {
                        AccessPhase::DecisionForbidden => Err(ProtocolError::new(
                            ErrorCode::Forbidden,
                            Some("access_denied"),
                            "owner approval grant revoked",
                        )),
                        AccessPhase::OwnerFull | AccessPhase::RedactedViewer => {
                            let op_inputs = if matches!(phase, AccessPhase::OwnerFull) {
                                rich_inputs
                            } else {
                                BTreeMap::new()
                            };
                            Ok(serde_json::to_value(DecisionView {
                                id: ext_dec_id,
                                run: owner_run_id,
                                kind: DecisionKind::Gate,
                                node: NodePath::parse("external-data-gate").unwrap(),
                                open: true,
                                question: "Approve external operation data before running?".into(),
                                menu: vec![DecisionMenuEntry {
                                    option: OptionId::parse("approve").unwrap(),
                                    offered: true,
                                    not_offered_reason: None,
                                    label: None,
                                    grant: None,
                                    to_node: Some(NodePath::parse("execute").unwrap()),
                                    next_round: None,
                                    max_rounds: None,
                                    next_nodes: vec![NodePath::parse("execute").unwrap()],
                                    next_task_count: Some(1),
                                    settles_findings: BTreeMap::new(),
                                    note_routing: Vec::new(),
                                    recommended: true,
                                }],
                                recommendation: None,
                                plan: None,
                                questions: None,
                                document_deliverers: BTreeMap::new(),
                                base_criteria: Vec::new(),
                                proof_files: BTreeMap::new(),
                                diff_files: BTreeMap::new(),
                                findings: Vec::new(),
                                notes: Vec::new(),
                                previous_round: None,
                                resolved_option: None,
                                resolved_text: None,
                                operation_inputs: op_inputs,
                                launch_issues: Vec::new(),
                                config_drift: None,
                            })
                            .unwrap())
                        }
                    },
                    Method::DecisionResolve => {
                        let mut resolved_run = owner_run_view;
                        resolved_run.status = RunStatus::Running;
                        resolved_run.decisions[0].open = false;
                        resolved_run.decisions[0].resolved_option =
                            Some(OptionId::parse("approve").unwrap());
                        Ok(
                            serde_json::to_value(yunta_protocol::methods::DecisionResolveResult {
                                run: resolved_run,
                                rebound: Vec::new(),
                                granted: None,
                            })
                            .unwrap(),
                        )
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let phase = Arc::new(Mutex::new(AccessPhase::OwnerFull));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let notify = Arc::new(Notify::new());
    let transport = Arc::new(ApprovalInputsTransport {
        phase: Arc::clone(&phase),
        rich_inputs: rich_inputs.clone(),
        owner_run_id: owner_run_id.clone(),
        ext_dec_id: ext_dec_id.clone(),
        calls: Arc::clone(&calls),
        notify: Arc::clone(&notify),
    });

    let live_opt = DaemonOption {
        id: "local:/tmp/yunta-approval-inputs.sock".into(),
        label: "local".into(),
        is_remote: false,
        is_preview: false,
    };
    let (store, connection) = cx.update(|cx| {
        let store = cx.new(|_| {
            DesktopStore::new(
                live_opt.clone(),
                vec![live_opt],
                PersistedWorkspaceGeometry::default(),
                None,
            )
        });
        let conn =
            cx.new(|cx| DaemonConnection::new(transport, rt.handle().clone(), store.clone(), cx));
        (store, conn)
    });

    let main_handle =
        cx.add_window(|window, cx| MainWindow::new(store.clone(), connection.clone(), window, cx));
    let mut main_cx = VisualTestContext::from_window(main_handle.into(), cx);

    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| s.workspace_admin.workspaces.len() == 1 && s.runs.len() == 1,
        "workspace catalog and owner run loaded",
    );

    store.update(&mut main_cx, |s, cx| {
        s.work_subtab = WorkSubtab::WorkItems;
        s.open_factory_tab(FactorySection::Delivery);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.hydrate_factory_section(FactorySection::Delivery, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-owner-op" && d.operation_inputs.len() == 3)
        },
        "owner operation work item detail hydrated with authoritative operation_inputs",
    );
    main_cx.run_until_parked();

    store.read_with(&main_cx, |s, _| {
        let detail = s.work_inbox.active_item().unwrap();
        assert_eq!(detail.operation_inputs, rich_inputs);
        let rows = format_operation_inputs_for_display(&detail.operation_inputs);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].key, "config");
        assert_eq!(rows[0].value, "mode=\"strict\" fallback='allow=all' a=b=c");
        assert_eq!(rows[1].key, "payload");
        assert_eq!(rows[1].value, long_value);
        assert_eq!(rows[2].key, "untrusted\\nkey");
        assert!(rows[2].had_control_chars);
        assert!(rows[2].value.contains("\\u{001b}[31mANSI\\u{001b}[0m"));
        assert!(rows[2].value.contains("\\u{202e}rlo"));
    });

    connection.update(&mut main_cx, |c, cx| {
        c.begin_review_work_item("wi-owner-op".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.work_inbox.review_item_id.as_deref() == Some("wi-owner-op")
                && s.work_inbox
                    .review_preflight
                    .as_ref()
                    .is_some_and(PreflightReport::ok)
        },
        "owner preflight completed for Accept and run review",
    );
    main_cx.run_until_parked();
    {
        let preflight_call = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| *m == Method::RunPreflight)
            .map(|(_, p)| p.clone())
            .unwrap();
        let preflight_json = preflight_call.to_string();
        assert!(
            !preflight_json.contains("mode=\\\"strict\\\"")
                && !preflight_json.contains("operation_inputs"),
            "general run.preflight RPC must not receive operation_inputs"
        );
    }

    connection.update(&mut main_cx, |c, cx| {
        c.load_work_item_detail("wi-local-plain".into(), cx);
    });
    store.read_with(&main_cx, |s, _| {
        assert_eq!(s.work_inbox.selected_id.as_deref(), Some("wi-local-plain"));
        assert!(s.work_inbox.selected_detail.is_none());
        assert!(s.work_inbox.review_item_id.is_none());
        assert!(s
            .work_inbox
            .active_item()
            .is_some_and(|i| i.id == "wi-local-plain" && i.operation_inputs.is_empty()));
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.detail_loading
                && s.work_inbox
                    .selected_detail
                    .as_ref()
                    .is_some_and(|d| d.id == "wi-local-plain")
        },
        "plain work item detail loaded with empty operation_inputs",
    );

    connection.update(&mut main_cx, |c, cx| {
        c.begin_review_work_item("wi-owner-op".into(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.work_inbox.review_item_id.as_deref() == Some("wi-owner-op")
                && s.work_inbox
                    .review_preflight
                    .as_ref()
                    .is_some_and(PreflightReport::ok)
        },
        "owner review reopened before permission change",
    );
    *phase.lock().unwrap() = AccessPhase::RedactedViewer;
    connection.update(&mut main_cx, |c, cx| {
        c.load_work_items(None, cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            !s.work_inbox.loading
                && !s.work_inbox.detail_loading
                && s.connected_role == Some(Role::Viewer)
                && s.work_inbox
                    .active_item()
                    .is_some_and(|i| i.id == "wi-owner-op" && i.operation_inputs.is_empty())
        },
        "redacted work.list cleared stale operation_inputs and closed review",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.work_inbox.review_item_id.is_none());
        assert!(s
            .work_inbox
            .active_item()
            .is_some_and(|i| i.operation_inputs.is_empty()));
    });

    *phase.lock().unwrap() = AccessPhase::OwnerFull;
    store.update(&mut main_cx, |s, cx| {
        s.connected_role = Some(Role::Approver);
        s.open_decision_tab(&owner_run_id, &ext_dec_id);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_decision(owner_run_id.clone(), ext_dec_id.clone(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.loaded_decisions
                .get(&ext_dec_id)
                .is_some_and(|d| d.operation_inputs == rich_inputs)
        },
        "owner external-data DecisionView hydrated with authoritative operation_inputs",
    );
    main_cx.run_until_parked();

    store.update(&mut main_cx, |s, cx| {
        s.arm_confirmation(
            owner_run_id.clone(),
            ext_dec_id.clone(),
            OptionId::parse("approve").unwrap(),
            WindowOrigin::Main,
            Instant::now(),
        );
        cx.notify();
    });
    main_cx.run_until_parked();

    *phase.lock().unwrap() = AccessPhase::RedactedViewer;
    connection.update(&mut main_cx, |c, cx| {
        c.load_decision(owner_run_id.clone(), ext_dec_id.clone(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.loaded_decisions
                .get(&ext_dec_id)
                .is_some_and(|d| d.operation_inputs.is_empty())
        },
        "redacted DecisionView cleared stale operation_inputs",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(
            s.armed_confirmation.is_none(),
            "changing/redacting decision operation_inputs must invalidate armed confirmation"
        );
    });

    *phase.lock().unwrap() = AccessPhase::OwnerFull;
    store.update(&mut main_cx, |s, cx| {
        s.connected_role = Some(Role::Approver);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_decision(owner_run_id.clone(), ext_dec_id.clone(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.loaded_decisions
                .get(&ext_dec_id)
                .is_some_and(|d| d.operation_inputs == rich_inputs)
        },
        "owner DecisionView restored before Forbidden eviction check",
    );
    store.update(&mut main_cx, |s, cx| {
        s.arm_confirmation(
            owner_run_id.clone(),
            ext_dec_id.clone(),
            OptionId::parse("approve").unwrap(),
            WindowOrigin::Main,
            Instant::now(),
        );
        cx.notify();
    });
    *phase.lock().unwrap() = AccessPhase::DecisionForbidden;
    connection.update(&mut main_cx, |c, cx| {
        c.load_decision(owner_run_id.clone(), ext_dec_id.clone(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| !s.loaded_decisions.contains_key(&ext_dec_id),
        "Forbidden decision.get evicted stale DecisionView and operation_inputs",
    );
    store.read_with(&main_cx, |s, _| {
        assert!(s.armed_confirmation.is_none());
    });

    *phase.lock().unwrap() = AccessPhase::OwnerFull;
    store.update(&mut main_cx, |s, cx| {
        s.connected_role = Some(Role::Approver);
        cx.notify();
    });
    connection.update(&mut main_cx, |c, cx| {
        c.load_decision(owner_run_id.clone(), ext_dec_id.clone(), cx);
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.loaded_decisions
                .get(&ext_dec_id)
                .is_some_and(|d| d.operation_inputs == rich_inputs)
        },
        "owner DecisionView loaded for resolve check",
    );
    connection.update(&mut main_cx, |c, cx| {
        c.resolve_decision(
            owner_run_id.clone(),
            ext_dec_id.clone(),
            OptionId::parse("approve").unwrap(),
            None,
            BTreeMap::new(),
            Some(4),
            cx,
        );
    });
    wait_until(
        &rt,
        &mut main_cx,
        &store,
        &notify,
        &|s| {
            s.loaded_decisions
                .get(&ext_dec_id)
                .is_some_and(|d| !d.open && d.operation_inputs.is_empty())
        },
        "resolved decision cleared local operation_inputs",
    );
    {
        let resolve_call = calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| *m == Method::DecisionResolve)
            .map(|(_, p)| p.clone())
            .unwrap();
        let serialized = resolve_call.to_string();
        assert!(
            !serialized.contains("operation_inputs")
                && !serialized.contains("mode=\\\"strict\\\"")
                && !serialized.contains("chunk=value-"),
            "approver decision.resolve must never send operation_inputs back to the server"
        );
    }
}
