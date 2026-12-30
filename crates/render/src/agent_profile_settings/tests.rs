//! How edits survive a form refresh, what a form leaves out and the steps no screen offers.

use serde_json::json;
use yunta_domain::config::{parse_config, ConfigScope};
use yunta_domain::settings::{form as edit_layer, layered_form, ConfigCatalog};

use super::*;

fn settings(agent_profiles: &Value) -> AgentProfileSettings {
    let mut settings = AgentProfileSettings::new(None);
    settings.form_read(&form(agent_profiles, None));
    settings
}

fn form(agent_profiles: &Value, catalog: Option<ConfigCatalog>) -> ConfigForm {
    ConfigForm {
        source: String::new(),
        values: json!({ "version": 1, "agent_profiles": agent_profiles }),
        fields: Vec::new(),
        catalog,
    }
}

fn named(name: &str) -> AgentProfileRef {
    AgentProfileRef::Named(name.to_owned())
}

fn identity(
    agent_profile: AgentProfileRef,
    icon: Option<AgentProfileIcon>,
    text: &str,
) -> AgentProfilesAction {
    AgentProfilesAction::SetIdentity {
        agent_profile,
        icon,
        personality: text.to_owned(),
    }
}

fn names(settings: &AgentProfileSettings) -> Vec<String> {
    let rows = settings.agent_profiles().into_iter();
    rows.map(|row| row.name).collect()
}

#[test]
fn a_form_without_a_catalog_keeps_what_was_known_of_other_layers() {
    let mut settings = settings(&json!({}));
    let inherited = ConfigAgentProfileChoice {
        name: "builder".into(),
        provider: "claude".into(),
        model: Some("opus".into()),
        effort: None,
        fallback: Vec::new(),
        icon: None,
        personality: None,
    };
    let catalog = ConfigCatalog {
        agent_profiles: vec![inherited],
        ..ConfigCatalog::default()
    };
    settings.form_read(&form(&json!({}), Some(catalog)));
    settings.form_read(&form(&json!({ "docs": { "provider": "codex" } }), None));
    assert_eq!(names(&settings), ["builder", "docs"]);
    settings.form_read(&form(&json!({}), Some(ConfigCatalog::default())));
    assert!(names(&settings).is_empty(), "the other layer dropped it");
}

#[test]
fn an_agent_profile_that_is_not_well_written_has_no_model_and_can_get_one() {
    let mut settings = settings(&json!({ "builder": { "model": 5, "fallback": "docs" } }));
    let rows = settings.agent_profiles();
    assert_eq!(rows.first().map(|row| &row.model), Some(&None));
    let _ = settings.act(AgentProfilesAction::OpenModel(named("builder")));
    let rule = ProviderRule {
        provider: "codex".parse().expect("a provider"),
        rule: ModelRule::ProviderDefault,
    };
    let picked = settings.act(AgentProfilesAction::Picker(PickerAction::Pick(rule)));
    let edit = ConfigEdit::Set {
        path: path("builder", Some("provider")),
        value: json!("codex"),
    };
    assert_eq!(picked.edits, [edit]);
}

#[test]
fn what_is_open_closes_with_its_agent_profile() {
    let builder = json!({ "builder": { "provider": "claude" } });
    let opens = [
        AgentProfilesAction::OpenModel(named("builder")),
        AgentProfilesAction::OpenFallbacks("builder".into()),
    ];
    for open in opens {
        let mut settings = settings(&builder);
        let _ = settings.act(open.clone());
        assert!(settings.open_view(Timestamp(0)).is_some(), "{open:?}");
        settings.form_read(&form(&builder, None));
        assert!(settings.open_view(Timestamp(0)).is_some(), "{open:?}");
        let mut by_form = settings.clone();
        by_form.form_read(&form(&json!({}), None));
        assert_eq!(by_form.open_view(Timestamp(0)), None, "{open:?}");
        let _ = settings.act(AgentProfilesAction::RemoveAgentProfile("builder".into()));
        assert_eq!(settings.open_view(Timestamp(0)), None, "{open:?}");
    }
}

