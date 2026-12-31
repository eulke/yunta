//! Keyboard contracts exercise a resolved draft independently of a live provider.

use super::*;
use crate::views::render_app_to_text;
use crate::{News, ScreenId, TuiTheme};
use yunta_protocol::methods::Role;

fn key(app: &mut TuiApp, code: KeyCode) -> Vec<Effect> {
    app.handle_key(KeyEvent::plain(code), false).effects
}

fn type_text(app: &mut TuiApp, text: &str) {
    for ch in text.chars() {
        assert!(key(app, KeyCode::Char(ch)).is_empty());
    }
}

fn find(app: &mut TuiApp, query: &str) {
    type_text(app, "/");
    type_text(app, query);
    key(app, KeyCode::Enter);
    assert!(!app.editing_settings, "{query}");
}

fn screen(app: &mut TuiApp) -> String {
    render_app_to_text(app, 60, 24, &TuiTheme::plain_unicode())
}

fn fixture() -> TuiApp {
    let mut app = crate::seeded_app();
    app.connected_role = Some(Role::Admin);
    app.screen = ScreenId::Settings;
    app.settings_scope = SettingsScope::Project;
    let source = "# layer\nversion: 1\nagent_profiles:\n  build:\n    provider: team\n    model: sonnet\n    effort: high\n    fallback: [stale, rescue]\ncommands:\n  lint: cargo check\nlimits:\n  visits: 3\n";
    app.apply_news(News::ConfigLoaded {
        scope: Some(SettingsScope::Project),
        source: source.into(),
        revision: Some("rev".into()),
        req_id: 0,
    });
    let mut preview = form(source, ConfigScope::Project, &[], None).unwrap();
    preview.catalog = Some(serde_json::from_value(json!({
        "providers":[{"id":"team","cli":"claude","efforts":["medium","high","adaptive"]},
                     {"id":"codex","cli":"codex","efforts":["low","high"]},
                     {"id":"custom","cli":null,"efforts":[]}],
        "agent_profiles":[{"name":"build","provider":"team","model":"sonnet","effort":"high","fallback":["stale","rescue"]},
                   {"name":"rescue","provider":"codex","model":"test-pin","effort":null,"fallback":[],
                    "icon":"owl","personality":"Read the failing test."},
                   {"name":"other","provider":"team","model":null,"effort":null,"fallback":[]}],
        "environments":["linux"],"commands":["lint"],"secrets":["CI_TOKEN"]
    })).unwrap());
    for f in &mut preview.fields {
        let rules = match f.path.join(".").as_str() {
            "defaults.loads" => json!({"blocked":{"person":"Project requires isolation."}}),
            "limits.visits" => json!({"min":0,"max":10,"zero":"No visits."}),
            "limits.disk" => json!({"quantity":"bytes"}),
            "limits.session_idle" => json!({"quantity":"duration"}),
            _ => continue,
        };
        f.rules = Some(serde_json::from_value(rules).unwrap());
    }
    app.apply_news(News::SettingsPreviewed {
        scope: SettingsScope::Project,
        generation: app.project_config.fields.generation,
        result: Ok(preview),
    });
    app
}

fn values(app: &TuiApp) -> &Value {
    &app.project_config.fields.form.as_ref().unwrap().values
}

fn resolve(app: &mut TuiApp, parent: &str) {
    let parent = yunta_domain::config::parse_config(parent, ConfigScope::Person).unwrap();
    let preview = yunta_domain::settings::layered_form(
        &app.project_config.source,
        ConfigScope::Project,
        &[],
        vec![parent],
        None,
        |_| {},
    )
    .unwrap();
    app.apply_news(News::SettingsPreviewed {
        scope: SettingsScope::Project,
        generation: app.project_config.fields.generation,
        result: Ok(preview),
    });
}

