use std::collections::BTreeSet;

use proptest::prelude::*;
use serde_json::{json, Value};

use super::leeway::{AsksAlways, Closed};
use super::*;
use crate::config::{parse_config, resolve_layers, AskPolicy};
use crate::fold::RunState;
use crate::id::NodeId;
use crate::workflow::{parse_workflow, NodeKind};

fn plan(written: &str) -> OutsidePlan {
    written.parse().unwrap_or_else(|e| panic!("{written}: {e}"))
}

fn files(paths: &[&str]) -> Vec<String> {
    paths.iter().map(ToString::to_string).collect()
}

fn taken(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(ToString::to_string).collect()
}

fn leeway(said: &[(Whose, &str)]) -> Leeway {
    let said = said.iter().map(|(whose, written)| (*whose, plan(written)));
    Leeway {
        in_force: said.collect(),
        ..Leeway::default()
    }
}

/// The one step of the workflows here.
fn work() -> NodeId {
    NodeId::parse("work").unwrap()
}

const EACH: [&str; 5] = [
    "go_on",
    "{ ask_in: [migrations/**], ask_after_files: 4 }",
    "ask",
    "{ go_on_in: [docs/**] }",
    "never",
];

#[test]
fn every_form_is_read_and_written_the_same_on_every_way_in() {
    for (written, shortest, wire) in [
        ("go_on", "go_on", json!("go_on")),
        ("\"go_on\"", "go_on", json!("go_on")),
        ("ask", "ask", json!("ask")),
        ("never", "never", json!("never")),
        (
            "{ask_in: [migrations/**]}",
            "{ ask_in: [migrations/**] }",
            json!({"ask_in": ["migrations/**"]}),
        ),
        (
            "ask_after_files: 4",
            "{ ask_after_files: 4 }",
            json!({"ask_after_files": 4}),
        ),
        (
            "ask_after_files: 4\nask_in:\n  - migrations/**\n  - .github/**\n",
            "{ ask_in: [migrations/**, .github/**], ask_after_files: 4 }",
            json!({"ask_in": ["migrations/**", ".github/**"], "ask_after_files": 4}),
        ),
        (
            "{\"go_on_in\":[\"docs/**\"]}",
            "{ go_on_in: [docs/**] }",
            json!({"go_on_in": ["docs/**"]}),
        ),
        // The two the shortest text turns into another.
        ("{ go_on_in: [] }", "ask", json!("ask")),
        (
            "{ ask_in: [], ask_after_files: 4 }",
            "{ ask_after_files: 4 }",
            json!({"ask_after_files": 4}),
        ),
    ] {
        let read = plan(written);
        assert_eq!(read.to_string(), shortest, "{written}");
        assert_eq!(serde_json::to_value(&read).unwrap(), wire, "{written}");
        assert_eq!(plan(shortest), read, "{written}");
        assert_eq!(serde_json::from_value::<OutsidePlan>(wire).unwrap(), read);
    }
    assert_eq!(OutsidePlan::default(), plan("go_on"));
}

