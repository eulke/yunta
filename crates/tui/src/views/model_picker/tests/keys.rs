//! The keys of the agent profiles in Settings that no step of the script names.

use surco_tty::KeyCode;
use yunta_domain::config::ConfigScope;

use super::*;

/// The agent profiles of a project: `builder` falls back to `reviewer`.
const AGENT_PROFILES: &str = "each_agent_profile_says_its_rule_and_what_it_runs_today";

/// The case called `name`, whose place and lists a test starts from.
fn on<'a>(script: &'a ModelPickerScript, name: &str, theme: &'a TuiTheme) -> Driver<'a> {
    let mut cases = script.cases.iter();
    let case = cases.find(|case| case.name == name);
    let case = case.expect("the script has the case");
    let Place::Settings(place) = &case.place else {
        panic!("{name} is not in Settings");
    };
    Driver::new(script, case, place, true, WIDE, theme)
}

fn load() -> ModelPickerScript {
    ModelPickerScript::load().expect("the model picker script parses")
}

impl Driver<'_> {
    fn fallbacks(&mut self) -> (Vec<String>, Option<String>) {
        let seen = self.look().fallbacks.expect("the fallbacks are open");
        let names = seen
            .shown
            .entries
            .into_iter()
            .filter_map(|entry| entry.name);
        let on = seen.on.and_then(|on| match on {
            OnRow::Listed(_, name) => Some(name),
            _ => None,
        });
        (names.collect(), on)
    }

    fn key_bar(&mut self) -> String {
        self.paint().rows.pop().unwrap_or_default()
    }

    fn on_row(&mut self) -> OnRow {
        self.on_in_list()
            .expect("the keys are on a row of the list")
    }
}

/// The arrows move an entry as they do in every list with an order, and Shift with ↑ or ↓ too.
#[test]
fn the_fallbacks_of_an_agent_profile_take_the_keys_of_a_list_with_an_order() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, AGENT_PROFILES, &theme);
    driver.open_part("builder", KeyCode::Right).unwrap();
    let seen = |names: &[&str], on: &str| {
        let names: Vec<String> = names.iter().map(|name| (*name).to_string()).collect();
        (names, Some(on.to_string()))
    };
    assert_eq!(driver.fallbacks(), seen(&["reviewer"], "reviewer"));
    driver.press(KeyCode::Down);
    driver.press(KeyCode::Char('+'));
    // The keys stay on the entry they added, which they can move next.
    assert_eq!(driver.fallbacks(), seen(&["reviewer", "fixer"], "fixer"));
    driver.press(KeyCode::Home);
    driver.press(KeyCode::Right);
    assert_eq!(driver.fallbacks(), seen(&["fixer", "reviewer"], "reviewer"));
    driver.press(KeyCode::Left);
    assert_eq!(driver.fallbacks(), seen(&["reviewer", "fixer"], "reviewer"));
    driver.shifted(KeyCode::Down);
    assert_eq!(driver.fallbacks(), seen(&["fixer", "reviewer"], "reviewer"));
    driver.shifted(KeyCode::Up);
    assert_eq!(driver.fallbacks(), seen(&["reviewer", "fixer"], "reviewer"));
    driver.press(KeyCode::End);
    assert_eq!(driver.on_row(), OnRow::AnotherModel);
    driver.press(KeyCode::Up);
    assert_eq!(driver.fallbacks().1.as_deref(), Some("triage"));
    driver.press(KeyCode::Home);
    driver.press(KeyCode::Char('x'));
    assert_eq!(driver.fallbacks(), seen(&["fixer"], "fixer"));
    driver.press(KeyCode::Enter);
    assert!(driver.paint().popup.is_none(), "Enter on an entry is done");

    let source = &driver.app.config_state(SettingsScope::Project).source;
    let draft = form(source, ConfigScope::Project, &[], None)
        .unwrap()
        .values;
    assert_eq!(
        draft["agent_profiles"]["builder"]["fallback"],
        serde_json::json!(["fixer"])
    );
}

