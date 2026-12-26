//! The keys of an open picker that no step of the script names, and the ones of the places it
//! opens from.

use surco_tty::KeyCode;
use yunta_domain::config::ConfigScope;
use yunta_domain::event::{RunStatus, StopReason};
use yunta_protocol::views::DecisionView;

use super::*;
use crate::plan_review_state::PlanReviewState;

/// A case of the script, whose place and lists a test starts from.
fn case<'a>(script: &'a ModelPickerScript, name: &str) -> &'a ScriptCase {
    let mut cases = script.cases.iter();
    let case = cases.find(|case| case.name == name);
    case.expect("the script has the case")
}

fn on<'a>(script: &'a ModelPickerScript, name: &str, theme: &'a TuiTheme) -> Driver<'a> {
    Driver::new(script, case(script, name), true, WIDE, theme)
}

/// A run that stopped on Haiku 5.5, with every list.
const STOPPED: &str = "a_failure_of_another_kind_starts_on_the_model_it_had";

/// The runners of a project: `builder` falls back to `reviewer`.
const RUNNERS: &str = "each_runner_says_its_rule_and_what_it_runs_today";

fn load() -> ModelPickerScript {
    ModelPickerScript::load().expect("the model picker script parses")
}

impl Driver<'_> {
    fn open(&self) -> bool {
        self.app.picks_next_model()
    }

    fn picked(&mut self) -> String {
        let picked = self.models().expect("the models are open").picked();
        picked.expect("a model is picked").1
    }

    fn key_bar(&mut self) -> String {
        self.paint().rows.pop().unwrap_or_default()
    }

    fn goes_on(&mut self) -> String {
        self.paint().goes_on.expect("the window says the model")
    }

    /// The model the window says, which the open picker covers.
    fn goes_on_under(&mut self) -> String {
        self.on_a_copy(|driver| {
            driver.close_popup();
            driver.goes_on()
        })
    }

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

    fn on_row(&mut self) -> OnRow {
        self.on_in_list()
            .expect("the keys are on a row of the list")
    }
}

#[test]
fn the_ends_of_the_list_are_one_key_away() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, STOPPED, &theme);
    driver.press(KeyCode::Char('o'));
    assert_eq!(driver.picked(), "Haiku 5.5");
    for (key, model) in [
        (KeyCode::End, "Gemini Carbon"),
        (KeyCode::Home, "Opus 5.6"),
        (KeyCode::PageDown, "Gemini Carbon"),
        (KeyCode::PageUp, "Opus 5.6"),
    ] {
        driver.press(key);
        assert_eq!(driver.picked(), model, "{key:?}");
    }
    driver.press(KeyCode::Up);
    assert_eq!(driver.picked(), "Opus 5.6", "the list does not go around");
}

/// Enter and Space do what the keys are on: they open a fold, and are done on a model or a level.
#[test]
fn enter_and_space_are_done_on_a_model_or_a_level_and_open_a_fold() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    for done in [KeyCode::Enter, KeyCode::Char(' ')] {
        let mut driver = on(&script, STOPPED, &theme);
        driver.press(KeyCode::Char('o'));
        driver.press(KeyCode::Down);
        let older = |driver: &mut Driver<'_>| {
            let seen = driver.models().expect("the models are open");
            assert_eq!(seen.on_fold.as_deref(), Some("Claude Code"));
            let older = seen.sections[0].older.clone();
            older.map_or(0, |older| older.rows.len())
        };
        assert_eq!(older(&mut driver), 0);
        driver.press(done);
        assert_eq!(older(&mut driver), 2);
        driver.press(done);
        assert_eq!(older(&mut driver), 0);
        assert_eq!(driver.picked(), "Haiku 5.5", "a fold picks nothing");

        driver.press(KeyCode::Up);
        driver.press(KeyCode::Up);
        driver.press(done);
        assert!(!driver.open(), "{done:?} on a model is done");
        assert_eq!(driver.goes_on(), "Sonnet 5.6 · Low");

        driver.press(KeyCode::Char('o'));
        driver.press(KeyCode::Tab);
        driver.press(KeyCode::Right);
        driver.press(done);
        assert!(!driver.open(), "{done:?} on a level is done");
        assert_eq!(driver.goes_on(), "Sonnet 5.6 · Medium");
    }
}