#[test]
fn every_wrong_form_is_refused_at_its_place_with_the_forms_there_are() {
    for (written, line, col, reason) in [
        ("maybe", 1, 1, "`outside_plan` has no choice `maybe`"),
        ("rules", 1, 1, "has no choice `rules`"),
        ("null", 1, 1, "`outside_plan` is empty"),
        ("", 1, 1, "cannot be read"),
        ("true", 1, 1, "one word or the cases between braces"),
        ("4", 1, 1, "one word or the cases between braces"),
        ("[docs/**]", 1, 1, "one word or the cases between braces"),
        ("{}", 1, 1, "names no case to ask in"),
        ("{ ask_in: [] }", 1, 1, "names no case to ask in"),
        ("{ ask_in: [a], mode: ask }", 1, 16, "has no key `mode`"),
        (
            "{ ask_in: [a], go_on_in: [b] }",
            1,
            3,
            "`go_on_in` asks everywhere but in its places, and `ask_in`",
        ),
        (
            "{ go_on_in: [b], ask_after_files: 2 }",
            1,
            18,
            "and `ask_after_files` goes on",
        ),
        (
            "{ ask_in: docs }",
            1,
            11,
            "`ask_in` is a list of places between brackets",
        ),
        (
            "{ go_on_in: [4] }",
            1,
            14,
            "a place of `go_on_in` is a path",
        ),
        ("{ ask_in: [a, ''] }", 1, 15, "a place is empty"),
        (
            "ask_in:\n  - docs/**\n  - ../other\n",
            3,
            5,
            "`../other` leaves the project",
        ),
        ("{ ask_in: [/etc/**] }", 1, 12, "leaves the project"),
        (
            "{ go_on_in: [\"src/{a\"] }",
            1,
            14,
            "`src/{a` is not a path pattern",
        ),
        (
            "{ ask_after_files: 0 }",
            1,
            20,
            "a count of files, 1 or more",
        ),
        (
            "{ ask_after_files: -1 }",
            1,
            20,
            "a count of files, 1 or more",
        ),
        (
            "{ ask_after_files: 1.5 }",
            1,
            20,
            "a count of files, 1 or more",
        ),
        (
            "{ ask_after_files: 4294967296 }",
            1,
            20,
            "a count of files, 1 or more",
        ),
        ("{ ask_in: [a", 2, 1, "`outside_plan` cannot be read"),
    ] {
        let refused = written.parse::<OutsidePlan>().unwrap_err();
        assert!(
            refused.message.contains(reason),
            "{written:?}: {}",
            refused.message
        );
        assert!(refused.message.contains(FORMS), "{written:?}");
        assert_eq!((refused.line, refused.col), (line, col), "{written:?}");
    }
    let on_the_wire = serde_json::from_value::<OutsidePlan>(json!({"ask_in": ["../x"]}));
    let reason = on_the_wire.unwrap_err().to_string();
    assert!(reason.contains("`../x` leaves the project"), "{reason}");
    assert!(reason.contains(FORMS), "{reason}");
}

#[test]
fn a_place_yaml_would_read_as_something_else_is_written_between_quotes() {
    let odd = [
        "*.sql", "a b/**", "true", "null", "8", "{a,b}/**", "año/**", "ab: c", "[ab]/x", "-x",
        "no", "a#b", ".5", "\"q\"",
    ];
    let read: OutsidePlan = serde_json::from_value(json!({ "ask_in": odd })).unwrap();
    let written = read.to_string();
    for place in odd {
        assert!(written.contains(&Value::from(place).to_string()), "{place}");
    }
    assert_eq!(plan(&written), read);
}

#[test]
fn each_choice_answers_for_one_file() {
    let answers = |said: &str, file: &str, already: &[&str]| {
        leeway(&[(Whose::Person, said)]).verdict(&files(&[file]), &taken(already))
    };
    let some = "{ ask_in: [migrations/**], ask_after_files: 2 }";
    for (said, file, already, verdict) in [
        ("go_on", "src/a.rs", &[][..], Verdict::LetIn),
        (some, "src/a.rs", &[], Verdict::LetIn),
        (some, "migrations/1.sql", &[], Verdict::Ask),
        (some, "src/a.rs", &["x"], Verdict::LetIn),
        (some, "src/a.rs", &["x", "y"], Verdict::Ask),
        // A file it already took is not one more.
        (some, "x", &["x", "y"], Verdict::LetIn),
        (
            "{ ask_after_files: 2 }",
            "migrations/1.sql",
            &[],
            Verdict::LetIn,
        ),
        ("ask", "src/a.rs", &[], Verdict::Ask),
        ("{ go_on_in: [docs/**] }", "docs/a.md", &[], Verdict::LetIn),
        ("{ go_on_in: [docs/**] }", "src/a.rs", &[], Verdict::Ask),
        ("never", "src/a.rs", &[], Verdict::DoWithout),
    ] {
        assert_eq!(answers(said, file, already), verdict, "{said}: {file}");
    }
    let nobody = Leeway::default();
    let one = files(&["src/a.rs"]);
    assert_eq!(nobody.verdict(&one, &taken(&[])), Verdict::LetIn);
}