/// The models of a list open under the row that opens them, and its keys go through all of it: the
/// row, the search, each model that can be added and each fold. `Esc` goes one level back.
///
/// Reached by: `crates/render/src/agent_profile_settings.rs`
#[test]
fn the_models_of_a_list_are_more_of_its_rows() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, "another_model_takes_over", &theme);
    let claude = |model: &str| OnRow::Model("Claude Code".into(), model.into());
    driver.open_part("builder", KeyCode::Right).unwrap();
    driver.press(KeyCode::End);
    assert_eq!(driver.on_row(), OnRow::AnotherModel);
    driver.press(KeyCode::Enter);
    assert_eq!(driver.on_row(), OnRow::AnotherModel, "the keys stay there");

    driver.press(KeyCode::Down);
    assert_eq!(driver.on_row(), OnRow::Search);
    driver.press(KeyCode::Up);
    assert_eq!(driver.on_row(), OnRow::AnotherModel);
    for on in [
        OnRow::Search,
        claude("Sonnet 5.6"),
        claude("Haiku 5.5"),
        OnRow::Older("Claude Code".into()),
        OnRow::Model("Codex".into(), "GPT 6.2 Sol".into()),
    ] {
        driver.press(KeyCode::Down);
        assert_eq!(driver.on_row(), on);
    }
    let before = driver.look().fallbacks.unwrap().shown;
    driver.press(KeyCode::Char('x'));
    driver.press(KeyCode::Left);
    let after = driver.look().fallbacks.unwrap().shown;
    assert_eq!(
        after, before,
        "a model that is not in the list has no order"
    );

    driver.press(KeyCode::Char('/'));
    driver.app.handle_paste("haiku");
    let found = driver.look().models.unwrap();
    assert_eq!(found.search.as_deref(), Some("haiku"));
    let found = found.models().into_iter().map(|(_, row)| row.label);
    let found: Vec<String> = found.collect();
    assert_eq!(found, ["Haiku 5.5", "Haiku 4.5"], "older versions too");
    driver.press(KeyCode::Down);
    assert_eq!(driver.on_row(), claude("Haiku 5.5"));

    driver.press(KeyCode::Char('/'));
    driver.press(KeyCode::Esc);
    let whole = driver.look().models.unwrap();
    assert_eq!(whole.search.as_deref(), Some("Search models"));
    assert_eq!(driver.on_row(), OnRow::Search);
    driver.press(KeyCode::Esc);
    assert_eq!(driver.look().models, None);
    assert_eq!(driver.on_row(), OnRow::AnotherModel);
    driver.press(KeyCode::Esc);
    assert_eq!(driver.paint().popup, None);
}

/// A list that fits on the screen opens whole, over the row that opened it where there is no room
/// under it: every way to fill an empty one is in sight.
///
/// Reached by: `crates/tui/src/views/popup.rs`
#[test]
fn a_list_that_fits_opens_whole() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, "a_run_nobody_takes_over", &theme);
    driver.size = (80, 24);
    driver.app.on_resize(80, 24);
    driver.open_part("builder", KeyCode::Right).unwrap();
    let rows = driver.paint().rows;
    let has = |words: &str| rows.iter().any(|row| row.contains(words));
    assert!(has(ANOTHER_MODEL), "{rows:#?}");
    assert!(!has(" more "), "{rows:#?}");
}

/// The key bar names what `Enter` does where the keys are, on every row of the list.
///
/// Reached by: `crates/render/src/agent_profile_settings.rs`
#[test]
fn the_keys_of_a_list_say_what_enter_does_on_each_row() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, "another_model_takes_over", &theme);
    driver.open_part("builder", KeyCode::Right).unwrap();
    let says = |driver: &mut Driver<'_>, words: &str| {
        let keys = driver.key_bar();
        assert!(keys.contains(words), "{words}\n{keys}");
    };
    says(&mut driver, "Enter done");
    driver.press(KeyCode::End);
    says(&mut driver, "Enter open");
    driver.press(KeyCode::Enter);
    says(&mut driver, "Enter close");
    says(&mut driver, "/ search");
    driver.press(KeyCode::Down);
    says(&mut driver, "Enter first match");
    driver.press(KeyCode::Down);
    says(&mut driver, "Enter add");
    driver.press(KeyCode::Down);
    driver.press(KeyCode::Down);
    says(&mut driver, "Enter open");
    driver.press(KeyCode::Enter);
    says(&mut driver, "Enter close");
}

/// Tab goes to the other kind of rule, so Shift+Tab alone walks the parts of the open rule.
#[test]
fn shift_tab_walks_the_parts_of_a_rule() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, AGENT_PROFILES, &theme);
    driver.open_part("fixer", KeyCode::Left).unwrap();
    let mut walked = Vec::new();
    for _ in 0..5 {
        driver.press(KeyCode::BackTab);
        let on = driver.models().unwrap().on_action;
        walked.push(on.unwrap_or_else(|| driver.is_writing().to_string()));
    }
    let around = [
        "true",
        "Look for new models",
        "Model default is High",
        "Follow the latest Opus",
        "false",
    ];
    assert_eq!(walked, around);
}