#[test]
fn tab_walks_the_parts_of_a_picker_both_ways() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, STOPPED, &theme);
    driver.press(KeyCode::Char('o'));
    driver.press(KeyCode::Up);
    let own = "Model default is High";
    let looks = "Look for new models";
    let place = |driver: &mut Driver<'_>| {
        let writes = driver.is_writing();
        (writes, driver.models().expect("it is open").on_action)
    };
    let list = (false, None);
    let action = |words: &str| (false, Some(words.to_string()));
    let mut walked = Vec::new();
    for _ in 0..5 {
        driver.press(KeyCode::Tab);
        walked.push(place(&mut driver));
    }
    // The effort has no mark of its own beside the level in force.
    let around = [
        list.clone(),
        action(own),
        action(looks),
        (true, None),
        list.clone(),
    ];
    assert_eq!(walked, around);
    let mut back = Vec::new();
    for _ in 0..4 {
        driver.press(KeyCode::BackTab);
        back.push(place(&mut driver));
    }
    assert_eq!(back, [(true, None), action(looks), action(own), list]);
    assert_eq!(driver.picked(), "Sonnet 5.6", "walking picks nothing");

    driver.press(KeyCode::BackTab);
    driver.press(KeyCode::BackTab);
    driver.press(KeyCode::BackTab);
    assert_eq!(place(&mut driver), action(looks));
    let sent = driver.key(KeyEvent::plain(KeyCode::Enter));
    let refresh = ModelRefresh::Now;
    assert_eq!(sent, [Effect::GetProviderModels { refresh }]);
}

#[test]
fn the_search_takes_text_until_a_key_leaves_it() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, STOPPED, &theme);
    driver.press(KeyCode::Char('o'));
    driver.press(KeyCode::Char('/'));
    // The keys of the list are letters here.
    driver.press(KeyCode::Char('r'));
    assert_eq!(driver.models().unwrap().search.as_deref(), Some("r"));
    driver.press(KeyCode::Backspace);
    let pasted = driver.app.handle_paste("6.2 sol\n").effects;
    driver.send(pasted);
    let seen = driver.models().unwrap();
    assert_eq!(seen.search.as_deref(), Some("6.2 sol"));
    assert_eq!(seen.models().len(), 1);
    assert_eq!(
        driver.goes_on_under(),
        "Haiku 5.5 · Low",
        "a search picks nothing"
    );

    driver.press(KeyCode::Down);
    assert!(!driver.is_writing());
    assert_eq!(driver.picked(), "GPT 6.2 Sol");
    // Back in the search, the picked model is in the list, so ↓ stays on it.
    driver.press(KeyCode::Char('/'));
    driver.press(KeyCode::Down);
    assert_eq!(driver.picked(), "GPT 6.2 Sol");

    driver.press(KeyCode::Char('/'));
    driver.press(KeyCode::Esc);
    let seen = driver.models().unwrap();
    assert_eq!(seen.search.as_deref(), Some("Search models"));
    assert_eq!(seen.sections.len(), 3);
    driver.press(KeyCode::Esc);
    assert!(!driver.open());
    assert_eq!(driver.goes_on(), "GPT 6.2 Sol · Low");
}

/// The key that goes on is called what it does: try the step that failed again, resume the one that
/// was cut, or continue with another model than it had.
#[test]
fn going_on_is_called_by_what_it_does() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, STOPPED, &theme);
    let word = |driver: &mut Driver<'_>| {
        let bar = driver.key_bar();
        let words = bar
            .split_once(" u ")
            .and_then(|(_, rest)| rest.split_once("  o model"));
        words.expect("the key bar offers both").0.to_string()
    };
    assert_eq!(word(&mut driver), "resume");
    let mut limited = driver.app.active_run.clone().expect("the run is open");
    limited.stop_reason = Some(StopReason::ProviderLimit {
        come_back_at: script.now,
    });
    limited.revision += 1;
    driver.tell(News::RunUpdated(limited));
    assert_eq!(word(&mut driver), "retry");

    driver.press(KeyCode::Char('o'));
    driver.press(KeyCode::Up);
    driver.press(KeyCode::Enter);
    assert_eq!(word(&mut driver), "continue");
    driver.press(KeyCode::Char('v'));
    assert_eq!(word(&mut driver), "continue");
    driver.press(KeyCode::Char('u'));
    let asks = driver
        .app
        .lifecycle_confirm
        .as_ref()
        .expect("it asks first");
    assert!(asks.title.starts_with("Continue "), "{}", asks.title);
    assert!(
        asks.consequence.contains("with Sonnet 5.6 · Low."),
        "{}",
        asks.consequence
    );
}

/// `o` and what the run goes on with show where a person can go on with it, and nowhere else.
#[test]
fn a_run_offers_another_model_only_where_it_can_be_resumed() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, STOPPED, &theme);
    assert!(driver.key_bar().contains("u resume  o model"));
    let offers = |driver: &mut Driver<'_>| {
        let bar = driver.key_bar();
        driver.press(KeyCode::Char('o'));
        (
            bar.contains("o model"),
            driver.look().goes_on,
            driver.open(),
        )
    };

    let mut watched = on(&script, STOPPED, &theme);
    watched.app.connected_role = Some(Role::Viewer);
    assert_eq!(offers(&mut watched), (false, None, false));

    let mut running = driver.app.active_run.clone().expect("the run is open");
    running.status = RunStatus::Running;
    running.stopped_on = None;
    running.revision += 1;
    driver.tell(News::RunUpdated(running));
    assert_eq!(offers(&mut driver), (false, None, false));
}

