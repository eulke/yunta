//! The keys, painted labels and request bodies have to agree on which settings change.
//! Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/settings.rs`, `crates/tui/src/settings_calls.rs`, `crates/protocol/src/settings.rs`, `crates/protocol/src/connectors.rs`

use super::*;
use crate::views::render_app_to_text;
use crate::{News, TuiTheme};
use serde_json::json;
use yunta_domain::config::ConfigScope;
use yunta_domain::id::{Digest, RunId};
use yunta_domain::settings::layered_form;
use yunta_protocol::connectors::{
    DeliveryProjectChoice, DeliveryProviderChoice, SetDeliveryParams, SetDeliveryProviderParams,
};
use yunta_protocol::methods::{ConfigSaveParams, Method, Role};
use yunta_protocol::settings::SaveSettingsParams;
use yunta_protocol::views::ExpectedRevision;

fn session() -> TuiApp {
    let mut app = crate::seeded_app();
    app.connected_role = Some(Role::Admin);
    app.screen = ScreenId::Settings;
    app.on_resize(60, 24);
    app.on_focus(true);
    app
}

fn text(app: &mut TuiApp) -> String {
    render_app_to_text(app, 60, 24, &TuiTheme::plain_ascii())
}

fn key(app: &mut TuiApp, key: KeyCode) -> Vec<Effect> {
    app.handle_key(KeyEvent::plain(key), false).effects
}

fn type_in(app: &mut TuiApp, input: &str) {
    for letter in input.chars() {
        key(app, KeyCode::Char(letter));
    }
}

fn sent(effects: Vec<Effect>, method: Method) -> Effect {
    let found = effects.iter().find(|e| e.method() == method);
    found
        .unwrap_or_else(|| panic!("missing {method:?} in {effects:?}"))
        .clone()
}

fn group(name: &str, projects: &[&str]) -> Value {
    json!({"owner":{"kind":"organization","id":name},"label":name.to_uppercase(),
        "can_manage":true,"projects":projects})
}

fn directory(app: &mut TuiApp, shortcut: char, items: Vec<Value>) -> Vec<Effect> {
    let list = sent(key(app, KeyCode::Char(shortcut)), Method::SettingsList);
    assert_eq!(list.to_rpc_params(), json!({}));
    app.apply_news(list.decode_response(json!({"items":items})))
}

fn source(app: &mut TuiApp, read: &Effect, name: &str, source: &str) {
    let owner = json!({"kind":"organization","id":name});
    assert_eq!(read.to_rpc_params(), json!({"owner":owner}));
    let fetched = read.decode_response(
        json!({"owner":owner,"revision":Digest::of_bytes(name.as_bytes()),
        "source": source, "projects":[]}),
    );
    let preview = sent(app.apply_news(fetched), Method::SettingsEdit);
    assert_eq!(
        preview.to_rpc_params(),
        json!({"owner":owner,"source":source,"edits":[]})
    );
    let resolved = layered_form(source, ConfigScope::Shared, &[], vec![], None, |_| {}).unwrap();
    app.apply_news(preview.decode_response(json!(resolved)));
}

#[test]
fn an_owner_with_no_projects_can_assign_a_role_and_save_without_a_project() {
    let mut app = session();
    let read = sent(
        directory(&mut app, 'A', vec![group("north", &[])]),
        Method::SettingsGet,
    );
    source(
        &mut app,
        &read,
        "north",
        "agent_profiles: {audit: {provider: claude, model: opus}}\n",
    );
    let shown = text(&mut app);
    assert!(
        shown.contains("Agents - NORTH (north)")
            && shown.contains("0 projects")
            && shown.contains("audit"),
        "{shown}"
    );
    type_in(&mut app, "/assign role");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Enter);
    type_in(&mut app, "reviewer");
    key(&mut app, KeyCode::Enter);
    type_in(&mut app, "audit");
    let preview = sent(key(&mut app, KeyCode::Enter), Method::SettingsEdit);
    assert!(preview.to_rpc_params().get("project").is_none());
    assert!(app.owners.draft.dirty, "{}", text(&mut app));
    type_in(&mut app, "w");
    let confirm = text(&mut app);
    assert!(confirm.contains("NORTH"), "{confirm}");
    let save = sent(key(&mut app, KeyCode::Enter), Method::SettingsSave);
    let sent: SaveSettingsParams = serde_json::from_value(save.to_rpc_params()).unwrap();
    assert_eq!(sent.expected, Digest::of_bytes(b"north"));
    assert_eq!(sent.owner.organization(), Some("north"));
    assert!(sent.source.contains("reviewer") && sent.source.contains("audit"));
    let Effect::Settings(call) = save else {
        unreachable!()
    };
    app.apply_news(News::Settings {
        call,
        answer: Err(ProtocolError::conflict("settings", json!(null), "changed")),
    });
    assert!(app.owners.draft.dirty);
    assert_eq!(app.owners.draft.source, sent.source);
    let conflict = text(&mut app);
    assert!(conflict.contains("draft is intact"), "{conflict}");
}

