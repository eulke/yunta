//! What Settings asks the daemon of a layer, and what it says of the layers beside it.

use yunta_domain::config::ConfigScope;
use yunta_domain::outside_plan::OutsidePlan;
use yunta_domain::settings::layered_form;
use yunta_protocol::methods::{ConfigEditParams, ConfigGetParams};

use super::*;

const PERSON: &str = "version: 1\npermissions: { outside_plan: go_on }\n";

/// A manager can open the shared defaults even before registering any projects.
/// Reached by: `crates/desktop/src/views/factory_views.rs`, `crates/desktop/src/connection.rs`
#[gpui::test]
fn native_directory_settings_need_no_project(cx: &mut TestAppContext) {
    let mut daemon = ScriptDaemon::new(script());
    let projects = Arc::new(Mutex::new(Vec::<String>::new()));
    let directory = projects.clone();
    daemon.config = Some(Box::new(move |method, params| match method {
        Method::SettingsList => Some(json!({"items": [{
            "owner":{"kind":"personal"}, "label":"Personal", "can_manage":true,
            "projects":*directory.lock().unwrap()
        }]})),
        Method::SettingsGet => Some(json!({
            "owner":params["owner"], "source":"", "projects":[],
            "revision":yunta_domain::id::Digest::example()
        })),
        Method::SettingsEdit => Some(json!(yunta_domain::settings::form(
            params["source"].as_str().unwrap(),
            ConfigScope::Shared,
            &[],
            None
        )
        .unwrap())),
        _ => None,
    }));
    let mut desk = Desk::on(cx, daemon);
    desk.daemon.workspaces.lock().unwrap().clear();
    desk.daemon.projects.lock().unwrap().clear();
    desk.connection
        .update(&mut desk.cx, |c, cx| c.select_workspace(None, None, cx));
    desk.settle();
    desk.click("nav-settings");
    assert!(desk.at("settings-shared-impact").label.contains("Personal"));
    desk.click("settings-section");
    desk.click("settings-section-Delivery");
    desk.click("settings-scope-project");
    assert!(desk.find("settings-project").is_none());
    projects.lock().unwrap().push("manual".into());
    desk.click("settings-reload");
    desk.click("settings-project");
    assert!(desk.bounds("settings-project-manual").is_some());
}

/// Only beside the project they look at can a person's layer say that the project is stricter.
///
/// Reached by: `crates/desktop/src/connection.rs`, `crates/desktop/src/workspace.rs`
#[gpui::test]
fn the_settings_of_a_person_are_read_beside_their_project(cx: &mut TestAppContext) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut daemon = ScriptDaemon::new(script());
    let hears = Arc::clone(&asked);
    daemon.config = Some(Box::new(move |method, params| match method {
        Method::ConfigGet => {
            let asked: ConfigGetParams = serde_json::from_value(params).unwrap();
            Some(json!({ "scope": asked.scope?, "source": PERSON, "revision": "rev" }))
        }
        Method::ConfigEdit => {
            let asked: ConfigEditParams = serde_json::from_value(params).unwrap();
            let never = asked.project.as_ref().map(|_| OutsidePlan::Never);
            let form = layered_form(
                &asked.source,
                ConfigScope::Person,
                &asked.edits,
                Vec::new(),
                never.as_ref(),
                |_| {},
            );
            hears.lock().unwrap().push((asked.scope, asked.project));
            Some(json!(form.unwrap()))
        }
        _ => None,
    }));
    let mut desk = Desk::on(cx, daemon);
    let project = desk.daemon.script.project.name.clone();
    desk.click("nav-settings");
    desk.click("settings-scope-person");
    desk.click("settings-section");
    desk.click("settings-section-Permissions");
    let asked = asked.lock().unwrap().last().cloned();
    assert_eq!(asked, Some(("person".to_owned(), Some(project))));
    let note = desk.at("settings-leeway-note").label;
    assert_eq!(note, "This project is stricter, and the strictest wins.");
}