/// A model picked for one stopped run is not carried to another.
#[test]
fn a_picked_model_stays_with_its_run() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let mut driver = on(&script, STOPPED, &theme);
    driver.press(KeyCode::Char('o'));
    driver.press(KeyCode::End);
    driver.press(KeyCode::Enter);
    assert_eq!(driver.goes_on(), "Gemini Carbon · Low");
    driver.press(KeyCode::Char('v'));
    assert_eq!(
        driver.goes_on(),
        "Gemini Carbon · Low",
        "the session says it too"
    );
    driver.press(KeyCode::Esc);
    assert_eq!(driver.goes_on(), "Gemini Carbon · Low");

    let mut other = driver.app.active_run.clone().expect("the run is open");
    other.id = yunta_domain::id::RunId::from_parts(1_900_000_000_000, 7);
    driver.app.selected_run_id = Some(other.id.clone());
    driver.app.runs = vec![other];
    driver.app.screen = ScreenId::Runs;
    driver.press(KeyCode::Enter);
    assert_eq!(driver.goes_on(), "Haiku 5.5 · Low");
}

fn failure(script: &ModelPickerScript) -> DecisionView {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../testkit/data/live_change_decisions.json"
    ))
    .expect("the fixture parses");
    let mut view: DecisionView =
        serde_json::from_value(fixture["failure"]["view"].clone()).expect("it is a decision");
    let Place::StoppedRun { stopped_on, .. } = &case(script, STOPPED).place else {
        panic!("the case is a stopped run");
    };
    view.stopped_on = Some(stopped_on.clone());
    view
}

/// The option that opens the session again goes on with the picked model. The others carry none.
#[test]
fn a_failure_decision_retries_on_the_picked_model() {
    let (script, theme) = (load(), TuiTheme::plain_unicode());
    let review = |view: DecisionView| {
        let mut driver = on(&script, STOPPED, &theme);
        let viewport = driver.app.viewport;
        driver.app.plan_review = Some(PlanReviewState::new(view, 4, viewport));
        driver.app.screen = ScreenId::PlanReview;
        // What arrives with the review brings its session on display.
        driver.tell(News::ProvidersLoaded(script.statuses(&BTreeMap::new())));
        driver
    };
    let answers = |driver: &mut Driver<'_>, option: char| {
        driver.press(KeyCode::Char(option));
        let says = driver.look().goes_on;
        for _ in 0..MOST_KEYS {
            driver.press(KeyCode::Down);
        }
        let sent = driver.key(KeyEvent::plain(KeyCode::Enter)).into_iter();
        let mut answers = sent.filter_map(|effect| match effect {
            Effect::ResolveDecision { option, model, .. } => {
                Some((option.to_string(), model.map(|pick| pick.model)))
            }
            _ => None,
        });
        (says, answers.next().expect("the answer is sent"))
    };

    let mut driver = review(failure(&script));
    assert!(driver.key_bar().contains("o model"));
    assert_eq!(driver.goes_on(), "Haiku 5.5 · Low");
    driver.press(KeyCode::Char('o'));
    let seen = driver.models().expect("the models are open");
    assert_eq!(seen.scope, "From this step on, in this run.");
    driver.press(KeyCode::Down);
    driver.press(KeyCode::Down);
    assert_eq!(driver.picked(), "GPT 6.3 Astra");
    driver.press(KeyCode::Esc);
    let mut other = driver.app.clone();
    let (says, sent) = answers(&mut driver, '1');
    assert_eq!(says.as_deref(), Some("GPT 6.3 Astra · Low"));
    assert_eq!(sent, ("retry".into(), Some("gpt-6.3-astra".into())));

    std::mem::swap(&mut driver.app, &mut other);
    let (_, sent) = answers(&mut driver, '3');
    assert_eq!(sent, ("stop".into(), None));

    // A failure of no session has no model to pick.
    let mut view = failure(&script);
    view.stopped_on = None;
    let mut driver = review(view);
    assert!(!driver.key_bar().contains("o model"));
    driver.press(KeyCode::Char('o'));
    assert!(!driver.open());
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
        draft["runners"]["builder"]["fallback"],
        serde_json::json!(["fixer"])
    );
}

/// The models of a list open under the row that opens them, and its keys go through all of it: the
/// row, the search, each model that can be added and each fold. `Esc` goes one level back.
///
/// Reached by: `crates/render/src/runner_settings.rs`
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
    let empty = case(&script, "a_run_nobody_takes_over");
    let mut driver = Driver::new(&script, empty, true, (80, 24), &theme);
    driver.open_part("builder", KeyCode::Right).unwrap();
    let rows = driver.paint().rows;
    let has = |words: &str| rows.iter().any(|row| row.contains(words));
    assert!(has(ANOTHER_MODEL), "{rows:#?}");
    assert!(!has(" more "), "{rows:#?}");
}

/// The key bar names what `Enter` does where the keys are, on every row of the list.
///
/// Reached by: `crates/render/src/runner_settings.rs`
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