#[test]
fn a_step_nothing_offers_changes_nothing() {
    let mut settings = settings(&json!({ "builder": { "provider": "claude" } }));
    let rule = ProviderRule {
        provider: "codex".parse().expect("a provider"),
        rule: ModelRule::ProviderDefault,
    };
    let steps = [
        identity(
            named("docs"),
            Some(AgentProfileIcon::Owl),
            "Check the facts.",
        ),
        identity(
            AgentProfileRef::New,
            Some(AgentProfileIcon::Owl),
            "Check the facts.",
        ),
        AgentProfilesAction::OpenModel(named("docs")),
        AgentProfilesAction::OpenModel(AgentProfileRef::New),
        AgentProfilesAction::OpenFallbacks("docs".into()),
        AgentProfilesAction::Picker(PickerAction::Pick(rule)),
        AgentProfilesAction::Picker(PickerAction::TakeEffort("high".into())),
        AgentProfilesAction::FollowLatest,
        AgentProfilesAction::AddFallback("docs".into()),
        AgentProfilesAction::MoveFallbackUp(0),
        AgentProfilesAction::MoveFallbackDown(0),
        AgentProfilesAction::RemoveFallback(0),
        AgentProfilesAction::RemoveAgentProfile("docs".into()),
        AgentProfilesAction::NameAgentProfile("docs".into()),
        AgentProfilesAction::CreateAgentProfile,
        AgentProfilesAction::CancelAgentProfile,
    ];
    let before = settings.agent_profiles();
    for step in steps {
        let reaction = settings.act(step.clone());
        assert_eq!(reaction, AgentProfilesReaction::default(), "{step:?}");
        assert_eq!(settings.open_view(Timestamp(0)), None, "{step:?}");
    }
    assert_eq!(settings.agent_profiles(), before);
}

#[test]
fn the_ends_of_the_fallbacks_do_not_wrap() {
    let mut settings = settings(&json!({
        "builder": { "provider": "claude", "fallback": ["docs", "peer"] },
        "docs": { "provider": "codex" },
        "peer": { "provider": "codex" },
    }));
    let _ = settings.act(AgentProfilesAction::OpenFallbacks("builder".into()));
    for step in [
        AgentProfilesAction::MoveFallbackUp(0),
        AgentProfilesAction::MoveFallbackUp(2),
        AgentProfilesAction::MoveFallbackDown(1),
        AgentProfilesAction::RemoveFallback(2),
    ] {
        assert!(settings.act(step.clone()).edits.is_empty(), "{step:?}");
    }
}

#[test]
fn a_chain_that_cannot_run_says_why() {
    let settings = settings(&json!({
        "builder": { "provider": "claude", "fallback": ["builder"] },
        "docs": { "provider": "codex", "fallback": ["builder", "builder"] },
    }));
    let problems = settings.agent_profiles().into_iter().map(|row| row.problem);
    assert_eq!(
        problems.collect::<Vec<_>>(),
        [
            Some("builder can't take over from itself.".to_owned()),
            Some("builder is in the list twice.".to_owned()),
        ]
    );
}

#[test]
fn an_agent_profile_being_added_can_be_as_long_as_a_name_and_no_longer() {
    let mut settings = settings(&json!({}));
    let _ = settings.act(AgentProfilesAction::AddAgentProfile);
    let _ = settings.act(AgentProfilesAction::NameAgentProfile("a".repeat(48)));
    let problem = |settings: &AgentProfileSettings| {
        settings.agent_profiles().pop().and_then(|row| row.problem)
    };
    assert_eq!(problem(&settings), None);
    let _ = settings.act(AgentProfilesAction::NameAgentProfile("a".repeat(49)));
    let problem = problem(&settings);
    assert_eq!(problem.as_deref(), Some("Must be at most 48 characters."));
}

