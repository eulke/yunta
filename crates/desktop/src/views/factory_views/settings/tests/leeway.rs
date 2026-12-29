//! How far a step goes by itself, picked and written as a person does it, and read from what the
//! window tells a screen reader.
//!
//! Reached by: `crates/domain/src/settings/leeway.rs`, `crates/domain/src/outside_plan.rs`

use gpui::{KeyUpEvent, Keystroke};
use serde_json::Value;
use yunta_domain::config::{parse_config, ConfigScope as Scope};
use yunta_domain::outside_plan::OutsidePlan;
use yunta_domain::settings::layered_form;

use super::*;

const TITLE: &str = "When a step needs something outside the plan";
const NEEDS: &str = "Name a place or a number of files.";
const ORGANIZATION_ASKS: &str =
    "Your organization picked “Always ask first”. Here you can only be stricter.";
const RESET: &str = "settings-reset-permissions.outside_plan";
const GO_ON: &str = "settings-way-go_on";
const SOME: &str = "settings-way-ask_in_some_cases";
const ASK: &str = "settings-way-ask";
const NEVER: &str = "settings-way-never";
const ADD: &str = "settings-add-place";
const FILES: &str = "settings-files";
const FIRST: &str = "settings-place-0";
const SECOND: &str = "settings-place-1";

/// What a screen reader gets of one thing of the window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Heard {
    id: String,
    role: String,
    label: String,
    description: String,
    value: String,
    is_on: bool,
    is_focused: bool,
}

fn source_saying(own: &Value) -> String {
    match own {
        Value::Null => "version: 1\n".to_string(),
        own => json!({ "version": 1, "permissions": { "outside_plan": own } }).to_string(),
    }
}

/// The settings of the layer `scope` that says `own`, under an organization that says `above` and
/// beside a project that says `project`, on the setting.
fn open(
    cx: &mut TestAppContext,
    scope: ConfigScope,
    own: Value,
    above: Option<Value>,
    project: Option<&str>,
) -> Settings {
    let source = source_saying(&own);
    let mut s = Settings::open_layer(cx, scope, &source, |form| {
        let above = above.map(|above| {
            let layer = parse_config(&source_saying(&above), Scope::Organization);
            layer.expect("the layer of the organization")
        });
        let project: Option<OutsidePlan> = project.map(|it| it.parse().unwrap());
        let of = match scope {
            ConfigScope::Person => Scope::Person,
            _ => Scope::Project,
        };
        let above = above.into_iter().collect();
        let layered = layered_form(&source, of, &[], above, project.as_ref(), |_| {});
        *form = layered.expect("the draft reads");
    });
    s.store.update(&mut s.ui, |store, _| {
        let editor = store.config_editors.get_mut(&scope);
        editor.expect("the layer is open").saved_source = source;
    });
    s.ui.simulate_accessibility_activation();
    s.click("settings-section-Permissions");
    s
}

fn open_project(cx: &mut TestAppContext, own: Value) -> Settings {
    open(cx, ConfigScope::Project, own, None, None)
}

impl Settings {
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