#[test]
fn a_late_reply_and_a_draft_never_move_to_another_owner() {
    let mut app = session();
    let groups = vec![group("north", &[]), group("south", &[])];
    directory(&mut app, 'A', groups);
    let read_north = sent(key(&mut app, KeyCode::Enter), Method::SettingsGet);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Down);
    let read_south = sent(key(&mut app, KeyCode::Enter), Method::SettingsGet);
    source(&mut app, &read_south, "south", "");
    app.apply_news(
        read_north.decode_response(json!({"owner":{"kind":"organization","id":"north"},
        "source":"# north","revision":Digest::of_bytes(b"north"),"projects":[]})),
    );
    assert_eq!(app.owners.draft.source, "");
    type_in(&mut app, "i# south");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Up);
    let read = sent(key(&mut app, KeyCode::Enter), Method::SettingsGet);
    source(&mut app, &read, "north", "");
    assert!(!text(&mut app).contains("# south"));
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Down);
    let restored = sent(key(&mut app, KeyCode::Enter), Method::SettingsEdit);
    assert_eq!(restored.to_rpc_params()["owner"]["id"], "south");
    assert_eq!(app.owners.draft.source.trim(), "# south");
    assert_eq!(
        app.owners.draft.revision,
        Some(Digest::of_bytes(b"south").to_string())
    );
}

#[test]
fn project_drafts_keep_the_registration_and_revision_across_navigation() {
    let mut app = session();
    directory(&mut app, 'P', vec![group("team", &["api", "web"])]);
    let read = sent(key(&mut app, KeyCode::Enter), Method::ConfigGet);
    assert_eq!(
        read.to_rpc_params(),
        json!({"scope":"project","project":"api"})
    );
    app.apply_news(
        read.decode_response(json!({"scope":"project","source":"","revision":"api-revision"})),
    );
    type_in(&mut app, "i# for api");
    let preview = sent(key(&mut app, KeyCode::Enter), Method::ConfigEdit);
    assert_eq!(preview.to_rpc_params()["project"], "api");
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Down);
    let web = sent(key(&mut app, KeyCode::Enter), Method::ConfigGet);
    assert_eq!(web.to_rpc_params()["project"], "web");
    app.apply_news(web.decode_response(json!({"scope":"project","source":"# web"})));
    assert!(!app.owners.draft.dirty);
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Enter);
    let shown = text(&mut app);
    assert!(
        shown.contains("api") && shown.contains("# for api"),
        "{shown}"
    );
    type_in(&mut app, "w");
    let save = sent(key(&mut app, KeyCode::Enter), Method::ConfigSave);
    let params: ConfigSaveParams = serde_json::from_value(save.to_rpc_params()).unwrap();
    assert_eq!(params.project.as_deref(), Some("api"));
    assert_eq!(params.source.trim(), "# for api");
    assert_eq!(
        params.expected,
        ExpectedRevision::Revision {
            sha256: "api-revision".into()
        }
    );
}

#[test]
fn choosing_a_provider_keeps_project_consent_separate() {
    let mut app = session();
    let team = group("north", &["api"]);
    let read = sent(
        directory(&mut app, 'D', vec![team.clone()]),
        Method::ConnectorDeliveryProvider,
    );
    let owner = &team["owner"];
    let program = json!({"name":"forge","title":"Forge"});
    let revision = Digest::of_bytes(b"provider");
    assert_eq!(read.to_rpc_params(), json!({"owner":owner}));
    app.apply_news(read.decode_response(json!({"owner":owner,"source":"unset","revision":revision,
        "choices":[program],"projects":["api"],"open_runs":[{"project":"api","number":41,"run_id":RunId::from_parts(1, 2)}]})));
    let shown = text(&mut app);
    assert!(
        shown.contains("Use Forge (forge)") && shown.contains("api #41"),
        "{shown}"
    );
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Esc);
    assert!(!app.owners.draft.saving);
    key(&mut app, KeyCode::Enter);
    let choose = sent(
        key(&mut app, KeyCode::Enter),
        Method::ConnectorSetDeliveryProvider,
    );
    let params: SetDeliveryProviderParams = serde_json::from_value(choose.to_rpc_params()).unwrap();
    assert_eq!(params.expected, revision);
    assert_eq!(params.owner.organization(), Some("north"));
    assert!(
        matches!(params.choice, DeliveryProviderChoice::Use{provider} if provider.as_str()=="forge")
    );
    // Reopening Settings from the palette must leave this confirmation attached to its reply.
    assert!(app.jump_cockpit_screen('S').effects.is_empty());
    assert!(matches!(app.owners.menu, Some(Menu::Delivery(_))));
    app.apply_news(choose.decode_response(json!({"ok":true})));
    assert!(!app.owners.draft.saving);
    directory(&mut app, 'P', vec![team]);
    let project = sent(key(&mut app, KeyCode::Char('d')), Method::ConnectorDelivery);
    assert_eq!(project.to_rpc_params(), json!({"project":"api"}));
    let revision = Digest::of_bytes(b"account");
    app.apply_news(project.decode_response(json!({"project":"api","owner":{"kind":"organization","name":"NORTH"},
        "source":"selected","provider":program,"repository":"north/api","connection":{"kind":"available"},
        "editor":{"needs_connection":false,"revision":revision,"organization":"north","project":{"accounts":[{"connection":"writer","account":"user"}],
        "requires_approval":true,"granted":false}}})));
    let shown = text(&mut app);
    assert!(
        shown.contains("Request approval") && shown.contains("north/api"),
        "{shown}"
    );
    key(&mut app, KeyCode::Enter);
    let choose = sent(key(&mut app, KeyCode::Enter), Method::ConnectorSetDelivery);
    let params: SetDeliveryParams = serde_json::from_value(choose.to_rpc_params()).unwrap();
    assert_eq!(params.expected, revision);
    assert_eq!(params.project, "api");
    assert!(
        matches!(params.choice, DeliveryProjectChoice::EnableProject{connection} if connection.as_str()=="writer")
    );
}