/// Reached by: `crates/domain/src/settings.rs`, `crates/domain/src/config.rs`
#[test]
fn a_new_agent_profile_keeps_its_identity_through_name_and_model_changes() {
    let mut settings = settings(&json!({}));
    let text = "Quote the source.\n  Keep {{task}} literal.";
    let pick = ProviderRule {
        provider: "codex".parse().unwrap(),
        rule: ModelRule::ProviderDefault,
    };
    for action in [
        AgentProfilesAction::AddAgentProfile,
        AgentProfilesAction::NameAgentProfile("draft".into()),
        identity(AgentProfileRef::New, Some(AgentProfileIcon::Cat), text),
        AgentProfilesAction::OpenModel(AgentProfileRef::New),
        AgentProfilesAction::Picker(PickerAction::Pick(pick)),
        AgentProfilesAction::NameAgentProfile("writer".into()),
    ] {
        assert!(settings.act(action).edits.is_empty());
    }
    settings.form_read(&form(&json!({}), None));
    assert!(settings.can_save());
    let row = settings.agent_profiles().pop().unwrap();
    assert_eq!(row.icon, Some(AgentProfileIcon::Cat));
    assert_eq!(row.personality.as_deref(), Some(text));
    let edits = settings.act(AgentProfilesAction::CreateAgentProfile).edits;
    let saved = edit_layer("", ConfigScope::Project, &edits, None).unwrap();
    assert_eq!(
        saved.values["agent_profiles"],
        json!({"writer": {"provider": "codex", "icon": "cat", "personality": text}})
    );
    settings.form_read(&saved);
    let saved_row = settings.agent_profiles().pop().unwrap();
    assert_eq!(saved_row.agent_profile, named("writer"));
    assert_eq!(saved_row.icon, Some(AgentProfileIcon::Cat));
    assert_eq!(saved_row.personality.as_deref(), Some(text));
    assert!(settings
        .act(AgentProfilesAction::CreateAgentProfile)
        .edits
        .is_empty());
}

/// Reached by: `crates/domain/src/settings.rs`, `crates/domain/src/config.rs`
#[test]
fn changing_and_clearing_identity_preserves_the_rest_of_the_layer() {
    let rest =
        "version: 1\nagent_profiles:\n  builder:\n    provider: claude # team account\n    model: auto\n";
    let source = format!("{rest}    icon: owl\n    personality: Think.\n");
    let mut settings = AgentProfileSettings::default();
    settings.form_read(&edit_layer(&source, ConfigScope::Project, &[], None).unwrap());
    let edit = identity(
        named("builder"),
        Some(AgentProfileIcon::Owl),
        "  Explain: why?\n  Check #1 and \"two\".  ",
    );
    let edits = settings.act(edit.clone()).edits;
    let text = "Explain: why?\n  Check #1 and \"two\".";
    assert_eq!(
        edits,
        [ConfigEdit::Set {
            path: path("builder", Some("personality")),
            value: json!(text),
        }]
    );
    let saved = edit_layer(&source, ConfigScope::Project, &edits, None).unwrap();
    settings.form_read(&saved);
    assert_eq!(
        settings.agent_profiles()[0].personality.as_deref(),
        Some(text)
    );
    assert!(settings.act(edit).edits.is_empty());
    let edits = settings
        .act(identity(named("builder"), None, " \n\t "))
        .edits;
    assert_eq!(
        edits,
        ["icon", "personality"].map(|key| ConfigEdit::Unset {
            path: path("builder", Some(key)),
        })
    );
    let cleared = edit_layer(&saved.source, ConfigScope::Project, &edits, None).unwrap();
    assert_eq!(cleared.source, rest);
}

