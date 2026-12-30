//! Agent profile identities as a person edits them with the keyboard and pointer.
//!
//! Reached by: `crates/render/src/agent_profile_settings.rs`, `crates/domain/src/config/agent_profile.rs`

use super::*;
use yunta_domain::config::{parse_config, AgentProfilePersonality, ConfigScope as Scope};
use yunta_domain::settings::layered_form;

const SOURCE: &str = "\
version: 1
agent_profiles:
  builder:
    provider: claude
    model: opus
    effort: high
    fallback: [reviewer]
    icon: cat
    personality: Check the facts.
  reviewer:
    provider: claude
    model: opus
";
const BUILDER: &str = "agent-profile-identity-builder";
const REVIEWER: &str = "agent-profile-identity-reviewer";
const INPUT: &str = "agent-profile-personality";

fn open(cx: &mut TestAppContext) -> Settings {
    let mut s = Settings::open(cx, SOURCE, |form| {
        let inherited =
            "agent_profiles:\n  auditor: {provider: codex, icon: fox, personality: Check the costs.}\n";
        let above = parse_config(inherited, Scope::Person).unwrap();
        *form = layered_form(SOURCE, Scope::Project, &[], vec![above], None, |_| {}).unwrap();
    });
    s.store.update(&mut s.ui, |store, _| {
        let editor = store.config_editors.get_mut(&ConfigScope::Project).unwrap();
        editor.saved_source = SOURCE.into();
    });
    s.ui.simulate_accessibility_activation();
    s.choose_section("settings-section-Agent profiles");
    s
}

fn saved(s: &Settings) -> Value {
    s.store.read_with(&s.ui, |store, _| {
        let scope = store.active_settings_scope;
        let source = &store.config_editors[&scope].saved_source;
        scope.form(source, &[]).unwrap().values["agent_profiles"].clone()
    })
}

/// Save takes the open editor. Two agent profiles on the same model keep separate identities.
/// Reached by: `crates/desktop/src/views/factory_views/settings/agent_profiles/identity.rs`,
/// `crates/desktop/src/views/factory_views/settings.rs`, `crates/desktop/src/views/text_input.rs`
#[gpui::test]
fn the_open_identity_saves_multiline_text_and_clears_each_field(cx: &mut TestAppContext) {
    let mut s = open(cx);
    assert_eq!(s.hears(BUILDER).label, "Edit identity for builder");
    assert_eq!(s.hears(BUILDER).expanded, Some(false));
    s.click(BUILDER);
    assert_eq!(s.hears(BUILDER).expanded, Some(true));
    assert_eq!(s.hears("agent-profile-icons").role, "RadioGroup");
    assert_eq!(s.picked(), ["agent-profile-icon-cat"]);
    assert_eq!(s.focused().label, "Cat");
    s.keys("right");
    assert_eq!(s.picked(), ["agent-profile-icon-owl"]);
    s.keys("tab");
    let field = s.focused();
    assert_eq!(field.role, "MultilineTextInput");
    assert_eq!(field.label, "Personality");
    assert_eq!(field.value, "Check the facts.");
    assert!(field.description.contains("Keep secrets out."));
    s.keys("end enter enter");
    s.ui.simulate_input("  Cite each source.");
    s.click("settings-save-btn");
    let mut expected = json!({
        "provider": "claude", "model": "opus", "effort": "high", "fallback": ["reviewer"],
        "icon": "owl", "personality": "Check the facts.\n\n  Cite each source."
    });
    assert_eq!(saved(&s)["builder"], expected);
    assert_eq!(
        saved(&s)["reviewer"],
        json!({"provider":"claude", "model":"opus"})
    );
    s.click(BUILDER);
    s.keys("home");
    assert_eq!(s.picked(), ["agent-profile-icon-default"]);
    s.click("settings-save-btn");
    expected.as_object_mut().unwrap().remove("icon");
    assert_eq!(saved(&s)["builder"], expected);
    s.click(BUILDER);
    s.click(INPUT);
    s.keys(if cfg!(target_os = "macos") {
        "cmd-a backspace"
    } else {
        "ctrl-a backspace"
    });
    s.ui.simulate_input("   ");
    s.click("settings-save-btn");
    expected.as_object_mut().unwrap().remove("personality");
    assert_eq!(saved(&s)["builder"], expected);
}

