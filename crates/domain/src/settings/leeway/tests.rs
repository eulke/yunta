use serde_json::json;

use super::*;
use crate::config::{parse_config, ConfigLayer};
use crate::settings::{layered_form, ConfigEdit};

const PATH: &str = "permissions.outside_plan";

fn choice(written: &str) -> OutsidePlan {
    written.parse().unwrap()
}

/// What the layer of `scope` says, as its file has it.
fn source(said: &str) -> String {
    match said {
        "" => String::new(),
        said => format!("permissions: {{ outside_plan: {said} }}\n"),
    }
}

fn layer(scope: ConfigScope, said: &str) -> ConfigLayer {
    parse_config(&source(said), scope).unwrap()
}

/// The control of the layer of `scope` that says `own`, under `above` and with what the project
/// says when a person edits theirs.
fn control(
    scope: ConfigScope,
    own: &str,
    above: &[(ConfigScope, &str)],
    project: Option<&str>,
) -> LeewaySetting {
    let above = above.iter().map(|(scope, said)| layer(*scope, said));
    let project = project.map(choice);
    let above = above.collect();
    let form = layered_form(&source(own), scope, &[], above, project.as_ref(), |_| {}).unwrap();
    let mut fields = form.fields.into_iter();
    let field = fields.find(|field| field.path.join(".") == PATH).unwrap();
    assert!(fields.all(|other| other.leeway.is_none()));
    field.leeway.unwrap()
}

fn picked(control: &LeewaySetting) -> Vec<&str> {
    let picked = control.options.iter().filter(|option| option.picked);
    picked.map(|option| option.name.as_str()).collect()
}

#[test]
fn a_layer_says_whom_it_is_for_and_what_no_choice_opens() {
    for (scope, whom) in [
        (ConfigScope::Person, "For the runs you start."),
        (ConfigScope::Project, "For every run of this project."),
        (
            ConfigScope::Organization,
            "For every project. The others can only be stricter.",
        ),
    ] {
        let control = control(scope, "", &[], None);
        assert_eq!(control.whom, whom);
        assert_eq!(
            control.locked,
            "Whatever you pick, the plan’s proofs and your project’s judges stay locked, and a \
             person decides anything that can’t be undone."
        );
    }
}

/// Where what holds in a layer comes from, and who is stricter than it.
///
/// Reached by: `crates/domain/src/settings.rs`
#[test]
fn a_layer_says_whether_it_is_set_here_and_who_is_stricter() {
    use ConfigScope::{Machine, Organization, Person, Project};
    let floor = |whose: &str, label: &str| {
        Some(format!(
            "Your {whose} picked “{label}”. Here you can only be stricter."
        ))
    };
    let beside = |whose: &str| Some(format!("{whose} is stricter, and the strictest wins."));
    let (go_on, ask, never) = (
        "Go on and say so",
        "Always ask first",
        "Stay inside the plan",
    );
    let personal = || beside("Your personal setting");
    for (scope, own, above, project, status, note, holds) in [
        (Person, "", &[][..], None, "Not set here", None, go_on),
        (Project, "ask", &[], None, "Set here", None, ask),
        (
            Project,
            "",
            &[(Organization, "go_on")],
            None,
            "From your organization",
            None,
            go_on,
        ),
        (
            Project,
            "",
            &[(Organization, "ask")],
            None,
            "From your organization",
            floor("organization", ask),
            ask,
        ),
        (
            Person,
            "never",
            &[(Machine, "ask"), (Organization, "go_on")],
            None,
            "Set here",
            floor("machine", ask),
            never,
        ),
        (
            Person,
            "",
            &[(Machine, "ask")],
            None,
            "From your machine",
            floor("machine", ask),
            ask,
        ),
        // What a person picked for themselves is not above their project, and it still counts.
        (
            Project,
            "",
            &[(Person, "ask")],
            None,
            "Not set here",
            personal(),
            go_on,
        ),
        (
            Project,
            "ask",
            &[(Person, "never")],
            None,
            "Set here",
            personal(),
            ask,
        ),
        (
            Project,
            "never",
            &[(Person, "ask")],
            None,
            "Set here",
            None,
            never,
        ),
        (
            Person,
            "",
            &[],
            Some("ask"),
            "Not set here",
            beside("This project"),
            go_on,
        ),
        (Person, "ask", &[], Some("ask"), "Set here", None, ask),
        (
            Person,
            "{ go_on_in: [docs/**] }",
            &[],
            Some("ask"),
            "Set here",
            beside("This project"),
            ask,
        ),
        (
            Person,
            "",
            &[(Organization, "ask")],
            Some("never"),
            "From your organization",
            floor("organization", ask),
            ask,
        ),
    ] {
        let told = control(scope, own, above, project);
        let case = format!("{scope:?} {own:?} {above:?} {project:?}");
        assert_eq!(told.status, status, "{case}");
        assert_eq!(told.note, note, "{case}");
        assert_eq!(picked(&told), [holds], "{case}");
        let reset = (!own.is_empty()).then_some("Reset");
        assert_eq!(told.reset.as_deref(), reset, "{case}");
    }
}

