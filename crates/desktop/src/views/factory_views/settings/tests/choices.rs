//! How a setting follows its source, and what turning that off writes to this layer.

use super::*;
use yunta_domain::config::{parse_config, ConfigScope as Scope};
use yunta_domain::settings::layered_form;

const FOLLOW: &str = "settings-follow-metrics.enabled";
const SWITCH: &str = "settings-switch-metrics.enabled";

/// Unchecking the source pins its current value. Only the switch changes that value.
/// Reached by: `crates/desktop/src/views/factory_views/settings/switch.rs`, `crates/domain/src/settings.rs`, `crates/desktop/src/workspace.rs`
#[gpui::test]
fn native_switch_pins_the_current_value_before_changing_it(cx: &mut TestAppContext) {
    let source = "version: 1\n";
    let mut s = Settings::open(cx, source, |form| {
        let parent = parse_config("metrics: { enabled: false }\n", Scope::Person).unwrap();
        *form = layered_form(source, Scope::Project, &[], vec![parent], None, |_| {}).unwrap();
    });
    s.ui.simulate_accessibility_activation();
    let controls: Vec<_> = s
        .heard()
        .into_iter()
        .filter(|it| it.id.contains("metrics.enabled"))
        .collect();
    assert_eq!(controls.len(), 2, "{controls:?}");
    assert_eq!(s.hears(FOLLOW).role, "CheckBox");
    assert!(s.hears(FOLLOW).label.contains("Use personal setting"));
    assert!(s.hears(FOLLOW).is_on);
    assert_eq!(s.hears(SWITCH).role, "Switch");
    assert!(!s.hears(SWITCH).is_on);
    for width in [360., 1190.] {
        s.ui.simulate_resize(gpui::size(px(width), px(1200.)));
        s.ui.run_until_parked();
        let check = s.ui.debug_bounds(FOLLOW).unwrap();
        let switch = s.ui.debug_bounds(SWITCH).unwrap();
        assert!(check.left() >= px(0.) && switch.right() <= px(width));
        assert!(check.right() <= switch.left() || check.bottom() <= switch.top());
    }
    s.click(SWITCH);
    assert_eq!(s.draft().source, source);
    s.click(FOLLOW);
    assert_eq!(s.draft().values["metrics"]["enabled"], false);
    assert!(!s.hears(FOLLOW).is_on);
    assert!(!s.hears(SWITCH).is_on);
    s.keys("tab");
    assert_eq!(s.focused().id, SWITCH);
    s.keys("space");
    assert_eq!(s.draft().values["metrics"]["enabled"], true);
    let saved = |s: &Settings| {
        s.store.read_with(&s.ui, |store, _| {
            let source = &store.config_editors[&ConfigScope::Project].saved_source;
            ConfigScope::Project.form(source, &[]).unwrap().values
        })
    };
    s.click("settings-save-btn");
    assert_eq!(saved(&s)["metrics"]["enabled"], true);
    s.click(SWITCH);
    assert_eq!(s.draft().values["metrics"]["enabled"], false);
    s.keys("shift-tab enter");
    assert!(s.draft().values["metrics"].is_null());
    assert!(s.hears(FOLLOW).is_on);
    assert_eq!(s.hears(SWITCH).role, "Switch");
    assert!(!s.hears(SWITCH).is_on);
    s.keys("tab");
    assert_ne!(s.focused().id, SWITCH);
    s.click("settings-save-btn");
    assert!(saved(&s)["metrics"].is_null());
}

/// The effective policy takes precedence over a saved request. Once cleared,
/// the locked field explains the restriction without inviting another override.
/// Reached by: `crates/desktop/src/views/factory_views/settings/switch.rs`, `crates/render/src/settings_switch.rs`, `crates/domain/src/settings/controls.rs`
#[gpui::test]
fn native_switch_respects_a_stricter_parent(cx: &mut TestAppContext) {
    let source = "version: 1\nside_chat: { enabled: true }\n";
    let mut s = Settings::open_layer(cx, ConfigScope::Person, source, |form| {
        let above = parse_config("side_chat: {enabled: false}", Scope::Organization).unwrap();
        *form = layered_form(source, Scope::Person, &[], vec![above], None, |_| {}).unwrap();
    });
    s.ui.simulate_accessibility_activation();
    s.choose_section("settings-section-Side chat");
    let switch = "settings-switch-side_chat.enabled";
    let follow = "settings-follow-side_chat.enabled";
    assert!(!s.hears(switch).is_on);
    assert!(s
        .hears(switch)
        .description
        .contains("turned the side chat off"));
    assert!(!s.hears(follow).is_on);
    s.click(switch);
    assert_eq!(s.draft().source, source);
    s.click(follow);
    assert!(s.draft().values["side_chat"].is_null());
    assert_eq!(s.says(follow), None);
    assert!(!s.hears(switch).is_on);
    assert!(s
        .hears(switch)
        .description
        .contains("turned the side chat off"));
    s.click(switch);
    assert!(s.draft().values["side_chat"].is_null());
}