/// The picker shows each value once. Accepting the current choice keeps the parent in charge.
/// Reached by: `crates/domain/src/settings.rs`, `crates/tui/src/state/settings/controls.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_picker_keeps_the_inherited_choice_until_a_real_change() {
    let mut app = fixture();
    let parent = "version: 1\ndefaults: { ask: when_needed }\n";
    resolve(&mut app, parent);
    let source = app.project_config.source.clone();
    find(&mut app, "defaults.ask");
    key(&mut app, KeyCode::Enter);
    let menu = app
        .settings_menu(app.editing_field.as_ref().unwrap())
        .unwrap();
    let labels: Vec<_> = menu.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels, ["When needed", "Always"], "{}", screen(&mut app));
    let open = screen(&mut app);
    assert!(
        open.contains("▸ ● When needed") && open.contains("○ Always"),
        "{open}"
    );
    let picker = open.split_once("defaults.ask").unwrap().1;
    assert!(
        !picker.contains("Inherit") && !picker.contains("Use default"),
        "{open}"
    );
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    assert!(!app.project_config.dirty);
    assert_eq!(app.project_config.source, source);
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["defaults"]["ask"], "always");
    resolve(&mut app, parent);
    let shown = screen(&mut app);
    assert!(shown.contains("x Use default"), "{shown}");
    key(&mut app, KeyCode::Char('x'));
    assert!(values(&app).get("defaults").is_none());
}

/// A preview can arrive after the picker opens. A moving cursor does not change the mark.
/// Reached by: `crates/tui/src/state/settings/controls.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_picker_follows_a_late_preview_without_copying_it() {
    let mut app = fixture();
    find(&mut app, "defaults.ask");
    key(&mut app, KeyCode::Enter);
    resolve(&mut app, "version: 1\ndefaults: { ask: always }\n");
    let shown = screen(&mut app);
    assert!(shown.contains("▸ ● Always"), "{shown}");
    key(&mut app, KeyCode::Up);
    let shown = screen(&mut app);
    assert!(
        shown.contains("▸ ○ Blocked") && shown.contains("● Always"),
        "{shown}"
    );
    key(&mut app, KeyCode::Enter);
    assert!(app.editing_settings);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(!app.editing_settings && !app.project_config.dirty);
    assert!(values(&app).get("defaults").is_none());
}

/// Following a boolean disables the switch. Leaving the default pins its current state.
/// Reached by: `crates/domain/src/settings.rs`, `crates/tui/src/state/settings.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_switch_separates_the_default_from_on_and_off() {
    for (enabled, label) in [(true, "On"), (false, "Off")] {
        let mut app = fixture();
        let parent = format!("version: 1\nmetrics: {{ enabled: {enabled} }}\n");
        resolve(&mut app, &parent);
        find(&mut app, "metrics.enabled");
        let shown = screen(&mut app);
        let row = shown
            .lines()
            .find(|line| line.contains("Collect metrics"))
            .unwrap();
        assert!(
            row.contains(label) && row.contains("[x] Use default"),
            "{shown}"
        );
        for code in [KeyCode::Enter, KeyCode::Char(' ')] {
            assert!(key(&mut app, code).is_empty());
            assert!(!app.editing_settings && !app.project_config.dirty);
        }
        key(&mut app, KeyCode::Char('d'));
        assert_eq!(values(&app)["metrics"]["enabled"], enabled);
        resolve(&mut app, &parent);
        let shown = screen(&mut app);
        assert!(shown.contains("[ ] Use default"), "{shown}");
        key(&mut app, KeyCode::Char(' '));
        assert_eq!(values(&app)["metrics"]["enabled"], !enabled);
        resolve(&mut app, &parent);
        key(&mut app, KeyCode::Char('d'));
        assert!(values(&app).get("metrics").is_none());
    }
}

