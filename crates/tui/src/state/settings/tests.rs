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
    let source = "# layer\nversion: 1\nrunners:\n  build:\n    provider: team\n    model: sonnet\n    effort: high\n    fallback: [stale, rescue]\ncommands:\n  lint: cargo check\nlimits:\n  visits: 3\n";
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
        "runners":[{"name":"build","provider":"team","model":"sonnet","effort":"high","fallback":["stale","rescue"]},
                   {"name":"rescue","provider":"codex","model":"test-pin","effort":null,"fallback":[]},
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

/// Removed names stay visible and move with the selected row. No intermediate write occurs.
/// Reached by: `crates/tui/src/state.rs`, `crates/tui/src/views/settings.rs`
#[test]
fn settings_fallback_search_reorders_preserves_and_cancels() {
    let mut app = fixture();
    find(&mut app, "fallback");
    key(&mut app, KeyCode::Enter);
    let text = screen(&mut app);
    assert!(
        text.contains("stale") && text.contains("Unresolved") && text.contains("test-pin"),
        "{text}"
    );
    key(&mut app, KeyCode::Right);
    type_text(&mut app, "+oth");
    key(&mut app, KeyCode::Enter);
    assert!(!app.project_config.dirty);
    key(&mut app, KeyCode::Left);
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        values(&app)["runners"]["build"]["fallback"],
        json!(["rescue", "other", "stale"])
    );
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "x");
    key(&mut app, KeyCode::Esc);
    assert_eq!(
        values(&app)["runners"]["build"]["fallback"],
        json!(["rescue", "other", "stale"])
    );
}

#[test]
fn settings_effort_uses_cli_and_model_keeps_custom_ids() {
    let mut app = fixture();
    find(&mut app, "reasoning effort");
    key(&mut app, KeyCode::Enter);
    let text = screen(&mut app);
    assert!(
        text.contains("adaptive") && !text.contains("ultra"),
        "{text}"
    );
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["runners"]["build"]["effort"], "adaptive");
    find(&mut app, "sonnet");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "manual-model");
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["runners"]["build"]["model"], "manual-model");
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
fn settings_provider_review_is_atomic_and_keeps_other_runner_keys() {
    let mut app = fixture();
    find(&mut app, "runners.build.provider");
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "codex");
    key(&mut app, KeyCode::Enter);
    let review = screen(&mut app);
    assert!(
        review.contains("sonnet") && review.contains("reset both"),
        "{review}"
    );
    key(&mut app, KeyCode::Esc);
    assert!(!app.project_config.dirty);
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "codex");
    key(&mut app, KeyCode::Enter);
    let effects = key(&mut app, KeyCode::Char('x'));
    assert!(
        matches!(effects.as_slice(), [Effect::PreviewSettings { .. }]),
        "{effects:?}"
    );
    assert_eq!(
        values(&app)["runners"]["build"],
        json!({"provider":"codex","fallback":["stale","rescue"]})
    );
    assert!(app.project_config.source.contains("# layer"));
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
fn settings_exact_provider_id_wins_over_runner_detail_and_duplicates_stay_out() {
    let mut app = fixture();
    find(&mut app, "fallback");
    key(&mut app, KeyCode::Enter);
    for invalid in ["build", "rescue"] {
        type_text(&mut app, "+");
        type_text(&mut app, invalid);
        key(&mut app, KeyCode::Enter);
        assert!(app.editing_settings && !app.project_config.dirty);
        key(&mut app, KeyCode::Esc);
    }
    type_text(&mut app, "+team");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        values(&app)["runners"]["build"]["fallback"],
        json!(["stale", "rescue", "team"])
    );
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
fn settings_model_suggestions_use_the_effective_cli() {
    use yunta_protocol::views::{ModelDiscoverySource, ProviderModelCatalogView};
    let mut app = fixture();
    app.apply_news(News::ProviderModelsLoaded(vec![ProviderModelCatalogView {
        provider: "claude".into(),
        source: ModelDiscoverySource::RollingAliases,
        supports_auto: true,
        default_model: None,
        models: vec!["sonnet".into(), "opus".into()],
        note: None,
    }]));
    find(&mut app, "runners.build.model");
    key(&mut app, KeyCode::Enter);
    assert!(screen(&mut app).contains("opus"));
    type_text(&mut app, "opu");
    key(&mut app, KeyCode::Enter);
    assert_eq!(values(&app)["runners"]["build"]["model"], "opus");
}