/// Escape drops just the open changes. Switching rows and resizing keep what the person writes.
/// Reached by: `crates/desktop/src/actions.rs`, `crates/desktop/src/views/factory_views/settings/agent_profiles.rs`
#[gpui::test]
fn a_local_identity_survives_reflow_and_cancel_leaves_the_other_agent_profile_alone(
    cx: &mut TestAppContext,
) {
    let mut s = open(cx);
    s.click(REVIEWER);
    assert_eq!(s.picked(), ["agent-profile-icon-default"]);
    s.click("agent-profile-icon-sprout");
    s.enter(INPUT, "Explain the tradeoffs.");
    s.ui.simulate_resize(gpui::size(px(480.), px(1000.)));
    s.ui.run_until_parked();
    assert_eq!(s.focused().value, "Explain the tradeoffs.");
    s.click(BUILDER);
    s.enter(INPUT, "Local edit");
    s.keys("escape");
    assert_eq!(s.focused().id, BUILDER);
    assert!(s.ui.debug_bounds(INPUT).is_none());
    s.keys("enter");
    assert_eq!(s.focused().id, "agent-profile-icon-cat");
    s.keys("escape");
    s.click("settings-save-btn");
    let agent_profiles = saved(&s);
    assert_eq!(agent_profiles["builder"]["personality"], "Check the facts.");
    assert_eq!(agent_profiles["reviewer"]["icon"], "sprout");
    assert_eq!(
        agent_profiles["reviewer"]["personality"],
        "Explain the tradeoffs."
    );
}

/// A cancelled edit does not materialize a parent agent profile. A change brings the whole agent profile here.
#[gpui::test]
fn inherited_identity_can_be_cancelled_and_then_overridden(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.click("agent-profile-identity-auditor");
    assert_eq!(s.picked(), ["agent-profile-icon-fox"]);
    s.click("agent-profile-icon-wizard");
    s.click("agent-profile-identity-cancel");
    assert_eq!(s.draft().source, SOURCE);
    s.click("agent-profile-identity-auditor");
    s.click("agent-profile-icon-robot");
    s.click("agent-profile-identity-done");
    assert_eq!(
        s.draft().values["agent_profiles"]["auditor"],
        json!({
            "provider": "codex", "icon":"robot", "personality":"Check the costs."
        })
    );
    assert!(saved(&s).get("auditor").is_none());
}

/// Text that cannot be saved stays editable with the reason. The next valid edit saves normally.
/// Reached by: `crates/domain/src/config/agent_profile.rs`, `crates/desktop/src/views/text_input.rs`
#[gpui::test]
fn a_refused_identity_keeps_the_input_until_it_is_fixed(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.click(REVIEWER);
    let too_long = "é".repeat(AgentProfilePersonality::MAX_CHARS + 1);
    s.click(INPUT);
    s.ui.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(too_long.clone())));
    s.keys(if cfg!(target_os = "macos") {
        "cmd-v"
    } else {
        "ctrl-v"
    });
    let field = s.focused();
    assert_eq!(field.value, too_long);
    assert!(field
        .description
        .contains(&AgentProfilePersonality::MAX_CHARS.to_string()));
    s.click("settings-save-btn");
    assert!(saved(&s)["reviewer"].get("personality").is_none());
    assert!(s.ui.debug_bounds(INPUT).is_some());
    s.click(INPUT);
    s.keys("end backspace");
    s.click("settings-save-btn");
    assert_eq!(
        saved(&s)["reviewer"]["personality"],
        "é".repeat(AgentProfilePersonality::MAX_CHARS)
    );
}