#[test]
fn a_request_for_several_files_gets_the_strictest_answer() {
    let asks = |said: &str, paths: &[&str]| {
        leeway(&[(Whose::Person, said)]).verdict(&files(paths), &taken(&[]))
    };
    let only_docs = "{ go_on_in: [docs/**] }";
    assert_eq!(asks(only_docs, &["docs/a", "docs/b"]), Verdict::LetIn);
    assert_eq!(asks(only_docs, &["docs/a", "src/b"]), Verdict::Ask);
    assert_eq!(asks("{ ask_after_files: 2 }", &["a", "b"]), Verdict::LetIn);
    assert_eq!(
        asks("{ ask_after_files: 2 }", &["a", "b", "c"]),
        Verdict::Ask
    );
    assert_eq!(asks("go_on", &["src/b", ".git/x"]), Verdict::Closed);
}

/// Nobody can count what a directory holds, nor tell what is in it.
#[test]
fn a_directory_is_asked_about_unless_every_file_of_it_goes() {
    let (goes, asks, without) = (Verdict::LetIn, Verdict::Ask, Verdict::DoWithout);
    for (said, path, answer) in [
        ("go_on", "web/", goes),
        ("{ ask_after_files: 9 }", "web/", asks),
        ("{ ask_in: [docs/**] }", "web/", asks),
        ("{ go_on_in: [web/**] }", "web/", goes),
        ("{ go_on_in: [web/a/**] }", "web/", asks),
        ("never", "web/", without),
        // One file, whatever its name reads as.
        ("{ ask_after_files: 9 }", "web/[ab].ts", goes),
        ("{ ask_in: [docs/**] }", "web/{a,b}/c.ts", goes),
        ("{ ask_in: [\"web/**/*.ts\"] }", "web/[ab].ts", asks),
        ("{ go_on_in: [\"web/**/*.ts\"] }", "web/[ab].ts", goes),
    ] {
        let answered = leeway(&[(Whose::Person, said)]).verdict(&files(&[path]), &taken(&[]));
        assert_eq!(answered, answer, "{said}: {path}");
    }
}

/// What is written in the settings of a person's tools runs later as the person.
/// Reached by: `crates/domain/src/protected.rs`
#[test]
fn a_setting_of_a_tool_is_asked_about_unless_a_place_names_it() {
    let anywhere = "{ go_on_in: [\"**\"] }";
    let named = "{ go_on_in: [.vscode/**] }";
    for (said, file, verdict) in [
        ("go_on", ".vscode/launch.json", Verdict::Ask),
        ("go_on", "web/.Claude/settings.json", Verdict::Ask),
        ("go_on", "{src,.vscode}/**", Verdict::Ask),
        ("{ ask_in: [docs/**] }", ".envrc", Verdict::Ask),
        (anywhere, ".envrc", Verdict::Ask),
        (named, ".vscode/launch.json", Verdict::LetIn),
        (named, "web/.vscode/launch.json", Verdict::Ask),
        ("never", ".envrc", Verdict::DoWithout),
    ] {
        let answer = leeway(&[(Whose::Person, said)]);
        let answer = answer.verdict(&files(&[file]), &taken(&[]));
        assert_eq!(answer, verdict, "{said}: {file}");
    }
}

/// A box has open from the start what these places name, so none is a place where the step would
/// ask.
#[test]
fn a_step_goes_on_by_itself_in_the_places_that_one_names_and_nobody_asks_about() {
    let named = (Whose::Person, "{ go_on_in: [.zed/**] }");
    for (other, goes_on) in [
        ("go_on", true),
        ("{ ask_in: [migrations/**], ask_after_files: 4 }", true),
        ("{ ask_in: [.zed] }", false),
        ("{ ask_in: [\"**\"] }", false),
        ("{ go_on_in: [docs/**, .zed] }", true),
        ("{ go_on_in: [docs/**] }", false),
        ("ask", false),
        ("never", false),
    ] {
        let mut step = leeway(&[named, (Whose::Project, other)]);
        let places: &[&str] = if goes_on { &[".zed/**"] } else { &[] };
        let found = step.goes_on_in();
        assert!(
            places.iter().all(|place| found.iter().any(|p| p == place)),
            "{other}: {found:?}"
        );
        assert_eq!(found.is_empty(), !goes_on, "{other}: {found:?}");
        step.asks_always = Some(AsksAlways::Settings);
        assert!(step.goes_on_in().is_empty(), "{other}");
    }
    assert!(leeway(&[(Whose::Person, "go_on")]).goes_on_in().is_empty());
}