/// A stricter parent changes what runs without rewriting a project's saved request.
/// Reached by: `crates/domain/src/settings/controls.rs`, `crates/render/src/settings_switch.rs`, `crates/tui/src/state/settings.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_switch_shows_the_restriction_and_keeps_the_saved_request_until_reset() {
    let mut app = fixture();
    resolve(&mut app, "side_chat: { enabled: true }");
    find(&mut app, "side_chat.enabled");
    key(&mut app, KeyCode::Char('d'));
    assert_eq!(values(&app)["side_chat"]["enabled"], true);
    let off = "side_chat: { enabled: false }";
    resolve(&mut app, off);
    let shown = screen(&mut app);
    let row = shown
        .lines()
        .find(|s| s.contains("Answer questions"))
        .unwrap();
    assert!(
        row.contains("Off") && row.contains("[ ] Use default"),
        "{shown}"
    );
    assert!(
        shown.contains("Requested On") && !shown.contains("Space toggle"),
        "{shown}"
    );
    assert!(shown.contains("turned the side chat off"), "{shown}");
    for code in [KeyCode::Char(' '), KeyCode::Enter] {
        assert!(key(&mut app, code).is_empty());
        assert_eq!(values(&app)["side_chat"]["enabled"], true);
    }
    key(&mut app, KeyCode::Char('d'));
    assert!(values(&app).get("side_chat").is_none());
    resolve(&mut app, off);
    let shown = screen(&mut app);
    let row = shown
        .lines()
        .find(|s| s.contains("Answer questions"))
        .unwrap();
    assert!(
        row.contains("Off") && !row.contains("Use default"),
        "{shown}"
    );
    assert!(
        shown.contains("turned the side chat off") && !shown.contains("d pin value"),
        "{shown}"
    );
    assert!(key(&mut app, KeyCode::Char('d')).is_empty());
    assert!(values(&app).get("side_chat").is_none());
    resolve(&mut app, "side_chat: { enabled: true }");
    let shown = screen(&mut app);
    assert!(
        shown.lines().any(|line| line.contains("Answer questions")
            && line.contains("On")
            && line.contains("[x] Use default")),
        "{shown}"
    );
    assert!(
        !shown.contains("Requested On") && shown.contains("d pin value"),
        "{shown}"
    );
}

/// A missing or invalid boolean is never guessed, and pinning observes the same policy as editing.
/// Reached by: `crates/tui/src/state/settings.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_switch_checks_values_policy_and_access_before_writing() {
    let mut app = fixture();
    find(&mut app, "metrics.enabled");
    let check = |app: &mut TuiApp| {
        for code in [KeyCode::Char('d'), KeyCode::Char(' '), KeyCode::Enter] {
            assert!(key(app, code).is_empty());
            assert!(!app.editing_settings && !app.project_config.dirty);
        }
    };
    check(&mut app);
    let fields = &mut app.project_config.fields;
    let selected = &mut fields.form.as_mut().unwrap().fields[fields.cursor];
    selected.effective = Some("unknown".into());
    selected.rules = Some(serde_json::from_value(json!({"inherited": "true"})).unwrap());
    check(&mut app);
    let fields = &mut app.project_config.fields;
    let selected = &mut fields.form.as_mut().unwrap().fields[fields.cursor];
    selected.effective = Some("false".into());
    selected.rules = Some(
        serde_json::from_value(json!({
            "inherited":"true", "blocked":{"false":"A policy blocks this value."}
        }))
        .unwrap(),
    );
    check(&mut app);
    let shown = screen(&mut app);
    assert!(shown.contains("A policy blocks this value."), "{shown}");
    resolve(&mut app, "version: 1\n");
    app.apply_news(News::ConnectedRole(Some(Role::Approver)));
    check(&mut app);
}

/// A command flag has a built-in default but no parent to follow.
/// Reached by: `crates/domain/src/config.rs`, `crates/tui/src/state/settings.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_command_switch_has_no_checkbox_or_picker() {
    let mut app = fixture();
    find(&mut app, "commands.lint.repeatable");
    let shown = screen(&mut app);
    let row = shown
        .lines()
        .find(|line| line.contains("Repeatable"))
        .unwrap();
    assert!(
        row.contains("Off") && !row.contains("Use default"),
        "{shown}"
    );
    assert!(key(&mut app, KeyCode::Char('d')).is_empty());
    assert!(!app.project_config.dirty);
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["commands"]["lint"]["repeatable"], true);
    assert!(!app.editing_settings);
    key(&mut app, KeyCode::Char('x'));
    let lint = &values(&app)["commands"]["lint"];
    assert_eq!(lint["cmd"], "cargo check");
    assert!(lint.get("repeatable").is_none());
}