/// The identity belongs to the unfinished row until Save. Cancelling the row forgets it too.
/// Reached by: `crates/desktop/src/views/factory_views/settings/agent_profiles.rs`, `crates/render/src/agent_profile_settings.rs`
#[gpui::test]
fn a_new_agent_profile_keeps_its_own_identity_through_name_and_model_choices(
    cx: &mut TestAppContext,
) {
    let mut s = open(cx);
    s.click("settings-add-agent-profiles");
    s.click("new-agent-profile-identity");
    assert_eq!(
        s.hears("new-agent-profile-identity").label,
        "Edit identity for new agent profile"
    );
    assert_eq!(s.hears("new-agent-profile-cancel").label, "Cancel profile");
    s.click("agent-profile-icon-cat");
    s.enter(INPUT, "Discard me.");
    s.click("new-agent-profile-cancel");
    assert_eq!(s.focused().id, "settings-add-agent-profiles");
    assert_eq!(s.draft().source, SOURCE);
    s.click("settings-add-agent-profiles");
    s.click("new-agent-profile-identity");
    assert_eq!(s.picked(), ["agent-profile-icon-default"]);
    s.keys("end space tab");
    assert!(s.focused().value.is_empty());
    s.ui.simulate_input("Summarize the evidence.");
    s.click("agent-profile-identity-done");
    assert_eq!(s.draft().source, SOURCE);
    s.click("new-agent-profile-identity");
    assert_eq!(s.picked(), ["agent-profile-icon-astronaut"]);
    s.enter("new-agent-profile-name", "researcher");
    s.keys("enter");
    s.click("model-codex-0");
    s.keys("escape");
    assert_eq!(s.focused().id, "new-agent-profile-model");
    s.click("settings-save-btn");
    let agent_profiles = saved(&s);
    assert_eq!(agent_profiles["researcher"]["provider"], "codex");
    assert_eq!(agent_profiles["researcher"]["icon"], "astronaut");
    assert_eq!(
        agent_profiles["researcher"]["personality"],
        "Summarize the evidence."
    );
    assert!(s.ui.debug_bounds("new-agent-profile-name").is_none());
    assert!(s
        .ui
        .debug_bounds("agent-profile-identity-researcher")
        .is_some());
}

/// Search finds the agent profile controls without also showing raw instructions under Other.
/// Reached by: `crates/desktop/src/views/factory_views/settings.rs`
#[gpui::test]
fn agent_profile_identity_has_one_home_in_settings(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.choose_section("settings-section-Other");
    s.enter("settings-search", "Agent profiles");
    assert!(s.ui.debug_bounds(BUILDER).is_some());
    for key in ["icon", "personality"] {
        s.enter("settings-search", key);
        assert!(s.ui.debug_bounds(BUILDER).is_some());
        assert!(s
            .says(&format!("settings-edit-agent_profiles.builder.{key}"))
            .is_none());
    }
    s.enter("settings-search", "Check the facts.");
    assert!(s.ui.debug_bounds(BUILDER).is_none());
}

/// A layer has its own editor even when another layer has an agent profile with the same name.
#[gpui::test]
fn a_pending_identity_belongs_to_its_layer_and_reaches_advanced_yaml(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.store.update(&mut s.ui, |store, cx| {
        store.edit_config_draft(
            ConfigScope::Person,
            "agent_profiles:\n  builder: {provider: codex}\n".into(),
        );
        cx.notify();
    });
    s.click(BUILDER);
    s.enter(INPUT, "Project guidance.");
    s.click("settings-scope-person");
    assert_eq!(s.hears(BUILDER).expanded, Some(false));
    s.click(BUILDER);
    s.keys("tab");
    assert_eq!(s.focused().value, "");
    s.ui.simulate_input("Personal guidance.");
    s.click("settings-scope-project");
    assert_eq!(s.hears(BUILDER).expanded, Some(true));
    s.click("settings-mode");
    assert_eq!(
        s.draft().values["agent_profiles"]["builder"]["personality"],
        "Project guidance."
    );
    s.click("settings-mode");
    s.click("settings-scope-person");
    s.click("settings-save-btn");
    assert_eq!(saved(&s)["builder"]["personality"], "Personal guidance.");
}

/// The icon picker and the writing stay inside the row at every width.
#[gpui::test]
fn an_agent_profile_can_be_edited_in_a_narrow_pane(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.click(BUILDER);
    for width in [1190., 728., 680., 600., 480., 360.] {
        s.ui.simulate_resize(gpui::size(px(width), px(1150.)));
        s.ui.update(|window, _| window.refresh());
        s.ui.run_until_parked();
        let mut bounds = |id: &'static str| s.ui.debug_bounds(id).expect(id);
        let field = bounds(INPUT);
        let first = bounds("agent-profile-icon-default");
        let last = bounds("agent-profile-icon-astronaut");
        let done = bounds("agent-profile-identity-done");
        let next = bounds(REVIEWER);
        for here in [first, last, field, done] {
            assert!(
                here.left() >= px(0.) && here.right() <= px(width),
                "{here:?} at {width}"
            );
        }
        assert!(first.bottom() <= field.top() && last.bottom() <= field.top());
        assert!(field.bottom() <= done.top() && done.bottom() <= next.top());
    }
}