const FILES: [&str; 14] = [
    "src/a.rs",
    "src/b.rs",
    "docs/a.md",
    "docs/deep/b.md",
    "migrations/1.sql",
    "Cargo.toml",
    "docs/",
    "src/**",
    "AGENTS.md",
    "secret/key",
    "tests/judge.rs",
    ".git/config",
    ".vscode/tasks.json",
    "web/.envrc",
];
/// Those of [`FILES`] that are settings of a person's tools.
const SETTINGS: [&str; 2] = [".vscode/tasks.json", "web/.envrc"];
const PLACES: [&str; 7] = [
    ".vscode/**",
    "src/**",
    "docs",
    "docs/*.md",
    "**/*.sql",
    "Cargo.toml",
    "**",
];

fn any_places() -> impl Strategy<Value = Vec<PathPattern>> {
    let place = prop::sample::select(PLACES.to_vec());
    prop::collection::vec(place.prop_map(|p| PathPattern::parse(p).unwrap()), 0..3)
}

/// One that asks in some cases, or goes on when it has none.
fn any_cases() -> impl Strategy<Value = OutsidePlan> {
    let count = prop::option::of((1..5_u32).prop_map(|n| NonZeroU32::new(n).unwrap()));
    (any_places(), count).prop_map(|(ask_in, after)| {
        Cases::new(ask_in, after).map_or(OutsidePlan::GoOn, OutsidePlan::AskSome)
    })
}

fn any_choice() -> impl Strategy<Value = OutsidePlan> {
    prop_oneof![
        Just(OutsidePlan::GoOn),
        any_cases(),
        any_places().prop_map(|go_on_in| OutsidePlan::Ask { go_on_in }),
        Just(OutsidePlan::Never),
    ]
}

fn any_files() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(prop::sample::select(FILES.to_vec()), 1..5)
        .prop_map(|paths| files(&paths))
}