/// A local key can be removed even when the parent preview has not arrived.
/// Reached by: `crates/desktop/src/views/factory_views/settings/switch.rs`, `crates/render/src/settings_switch.rs`
#[gpui::test]
fn native_switch_can_clear_a_saved_value_before_preview(cx: &mut TestAppContext) {
    let source = "version: 1\nmetrics: {enabled: true}\n";
    let mut s = Settings::open(cx, source, |form| {
        *form = yunta_domain::settings::form(source, Scope::Project, &[], None).unwrap();
    });
    s.ui.simulate_accessibility_activation();
    assert!(s.hears(SWITCH).is_on);
    assert!(!s.hears(FOLLOW).is_on);
    s.click(FOLLOW);
    assert!(s.draft().values["metrics"].is_null());
    assert!(s.hears(FOLLOW).is_on);
}

/// A missing or malformed preview cannot manufacture a false override.
/// Reached by: `crates/desktop/src/views/factory_views/settings/switch.rs`
#[gpui::test]
fn native_unknown_boolean_cannot_be_pinned(cx: &mut TestAppContext) {
    let source = "version: 1\n";
    for effective in [None, Some("unknown".into())] {
        let mut s = Settings::open(cx, source, |form| {
            let field = form
                .fields
                .iter_mut()
                .find(|f| f.path == ["metrics", "enabled"])
                .unwrap();
            field.effective = effective;
            field.rules = None;
        });
        s.ui.simulate_accessibility_activation();
        assert_eq!(s.says(SWITCH), None);
        assert!(s.hears(FOLLOW).is_on);
        s.click(FOLLOW);
        assert_eq!(s.draft().source, source);
    }
}

/// The delivery control follows the effective choice, including a source without
/// an explicit key. Reset removes only an override, without adding a fourth option.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`, `crates/domain/src/settings.rs`
#[gpui::test]
fn native_shared_delivery_has_only_real_choices(cx: &mut TestAppContext) {
    let source = "version: 1\n";
    let mut s = Settings::open_layer(cx, ConfigScope::Shared, source, |form| {
        let above = parse_config("merge_queue: {mode: external}", Scope::Organization).unwrap();
        *form = layered_form(source, Scope::Shared, &[], vec![above], None, |_| {}).unwrap();
    });
    s.ui.simulate_accessibility_activation();
    s.choose_section("settings-section-Delivery");
    let external = "settings-set-merge_queue.mode-external";
    let manual = "settings-set-merge_queue.mode-manual_pr_merge";
    let reset = "settings-reset-merge_queue.mode";
    assert_eq!(
        s.heard()
            .iter()
            .filter(|it| it.id.contains("merge_queue.mode"))
            .count(),
        3
    );
    assert!(s.hears(external).is_on);
    assert_eq!(s.says(reset), None);
    assert_eq!(s.draft().source, source);
    s.click(manual);
    assert!(s.hears(manual).is_on);
    assert_eq!(s.draft().values["merge_queue"]["mode"], "manual_pr_merge");
    s.click(reset);
    assert!(s.draft().values["merge_queue"].is_null());
    assert!(s.hears(external).is_on);
    assert_eq!(s.says(reset), None);
}