    /// Every place on screen, then the count of files.
    fn cases(&mut self) -> Vec<String> {
        let mut fields: Vec<Heard> = self.heard();
        fields.retain(|it| {
            let is_a_place = it.label.contains("these places ");
            it.role == "TextInput" && (is_a_place || it.label == "Or past files in one step")
        });
        // The places are heard by their number, and the count comes after them.
        fields.sort_by_key(|it| (it.label.starts_with("Or"), it.label.clone()));
        fields.into_iter().map(|it| it.value).collect()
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

    fn written(&self) -> Value {
        self.draft().values["permissions"]["outside_plan"].clone()
    }

    /// Presses Save, and says what is saved after it. A button that is off saves nothing.
    fn saves(&mut self) -> Value {
        self.click("settings-save-btn");
        let (scope, saved) = self.store.read_with(&self.ui, |s, _| {
            let scope = s.active_settings_scope;
            (scope, s.config_editors[&scope].saved_source.clone())
        });
        let saved = scope.form(&saved, &[]).expect("what is saved reads");
        saved.values["permissions"]["outside_plan"].clone()
    }
}

/// What the setting says, what a person does, what the draft says then, and the option and the
/// cases on screen.
type Writing = (
    &'static str,
    Value,
    fn(&mut Settings),
    Value,
    &'static str,
    Vec<&'static str>,
);

/// Each form of the value is written from the control, and read back into it.
#[gpui::test]
fn each_form_of_the_value_is_written_and_read_back(cx: &mut TestAppContext) {
    let forms: Vec<Writing> = vec![
        (
            "goes on",
            json!("never"),
            |s| s.click(GO_ON),
            json!("go_on"),
            GO_ON,
            vec![],
        ),
        (
            "always asks",
            json!("never"),
            |s| s.click(ASK),
            json!("ask"),
            ASK,
            vec![],
        ),
        (
            "stays inside",
            json!("ask"),
            |s| s.click(NEVER),
            json!("never"),
            NEVER,
            vec![],
        ),
        (
            "asks in some places and past some files",
            json!("ask"),
            |s| {
                s.click(SOME);
                s.enter(FIRST, "migrations/**");
                s.click(ADD);
                s.ui.simulate_input(" src/billing/** ");
                s.enter(FILES, "4x");
            },
            json!({ "ask_in": ["migrations/**", "src/billing/**"], "ask_after_files": 4 }),
            SOME,
            vec!["migrations/**", "src/billing/**", "4"],
        ),
        (
            "asks in some places alone",
            json!({ "ask_in": ["migrations/**"], "ask_after_files": 4 }),
            |s| s.enter(FILES, ""),
            json!({ "ask_in": ["migrations/**"] }),
            SOME,
            vec!["migrations/**", ""],
        ),
        (
            "asks past some files alone",
            json!({ "ask_in": ["migrations/**"], "ask_after_files": 4 }),
            |s| s.click("settings-remove-place-0"),
            json!({ "ask_after_files": 4 }),
            SOME,
            vec!["", "4"],
        ),
        (
            "always asks but in some places",
            json!("ask"),
            |s| {
                s.click(ADD);
                s.ui.simulate_input("docs/**");
            },
            json!({ "go_on_in": ["docs/**"] }),
            ASK,
            vec!["docs/**"],
        ),
        (
            "always asks once no place is left out",
            json!({ "go_on_in": ["docs/**"] }),
            |s| s.click("settings-remove-place-0"),
            json!("ask"),
            ASK,
            vec![],
        ),
    ];
    for (what, own, does, value, picked, cases) in forms {
        let mut s = open_project(cx, own);
        does(&mut s);
        assert_eq!(s.written(), value, "{what}");
        assert_eq!(s.saves(), value, "{what}");
        let mut s = open_project(cx, value);
        assert_eq!(s.picked(), [picked], "{what}");
        assert_eq!(s.cases(), cases, "{what}");
    }
}

/// The group has a name, each option says its name and what it says, and the layer says whom it is
/// for and what no option opens.
#[gpui::test]
fn the_group_and_each_option_say_what_they_are(cx: &mut TestAppContext) {
    let mut s = open(cx, ConfigScope::Person, Value::Null, None, None);
    let group = s.hears("settings-ways");
    assert_eq!(
        (group.role.as_str(), group.label.as_str()),
        ("RadioGroup", TITLE)
    );
    for (id, name, says) in [
        (
            GO_ON,
            "Go on and say so",
            "Default\nYou see it on the step, and again before it ships. Changes to existing \
             tests come first.",
        ),
        (SOME, "Ask first in some cases", "It goes on in the rest."),
        (
            ASK,
            "Always ask first",
            "The step waits. Steps that don’t depend on it go on.",
        ),
        (
            NEVER,
            "Stay inside the plan",
            "The step does without it and says so.",
        ),
    ] {
        let option = s.hears(id);
        assert_eq!(option.role, "RadioButton");
        assert_eq!(
            (option.label.as_str(), option.description.as_str()),
            (name, says)
        );
    }
    assert_eq!(s.picked(), [GO_ON]);
    let whom = s.says("settings-leeway-whom");
    assert_eq!(whom.as_deref(), Some("For the runs you start."));
    let locked = s.says("settings-leeway-locked").unwrap();
    assert!(locked.ends_with("a person decides anything that can’t be undone."));
    let status = s.says("settings-leeway-status");
    assert_eq!(status.as_deref(), Some("Not set here"));
    let key = s.says("settings-leeway-key");
    assert_eq!(key.as_deref(), Some("permissions.outside_plan"));
    assert_eq!(s.says(RESET), None);
}

/// What a stricter layer rules out is reached and says why, and nothing picks it: neither the mouse
/// nor a key. It stays so after an edit, before the daemon reads the draft again.
///
/// Reached by: `crates/desktop/src/workspace.rs`, `crates/desktop/src/views/ways.rs`
#[gpui::test]
fn what_a_stricter_layer_rules_out_says_why_and_is_not_picked(cx: &mut TestAppContext) {
    let above = json!({ "go_on_in": ["docs/**"] });
    let mut s = open(cx, ConfigScope::Project, Value::Null, Some(above), None);
    let status = s.says("settings-leeway-status");
    assert_eq!(status.as_deref(), Some("From your organization"));
    assert_eq!(
        s.says("settings-leeway-note").as_deref(),
        Some(ORGANIZATION_ASKS)
    );
    assert_eq!(s.picked(), [ASK]);
    assert!(s.cases().is_empty(), "the places are of the layer above");
    let rules_out = |s: &mut Settings, picked: &str| {
        for id in [GO_ON, SOME] {
            let why = s.hears(id).description;
            assert_eq!(why.lines().last(), Some(ORGANIZATION_ASKS), "{id}");
            s.click(id);
            assert_eq!(s.focused().id, id);
            s.keys("enter space");
            assert_eq!(s.picked(), [picked]);
        }
    };
    rules_out(&mut s, ASK);
    assert!(s.written().is_null());
    s.click(NEVER);
    assert_eq!(s.written(), "never");
    rules_out(&mut s, NEVER);
    assert_eq!(s.written(), "never");
}

/// A person who looks at a project that is stricter than they are reads it in their own settings.
#[gpui::test]
fn a_person_reads_that_the_project_they_look_at_is_stricter(cx: &mut TestAppContext) {
    let mut s = open(cx, ConfigScope::Person, json!("go_on"), None, Some("ask"));
    let note = s.says("settings-leeway-note");
    let stricter = "This project is stricter, and the strictest wins.";
    assert_eq!(note.as_deref(), Some(stricter));
    assert!(!s.hears(GO_ON).description.contains("stricter"));
}

/// An option with no case it needs is on screen and is not a value: the draft keeps the one it had,
/// nothing is saved, and each field says what is missing.
///
/// Reached by: `crates/desktop/src/views/factory_views.rs`, `crates/desktop/src/views/text_input.rs`
#[gpui::test]
fn an_empty_list_is_not_saved_and_the_field_says_what_it_lacks(cx: &mut TestAppContext) {
    let mut s = open_project(cx, json!("ask"));
    s.click(NEVER);
    s.click(SOME);
    assert_eq!(s.picked(), [SOME]);
    let lacks = |s: &mut Settings| {
        assert_eq!(s.says("settings-leeway-needs").as_deref(), Some(NEEDS));
        for name in ["In these places 1", "Or past files in one step"] {
            let mut heard = s.heard().into_iter();
            let field = heard.find(|it| it.label == name).expect(name);
            assert_eq!(field.description, NEEDS, "{name}");
        }
        assert_eq!(s.written(), "never");
        assert_eq!(s.saves(), "ask");
    };
    lacks(&mut s);
    s.enter(FIRST, "  ");
    lacks(&mut s);
    s.enter(FILES, "4");
    assert_eq!(s.says("settings-leeway-needs"), None);
    assert_eq!(s.written(), json!({ "ask_after_files": 4 }));
    s.enter(FILES, "");
    assert_eq!(s.says("settings-leeway-needs").as_deref(), Some(NEEDS));
    assert_eq!(s.saves(), "ask");
    s.click(GO_ON);
    assert_eq!(s.saves(), "go_on", "another option is whole");
}

/// What the draft refuses stays on screen with the reason, beside the option it was written on.
#[gpui::test]
fn what_the_draft_refuses_stays_written_with_the_reason(cx: &mut TestAppContext) {
    let mut s = open_project(cx, json!("ask"));
    s.click(SOME);
    s.enter(FILES, "4");
    s.enter(FILES, "0");
    assert_eq!(s.cases(), ["", "0"]);
    let four = json!({ "ask_after_files": 4 });
    assert_eq!(s.written(), four);
    let why = s.says("settings-leeway-needs").expect("it says why");
    assert!(why.contains("ask_after_files"), "{why}");
    s.click(FIRST);
    s.ui.simulate_input("docs/**");
    assert_eq!(s.written(), four, "the count is still wrong");
    assert_eq!(s.saves(), "ask");
}

#[gpui::test]
fn reset_goes_back_to_what_the_others_say(cx: &mut TestAppContext) {
    let mut s = open_project(cx, json!({ "ask_in": ["migrations/**"] }));
    let status = s.says("settings-leeway-status");
    assert_eq!(status.as_deref(), Some("Set here"));
    assert_eq!(s.says(RESET), Some(format!("Reset {TITLE}")));
    s.click(FIRST);
    s.keys("shift-tab shift-tab");
    assert_eq!(s.focused().id, RESET);
    s.keys("enter");
    assert!(s.written().is_null());
    let status = s.says("settings-leeway-status");
    assert_eq!(status.as_deref(), Some("Not set here"));
    assert_eq!(s.picked(), [GO_ON]);
    assert!(s.cases().is_empty());
    assert_eq!(s.focused().id, GO_ON, "what they pressed is gone");
}

/// Every option and every place is reached, picked, written and left with keys alone, and the
/// places a person wrote come back with their option.
///
/// Reached by: `crates/desktop/src/views/ways.rs`, `crates/desktop/src/views/text_input.rs`
#[gpui::test]
fn the_keyboard_goes_through_every_option_and_every_place(cx: &mut TestAppContext) {
    let own = json!({ "ask_in": ["migrations/**"], "ask_after_files": 4 });
    let mut s = open_project(cx, own.clone());
    s.click(FIRST);
    s.keys("shift-tab");
    assert_eq!(
        s.focused().id,
        SOME,
        "the group is one stop, on what is picked"
    );
    let on = |s: &mut Settings, keys: &str| {
        s.keys(keys);
        let focused = s.focused();
        (focused.id, focused.label)
    };
    assert_eq!(on(&mut s, "tab").1, "In these places 1");
    let removes = on(&mut s, "tab");
    assert_eq!(removes.1, "Remove migrations/**");
    assert_eq!(on(&mut s, "tab").0, ADD);
    assert_eq!(
        on(&mut s, "enter").1,
        "In these places 2",
        "the line it adds"
    );
    s.ui.simulate_input("docs/**");
    let both = json!({ "ask_in": ["migrations/**", "docs/**"], "ask_after_files": 4 });
    assert_eq!(s.written(), both);
    assert_eq!(on(&mut s, "tab").1, "Remove docs/**");
    assert_eq!(
        on(&mut s, "enter").1,
        "In these places 1",
        "the line that is left"
    );
    assert_eq!(s.written(), own);
    assert_eq!(on(&mut s, "tab tab tab").1, "Or past files in one step");

    s.keys("shift-tab shift-tab shift-tab shift-tab");
    assert_eq!(s.focused().id, SOME);
    for id in [ASK, NEVER, GO_ON, SOME, ASK] {
        assert_eq!(on(&mut s, "down").0, id);
        assert_eq!(s.written(), own, "an arrow goes there and picks nothing");
    }
    assert_eq!(on(&mut s, "up").0, SOME);
    assert_eq!(on(&mut s, "home").0, GO_ON);
    assert_eq!(on(&mut s, "end").0, NEVER);
    s.keys("space");
    assert_eq!(s.written(), "never");
    assert_eq!(on(&mut s, "home").0, GO_ON);
    s.keys("enter");
    assert_eq!(s.written(), "go_on");
    assert_eq!(on(&mut s, "down").0, SOME);
    s.keys("enter");
    assert_eq!(s.focused().id, SOME, "a pick leaves them there");
    assert_eq!(s.written(), own, "with the places they had");
    assert_eq!(s.cases(), ["migrations/**", "4"]);
}

/// Another layer has its own value and its own unfinished one.
///
/// Reached by: `crates/desktop/src/views/factory_views.rs`
#[gpui::test]
fn what_is_unfinished_in_a_layer_waits_there(cx: &mut TestAppContext) {
    let mut s = open_project(cx, json!("ask"));
    s.click(SOME);
    s.enter(FIRST, "  ");
    s.store.update(&mut s.ui, |store, cx| {
        store.edit_config_draft(ConfigScope::Person, source_saying(&json!("never")));
        cx.notify();
    });
    s.click("settings-scope-person");
    assert_eq!(s.picked(), [NEVER]);
    s.click("settings-scope-project");
    assert_eq!(s.picked(), [SOME]);
    assert_eq!(s.says("settings-leeway-needs").as_deref(), Some(NEEDS));
    assert_eq!(s.written(), "ask");
}

/// Nothing is cut and nothing is over something else, from a wide window to the smallest one: the
/// options stand beside what they are about, and under it where both do not fit.
#[gpui::test]
fn every_width_has_all_of_it_with_nothing_over_something_else(cx: &mut TestAppContext) {
    const PAIR: [&str; 2] = ["settings-place-0", "settings-remove-place-0"];
    let own = json!({ "ask_in": ["migrations/**", "src/billing/**"], "ask_after_files": 4 });
    let mut s = open(cx, ConfigScope::Project, own, None, None);
    for width in [1440., 1024., 760.] {
        s.ui.simulate_resize(gpui::size(px(width), px(1110.)));
        // One frame measures the pane and the next one is laid in it.
        s.ui.update(|window, _| window.refresh());
        s.ui.run_until_parked();
        let mut at = |id: &'static str| {
            let bounds = s.ui.debug_bounds(id);
            bounds.unwrap_or_else(|| panic!("Missing {id} at {width}"))
        };
        let whole = at("settings-leeway");
        assert!(whole.right() <= px(width), "{width}");
        let mut above = None;
        for id in [GO_ON, SOME, FIRST, SECOND, ADD, FILES, ASK, NEVER] {
            let here = at(id);
            assert!(
                here.left() >= whole.left() && here.right() <= whole.right(),
                "{id}"
            );
            if let Some(above) = above {
                assert!(here.top() >= above, "{id} at {width}");
            }
            above = Some(here.bottom());
        }
        let [place, removes] = PAIR.map(&mut at);
        assert!(place.right() <= removes.left(), "{width}");
        assert!(
            place.size.width >= px(180.),
            "a place reads at {width}: {place:?}"
        );
    }
}