proptest! {
    /// Reached by: `crates/domain/src/config.rs`, `crates/domain/src/path_pattern.rs`
    #[test]
    fn no_order_of_layers_changes_an_answer_and_no_layer_loosens_one(
        said in prop::collection::vec(any_choice(), 0..6),
        more in any_choice(),
        turn in 0..6_usize,
        asked in any_files(),
        already in any_files(),
        asks_always in any::<bool>(),
    ) {
        let closed = Closed(files(&["secret/**", "tests/judge.rs"]));
        let already: BTreeSet<String> = already.into_iter().collect();
        let answer = |layers: &[OutsidePlan]| {
            let in_force = layers.iter().map(|said| (Whose::Project, said.clone())).collect();
            let asks_always = asks_always.then_some(AsksAlways::Settings);
            Leeway { closed: closed.clone(), asks_always, in_force }.verdict(&asked, &already)
        };
        let first = answer(&said);

        let mut turned = said.clone();
        turned.rotate_left(turn.min(said.len()));
        prop_assert_eq!(answer(&turned), first);
        turned.reverse();
        prop_assert_eq!(answer(&turned), first);

        let twice = [said.clone(), said.clone()].concat();
        prop_assert_eq!(answer(&twice), first);

        let one_more = [said.clone(), vec![more.clone()]].concat();
        // Only the place that names a setting of a person's tools opens it, whoever says it.
        let mut settings = asked.iter().filter(|file| SETTINGS.contains(&file.as_str()));
        let of_a_tool = settings.next().is_some();
        let names_one = matches!(&more, OutsidePlan::Ask { go_on_in }
            if go_on_in.iter().any(|place| place.as_str() == ".vscode/**"));
        prop_assert!(answer(&one_more) >= first || (of_a_tool && names_one));
        // Joined, they answer the stricter of the two, and never something neither says.
        prop_assert!(of_a_tool || answer(&one_more) == first.max(answer(&[more])));
    }

    /// Reached by: `crates/domain/src/yaml.rs`, `crates/domain/src/path_pattern.rs`
    #[test]
    fn any_choice_reads_back_from_its_text_and_from_the_wire(said in any_choice()) {
        prop_assert_eq!(&plan(&said.to_string()), &said);
        let wire = serde_json::to_value(&said).unwrap();
        prop_assert_eq!(serde_json::from_value::<OutsidePlan>(wire).unwrap(), said);
    }

    /// The text of the value in force leaves out a choice only when the rest answer for it.
    #[test]
    fn the_value_in_force_answers_as_all_the_layers_do(
        organization in prop::option::of(any_choice()),
        person in prop::option::of(any_choice()),
        project in prop::option::of(any_choice()),
        asked in any_files(),
        already in any_files(),
    ) {
        let layers = OutsidePlanLayers { machine: None, organization, person, project };
        let already: BTreeSet<String> = already.into_iter().collect();
        let answer = |in_force| {
            Leeway { in_force, ..Leeway::default() }.verdict(&asked, &already)
        };
        let shown = layers.in_force();
        let shown = shown.split(" and ").map(|said| (Whose::Project, plan(said))).collect();
        prop_assert_eq!(answer(shown), answer(InForce::of(&layers, None, None, None)));
    }

    /// What a person reads as the one in force is what a step does. Two who name places in opposite
    /// ways are left out: no form writes both.
    #[test]
    fn the_one_choice_a_person_reads_answers_as_all_of_them(
        // Mostly cases, because only theirs are joined into one.
        said in prop::collection::vec(prop_oneof![4 => any_cases(), 1 => any_choice()], 0..5),
        asks_always in prop::bool::weighted(0.2),
        asked in any_files(),
        already in any_files(),
    ) {
        let count = |choice| said.iter().filter(|said| said.choice() == choice).count();
        let strictest = said.iter().map(OutsidePlan::choice).max();
        let mixed = strictest == Some(Choice::Ask)
            && !asks_always
            && (count(Choice::Ask) > 1 || count(Choice::AskSome) > 0);
        prop_assume!(!mixed);
        let already: BTreeSet<String> = already.into_iter().collect();
        let all = Leeway {
            closed: Closed::default(),
            asks_always: asks_always.then_some(AsksAlways::Settings),
            in_force: said.into_iter().map(|said| (Whose::Project, said)).collect(),
        };
        let one = Leeway {
            in_force: [(Whose::Project, all.as_one())].into_iter().collect(),
            ..Leeway::default()
        };
        prop_assert_eq!(
            one.verdict(&asked, &already),
            all.verdict(&asked, &already)
        );
    }

    /// Whatever anybody said before, a choice nobody refuses is the one in force once it is picked.
    /// The one that already is can always stay.
    #[test]
    fn a_choice_that_can_be_picked_is_what_the_step_goes_by(
        machine in prop::option::of(any_choice()),
        organization in prop::option::of(any_choice()),
        project in prop::option::of(any_choice()),
        asks_always in any::<bool>(),
    ) {
        let layers = OutsidePlanLayers { machine, organization, person: None, project };
        let leeway = Leeway {
            closed: Closed::default(),
            asks_always: asks_always.then_some(AsksAlways::Workflow),
            in_force: InForce::of(&layers, None, None, None),
        };
        prop_assert_eq!(leeway.refusal(&leeway.as_one()), None);
        let some = leeway.cases().map(OutsidePlan::AskSome);
        let bare = [plan("go_on"), plan("ask"), plan("never")];
        for value in bare.into_iter().chain(some) {
            if leeway.refusal(&value).is_none() {
                prop_assert_eq!(leeway.picking(value.clone()).as_one(), value);
            }
        }
    }
}

#[test]
fn several_choices_read_as_the_strictest_with_what_each_adds_to_it() {
    let layers = |said: &[&str]| {
        let said: Vec<_> = said.iter().map(|said| (Whose::Project, *said)).collect();
        leeway(&said)
    };
    for (said, one) in [
        (&[][..], "go_on"),
        (&["go_on", "{ ask_in: [a/**] }"], "{ ask_in: [a/**] }"),
        (
            &[
                "{ ask_in: [a/**], ask_after_files: 9 }",
                "{ ask_in: [b, a/**], ask_after_files: 4 }",
            ],
            "{ ask_in: [a/**, b], ask_after_files: 4 }",
        ),
        (
            &["{ go_on_in: [docs/**] }", "{ ask_after_files: 4 }"],
            "{ go_on_in: [docs/**] }",
        ),
        // A place stays while everybody who asks lets a step go on there.
        (
            &[
                "{ go_on_in: [docs/**, src] }",
                "{ go_on_in: [docs/api/**] }",
            ],
            "{ go_on_in: [docs/api/**] }",
        ),
        (&["{ go_on_in: [docs/**] }", "ask"], "ask"),
        (
            &["{ go_on_in: [docs/**, src] }", "{ ask_in: [docs/**] }"],
            "{ go_on_in: [src] }",
        ),
        (
            &["{ go_on_in: [docs/**] }", "never", "{ ask_in: [a] }"],
            "never",
        ),
    ] {
        assert_eq!(layers(said).as_one(), plan(one), "{said:?}");
    }
    let some = layers(&["never", "{ ask_in: [a] }"]).cases();
    assert_eq!(
        some.map(OutsidePlan::AskSome),
        Some(plan("{ ask_in: [a] }"))
    );
}