/// The provider CLI is required. Gateway access has a real default and no third option.
/// Reached by: `crates/domain/src/config.rs`, `crates/tui/src/state/settings.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_provider_resets_only_optional_choices() {
    let mut app = fixture();
    app.settings_scope = SettingsScope::Person;
    let source = "version: 1\nproviders:\n  team:\n    cli: claude\n    gateway: {url: 'https://gateway.example.com'}\n";
    app.apply_news(News::ConfigLoaded {
        scope: Some(SettingsScope::Person),
        source: source.into(),
        revision: Some("rev".into()),
        req_id: 0,
    });
    find(&mut app, "providers.team.cli");
    assert!(!screen(&mut app).contains("x Use default"));
    assert!(key(&mut app, KeyCode::Char('x')).is_empty());
    assert!(screen(&mut app).contains("requires a CLI"));
    find(&mut app, "providers.team.gateway.access");
    key(&mut app, KeyCode::Enter);
    let shown = screen(&mut app);
    assert!(
        shown.contains("▸ ● public") && shown.contains("○ private"),
        "{shown}"
    );
    key(&mut app, KeyCode::Enter);
    assert!(!app.person_config.dirty);
    assert_eq!(app.person_config.source, source);
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("x Use default"));
    key(&mut app, KeyCode::Char('x'));
    let values = &app.person_config.fields.form.as_ref().unwrap().values;
    assert!(values.pointer("/providers/team/gateway/access").is_none());
    assert_eq!(values["providers"]["team"]["cli"], "claude");
}

/// A search with no words jumps between sections. Typing still finds individual fields, and
/// neither action changes the layer, even with read-only access.
/// Reached by: `crates/render/src/settings_navigation.rs`, `crates/tui/src/state/settings/controls.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_search_visits_sections_and_fields() {
    let mut app = fixture();
    let source = app.project_config.source.clone();
    for role in [Role::Admin, Role::Approver] {
        app.apply_news(News::ConnectedRole(Some(role)));
        let before = screen(&mut app);
        assert!(before.contains("/ find or jump"), "{before}");
        assert!(
            before.lines().last().unwrap_or_default().contains("? keys"),
            "{before}"
        );
        type_text(&mut app, "/");
        let open = screen(&mut app);
        assert!(open.contains("Choose a section"), "{open}");
        assert!(
            open.contains("Commands") && open.contains("Environment"),
            "{open}"
        );
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        let seen = screen(&mut app);
        assert!(seen.contains("commands.lint"), "{seen}");
        type_text(&mut app, "/");
        key(&mut app, KeyCode::Esc);
        assert!(screen(&mut app).contains("commands.lint"));
        find(&mut app, "limits.visits");
        let seen = screen(&mut app);
        assert!(seen.contains("limits.visits"), "{seen}");
        assert!(!app.project_config.dirty);
        assert_eq!(app.project_config.source, source);
        assert_eq!(app.settings_scope, SettingsScope::Project);
    }
}

/// Editing identity keeps the model and fallback list, and sends only the checked layer on save.
/// Reached by: `crates/render/src/agent_profile_settings.rs`, `crates/tui/src/views/agent_profiles.rs`, `crates/tui/src/state.rs`
#[test]
fn agent_profile_identity_uses_the_settings_draft() {
    let mut app = fixture();
    find(&mut app, "agent_profiles.build");
    let before = screen(&mut app);
    assert!(before.contains("f identity"), "{before}");
    assert!(
        before.contains("Tab scope") && before.contains("? keys"),
        "{before}"
    );
    type_text(&mut app, "f");
    let open = render_app_to_text(&mut app, 60, 24, &TuiTheme::plain_ascii());
    assert!(open.contains("Edit identity for build"), "{open}");
    assert!(
        open.contains("[Default]") && open.contains("Personality"),
        "{open}"
    );
    assert!(open.contains("Keep secrets out."), "{open}");
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Tab);
    app.handle_paste("Check  every test.\r\nKeep $MODEL literal.");
    key(&mut app, KeyCode::Enter);
    let closed = screen(&mut app);
    assert!(closed.contains("[Helmet] build"), "{closed}");
    assert!(!closed.contains("Check  every test."), "{closed}");
    assert_eq!(
        values(&app)["agent_profiles"]["build"],
        json!({
            "provider": "team", "model": "sonnet", "effort": "high",
            "fallback": ["stale", "rescue"], "icon": "helmet",
            "personality": "Check  every test.\nKeep $MODEL literal."
        })
    );
    let source = app.project_config.source.clone();
    type_text(&mut app, "f");
    assert!(screen(&mut app).contains("Keep $MODEL literal."));
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.project_config.source, source);
    let effects = key(&mut app, KeyCode::Char('w'));
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::CheckConfig { scope: SettingsScope::Project, source: sent, expected_revision }
            if sent == &source && expected_revision.as_deref() == Some("rev")
    )));
}