/// A window too short for all of it scrolls to what a person goes to, with the keys or by adding a
/// place, so nobody writes where they do not see.
///
/// Reached by: `crates/desktop/src/views/ways.rs`,
/// `crates/desktop/src/views/factory_views/settings.rs`
#[gpui::test]
fn a_short_window_shows_what_a_person_goes_to(cx: &mut TestAppContext) {
    let mut s = open_project(cx, json!({ "ask_in": ["migrations/**"] }));
    s.ui.simulate_resize(gpui::size(px(760.), px(520.)));
    let shows = |s: &mut Settings, id: &'static str| {
        // One frame scrolls the page and the next one is laid in it.
        s.ui.update(|window, _| window.refresh());
        s.ui.run_until_parked();
        let page = s.ui.debug_bounds("settings-body").expect("the page");
        let here = s.ui.debug_bounds(id).expect(id);
        assert!(
            page.top() <= here.top() && here.bottom() <= page.bottom(),
            "{id} at {here:?} in {page:?}"
        );
    };
    let here = s.ui.debug_bounds(NEVER).expect("the last option");
    let page = s.ui.debug_bounds("settings-body").expect("the page");
    assert!(
        here.top() > page.bottom(),
        "it does not fit without scrolling"
    );
    s.click(SOME);
    for (key, id) in [("end", NEVER), ("home", GO_ON), ("up", NEVER), ("up", ASK)] {
        s.keys(key);
        assert_eq!(s.focused().id, id);
        shows(&mut s, id);
    }
    s.keys("home down tab tab tab");
    assert_eq!(s.focused().id, ADD);
    shows(&mut s, ADD);
    s.keys("enter");
    s.ui.simulate_input("docs/**");
    shows(&mut s, SECOND);
    s.keys("tab tab enter");
    s.ui.simulate_input("src/billing/**");
    shows(&mut s, "settings-place-2");
    s.keys("tab tab tab");
    assert_eq!(s.focused().label, "Or past files in one step");
    shows(&mut s, FILES);
}