/// `ask: always` asks for what a step would take. It does not open what somebody said to do
/// without: a workflow would loosen its organization.
#[test]
fn a_step_that_always_asks_asks_for_what_it_would_take() {
    let workflow = |ask: &str| {
        let text = format!(
            "version: 1\ndefaults: {{ {} }}\nnodes:\n  work: {{ kind: agent, prompt: x, {} }}\n",
            if ask == "defaults" { "ask: always" } else { "" },
            if ask == "node" {
                "ask: always, permissions: edit, scope: [src/**]"
            } else {
                "permissions: edit, scope: [src/**]"
            },
        );
        parse_workflow(&text).unwrap()
    };
    let file = files(&["docs/a.md"]);
    for (said, alone, always) in [
        ("go_on", Verdict::LetIn, Verdict::Ask),
        (EACH[1], Verdict::LetIn, Verdict::Ask),
        ("ask", Verdict::Ask, Verdict::Ask),
        (EACH[3], Verdict::LetIn, Verdict::Ask),
        ("never", Verdict::DoWithout, Verdict::DoWithout),
    ] {
        let mut state = RunState::default();
        state.config.permissions.outside_plan.person = Some(plan(said));
        let answer = |state: &RunState, ask: &str| {
            let workflow = workflow(ask);
            Leeway::of(state, &workflow, &work(), None, &[]).verdict(&file, &taken(&[]))
        };
        assert_eq!(answer(&state, "nobody"), alone, "{said}");
        assert_eq!(answer(&state, "node"), always, "{said}");
        assert_eq!(answer(&state, "defaults"), always, "{said}");
        state.config.default_ask = AskPolicy::Always;
        assert_eq!(answer(&state, "nobody"), always, "{said}");
    }
}

/// Reached by: `crates/domain/src/path_pattern.rs`
#[test]
fn no_choice_opens_what_is_closed_to_everybody() {
    let mut state = RunState::default();
    state.config.permissions.paths_deny = files(&["infra/**"]);
    state.config.permissions.org_paths_deny = files(&["billing"]);
    state.config.judges = files(&["tests/judge.rs"]);
    let proofs = files(&["tests/new_proof.rs"]);
    let workflow =
        parse_workflow("version: 1\nnodes:\n  work: { kind: tasks, plan: plan.tasks }\n");
    let workflow = workflow.unwrap();
    for said in EACH {
        state.config.permissions.outside_plan.person = Some(plan(said));
        let step = Leeway::of(&state, &workflow, &work(), None, &proofs);
        for file in [
            ".git",
            ".git/config",
            "./.git/hooks/x",
            ".yunta/config.yaml",
            "AGENTS.md",
            "docs/AGENTS.md",
            "CLAUDE.md",
            "web/CLAUDE.md",
            "infra/a.tf",
            "infra/",
            "billing/x.rs",
            "tests/judge.rs",
            "tests/new_proof.rs",
            // With something closed in it, a folder is closed whole.
            "tests/",
        ] {
            let one = files(&[file]);
            let answer = step.verdict(&one, &taken(&[]));
            assert_eq!(answer, Verdict::Closed, "{said}: {file}");
            assert_eq!(step.closed(&one, |_| false), [file]);
        }
        // A scope that a person wrote gives the instructions of a folder, and nothing else of these.
        let given = |file: &str| step.closed(&files(&[file]), |_| true).is_empty();
        assert!(given("docs/AGENTS.md"));
        for file in ["AGENTS.md", ".git/config", "infra/a.tf", "tests/judge.rs"] {
            assert!(!given(file), "{file}");
        }
    }
}