#[test]
fn read_only_groups_and_host_policy_offer_no_save() {
    let mut app = session();
    let mut team = group("ops", &["api"]);
    team["can_manage"] = json!(false);
    let denied = directory(&mut app, 'A', vec![team]);
    assert!(!denied.iter().any(|e| e.method() == Method::SettingsGet));
    assert!(text(&mut app).contains("Read-only"));
    let read = sent(
        directory(&mut app, 'D', vec![group("ops", &[])]),
        Method::ConnectorDeliveryProvider,
    );
    app.apply_news(
        read.decode_response(json!({"owner":{"kind":"organization","id":"ops"},
        "source":"trusted_disabled","revision":Digest::of_bytes(b"host"),
        "choices":[{"name":"forge","title":"Forge"}],"projects":[],"open_runs":[]})),
    );
    let shown = text(&mut app);
    assert!(
        shown.contains("Read-only") && !shown.contains("Use Forge"),
        "{shown}"
    );
    key(&mut app, KeyCode::Enter);
    assert!(app.lifecycle_confirm.is_none());
    let host = sent(key(&mut app, KeyCode::Char('H')), Method::ConfigGet);
    assert_eq!(host.to_rpc_params()["scope"], "person");
}

#[test]
fn a_profile_awaiting_its_model_stays_with_the_owner() {
    let mut app = session();
    directory(
        &mut app,
        'A',
        vec![group("north", &[]), group("south", &[])],
    );
    let north = sent(key(&mut app, KeyCode::Enter), Method::SettingsGet);
    source(&mut app, &north, "north", "");
    type_in(&mut app, "+draft-reviewer");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Esc);
    let named = text(&mut app);
    assert!(named.contains("draft-reviewer"), "{named}");
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Down);
    let south = sent(key(&mut app, KeyCode::Enter), Method::SettingsGet);
    source(&mut app, &south, "south", "");
    assert!(!text(&mut app).contains("draft-reviewer"));
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Up);
    key(&mut app, KeyCode::Enter);
    let restored = text(&mut app);
    assert!(restored.contains("draft-reviewer"), "{restored}");
    type_in(&mut app, "w");
    assert!(app.lifecycle_confirm.is_none());
    assert!(app
        .notice
        .as_deref()
        .is_some_and(|text| text.contains("Choose a model")));
    type_in(&mut app, "r");
    let read = sent(key(&mut app, KeyCode::Enter), Method::SettingsGet);
    source(&mut app, &read, "north", "");
    assert!(!text(&mut app).contains("draft-reviewer"));
}

#[test]
fn a_failed_acknowledgment_keeps_the_draft_for_review() {
    let mut app = session();
    let read = sent(
        directory(&mut app, 'A', vec![group("north", &[])]),
        Method::SettingsGet,
    );
    source(&mut app, &read, "north", "");
    type_in(&mut app, "i# draft");
    key(&mut app, KeyCode::Enter);
    type_in(&mut app, "w");
    let save = sent(key(&mut app, KeyCode::Enter), Method::SettingsSave);
    app.apply_news(save.decode_response(json!({"ok": false})));
    assert!(app.owners.draft.dirty && !app.owners.draft.saving);
    assert!(app.owners.draft.source.contains("draft"));
}