/// A named fallback keeps its own identity. Only an edit copies it into the selected layer.
/// Reached by: `crates/render/src/agent_profile_settings.rs`, `crates/tui/src/views/agent_profiles.rs`
#[test]
fn inherited_agent_profile_identity_stays_private_until_edited() {
    let mut app = fixture();
    find(&mut app, "agent_profiles.build");
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Enter);
    let fallbacks = screen(&mut app);
    assert!(fallbacks.contains("[Owl] rescue"), "{fallbacks}");
    assert!(!fallbacks.contains("Read the failing test."), "{fallbacks}");
    key(&mut app, KeyCode::Esc);
    type_text(&mut app, "/failing test");
    let search = screen(&mut app);
    assert!(search.contains("No matches."), "{search}");
    key(&mut app, KeyCode::Esc);
    type_text(&mut app, "/owl");
    let search = screen(&mut app);
    assert!(search.contains("[Owl] rescue"), "{search}");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "f");
    let editor = screen(&mut app);
    assert!(editor.contains("Read the failing test."), "{editor}");
    key(&mut app, KeyCode::Enter);
    assert!(!app.project_config.dirty);
    type_text(&mut app, "f");
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        values(&app)["agent_profiles"]["rescue"],
        json!({"provider":"codex","model":"test-pin","icon":"fox","personality":"Read the failing test."})
    );
    type_text(&mut app, "f");
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::Tab);
    app.handle_key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        false,
    );
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        values(&app)["agent_profiles"]["rescue"],
        json!({"provider":"codex","model":"test-pin"})
    );
}

/// Losing access closes an open personality, including the unsaved text.
/// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/agent_profiles.rs`
#[test]
fn agent_profile_identity_closes_as_soon_as_edit_access_ends() {
    let mut app = fixture();
    find(&mut app, "agent_profiles.rescue");
    type_text(&mut app, "f");
    let before = screen(&mut app);
    assert!(before.contains("Read the failing test."), "{before}");
    app.apply_news(News::ConnectedRole(Some(Role::Approver)));
    let after = screen(&mut app);
    assert!(!after.contains("Read the failing test."), "{after}");
    assert!(app.settings_edit_line.is_empty());
    key(&mut app, KeyCode::Char('f'));
    assert!(!screen(&mut app).contains("Edit identity"));
    assert!(!app.project_config.dirty);
}

/// A refused paste or an overlong personality leaves the editor open and the draft intact.
/// Reached by: `crates/domain/src/config/agent_profile.rs`, `crates/tui/src/intent.rs`, `crates/tui/src/views/agent_profiles.rs`
#[test]
fn agent_profile_identity_recovers_from_bad_input() {
    let mut app = fixture();
    find(&mut app, "agent_profiles.build");
    type_text(&mut app, "f");
    key(&mut app, KeyCode::Tab);
    app.handle_paste("unsafe\x1b[2J");
    assert!(screen(&mut app).contains("unsafe terminal controls"));
    app.handle_paste(&"é".repeat(yunta_domain::config::AgentProfilePersonality::MAX_CHARS + 1));
    assert!(!screen(&mut app).contains("unsafe terminal controls"));
    key(&mut app, KeyCode::Enter);
    let refused = screen(&mut app);
    // At 60 columns a border can separate the count from its unit.
    let words: Vec<_> = refused.split('│').flat_map(str::split_whitespace).collect();
    assert!(words.join(" ").contains("2000 characters"), "{refused}");
    assert!(!app.project_config.dirty);
    key(&mut app, KeyCode::Backspace);
    key(&mut app, KeyCode::Enter);
    let text = values(&app)["agent_profiles"]["build"]["personality"]
        .as_str()
        .unwrap();
    assert_eq!(text.chars().count(), 2000);
}

