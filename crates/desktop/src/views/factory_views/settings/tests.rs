//! Exercise the form through GPUI with a local preview and a resolved draft.

use super::*;
use crate::{DaemonTarget, TargetDesktopTransport};
use gpui::{KeyUpEvent, Keystroke, TestAppContext, VisualTestContext};
use serde_json::json;
use std::sync::Arc;

mod agent_profiles;
mod choices;
mod leeway;

/// What a screen reader gets of one thing of the window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Heard {
    id: String,
    role: String,
    label: String,
    description: String,
    value: String,
    is_on: bool,
    expanded: Option<bool>,
    is_focused: bool,
}

struct Settings {
    ui: VisualTestContext,
    store: Entity<DesktopStore>,
    _runtime: tokio::runtime::Runtime,
}

/// The same key context as the main and detached windows, with the whole pane for Settings.
struct SettingsWindow(Entity<FactoryWorkspaceView>);

impl Render for SettingsWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("Workspace")
            .flex()
            .size_full()
            .child(self.0.clone())
    }
}

impl Settings {
    fn open(cx: &mut TestAppContext, source: &str, prepare: impl FnOnce(&mut ConfigForm)) -> Self {
        Self::open_layer(cx, ConfigScope::Project, source, prepare)
    }

    fn open_layer(
        cx: &mut TestAppContext,
        scope: ConfigScope,
        source: &str,
        prepare: impl FnOnce(&mut ConfigForm),
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let preview = DaemonTarget::OfflinePreview.to_option();
        let mut state = DesktopStore::new(preview.clone(), vec![preview], Default::default(), None);
        state.open_factory_tab(FactorySection::Settings);
        state.active_settings_scope = scope;
        state.edit_config_draft(scope, source.to_string());
        prepare(
            state
                .config_editors
                .get_mut(&scope)
                .unwrap()
                .fields
                .as_mut()
                .unwrap(),
        );
        let store = cx.new(|_| state);
        let connection = cx.new(|cx| {
            DaemonConnection::new(
                Arc::new(TargetDesktopTransport::new(DaemonTarget::OfflinePreview)),
                runtime.handle().clone(),
                store.clone(),
                cx,
            )
        });
        let window = cx.add_window(|window, cx| {
            cx.bind_keys(crate::build_keybindings());
            SettingsWindow(cx.new(|cx| {
                let mut view = FactoryWorkspaceView::new(store.clone(), connection, window, cx);
                view.bind_section(FactorySection::Settings, cx);
                view
            }))
        });
        let ui = VisualTestContext::from_window(window.into(), cx);
        ui.simulate_resize(gpui::size(px(1190.), px(1110.)));
        ui.run_until_parked();
        Self {
            ui,
            store,
            _runtime: runtime,
        }
    }