#[test]
fn the_yes_to_a_plan_replaces_all_but_the_machine_and_the_organization() {
    let workflow = parse_workflow(
        "version: 1\ndefaults: { outside_plan: ask }\nnodes:\n  \
         work: { kind: tasks, plan: plan.tasks, outside_plan: { ask_in: [docs/**] } }\n",
    )
    .unwrap();
    let approved = Seq::new(12).unwrap();
    let next_round = Seq::new(30).unwrap();
    let mut state = RunState::default();
    let layers = &mut state.config.permissions.outside_plan;
    layers.person = Some(plan("never"));
    layers.project = Some(plan("ask"));
    state.outside_plan.insert(approved, plan("go_on"));

    let step = |state: &RunState, plan| {
        let file = files(&["src/a.rs"]);
        let step = Leeway::of(state, &workflow, &work(), plan, &[]);
        let whose: Vec<_> = step.in_force.said().map(|(whose, _)| whose).collect();
        (step.verdict(&file, &taken(&[])), whose)
    };
    assert_eq!(
        step(&state, Some(approved)),
        (Verdict::LetIn, vec![Whose::Approval])
    );
    let all = vec![Whose::Person, Whose::Project, Whose::Workflow, Whose::Step];
    assert_eq!(
        step(&state, Some(next_round)),
        (Verdict::DoWithout, all.clone())
    );
    assert_eq!(step(&state, None), (Verdict::DoWithout, all));

    for (organization, verdict) in [("ask", Verdict::Ask), ("never", Verdict::DoWithout)] {
        state.config.permissions.outside_plan.organization = Some(plan(organization));
        let (answer, whose) = step(&state, Some(approved));
        assert_eq!(answer, verdict);
        assert_eq!(whose, [Whose::Organization, Whose::Approval]);
    }
    state.config.permissions.outside_plan.organization = None;
    state.config.permissions.outside_plan.machine = Some(plan("ask"));
    let (answer, whose) = step(&state, Some(approved));
    assert_eq!(
        (answer, whose),
        (Verdict::Ask, vec![Whose::Machine, Whose::Approval])
    );
}

#[test]
fn whoever_picked_the_stricter_choice_is_named_when_a_looser_one_is_refused() {
    let layers = |machine: &str, organization: &str| OutsidePlanLayers {
        machine: (!machine.is_empty()).then(|| plan(machine)),
        organization: (!organization.is_empty()).then(|| plan(organization)),
        person: Some(plan("never")),
        project: Some(plan("never")),
    };
    let line = |whose: &str, label: &str| {
        Some(format!(
            "Your {whose} picked “{label}”. Here you can only be stricter."
        ))
    };
    for (machine, organization, picked, told) in [
        ("", "", "go_on", None),
        ("", "ask", "go_on", line("organization", "Always ask first")),
        ("", "ask", EACH[1], line("organization", "Always ask first")),
        ("", "ask", "ask", None),
        ("", "ask", "never", None),
        ("never", "", "ask", line("machine", "Stay inside the plan")),
        (
            "never",
            "ask",
            "go_on",
            line("machine", "Stay inside the plan"),
        ),
        (
            "ask",
            "never",
            "go_on",
            line("organization", "Stay inside the plan"),
        ),
        (
            "ask",
            "ask",
            "go_on",
            line("organization", "Always ask first"),
        ),
        (
            "",
            EACH[1],
            "go_on",
            line("organization", "Ask first in some cases"),
        ),
        // Two that ask in some cases ask in the cases of both, so neither loosens the other.
        ("", EACH[1], "{ ask_in: [docs/**] }", None),
        // A place to go on in loosens, unless the floor goes on there too.
        (
            "",
            "ask",
            "{ go_on_in: [docs/**] }",
            line("organization", "Always ask first"),
        ),
        (
            "",
            "{ go_on_in: [docs/**] }",
            "{ go_on_in: [docs/**, src/**] }",
            line("organization", "Always ask first"),
        ),
        (
            "",
            "{ go_on_in: [docs/**] }",
            "{ go_on_in: [docs/api/**] }",
            None,
        ),
    ] {
        let told_now = layers(machine, organization).refusal(&plan(picked));
        assert_eq!(told_now, told, "{machine:?} {organization:?} {picked}");
    }
    let floor = layers("", "{ go_on_in: [docs/**] }");
    let blocked = Choice::ALL.map(|option| floor.blocks(option).is_some());
    assert_eq!(blocked, [true, true, false, false]);
}