/// Everything the control shows with nothing set, word by word.
#[test]
fn the_options_bring_every_word_of_the_control() {
    let control = control(ConfigScope::Project, "", &[], None);
    let list = |key: &str, title: &str, opens: Option<&str>| {
        let mut list = json!({
            "key": key, "title": title, "example": "docs/**", "add": "Add a place",
            "remove": "Remove",
        });
        if let Some(opens) = opens {
            list["opens"] = json!(opens);
        }
        list
    };
    let says = "You see it on the step, and again before it ships. Changes to existing tests come \
                first.";
    assert_eq!(
        serde_json::to_value(&control.options).unwrap(),
        json!([
            {
                "key": "go_on", "name": "Go on and say so", "says": says, "tag": "Default",
                "picked": true, "value": "go_on",
            },
            {
                "key": "ask_in_some_cases", "name": "Ask first in some cases",
                "says": "It goes on in the rest.",
                "needs": "Name a place or a number of files.",
                "places": list("ask_in", "In these places", None),
                "files": {
                    "key": "ask_after_files", "before": "Or past", "after": "files in one step",
                },
            },
            {
                "key": "ask", "name": "Always ask first",
                "says": "The step waits. Steps that don’t depend on it go on.",
                "value": "ask",
                "places": list(
                    "go_on_in", "Except in these places", Some("Except in some places"),
                ),
            },
            {
                "key": "never", "name": "Stay inside the plan",
                "says": "The step does without it and says so.", "value": "never",
            },
        ])
    );
}

/// The places and the count of this layer are in its lists, and what is above it is only told.
#[test]
fn the_cases_set_here_are_in_the_lists_and_the_ones_above_are_said() {
    let some = "{ ask_in: [migrations/**, src/billing/**], ask_after_files: 4 }";
    let here = control(ConfigScope::Project, some, &[], None);
    let option = &here.options[1];
    assert_eq!(option.value, Some(choice(some)));
    assert_eq!(option.says, "It goes on in the rest.");
    let places = &option.places.as_ref().unwrap().places;
    assert_eq!(json!(places), json!(["migrations/**", "src/billing/**"]));
    assert_eq!(option.files.as_ref().unwrap().most, Some(4));

    let above = [(ConfigScope::Organization, some)];
    let above = control(ConfigScope::Project, "", &above, None);
    let option = &above.options[1];
    assert!(option.picked);
    assert_eq!(option.value, None, "nothing to write until it has a case");
    assert_eq!(
        option.says,
        "In migrations/** and src/billing/**. Past 4 files in one step. It goes on in the rest."
    );
    assert!(option.places.as_ref().unwrap().places.is_empty());

    let except = "{ go_on_in: [docs/**] }";
    let here = control(ConfigScope::Person, except, &[], None);
    let option = &here.options[2];
    assert_eq!(option.value, Some(choice(except)));
    assert_eq!(
        json!(option.places.as_ref().unwrap().places),
        json!(["docs/**"])
    );
}

/// What an option writes is read back as that option, and what one blocks the form refuses with the
/// same words.
///
/// Reached by: `crates/domain/src/settings.rs`
#[test]
fn what_an_option_writes_is_read_back_and_what_it_blocks_is_refused() {
    let organization = layer(ConfigScope::Organization, "{ ask_in: [migrations/**] }");
    let write = |value: &OutsidePlan| {
        let edit = ConfigEdit::Set {
            path: PATH.split('.').map(str::to_owned).collect(),
            value: json!(value),
        };
        let above = vec![organization.clone()];
        let form = layered_form("", ConfigScope::Project, &[edit], above, None, |_| {})?;
        let mut fields = form.fields.into_iter();
        let field = fields.find(|field| field.path.join(".") == PATH);
        Ok::<_, String>(field.unwrap().leeway.unwrap())
    };
    let above = [(ConfigScope::Organization, "{ ask_in: [migrations/**] }")];
    let control = control(ConfigScope::Project, "", &above, None);
    for option in &control.options {
        let Some(value) = &option.value else {
            continue;
        };
        match (&option.blocked, write(value)) {
            (Some(why), Err(refused)) => assert_eq!(why, &refused),
            (None, Ok(written)) => assert_eq!(picked(&written), [&option.name]),
            (blocked, written) => panic!("{}: {blocked:?} and {written:?}", option.name),
        }
    }
    let blocked = control
        .options
        .iter()
        .filter(|option| option.blocked.is_some());
    assert_eq!(blocked.count(), 1, "only the one that asks nothing");
}