    fn click(&mut self, id: &'static str) {
        let bounds = self
            .ui
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("Missing {id}"));
        self.ui
            .simulate_click(bounds.center(), gpui::Modifiers::none());
        self.ui.run_until_parked();
    }

    fn choose_section(&mut self, id: &'static str) {
        self.click("settings-section");
        self.click(id);
    }

    fn enter(&mut self, id: &'static str, text: &str) {
        self.click(id);
        self.ui.simulate_keystrokes("home shift-end backspace");
        if !text.is_empty() {
            self.ui.simulate_input(text);
        }
        self.ui.run_until_parked();
    }

    fn heard(&mut self) -> Vec<Heard> {
        self.ui.run_until_parked();
        let tree = self
            .ui
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("the window has an accessibility tree");
        let tree: Value = serde_json::from_str(&tree).unwrap();
        let word = |of: &Value| of.as_str().unwrap_or_default().to_string();
        let nodes = tree["nodes"].as_object().unwrap().iter();
        let heard = nodes.map(|(key, node)| {
            let aria = &node["aria"];
            let id = word(&node["element_id"]);
            let named = id.strip_prefix("Name(\"");
            let named = named.and_then(|id| id.strip_suffix("\")"));
            Heard {
                id: named.unwrap_or(&id).to_string(),
                role: word(&aria["role"]),
                label: word(&aria["label"]),
                description: word(&aria["description"]),
                value: word(&aria["value"]),
                is_on: aria["toggled"] == "True",
                expanded: aria["expanded"].as_bool(),
                is_focused: tree["gpui_focus"] == key.as_str(),
            }
        });
        heard.collect()
    }

    fn hears(&mut self, id: &str) -> Heard {
        let heard = self.heard().into_iter().find(|it| it.id == id);
        heard.unwrap_or_else(|| panic!("nobody hears {id}"))
    }

    fn says(&mut self, id: &str) -> Option<String> {
        let heard = self.heard().into_iter().find(|it| it.id == id);
        heard.map(|it| it.label)
    }

    /// The options that are picked, which is one.
    fn picked(&mut self) -> Vec<String> {
        let heard = self.heard().into_iter();
        let picked = heard.filter(|it| it.role == "RadioButton" && it.is_on);
        picked.map(|it| it.id).collect()
    }

    fn focused(&mut self) -> Heard {
        let heard = self.heard().into_iter().find(|it| it.is_focused);
        heard.expect("the focus is on something with a name")
    }

    /// Presses `keys` and lets them go: a control does what it does as Enter comes up.
    fn keys(&mut self, keys: &str) {
        let os = self.ui.read(|cx| cx.platform_info().os);
        for key in keys.split(' ') {
            self.ui.simulate_keystrokes(key);
            let keystroke = Keystroke::parse_with_os(key, os).expect("a key");
            self.ui.simulate_event(KeyUpEvent { keystroke });
        }
        self.ui.run_until_parked();
    }

    fn draft(&self) -> ConfigForm {
        self.store.read_with(&self.ui, |s, _| {
            s.config_editors[&s.active_settings_scope]
                .fields
                .clone()
                .unwrap()
        })
    }
}

/// Section choices take one tab stop even on the narrowest pane. The list stays in the
/// window, Escape leaves the draft and selection alone and the keys reach the last item.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`, `crates/desktop/src/views/picker.rs`
#[gpui::test]
fn one_section_picker_fits_the_settings_pane(cx: &mut TestAppContext) {
    let source = "version: 1\n";
    let mut s = Settings::open(cx, source, |_| {});
    s.ui.simulate_accessibility_activation();
    for (width, height) in [
        (728., 520.),
        (480., 520.),
        (360., 520.),
        (320., 240.),
        (1440., 900.),
    ] {
        s.ui.simulate_resize(gpui::size(px(width), px(height)));
        s.ui.run_until_parked();
        let choices: Vec<_> = s
            .heard()
            .into_iter()
            .filter(|item| item.id.starts_with("settings-section-"))
            .map(|item| item.label)
            .collect();
        assert!(choices.is_empty(), "{width}×{height} shows {choices:?}");
        let section = s.hears("settings-section");
        assert_eq!(section.role, "ComboBox");
        assert_eq!(section.value, "General");
        assert_eq!(section.expanded, Some(false));
        let control = s.ui.debug_bounds("settings-section").unwrap();
        let search = s.ui.debug_bounds("settings-search").unwrap();
        assert!(
            control.right() <= search.left() || control.bottom() <= search.top(),
            "{control:?} overlaps {search:?}"
        );
        assert!(search.right() <= px(width), "{search:?}");
        let page = s.ui.debug_bounds("settings-body").unwrap();
        if !page.contains(&control.center()) {
            s.ui.simulate_event(gpui::ScrollEvent {
                position: page.center(),
                delta: gpui::ScrollDelta::Pixels(point(
                    px(0.),
                    page.center().y - control.center().y,
                )),
                ..Default::default()
            });
            s.ui.run_until_parked();
        }
        let visible = s.ui.debug_bounds("settings-section").unwrap();
        assert!(
            page.contains(&visible.center()),
            "{width}×{height} has {control:?} then {visible:?} in {page:?}"
        );
        s.click("settings-section");
        let list =
            s.ui.debug_bounds("settings-sections")
                .unwrap_or_else(|| panic!("{width}×{height} has {visible:?} in {page:?}"));
        assert!(
            list.left() >= px(0.) && list.right() <= px(width),
            "{list:?}"
        );
        assert!(
            list.top() >= px(0.) && list.bottom() <= px(height),
            "{list:?}"
        );
        assert_eq!(s.hears("settings-section").expanded, Some(true));
        s.keys("end");
        let last = s.ui.debug_bounds("settings-section-Other").unwrap();
        assert!(list.contains(&last.center()), "{last:?} outside {list:?}");
        s.keys("escape");
        assert_eq!(s.focused().id, "settings-section");
        assert_eq!(s.focused().value, "General");
        assert_eq!(s.focused().expanded, Some(false));
        s.keys("down end enter");
        assert_eq!(s.focused().value, "Other");
        s.keys("enter home enter");
        assert_eq!(s.focused().value, "General");
        assert_eq!(s.draft().source, source);
    }
}