/// Gateway access defaults to public even when its key is absent from the provider.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`, `crates/domain/src/config.rs`
#[gpui::test]
fn native_gateway_defaults_to_public_without_writing_it(cx: &mut TestAppContext) {
    let source = "version: 1\nproviders:\n  team:\n    cli: codex\n    gateway: {url: 'https://api.example.org'}\n";
    let mut s = Settings::open_layer(cx, ConfigScope::Person, source, |_| {});
    s.ui.simulate_accessibility_activation();
    s.choose_section("settings-section-Other");
    let public = "settings-set-providers.team.gateway.access-public";
    let private = "settings-set-providers.team.gateway.access-private";
    let reset = "settings-reset-providers.team.gateway.access";
    assert!(s.hears(public).is_on);
    assert_eq!(s.says(reset), None);
    assert_eq!(s.says("settings-reset-providers.team.gateway.url"), None);
    assert_eq!(s.draft().source, source);
    s.click(private);
    assert!(s.hears(private).is_on);
    s.click(reset);
    assert!(s.hears(public).is_on);
    assert_eq!(
        s.draft().values["providers"]["team"]["gateway"],
        json!({"url":"https://api.example.org"})
    );
    s.choose_section("settings-section-Providers");
    s.click("settings-edit-providers-team");
    assert_eq!(s.says("settings-reset-cli"), None);
    assert_eq!(s.says("settings-reset-loads"), None);
    s.click("settings-choice-loads-1");
    s.click("settings-apply");
    assert_eq!(s.draft().values["providers"]["team"]["loads"], "person");
    s.click("settings-edit-providers-team");
    s.click("settings-reset-loads");
    s.click("settings-apply");
    assert!(s.draft().values["providers"]["team"]["loads"].is_null());
}

/// The effective profile stays selected by its exact name in the shared layer.
/// Reached by: `crates/render/src/role_assignments.rs`, `crates/desktop/src/views/factory_views/settings.rs`
#[gpui::test]
fn native_side_chat_uses_known_profile_names(cx: &mut TestAppContext) {
    let source = "version: 1\n";
    let mut s = Settings::open_layer(cx, ConfigScope::Shared, source, |form| {
        let above = parse_config(
            "agent_profiles:\n  build: {provider: codex}\n  check: {provider: claude}\nside_chat: {agent_profile: build}\n",
            Scope::Organization,
        ).unwrap();
        *form = layered_form(source, Scope::Shared, &[], vec![above], None, |_| {}).unwrap();
    });
    s.ui.simulate_accessibility_activation();
    s.choose_section("settings-section-Side chat");
    let current = s.hears("settings-set-side_chat.agent_profile-build");
    assert!(current.is_on);
    assert!(current.label.ends_with("build"));
    let reset = "settings-reset-side_chat.agent_profile";
    assert_eq!(s.says(reset), None);
    s.click("settings-set-side_chat.agent_profile-check");
    assert_eq!(s.draft().values["side_chat"]["agent_profile"], "check");
    assert!(s.draft().values["agent_profiles"].is_null());
    s.click(reset);
    assert!(s.draft().values["side_chat"].is_null());
}

/// Command flags and the report format have their own defaults. The record
/// editor retains an omitted key until a person operates that control.
/// Reached by: `crates/desktop/src/views/factory_views/settings/controls.rs`, `crates/desktop/src/views/factory_views/settings/editor.rs`
#[gpui::test]
fn native_command_switches_preserve_unedited_flags(cx: &mut TestAppContext) {
    let source = "version: 1\ncommands:\n  check:\n    cmd: echo test\n    environment: ci\n";
    let mut s = Settings::open(cx, source, catalog);
    s.ui.simulate_accessibility_activation();
    s.choose_section("settings-section-Commands");
    s.click("settings-edit-commands-check");
    assert!(s.hears("settings-choice-environment-0").is_on);
    assert_eq!(s.says("settings-choice-environment-1"), None);
    assert_eq!(s.hears("settings-switch-repeatable").role, "Switch");
    assert!(!s.hears("settings-switch-repeatable").is_on);
    assert_eq!(s.says("settings-follow-repeatable"), None);
    assert_eq!(s.says("settings-reset-repeatable"), None);
    assert!(s.hears("settings-choice-report-0").is_on);
    assert_eq!(s.says("settings-reset-report"), None);
    s.click("settings-reset-environment");
    s.click("settings-switch-repeatable");
    s.click("settings-choice-report-1");
    assert_eq!(s.draft().source, source);
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["commands"]["check"],
        json!({"cmd":"echo test", "repeatable":true, "report":"junit_xml"})
    );
    s.click("settings-edit-commands-check");
    s.click("settings-reset-repeatable");
    s.click("settings-reset-report");
    s.click("settings-apply");
    assert_eq!(
        s.draft().values["commands"]["check"],
        json!({"cmd":"echo test"})
    );
}