#[test]
fn a_run_keeps_what_each_layer_said_and_shows_what_counts() {
    let layer = |scope, said: &str| {
        let text = format!("version: 1\npermissions:\n  outside_plan: {said}\n");
        parse_config(&text, scope).unwrap()
    };
    let said = [
        layer(ConfigScope::Machine, "go_on"),
        layer(ConfigScope::Organization, "{ ask_in: [migrations/**] }"),
        layer(ConfigScope::Person, "{ ask_after_files: 4 }"),
        layer(ConfigScope::Project, "{ go_on_in: [docs/**] }"),
    ];
    let kept = |count: usize| {
        let config = resolve_layers(&said[..count]);
        config.run.permissions.outside_plan
    };
    let all = kept(4);
    let read = serde_json::to_value(&all).unwrap();
    assert_eq!(
        read,
        json!({
            "machine": "go_on",
            "organization": {"ask_in": ["migrations/**"]},
            "person": {"ask_after_files": 4},
            "project": {"go_on_in": ["docs/**"]},
        })
    );
    assert_eq!(
        serde_json::from_value::<OutsidePlanLayers>(read).unwrap(),
        all
    );
    assert_eq!(kept(0).in_force(), "go_on");
    assert_eq!(kept(1).in_force(), "go_on");
    assert_eq!(
        kept(3).in_force(),
        "{ ask_in: [migrations/**] } and { ask_after_files: 4 }"
    );
    // Two that say the same in other words: one of them has to stay.
    let same = [
        layer(ConfigScope::Person, "{ ask_in: [a, b] }"),
        layer(ConfigScope::Project, "{ ask_in: [b, a] }"),
    ];
    let same = resolve_layers(&same).run.permissions.outside_plan;
    assert_eq!(same.in_force(), "{ ask_in: [a, b] }");
    // The wide place alone would ask about the settings of a tool that the narrow one opens.
    let narrow = [
        layer(ConfigScope::Person, "{ go_on_in: [\"**\"] }"),
        layer(ConfigScope::Project, "{ go_on_in: [\"**\", .vscode/**] }"),
    ];
    let narrow = resolve_layers(&narrow).run.permissions.outside_plan;
    assert!(narrow.in_force().contains(".vscode/**"));

    let wrong = "version: 1\npermissions:\n  outside_plan: { ask_in: [../x] }\n";
    let refused = parse_config(wrong, ConfigScope::Project).unwrap_err();
    assert_eq!((refused.line, refused.col), (3, 28));
}

#[test]
fn a_workflow_says_it_for_every_step_or_for_one_and_a_wrong_one_is_told_at_its_value() {
    let node = |kind: &str, said: &str| {
        let more = match kind {
            "agent" => "prompt: x",
            "tasks" => "plan: plan.tasks",
            _ => "script: x",
        };
        let node = format!("{{ kind: {kind}, {more}, outside_plan: {said} }}");
        parse_workflow(&format!("version: 1\nnodes:\n  work: {node}\n"))
    };
    for kind in ["agent", "tasks"] {
        let workflow = node(kind, "{ ask_in: [docs/**] }").unwrap();
        let said = match &workflow.nodes[0].kind {
            NodeKind::Agent(agent) => agent.outside_plan.clone(),
            NodeKind::Tasks(tasks) => tasks.outside_plan.clone(),
            _ => None,
        };
        assert_eq!(said, Some(plan("{ ask_in: [docs/**] }")), "{kind}");
        let refused = node(kind, "sometimes").unwrap_err();
        assert!(refused.message.contains("has no choice `sometimes`"));
        assert_eq!(refused.line, 3, "{kind}");
    }
    assert!(node("command", "ask").is_err());

    let wrong = "version: 1\ndefaults:\n  outside_plan:\n    ask_in: [docs/**, ../x]\nnodes: {}\n";
    let refused = parse_workflow(wrong).unwrap_err();
    assert_eq!((refused.line, refused.col), (4, 23), "{refused}");
}
