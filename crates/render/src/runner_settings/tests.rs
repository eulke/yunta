//! What the script does not say, because no screen shows it: what a form leaves out, and the
//! steps nothing on screen offers.

use serde_json::json;
use yunta_domain::settings::ConfigCatalog;

use super::*;

fn settings(runners: &Value) -> RunnerSettings {
    let mut settings = RunnerSettings::new(None);
    settings.form_read(&form(runners, None));
    settings
}

fn form(runners: &Value, catalog: Option<ConfigCatalog>) -> ConfigForm {
    ConfigForm {
        source: String::new(),
        values: json!({ "version": 1, "runners": runners }),
        fields: Vec::new(),
        catalog,
    }
}

fn named(name: &str) -> RunnerRef {
    RunnerRef::Named(name.to_owned())
}

fn names(settings: &RunnerSettings) -> Vec<String> {
    let rows = settings.runners().into_iter();
    rows.map(|row| row.name).collect()
}

#[test]
fn a_form_without_a_catalog_keeps_what_was_known_of_other_layers() {
    let mut settings = settings(&json!({}));
    let inherited = ConfigRunnerChoice {
        name: "builder".into(),
        provider: "claude".into(),
        model: Some("opus".into()),
        effort: None,
        fallback: Vec::new(),
    };
    let catalog = ConfigCatalog {
        runners: vec![inherited],
        ..ConfigCatalog::default()
    };
    settings.form_read(&form(&json!({}), Some(catalog)));
    settings.form_read(&form(&json!({ "docs": { "provider": "codex" } }), None));
    assert_eq!(names(&settings), ["builder", "docs"]);
    settings.form_read(&form(&json!({}), Some(ConfigCatalog::default())));
    assert!(names(&settings).is_empty(), "the other layer dropped it");
}

#[test]
fn a_runner_that_is_not_well_written_has_no_model_and_can_get_one() {
    let mut settings = settings(&json!({ "builder": { "model": 5, "fallback": "docs" } }));
    let rows = settings.runners();
    assert_eq!(rows.first().map(|row| &row.model), Some(&None));
    let _ = settings.act(RunnersAction::OpenModel(named("builder")));
    let rule = ProviderRule {
        provider: "codex".parse().expect("a provider"),
        rule: ModelRule::ProviderDefault,
    };
    let picked = settings.act(RunnersAction::Picker(PickerAction::Pick(rule)));
    let edit = ConfigEdit::Set {
        path: path("builder", Some("provider")),
        value: json!("codex"),
    };
    assert_eq!(picked.edits, [edit]);
}

#[test]
fn what_is_open_closes_with_its_runner() {
    let builder = json!({ "builder": { "provider": "claude" } });
    let opens = [
        RunnersAction::OpenModel(named("builder")),
        RunnersAction::OpenFallbacks("builder".into()),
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
        let _ = settings.act(RunnersAction::RemoveRunner("builder".into()));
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
        RunnersAction::OpenModel(named("docs")),
        RunnersAction::OpenModel(RunnerRef::New),
        RunnersAction::OpenFallbacks("docs".into()),
        RunnersAction::Picker(PickerAction::Pick(rule)),
        RunnersAction::Picker(PickerAction::TakeEffort("high".into())),
        RunnersAction::FollowLatest,
        RunnersAction::AddFallback("docs".into()),
        RunnersAction::MoveFallbackUp(0),
        RunnersAction::MoveFallbackDown(0),
        RunnersAction::RemoveFallback(0),
        RunnersAction::RemoveRunner("docs".into()),
        RunnersAction::NameRunner("docs".into()),
        RunnersAction::CreateRunner,
        RunnersAction::CancelRunner,
    ];
    let before = settings.runners();
    for step in steps {
        let reaction = settings.act(step.clone());
        assert_eq!(reaction, RunnersReaction::default(), "{step:?}");
        assert_eq!(settings.open_view(Timestamp(0)), None, "{step:?}");
    }
    assert_eq!(settings.runners(), before);
}

#[test]
fn the_ends_of_the_fallbacks_do_not_wrap() {
    let mut settings = settings(&json!({
        "builder": { "provider": "claude", "fallback": ["docs", "peer"] },
        "docs": { "provider": "codex" },
        "peer": { "provider": "codex" },
    }));
    let _ = settings.act(RunnersAction::OpenFallbacks("builder".into()));
    for step in [
        RunnersAction::MoveFallbackUp(0),
        RunnersAction::MoveFallbackUp(2),
        RunnersAction::MoveFallbackDown(1),
        RunnersAction::RemoveFallback(2),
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
    let problems = settings.runners().into_iter().map(|row| row.problem);
    assert_eq!(
        problems.collect::<Vec<_>>(),
        [
            Some("builder can't take over from itself.".to_owned()),
            Some("builder is in the list twice.".to_owned()),
        ]
    );
}

#[test]
fn a_runner_being_added_can_be_as_long_as_a_name_and_no_longer() {
    let mut settings = settings(&json!({}));
    let _ = settings.act(RunnersAction::AddRunner);
    let _ = settings.act(RunnersAction::NameRunner("a".repeat(48)));
    let problem = |settings: &RunnerSettings| settings.runners().pop().and_then(|row| row.problem);
    assert_eq!(problem(&settings), None);
    let _ = settings.act(RunnersAction::NameRunner("a".repeat(49)));
    let problem = problem(&settings);
    assert_eq!(problem.as_deref(), Some("Must be at most 48 characters."));
}