#[test]
fn settings_policy_and_invalid_limits_keep_the_original_override() {
    let mut app = fixture();
    find(&mut app, "session settings");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Enter);
    assert!(app.editing_settings);
    assert!(screen(&mut app).contains("Project requires isolation."));
    key(&mut app, KeyCode::Esc);
    find(&mut app, "step visits");
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("No visits."));
    key(&mut app, KeyCode::Backspace);
    for bad in ["-", "1e3", "11", ""] {
        type_text(&mut app, bad);
        key(&mut app, KeyCode::Enter);
        assert!(app.editing_settings);
        assert_eq!(values(&app)["limits"]["visits"], 3);
        for _ in bad.chars() {
            key(&mut app, KeyCode::Backspace);
        }
    }
    assert!(!app.project_config.dirty);
}

#[test]
fn settings_command_paste_keeps_line_breaks_and_whitespace() {
    let mut app = fixture();
    type_text(&mut app, "ctest");
    key(&mut app, KeyCode::Enter);
    app.handle_paste("echo  one\n\n\techo two\n");
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        values(&app)["commands"]["test"]["cmd"],
        "echo  one\n\n\techo two\n"
    );
}

#[test]
fn settings_quantity_units_keep_the_whole_value() {
    for (path, amount, tabs, expected) in [
        ("disk", "16", 3, json!("16MiB")),
        ("disk", "16777216", 0, json!(16777216)),
        ("session_idle", "10", 2, json!("10m")),
        ("session_idle", "1h 30m", 0, json!("1h 30m")),
    ] {
        let mut app = fixture();
        find(&mut app, &format!("limits.{path}"));
        key(&mut app, KeyCode::Enter);
        type_text(&mut app, amount);
        for _ in 0..tabs {
            key(&mut app, KeyCode::Tab);
        }
        key(&mut app, KeyCode::Enter);
        let rendered = screen(&mut app);
        assert_eq!(values(&app)["limits"][path], expected, "{rendered}");
    }
}

#[test]
fn settings_manual_secret_names_and_environment_discovery_preserve_command_shorthand() {
    for key_name in ["secrets", "environment"] {
        let mut app = fixture();
        find(&mut app, &format!("commands.lint.{key_name}"));
        key(&mut app, KeyCode::Enter);
        if key_name == "secrets" {
            type_text(&mut app, "+");
            assert!(screen(&mut app).contains("CI_TOKEN"));
            type_text(&mut app, "bad name");
            key(&mut app, KeyCode::Enter);
            assert!(app.editing_settings && !app.project_config.dirty);
            key(&mut app, KeyCode::Esc);
            type_text(&mut app, "+MY_SECRET");
            key(&mut app, KeyCode::Enter);
        } else {
            assert!(screen(&mut app).contains("linux"));
            type_text(&mut app, "lin");
        }
        key(&mut app, KeyCode::Enter);
        let lint = &values(&app)["commands"]["lint"];
        assert_eq!(lint["cmd"], "cargo check");
        assert_eq!(
            lint[key_name],
            if key_name == "secrets" {
                json!(["MY_SECRET"])
            } else {
                json!("linux")
            }
        );
    }
}

#[test]
fn settings_empty_list_and_blocked_dotted_entry_do_not_create_overrides() {
    let mut app = fixture();
    find(&mut app, "commands.lint.secrets");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Enter);
    assert!(!app.project_config.dirty);
    type_text(&mut app, "adefaults.loads");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, r#""person""#);
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("Project requires isolation."));
    assert!(!app.project_config.dirty);
}