/// Search spans the layer. Choosing a task clears the search and keeps its related fields
/// together without changing the scope or the draft.
/// Reached by: `crates/render/src/settings_navigation.rs`, `crates/desktop/src/views/factory_views/settings/sections.rs`
#[gpui::test]
fn choosing_a_section_from_search_shows_all_of_its_fields(cx: &mut TestAppContext) {
    let source = "version: 1\n";
    let mut s = Settings::open_layer(cx, ConfigScope::Person, source, |_| {});
    s.ui.simulate_accessibility_activation();
    s.enter("settings-search", "branch template");
    assert_eq!(s.hears("settings-section").value, "Search results");
    assert!(s.ui.debug_bounds("settings-edit-network.hosts").is_none());
    s.click("settings-section");
    assert!(s.ui.debug_bounds("settings-section-Workspace").is_none());
    assert!(s.ui.debug_bounds("settings-section-Prices").is_none());
    s.keys("e enter");
    assert_eq!(s.focused().value, "Environment");
    assert!(s
        .ui
        .debug_bounds("settings-edit-workspace.worktree")
        .is_some());
    assert!(s.ui.debug_bounds("settings-edit-network.hosts").is_some());
    s.choose_section("settings-section-Providers");
    assert!(s.ui.debug_bounds("settings-add-providers").is_some());
    assert!(s.ui.debug_bounds("settings-edit-prices.source").is_some());
    assert!(s.ui.debug_bounds("settings-open-providers").is_some());
    s.click("settings-section");
    s.keys("tab");
    assert_eq!(s.hears("settings-section").expanded, Some(false));
    assert_eq!(s.focused().label, "Find a setting or profile");
    s.click("settings-section");
    s.click("settings-search");
    assert_eq!(s.hears("settings-section").expanded, Some(false));
    assert_eq!(s.draft().source, source);
}

/// A command is a script, including its indentation and blank lines. A blank script stays local.
/// Reached by: `crates/desktop/src/views/text_input.rs`, `crates/desktop/src/views/factory_views/settings.rs`, `crates/domain/src/settings.rs`
#[gpui::test]
fn native_command_keeps_multiline_text_and_rejects_blank_input(cx: &mut TestAppContext) {
    let mut s = Settings::open(cx, "version: 1\ncommands:\n  check: echo old\n", |_| {});
    s.choose_section("settings-section-Commands");
    s.click("settings-edit-commands-check");
    s.enter("settings-field-cmd", "   ");
    s.click("settings-apply");
    assert_eq!(s.draft().values["commands"]["check"], "echo old");
    assert!(s.ui.debug_bounds("settings-save-btn").is_none());
    s.enter("settings-field-cmd", "echo one");
    s.ui.simulate_keystrokes("enter enter");
    s.ui.simulate_input("  echo two ");
    s.ui.run_until_parked();
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["commands"]["check"],
        "echo one\n\n  echo two "
    );
}

