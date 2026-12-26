//! The keys of the runners in Settings that no step of the script names.

use surco_tty::KeyCode;
use yunta_domain::config::ConfigScope;

use super::*;

/// The runners of a project: `builder` falls back to `reviewer`.
const RUNNERS: &str = "each_runner_says_its_rule_and_what_it_runs_today";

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
        let names = seen.shown.entries.into_iter().map(|entry| entry.name);
        (names.collect(), seen.on)
    }
}

/// The arrows move an entry as they do in every list with an order, and Shift with ↑ or ↓ too.
#[test]
fn the_fallbacks_of_a_runner_take_the_keys_of_a_list_with_an_order() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, RUNNERS, &theme);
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
        draft["runners"]["builder"]["fallback"],
        serde_json::json!(["fixer"])
    );
}

/// Tab goes to the other kind of rule, so Shift+Tab alone walks the parts of the open rule.
#[test]
fn shift_tab_walks_the_parts_of_a_rule() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, RUNNERS, &theme);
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
fn removing_a_runner_asks_first() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, RUNNERS, &theme);
    let names = |driver: &mut Driver<'_>| {
        let rows = driver.look().table.rows.into_iter();
        rows.map(|row| row.name).collect::<Vec<_>>()
    };
    let all = names(&mut driver);
    driver.reach_runner("reviewer").unwrap();
    driver.press(KeyCode::Char('x'));
    let asks = driver.paint().rows.join("\n");
    assert!(asks.contains("builder falls back to it."), "{asks}");
    driver.press(KeyCode::Esc);
    assert_eq!(names(&mut driver), all);

    let mut driver = on(&script, "a_runner_of_another_layer", &theme);
    let all = names(&mut driver);
    driver.reach_runner("builder").unwrap();
    driver.press(KeyCode::Char('x'));
    let says = driver.paint().rows.join("\n");
    assert!(says.contains("There is nothing here to remove."), "{says}");
    driver.press(KeyCode::Enter);
    driver.close_popup();
    assert_eq!(names(&mut driver), all);
}

/// A runner being added is part of the draft only once it can be written.
#[test]
fn saving_says_what_a_new_runner_lacks() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, "adding_a_runner", &theme);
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

    driver.reach_runner("docs").unwrap();
    driver.press(KeyCode::Enter);
    driver.press(KeyCode::Home);
    driver.press(KeyCode::Enter);
    assert!(checks(driver.key(save)));
    let source = &driver.app.config_state(SettingsScope::Project).source;
    assert!(source.contains("docs"), "{source}");

    // Esc in the name leaves the table as it was.
    let mut driver = on(&script, "adding_a_runner", &theme);
    driver.press(KeyCode::Char('+'));
    driver.write("docs");
    driver.press(KeyCode::Esc);
    let rows = driver.look().table.rows;
    assert!(rows.iter().all(|row| row.name != "docs"));
}