/// An organization manager changes the models of a role and delivery together.
/// The directory and the saved revision can disagree on which projects are visible.
/// Reached by: `crates/desktop/src/connection/settings.rs`, `crates/desktop/src/workspace/settings.rs`, `crates/desktop/src/views/factory_views/settings/owners.rs`
#[gpui::test]
fn native_directory_keeps_the_review_and_the_draft_with_the_owner(cx: &mut TestAppContext) {
    use yunta_domain::id::Digest;
    use yunta_protocol::settings::SaveSettingsParams;
    let source = "agent_profiles:\n  build: {provider: claude}\n  spare: {provider: codex}\nassignments: {writer: build}\n";
    let saved = Arc::new(Mutex::new(Vec::<SaveSettingsParams>::new()));
    let reads = Arc::new(Mutex::new(Vec::new()));
    let heard = saved.clone();
    let seen = reads.clone();
    let mut daemon = ScriptDaemon::new(script());
    *daemon.role.lock().unwrap() = Role::Runner;
    daemon.config = Some(Box::new(move |method, params| match method {
        Method::SettingsList => Some(json!({"items": [
            {"owner":{"kind":"server"}, "label":"Server", "can_manage":false, "projects":["public"]},
            {"owner":{"kind":"organization","id":"docs"}, "label":"Docs", "can_manage":true, "projects":["manual"]},
            {"owner":{"kind":"organization","id":"design"}, "label":"Design", "can_manage":true, "projects":[]}
        ]})),
        Method::SettingsGet => {
            seen.lock().unwrap().push(params["owner"].clone());
            let docs = params["owner"]["id"] == "docs";
            let saved = heard.lock().unwrap();
            let current = saved
                .last()
                .map(|write| write.source.as_str())
                .unwrap_or(source);
            Some(json!({
                "owner":params["owner"],
                "source":if docs { current } else { "" },
                "projects":if docs { vec!["manual", "private"] } else { vec![] },
                "revision":Digest::of_bytes(current.as_bytes())
            }))
        }
        Method::SettingsEdit => Some(json!(yunta_domain::settings::form(
            params["source"].as_str().unwrap(),
            ConfigScope::Shared,
            &[],
            None
        )
        .unwrap())),
        Method::SettingsSave => {
            let write = serde_json::from_value(params).unwrap();
            heard.lock().unwrap().push(write);
            Some(json!({"ok": true}))
        }
        Method::ConfigGet if params["scope"] == "project" => {
            seen.lock().unwrap().push(params["project"].clone());
            Some(json!({"scope":"project", "source":"", "revision":"rev"}))
        }
        _ => None,
    }));
    let mut desk = Desk::on(cx, daemon);
    let launch = desk.store.read_with(&desk.cx, |s, _| s.new_run_place());
    desk.click("nav-settings");
    assert_eq!(desk.at("settings-owner").value, "Docs · docs");
    assert!(desk
        .at("settings-shared-impact")
        .label
        .contains("manual, private"));
    assert!(desk.find("agent-profile-identity-build").is_some());
    desk.click("settings-add-agent-profiles");
    desk.cx.simulate_input("docs-editor");
    desk.settle();
    desk.click("settings-owner");
    desk.press("end enter");
    desk.click("settings-add-agent-profiles");
    assert_eq!(desk.focused().value, "");
    desk.cx.simulate_input("designer");
    desk.settle();
    desk.click("settings-owner");
    desk.press("up enter");
    desk.click("new-agent-profile-name");
    assert_eq!(desk.focused().value, "docs-editor");
    desk.press("escape");
    desk.click("settings-section");
    assert!(desk.bounds("settings-section-Commands").is_none());
    desk.click("settings-section-Workflow roles");
    desk.click("settings-set-assignments.writer-spare");
    desk.click("settings-owner");
    desk.press("end enter");
    assert_eq!(desk.at("settings-owner").value, "Design · design");
    assert!(!desk.at("settings-shared-impact").label.contains("private"));
    assert!(desk.bounds("settings-reset-assignments.writer").is_none());
    desk.click("settings-owner");
    desk.press("up enter");
    desk.click("settings-section");
    desk.click("settings-section-Delivery");
    desk.click("settings-set-merge_queue.mode-external");
    desk.click("settings-save-btn");
    {
        let saved = saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        let write = &saved[0];
        assert_eq!(write.owner.organization(), Some("docs"));
        assert_eq!(write.expected, Digest::of_bytes(source.as_bytes()));
        let form =
            yunta_domain::settings::form(&write.source, ConfigScope::Shared, &[], None).unwrap();
        assert_eq!(form.values["assignments"]["writer"], "spare");
        assert_eq!(form.values["merge_queue"]["mode"], "external");
    }
    desk.click("settings-set-merge_queue.mode-manual_pr_merge");
    *desk.daemon.settings_rejection.lock().unwrap() = Some(ProtocolError::new(
        ErrorCode::Conflict,
        Some("settings_changed"),
        "The list of projects changes.",
    ));
    desk.click("settings-save-btn");
    assert!(desk.bounds("settings-conflict-reload").is_some());
    assert!(desk.bounds("settings-conflict-overwrite").is_none());
    desk.click("settings-conflict-reload");
    assert!(desk.bounds("settings-conflict-reload").is_none());
    desk.click("settings-scope-project");
    desk.click("settings-project");
    assert!(desk.bounds("settings-project-private").is_none());
    desk.click("settings-project-manual");
    assert_eq!(desk.at("settings-project").value, "manual");
    assert!(reads.lock().unwrap().contains(&json!("manual")));
    assert_eq!(
        desk.store.read_with(&desk.cx, |s, _| s.new_run_place()),
        launch
    );
    desk.click("settings-scope-shared");
    desk.click("settings-set-merge_queue.mode-manual_pr_merge");
    *desk.daemon.settings_rejection.lock().unwrap() = Some(ProtocolError::new(
        ErrorCode::Forbidden,
        Some("workspace_access"),
        "Access to this owner is unavailable.",
    ));
    desk.click("settings-save-btn");
    assert!(desk.bounds("settings-save-btn").is_none());
    assert!(desk.find("settings-shared-impact").is_none());
    desk.click("settings-owner");
    desk.press("home enter");
    assert!(desk.bounds("settings-save-btn").is_none());
    assert!(desk.find("settings-shared-impact").is_none());
    assert!(!reads.lock().unwrap().contains(&json!({"kind":"server"})));
}