/// Reached by: `crates/domain/src/settings/controls.rs`, `crates/domain/src/config.rs`
#[test]
fn an_inherited_agent_profile_only_gets_a_local_copy_when_its_identity_changes() {
    let source = "version: 1
agent_profiles:
  builder:
    provider: claude
    model: opus
    effort: high
    fallback: [codex/auto]
    icon: fox
    personality: Think.
";
    let parent = parse_config(source, ConfigScope::Person).unwrap();
    let inherited =
        layered_form("", ConfigScope::Project, &[], vec![parent], None, |_| {}).unwrap();
    let mut settings = AgentProfileSettings::default();
    settings.form_read(&inherited);
    let original = settings.agent_profiles();
    let same = identity(named("builder"), Some(AgentProfileIcon::Fox), " Think. ");
    assert!(settings.act(same).edits.is_empty());
    assert!(settings.agent_profiles()[0].inherited);
    let edits = settings
        .act(identity(named("builder"), None, "Think."))
        .edits;
    assert_eq!(
        edits,
        [ConfigEdit::Set {
            path: path("builder", None),
            value: json!({
                "provider": "claude", "model": "opus", "effort": "high",
                "fallback": ["codex/auto"], "personality": "Think."
            }),
        }]
    );
    let saved = edit_layer("", ConfigScope::Project, &edits, None).unwrap();
    settings.form_read(&saved);
    assert!(!settings.agent_profiles()[0].inherited);
    assert_eq!(settings.agent_profiles()[0].icon, None);
    settings.act(AgentProfilesAction::RemoveAgentProfile("builder".into()));
    assert_eq!(settings.agent_profiles(), original);
}

#[test]
fn named_fallbacks_have_their_own_icon_and_inline_models_keep_the_holders() {
    let mut settings = settings(&json!({
        "builder": {"provider": "claude", "icon": "robot", "fallback": ["reviewer", "codex/auto", "missing"]},
        "reviewer": {"provider": "codex", "icon": "fox"},
        "writer": {"provider": "codex", "icon": "owl"},
    }));
    settings.act(AgentProfilesAction::OpenFallbacks("builder".into()));
    let Some(OpenView::Fallbacks(list)) = settings.open_view(Timestamp(0)) else {
        panic!("the fallback list opens");
    };
    assert_eq!(list.others[0].icon, Some(AgentProfileIcon::Owl));
    let icons: Vec<_> = list.entries.iter().map(|row| row.icon).collect();
    assert_eq!(
        icons,
        [
            Some(AgentProfileIcon::Fox),
            Some(AgentProfileIcon::Robot),
            None
        ]
    );
}

#[test]
fn an_edit_for_an_agent_profile_renamed_in_the_form_cannot_recreate_the_old_name() {
    let entry = json!({"provider": "codex", "icon": "sprout", "personality": "Read first."});
    let mut settings = settings(&json!({"draft": entry}));
    let stale = identity(named("draft"), None, "");
    settings.form_read(&form(&json!({"writer": entry}), None));
    assert!(settings.act(stale).edits.is_empty());
    assert_eq!(names(&settings), ["writer"]);
    let edits = settings
        .act(identity(
            named("writer"),
            Some(AgentProfileIcon::Wizard),
            "Read first.",
        ))
        .edits;
    assert_eq!(
        edits,
        [ConfigEdit::Set {
            path: path("writer", Some("icon")),
            value: json!("wizard"),
        }]
    );
}

/// Reached by: `crates/domain/src/config/agent_profile.rs`, `crates/domain/src/settings.rs`
#[test]
fn a_personality_that_fails_the_config_check_stays_editable() {
    let source = "version: 1\nagent_profiles:\n  writer:\n    provider: codex\n";
    let mut settings = AgentProfileSettings::default();
    settings.form_read(&edit_layer(source, ConfigScope::Project, &[], None).unwrap());
    let text = "a".repeat(yunta_domain::config::AgentProfilePersonality::MAX_CHARS + 1);
    let edits = settings.act(identity(named("writer"), None, &text)).edits;
    assert!(edit_layer(source, ConfigScope::Project, &edits, None).is_err());
    assert_eq!(
        settings.agent_profiles()[0].personality.as_ref(),
        Some(&text)
    );
    let edits = settings
        .act(identity(named("writer"), None, "Check first."))
        .edits;
    let saved = edit_layer(source, ConfigScope::Project, &edits, None).unwrap();
    assert_eq!(
        saved.values["agent_profiles"]["writer"]["personality"],
        "Check first."
    );
}