/// The form describes both controls. The written layer keeps the integer
/// and the array of command names even though picker labels are strings.
/// Reached by: `crates/domain/src/settings.rs`, `crates/tui/src/settings.rs`
#[test]
fn settings_adoption_and_guard_selections_write_typed_values() {
    let mut app = fixture();
    let form = app.project_config.fields.form.as_mut().unwrap();
    if !form.fields.iter().any(|f| f.path == ["adoption", "level"]) {
        let mut level = field(
            vec!["adoption".into(), "level".into()],
            "General",
            "Adoption",
            "number",
        );
        level.options = (0..=3).map(|level| level.to_string()).collect();
        form.fields.push(level);
    }
    find(&mut app, "adoption.level");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "2");
    key(&mut app, KeyCode::Enter);
    let rendered = screen(&mut app);
    assert_eq!(values(&app)["adoption"]["level"], 2, "{rendered}");

    let mut app = fixture();
    let form = app.project_config.fields.form.as_mut().unwrap();
    if !form.fields.iter().any(|f| f.path == ["guards"]) {
        form.fields
            .push(field(vec!["guards".into()], "General", "Guards", "list"));
    }
    find(&mut app, "guards");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "+");
    assert!(screen(&mut app).contains("lint"));
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Enter);
    let rendered = screen(&mut app);
    assert_eq!(values(&app)["guards"], json!(["lint"]), "{rendered}");
}

#[test]
fn a_person_prices_a_model_by_its_input_and_its_output() {
    let mut app = fixture();
    key(&mut app, KeyCode::Char('p'));
    assert!(!app.editing_settings, "a project sets no price");
    let said = app.project_config.fields.error.clone();
    assert!(said.is_some_and(|said| said.contains("your own settings")));

    app.settings_scope = SettingsScope::Person;
    app.apply_news(News::ConfigLoaded {
        scope: Some(SettingsScope::Person),
        source: "version: 1\n".into(),
        revision: Some("rev".into()),
        req_id: 0,
    });
    let own = |app: &TuiApp| app.person_config.fields.form.clone().map(|it| it.values);
    let price = |app: &TuiApp| own(app).map(|it| it["prices"]["models"]["org/coder"].clone());
    key(&mut app, KeyCode::Char('p'));
    type_text(&mut app, "org/coder");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "$2");
    key(&mut app, KeyCode::Enter);
    let said = app.person_config.fields.error.clone();
    assert!(said.is_some_and(|said| said.contains("such as $2 $10")));
    type_text(&mut app, " 10.50");
    key(&mut app, KeyCode::Enter);
    assert!(!app.editing_settings, "{}", screen(&mut app));
    let written = price(&app).expect("the settings are read");
    assert_eq!(
        written,
        serde_json::json!({"input": "$2", "output": "$10.50"})
    );

    // Without one of the two there is no price, so removing one removes it whole.
    find(&mut app, "org/coder.input");
    key(&mut app, KeyCode::Char('x'));
    assert!(screen(&mut app).contains("Remove prices.models.org/coder?"));
    key(&mut app, KeyCode::Enter);
    assert_eq!(price(&app), Some(Value::Null));
}

/// The role editor can override a personal choice and return to it without copying its profile.
/// Reached by: `crates/render/src/role_assignments.rs`, `crates/tui/src/settings.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn workflow_roles_edit_only_the_assignment_in_this_layer() {
    let mut app = fixture();
    let profiles = values(&app)["agent_profiles"].clone();
    let fields = &mut app.project_config.fields;
    let catalog = fields.form.as_mut().unwrap().catalog.as_mut().unwrap();
    catalog.assignments = serde_json::from_value(json!({
        "reader": {"agent_profile":"rescue", "source":"person"}
    }))
    .unwrap();
    fields.place_agent_profiles();
    find(&mut app, "assignments.reader");
    let inherited = screen(&mut app);
    assert!(inherited.contains("rescue"), "{inherited}");
    key(&mut app, KeyCode::Char('x'));
    assert!(!app.project_config.dirty);
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "other");
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["assignments"]["reader"], "other");
    key(&mut app, KeyCode::Char('x'));
    assert!(values(&app)["assignments"]["reader"].is_null());
    find(&mut app, "assign role");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "writer");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "rescue");
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["assignments"]["writer"], "rescue");
    assert_eq!(values(&app)["agent_profiles"], profiles);
}

#[test]
fn a_bad_role_name_keeps_the_draft_intact() {
    let mut app = fixture();
    find(&mut app, "assign role");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "bad role");
    key(&mut app, KeyCode::Enter);
    assert!(app.editing_settings);
    assert!(!app.project_config.dirty);
    assert!(screen(&mut app).contains("Enter a workflow role"));
}