/// Nothing leaves the table by a slip: `x` asks first, and says so where it removes nothing.
#[test]
fn removing_an_agent_profile_asks_first() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, AGENT_PROFILES, &theme);
    let names = |driver: &mut Driver<'_>| {
        let rows = driver.look().table.rows.into_iter();
        rows.map(|row| row.name).collect::<Vec<_>>()
    };
    let all = names(&mut driver);
    driver.reach_agent_profile("reviewer").unwrap();
    driver.press(KeyCode::Char('x'));
    let asks = driver.paint().rows.join("\n");
    assert!(asks.contains("builder falls back to it."), "{asks}");
    driver.press(KeyCode::Esc);
    assert_eq!(names(&mut driver), all);

    let mut driver = on(&script, "an_agent_profile_of_another_layer", &theme);
    let all = names(&mut driver);
    driver.reach_agent_profile("builder").unwrap();
    driver.press(KeyCode::Char('x'));
    let says = driver.paint().rows.join("\n");
    assert!(says.contains("There is nothing here to remove."), "{says}");
    driver.press(KeyCode::Enter);
    driver.close_popup();
    assert_eq!(names(&mut driver), all);
}

/// An agent profile being added is part of the draft only once it can be written.
#[test]
fn saving_says_what_a_new_agent_profile_lacks() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, "adding_an_agent_profile", &theme);
    driver.press(KeyCode::Char('+'));
    driver.write("docs");
    driver.press(KeyCode::Enter);
    assert_eq!(driver.models().unwrap().title, "Model");
    driver.press(KeyCode::Esc);
    let checks = |sent: Vec<Effect>| {
        let mut sent = sent.iter();
        sent.any(|effect| matches!(effect, Effect::CheckConfig { .. }))
    };
    let save = KeyEvent::plain(KeyCode::Char('w'));
    assert!(!checks(driver.key(save)));
    let says = driver.paint().rows.join("\n");
    assert!(
        says.contains("Choose a model for docs. x cancels it."),
        "{says}"
    );

    driver.reach_agent_profile("docs").unwrap();
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Home);
    driver.press(KeyCode::Enter);
    assert!(checks(driver.key(save)));
    let source = &driver.app.config_state(SettingsScope::Project).source;
    assert!(source.contains("docs"), "{source}");

    // Esc in the name leaves the table as it was.
    let mut driver = on(&script, "adding_an_agent_profile", &theme);
    driver.press(KeyCode::Char('+'));
    driver.write("docs");
    driver.press(KeyCode::Esc);
    let rows = driver.look().table.rows;
    assert!(rows.iter().all(|row| row.name != "docs"));
}

/// The identity of a new agent profile survives a model pick and goes to the checked save with it.
/// Reached by: `crates/render/src/agent_profile_settings.rs`, `crates/tui/src/state/settings/identity.rs`, `crates/tui/src/state/settings/agent_profiles.rs`
#[test]
fn new_agent_profile_identity_is_saved_with_its_model() {
    let (script, theme) = (load(), TuiTheme::plain_ascii());
    let mut driver = on(&script, "adding_an_agent_profile", &theme);
    driver.press(KeyCode::Char('+'));
    driver.write("docs");
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Esc);
    driver.press(KeyCode::Char('f'));
    driver.press(KeyCode::End);
    driver.press(KeyCode::Tab);
    driver.write("Check the wording.");
    driver.key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
    driver.app.handle_paste("Show examples.");
    let open = crate::views::render_app_to_text(&mut driver.app, 60, 24, &theme);
    for words in [
        "Edit identity for new agent profile",
        "[Astronaut]",
        "Show examples.",
    ] {
        assert!(open.contains(words), "{open}");
    }
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Home);
    driver.press(KeyCode::Enter);
    let effects = driver.key(KeyEvent::plain(KeyCode::Char('w')));
    let sent = effects.iter().find_map(|effect| match effect {
        Effect::CheckConfig { source, .. } => Some(source),
        _ => None,
    });
    let draft = form(
        sent.expect("w checks the new agent profile"),
        ConfigScope::Project,
        &[],
        None,
    )
    .unwrap();
    let saved = &draft.values["agent_profiles"]["docs"];
    assert!(saved["provider"].is_string(), "{saved}");
    assert_eq!(saved["icon"], "astronaut");
    assert_eq!(saved["personality"], "Check the wording.\nShow examples.");
}