fn catalog(form: &mut ConfigForm) {
    let resolved = json!({
        "providers":[],"agent_profiles":[],
        "commands":["check","lint"],"environments":["ci"],"secrets":["CI_TOKEN"]
    });
    form.catalog = Some(serde_json::from_value(resolved).unwrap());
}

/// A blocked change keeps the previous setting. The alternative writes a YAML integer.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`, `crates/domain/src/settings.rs`
#[gpui::test]
fn native_adoption_choices_respect_blocked_options_and_number_types(cx: &mut TestAppContext) {
    let mut s = Settings::open(cx, "version: 1\nadoption:\n  level: 1\n", |form| {
        form.fields = vec![serde_json::from_value(json!({
            "label":"Adoption","path":["adoption","level"],"section":"General","kind":"number",
            "options":["0","1","2","3"],"description":"Review policy","effective":"1",
            "rules":{"blocked":{"3":"Organization caps this project at 2."},"min":1,"max":2}
        }))
        .unwrap()];
    });
    s.click("settings-set-adoption.level-3");
    assert_eq!(s.draft().values["adoption"]["level"], 1);
    s.click("settings-set-adoption.level-0");
    assert_eq!(s.draft().values["adoption"]["level"], 1);
    s.click("settings-set-adoption.level-2");
    assert_eq!(s.draft().values["adoption"]["level"], 2);
}

/// Guards accept inherited commands. Removing the old selection edits the array, not the command.
/// Reached by: `crates/desktop/src/views/factory_views/settings/controls.rs`, `crates/domain/src/settings.rs`
#[gpui::test]
fn native_guard_references_use_catalog_commands(cx: &mut TestAppContext) {
    let mut s = Settings::open(
        cx,
        "version: 1\ncommands:\n  check: cargo test\nguards: [check]\n",
        |form| {
            catalog(form);
            let field = json!({
                "label":"Guards", "path":["guards"], "section":"Commands",
                "kind":"list", "options":[], "description":""
            });
            form.fields = vec![serde_json::from_value(field).unwrap()];
        },
    );
    s.choose_section("settings-section-Commands");
    s.click("settings-edit-guards");
    s.click("settings-add-value-lint");
    s.click("settings-value-Remove-0");
    s.click("settings-apply");
    assert_eq!(s.draft().values["guards"], json!(["lint"]));
    assert_eq!(s.draft().values["commands"]["check"], "cargo test");
}

/// Program arguments preserve spaces and empty strings as distinct argv entries.
/// Reached by: `crates/desktop/src/views/factory_views/settings/controls.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`
#[gpui::test]
fn native_acp_program_preserves_argument_boundaries(cx: &mut TestAppContext) {
    let mut s = Settings::open(cx, "version: 1\n", catalog);
    s.choose_section("settings-section-Providers");
    s.click("settings-add-providers");
    s.enter("settings-field-name", "test-agent");
    s.enter("settings-field-acp", "demo --run");
    s.click("settings-apply");
    assert!(s.ui.debug_bounds("settings-save-btn").is_none());
    s.enter("settings-field-acp", "demo");
    s.click("settings-add-acp-argument");
    s.ui.simulate_input("--run");
    s.click("settings-add-acp-argument");
    s.ui.simulate_input("one argument");
    s.click("settings-add-acp-argument");
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["providers"]["test-agent"]["acp"],
        json!(["demo", "--run", "one argument", ""])
    );
}

/// Changing a credential helper leaves each argument intact, including the last empty one.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`
#[gpui::test]
fn changing_the_helper_preserves_its_arguments(cx: &mut TestAppContext) {
    let mut s = Settings::open_layer(
        cx,
        ConfigScope::Person,
        "version: 1\nsecrets:\n  KEY: {exec: [helper, \"one\\ntwo\", '']}\n",
        |_| {},
    );
    s.choose_section("settings-section-Other");
    s.click("settings-edit-secrets.KEY.exec");
    s.enter("settings-field-value", "replacement");
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["secrets"]["KEY"]["exec"],
        json!(["replacement", "one\ntwo", ""])
    );
}