/// A provider affects the whole organization. Only a second review can grant a project access.
/// Reached by: `crates/render/src/delivery_settings.rs`, `crates/desktop/src/connection/delivery.rs`, `crates/desktop/src/views/factory_views/settings/delivery.rs`
#[gpui::test]
fn native_delivery_keeps_provider_and_project_consent_separate(cx: &mut TestAppContext) {
    use yunta_domain::id::{Digest, RunId};
    let mut daemon = ScriptDaemon::new(script());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let provider = Digest::of_bytes(b"provider");
    let grant = Digest::of_bytes(b"grant");
    let owner = json!({"kind":"organization","id":"north"});
    let north = owner.clone();
    let program = json!({"name":"forge","title":"Forge"});
    let expected = provider.clone();
    let access = grant.clone();
    daemon.config = Some(Box::new(move |method, params| match method {
        Method::SettingsList => Some(json!({"items": [
            {"owner":north, "label":"North", "can_manage":true, "projects":["api","site"]},
            {"owner":{"kind":"server"}, "label":"Server", "can_manage":false, "projects":[]}
        ]})),
        Method::SettingsGet => Some(
            json!({"owner":north,"source":"","projects":["api","site"],"revision":Digest::example()}),
        ),
        Method::SettingsEdit => Some(json!(yunta_domain::settings::form(
            params["source"].as_str().unwrap(),
            ConfigScope::Shared,
            &[],
            None
        )
        .unwrap())),
        Method::ConfigGet => Some(json!({"scope":"project", "source":"", "revision":"rev"})),
        Method::ConnectorDeliveryProvider => {
            assert_eq!(params, json!({"owner":north}));
            Some(
                json!({"owner":north,"source":"unset","revision":expected,"choices":[program],
                "projects":["api","site"],"open_runs":[{"project":"api","number":41,"run_id":RunId::from_parts(1,2)}]}),
            )
        }
        Method::ConnectorDelivery => {
            assert!(params == json!({"project":"api"}) || params == json!({"project":"site"}));
            Some(
                json!({"project":"api","owner":{"kind":"organization","name":"North"},
                "source":"selected","provider":program,"repository":"north/api","connection":{"kind":"available"},
                "editor":{"needs_connection":false,"revision":access,"organization":"north","project":{
                    "accounts":[{"connection":"writer","account":"Robin"}],"requires_approval":true,"granted":false}}}),
            )
        }
        Method::ConnectorSetDeliveryProvider | Method::ConnectorSetDelivery => {
            recorded.lock().unwrap().push((method, params));
            Some(json!({"ok":method == Method::ConnectorSetDeliveryProvider}))
        }
        _ => None,
    }));
    let mut desk = Desk::on(cx, daemon);
    desk.click("nav-settings");
    assert!(desk.bounds("settings-delivery").is_none());
    desk.click("settings-section");
    desk.click("settings-section-Delivery");
    desk.click("settings-delivery");
    assert!(desk
        .at("settings-delivery-impact")
        .label
        .contains("api #41"));
    desk.click("settings-delivery-option-0");
    assert!(desk.at("settings-delivery-review").label.contains("North"));
    desk.click("settings-delivery-cancel");
    assert!(requests.lock().unwrap().is_empty());
    desk.click("settings-delivery-option-0");
    desk.click("settings-delivery-confirm");
    assert_eq!(
        *requests.lock().unwrap(),
        vec![(
            Method::ConnectorSetDeliveryProvider,
            json!({"owner":owner,"expected":provider,"choice":{"kind":"use","provider":"forge"}})
        )]
    );

    desk.click("settings-scope-project");
    desk.click("settings-project");
    desk.click("settings-project-api");
    desk.click("settings-delivery");
    assert!(desk
        .at("settings-delivery-option-0")
        .label
        .contains("Request approval"));
    desk.click("settings-delivery-option-0");
    assert_eq!(
        desk.at("settings-delivery-confirm").label,
        "Request approval"
    );
    let review = desk.at("settings-delivery-review").label;
    assert!(
        review.contains("north/api")
            && review.contains("Robin")
            && review.contains("merge pull requests"),
        "{review}"
    );
    desk.click("settings-project");
    desk.click("settings-project-site");
    assert!(desk.bounds("settings-delivery-confirm").is_none());
    // The daemon repeats the reply for api after the project changes.
    desk.click("settings-delivery");
    assert!(desk.bounds("settings-delivery-reload").is_some());
    assert!(desk.bounds("settings-delivery-option-0").is_none());
    desk.click("settings-project");
    desk.click("settings-project-api");
    assert!(desk.bounds("settings-delivery-confirm").is_none());
    assert_eq!(requests.lock().unwrap().len(), 1);
    desk.click("settings-delivery");
    desk.click("settings-delivery-option-0");
    desk.click("settings-delivery-confirm");
    assert!(desk.bounds("settings-delivery-reload").is_some());
    assert!(desk.bounds("settings-delivery-confirm").is_none());
    assert_eq!(
        requests.lock().unwrap()[1],
        (
            Method::ConnectorSetDelivery,
            json!({"project":"api","expected":grant,"choice":{"kind":"enable_project","connection":"writer"}})
        )
    );
    desk.click("settings-scope-shared");
    desk.click("settings-owner");
    desk.press("end enter");
    assert!(desk.bounds("settings-delivery").is_none());
}