/// Review and Save show the same guidance even when the person skips Done.
/// Reached by: `crates/desktop/src/views/factory_views.rs`
#[gpui::test]
fn review_changes_includes_the_open_identity(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.click(REVIEWER);
    s.enter(INPUT, "Mention a counterexample.");
    s.click("settings-diff-toggle");
    assert_eq!(s.hears("settings-diff-toggle").label, "Back to draft");
    assert_eq!(
        s.draft().values["agent_profiles"]["reviewer"]["personality"],
        "Mention a counterexample."
    );
    assert!(saved(&s)["reviewer"].get("personality").is_none());
    s.click("settings-save-btn");
    assert_eq!(
        saved(&s)["reviewer"]["personality"],
        "Mention a counterexample."
    );
}

/// The agent profile and its icon stay together across the two lists, without the instructions.
/// Reached by: `crates/desktop/src/views/picker.rs`
#[gpui::test]
fn a_named_fallback_shows_its_own_identity(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.click("agent-profile-fallback-builder");
    let auditor = s.hears("fallback-add-auditor");
    assert!(auditor.label.starts_with("auditor"));
    assert_eq!(auditor.description, "Fox icon");
    s.click("fallback-add-auditor");
    let second = s.hears("fallback-1");
    assert_eq!(second.label, auditor.label);
    assert_eq!(second.description, auditor.description);
    assert!(s.heard().iter().all(|node| {
        !node.label.contains("Check the costs.") && !node.description.contains("Check the costs.")
    }));
    s.keys("escape");
    assert_eq!(s.focused().id, "agent-profile-fallback-builder");
    assert_eq!(
        s.draft().values["agent_profiles"]["builder"]["fallback"],
        json!(["reviewer", "auditor"])
    );
}

/// A read-only layer still shows the agent profile and its model without offering edits.
#[gpui::test]
fn a_read_only_layer_has_no_identity_buttons(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.store.update(&mut s.ui, |store, cx| {
        let editor = store.config_editors.get_mut(&ConfigScope::Project).unwrap();
        editor.read_only = true;
        cx.notify();
    });
    assert!(s
        .hears("agent-profile-model-builder")
        .label
        .contains("builder"));
    assert!(s.says(BUILDER).is_none());
    assert!(s.says("agent-profile-identity-auditor").is_none());
    assert!(s.says("settings-add-agent-profiles").is_none());
}

/// Opening an editor near the bottom scrolls just enough to use its controls.
/// Reached by: `crates/desktop/src/views/ways.rs`
#[gpui::test]
fn a_short_window_makes_room_for_the_identity(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.ui.simulate_resize(gpui::size(px(728.), px(540.)));
    s.ui.run_until_parked();
    s.click(BUILDER);
    s.ui.update(|window, _| window.refresh());
    s.ui.run_until_parked();
    let page = s.ui.debug_bounds("settings-body").unwrap();
    for id in [
        "agent-profile-icon-cat",
        INPUT,
        "agent-profile-identity-done",
    ] {
        let here = s.ui.debug_bounds(id).expect(id);
        assert!(
            page.top() <= here.top() && here.bottom() <= page.bottom(),
            "{id} at {here:?} in {page:?}"
        );
    }
    s.keys("tab tab tab enter");
    assert_eq!(s.focused().id, BUILDER);
}

/// Each field keeps its own changes when another pane edits the shared draft.
#[gpui::test]
fn the_untouched_field_follows_a_refreshed_draft(cx: &mut TestAppContext) {
    let mut s = open(cx);
    s.click(REVIEWER);
    s.enter(INPUT, "Check totals.");
    let change = SOURCE.replace("  reviewer:\n", "  reviewer:\n    icon: wizard\n");
    s.store.update(&mut s.ui, |store, cx| {
        store.edit_config_draft(ConfigScope::Project, change);
        cx.notify();
    });
    s.ui.run_until_parked();
    assert_eq!(s.picked(), ["agent-profile-icon-wizard"]);
    s.click("agent-profile-identity-done");
    assert_eq!(
        s.draft().values["agent_profiles"]["reviewer"]["icon"],
        "wizard"
    );
    assert_eq!(
        s.draft().values["agent_profiles"]["reviewer"]["personality"],
        "Check totals."
    );
    s.click(BUILDER);
    s.click("agent-profile-icon-sprout");
    s.choose_section("settings-section-General");
    let change = s
        .draft()
        .source
        .replace("Check the facts.", "Trace the source.");
    s.store.update(&mut s.ui, |store, cx| {
        store.edit_config_draft(ConfigScope::Project, change);
        cx.notify();
    });
    s.ui.run_until_parked();
    s.click("settings-save-btn");
    assert_eq!(saved(&s)["builder"]["icon"], "sprout");
    assert_eq!(saved(&s)["builder"]["personality"], "Trace the source.");
}