/// A typed amount keeps compound syntax. A presentation change alone is not a tighter limit.
/// Reached by: `crates/desktop/src/views/factory_views/settings/choices.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`
#[gpui::test]
fn native_quantities_preserve_compounds_and_compare_magnitudes(cx: &mut TestAppContext) {
    use yunta_domain::settings::{ConfigQuantity, FieldRules};
    let mut s = Settings::open(cx, "version: 1\nlimits:\n  session_idle: 10m\n", |form| {
        let mut field = form
            .fields
            .iter()
            .find(|f| f.path == ["limits", "session_idle"])
            .unwrap()
            .clone();
        field.rules = Some(FieldRules {
            quantity: Some(ConfigQuantity::Bytes),
            ..Default::default()
        });
        assert!(matches_effective(&field, &json!("16MiB"), "16777216"));
        field.rules = Some(FieldRules {
            quantity: Some(ConfigQuantity::Duration),
            max: Some(5400),
            ..Default::default()
        });
        assert!(matches_effective(&field, &json!("10m"), "600s"));
        assert!(!matches_effective(&field, &json!("10m"), "601s"));
        field.section = "General".into();
        form.fields = vec![field];
    });
    s.click("settings-edit-limits.session_idle");
    s.enter("settings-field-value", "2");
    s.click("settings-unit-h");
    s.click("settings-apply");
    assert_eq!(s.draft().values["limits"]["session_idle"], "10m");
    s.enter("settings-field-value", "1h 30m");
    s.click("settings-unit-s");
    s.click("settings-apply");
    assert_eq!(s.draft().values["limits"]["session_idle"], "1h 30m");
}

/// Leaving an invalid field through the scope tabs preserves the text. Only an explicit
/// reset removes an override. Zero stays a valid value where the engine permits it.
/// Reached by: `crates/desktop/src/views/factory_views.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`, `crates/desktop/src/views/text_input.rs`
#[gpui::test]
fn native_limit_and_scope_navigation_preserve_unapplied_input(cx: &mut TestAppContext) {
    let source = "version: 1\nlimits:\n  visits: 3\n";
    let mut s = Settings::open(cx, source, |form| {
        let field = form
            .fields
            .iter_mut()
            .find(|f| f.path == ["limits", "visits"])
            .unwrap();
        field.rules = Some(yunta_domain::settings::FieldRules {
            min: Some(0),
            max: Some(100),
            ..Default::default()
        });
    });
    s.enter("settings-search", "step visits");
    s.click("settings-edit-limits.visits");
    for raw in ["", "1e3", "1.5", "101", "+2", "-"] {
        s.enter("settings-field-value", raw);
        s.click("settings-apply");
        assert_eq!(s.draft().source, source);
        assert!(s.ui.debug_bounds("settings-save-btn").is_none());
    }
    s.click("settings-scope-project");
    s.ui.simulate_keystrokes("left");
    s.ui.run_until_parked();
    assert_eq!(
        s.store
            .read_with(&s.ui, |store, _| store.active_settings_scope),
        ConfigScope::Shared
    );
    s.ui.simulate_keystrokes("right");
    s.ui.run_until_parked();
    s.click("settings-apply");
    assert_eq!(s.draft().source, source);
    s.enter("settings-field-value", "0");
    s.click("settings-apply");
    assert_eq!(s.draft().values["limits"]["visits"], 0);
}

/// The command picker accepts only secret names and preserves an unrelated command key.
/// Reached by: `crates/desktop/src/views/factory_views/settings/controls.rs`, `crates/desktop/src/views/factory_views/settings/choices.rs`
#[gpui::test]
fn native_command_selects_environment_and_secret_references(cx: &mut TestAppContext) {
    let mut s = Settings::open(
        cx,
        "version: 1\ncommands:\n  check:\n    cmd: echo test\n    report: junit_xml\n",
        catalog,
    );
    s.enter("settings-search", "secret names");
    s.click("settings-edit-commands-check");
    s.click("settings-choice-environment-0");
    s.enter("settings-field-secrets", "bad name");
    s.click("settings-secrets-add");
    s.click("settings-apply");
    assert!(s.ui.debug_bounds("settings-save-btn").is_none());
    s.enter("settings-field-secrets", "");
    s.click("settings-add-secrets-CI_TOKEN");
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["commands"]["check"],
        json!({"cmd":"echo test","environment":"ci","secrets":["CI_TOKEN"],"report":"junit_xml"})
    );
}

/// Launch kind changes replace only the mutually exclusive key, keeping a custom
/// override and the user's argument list intact.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`, `crates/domain/src/settings.rs`
#[gpui::test]
fn native_cli_to_acp_preserves_launch_override(cx: &mut TestAppContext) {
    let mut s = Settings::open(
        cx,
        "version: 1\nproviders:\n  team:\n    cli: codex\n    command: [wrapper, 'one arg', '']\n",
        catalog,
    );
    s.choose_section("settings-section-Providers");
    s.click("settings-edit-providers-team");
    s.click("settings-choice-cli-0");
    s.enter("settings-field-acp", "agent");
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["providers"]["team"],
        json!({"acp":["agent"],"command":["wrapper","one arg",""]})
    );
}

/// An assignment names an available profile and can be reset independently of its definition.
/// Reached by: `crates/render/src/role_assignments.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`, `crates/desktop/src/views/factory_views/settings/controls.rs`
#[gpui::test]
fn native_workflow_role_assignments_edit_only_the_chosen_layer(cx: &mut TestAppContext) {
    let mut s = Settings::open(
        cx,
        "version: 1\nagent_profiles:\n  build: {provider: claude}\n  spare: {provider: codex}\n",
        |_| {},
    );
    let profiles = s.draft().values["agent_profiles"].clone();
    s.choose_section("settings-section-Workflow roles");
    s.click("settings-add-assignments");
    s.enter("settings-field-name", "writer");
    s.click("settings-choice-agent_profile-0");
    s.click("settings-apply");
    assert_eq!(s.draft().values["assignments"]["writer"], "build");
    s.click("settings-set-assignments.writer-spare");
    assert_eq!(s.draft().values["assignments"]["writer"], "spare");
    s.click("settings-reset-assignments.writer");
    assert!(s.draft().values["assignments"]["writer"].is_null());
    assert_eq!(s.draft().values["agent_profiles"], profiles);
    s.enter("settings-search", "workflow roles");
    assert!(s.ui.debug_bounds("settings-add-assignments").is_some());
}

/// An inherited choice can be overridden without copying the inherited profile into the project.
/// Reached by: `crates/render/src/role_assignments.rs`, `crates/desktop/src/views/factory_views/settings.rs`
#[gpui::test]
fn a_personal_assignment_can_be_overridden_in_the_project(cx: &mut TestAppContext) {
    let mut s = Settings::open(cx, "version: 1\n", |form| {
        form.catalog = Some(
            serde_json::from_value(json!({
                "providers": [], "commands": [], "environments": [], "secrets": [],
                "agent_profiles": [
                    {"name": "build", "provider": "codex", "fallback": []},
                    {"name": "check", "provider": "claude", "fallback": []}
                ],
                "assignments": {"writer": {"agent_profile": "build", "source": "person"}}
            }))
            .unwrap(),
        );
    });
    s.choose_section("settings-section-Workflow roles");
    s.ui.simulate_accessibility_activation();
    assert!(s.hears("settings-set-assignments.writer-build").is_on);
    assert!(s
        .ui
        .debug_bounds("settings-reset-assignments.writer")
        .is_none());
    s.click("settings-set-assignments.writer-check");
    assert_eq!(s.draft().values["assignments"]["writer"], "check");
    assert!(s.draft().values["agent_profiles"].is_null());
    s.click("settings-reset-assignments.writer");
    assert!(s.draft().values["assignments"]["writer"].is_null());
}
